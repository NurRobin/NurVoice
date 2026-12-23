//! Memos and gespräche go to disk while they run: every second the samples
//! the capture delivered are encoded into an Ogg/Opus file per track in
//! `<archive>/spool/<n>/`, next to a `meta.json` that says what the recording
//! is. The daemon holds about a second of audio per track instead of the
//! whole recording (64 KB per second and track), and a crash or power cut
//! loses at most the last second: at the next start [`leftovers`] finds the
//! folder and the store thread files it into the archive.
//!
//! A schnipsel stays in memory: it is short and goes to transcription at once.
//! The spool thread sleeps on its channel while nothing runs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use nurvoice_base::audio::{RATE, Recording, Source};
use nurvoice_base::meeting::MeetingInfo;
use nurvoice_base::opusfile;
use serde::{Deserialize, Serialize};

use crate::archive::Kind;

/// How often the samples of a running recording go to disk.
const EVERY: Duration = Duration::from_secs(1);
/// Nothing is taken from a capture younger than this: a tapped recording
/// (`Action::Keep`) may still turn into a schnipsel, which needs its samples.
const FIRST_AFTER: Duration = Duration::from_secs(3);
/// The folder in the archive's root.
pub const DIR: &str = "spool";
const META: &str = "meta.json";

/// What `meta.json` says, for filing the recording after a crash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Meta {
    #[serde(default)]
    started_ms: Option<u64>,
    /// Absence in older spools is not permission to share.
    #[serde(default)]
    share_allowed: bool,
    kind: Kind,
    /// per track, in order
    sources: Vec<Source>,
    meeting: Option<MeetingInfo>,
}

/// A recording on disk that waits to be filed into the archive.
#[derive(Debug)]
pub struct Spooled {
    pub started_ms: u64,
    pub stopped_ms: u64,
    pub recovered: bool,
    pub share_allowed: bool,
    pub kind: Kind,
    pub dir: PathBuf,
    pub tracks: Vec<(Source, PathBuf)>,
    /// samples of the longest track
    pub samples: usize,
    pub meeting: Option<MeetingInfo>,
}

impl Spooled {
    pub fn secs(&self) -> f32 {
        self.samples as f32 / RATE as f32
    }

    /// Removes the folder once the archive has the files.
    pub fn remove(&self) {
        if let Err(e) = std::fs::remove_dir_all(&self.dir) {
            log::warn!("removing {}: {e}", self.dir.display());
        }
    }
}

/// A running recording on the spool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key(u64);

enum Cmd {
    /// tracks with the samples of silence before each (the other side of a
    /// gespräch starts a moment after the microphone)
    Begin { key: Key, started_ms: u64, kind: Kind, tracks: Vec<(Source, Recording, usize)>, meeting: Option<MeetingInfo> },
    /// A new capture for `track` from sample `at` on; the old one is stopped.
    Switch { key: Key, track: usize, source: Source, rec: Recording, at: usize },
    Meeting { key: Key, info: MeetingInfo },
    /// The captures are stopped: write the rest, close the files, hand it on.
    Finish { key: Key, stopped_ms: u64 },
    /// Forget it: the folder goes, the capture keeps its samples.
    Discard { key: Key },
}

/// Handle of the spool thread; dropping it leaves running recordings on disk
/// for [`leftovers`].
pub struct Spool {
    root: PathBuf,
    tx: Option<Sender<Cmd>>,
    thread: Option<JoinHandle<()>>,
    next: u64,
}

impl Spool {
    /// `root`: the archive's folder. `done` gets every finished recording.
    pub fn spawn(root: &Path, share_allowed: impl Fn() -> bool + Send + 'static, done: impl FnMut(Spooled) + Send + 'static) -> Result<Self> {
        let (tx, rx) = channel::<Cmd>();
        let dir = root.join(DIR);
        let thread = thread::Builder::new().name("spool".into()).spawn(move || run(&dir, share_allowed, rx, done))?;
        // folders of an earlier run are named lower; leftovers() files them
        let next = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        Ok(Self { root: root.to_path_buf(), tx: Some(tx), thread: Some(thread), next })
    }

    fn send(&self, cmd: Cmd) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(cmd);
        }
    }

    pub fn begin(&mut self, kind: Kind, tracks: Vec<(Source, Recording, usize)>, meeting: Option<MeetingInfo>) -> Key {
        self.next += 1;
        let key = Key(self.next);
        self.send(Cmd::Begin { key, started_ms: nurvoice_sync::now_ms(), kind, tracks, meeting });
        key
    }

    pub fn switch(&self, key: Key, track: usize, source: Source, rec: Recording, at: usize) {
        self.send(Cmd::Switch { key, track, source, rec, at });
    }

    pub fn meeting(&self, key: Key, info: MeetingInfo) {
        self.send(Cmd::Meeting { key, info });
    }

    pub fn finish(&self, key: Key) {
        self.send(Cmd::Finish { key, stopped_ms: nurvoice_sync::now_ms() });
    }

    pub fn discard(&self, key: Key) {
        self.send(Cmd::Discard { key });
    }

    /// Waits until everything handed over is written and passed on.
    pub fn close(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        self.close();
    }
}

struct Track {
    source: Source,
    rec: Recording,
    path: PathBuf,
    /// None after a write failed; then `backlog` keeps the samples
    writer: Option<opusfile::Writer>,
    backlog: Vec<f32>,
    /// samples of the track so far (silence before it included)
    len: usize,
}

impl Track {
    fn write(&mut self, samples: &[f32]) {
        self.len += samples.len();
        if let Some(w) = &mut self.writer {
            match w.push(samples) {
                Ok(()) => return,
                Err(e) => {
                    log::error!("spool {}: {e:#}; keeping the rest in memory", self.path.display());
                    self.writer = None;
                }
            }
        }
        self.backlog.extend_from_slice(samples);
    }

    fn pump(&mut self) {
        let s = self.rec.drain();
        if !s.is_empty() {
            self.write(&s);
        }
    }

    /// Closes the file; after a failed write the whole track is written anew
    /// from what reached the disk plus the backlog.
    fn close(self) -> Result<()> {
        if let Some(w) = self.writer {
            w.finish().with_context(|| format!("closing {}", self.path.display()))?;
            return Ok(());
        }
        let mut all = opusfile::read_salvage(&self.path).unwrap_or_default();
        all.extend(self.backlog);
        opusfile::write(&self.path, &all)
    }
}

struct Running {
    share_allowed: bool,
    started_ms: u64,
    kind: Kind,
    dir: PathBuf,
    tracks: Vec<Track>,
    meeting: Option<MeetingInfo>,
    begun: Instant,
}

impl Running {
    fn meta(&self) -> Meta {
        Meta {
            share_allowed: self.share_allowed, started_ms: Some(self.started_ms), kind: self.kind,
            sources: self.tracks.iter().map(|t| t.source.clone()).collect(), meeting: self.meeting.clone(),
        }
    }

    fn write_meta(&self) {
        if let Err(e) = write_meta(&self.dir, &self.meta()) {
            log::error!("spool {}: {e:#}", self.dir.display());
        }
    }

    fn pump(&mut self) {
        if self.begun.elapsed() >= FIRST_AFTER {
            for t in &mut self.tracks {
                t.pump();
            }
        }
    }

    fn finish(mut self, stopped_ms: u64) -> Result<Spooled> {
        for t in &mut self.tracks {
            t.pump();
        }
        // a gespräch's other side lasts as long as the microphone at least
        if self.kind == Kind::Meeting
            && let Some(mic) = self.tracks.first().map(|t| t.len)
        {
            for t in self.tracks.iter_mut().skip(1) {
                if t.len < mic {
                    t.write(&vec![0.0; mic - t.len]);
                }
            }
        }
        self.write_meta();
        let samples = self.tracks.iter().map(|t| t.len).max().unwrap_or(0);
        let mut tracks = Vec::new();
        for t in self.tracks {
            tracks.push((t.source.clone(), t.path.clone()));
            t.close()?;
        }
        Ok(Spooled {
            started_ms: self.started_ms, stopped_ms, recovered: false, share_allowed: self.share_allowed,
            kind: self.kind, dir: self.dir, tracks, samples, meeting: self.meeting,
        })
    }
}

fn write_meta(dir: &Path, meta: &Meta) -> Result<()> {
    let tmp = dir.join("meta.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(meta)?)?;
    std::fs::rename(&tmp, dir.join(META))?;
    Ok(())
}

fn track_path(dir: &Path, i: usize) -> PathBuf {
    dir.join(format!("{i}.opus"))
}

fn begin(spool: &Path, share_allowed: bool, key: Key, started_ms: u64, kind: Kind, tracks: Vec<(Source, Recording, usize)>, meeting: Option<MeetingInfo>) -> Running {
    let dir = spool.join(key.0.to_string());
    let mut run = Running { share_allowed, started_ms, kind, dir, tracks: Vec::new(), meeting, begun: Instant::now() };
    let made = std::fs::create_dir_all(&run.dir);
    for (i, (source, rec, before)) in tracks.into_iter().enumerate() {
        let path = track_path(&run.dir, i);
        let writer = match made.as_ref().map_err(|e| anyhow::anyhow!("{e}")).and_then(|_| opusfile::Writer::create(&path)) {
            Ok(w) => Some(w),
            Err(e) => {
                log::error!("spool {}: {e:#}; the recording stays in memory", path.display());
                None
            }
        };
        let mut t = Track { source, rec, path, writer, backlog: Vec::new(), len: 0 };
        if before > 0 {
            t.write(&vec![0.0; before]);
        }
        run.tracks.push(t);
    }
    run.write_meta();
    run
}

fn run(spool: &Path, share_allowed: impl Fn() -> bool, rx: std::sync::mpsc::Receiver<Cmd>, mut done: impl FnMut(Spooled)) {
    let mut running: HashMap<Key, Running> = HashMap::new();
    loop {
        // nothing running: sleep until a recording starts
        let cmd = if running.is_empty() {
            match rx.recv() {
                Ok(c) => Some(c),
                Err(_) => return,
            }
        } else {
            match rx.recv_timeout(EVERY) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                // the daemon ends without a stop: the files stay for leftovers()
                Err(RecvTimeoutError::Disconnected) => return,
            }
        };
        match cmd {
            Some(Cmd::Begin { key, started_ms, kind, tracks, meeting }) => {
                running.insert(key, begin(spool, share_allowed(), key, started_ms, kind, tracks, meeting));
            }
            Some(Cmd::Switch { key, track, source, rec, at }) => {
                if let Some(r) = running.get_mut(&key)
                    && let Some(t) = r.tracks.get_mut(track)
                {
                    // the old capture's last samples, cut where the new one starts
                    let rest = t.rec.drain();
                    let room = at.saturating_sub(t.len).min(rest.len());
                    t.write(&rest[..room]);
                    if t.len < at {
                        t.write(&vec![0.0; at - t.len]);
                    }
                    t.rec = rec;
                    t.source = source;
                    r.write_meta();
                }
            }
            Some(Cmd::Meeting { key, info }) => {
                if let Some(r) = running.get_mut(&key) {
                    r.meeting = Some(info);
                    r.write_meta();
                }
            }
            Some(Cmd::Finish { key, stopped_ms }) => {
                if let Some(r) = running.remove(&key) {
                    let dir = r.dir.clone();
                    match r.finish(stopped_ms) {
                        Ok(s) => done(s),
                        Err(e) => log::error!("spool {}: {e:#}; it is filed at the next start", dir.display()),
                    }
                }
            }
            Some(Cmd::Discard { key }) => {
                if let Some(r) = running.remove(&key) {
                    drop(r.tracks);
                    let _ = std::fs::remove_dir_all(&r.dir);
                }
            }
            None => {}
        }
        for r in running.values_mut() {
            r.pump();
        }
    }
}

/// Folders a crash left in the spool of the archive at `root`, oldest first.
/// Call it before the first recording starts.
pub fn leftover_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(root.join(DIR)) else { return Vec::new() };
    let mut dirs: Vec<(u64, PathBuf)> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| Some((e.file_name().to_str()?.parse::<u64>().ok()?, e.path())))
        .filter(|(_, p)| p.is_dir())
        .collect();
    dirs.sort();
    dirs.into_iter().map(|(_, p)| p).collect()
}

/// Makes a folder from [`leftover_dirs`] whole: the track files are closed
/// where the recording stopped. None when there is nothing to keep (no
/// meta, no audio); the folder is then removed.
pub fn recover(dir: &Path) -> Option<Spooled> {
    let meta: Option<Meta> = std::fs::read(dir.join(META)).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let Some(meta) = meta else {
        log::warn!("spool {}: no meta.json, removed", dir.display());
        let _ = std::fs::remove_dir_all(dir);
        return None;
    };
    // Preflight every track before rewriting the first. A missing track
    // still permits partial recovery; a false end must not truncate audio.
    for i in 0..meta.sources.len() {
        let path = track_path(dir, i);
        match opusfile::has_hidden_page(&path) {
            Ok(false) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(true) => {
                log::warn!("spool {}: valid Ogg page after damaged data, keeping original", path.display());
                return None;
            }
            Err(e) => {
                log::warn!("spool {}: {e}, keeping original", path.display());
                return None;
            }
        }
    }
    let mut tracks = Vec::new();
    let mut samples = 0;
    for (i, source) in meta.sources.iter().enumerate() {
        let path = track_path(dir, i);
        match opusfile::repair(&path) {
            Ok(n) => {
                samples = samples.max(n);
                tracks.push((source.clone(), path));
            }
            Err(e) => log::warn!("spool {}: {e:#}", path.display()),
        }
    }
    if tracks.is_empty() || samples == 0 {
        log::warn!("spool {}: no audio, removed", dir.display());
        let _ = std::fs::remove_dir_all(dir);
        return None;
    }
    let duration = samples as u64 * 1000 / RATE as u64;
    let started_ms = meta.started_ms.unwrap_or_else(|| nurvoice_sync::now_ms().saturating_sub(duration));
    Some(Spooled { started_ms, stopped_ms: started_ms.saturating_add(duration), recovered: true, share_allowed: meta.share_allowed, kind: meta.kind, dir: dir.to_path_buf(), tracks, samples, meeting: meta.meeting })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Receiver;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nv-spool-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    /// `secs` of a 440 Hz tone of amplitude `v` (Opus drops a constant level)
    fn feed(r: &Recording, secs: f32, v: f32) {
        let n = (secs * RATE as f32) as usize;
        r.samples.lock().unwrap().extend((0..n).map(|i| v * (i as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin()));
    }

    /// RMS of `x[a..b]` times √2: the amplitude of a tone
    fn amp(x: &[f32], a: usize, b: usize) -> f32 {
        (x[a..b].iter().map(|v| v * v).sum::<f32>() / (b - a) as f32).sqrt() * std::f32::consts::SQRT_2
    }

    fn spool(root: &Path) -> (Spool, Receiver<Spooled>) {
        let (tx, rx) = channel();
        let s = Spool::spawn(root, || false, move |d| {
            let _ = tx.send(d);
        })
        .unwrap();
        (s, rx)
    }

    #[test]
    fn a_memo_goes_to_disk_while_it_runs_and_comes_out_whole() {
        let root = tmp("memo");
        let (mut s, rx) = spool(&root);
        let mic = Recording::new(1);
        let k = s.begin(Kind::Memo, vec![(Source::Mic { target: None }, mic.clone(), 0)], None);
        feed(&mic, 4.0, 0.3);
        // the first pump comes after FIRST_AFTER, then every second
        let t = Instant::now();
        while !mic.samples.lock().unwrap().is_empty() && t.elapsed() < Duration::from_secs(6) {
            thread::sleep(Duration::from_millis(50));
        }
        assert!(mic.samples.lock().unwrap().is_empty(), "the samples went to disk");
        assert_eq!(mic.len(), 4 * RATE as usize);
        feed(&mic, 0.5, 0.3);
        s.finish(k);
        let done = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!((done.kind, done.samples), (Kind::Memo, 4 * RATE as usize + RATE as usize / 2));
        assert_eq!(opusfile::read(&done.tracks[0].1).unwrap().len(), done.samples);
        s.close();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_gespraech_keeps_the_other_side_in_step() {
        let root = tmp("meeting");
        let (mut s, rx) = spool(&root);
        let (mic, a, b) = (Recording::new(1), Recording::new(2), Recording::new(3));
        let desk = Source::Desktop { sink: None };
        let app = Source::App { app: "Firefox".into() };
        let rate = RATE as usize;
        let k = s.begin(
            Kind::Meeting,
            vec![(Source::Mic { target: None }, mic.clone(), 0), (desk, a.clone(), rate / 10)],
            Some(MeetingInfo::default()),
        );
        feed(&mic, 3.0, 0.2);
        // the first source ran 0.5 s past the switch at 2 s: cut there
        feed(&a, 2.4, 0.5);
        s.switch(k, 1, app.clone(), b.clone(), 2 * rate);
        feed(&b, 0.5, 0.7);
        s.finish(k);
        let done = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(done.tracks[1].0, app, "the source at the end names the track");
        let other = opusfile::read(&done.tracks[1].1).unwrap();
        assert_eq!(other.len(), 3 * rate, "padded to the microphone's length");
        assert!(amp(&other, 0, rate / 20) < 0.05, "silence before the first source");
        let (first, second) = (amp(&other, rate, rate + rate / 4), amp(&other, 2 * rate + rate / 8, 2 * rate + rate * 3 / 8));
        assert!((first - 0.5).abs() < 0.1 && (second - 0.7).abs() < 0.1, "{first} {second}");
        assert!(amp(&other, 2 * rate + rate * 5 / 8, 3 * rate) < 0.05, "silence after the new source ended");
        s.close();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_bad_segment_count_cannot_hide_later_audio() {
        // Two headers, then seven one-second pages of a 300 Hz tone, no EOS.
        let original = include_bytes!("../tests/fixtures/spool-no-eos.opus");
        let fourth = original.windows(4).enumerate().filter(|(_, b)| *b == b"OggS").nth(3).unwrap().0;
        assert_eq!(original[fourth + 26], 50);
        for count in [51, 54, 114, 178] {
            let d = tempfile::tempdir().unwrap();
            let first = track_path(d.path(), 0);
            let second = track_path(d.path(), 1);
            let mut damaged = original.to_vec();
            damaged[fourth + 26] = count;
            let meta = r#"{"kind":"meeting","sources":[{"Mic":{"target":null}},{"Desktop":{"sink":null}}],"share_allowed":true}"#;
            std::fs::write(&first, original).unwrap();
            std::fs::write(&second, &damaged).unwrap();
            std::fs::write(d.path().join(META), meta).unwrap();
            assert!(!opusfile::has_hidden_page(&first).unwrap());
            assert!(recover(d.path()).is_none(), "truncated recording filed for {count}");
            assert!(std::fs::read(&first).unwrap() == original[..], "first track changed for {count}");
            assert!(std::fs::read(&second).unwrap() == damaged, "second track changed for {count}");
            assert_eq!(std::fs::read_to_string(d.path().join(META)).unwrap(), meta);
            assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 3);
        }
        let dir = tempfile::tempdir().unwrap();
        let track = track_path(dir.path(), 0);
        for offset in [0, 22] { // lost capture pattern or bad CRC with a correct length
            let mut damaged = original.to_vec();
            damaged[fourth + offset] ^= 1;
            std::fs::write(&track, damaged).unwrap();
            assert!(opusfile::has_hidden_page(&track).unwrap());
        }
    }

    #[test]
    fn bogus_page_length_with_valid_following_pages_preserves_the_whole_spool() {
        let d = tempfile::tempdir().unwrap();
        let first = track_path(d.path(), 0);
        let second = track_path(d.path(), 1);
        let tone: Vec<_> = (0..7 * RATE).map(|i| (i as f32 * 0.1).sin() * 0.4).collect();
        opusfile::write(&first, &tone).unwrap();
        let original = std::fs::read(&first).unwrap();
        let mut damaged = original.clone();
        let middle = damaged.windows(4).enumerate().filter(|(_, b)| *b == b"OggS").nth(3).unwrap().0;
        // The second audio page now claims more bytes than remain in the file.
        damaged[middle + 26..middle + 27 + 255].fill(255);
        std::fs::write(&second, &damaged).unwrap();
        let meta = r#"{"kind":"meeting","sources":[{"Mic":{"target":null}},{"Desktop":{"sink":null}}]}"#;
        std::fs::write(d.path().join(META), meta).unwrap();
        assert!(recover(d.path()).is_none(), "do not file just the first second");
        assert!(std::fs::read(&first).unwrap() == original);
        assert!(std::fs::read(&second).unwrap() == damaged);
        assert_eq!(std::fs::read_to_string(d.path().join(META)).unwrap(), meta);
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 3);
        // A later marker with an invalid CRC is not a recoverable page.
        for i in middle + 282..damaged.len() - 27 {
            if &damaged[i..i + 4] == b"OggS" { damaged[i + 22] ^= 1; }
        }
        std::fs::write(&second, &damaged).unwrap();
        assert!(!opusfile::has_hidden_page(&second).unwrap());
    }

    #[test]
    fn a_missing_track_still_allows_partial_recovery() {
        let d = tempfile::tempdir().unwrap();
        opusfile::write(&track_path(d.path(), 0), &vec![0.1; RATE as usize]).unwrap();
        std::fs::write(d.path().join(META), r#"{"kind":"meeting","sources":[{"Mic":{"target":null}},{"Desktop":{"sink":null}}]}"#).unwrap();
        let saved = recover(d.path()).unwrap();
        assert_eq!(saved.tracks.len(), 1);
        assert!(!saved.share_allowed, "legacy metadata never grants permission to share");
    }

    #[test]
    fn what_a_crash_leaves_is_recovered() {
        let root = tmp("crash");
        let (mut s, _rx) = spool(&root);
        let mic = Recording::new(1);
        s.begin(Kind::Memo, vec![(Source::Mic { target: None }, mic.clone(), 0)], None);
        feed(&mic, 5.0, 0.3);
        let t = Instant::now();
        while !mic.samples.lock().unwrap().is_empty() && t.elapsed() < Duration::from_secs(6) {
            thread::sleep(Duration::from_millis(50));
        }
        // the daemon dies without a stop
        s.close();
        let dirs = leftover_dirs(&root);
        assert_eq!(dirs.len(), 1);
        let r = recover(&dirs[0]).unwrap();
        assert_eq!(r.kind, Kind::Memo);
        assert!(!r.share_allowed);
        assert!((4 * RATE as usize..=5 * RATE as usize).contains(&r.samples), "{}", r.samples);
        assert_eq!(opusfile::read(&r.tracks[0].1).unwrap().len(), r.samples);
        // a folder without meta.json is not a recording
        std::fs::create_dir_all(root.join(DIR).join("7")).unwrap();
        assert!(recover(&root.join(DIR).join("7")).is_none());
        assert!(!root.join(DIR).join("7").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_discarded_memo_leaves_nothing_and_keeps_its_samples() {
        let root = tmp("discard");
        let (mut s, rx) = spool(&root);
        let mic = Recording::new(1);
        let k = s.begin(Kind::Memo, vec![(Source::Mic { target: None }, mic.clone(), 0)], None);
        feed(&mic, 0.2, 0.3);
        s.discard(k);
        s.close();
        assert!(rx.try_recv().is_err());
        assert!(leftover_dirs(&root).is_empty());
        assert_eq!(mic.take().len(), RATE as usize / 5, "a tap turned into a schnipsel keeps what it heard");
        let _ = std::fs::remove_dir_all(root);
    }
}
