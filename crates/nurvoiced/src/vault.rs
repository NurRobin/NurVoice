//! Note folder: every memo and
//! gespräch as a Markdown file with its audio, readable as an Obsidian vault.
//! Text format and file names: `nurvoice_base::vault`.
//!
//! Who owns what: the archive owns audio, times and transcript
//! versions; the file owns tags, title and the "Notes" section. A transcript
//! edited in the file becomes a version of its own (model `manual`) that the
//! file keeps showing; a later transcription is one more version and only
//! raises `versions`. Schnipsel stay out unless one is kept on request
//! (`Vault::keep`).
//!
//! NurVoice only writes files it created (the recording's id in the
//! frontmatter, the path in `vault_files`) and never deletes one. A file it
//! cannot read is left as it is, with a warning in the log.
//!
//! A gespräch's note embeds one mixed file of all its tracks, made when the
//! note is first written (never while it records); the tracks lie next to
//! it. A folder new to NurVoice gets `NurVoice.base`, an Obsidian table of
//! the notes, written once and never again.
//!
//! One thread ("vault") does all file work, so a slow disk never holds the
//! control loop. It blocks on its channel; the folder watch
//! (notify: inotify, ReadDirectoryChangesW, FSEvents) wakes it only when
//! something in the folder changes, so an idle daemon does not wake. Its own
//! writes come back as events too; the content hash in `vault_files` tells
//! them apart from a change made elsewhere.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use notify::event::{AccessKind, AccessMode};
use notify::{EventKind, RecursiveMode, Watcher};

use nurvoice_base::audio::Source;
use nurvoice_base::opusfile;
use nurvoice_base::vault::{self as text, LocalTime, Note, content_hash, same_text};
use nurvoice_base::i18n::tr;

use crate::archive::{Archive, Kind, NoteData, TrackRow, VaultFile};
use crate::config::{Config, ConfigExt};

/// An editor saves in several steps (temp file, rename, attributes); the
/// folder is read once it has been quiet this long.
const SETTLE: Duration = Duration::from_millis(250);

enum Msg {
    /// The archive changed for this recording (stored, transcribed, AI notes).
    Refresh(i64),
    /// Put this recording into the folder; answers with the note's path.
    Keep(i64, Sender<Result<String, String>>),
    /// Something changed at these paths in the folder.
    Fs(Vec<PathBuf>),
    /// Answers once everything before it is done (tests).
    Flush(Sender<()>),
}

/// The running note folder; dropping it stops the watch and the thread.
pub struct VaultHandle {
    tx: Sender<Msg>,
    root: PathBuf,
    watcher: Option<notify::RecommendedWatcher>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for VaultHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultHandle").field("root", &self.root).finish_non_exhaustive()
    }
}

impl VaultHandle {
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Stops the watch, lets the thread finish what it was sent and waits
    /// for it: afterwards nothing writes into this folder any more.
    pub fn stop(mut self) {
        let thread = self.thread.take();
        // the watch holds the last other sender; both gone ends the thread
        self.watcher.take();
        drop(self);
        if let Some(t) = thread {
            let _ = t.join();
        }
    }

    /// The archive has news about recording `id`.
    pub fn refresh(&self, id: i64) {
        let _ = self.tx.send(Msg::Refresh(id));
    }

    /// Puts `id` into the folder; the answer comes on `reply`.
    pub fn keep(&self, id: i64, reply: Sender<Result<String, String>>) {
        if self.tx.send(Msg::Keep(id, reply.clone())).is_err() {
            let _ = reply.send(Err(tr("the note folder is not running.").into()));
        }
    }

    /// Waits until the thread has handled everything sent before.
    pub fn flush(&self, timeout: Duration) -> bool {
        let (tx, rx) = channel();
        self.tx.send(Msg::Flush(tx)).is_ok() && rx.recv_timeout(timeout).is_ok()
    }
}

/// Starts the note folder when it is on (config `vault`, else the archive's
/// default): a first export of everything not in the folder yet, then the
/// watch. None when it is off.
pub fn start(cfg: &Config, archive_root: &Path) -> Result<Option<VaultHandle>> {
    start_with(cfg, Archive::open(archive_root)?)
}

/// `start` on an archive the caller opened (the daemon's reports its changes).
pub fn start_with(cfg: &Config, archive: Archive) -> Result<Option<VaultHandle>> {
    let on = match cfg.vault {
        Some(v) => v,
        None => archive.vault_default()?,
    };
    if !on {
        log::info!("note folder off");
        return Ok(None);
    }
    let root = cfg.vault_root();
    let existed = root.is_dir();
    if existed {
        std::fs::create_dir_all(&root).with_context(|| format!("note folder {}", root.display()))?;
    } else {
        // a folder NurVoice makes is the user's alone; one that was there keeps its rights
        nurvoice_base::paths::private_dir(&root).with_context(|| format!("note folder {}", root.display()))?;
    }
    let (tx, rx) = channel();
    let fs_tx = tx.clone();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| match res {
        Ok(ev) if relevant(&ev) => {
            let _ = fs_tx.send(Msg::Fs(ev.paths));
        }
        Ok(_) => {}
        Err(e) => log::warn!("note folder watch: {e}"),
    })?;
    watcher.watch(&root, RecursiveMode::Recursive).with_context(|| format!("watching {}", root.display()))?;
    let mut vault = Vault::new(archive, root.clone()).with_audio(cfg.vault_audio);
    let thread = thread::Builder::new().name("vault".into()).spawn(move || {
        if let Err(e) = vault.startup(existed) {
            log::error!("note folder: {e:#}");
        }
        run(vault, rx);
    })?;
    log::info!("note folder {}{}", root.display(), if cfg.vault_audio { "" } else { " (without audio)" });
    Ok(Some(VaultHandle { tx, root, watcher: Some(watcher), thread: Some(thread) }))
}

/// Writes and closes; reads and opens are no change.
fn relevant(ev: &notify::Event) -> bool {
    let kind = matches!(
        ev.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) | EventKind::Access(AccessKind::Close(AccessMode::Write))
    );
    kind && ev.paths.iter().any(|p| p.extension().is_some_and(|e| e == "md"))
}

fn run(mut vault: Vault, rx: Receiver<Msg>) {
    while let Ok(msg) = rx.recv() {
        let mut later = Vec::new();
        let mut paths = Vec::new();
        match msg {
            Msg::Fs(p) => paths = p,
            m => later.push(m),
        }
        if !paths.is_empty() {
            loop {
                match rx.recv_timeout(SETTLE) {
                    Ok(Msg::Fs(p)) => paths.extend(p),
                    Ok(m) => later.push(m),
                    Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            vault.files_changed(paths);
        }
        for m in later {
            match m {
                Msg::Refresh(id) => {
                    if let Err(e) = vault.refresh(id) {
                        log::warn!("note for recording {id}: {e:#}");
                    }
                }
                Msg::Keep(id, reply) => {
                    let _ = reply.send(vault.keep(id).map_err(|e| format!("{e:#}")));
                }
                Msg::Flush(reply) => {
                    let _ = reply.send(());
                }
                Msg::Fs(_) => unreachable!("collected above"),
            }
        }
    }
}

/// What `Vault::refresh` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Created,
    /// The file was written again.
    Written,
    /// The file already showed this.
    Unchanged,
    /// Not in the folder: a schnipsel, a note the user deleted, or a file NurVoice cannot read.
    Skipped,
}

/// The file work itself, without thread and watch (tests drive it directly).
pub struct Vault {
    archive: Archive,
    root: PathBuf,
    /// copy audio into the folder (config `vault_audio`)
    audio: bool,
}

impl Vault {
    pub fn new(archive: Archive, root: PathBuf) -> Self {
        Self { archive, root, audio: true }
    }

    /// `false`: notes written from now on get no audio in the folder.
    pub fn with_audio(mut self, audio: bool) -> Self {
        self.audio = audio;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Writes what is not in the folder yet (the first export when the folder
    /// is switched on) and takes over what was edited while the daemon was off.
    /// `existed`: the folder was there before this start. Without it, or in
    /// another place than last time, every note is written anew.
    pub fn startup(&mut self, existed: bool) -> Result<()> {
        let root = self.root.to_string_lossy().into_owned();
        // schnipsel kept as notes move along; the others are written anyway
        let mut kept = Vec::new();
        if !existed || self.archive.meta("vault_root")?.as_deref() != Some(root.as_str()) {
            kept = self.archive.kept_snippets()?;
            self.archive.clear_vault_files()?;
            self.archive.set_meta("vault_root", &root)?;
            write_base(&self.root);
        }
        for id in kept {
            if let Err(e) = self.keep(id) {
                log::warn!("note for recording {id}: {e:#}");
            }
        }
        let (mut created, mut written) = (0, 0);
        for id in self.archive.note_ids()? {
            match self.refresh(id) {
                Ok(Outcome::Created) => created += 1,
                Ok(Outcome::Written) => written += 1,
                Ok(_) => {}
                Err(e) => log::warn!("note for recording {id}: {e:#}"),
            }
        }
        if created + written > 0 {
            log::info!("note folder: {created} notes written, {written} brought up to date");
        }
        Ok(())
    }

    /// Brings the note of recording `id` up to date: takes over what was
    /// edited in the file, then writes what the archive knows.
    pub fn refresh(&mut self, id: i64) -> Result<Outcome> {
        if self.archive.is_trashed(id)? {
            // in the trash (here or on another device): the note goes, and
            // a restore writes it anew
            let files = own_files(&self.archive, id, true)?;
            remove(&files);
            self.archive.forget_vault_file(id)?;
            return Ok(Outcome::Skipped);
        }
        let data = self.archive.note_data(id)?;
        match self.archive.vault_file(id)? {
            None if data.kind == Kind::Snippet => Ok(Outcome::Skipped),
            None => self.create(&data).map(|_| Outcome::Created),
            Some(f) if f.deleted => Ok(Outcome::Skipped),
            Some(f) => self.update(data, f),
        }
    }

    /// A schnipsel (or any recording) as a note on request; the path inside
    /// the folder. A note the user deleted is written again: they asked.
    pub fn keep(&mut self, id: i64) -> Result<String> {
        let data = self.archive.note_data(id)?;
        match self.archive.vault_file(id)? {
            Some(f) if !f.deleted && self.abs(&f.path).exists() => {
                self.update(data, f.clone())?;
                Ok(f.path)
            }
            _ => self.create(&data),
        }
    }

    /// Something changed at `paths`: a note edited, renamed or deleted.
    pub fn files_changed(&mut self, paths: Vec<PathBuf>) {
        let mut seen = HashSet::new();
        let mut gone = Vec::new();
        for p in paths {
            let Some(rel) = self.rel(&p) else { continue };
            if !seen.insert(rel.clone()) {
                continue;
            }
            if p.is_file() {
                if let Err(e) = self.file_at(&rel, &p) {
                    log::warn!("note {rel}: {e:#}");
                }
            } else {
                gone.push(rel);
            }
        }
        // after the new paths, so a renamed note is found at its new place first
        for rel in gone {
            match self.archive.vault_file_at(&rel) {
                Ok(Some(mut f)) if !self.abs(&rel).exists() => {
                    log::info!("note {rel} was deleted; NurVoice does not write it again");
                    f.deleted = true;
                    if let Err(e) = self.archive.put_vault_file(&f) {
                        log::warn!("note {rel}: {e:#}");
                    }
                }
                Ok(_) => {}
                Err(e) => log::warn!("note {rel}: {e:#}"),
            }
        }
    }

    fn file_at(&mut self, rel: &str, abs: &Path) -> Result<()> {
        if let Some(f) = self.archive.vault_file_at(rel)? {
            self.refresh(f.recording_id)?;
            return Ok(());
        }
        // perhaps one of NurVoice's notes, renamed or moved in the folder
        let Ok(content) = read_note(abs) else { return Ok(()) };
        let Ok(read) = text::read(&content) else { return Ok(()) };
        let Some(id) = read.id else { return Ok(()) };
        let Some(mut f) = self.archive.vault_file(id)? else { return Ok(()) };
        let data = self.archive.note_data(id)?;
        if read.kind.as_deref() != Some(data.kind.as_str()) {
            return Ok(());
        }
        if !f.deleted && self.abs(&f.path).exists() {
            log::debug!("{rel} is a copy of note {}; left alone", f.path);
            return Ok(());
        }
        // An id in a file is no proof that it is the note: ids count up, and
        // whoever can write into a shared or synced folder can name one.
        // Taking the file as the note writes title, summary and transcript
        // of the recording into it, also of a note the user deleted from the
        // folder. So only a file that already shows the note: as NurVoice
        // wrote it last (moved, renamed) or with its transcript (moved and
        // edited on the way).
        let moved = content_hash(&content) == f.hash
            || (!f.transcript.trim().is_empty() && read.transcript.as_deref().is_some_and(|t| same_text(t, &f.transcript)));
        if !moved {
            log::info!("{rel} names the id of note {} but is not that note; left alone", f.path);
            return Ok(());
        }
        log::info!("note {} is now {rel}", f.path);
        f.path = rel.to_string();
        f.deleted = false;
        self.archive.put_vault_file(&f)?;
        self.refresh(id)?;
        Ok(())
    }

    fn create(&mut self, data: &NoteData) -> Result<String> {
        let t = local_time(data.created_at);
        let kind = data.kind.as_str();
        let (stem, rel) = (1..)
            .map(|n| {
                let stem = text::stem(&t, kind, n);
                let rel = slash(&text::note_dir(&t).join(format!("{stem}.md")));
                (stem, rel)
            })
            .find(|(_, rel)| !self.abs(rel).exists() && self.archive.vault_file_at(rel).ok().flatten().is_none())
            .expect("an unbounded range");
        if self.audio {
            let tracks = self.archive.tracks(data.id)?;
            if let Err(e) = put_audio(&self.root.join(text::audio_dir(&t)), &stem, &tracks) {
                log::warn!("audio for note {rel}: {e:#}");
            }
        }
        let f = VaultFile { recording_id: data.id, path: rel.clone(), stem, ..Default::default() };
        self.write(data, f, None)?;
        log::debug!("note {rel} written");
        Ok(rel)
    }

    fn update(&mut self, mut data: NoteData, mut f: VaultFile) -> Result<Outcome> {
        let abs = self.abs(&f.path);
        let current = match read_note(&abs) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                log::info!("note {} was deleted; NurVoice does not write it again", f.path);
                f.deleted = true;
                self.archive.put_vault_file(&f)?;
                return Ok(Outcome::Skipped);
            }
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
                log::warn!("note {}: {e}; the file stays as it is", f.path);
                return Ok(Outcome::Skipped);
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", abs.display())),
        };
        if content_hash(&current) != f.hash {
            match text::read(&current) {
                Err(e) => {
                    log::warn!("note {}: {e}; the file stays as it is until it can be read again", f.path);
                    return Ok(Outcome::Skipped);
                }
                Ok(r) if r.id != Some(data.id) => {
                    log::warn!("note {}: the id in the file is no longer {}; left as it is", f.path, data.id);
                    return Ok(Outcome::Skipped);
                }
                Ok(r) => {
                    self.take_over(&data, &mut f, r)?;
                    data = self.archive.note_data(data.id)?;
                }
            }
        }
        self.write(&data, f, Some(&current))
    }

    /// Takes over what the user changed in the file, compared with what
    /// NurVoice wrote last.
    fn take_over(&mut self, data: &NoteData, f: &mut VaultFile, r: text::ReadNote) -> Result<()> {
        let id = data.id;
        let mut what = Vec::new();
        // the frontmatter title beats the heading
        let title = match (r.title.map(|t| t.trim().to_string()), r.heading) {
            (Some(t), _) if t != f.title => Some(t),
            // the heading is the title on one line
            (_, Some(h)) if h != text::one_line(&f.title) => Some(h),
            _ => None,
        };
        if let Some(t) = title {
            self.archive.set_user_title(id, (!t.is_empty()).then_some(t.as_str()))?;
            what.push("title");
        }
        // against what NurVoice wrote last, not against the archive now: a
        // change another device made meanwhile is no edit of this file
        if r.tags != f.tags {
            self.archive.set_tags_from(id, &r.tags, Some(&f.tags))?;
            what.push("tags");
        }
        if let Some(n) = r.notes.filter(|n| !same_text(n, &f.notes)) {
            self.archive.set_user_notes_from(id, &n, &f.notes)?;
            what.push("notes");
        }
        match r.transcript {
            Some(t) if t.trim().is_empty() && !f.transcript.trim().is_empty() => {
                log::info!("note {}: transcript emptied in the file; the versions stay, the file shows the last one again", f.path);
            }
            Some(t) if !same_text(&t, &f.transcript) => {
                let v = self.archive.add_manual_transcript(id, t.trim())?;
                log::info!("note {}: transcript edited in the file, kept as version {v}", f.path);
                what.push("transcript");
            }
            _ => {}
        }
        f.extra = r.extra;
        if !what.is_empty() {
            log::info!("note {}: took over {} from the file", f.path, what.join(", "));
        }
        Ok(())
    }

    /// Renders the note and writes it when the file shows something else.
    fn write(&mut self, data: &NoteData, mut f: VaultFile, current: Option<&str>) -> Result<Outcome> {
        let note = self.note(data, &f);
        let content = text::render(&note);
        let outcome = if current == Some(content.as_str()) {
            Outcome::Unchanged
        } else {
            write_atomic(&self.abs(&f.path), &content)?;
            if current.is_some() { Outcome::Written } else { Outcome::Created }
        };
        f.hash = content_hash(&content);
        f.title = note.title;
        f.tags = note.tags;
        f.notes = note.notes;
        f.transcript = note.transcript;
        f.extra = note.extra;
        f.deleted = false;
        self.archive.put_vault_file(&f)?;
        Ok(outcome)
    }

    fn note(&self, data: &NoteData, f: &VaultFile) -> Note {
        let t = local_time(data.created_at);
        let tracks = self.archive.tracks(data.id).unwrap_or_default();
        // only audio that is in the folder: a file the user deleted is not embedded again
        let dir = self.root.join(text::audio_dir(&t));
        let audio = embedded(&f.stem, &tracks, |name| dir.join(name).exists());
        note_of(data, f.extra.clone(), audio)
    }

    fn abs(&self, rel: &str) -> PathBuf {
        rel.split('/').fold(self.root.clone(), |p, part| p.join(part))
    }

    /// `p` relative to the folder with `/` between parts; None for files that
    /// are no notes: outside, not Markdown, or in a hidden folder (`.obsidian`,
    /// `.trash`).
    fn rel(&self, p: &Path) -> Option<String> {
        let rel = p.strip_prefix(&self.root).ok()?;
        if rel.extension().is_none_or(|e| e != "md") {
            return None;
        }
        let parts: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
        if parts.iter().any(|c| c.starts_with('.')) {
            return None;
        }
        Some(parts.join("/"))
    }
}

/// What a note file shows of `data`, embedding `audio`.
fn note_of(data: &NoteData, extra: String, audio: Vec<String>) -> Note {
    let shown = data.transcript.as_ref();
    Note {
        id: data.id,
        kind: data.kind.as_str().into(),
        date: Some(local_time(data.created_at)),
        duration_secs: (data.duration_ms + 500) / 1000,
        language: shown.and_then(|s| s.language.clone()),
        model: shown.map(|s| s.model.clone()),
        status: data.status.as_str().into(),
        title: data.title.clone().unwrap_or_default(),
        tags: data.tags.clone(),
        versions: data.versions,
        extra,
        audio,
        transcript: shown.map(|s| s.text.trim().to_string()).unwrap_or_default(),
        summary: data.summary.clone(),
        notes: data.user_notes.trim().to_string(),
    }
}

/// More than any note holds; a larger file in the folder is not read.
const NOTE_MAX_BYTES: u64 = 8 << 20;

/// Reads a note file of the folder. The folder may be shared or synced, so
/// what lies in it is not trusted: a link is not followed (it could name
/// any file of the user, or a device that never ends) and a file larger
/// than a note can be is not read into memory. Both are `InvalidInput`.
fn read_note(path: &Path) -> std::io::Result<String> {
    use std::io::{Error, ErrorKind, Read};
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(Error::new(ErrorKind::InvalidInput, "not a regular file"));
    }
    if meta.len() > NOTE_MAX_BYTES {
        return Err(Error::new(ErrorKind::InvalidInput, "larger than a note can be"));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // libc is a dependency on Linux only; elsewhere the look above has to do
    #[cfg(target_os = "linux")]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
    let mut content = String::new();
    // the file may have grown or been swapped since the look at it
    let read = options.open(path)?.take(NOTE_MAX_BYTES + 1).read_to_string(&mut content)?;
    if read as u64 > NOTE_MAX_BYTES {
        return Err(Error::new(ErrorKind::InvalidInput, "larger than a note can be"));
    }
    Ok(content)
}

/// The files NurVoice wrote into the note folder for recording `id`, for
/// `Delete` (`note` true: the note file and its audio) and `DeleteAudio`
/// (only the audio). Read before the archive forgets the recording. The
/// note file counts only while its frontmatter still carries this id: a
/// file the user took over for something else stays. The audio files are the
/// ones named after the note's first name. Files that are gone are left out.
pub fn own_files(archive: &Archive, id: i64, note: bool) -> Result<Vec<PathBuf>> {
    let Some(f) = archive.vault_file(id)? else { return Ok(vec![]) };
    let Some(root) = archive.meta("vault_root")? else { return Ok(vec![]) };
    let root = PathBuf::from(root);
    let data = archive.note_data(id)?;
    let t = local_time(data.created_at);
    let tracks = archive.tracks(id)?;
    let mut names: Vec<String> = audio_names(&f.stem, &tracks).into_iter().map(|(_, name)| name).collect();
    if tracks.len() > 1 {
        names.push(text::audio_name(&f.stem, None));
    }
    let mut files: Vec<PathBuf> =
        names.into_iter().map(|name| root.join(text::audio_dir(&t)).join(name)).filter(|p| p.is_file()).collect();
    if note {
        let path = f.path.split('/').fold(root.clone(), |p, part| p.join(part));
        let ours = read_note(&path).ok().and_then(|c| text::read(&c).ok()).is_some_and(|r| r.id == Some(id));
        if ours {
            files.push(path);
        } else if path.exists() {
            log::info!("note {} no longer carries id {id}; it stays", f.path);
        }
    }
    Ok(files)
}

/// Removes files of the note folder; one that is already gone is no error.
pub fn remove(files: &[PathBuf]) {
    for p in files {
        match std::fs::remove_file(p) {
            Ok(()) => log::info!("note folder: {} deleted", p.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => log::warn!("note folder: deleting {}: {e}", p.display()),
        }
    }
}

/// Writes `ids` as notes with their audio into a new folder inside `dest`,
/// laid out like the note folder (`2026/11/<name>.md`, `audio/2026/11/…`), so
/// it opens as a vault of its own. Reads the archive only; the note folder
/// and its bookkeeping stay as they are.
pub fn export(archive: &Archive, ids: &[i64], dest: &Path) -> Result<nurvoice_base::ipc::ExportInfo> {
    let now = local_time(
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0),
    );
    let base = format!("NurVoice export {:04}-{:02}-{:02} {:02}{:02}", now.year, now.month, now.day, now.hour, now.minute);
    let dir = (1..)
        .map(|n| dest.join(if n > 1 { format!("{base} {n}") } else { base.clone() }))
        .find(|d| !d.exists())
        .expect("an unbounded range");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut info = nurvoice_base::ipc::ExportInfo { path: dir.display().to_string(), ..Default::default() };
    for &id in ids {
        let data = archive.note_data(id)?;
        let t = local_time(data.created_at);
        let stem = (1..)
            .map(|n| text::stem(&t, data.kind.as_str(), n))
            .find(|s| !dir.join(text::note_dir(&t)).join(format!("{s}.md")).exists())
            .expect("an unbounded range");
        let tracks = archive.tracks(id)?;
        let adir = dir.join(text::audio_dir(&t));
        if let Err(e) = put_audio(&adir, &stem, &tracks) {
            log::warn!("export of recording {id}: {e:#}");
        }
        let mut files: Vec<String> = audio_names(&stem, &tracks).into_iter().map(|(_, n)| n).collect();
        if tracks.len() > 1 {
            files.push(text::audio_name(&stem, None));
        }
        info.audio += files.iter().filter(|n| adir.join(n).exists()).count() as u32;
        let audio = embedded(&stem, &tracks, |name| adir.join(name).exists());
        let note = note_of(&data, String::new(), audio);
        write_atomic(&dir.join(text::note_dir(&t)).join(format!("{stem}.md")), &text::render(&note))?;
        info.notes += 1;
    }
    log::info!("export: {} notes, {} audio files to {}", info.notes, info.audio, dir.display());
    Ok(info)
}

/// Copies a recording's tracks into `dir` under the note's names (the
/// archive's files are Ogg Opus already; only the extension changes) and,
/// for more than one track, writes their mix as `<stem>.ogg`. A file that
/// is there already stays. The first error is returned after trying all.
fn put_audio(dir: &Path, stem: &str, tracks: &[TrackRow]) -> Result<()> {
    let mut first = Ok(());
    for (track, name) in audio_names(stem, tracks) {
        let dest = dir.join(&name);
        if !dest.exists()
            && let Err(e) = copy_atomic(&track.path, &dest)
            && first.is_ok()
        {
            first = Err(e);
        }
    }
    if tracks.len() > 1 {
        let dest = dir.join(text::audio_name(stem, None));
        if !dest.exists() {
            let paths: Vec<&Path> = tracks.iter().map(|t| t.path.as_path()).collect();
            if let Err(e) = mix(&paths, &dest).with_context(|| format!("mixing {}", dest.display()))
                && first.is_ok()
            {
                first = Err(e);
            }
        }
    }
    first
}

/// What a note embeds: a gespräch its mix when the mix is there, else
/// each track that is; one track under the note's name. `there` tells
/// whether a file name exists next to the notes' audio.
fn embedded(stem: &str, tracks: &[TrackRow], there: impl Fn(&str) -> bool) -> Vec<String> {
    let mixed = text::audio_name(stem, None);
    if tracks.len() > 1 && there(&mixed) {
        return vec![mixed];
    }
    audio_names(stem, tracks).into_iter().map(|(_, name)| name).filter(|name| there(name)).collect()
}

/// Sums the tracks (16 kHz mono Ogg Opus, aligned from their first sample:
/// the spool pads a later source with silence) into one Ogg Opus file, a
/// second at a time, so an hour-long gespräch never sits in memory whole.
/// Peaks above full scale are cut.
pub fn mix(tracks: &[&Path], dest: &Path) -> Result<()> {
    let mut streams = tracks.iter().map(|p| opusfile::Stream::open(p)).collect::<Result<Vec<_>>>()?;
    let (tmp, file) = temp_next_to(dest)?;
    let mut out = opusfile::Writer::new(file)?;
    let mut sum = vec![0f32; nurvoice_base::audio::RATE as usize];
    let mut buf = vec![0f32; sum.len()];
    loop {
        sum.fill(0.0);
        let mut longest = 0;
        for s in &mut streams {
            let n = s.fill(&mut buf)?;
            for (a, b) in sum.iter_mut().zip(&buf[..n]) {
                *a += *b;
            }
            longest = longest.max(n);
        }
        if longest == 0 {
            break;
        }
        for v in &mut sum[..longest] {
            *v = v.clamp(-1.0, 1.0);
        }
        out.push(&sum[..longest])?;
    }
    let written = out.finish().map(|_| ()).map_err(std::io::Error::other);
    put(&tmp, dest, written)
}

/// Puts `NurVoice.base` into a folder that has none; a file of that name
/// stays as it is, whoever wrote it.
fn write_base(root: &Path) {
    let path = root.join(text::BASE_NAME);
    let r = std::fs::create_dir_all(root).and_then(|_| std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, text::BASE_FILE.as_bytes())));
    match r {
        Ok(()) => log::info!("note folder: {} written", text::BASE_NAME),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => log::warn!("note folder: {}: {e}", path.display()),
    }
}

/// File names of a recording's audio in the folder: one track keeps the
/// note's name, the tracks of a gespräch are told apart by their source.
fn audio_names<'a>(stem: &str, tracks: &'a [TrackRow]) -> Vec<(&'a TrackRow, String)> {
    if tracks.len() == 1 {
        return vec![(&tracks[0], text::audio_name(stem, None))];
    }
    let mut used: Vec<String> = Vec::new();
    tracks
        .iter()
        .map(|t| {
            let base = match t.source {
                Source::Mic { .. } => "mic",
                Source::Desktop { .. } => "desktop",
                Source::App { .. } => "app",
                Source::Phone { .. } => "phone",
            };
            let mut label = base.to_string();
            let mut n = 2;
            while used.contains(&label) {
                label = format!("{base} {n}");
                n += 1;
            }
            used.push(label.clone());
            (t, text::audio_name(stem, Some(&label)))
        })
        .collect()
}

/// Local wall-clock time of a Unix time, by the system's zone rules.
pub fn local_time(unix: i64) -> LocalTime {
    use chrono::{Datelike, TimeZone, Timelike};
    let dt = match chrono::Local.timestamp_opt(unix, 0).single() {
        Some(d) => d.naive_local(),
        None => chrono::DateTime::from_timestamp(unix, 0).unwrap_or_default().naive_utc(),
    };
    LocalTime {
        year: dt.year(),
        month: dt.month() as u8,
        day: dt.day() as u8,
        hour: dt.hour() as u8,
        minute: dt.minute() as u8,
        second: dt.second() as u8,
    }
}

fn slash(p: &Path) -> String {
    p.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/")
}

/// A new hidden file next to the target, to be renamed over it: Obsidian
/// never sees half a note. The folder can be shared or synced, so the name
/// is not trusted: whatever lies there (a rest of an interrupted write, or a
/// link someone put in the way) is removed, never followed, and the file is
/// created only if nothing took the name again in between.
fn temp_next_to(path: &Path) -> Result<(PathBuf, std::fs::File)> {
    let dir = path.parent().context("no parent folder")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let name = path.file_name().context("no file name")?.to_string_lossy();
    let tmp = dir.join(format!(".{name}.nurvoice-tmp"));
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("removing {}", tmp.display())),
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    Ok((tmp, file))
}

/// Renames the finished temp file over `path`; a failed write takes the
/// temp file away again.
fn put(tmp: &Path, path: &Path, written: std::io::Result<()>) -> Result<()> {
    let r = written
        .with_context(|| format!("writing {}", tmp.display()))
        .and_then(|()| std::fs::rename(tmp, path).with_context(|| format!("renaming to {}", path.display())));
    if r.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    r
}

fn write_atomic(path: &Path, content: &str) -> Result<()> {
    use std::io::Write;
    let (tmp, mut file) = temp_next_to(path)?;
    let written = file.write_all(content.as_bytes());
    drop(file);
    put(&tmp, path, written)
}

fn copy_atomic(from: &Path, to: &Path) -> Result<()> {
    let mut source = std::fs::File::open(from).with_context(|| format!("opening {}", from.display()))?;
    let (tmp, mut file) = temp_next_to(to)?;
    let written = std::io::copy(&mut source, &mut file).map(|_| ());
    drop(file);
    put(&tmp, to, written)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A shared or synced folder can hold a link under the temp file's name;
    /// writing a note must replace the link, not write through it.
    #[cfg(unix)]
    #[test]
    fn a_link_at_the_temp_name_is_not_followed() {
        let dir = std::env::temp_dir().join(format!("nurvoice-vault-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("v")).unwrap();
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, "mine").unwrap();
        let note = dir.join("v/note.md");
        std::os::unix::fs::symlink(&victim, dir.join("v/.note.md.nurvoice-tmp")).unwrap();
        write_atomic(&note, "text").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "mine");
        assert_eq!(std::fs::read_to_string(&note).unwrap(), "text");

        let audio = dir.join("v/a.ogg");
        std::os::unix::fs::symlink(&victim, dir.join("v/.a.ogg.nurvoice-tmp")).unwrap();
        copy_atomic(&note, &audio).unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "mine");
        assert_eq!(std::fs::read_to_string(&audio).unwrap(), "text");

        // a link where the note itself lies is replaced as well
        std::fs::remove_file(&note).unwrap();
        std::os::unix::fs::symlink(&victim, &note).unwrap();
        write_atomic(&note, "again").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "mine");
        assert!(!std::fs::symlink_metadata(&note).unwrap().file_type().is_symlink());
        assert!(!dir.join("v/.note.md.nurvoice-tmp").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_gespraech_names_each_track() {
        let t = |source| TrackRow { id: 1, source, path: PathBuf::new() };
        let tracks = [t(Source::Mic { target: None }), t(Source::Desktop { sink: None }), t(Source::Mic { target: None })];
        let names: Vec<String> = audio_names("s", &tracks).into_iter().map(|(_, n)| n).collect();
        assert_eq!(names, ["s mic.ogg", "s desktop.ogg", "s mic 2.ogg"]);
        let names: Vec<String> = audio_names("s", &tracks[..1]).into_iter().map(|(_, n)| n).collect();
        assert_eq!(names, ["s.ogg"]);
    }

    #[test]
    fn only_markdown_outside_hidden_folders_counts() {
        let dir = std::env::temp_dir().join(format!("nurvoice-vault-rel-{}", std::process::id()));
        let v = Vault::new(Archive::open(&dir.join("archive")).unwrap(), dir.join("v"));
        assert_eq!(v.rel(&dir.join("v/2026/11/a b.md")).as_deref(), Some("2026/11/a b.md"));
        assert_eq!(v.rel(&dir.join("v/.obsidian/x.md")), None);
        assert_eq!(v.rel(&dir.join("v/.trash/a.md")), None);
        assert_eq!(v.rel(&dir.join("v/2026/11/.a.md.nurvoice-tmp")), None);
        assert_eq!(v.rel(&dir.join("v/audio/a.ogg")), None);
        assert_eq!(v.rel(&dir.join("elsewhere/a.md")), None);
        assert_eq!(v.abs("2026/11/a b.md"), dir.join("v").join("2026").join("11").join("a b.md"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_time_matches_chrono() {
        let t = local_time(1_763_112_605);
        let c = chrono::DateTime::from_timestamp(1_763_112_605, 0).unwrap().with_timezone(&chrono::Local);
        assert_eq!(t.iso(), c.format("%Y-%m-%dT%H:%M:%S").to_string());
    }
}
