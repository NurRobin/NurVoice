//! Control loop and transcription worker.
//!
//! The control loop owns recording state and the queue policy. It blocks on its
//! channel without a timeout unless something is queued. GPU history is
//! collected separately when enabled. The worker thread drives the Whisper child process
//! (asr_process.rs), starts it on demand and ends it after `unload_after_secs`,
//! so an idle daemon holds no VRAM.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::archive::{Archive, Kind, Status};
use crate::asr::{Aborted, AsrParams, Transcript};
use crate::asr_process::{AbortSignal, AsrProcess, ChildSpec};
use crate::config::{Access, Config, ConfigExt};
use crate::events::Hub;
use crate::node::{NodeFailure, NodeWork};
use crate::notes::NotesHandle;
use crate::replace::Replacer;
use crate::spool::{self, Spool, Spooled};
use nurvoice_base::ai::AiStatus;
use nurvoice_base::audio::{Processing, RATE, Recording, Source};
use nurvoice_base::chord::{Action, Bindings, DOUBLE_TAP_GAP_MS, Dispatch, HotkeyEvent, MODIFIERS_HELD, Target};
pub use nurvoice_base::ipc::{GpuReport, MicStats, StatusInfo};
use nurvoice_base::keys::Key;
use nurvoice_base::meeting::{self as mtg, MeetingDefaults, MeetingInfo, MeetingSource, MeetingStatus, NameMemory};
use nurvoice_base::overlay;
use nurvoice_base::ports::{
    AudioBackend, Clipboard, GpuProbe, HotkeySource, InputDevice, KeepAwake, Notice, NoticeClick, Notifier, OverlaySink, PasteBlocked, Paster,
    Platform,
};
use nurvoice_base::sound::{Sound, Sounds};
use nurvoice_proto::api::JobClass;
use nurvoice_proto::timeline::{Reason, Station, Timeline};
use nurvoice_proto::sync::{BlobHash, Uid};
use nurvoice_base::i18n::{tr, trf};

/// The transcript of a microphone test, delivered once the model is done.
pub type PendingTranscript = Receiver<Result<String, String>>;

#[derive(Debug)]
pub enum Ev {
    Hotkey(HotkeyEvent),
    /// Bypass the GPU-idle wait: one recording, or all queued ones.
    TranscribeNow(Option<i64>),
    /// A new version with these parameters, by another model if given.
    Retranscribe(i64, AsrParams, Option<ChildSpec>),
    JobDone { id: i64, short: bool, result: Result<String, String> },
    /// The speech model was loaded into memory (by whatever asked for it).
    ModelLoaded,
    /// A locally imported memo has both audio and a transcript.
    FileKept { id: i64, forced: bool },
    /// The transcript of dictation `id`, whose text went out before it was
    /// stored, is in the archive now (or failed to get there).
    DictationFiled(i64),
    /// AI notes again for the newest transcript (the user asked for it).
    Resummarize(i64),
    /// The AI worker finished a recording; the error is already in the archive.
    NotesDone { id: i64, result: Result<(), String> },
    /// The user stops the AI notes of a recording that wait or run.
    CancelNotes { id: i64, reply: Sender<Result<(), String>> },
    /// Settings: record the microphone with these settings; replies with the live level.
    /// `source` None: the configured microphone.
    MicTestStart { source: Option<Source>, proc: Processing, reply: Sender<Result<Arc<AtomicU32>, String>> },
    /// Ends the test: level figures now, the transcript later on the receiver.
    MicTestStop { reply: Sender<Result<(MicStats, PendingTranscript), String>> },
    /// Capture devices for the settings.
    ListMicrophones { reply: Sender<Result<Vec<InputDevice>, String>> },
    /// Name and memory of the watched GPU; None where nothing can be measured.
    GpuInfo { reply: Sender<Option<GpuReport>> },
    /// The focused window refused the paste keys; the text is in the clipboard.
    PasteBlocked(String),
    /// The store thread archived a memo or gespräch (`tracks` tracks, the
    /// longest `secs` long), or failed to.
    Saved { kind: Kind, secs: f32, tracks: usize, result: Result<i64, String> },
    /// A recording or its audio was deleted (ipc.rs did the files): forget
    /// it in the queues; after `audio_only` the note shows no audio any more.
    Deleted { id: i64, audio_only: bool },
    /// The app shows this recording: its notification is done with.
    Shown(i64),
    /// Put a recording into the note folder (vault.rs); the note's path.
    KeepAsNote { id: i64, reply: Sender<Result<String, String>> },
    /// Tags or the shown version changed (ipc.rs wrote the archive): the
    /// note file follows.
    NoteChanged(i64),
    /// The app switched the note folder on or off, moved it or changed the
    /// audio switch; `dir` "" is the default place. Replies once it runs.
    SetVault { on: bool, dir: Option<String>, audio: Option<bool>, reply: Sender<Result<(), String>> },
    /// The note folder of `SetVault` runs (None: off or failed); the app
    /// hears `result` once the loop holds it.
    VaultStarted { vault: Option<crate::vault::VaultHandle>, result: Result<(), String>, reply: Sender<Result<(), String>> },
    /// Start a gespräch; None: the last source, the names remembered for it.
    /// `me`: the user's name, kept as the new `my_name` ("" the default).
    MeetingStart {
        source: Option<MeetingSource>,
        names: Option<Vec<String>>,
        me: Option<String>,
        reply: Sender<Result<(), String>>,
    },
    /// New source, names or user's name for the running gespräch.
    MeetingUpdate {
        source: Option<MeetingSource>,
        names: Option<Vec<String>>,
        me: Option<String>,
        reply: Sender<Result<(), String>>,
    },
    MeetingStop { reply: Sender<Result<(), String>> },
    /// What the meeting window starts with (`app_capture` is filled in by the caller).
    MeetingDefaults { source: Option<MeetingSource>, reply: Sender<MeetingDefaults> },
    ForgetNames { source: Option<MeetingSource>, reply: Sender<()> },
    /// A finished gespräch with `source` got these names afterwards
    /// (`SetSpeakers`): they join the names remembered for it.
    NamesUsed { source: MeetingSource, names: Vec<String> },
    /// The output check of a starting gespräch: loudspeaker or not.
    MeetingOutput(Option<bool>),
    /// A transcription job of the node API (node.rs): waits in the GPU
    /// queue by its class, behind every dictation.
    NodeJob(NodeWork),
    /// The node job with this id was cancelled.
    NodeCancel(u64),
    /// The worker finished the running node job.
    NodeDone(u64),
    /// A node job on audio from the user's own phone ended (not when it
    /// yields to a dictation): with its transcript, or without after an
    /// error.
    PhoneDone { hash: BlobHash, filed: Option<PhoneResult> },
    /// The phone as a wireless microphone: a dictation like one from the
    /// hotkey; its text also goes to `reply`.
    RemoteDictation { samples: Vec<f32>, device: Option<String>, reply: Sender<Result<String, String>> },
    /// A finished text from the phone for the clipboard (never typed into
    /// the focused window); the outcome goes to `reply`.
    RemoteClipboard { text: String, device: Option<String>, reply: Sender<Result<(), String>> },
    /// Another device changed these recordings (sync).
    Synced(Vec<crate::sync::RemoteChange>),
    /// Pause or resume the hotkeys (tray menu): while paused they start
    /// nothing; what already records still stops by its hotkey.
    SetPaused(bool),
    Shutdown,
}

/// The control loop as the node API sees it (`node::Daemon`): every call
/// is a message on the loop's channel.
pub struct NodeLink {
    events: Mutex<Sender<Ev>>,
    /// The daemon's status, for what `/health` says of model and GPU.
    status: Option<SharedStatus>,
}

impl NodeLink {
    pub fn new(events: Sender<Ev>) -> Self {
        Self { events: Mutex::new(events), status: None }
    }
    pub fn with_status(mut self, status: SharedStatus) -> Self {
        self.status = Some(status);
        self
    }
    fn send(&self, ev: Ev) {
        let _ = self.events.lock().unwrap_or_else(|p| p.into_inner()).send(ev);
    }
}

impl crate::node::Daemon for NodeLink {
    fn transcribe(&self, work: NodeWork) {
        self.send(Ev::NodeJob(work));
    }
    fn cancel(&self, id: u64) {
        self.send(Ev::NodeCancel(id));
    }
    fn dictation(&self, samples: Vec<f32>, device: Option<String>, reply: Sender<Result<String, String>>) {
        self.send(Ev::RemoteDictation { samples, device, reply });
    }
    fn clipboard(&self, text: String, device: Option<String>, reply: Sender<Result<(), String>>) {
        self.send(Ev::RemoteClipboard { text, device, reply });
    }
    fn synced(&self, changes: Vec<crate::sync::RemoteChange>) {
        self.send(Ev::Synced(changes));
    }
    fn engine_state(&self) -> crate::node::EngineState {
        let Some(st) = &self.status else { return Default::default() };
        let st = st.lock().unwrap_or_else(|p| p.into_inner());
        crate::node::EngineState {
            loaded: st.asr_model.clone(),
            vram: st.last_vram_total_mb.zip(st.last_vram_free_mb).map(|(total, free)| nurvoice_proto::api::Vram {
                total_mb: total.min(u32::MAX as u64) as u32,
                free_mb: free.min(u32::MAX as u64) as u32,
            }),
        }
    }
}

/// A phone's node job as the archive takes it for the recording with
/// that audio (`PhoneAudio`).
#[derive(Debug)]
pub struct PhoneResult {
    pub recording: Option<Uid>,
    pub timeline: Timeline,
    pub job: Uid,
    pub raw: Transcript,
    pub params: AsrParams,
    pub model: String,
}

/// How long the audio of a phone's finished node job stays out of the
/// archive's own queue: the phone sends its transcript of the recording
/// soon after; one that never comes is transcribed here after all.
const PHONE_AUDIO_WAIT: Duration = Duration::from_secs(3600);

/// A finished recording on its way into the archive.
enum Save {
    /// Transcribed right after it is stored.
    Snippet { stopped_ms: u64, source: Source, samples: Vec<f32>, params: AsrParams },
    /// A memo or gespräch the spool wrote while it ran.
    Spooled(Spooled),
    Station(i64, Station),
    /// Spool folders an earlier run left behind (it ended while recording).
    Recover(Vec<PathBuf>),
    /// The remembered names changed.
    Names(NameMemory),
    /// The retention rule: schnipsel audio older than this many days goes.
    Prune { days: u32 },
}

/// Audio added before and after each voice's run when the other side is
/// transcribed run by run: the separation's bounds are a little tight.
const RUN_PAD_MS: i64 = 150;

/// The retention rule runs at start and then at most this often, when a
/// recording comes in anyway; an idle daemon does not wake for it.
const PRUNE_EVERY: Duration = Duration::from_secs(24 * 3600);

/// A running gespräch.
struct Meeting {
    mic: Recording,
    /// The other side: one capture per source, each with when it started
    /// after the microphone. A source change starts a new one; the old ones
    /// are stopped and keep what they recorded.
    other: Vec<(Duration, Recording)>,
    started: Instant,
    started_at: i64,
    source: MeetingSource,
    names: Vec<String>,
    /// the user's name for the microphone track; None: the default
    me: Option<String>,
    /// the output is a loudspeaker; None until the check is back or unknown
    speaker: Option<bool>,
    /// both tracks go to disk as they come in (spool.rs)
    spool: spool::Key,
}

impl Meeting {
    fn live_other(&self) -> Option<&Recording> {
        self.other.last().map(|(_, r)| r)
    }

    fn info(&self) -> MeetingInfo {
        MeetingInfo { source: self.source.clone(), me: self.me.clone(), others: self.names.clone(), voices: vec![] }
    }
}

/// Samples of 16 kHz audio in `d`.
fn samples_in(d: Duration) -> usize {
    (d.as_secs_f64() * RATE as f64) as usize
}

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Writes finished recordings (SQLite rows and Opus files) on its own thread.
/// A busy disk can hold such a write for seconds; on the control loop that
/// would hold back the status, the pill and every hotkey behind the stop,
/// including the start of the next dictation. Dropping it waits until
/// everything handed over is stored.
struct Store {
    tx: Option<Sender<Save>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Store {
    fn spawn(archive: Archive, jobs: Sender<Job>, events: Sender<Ev>) -> Result<Self> {
        let (tx, rx) = channel::<Save>();
        let thread = thread::Builder::new().name("store".into()).spawn(move || {
            for save in rx {
                match save {
                    Save::Station(id, event) => archive.stations(id, &[event]),
                    Save::Snippet { stopped_ms, source, samples, params } => {
                        // the row first, so the worker has an id; the Opus file is
                        // written while it transcribes, off the dictation's way
                        let tracks = vec![(source, samples)];
                        match archive.reserve_dictation(tracks[0].1.len(), stopped_ms) {
                            Ok((r, initial)) => {
                                let samples = Some(tracks[0].1.clone());
                                let _ = jobs.send(Job::Transcribe { id: r.id, samples, params, short: true, child: None });
                                for event in &initial { Archive::log_station(r.id, event); }
                                if let Err(e) = archive.add_tracks(&r, &tracks) {
                                    log::error!("audio of schnipsel {}: {e:#}", r.id);
                                } else {
                                    archive.stations(r.id, &[Station::now(Reason::Saved)]);
                                }
                            }
                            // the dictation's own error path: short_pending and the message.
                            // It goes through the worker's queue so its answer keeps its
                            // place behind the dictations before it (replies are matched
                            // in order, one of them may be a phone waiting for its text)
                            Err(e) => {
                                let _ = jobs.send(Job::ShortFailed(format!("speichern: {e:#}")));
                            }
                        }
                    }
                    Save::Spooled(s) => file_spooled(&archive, &events, s),
                    Save::Recover(dirs) => {
                        for d in dirs {
                            if let Some(s) = spool::recover(&d) {
                                log::info!("{:?} of {:.1} s recovered from {} (the daemon ended while it ran)", s.kind, s.secs(), d.display());
                                file_spooled(&archive, &events, s);
                            }
                        }
                    }
                    Save::Names(names) => {
                        if let Err(e) = archive.set_name_memory(&names) {
                            log::error!("remembering names: {e:#}");
                        }
                    }
                    Save::Prune { days } => match archive.prune_snippet_audio(days, unix_now()) {
                        Ok(0) => log::debug!("retention: no schnipsel audio older than {days} days"),
                        Ok(n) => log::info!("retention: audio of {n} schnipsel older than {days} days deleted, the text stays"),
                        Err(e) => log::error!("retention: {e:#}"),
                    },
                }
            }
        })?;
        Ok(Self { tx: Some(tx), thread: Some(thread) })
    }

    fn save(&self, save: Save) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(save);
        }
    }

    /// For the spool thread, which hands its finished recordings over itself.
    fn sender(&self) -> Option<Sender<Save>> {
        self.tx.clone()
    }

    /// Waits until everything handed over is in the archive.
    fn finish(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Moves a spooled recording into the archive; the spool folder goes once
/// the archive has its files. A failure leaves the folder for the next start.
fn file_spooled(archive: &Archive, events: &Sender<Ev>, s: Spooled) {
    if s.samples == 0 {
        s.remove();
        return;
    }
    let (kind, secs, tracks) = (s.kind, s.secs(), s.tracks.len());
    let result = archive
        .add_recording_files(kind, 1, &s.tracks, s.samples, s.share_allowed)
        .and_then(|id| {
            if let Some(m) = &s.meeting {
                archive.set_meeting(id, m)?;
            }
            Ok(id)
        })
        .map_err(|e| format!("{e:#}"));
    match &result {
        Ok(id) => {
            let start = if kind == Kind::Meeting { Reason::Conversation } else { Reason::Latched };
            let mut events = vec![Station::at(start, s.started_ms), Station::at(Reason::Stopped, s.stopped_ms)];
            if s.recovered { events.push(Station::now(Reason::Recovered)); }
            events.extend([Station::now(Reason::Saved), Station::now(Reason::Queued)]);
            archive.stations(*id, &events);
            s.remove();
        }
        Err(e) => log::error!("filing {}: {e}; it stays there for the next start", s.dir.display()),
    }
    let _ = events.send(Ev::Saved { kind, secs, tracks, result });
}

impl Drop for Store {
    fn drop(&mut self) {
        self.finish();
    }
}

enum Job {
    Preload,
    /// Free Whisper's VRAM, then start the local AI job `then` (in this
    /// order, so the two never share the GPU).
    Unload { then: Option<(NotesHandle, i64)> },
    /// `child`: another model than the configured one (re-transcription).
    Transcribe { id: i64, samples: Option<Vec<f32>>, params: AsrParams, short: bool, child: Option<ChildSpec> },
    /// A dictation that could not be stored: answered as failed in its turn.
    ShortFailed(String),
    /// Microphone test: transcribed, never archived.
    Probe { samples: Vec<f32>, params: AsrParams, reply: Sender<Result<String, String>> },
    /// A node job: transcribed, not archived here (the node's archive hook
    /// decides), and yields to a dictation like a queued recording.
    External(NodeWork, AbortSignal),
}

pub fn mic_stats(samples: &[f32], wav: String) -> MicStats {
    let db = |x: f32| 20.0 * x.max(1e-5).log10();
    let mut win: Vec<f32> = samples
        .chunks(RATE as usize / 50)
        .map(|c| (c.iter().map(|s| s * s).sum::<f32>() / c.len() as f32).sqrt())
        .collect();
    win.sort_by(|a, b| a.total_cmp(b));
    let pct = |p: f32| win.get(((win.len() as f32 - 1.0) * p) as usize).copied().unwrap_or(0.0);
    let peak = samples.iter().fold(0f32, |m, s| m.max(s.abs()));
    let clipped = samples.iter().filter(|s| s.abs() >= 0.999).count();
    MicStats {
        secs: samples.len() as f32 / RATE as f32,
        peak_db: db(peak),
        speech_db: db(pct(0.9)),
        noise_db: db(pct(0.1)),
        clipped_pct: 100.0 * clipped as f32 / samples.len().max(1) as f32,
        wav,
    }
}

fn write_wav(samples: &[f32]) -> Result<String> {
    let dir = nurvoice_base::paths::runtime_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("nurvoice-mictest.wav");
    let spec = hound::WavSpec { channels: 1, sample_rate: RATE, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    // the test recording is the user's voice: readable by the owner only
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
    let file = open.open(&path)?;
    // mode() only applies to a new file; an older one may still be 0644
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    let mut w = hound::WavWriter::new(std::io::BufWriter::new(file), spec)?;
    for s in samples {
        w.write_sample((s.clamp(-1.0, 1.0) * 32767.0) as i16)?;
    }
    w.finalize()?;
    Ok(path.to_string_lossy().into_owned())
}

/// Snapshot for the Status request.
pub type SharedStatus = Arc<Mutex<StatusInfo>>;

/// The live levels of a running gespräch (microphone, the other side's
/// current capture), for `MeetingLevels`; None while none runs. Read only
/// when someone asks, so a gespräch costs no extra wakeups.
pub type SharedLevels = Arc<Mutex<Option<[Arc<AtomicU32>; 2]>>>;

/// A name as the user typed it: None when blank.
fn my_name(name: &str) -> Option<String> {
    Some(name.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|n| !n.is_empty())
}

/// Keys for `paste_keys` on this system; unknown values fall back to Ctrl+V.
pub fn paste_chord(name: &str) -> &'static [Key] {
    nurvoice_base::paste::keys(name)
}

/// Whether a dictation's text is typed into the focused window: only the
/// hotkey's. The phone's (`remote`) goes into the clipboard alone, so a
/// device on the network never types into whatever window has the focus.
fn pastes(remote: bool) -> bool {
    !remote
}

/// How much of a text a notification shows.
const NOTICE_CHARS: usize = 200;

/// The start of `text` for a notification: enough to recognise it. The
/// whole text is in the app; a notification stays in the desktop's history
/// and may show on a locked screen.
fn notice(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(NOTICE_CHARS) {
        Some((cut, _)) => format!("{}…", text[..cut].trim_end()),
        None => text.to_string(),
    }
}

/// `text` as it goes to the clipboard and from there into whatever window
/// has the focus: without control characters other than line break and tab.
/// Speech has none; a replacement rule or a model could bring one, and in a
/// terminal an escape sequence ends the bracketed paste and runs what follows.
/// The characters that change the direction of the text or cannot be seen go
/// as well: with them a pasted line reads differently from what it is. The
/// Unicode line and paragraph separators become the line break they are.
/// The zero-width joiners stay: Persian, Hindi and emoji are written with them.
fn typed(text: &str) -> std::borrow::Cow<'_, str> {
    let breaks = |c: char| matches!(c, '\u{2028}' | '\u{2029}');
    let bad = |c: char| {
        (c.is_control() && c != '\n' && c != '\t')
            || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{061c}' | '\u{200e}' | '\u{200f}')
            || matches!(c, '\u{200b}' | '\u{2060}' | '\u{feff}')
    };
    if !text.contains(|c| bad(c) || breaks(c)) {
        return text.into();
    }
    text.chars().filter(|&c| !bad(c)).map(|c| if breaks(c) { '\n' } else { c }).collect::<String>().into()
}

/// A transcript that another device made, as it is taken in here: its text
/// and each segment's cleaned by [`typed`], so what a peer sends back reads
/// as a local text does.
fn clean_placed(t: &mut nurvoice_base::asr_proto::Transcript) {
    t.text = typed(&t.text).into_owned();
    for seg in &mut t.segments {
        seg.text = typed(&seg.text).into_owned();
    }
}

/// Pause between setting the clipboard and the paste keys.
const PASTE_MARGIN_MS: u64 = 10;

/// Paste into the focused window once the user has let go of the chord's
/// modifiers (otherwise Ctrl+V would arrive as Ctrl+Alt+V). A refused paste
/// comes back as `Ev::PasteBlocked`; other failures are only logged.
fn paste_later(paster: Arc<Mutex<Box<dyn Paster>>>, keys: &'static [Key], events: Sender<Ev>) {
    thread::spawn(move || {
        let start = std::time::Instant::now();
        while MODIFIERS_HELD.load(Ordering::Relaxed) > 0 && start.elapsed() < Duration::from_secs(3) {
            thread::sleep(Duration::from_millis(5));
        }
        // the clipboard tool returns once the selection is set (wl-copy does;
        // measured in a nested KWin); a short margin before the keys stays
        thread::sleep(Duration::from_millis(PASTE_MARGIN_MS));
        if let Err(e) = paster.lock().unwrap().paste(keys) {
            log::warn!("paste: {e}");
            if let Some(b) = e.downcast_ref::<PasteBlocked>() {
                let _ = events.send(Ev::PasteBlocked(b.0.clone()));
            }
        }
    });
}

// ---------------------------------------------------------------- worker

enum ActiveJob {
    Dictation(Vec<Station>),
    Local(i64),
    Node(nurvoice_node::Progress),
}

struct Worker {
    active: Option<ActiveJob>,
    transcribing: bool,
    cfg: Config,
    archive: Archive,
    replacer: Replacer,
    /// The running child and what it was started for.
    asr: Option<(ChildSpec, bool, AsrProcess)>,
    background: bool,
    events: Sender<Ev>,
    status: SharedStatus,
    hub: Arc<Hub>,
    /// Stops the running non-dictation job when a dictation needs the GPU.
    long_job: AbortSignal,
    /// The dictation's text went to the control loop already; what follows
    /// (storing the transcript) no longer decides its JobDone.
    delivered: bool,
    /// A dictation is being recorded: the model it was loaded for stays
    /// loaded however long the user speaks (the control loop sets it).
    dictating: Arc<AtomicBool>,
}

fn uses_gpu(spec: &ChildSpec) -> bool {
    spec.on_gpu() && AsrProcess::child_path(spec).is_ok_and(|path| !nurvoice_gpu::cpu_only(&path))
}

impl Worker {
    fn mark(&mut self, reason: Reason) {
        match &mut self.active {
            Some(ActiveJob::Dictation(events)) => events.push(Station::now(reason)),
            Some(ActiveJob::Local(id)) => self.archive.stations(*id, &[Station::now(reason)]),
            Some(ActiveJob::Node(progress)) => progress.mark(reason),
            None => (),
        }
    }

    /// The child for the configured model.
    fn asr(&mut self) -> Result<&mut AsrProcess> {
        self.asr_for(&self.cfg.asr_child())
    }

    /// The child for `spec`; a child holding another model is ended first,
    /// since one process holds one model.
    fn asr_for(&mut self, spec: &ChildSpec) -> Result<&mut AsrProcess> {
        self.asr_with_load(spec).map(|(child, _)| child)
    }

    fn asr_with_load(&mut self, spec: &ChildSpec) -> Result<(&mut AsrProcess, Option<Duration>)> {
        let mut load = None;
        // Change priority only after the cancellation and dictation checks.
        // An unprivileged process cannot undo nice(10) on a cached child.
        if self.asr.as_ref().is_some_and(|(s, background, _)| s != spec || *background != self.background) {
            self.unload("for another model or priority");
        }
        if self.asr.is_none() {
            self.mark(Reason::Loading);
            self.status.lock().unwrap().asr_loading = true;
            self.hub.status_changed();
            let loaded = AsrProcess::spawn_for(spec, self.background).and_then(|mut p| {
                if let Some(t) = p.preload()? {
                    load = Some(t);
                    if let Some(ActiveJob::Node(progress)) = &self.active {
                        progress.model_loaded(t);
                    }
                    log::info!("model {} loaded in {t:.2?} (worker pid {}, {:?})", spec.model_name(), p.pid(), p.caps());
                }
                Ok(p)
            });
            let mut st = self.status.lock().unwrap();
            st.asr_loading = false;
            match &loaded {
                Ok(p) => {
                    st.asr_model = Some(spec.model_name());
                    st.asr_caps = p.caps();
                    st.asr_error = None;
                    let _ = self.events.send(Ev::ModelLoaded);
                }
                Err(e) => st.asr_error = Some(format!("{e:#}")),
            }
            drop(st);
            self.hub.status_changed();
            self.asr = Some((spec.clone(), self.background, loaded?));
        }
        if !self.transcribing {
            self.mark(Reason::Transcribing);
            self.transcribing = true;
        }
        Ok((&mut self.asr.as_mut().unwrap().2, load))
    }

    /// Ends the child (frees its memory); `why` goes to the log.
    fn unload(&mut self, why: &str) {
        if let Some((spec, _, p)) = self.asr.take() {
            drop(p);
            log::info!("model {} unloaded {why}", spec.model_name());
        }
        let mut st = self.status.lock().unwrap();
        let was = st.asr_model.take().is_some();
        st.asr_caps = None;
        drop(st);
        if was {
            self.hub.status_changed();
        }
    }

    fn finish_dictation(&mut self, id: i64, result: Result<String>) {
        // Release the caller before any diagnostic write, including
        // failures. DictationFiled keeps the scheduler off this row.
        let delivered = std::mem::take(&mut self.delivered);
        if let Err(e) = result {
            if !delivered {
                let _ = self.events.send(Ev::JobDone { id, short: true, result: Err(format!("{e:#}")) });
                self.unload("after an error");
            }
            log::error!("dictation {id}: {e:#}");
            self.mark(Reason::Failed);
            let _ = self.archive.set_status(id, Status::Failed);
        }
        if let Some(ActiveJob::Dictation(events)) = self.active.take() {
            self.archive.stations(id, &events);
        }
        let _ = self.events.send(Ev::DictationFiled(id));
    }

    fn run(mut self, jobs: Receiver<Job>) {
        let unload_after = Duration::from_secs(self.cfg.unload_after_secs);
        loop {
            let job = if self.asr.is_some() {
                match jobs.recv_timeout(unload_after) {
                    Ok(j) => j,
                    Err(RecvTimeoutError::Timeout) => {
                        if !self.dictating.load(Ordering::Relaxed) {
                            self.unload(&format!("after {unload_after:?} idle"));
                        }
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            } else {
                match jobs.recv() {
                    Ok(j) => j,
                    Err(_) => return,
                }
            };
            self.transcribing = false;
            self.active = match &job {
                Job::Transcribe { short: true, .. } => Some(ActiveJob::Dictation(Vec::new())),
                Job::Transcribe { id, .. } => Some(ActiveJob::Local(*id)),
                Job::External(w, _) => Some(ActiveJob::Node(w.progress.clone())),
                _ => None,
            };
            self.background = match &job {
                Job::Transcribe { short, .. } => !short,
                Job::External(work, _) => work.class != JobClass::Dictation,
                Job::Preload | Job::Probe { .. } => false,
                Job::Unload { .. } | Job::ShortFailed(_) => self.background,
            };
            match job {
                Job::Preload => {
                    if let Err(e) = self.asr() {
                        log::error!("preload: {e:#}");
                        self.unload("after a failed load");
                    }
                }
                Job::Unload { then } => {
                    // the idle timer may have unloaded it already; either way the GPU is free now
                    let was = if self.asr.is_some() { "unloaded" } else { "was not loaded" };
                    self.unload("for a local AI model");
                    log::info!("GPU free for a local AI model: speech model {was}");
                    if let Some((notes, id)) = then {
                        notes.send(id);
                    }
                }
                Job::Transcribe { id, samples, params, short, child } => {
                    if !short {
                        self.long_job.begin();
                    }
                    let result = self.transcribe(id, samples, &params, short, child);
                    self.long_job.end();
                    if short {
                        self.finish_dictation(id, result);
                        continue;
                    }
                    let result = match result {
                        Ok(text) => {
                            self.mark(Reason::Done);
                            Ok(text)
                        }
                        Err(e) if e.is::<Aborted>() => {
                            // a dictation needs the GPU; this one goes back to the queue
                            log::info!("transcription {id} aborted, back in the queue");
                            self.archive.stations(id, &[Station::now(Reason::Retry), Station::now(Reason::Queued)]);
                            let _ = self.archive.set_status(id, Status::Queued);
                            Err("aborted".into())
                        }
                        Err(e) => {
                            log::error!("transcribe {id}: {e:#}");
                            // a dead or confused worker is replaced on the next job
                            self.unload("after an error");
                            self.mark(Reason::Failed);
                            let _ = self.archive.set_status(id, Status::Failed);
                            Err(format!("{e:#}"))
                        }
                    };
                    let ok = result.is_ok();
                    if self.events.send(Ev::JobDone { id, short, result }).is_ok() && ok {
                        self.mark(Reason::Delivered);
                    }
                }
                Job::ShortFailed(error) => {
                    let _ = self.events.send(Ev::JobDone { id: 0, short: true, result: Err(error) });
                }
                Job::Probe { samples, params, reply } => {
                    let params = self.cfg.asr_child().fit_language(&params);
                    let result = self
                        .asr()
                        .and_then(|asr| asr.transcribe(&samples, &params, None))
                        .map(|raw| self.replacer.apply(&raw.text))
                        .map_err(|e| format!("{e:#}"));
                    if result.is_err() {
                        self.unload("after an error");
                    }
                    let _ = reply.send(result);
                }
                Job::External(work, abort) => {
                    let id = work.id;
                    let spec = work.child.unwrap_or_else(|| self.cfg.asr_child());
                    let params = spec.fit_language(&work.params);
                    let voiced = match work.by_voice {
                        true => self.transcribe_by_voice(&format!("node job {id}"), &work.samples, &spec, &params, Some(&abort)),
                        false => Ok(None),
                    };
                    // Switching children is not interruptible. The key may have
                    // gone down since dispatch, or the caller may have left.
                    let dictating = self.dictating.load(Ordering::Relaxed);
                    // A local retranscription can replace the warm child
                    // between model_ready and dispatch. Never load a model
                    // just to run the benchmark.
                    let stale_benchmark = work.progress.benchmark_model().is_some_and(|name| {
                        name != spec.model_name() || self.asr.as_ref().is_none_or(|(loaded, ..)| *loaded != spec)
                    });
                    let result = match voiced {
                        Ok(Some(t)) => Ok(t),
                        Ok(None) if stale_benchmark || work.reply.is_closed() || abort.requested() || dictating => Err(Aborted.into()),
                        Ok(None) => self.asr_for(&spec).and_then(|asr| asr.transcribe(&work.samples, &params, Some(&abort))),
                        Err(e) => Err(e),
                    };
                    let interrupted = (dictating || abort.requested()) && !abort.cancelled();
                    abort.end();
                    let result = match result {
                        Ok(mut raw) => {
                            work.progress.computed(raw.elapsed);
                            drop_unheard(&mut raw, &work.samples);
                            raw.text = self.replacer.apply(&raw.text);
                            for s in &mut raw.segments {
                                s.text = self.replacer.apply(&s.text);
                            }
                            log::info!("node job {id}: {:.1} s audio in {:.2?}", work.samples.len() as f32 / RATE as f32, raw.elapsed);
                            Ok(raw)
                        }
                        Err(e) if e.is::<Aborted>() && (!interrupted || work.reply.is_closed()) => Err(NodeFailure::Cancelled),
                        Err(e) if e.is::<Aborted>() => {
                            log::info!("node job {id} yielded to a dictation");
                            Err(NodeFailure::Dictation)
                        }
                        Err(e) => {
                            log::error!("node job {id}: {e:#}");
                            self.unload("after an error");
                            Err(NodeFailure::Failed(format!("{e:#}")))
                        }
                    };
                    if let Some(p) = work.phone
                        && !matches!(result, Err(NodeFailure::Dictation))
                    {
                        let filed = result.as_ref().ok().map(|raw| PhoneResult {
                            recording: p.recording,
                            timeline: work.progress.timeline(),
                            job: p.job,
                            raw: raw.clone(),
                            params: params.clone(),
                            model: spec.model_name(),
                        });
                        let _ = self.events.send(Ev::PhoneDone { hash: p.hash, filed });
                    }
                    let _ = work.reply.send(result);
                    let _ = self.events.send(Ev::NodeDone(id));
                }
            }
        }
    }

    fn transcribe(
        &mut self,
        id: i64,
        samples: Option<Vec<f32>>,
        params: &AsrParams,
        short: bool,
        child: Option<ChildSpec>,
    ) -> Result<String> {
        // a dictation is done in a moment: its row stays queued meanwhile
        // (what a crash would leave anyway), one write less on the way
        if !short {
            self.archive.set_status(id, Status::Transcribing)?;
        }
        let mut samples = samples;
        let mut by_voice = false;
        if samples.is_none() && self.archive.kind(id)? == Kind::Meeting {
            // a phone beside the PC is a second microphone: laid over the first
            let tracks = crate::align::lay_phone_over(self.archive.load_tracks(id)?, &self.archive.track_offsets(id)?);
            if tracks.len() >= 2 {
                return self.transcribe_meeting(id, tracks, params, child);
            }
            // one track hears everyone (a phone on the table): told apart by voice
            by_voice = true;
            samples = tracks.into_iter().next().map(|(_, s)| s);
        }
        let samples = match samples {
            Some(s) => s,
            None => self.archive.load_audio(id)?,
        };
        if let Some(spec) = &child && spec.model_name() != self.cfg.model_name()
            && let Some(book) = crate::place::local_speeds()
        {
            book.select_backend(&spec.model_name(), uses_gpu(spec));
        }
        let spec = child.unwrap_or_else(|| self.cfg.asr_child());
        let params = &spec.fit_language(params);
        let model = spec.model_name();
        let abort = (!short).then(|| self.long_job.clone());
        let voiced = match by_voice {
            true => self.transcribe_by_voice(&format!("gespräch {id}"), &samples, &spec, params, abort.as_ref())?,
            false => None,
        };
        let mut placed_model = None;
        let mut raw = match voiced {
            Some(t) => t,
            None => match self.place(id, &spec, &samples, params, short, abort.as_ref())? {
                Some((t, m)) => {
                    placed_model = Some(m).filter(|m| !m.is_empty());
                    t
                }
                None => self.run_local(&spec, &samples, params, abort.as_ref())?,
            },
        };
        let dropped = drop_unheard(&mut raw, &samples);
        if dropped > 0 {
            log::info!("{id}: {dropped} segment(s) without audible speech dropped");
        }
        let text = self.replacer.apply(&raw.text);
        if short {
            // the dictation waits for the text; the archive can have it a moment later
            self.mark(Reason::Done);
            if self.events.send(Ev::JobDone { id, short, result: Ok(text.clone()) }).is_ok() {
                self.mark(Reason::Delivered);
            }
            self.delivered = true;
            // tests/e2e-dictation-once.sh widens the gap before the row is filed
            if let Some(ms) = std::env::var("NURVOICE_TEST_FILING_DELAY_MS").ok().and_then(|v| v.parse().ok()) {
                thread::sleep(Duration::from_millis(ms));
            }
        }
        let model = placed_model.unwrap_or(model);
        self.archive.add_transcript(id, &model, params, &raw, &text)?;
        log::info!("transcribed {id} ({:.1} s audio) in {:.2?}", samples.len() as f32 / RATE as f32, raw.elapsed);
        Ok(text)
    }

    /// A faster device of the user does the job when the placement says so
    /// ([`crate::place`]): its transcript and the model it ran. `None`: run
    /// it here. A hotkey dictation goes only when `node.place_dictation` is
    /// not off (the text comes back, is cleaned by [`typed`] as a local one
    /// is when pasted, and is typed here), and never audio the share mode
    /// keeps on this PC. A dictation goes only to a peer whose key the route
    /// proves and the list has as a full member; see [`crate::place`].
    fn place(
        &mut self,
        id: i64,
        spec: &ChildSpec,
        samples: &[f32],
        params: &AsrParams,
        short: bool,
        abort: Option<&AbortSignal>,
    ) -> Result<Option<(nurvoice_base::asr_proto::Transcript, String)>> {
        if (short && self.cfg.node.place_dictation == Some(false)) || !self.archive.may_place(id) {
            return Ok(None);
        }
        let Some(placer) = crate::place::installed() else { return Ok(None) };
        let model = spec.model_name();
        let job = crate::place::PlaceJob {
            samples,
            params,
            model: &model,
            short,
            loaded: self.asr.as_ref().is_some_and(|(s, ..)| s == spec),
            abort,
        };
        Ok(match placer.place(&job)? {
            crate::place::Placement::Local => None,
            crate::place::Placement::Remote(mut p) => {
                log::info!("transcribed on {} in {:.2?}", p.node, p.transcript.elapsed);
                // text from another device is cleaned like any text that is pasted here
                clean_placed(&mut p.transcript);
                Some((p.transcript, p.model))
            }
        })
    }

    /// The transcription on this PC, which also teaches the placement how
    /// fast it is.
    fn run_local(&mut self, spec: &ChildSpec, samples: &[f32], params: &AsrParams, abort: Option<&AbortSignal>) -> Result<nurvoice_base::asr_proto::Transcript> {
        let (child, load) = self.asr_with_load(spec)?;
        let raw = child.transcribe(samples, params, abort)?;
        if let Some(book) = crate::place::local_speeds() {
            book.record_own(&spec.model_name(), samples.len() as f64 / RATE as f64, raw.elapsed, load, nurvoice_sync::now_ms());
        }
        Ok(raw)
    }

    /// One track as segments with its raw text and the time it took: whole,
    /// or with `runs` given piece by piece (each run padded a little, its
    /// segments moved to their place on the track).
    fn transcribe_track(
        &mut self,
        spec: &ChildSpec,
        samples: &[f32],
        params: &AsrParams,
        abort: Option<&AbortSignal>,
        runs: &[mtg::Run],
    ) -> Result<(Vec<nurvoice_base::asr_proto::Segment>, String, Duration)> {
        use nurvoice_base::asr_proto::Segment;
        let at = |ms: i64| ((ms.max(0) as usize) * RATE as usize / 1000).min(samples.len());
        let whole = [mtg::Run { start_ms: 0, end_ms: samples.len() as i64 * 1000 / RATE as i64, speaker: 0 }];
        let (pieces, pad) = if runs.is_empty() { (&whole[..], 0) } else { (runs, RUN_PAD_MS) };
        let (mut segs, mut texts, mut took) = (Vec::new(), Vec::new(), Duration::ZERO);
        for r in pieces {
            let (a, b) = (at(r.start_ms - pad), at(r.end_ms + pad));
            if b <= a {
                continue;
            }
            let off = a as i64 * 1000 / RATE as i64;
            let raw = self.asr_for(spec)?.transcribe(&samples[a..b], params, abort)?;
            took += raw.elapsed;
            let text = raw.text.trim().to_string();
            if raw.segments.is_empty() {
                // an engine without timestamps: the piece as one segment
                if !text.is_empty() {
                    let mut seg = Segment::new(off, b as i64 * 1000 / RATE as i64, text.clone());
                    seg.speaker = (!runs.is_empty()).then_some(r.speaker);
                    segs.push(seg);
                }
            } else {
                // a run is one voice: its segments carry it (whole: untouched)
                let voice = (!runs.is_empty()).then_some(r.speaker);
                segs.extend(raw.segments.into_iter().map(|s| Segment {
                    start_ms: s.start_ms + off,
                    end_ms: s.end_ms + off,
                    speaker: voice.or(s.speaker),
                    ..s
                }));
            }
            if !text.is_empty() {
                texts.push(text);
            }
        }
        Ok((segs, texts.join(" "), took))
    }

    /// Who speaks when on the other track of gespräch `id`: what an earlier
    /// version stored, else `separate_speakers`; the bool says it is new.
    fn speaker_turns(&mut self, id: i64, other: &[f32]) -> Result<Option<(Vec<nurvoice_base::asr_proto::Segment>, bool)>> {
        if let Some(t) = self.archive.speaker_turns(id)? {
            return Ok(Some((t, false)));
        }
        Ok(self.separate_speakers(&format!("gespräch {id}"), other, Some(&self.long_job))?.map(|t| (t, true)))
    }

    /// Who speaks when in `samples` (`what` names them in the log): the
    /// speaker separation in a child of its own, which ends right
    /// afterwards. None without the model or when it fails (the track then
    /// keeps one label); an abort for a dictation is passed on.
    fn separate_speakers(&self, what: &str, samples: &[f32], abort: Option<&AbortSignal>) -> Result<Option<Vec<nurvoice_base::asr_proto::Segment>>> {
        let Some(spec) = self.cfg.speaker_child() else {
            log::info!("{what}: no speaker model at {}, one label for all voices", self.cfg.speaker_model.display());
            return Ok(None);
        };
        let secs = samples.len() as f32 / RATE as f32;
        let t0 = Instant::now();
        let mut child = match AsrProcess::spawn_for(&spec, self.background) {
            Ok(c) => c,
            Err(e) => {
                log::warn!("speaker separation of {what}: {e:#}");
                return Ok(None);
            }
        };
        let pid = child.pid();
        log::info!("separating the speakers of {what} ({secs:.1} s) in process {pid}");
        let result = child.transcribe(samples, &AsrParams::default(), abort);
        // the model is not kept: the process ends here and frees its memory
        drop(child);
        match result {
            Ok(t) => {
                let mut voices: Vec<u32> = t.segments.iter().filter_map(|s| s.speaker).collect();
                voices.sort();
                voices.dedup();
                log::info!(
                    "speakers of {what}: {} voice(s), {} segment(s) in {:.2?}; process {pid} ended",
                    voices.len(),
                    t.segments.len(),
                    t0.elapsed()
                );
                Ok(Some(t.segments))
            }
            Err(e) if e.is::<Aborted>() => {
                log::info!("speaker separation of {what} aborted; process {pid} ended");
                Err(e)
            }
            Err(e) => {
                log::warn!("speaker separation of {what} failed: {e:#}; one label for all voices");
                Ok(None)
            }
        }
    }

    /// A gespräch on one track (a phone on the table hears everyone): who
    /// speaks when first, then each voice's runs on their own, every segment
    /// with its voice (`mtg::number_voices`: 0, 1, … in the order they first
    /// speak). None when the separation found fewer than two voices or
    /// could not run: the caller transcribes the track whole as before.
    fn transcribe_by_voice(
        &mut self,
        what: &str,
        samples: &[f32],
        spec: &ChildSpec,
        params: &AsrParams,
        abort: Option<&AbortSignal>,
    ) -> Result<Option<nurvoice_base::asr_proto::Transcript>> {
        let Some(turns) = self.separate_speakers(what, samples, abort)? else {
            return Ok(None);
        };
        let runs = mtg::speaker_runs(&turns);
        if runs.is_empty() {
            return Ok(None);
        }
        let (segs, _, elapsed) = self.transcribe_track(spec, samples, params, abort, &runs)?;
        let mut segs = mtg::snap_to_sound(segs, samples, RATE);
        mtg::number_voices(&mut segs);
        let text = segs.iter().map(|s| s.text.trim()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" ");
        Ok(Some(nurvoice_base::asr_proto::Transcript { text, segments: segs, elapsed }))
    }

    /// A gespräch: microphone and other side transcribed on their own,
    /// echoes of the loudspeaker dropped from the microphone, both merged in
    /// time order with the speakers' names ("[00:12] Ich: ..."). The voices
    /// of the other side are told apart when the speaker model is there.
    fn transcribe_meeting(
        &mut self,
        id: i64,
        tracks: Vec<(Source, Vec<f32>)>,
        params: &AsrParams,
        child: Option<ChildSpec>,
    ) -> Result<String> {
        let mut info = self.archive.meeting(id)?.unwrap_or_default();
        let lang = Some(self.cfg.ui_language_code());
        let me = mtg::my_label(info.me.as_deref(), lang.as_deref());
        let others = mtg::others_label(&info.others, lang.as_deref());
        let spec = child.unwrap_or_else(|| self.cfg.asr_child());
        let params = &spec.fit_language(params);
        let model = spec.model_name();
        let abort = Some(self.long_job.clone());
        // who speaks when on the other side first: with several voices that
        // track is transcribed voice by voice (mtg::speaker_runs)
        let turns = match tracks.get(1) {
            Some((_, samples)) => self.speaker_turns(id, samples)?,
            None => None,
        };
        let runs = turns.as_ref().map(|(t, _)| mtg::speaker_runs(t)).unwrap_or_default();
        let mut sides: Vec<Vec<nurvoice_base::asr_proto::Segment>> = Vec::new();
        let mut raw_texts = Vec::new();
        let mut elapsed = Duration::ZERO;
        let mut secs = 0.0;
        for (k, (_, samples)) in tracks.iter().take(2).enumerate() {
            let pieces = if k == 1 && !runs.is_empty() { runs.clone() } else { vec![] };
            let (mut segs, text, took) = self.transcribe_track(&spec, samples, params, abort.as_ref(), &pieces)?;
            segs = mtg::snap_to_sound(segs, samples, RATE);
            for seg in &mut segs {
                seg.text = self.replacer.apply(&seg.text);
            }
            sides.push(segs);
            raw_texts.push(text);
            elapsed += took;
            secs = f32::max(secs, samples.len() as f32 / RATE as f32);
        }
        let other = sides.pop().unwrap_or_default();
        let mic = sides.pop().unwrap_or_default();
        let (mic, echoes) = mtg::drop_echoes(mic, &other);
        let mut segs = mtg::merge(mic, other, &me, &others);
        let voices = turns.as_ref().map(|(t, _)| mtg::separate(&mut segs, t)).unwrap_or_default();
        // names given to the voices before (an earlier version) stay with them
        let voices: Vec<mtg::Voice> = voices
            .into_iter()
            .enumerate()
            .map(|(i, v)| mtg::Voice { name: info.voices.get(i).and_then(|o| o.name.clone()), ..v })
            .collect();
        if voices != info.voices {
            info.voices = voices;
            self.archive.set_meeting(id, &info)?;
        }
        mtg::relabel(&mut segs, &info, lang.as_deref());
        let text = mtg::render(&segs);
        let raw_text = format!("{me}: {}\n\n{others}: {}", raw_texts[0], raw_texts.get(1).map_or("", |s| s.as_str()));
        let version = crate::archive::Version {
            raw_text: &raw_text,
            text: &text,
            segments: serde_json::to_string(&segs)?,
            elapsed_ms: elapsed.as_millis() as i64,
            words: &mtg::plain(&segs),
            speakers: turns.as_ref().map(|(t, _)| serde_json::to_string(t)).transpose()?,
        };
        self.archive.add_version(id, &model, params, &version)?;
        log::info!(
            "transcribed gespräch {id} (two tracks of {secs:.1} s) in {elapsed:.2?}: {} segment(s), {echoes} echo(es) of the loudspeaker dropped, {} voice(s) told apart on the other side{}",
            segs.len(),
            info.voices.len(),
            if turns.as_ref().is_some_and(|(_, new)| !new) { " (speakers of an earlier version)" } else { "" }
        );
        Ok(text)
    }
}

/// Drops the segments of a schnipsel or memo nobody can have said
/// (`meeting::snap_to_sound`: no sound, or a stock line like "Vielen Dank."
/// over the fading end) and builds the text again from the rest; how many
/// went. An engine without segments keeps its text.
fn drop_unheard(raw: &mut nurvoice_base::asr_proto::Transcript, samples: &[f32]) -> usize {
    let before = raw.segments.len();
    raw.segments = mtg::snap_to_sound(std::mem::take(&mut raw.segments), samples, RATE);
    let dropped = before - raw.segments.len();
    if dropped > 0 {
        raw.text = raw.segments.iter().map(|s| s.text.trim()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" ");
    }
    dropped
}

/// What the recording overlay shows. Recording beats transcribing: a new
/// dictation may start while the last one is transcribed. `long` is a memo or
/// the microphone of a gespräch. A microphone test shows as well, so nobody
/// records through the daemon without the dot on screen. `tapped` is a
/// dictation that was only tapped and still records, while a second tap may
/// still turn it into the memo: its pill stays, so a double tap shows one
/// pill that becomes the memo instead of a dictation pill that blinks off and
/// on again.
fn overlay_state(
    short: Option<&Recording>,
    tapped: Option<&Recording>,
    short_pending: usize,
    long: Option<&Recording>,
    mic_test: Option<&Recording>,
) -> overlay::State {
    let long = long.or(mic_test);
    match (short.or(tapped.filter(|_| long.is_none())), long) {
        (Some(r), _) => overlay::State::Recording { level: r.level.clone(), memo: false },
        (None, _) if short_pending > 0 => overlay::State::Transcribing,
        (None, Some(r)) => overlay::State::Recording { level: r.level.clone(), memo: true },
        (None, None) => overlay::State::Hidden,
    }
}

/// The daemon keeps a tapped dictation this much longer than the chord's
/// double-tap window, so a second press still in time is never late because
/// of the way through the event channels.
const TAP_WINDOW_SLACK_MS: u64 = 150;

/// A memo with less audio than this ends unsaved, like a tapped schnipsel:
/// nothing was said in it.
const MEMO_MIN_MS: u64 = 300;

// ---------------------------------------------------------------- sounds

/// The sound for a hotkey action. Start sounds play before the capture
/// opens, so they come with the key press; one that reaches the microphone
/// through the speakers stays in the recording (a gespräch's desktop track
/// leaves NurVoice out), since muting the start of a recording would cut into a first
/// word spoken with the press. Stop sounds play after the capture closed, so
/// they are not recorded. `kept` is false for a schnipsel or memo too short to keep.
/// A dropped tap stays silent: it may be the first half of a double tap.
fn action_sound(action: Action, kept: bool) -> Option<Sound> {
    match action {
        Action::Start(Target::Snippet) | Action::Convert(_, Target::Snippet) => Some(Sound::SnippetStart),
        Action::Stop(Target::Snippet) if kept => Some(Sound::SnippetStop),
        Action::Start(Target::Memo) | Action::Convert(_, Target::Memo) => Some(Sound::MemoStart),
        Action::Stop(Target::Memo) if kept => Some(Sound::MemoStop),
        Action::Stop(Target::Snippet | Target::Memo) => Some(Sound::Cancel),
        Action::Start(Target::Meeting) | Action::Convert(_, Target::Meeting) => Some(Sound::MeetingStart),
        Action::Stop(Target::Meeting) => Some(Sound::MeetingStop),
        Action::Keep(_) | Action::Nothing => None,
    }
}

/// The sound for a finished transcription. A memo or gespräch only chimes
/// when someone waits for it (transcribed at once or asked for); the ones
/// the idle GPU works through stay quiet.
fn result_sound(short: bool, result: &Result<String, String>, waited_for: bool) -> Option<Sound> {
    match result {
        Ok(text) if short && text.trim().is_empty() => Some(Sound::Cancel),
        Ok(_) if short => Some(Sound::Pasted),
        Ok(_) => waited_for.then_some(Sound::Done),
        Err(e) if e == "aborted" => None,
        Err(_) => Some(Sound::Error),
    }
}

/// Whether a finished transcription goes to the clipboard too: a memo
/// (not a gespräch) someone waits for, with `memo_clipboard` on. One the idle
/// GPU transcribes later must not replace the clipboard behind the user's
/// back, and neither does a re-transcription from the app.
fn copy_memo(kind: Kind, enabled: bool, waited_for: bool, retranscribed: bool, result: &Result<String, String>) -> bool {
    enabled && kind == Kind::Memo && waited_for && !retranscribed && result.as_ref().is_ok_and(|t| !t.trim().is_empty())
}

// ---------------------------------------------------------------- control

pub struct Service {
    access: Access,
    cfg: Config,
    archive: Archive,
    /// writes memos and gespräche to disk while they run; declared before
    /// `store` so it is dropped (and hands its last recording over) first
    spool: Spool,
    store: Store,
    audio: Box<dyn AudioBackend>,
    jobs: Sender<Job>,
    long_job: AbortSignal,
    status: SharedStatus,
    /// pushes status, recordings and levels to subscribed clients
    hub: Arc<Hub>,
    short: Option<Recording>,
    long: Option<Recording>,
    /// the spool of `long`
    long_spool: Option<spool::Key>,
    /// gespräch: microphone and the other side, stored as two tracks
    meeting: Option<Meeting>,
    /// the level handles of `meeting`, shared with the IPC handler
    levels: SharedLevels,
    /// Names of the other side per source; saved by the store thread.
    names: NameMemory,
    /// the hotkeys in use; the messages name them
    bindings: Bindings,
    /// turns hotkey events into actions (double tap, stop by press)
    dispatch: Dispatch,
    mic_test: Option<Recording>,
    /// A tapped dictation, still recording, and the end of its double-tap
    /// window: a second press makes it the memo (`Action::Convert`), else it
    /// is discarded then. The pill stays meanwhile (`overlay_state`).
    tapped: Option<(Recording, Instant)>,
    /// Dictations sent to the worker whose result has not come back yet.
    short_pending: usize,
    /// Dictations whose text went out while their transcript is still on
    /// its way into the archive, where the row waits as queued meanwhile:
    /// the queue passes them over, or it would transcribe them again.
    filing: HashSet<i64>,
    /// Tells the worker a dictation is being recorded (see `Worker::dictating`).
    dictating: Arc<AtomicBool>,
    overlay: Box<dyn OverlaySink>,
    /// virtual keyboard for `snippet_paste`; None when pasting is off
    paster: Option<Arc<Mutex<Box<dyn Paster>>>>,
    /// the control loop's own channel, for results that arrive from helper threads
    events: Sender<Ev>,
    clipboard: Box<dyn Clipboard>,
    notifier: Box<dyn Notifier>,
    sounds: Sounds,
    /// keeps the hotkey source alive
    _hotkeys: Box<dyn HotkeySource>,
    queued_running: Option<i64>,
    /// Once the GPU was idle long enough, the whole queue runs back to back.
    batch: bool,
    force_all: bool,
    forced: HashSet<i64>,
    /// parameters (and model) of a re-transcription, kept until it finishes;
    /// an aborted one resumes with them
    retranscribe: HashMap<i64, (AsrParams, Option<ChildSpec>)>,
    awake: crate::awake::Awake,
    keep_awake: Box<dyn KeepAwake>,
    gpu: Box<dyn GpuProbe>,
    asr_uses_gpu: bool,
    gate: nurvoice_gpu::Gate,
    /// The AI worker; None when AI notes are off.
    notes: Option<NotesHandle>,
    /// Local AI jobs waiting for the GPU queue, oldest first.
    notes_queue: VecDeque<i64>,
    /// Of those, the ones that run without waiting for an idle GPU.
    notes_forced: HashSet<i64>,
    /// The local AI job holding the GPU queue.
    notes_running: Option<i64>,
    /// Its load is our own as well.
    notes_load: Option<nurvoice_gpu::OwnRun>,
    /// The note folder; None when it is off. All its file work runs on its own thread.
    vault: Option<crate::vault::VaultHandle>,
    /// While `SetVault` swaps the folder: recordings that changed meanwhile,
    /// for the new folder.
    vault_switch: Option<Vec<i64>>,
    /// When the retention rule last ran (`prune_if_due`).
    pruned: Option<Instant>,
    /// The node API (crate::node) when it runs; it hears when a dictation
    /// holds the worker, so its jobs wait or yield.
    node: Option<nurvoice_node::Node>,
    /// What the node was told last.
    node_dictating: bool,
    /// Node jobs waiting for the worker, oldest first.
    node_jobs: VecDeque<NodeWork>,
    /// Audio of node jobs from the user's phone: `None` while queued or
    /// running, else when the job ended (`PHONE_AUDIO_WAIT`).
    phone_audio: HashMap<BlobHash, Option<Instant>>,
    /// The node job the worker has.
    node_running: Option<(u64, AbortSignal)>,
    /// One entry per dictation on its way through the worker, in order:
    /// where its text goes besides the clipboard (the phone that dictated).
    dictation_replies: VecDeque<Option<Sender<Result<String, String>>>>,
    /// The hotkeys start nothing (`Ev::SetPaused`).
    paused: bool,
}

fn dictation_active(short: Option<&Recording>, pending: usize) -> bool {
    short.is_some() || pending > 0
}

/// Admission is valid only for uninterrupted work. A game may have started
/// while the user was dictating, even if the worker has not replied yet.
fn yield_to_dictation(batch: &mut bool, short: Option<&Recording>, pending: usize) -> bool {
    let active = dictation_active(short, pending);
    if active {
        *batch = false;
    }
    active
}

impl Service {
    /// Starts the worker, then the platform's hotkeys, whose events go to `hotkeys`.
    /// `hub` gets every change of status, archive and levels; its status is
    /// the one the control loop and the worker keep.
    pub fn new(cfg: Config, access: Access, events: Sender<Ev>, hub: Arc<Hub>, mut platform: Platform, hotkeys: Sender<HotkeyEvent>) -> Result<Self> {
        let root = Archive::default_root();
        let watch = Some(hub.archive_watch());
        let open = || Archive::open(&root).map(|a| a.watched(watch.clone()));
        let archive = open()?;
        // on a thread of its own: a click never holds up a recording
        let clicked = hub.clone();
        platform.notifier.on_click(Arc::new(move |c: NoticeClick| {
            let hub = clicked.clone();
            let spawned = thread::Builder::new().name("open-app".into()).spawn(move || {
                let token = c.token.clone();
                hub.open_app(c.recording, c.token, || nurvoice_platform::tray::launch_app(c.recording, token.as_deref()));
            });
            if let Err(e) = spawned {
                log::warn!("opening the app: {e}");
            }
        }));
        // before anything records: what a new recording does about leaving this device
        archive.configure_sharing(access.share);
        if access.maintenance {
            archive.remove_partial_tracks();
        }
        let status = hub.status_handle();
        let (jobs_tx, jobs_rx) = channel();
        let long_job = AbortSignal::default();
        let dictating = Arc::new(AtomicBool::new(false));
        let events_for_notes = events.clone();
        let events_for_paste = events.clone();
        // before anything records: what an earlier run left in the spool
        let leftovers = if access.maintenance { spool::leftover_dirs(&root) } else { Vec::new() };
        let store = Store::spawn(open()?, jobs_tx.clone(), events.clone())?;
        let spool = {
            let tx = store.sender();
            let rule = open()?;
            Spool::spawn(&root, move || rule.exposed_by_mode(None), move |s| {
                if let Some(tx) = &tx {
                    let _ = tx.send(Save::Spooled(s));
                }
            })?
        };
        if !leftovers.is_empty() {
            store.save(Save::Recover(leftovers));
        }
        let worker = Worker {
            active: None,
            transcribing: false,
            cfg: cfg.clone(),
            archive: open()?,
            replacer: Replacer::new(&cfg.replacements)?,
            asr: None,
            background: false,
            events,
            status: status.clone(),
            hub: hub.clone(),
            long_job: long_job.clone(),
            delivered: false,
            dictating: dictating.clone(),
        };
        thread::Builder::new().name("asr".into()).spawn(move || worker.run(jobs_rx))?;
        let notes_events = events_for_notes;
        let notes = crate::notes::start_with(&cfg.ai, cfg.prompt_context(), open, move |id, result| {
            let _ = notes_events.send(Ev::NotesDone { id, result });
        })?;
        // a folder that cannot be created must not cost the dictation
        let vault = open().and_then(|a| crate::vault::start_with(&cfg, a)).unwrap_or_else(|e| {
            log::error!("note folder: {e:#}");
            None
        });
        let bindings = cfg.bindings()?;
        let dispatch = Dispatch::new(bindings);
        let names = archive.name_memory().unwrap_or_else(|e| {
            log::error!("remembered names: {e:#}");
            NameMemory::default()
        });
        let spec = cfg.asr_child();
        let asr_uses_gpu = uses_gpu(&spec);
        if cfg.gpu_wait == nurvoice_gpu::GpuWait::Idle && asr_uses_gpu {
            platform.gpu.start_history(cfg.gpu_policy().window);
        }
        if access.hotkeys {
            platform.hotkeys.start(hotkeys)?;
        }
        let sounds = Sounds::new(cfg.sounds, cfg.sound_volume, platform.sound);
        Ok(Self {
            access,
            cfg,
            archive,
            spool,
            store,
            audio: platform.audio,
            jobs: jobs_tx,
            long_job,
            status,
            levels: hub.levels(),
            hub,
            short: None,
            long: None,
            long_spool: None,
            meeting: None,
            names,
            bindings,
            dispatch,
            mic_test: None,
            tapped: None,
            short_pending: 0,
            filing: HashSet::new(),
            dictating,
            overlay: platform.overlay,
            awake: Default::default(),
            keep_awake: platform.awake,
            paster: platform.paster.map(|p| Arc::new(Mutex::new(p))),
            events: events_for_paste,
            clipboard: platform.clipboard,
            notifier: platform.notifier,
            sounds,
            _hotkeys: platform.hotkeys,
            queued_running: None,
            batch: false,
            force_all: false,
            forced: HashSet::new(),
            retranscribe: HashMap::new(),
            gpu: platform.gpu,
            asr_uses_gpu,
            gate: nurvoice_gpu::Gate::new(nurvoice_gpu::OwnLoad::shared()),
            notes: None,
            notes_queue: VecDeque::new(),
            notes_forced: HashSet::new(),
            notes_running: None,
            notes_load: None,
            vault,
            vault_switch: None,
            pruned: None,
            node: None,
            node_dictating: false,
            node_jobs: VecDeque::new(),
            phone_audio: HashMap::new(),
            node_running: None,
            dictation_replies: VecDeque::new(),
            paused: false,
        }
        .with_notes(notes)
        .with_vault_status())
    }

    /// The running node API, told about dictations from now on.
    pub fn with_node(mut self, node: Option<nurvoice_node::Node>) -> Self {
        if let Some(n) = &node {
            n.select_speed_backend(&self.cfg.model_name(), self.asr_uses_gpu);
        }
        self.node = node;
        self
    }

    /// Tells the node whether a dictation holds the worker (recording or
    /// waiting for its text); only changes are passed on.
    fn tell_node(&mut self) {
        let dictating = dictation_active(self.short.as_ref(), self.short_pending);
        if dictating != self.node_dictating {
            self.node_dictating = dictating;
            if let Some(n) = &self.node {
                n.set_dictation_active(dictating);
            }
        }
    }

    /// The note folder as it runs now, for the status.
    fn with_vault_status(self) -> Self {
        self.vault_status();
        self
    }

    fn vault_status(&self) {
        let dir = match &self.vault {
            Some(v) => v.root().to_path_buf(),
            None => self.cfg.vault_root(),
        };
        self.status.lock().unwrap().vault = Some(nurvoice_base::ipc::VaultStatus {
            on: self.vault.is_some(),
            dir: dir.display().to_string(),
            audio: self.cfg.vault_audio,
        });
    }

    /// `SetVault`: the old folder's thread finishes and stops, then the new
    /// one starts, both on a thread of their own (a first export may take
    /// long); `VaultStarted` brings the result back to the loop.
    fn set_vault(&mut self, on: bool, dir: Option<String>, audio: Option<bool>, reply: Sender<Result<(), String>>) {
        if self.vault_switch.is_some() {
            let _ = reply.send(Err(tr("the note folder is being switched; try again in a moment.").into()));
            return;
        }
        if let Some(d) = dir.as_deref().map(str::trim).filter(|d| !d.is_empty())
            && !crate::config::expand_home(Path::new(d)).is_absolute()
        {
            let _ = reply.send(Err(tr("the folder needs its full path.").into()));
            return;
        }
        self.cfg.vault = Some(on);
        if let Some(d) = dir {
            let d = d.trim();
            self.cfg.vault_dir = (!d.is_empty()).then(|| PathBuf::from(d));
        }
        if let Some(a) = audio {
            self.cfg.vault_audio = a;
        }
        let old = self.vault.take();
        self.vault_switch = Some(Vec::new());
        let cfg = self.cfg.clone();
        let archive = self.archive.reopen();
        let events = self.events.clone();
        let spawned = thread::Builder::new().name("vault-switch".into()).spawn(move || {
            if let Some(v) = old {
                v.stop();
            }
            let (vault, result) = match archive.and_then(|a| crate::vault::start_with(&cfg, a)) {
                Ok(v) => (v, Ok(())),
                Err(e) => {
                    log::error!("note folder: {e:#}");
                    (None, Err(format!("{e:#}")))
                }
            };
            let _ = events.send(Ev::VaultStarted { vault, result, reply });
        });
        if let Err(e) = spawned {
            self.vault_switch = None;
            log::error!("note folder: {e}");
        }
    }

    /// Keeps `levels` on the running gespräch's microphone and current other side.
    fn share_levels(&self) {
        *self.levels.lock().unwrap() = self
            .meeting
            .as_ref()
            .and_then(|m| Some([m.mic.level.clone(), m.live_other()?.level.clone()]));
        self.hub.levels_changed();
    }

    /// Takes over AI jobs left from the last run; without AI they are marked off.
    fn with_notes(mut self, notes: Option<NotesHandle>) -> Self {
        let left = self.archive.ai_queued().unwrap_or_else(|e| {
            log::error!("AI queue: {e:#}");
            Vec::new()
        });
        self.notes = notes;
        for id in left {
            if self.notes.is_some() {
                self.queue_notes(id, false);
            } else {
                let _ = self.archive.set_ai_status(id, AiStatus::Off);
            }
        }
        self
    }

    /// A memo or gespräch got a new transcript: AI notes when they are on.
    fn after_transcript(&mut self, id: i64, forced: bool) -> Result<()> {
        if self.archive.kind(id)? == Kind::Snippet {
            return Ok(());
        }
        if self.notes.is_some() {
            self.queue_notes(id, forced);
        } else {
            self.archive.set_ai_status(id, AiStatus::Off)?;
        }
        Ok(())
    }

    /// Audio the archive's own queue passes over: a phone's node job has
    /// it, or had it a short while ago.
    fn phone_audio_waiting(&self) -> Vec<BlobHash> {
        self.phone_audio
            .iter()
            .filter(|(_, ended)| ended.is_none_or(|t| t.elapsed() < PHONE_AUDIO_WAIT))
            .map(|(h, _)| *h)
            .collect()
    }

    /// A phone's node job ended. With a transcript and a recording here
    /// whose one track is that audio, the archive takes the transcript
    /// under the uid the phone files it with: one version, not two, and
    /// the text here at once instead of after the phone's next sync.
    fn phone_done(&mut self, hash: BlobHash, filed: Option<PhoneResult>) {
        self.phone_audio.retain(|_, ended| ended.is_none_or(|t| t.elapsed() < PHONE_AUDIO_WAIT));
        let Some(r) = filed else {
            // failed: the archive transcribes it itself
            self.phone_audio.remove(&hash);
            return;
        };
        self.phone_audio.insert(hash, Some(Instant::now()));
        let id = match self.archive.untranscribed_track(&hash, r.recording) {
            Ok(Some(id)) => id,
            Ok(None) => return,
            Err(e) => {
                log::error!("phone's job {}: {e:#}", r.job);
                return;
            }
        };
        let uid = crate::sync::job_uid(r.job, "transcript");
        let filed = self.archive.has_transcript(uid).and_then(|known| match known {
            true => Ok(false),
            false => {
                let text = r.raw.text.clone();
                self.archive.add_version_as(uid, id, &r.model, &r.params, &crate::archive::Version {
                    raw_text: &r.raw.text,
                    text: &text,
                    segments: serde_json::to_string(&r.raw.segments)?,
                    elapsed_ms: r.raw.elapsed.as_millis() as i64,
                    words: &text,
                    speakers: None,
                })?;
                Ok(true)
            }
        });
        match filed {
            Ok(true) => {
                let mut timeline = r.timeline;
                timeline.mark(Reason::Done);
                self.archive.stations(id, timeline.events());
                log::info!("{id}: transcript of the phone's job {} filed here too", r.job);
                self.vault_refresh(id);
                if let Err(e) = self.after_transcript(id, false) {
                    log::error!("AI notes for {id}: {e:#}");
                }
            }
            Ok(false) => {}
            Err(e) => log::error!("{id}: the phone's transcript: {e:#}"),
        }
    }

    /// Remote providers start at once on the AI worker; a local model waits
    /// for the GPU queue (schedule).
    fn queue_notes(&mut self, id: i64, forced: bool) {
        let Some(notes) = &self.notes else { return };
        if let Err(e) = self.archive.set_ai_status(id, AiStatus::Queued) {
            log::error!("AI notes for {id}: {e:#}");
            return;
        }
        if !notes.gpu_queue {
            notes.send(id);
            return;
        }
        if !self.notes_queue.contains(&id) && self.notes_running != Some(id) {
            self.notes_queue.push_back(id);
        }
        if forced {
            self.notes_forced.insert(id);
        }
    }

    /// Takes the notes of `id` out of the queue or stops the worker on
    /// them, and marks the recording at once; whatever the worker still
    /// brings for it is dropped there.
    fn cancel_notes(&mut self, id: i64) -> Result<(), String> {
        let Some(notes) = &self.notes else { return Err(tr("ai titles and summaries are off.").into()) };
        let row = self.archive.row(id, true).map_err(|e| format!("{e:#}"))?.ok_or_else(|| trf("no recording {id}.", &[("id", &id)]))?;
        if !matches!(row.notes.ai_status, Some(AiStatus::Queued | AiStatus::Running)) {
            return Err(tr("no ai notes are being made for this recording.").into());
        }
        self.notes_queue.retain(|q| *q != id);
        self.notes_forced.remove(&id);
        notes.cancel(id);
        let tid = self.archive.latest_transcript(id).map_err(|e| format!("{e:#}"))?.map(|(t, _)| t);
        self.archive.set_ai_failed(id, tid, tr("cancelled")).map_err(|e| format!("{e:#}"))?;
        log::info!("AI notes for {id} cancelled");
        Ok(())
    }

    pub fn run(mut self, events: Receiver<Ev>) -> Result<()> {
        self.prune_if_due();
        loop {
            self.dictating.store(self.short.is_some(), Ordering::Relaxed);
            self.schedule();
            self.publish_status();
            let wake = [self.gate.next, self.tapped.as_ref().map(|(_, until)| *until), self.stay_awake()].into_iter().flatten().min();
            let ev = match wake {
                Some(t) => match events.recv_timeout(t.saturating_duration_since(Instant::now())) {
                    Ok(ev) => ev,
                    Err(RecvTimeoutError::Timeout) => {
                        self.update_overlay();
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                },
                None => match events.recv() {
                    Ok(ev) => ev,
                    Err(_) => return Ok(()),
                },
            };
            if matches!(ev, Ev::Shutdown) {
                self.shutdown();
                return Ok(());
            }
            if let Err(e) = self.handle(ev) {
                log::error!("{e:#}");
                self.cue(Some(Sound::Error));
                self.notify(tr("NurVoice: error"), &format!("{e:#}"));
            }
            self.tell_node();
            self.update_overlay();
        }
    }

    fn handle(&mut self, ev: Ev) -> Result<()> {
        match ev {
            Ev::Hotkey(hk) => {
                let running = [self.short.is_some(), self.long.is_some(), self.meeting.is_some()];
                let action = self.dispatch.action(hk, |t| running[t as usize]);
                if self.paused && matches!(action, Action::Start(_) | Action::Convert(..)) {
                    log::info!("hotkey {hk:?}: {action:?} ignored, paused");
                } else {
                    log::info!("hotkey {hk:?}: {action:?}");
                    self.hotkey(action)?;
                }
            }
            Ev::MicTestStart { source, proc, reply } => {
                if let Some(old) = self.mic_test.take() {
                    let _ = self.audio.stop(&old);
                }
                let source = source.unwrap_or_else(|| self.cfg.mic_source());
                let r = self.audio.start(source, proc).map_err(|e| format!("{e:#}"));
                let _ = reply.send(r.map(|rec| {
                    let level = rec.level.clone();
                    self.mic_test = Some(rec);
                    level
                }));
            }
            Ev::MicTestStop { reply } => {
                let Some(rec) = self.mic_test.take() else {
                    let _ = reply.send(Err(tr("no microphone test is running.").into()));
                    return Ok(());
                };
                self.stop_keeping(&rec);
                let samples = rec.take();
                let wav = write_wav(&samples).map_err(|e| format!("{e:#}"));
                let r = wav.map(|wav| {
                    let stats = mic_stats(&samples, wav);
                    let (tx, rx) = channel();
                    let _ = self.jobs.send(Job::Probe { samples, params: self.cfg.asr_params(), reply: tx });
                    (stats, rx)
                });
                let _ = reply.send(r);
            }
            Ev::ListMicrophones { reply } => {
                let _ = reply.send(self.audio.inputs().map_err(|e| format!("{e:#}")));
            }
            Ev::GpuInfo { reply } => {
                let report = self.gpu.info().map(|i| GpuReport {
                    name: i.name,
                    vram_total_mb: i.vram_total_mb,
                    vram_free_mb: self.gpu.sample().ok().flatten().map(|s| s.mem_free_mb),
                    vendor: i.vendor,
                    asr_variants: crate::asr_process::installed_variants().iter().map(|v| v.name().to_string()).collect(),
                });
                let _ = reply.send(report);
                if self.gate.next.is_none() {
                    self.gpu.release();
                }
            }
            Ev::TranscribeNow(None) => self.force_all = true,
            Ev::TranscribeNow(Some(id)) => {
                self.archive.stations(id, &[Station::now(Reason::Queued)]);
                self.archive.set_status(id, Status::Queued)?;
                self.forced.insert(id);
            }
            Ev::Retranscribe(id, params, child) => {
                self.archive.stations(id, &[Station::now(Reason::Retry), Station::now(Reason::Queued)]);
                self.retranscribe.insert(id, (params.clone(), child.clone()));
                let _ = self.jobs.send(Job::Transcribe { id, samples: None, params, short: false, child });
                self.forced.remove(&id);
                // counts as a running queued job so the scheduler does not start a second one
                self.queued_running.get_or_insert(id);
            }
            Ev::ModelLoaded => {
                // the node rates its speed once the model is warm, not only after a job it ran
                if let Some(n) = &self.node {
                    n.model_ready();
                }
            }
            Ev::FileKept { id, forced } => {
                self.vault_refresh(id);
                self.after_transcript(id, forced)?;
            }
            Ev::DictationFiled(id) => {
                self.filing.remove(&id);
            }
            Ev::Resummarize(id) => {
                if self.notes.is_none() {
                    log::warn!("resummarize {id}: AI notes are off");
                } else if self.archive.kind(id)? == Kind::Snippet {
                    log::warn!("resummarize {id}: a schnipsel gets no AI notes");
                } else {
                    self.queue_notes(id, true);
                }
            }
            Ev::CancelNotes { id, reply } => {
                let _ = reply.send(self.cancel_notes(id));
            }
            Ev::NotesDone { id, result } => {
                self.vault_refresh(id);
                if self.notes_running == Some(id) {
                    self.notes_running = None;
                    self.notes_load = None;
                }
                if let Err(e) = result {
                    log::debug!("AI notes for {id} failed: {e}");
                }
            }
            Ev::JobDone { id, short, result } => {
                let waited_for = self.force_all || self.forced.contains(&id);
                let copy = !short
                    && copy_memo(
                        self.archive.kind(id).unwrap_or(Kind::Meeting),
                        self.cfg.memo_clipboard,
                        waited_for,
                        self.retranscribe.contains_key(&id),
                        &result,
                    );
                // the pasted sound tells the text is ready to paste
                self.cue(if copy { Some(Sound::Pasted) } else { result_sound(short, &result, waited_for) });
                if short {
                    if id != 0 {
                        self.filing.insert(id);
                    }
                    self.short_pending = self.short_pending.saturating_sub(1);
                    let remote = match self.dictation_replies.pop_front() {
                        Some(Some(phone)) => {
                            let _ = phone.send(result.clone());
                            true
                        }
                        _ => false,
                    };
                    self.prune_if_due();
                    match result {
                        Ok(text) if text.trim().is_empty() => {
                            self.notify_as(Some(id), false, tr("Nothing recognized"), "");
                        }
                        Ok(_) if !self.access.clipboard => {
                            if self.short_pending == 0 && self.short.is_none() {
                                self.overlay.set(overlay::State::Done { pasted: false });
                            }
                        }
                        Ok(text) => {
                            let text = typed(&text);
                            self.clipboard.set_text(&text)?;
                            let paster = self.paster.as_ref().filter(|_| pastes(remote));
                            // the pill says it arrived, unless the next dictation already shows
                            if self.short_pending == 0 && self.short.is_none() {
                                self.overlay.set(overlay::State::Done { pasted: paster.is_some() });
                            }
                            match paster {
                                Some(p) => {
                                    paste_later(p.clone(), paste_chord(&self.cfg.paste_keys), self.events.clone())
                                }
                                None => self.notify_as(Some(id), false, tr("In the clipboard"), &text),
                            }
                        }
                        Err(e) => self.notify_as(Some(id), false, tr("Snippet failed"), &e),
                    }
                } else {
                    self.vault_refresh(id);
                    if self.queued_running == Some(id) {
                        self.queued_running = None;
                    }
                    // notes of a recording that skipped the GPU wait skip it too
                    let forced = self.force_all || self.forced.contains(&id);
                    // an aborted forced job stays forced: it resumes right after the dictation
                    if result.as_ref().err().is_none_or(|e| e != "aborted") {
                        self.forced.remove(&id);
                        self.retranscribe.remove(&id);
                    } else if self.retranscribe.contains_key(&id) {
                        // the user asked for it: resume right after the dictation, not after GPU idle
                        self.forced.insert(id);
                    }
                    if result.is_ok()
                        && let Err(e) = self.after_transcript(id, forced)
                    {
                        log::error!("AI notes for {id}: {e:#}");
                    }
                    if copy && let Ok(text) = &result {
                        if let Err(e) = self.clipboard.set_text(&typed(text)) {
                            log::error!("memo {id} to the clipboard: {e:#}");
                        } else {
                            log::info!("memo {id} copied to the clipboard");
                        }
                    }
                    match &result {
                        Ok(text) if copy => self.notify_about(id, tr("Memo in the clipboard"), text),
                        Ok(text) => self.notify_about(id, tr("Transcript ready"), text),
                        Err(e) if e != "aborted" => self.notify_about(id, tr("Transcription failed"), e),
                        Err(_) => {}
                    }
                }
            }
            Ev::PasteBlocked(why) => {
                self.cue(Some(Sound::Error));
                self.notify(tr("Not pasted"), &trf("{why} The text is in the clipboard.", &[("why", &why)]));
            }
            Ev::Saved { kind, secs, tracks, result } => {
                let id = result.map_err(|e| anyhow::anyhow!("saving the {kind:?}: {e}"))?;
                self.saved_long(kind, id, secs, tracks);
                self.vault_refresh(id);
                self.prune_if_due();
            }
            Ev::MeetingStart { source, names, me, reply } => {
                let explicit = source.is_some();
                if let Some(me) = me {
                    self.set_my_name(my_name(&me));
                }
                let r = self.start_meeting(source, names, explicit).map_err(|e| format!("{e:#}"));
                let _ = reply.send(r);
            }
            Ev::MeetingUpdate { source, names, me, reply } => {
                let _ = reply.send(self.update_meeting(source, names, me).map_err(|e| format!("{e:#}")));
            }
            Ev::MeetingStop { reply } => {
                let r = if self.meeting.is_some() {
                    self.stop_meeting();
                    Ok(())
                } else {
                    Err(tr("no conversation is running.").into())
                };
                let _ = reply.send(r);
            }
            Ev::MeetingDefaults { source, reply } => {
                let _ = reply.send(self.meeting_defaults(source));
            }
            Ev::NamesUsed { source, names } => {
                self.names.add(&source, &names);
                self.store.save(Save::Names(self.names.clone()));
            }
            Ev::ForgetNames { source, reply } => {
                self.names.forget(source.as_ref());
                self.store.save(Save::Names(self.names.clone()));
                let _ = reply.send(());
            }
            Ev::MeetingOutput(speaker) => {
                if let Some(m) = self.meeting.as_mut() {
                    let what = match speaker {
                        Some(true) => "a loudspeaker",
                        Some(false) => "headphones or a headset",
                        None => "unknown",
                    };
                    log::info!("gespräch: output is {what}");
                    m.speaker = speaker;
                }
            }
            Ev::Shown(id) => self.notifier.close(id),
            Ev::Deleted { id, audio_only } => {
                if audio_only {
                    self.vault_refresh(id);
                } else {
                    self.notifier.close(id);
                    self.forced.remove(&id);
                    self.retranscribe.remove(&id);
                    self.notes_queue.retain(|n| *n != id);
                    self.notes_forced.remove(&id);
                }
            }
            Ev::KeepAsNote { id, reply } => match &self.vault {
                Some(v) => v.keep(id, reply),
                None => {
                    let _ = reply.send(Err(tr("the note folder is off.").into()));
                }
            },
            Ev::NoteChanged(id) => self.vault_refresh(id),
            Ev::NodeJob(work) => {
                // the node hands over one job at a time per slot; its class decides the place
                if let Some(p) = &work.phone {
                    self.phone_audio.insert(p.hash, None);
                }
                let at = self.node_jobs.iter().position(|w| w.class > work.class).unwrap_or(self.node_jobs.len());
                self.node_jobs.insert(at, work);
            }
            Ev::NodeCancel(id) => {
                if let Some(i) = self.node_jobs.iter().position(|w| w.id == id) {
                    if let Some(w) = self.node_jobs.remove(i) {
                        if let Some(p) = &w.phone {
                            self.phone_audio.remove(&p.hash);
                        }
                        let _ = w.reply.send(Err(NodeFailure::Cancelled));
                    }
                } else if let Some((running, abort)) = &self.node_running
                    && *running == id && abort.cancel()
                {
                    log::info!("node job {id} cancelled while it runs");
                }
            }
            Ev::NodeDone(id) => {
                if self.node_running.as_ref().is_some_and(|(running, _)| *running == id) {
                    self.node_running = None;
                }
            }
            Ev::PhoneDone { hash, filed } => self.phone_done(hash, filed),
            Ev::RemoteDictation { samples, device, reply } => {
                let ms = samples.len() as u64 * 1000 / RATE as u64;
                log::info!("dictation of {ms} ms from {}", device.as_deref().unwrap_or("this machine"));
                if self.interrupt_for_dictation() {
                    log::info!("long transcription yields to a dictation");
                }
                self.store.save(Save::Snippet { stopped_ms: nurvoice_sync::now_ms(), source: Source::Phone { device }, samples, params: self.cfg.asr_params() });
                self.short_pending += 1;
                self.dictation_replies.push_back(Some(reply));
            }
            Ev::RemoteClipboard { text, device, reply } => {
                log::info!("text for the clipboard from {}", device.as_deref().unwrap_or("this machine"));
                let text = typed(&text);
                match self.clipboard.set_text(&text) {
                    Ok(()) => {
                        self.notify(tr("In the clipboard"), &text);
                        let _ = reply.send(Ok(()));
                    }
                    Err(e) => {
                        log::error!("text from the phone to the clipboard: {e:#}");
                        let _ = reply.send(Err(format!("clipboard: {e:#}")));
                    }
                }
            }
            Ev::Synced(changes) => {
                for c in changes {
                    match c.change {
                        crate::sync::Change::Updated { .. } => self.vault_refresh(c.id),
                        crate::sync::Change::Removed => {
                            self.hub.recording_removed(c.id);
                            self.notifier.close(c.id);
                            self.forced.remove(&c.id);
                            self.retranscribe.remove(&c.id);
                            self.notes_queue.retain(|n| *n != c.id);
                            self.notes_forced.remove(&c.id);
                        }
                    }
                }
            }
            Ev::SetVault { on, dir, audio, reply } => self.set_vault(on, dir, audio, reply),
            Ev::VaultStarted { vault, result, reply } => {
                self.vault = vault;
                let _ = reply.send(result);
                let missed = self.vault_switch.take().unwrap_or_default();
                for id in missed {
                    self.vault_refresh(id);
                }
                self.vault_status();
            }
            Ev::SetPaused(on) => {
                if self.paused != on {
                    log::info!("hotkeys {}", if on { "paused" } else { "resumed" });
                }
                self.paused = on;
            }
            Ev::Shutdown => {}
        }
        Ok(())
    }

    /// Hands the retention rule for schnipsel audio to the store thread when
    /// it did not run for a day: at start, later together with a recording
    /// that comes in anyway. No timer of its own.
    fn prune_if_due(&mut self) {
        if self.pruned.is_some_and(|t| t.elapsed() < PRUNE_EVERY) {
            return;
        }
        let first = self.pruned.is_none();
        self.pruned = Some(Instant::now());
        let days = match self.access.retention(&self.cfg, &self.archive) {
            Ok(Some(d)) => d,
            Ok(None) => {
                if first {
                    log::warn!("retention: skipped in restricted mode");
                }
                return;
            }
            Err(e) => {
                log::error!("retention: {e:#}");
                0
            }
        };
        if first {
            self.status.lock().unwrap().snippet_audio_days = Some(days);
            log::info!("retention: schnipsel keep their audio {}", if days == 0 { "for good".into() } else { format!("{days} days") });
        }
        if days > 0 {
            self.store.save(Save::Prune { days });
        }
    }

    /// Ends the capture of a tap no second press followed.
    fn discard_tapped(&mut self) {
        if let Some((rec, _)) = self.tapped.take() {
            self.stop_keeping(&rec);
            log::info!("tap: dictation of {} ms discarded", rec.take().len() as u64 * 1000 / RATE as u64);
        }
    }

    fn hotkey(&mut self, action: Action) -> Result<()> {
        if !matches!(action, Action::Keep(_) | Action::Convert(..) | Action::Nothing) {
            self.discard_tapped();
        }
        match action {
            Action::Start(t) => self.start_recording(t)?,
            Action::Stop(Target::Snippet) => {
                if let Some(rec) = self.short.take() {
                    self.stop_keeping(&rec);
                    let samples = rec.take();
                    let ms = samples.len() as u64 * 1000 / RATE as u64;
                    let kept = ms >= self.cfg.min_snippet_ms;
                    self.cue(action_sound(action, kept));
                    if !kept {
                        log::info!("dictation of {ms} ms dropped");
                        return Ok(());
                    }
                    // a long transcription yields the GPU; it is requeued and resumes later
                    if self.interrupt_for_dictation() {
                        log::info!("long transcription yields to a dictation");
                    }
                    self.store.save(Save::Snippet { stopped_ms: nurvoice_sync::now_ms(), source: self.cfg.mic_source(), samples, params: self.cfg.asr_params() });
                    self.short_pending += 1;
                    self.dictation_replies.push_back(None);
                }
            }
            Action::Stop(Target::Memo) => {
                if let Some(rec) = self.long.take() {
                    let key = self.long_spool.take();
                    self.stop_keeping(&rec);
                    let ms = rec.len() as u64 * 1000 / RATE as u64;
                    let kept = ms >= MEMO_MIN_MS;
                    self.cue(action_sound(action, kept));
                    if !kept {
                        if let Some(k) = key {
                            self.spool.discard(k);
                        }
                        log::info!("memo of {ms} ms discarded");
                        return Ok(());
                    }
                    if let Some(k) = key {
                        self.spool.finish(k);
                    }
                }
            }
            Action::Stop(Target::Meeting) => self.stop_meeting(),
            Action::Keep(t) => {
                self.discard_tapped();
                let rec = match t {
                    Target::Snippet => self.short.take(),
                    Target::Memo => {
                        // a tap is younger than the spool's first write: the samples are all still here
                        if let Some(k) = self.long_spool.take() {
                            self.spool.discard(k);
                        }
                        self.long.take()
                    }
                    // a held gespräch never shares its chord (Bindings::conflict)
                    Target::Meeting => {
                        self.stop_meeting();
                        None
                    }
                };
                if let Some(rec) = rec {
                    // keeps recording: a second press within the window makes it the other recording
                    let until = Instant::now() + Duration::from_millis(DOUBLE_TAP_GAP_MS + TAP_WINDOW_SLACK_MS);
                    self.tapped = Some((rec, until));
                }
            }
            Action::Convert(from, to) => {
                let free = match to {
                    Target::Snippet => self.short.is_none(),
                    Target::Memo => self.long.is_none(),
                    Target::Meeting => false,
                };
                match self.tapped.take() {
                    Some((rec, _)) if free => {
                        // the start sound confirms the switch; the capture runs on unbroken
                        self.cue(action_sound(action, true));
                        log::info!("tap: the capture of {from:?} goes on as {to:?}");
                        if to == Target::Memo {
                            self.spool_memo(&rec);
                            self.long = Some(rec);
                            let stop = self.bindings.memo_stop_hint().unwrap_or_default();
                            self.notify(tr("Memo recording"), &stop);
                        } else {
                            self.short = Some(rec);
                        }
                    }
                    tapped => {
                        if let Some(t) = tapped {
                            self.tapped = Some(t);
                            self.discard_tapped();
                        }
                        self.start_recording(to)?;
                    }
                }
            }
            Action::Nothing => {}
        }
        Ok(())
    }

    fn start_recording(&mut self, t: Target) -> Result<()> {
        match t {
            Target::Snippet if self.short.is_none() && !self.cfg.model.exists() => {
                log::warn!("dictation refused: no speech model at {}", self.cfg.model.display());
                self.cue(Some(Sound::Error));
                self.notify(tr("No speech model"), tr("Download one in NurVoice: settings, models."));
            }
            Target::Snippet if self.short.is_none() => {
                self.cue(action_sound(Action::Start(t), true));
                self.short = Some(self.audio.start(self.cfg.mic_source(), self.cfg.mic_processing())?);
                let _ = self.jobs.send(Job::Preload);
            }
            Target::Memo if self.long.is_none() => {
                self.cue(action_sound(Action::Start(t), true));
                let rec = self.audio.start(self.cfg.mic_source(), self.cfg.mic_processing())?;
                self.spool_memo(&rec);
                self.long = Some(rec);
                let stop = self.bindings.memo_stop_hint().unwrap_or_default();
                self.notify(tr("Memo recording"), &stop);
            }
            Target::Meeting if self.meeting.is_none() => self.start_meeting(None, None, false)?,
            _ => {}
        }
        Ok(())
    }

    /// A memo goes to disk while it runs.
    fn spool_memo(&mut self, rec: &Recording) {
        self.long_spool = Some(self.spool.begin(Kind::Memo, vec![(self.cfg.mic_source(), rec.clone(), 0)], None));
    }

    /// What a gespräch records as the other side.
    fn other_source(&self, source: &MeetingSource) -> Source {
        match source {
            MeetingSource::Desktop => self.cfg.desktop_source(),
            MeetingSource::App { id, .. } => Source::App { app: id.clone() },
        }
    }

    /// Starts a gespräch (the shortcut starts at once with the last
    /// source and the names remembered for it). `explicit`: the source was
    /// asked for, so one this system cannot record is an error instead of
    /// the whole desktop.
    fn start_meeting(&mut self, source: Option<MeetingSource>, names: Option<Vec<String>>, explicit: bool) -> Result<()> {
        anyhow::ensure!(self.meeting.is_none(), "{}", tr("a conversation is already running."));
        let mut source = source.unwrap_or_else(|| self.names.last().0);
        if matches!(source, MeetingSource::App { .. }) && !nurvoice_platform::app_capture() {
            anyhow::ensure!(!explicit, "{}", tr("this system can only record the whole desktop."));
            log::info!("gespräch: single apps cannot be recorded here, recording the whole desktop");
            source = MeetingSource::Desktop;
        }
        let names = match names {
            Some(n) => mtg::clean_names(&n),
            None => self.names.suggest(&source),
        };
        self.cue(action_sound(Action::Start(Target::Meeting), true));
        let mic = self.audio.start(self.cfg.mic_source(), self.cfg.meeting_mic_processing())?;
        let started = Instant::now();
        let other = match self.audio.start(self.other_source(&source), Default::default()) {
            Ok(r) => r,
            Err(e) => {
                let _ = self.audio.stop(&mic);
                return Err(e.context(tr("the other side of the conversation")));
            }
        };
        let echo = self.audio.echo_cancelled(&mic);
        let me = self.cfg.my_name();
        let info = MeetingInfo { source: source.clone(), me: me.clone(), others: names.clone(), voices: vec![] };
        let offset = samples_in(started.elapsed());
        let key = self.spool.begin(
            Kind::Meeting,
            vec![(self.cfg.mic_source(), mic.clone(), 0), (self.other_source(&source), other.clone(), offset)],
            Some(info),
        );
        log::info!(
            "gespräch started: other side {}, {} name(s), echo cancellation {}",
            source.key(),
            names.len(),
            if echo { "on" } else { "off" }
        );
        self.names.remember(&source, &names);
        self.meeting = Some(Meeting {
            mic,
            other: vec![(started.elapsed(), other)],
            started,
            started_at: unix_now(),
            source,
            names,
            me,
            speaker: None,
            spool: key,
        });
        self.share_levels();
        // asks the sound server: off the control loop
        let events = self.events.clone();
        let _ = thread::Builder::new().name("output-check".into()).spawn(move || {
            let _ = events.send(Ev::MeetingOutput(nurvoice_platform::output_is_speaker()));
        });
        let stop = self.bindings.meeting_stop_hint().unwrap_or_default();
        self.notify(tr("Conversation recording"), &stop);
        Ok(())
    }

    /// New names, user's name and/or a new source for the running gespräch.
    /// The new source records from now on; what the old one recorded stays.
    fn update_meeting(&mut self, source: Option<MeetingSource>, names: Option<Vec<String>>, me: Option<String>) -> Result<()> {
        let Some(m) = self.meeting.as_ref() else { anyhow::bail!("{}", tr("no conversation is running.")) };
        let mut changed_source = None;
        if let Some(new) = source.filter(|s| !s.same(&m.source)) {
            if matches!(new, MeetingSource::App { .. }) && !nurvoice_platform::app_capture() {
                anyhow::bail!("{}", tr("this system can only record the whole desktop."));
            }
            let rec = self.audio.start(self.other_source(&new), Default::default())?;
            changed_source = Some((new, rec));
        }
        let m = self.meeting.as_mut().expect("checked above");
        let mut old = None;
        let mut switched = None;
        if let Some((new, rec)) = changed_source {
            old = m.live_other().cloned();
            let at = m.started.elapsed();
            m.other.push((at, rec.clone()));
            log::info!("gespräch: other side now {}", new.key());
            m.source = new;
            switched = Some((rec, samples_in(at)));
        }
        if let Some(n) = names {
            m.names = mtg::clean_names(&n);
        }
        let me = me.map(|me| {
            m.me = my_name(&me);
            m.me.clone()
        });
        let (source, names, key, info) = (m.source.clone(), m.names.clone(), m.spool, m.info());
        if let Some(me) = me {
            self.set_my_name(me);
        }
        self.names.remember(&source, &names);
        self.share_levels();
        if let Some(old) = old {
            self.stop_keeping(&old);
        }
        // after the old capture stopped: the spool cuts it where the new one starts
        if let Some((rec, at)) = switched {
            self.spool.switch(key, 1, self.other_source(&source), rec, at);
        }
        self.spool.meeting(key, info);
        Ok(())
    }

    /// Ends the gespräch and hands both tracks to the store thread.
    fn stop_meeting(&mut self) {
        let Some(m) = self.meeting.take() else { return };
        self.share_levels();
        self.stop_keeping(&m.mic);
        for (_, r) in &m.other {
            self.stop_keeping(r);
        }
        self.cue(action_sound(Action::Stop(Target::Meeting), true));
        let info = m.info();
        self.spool.meeting(m.spool, info.clone());
        self.spool.finish(m.spool);
        self.names.remember(&info.source, &info.others);
        self.store.save(Save::Names(self.names.clone()));
    }

    fn meeting_defaults(&self, source: Option<MeetingSource>) -> MeetingDefaults {
        let source = source.unwrap_or_else(|| self.names.last().0);
        MeetingDefaults {
            names: self.names.suggest(&source),
            source,
            recent: self.names.recent.clone(),
            remembered: self.names.by_source.clone(),
            my_name: self.cfg.my_name(),
            my_name_key: mtg::ME_KEY.into(),
            app_capture: false,
            consent_key: mtg::CONSENT_KEY.into(),
            consent_text: mtg::CONSENT_TEXT.into(),
        }
    }

    fn interrupt_for_dictation(&self) -> bool {
        self.node_running.as_ref().is_some_and(|(_, abort)| abort.request()) || self.long_job.request()
    }

    /// A memo or gespräch is in the archive; short ones are transcribed at
    /// once, the rest waits for an idle GPU.
    fn saved_long(&mut self, kind: Kind, id: i64, secs: f32, tracks: usize) {
        if secs <= self.cfg.memo_now_max_secs as f32 {
            // a few seconds of GPU; waiting for an idle GPU is not worth it
            log::info!("{kind:?} {id} saved ({secs:.1} s, {tracks} tracks), transcribing now");
            self.forced.insert(id);
        } else {
            log::info!("{kind:?} {id} saved ({secs:.1} s, {tracks} tracks), queued");
            let title = if kind == Kind::Meeting { tr("Conversation saved") } else { tr("Memo saved") };
            self.notify_about(id, title, &trf("{secs} s. Transcribed once the graphics card is free.", &[("secs", &format!("{secs:.0}"))]));
        }
    }

    /// Start the next queued transcription when allowed; decide when to sample the GPU next.
    /// Stops a recording; a failing stream must not cost what was already captured.
    fn stop_keeping(&self, rec: &Recording) {
        if let Err(e) = self.audio.stop(rec) {
            log::error!("stopping a recording: {e:#}; keeping the samples captured so far");
        }
    }

    fn schedule(&mut self) {
        if !self.schedule_queue() {
            // Only the queue poll stops; NVML history and known load survive.
            self.gate.pause();
            self.gpu.release();
        }
    }

    /// True only when the queue needs another GPU poll.
    fn schedule_queue(&mut self) -> bool {
        // dictations first: one may still be on its way through the store thread
        if yield_to_dictation(&mut self.batch, self.short.as_ref(), self.short_pending)
            || self.queued_running.is_some() || self.notes_running.is_some() || self.node_running.is_some()
        {
            return false;
        }
        // a local AI model runs in the GPU queue like a transcription, under the
        // same rule, and first: it belongs to a recording that was just transcribed
        if let Some(&id) = self.notes_queue.front() {
            let forced = self.force_all || self.notes_forced.contains(&id);
            let admission = self.can_start(forced);
            if matches!(admission, Ok(false)) {
                return true;
            }
            self.notes_queue.pop_front();
            self.notes_forced.remove(&id);
            if let Err(message) = admission {
                let tid = self.archive.latest_transcript(id).ok().flatten().map(|(t, _)| t);
                if let Err(e) = self.archive.set_ai_failed(id, tid, &message) {
                    log::error!("AI notes for {id}: {e:#}");
                }
                let _ = self.events.send(Ev::NotesDone { id, result: Err(message) });
                return false;
            }
            self.notes_running = Some(id);
            self.notes_load = Some(nurvoice_gpu::OwnLoad::shared().begin());
            // the AI job starts only after the worker has dropped Whisper
            let _ = self.jobs.send(Job::Unload { then: self.notes.clone().map(|n| (n, id)) });
            return false;
        }
        // the user's own devices come before the recordings waiting here
        // (they were sent to be transcribed, maybe in a hurry), foreign
        // services after them
        if self.node_jobs.front().is_some_and(|w| w.class <= JobClass::Own) {
            return self.start_node_job();
        }
        let next = match self.next_queued() {
            Ok(n) => n,
            Err(e) => {
                log::error!("queue: {e:#}");
                return false;
            }
        };
        if next.is_none() && !self.node_jobs.is_empty() {
            return self.start_node_job();
        }
        let Some(id) = next else {
            self.batch = false;
            self.force_all = false;
            return false;
        };
        // a dictation still being filed: it was transcribed, DictationFiled comes next
        if self.filing.contains(&id) {
            return false;
        }
        let forced = self.force_all || self.forced.contains(&id);
        if self.asr_uses_gpu {
            match self.can_start(forced) {
                Ok(false) => {
                    self.store.save(Save::Station(id, Station::gpu_wait(self.gate.busy_pct, self.cfg.gpu_policy().window)));
                    return true;
                }
                Ok(true) => self.batch |= !forced,
                Err(message) => {
                    self.store.save(Save::Station(id, Station::now(Reason::Failed)));
                    if let Err(e) = self.archive.set_status(id, Status::Failed) {
                        log::error!("marking {id} failed: {e:#}");
                    } else {
                        let _ = self.events.send(Ev::JobDone { id, short: false, result: Err(message) });
                    }
                    return false;
                }
            }
        }
        self.queued_running = Some(id);
        let (params, child) = self.retranscribe.get(&id).cloned().unwrap_or_else(|| (self.cfg.asr_params(), None));
        let _ = self.jobs.send(Job::Transcribe { id, samples: None, params, short: false, child });
        false
    }

    /// The first node job to the worker under the GPU rule; an urgent one
    /// (the phone asked for it) does not wait for an idle GPU.
    fn start_node_job(&mut self) -> bool {
        let Some(work) = self.node_jobs.front() else { return false };
        let forced = work.class <= JobClass::Urgent || self.force_all;
        let uses_gpu = work.child.as_ref().map_or(self.asr_uses_gpu, ChildSpec::on_gpu);
        let admission = if uses_gpu { self.can_start(forced) } else { Ok(true) };
        if matches!(admission, Ok(false)) {
            if let Some(w) = self.node_jobs.front() {
                w.progress.set_gpu_wait(self.gate.reason.clone());
                w.progress.station(Station::gpu_wait(self.gate.busy_pct, self.cfg.gpu_policy().window));
            }
            return true;
        }
        let Some(w) = self.node_jobs.pop_front() else { return false };
        w.progress.set_gpu_wait(None);
        if let Err(message) = admission {
            if let Some(p) = w.phone {
                self.phone_audio.remove(&p.hash);
            }
            let _ = w.reply.send(Err(NodeFailure::Failed(message)));
            let _ = self.events.send(Ev::NodeDone(w.id));
            return false;
        }
        self.batch |= !forced && uses_gpu;
        // Arm before dispatch: cancellation can beat the worker to the job.
        let abort = AbortSignal::default();
        abort.begin();
        self.node_running = Some((w.id, abort.clone()));
        let _ = self.jobs.send(Job::External(w, abort));
        false
    }

    fn next_queued(&self) -> Result<Option<i64>> {
        // forced recordings first
        match self.forced.iter().next() {
            Some(id) => Ok(Some(*id)),
            None => self.archive.next_queued_except(&self.phone_audio_waiting()),
        }
    }

    fn can_start(&mut self, forced: bool) -> Result<bool, String> {
        if self.cfg.gpu_wait.bypass(forced, self.batch) {
            return Ok(true);
        }
        // Other events must not restart a PDH interval.
        if self.gate.next.is_some_and(|next| next > Instant::now()) {
            return Ok(false);
        }
        let policy = self.cfg.gpu_policy();
        let sample = match self.gate.poll(&mut *self.gpu, policy) {
            Ok(s) => s,
            Err(e) => {
                log::warn!("GPU probe: {e}; treating GPU as busy");
                self.gate.pause();
                self.gate.next = Some(Instant::now() + policy.poll);
                self.gate.reason = Some("GPU measurement unavailable".into());
                return Ok(false);
            }
        };
        if let Some(s) = sample {
            if let Err(e) = policy.check_capacity(s) {
                log::error!("GPU admission failed: {e}");
                return Err(e.to_string());
            }
            let mut st = self.status.lock().unwrap();
            st.last_gpu_util = Some(s.util_pct);
            st.last_vram_free_mb = Some(s.mem_free_mb);
            st.last_vram_total_mb = Some(s.mem_free_mb.saturating_add(s.mem_used_mb));
        }
        Ok(self.gate.next.is_none())
    }

    /// Plays a feedback sound. Silent while a gespräch records: its desktop
    /// track would pick the sound up. Its own start sound plays as the
    /// capture opens (and is the first thing on the track), its stop sound
    /// after the capture closed.
    fn cue(&self, sound: Option<Sound>) {
        if let Some(s) = sound
            && self.meeting.is_none()
        {
            self.sounds.play(s);
        }
    }

    /// The archive changed for `id`; the note folder's thread updates the file.
    fn vault_refresh(&mut self, id: i64) {
        if let Some(v) = &self.vault {
            v.refresh(id);
        } else if let Some(missed) = &mut self.vault_switch {
            missed.push(id);
        }
    }

    fn notify(&self, summary: &str, body: &str) {
        self.notify_as(None, false, summary, body);
    }

    /// A notice about a memo or gespräch `id`: it takes the place of the last
    /// one about it, a click opens the recording, and it stays until then.
    fn notify_about(&self, id: i64, summary: &str, body: &str) {
        self.notify_as(Some(id), true, summary, body);
    }

    fn notify_as(&self, id: Option<i64>, stays: bool, summary: &str, body: &str) {
        if self.cfg.notify {
            // 0: a dictation that never got a row
            let recording = id.filter(|id| *id > 0);
            self.notifier.notify(Notice { recording, stays, summary, body: &notice(body) });
        }
    }

    fn update_overlay(&mut self) {
        if self.tapped.as_ref().is_some_and(|(_, until)| Instant::now() >= *until) {
            self.discard_tapped();
        }
        let state = overlay_state(
            self.short.as_ref(),
            self.tapped.as_ref().map(|(r, _)| r),
            self.short_pending,
            self.long.as_ref().or(self.meeting.as_ref().map(|m| &m.mic)),
            self.mic_test.as_ref(),
        );
        self.overlay.set(state);
    }

    /// The user's name for gespräche, as the app or a request set it.
    fn set_my_name(&mut self, name: Option<String>) {
        if self.cfg.my_name != name {
            self.cfg.my_name = name;
            self.hub.config_changed();
        }
    }

    /// Holds or releases the lock that keeps the screen on, after everything
    /// that may start or end a recording; when to look again.
    fn stay_awake(&mut self) -> Option<Instant> {
        let (tapped, meeting) = (self.tapped.as_ref().map(|(r, _)| r), self.meeting.as_ref());
        let loudest = [self.short.as_ref(), self.long.as_ref(), tapped, meeting.map(|m| &m.mic), meeting.and_then(|m| m.live_other())]
            .into_iter()
            .flatten()
            .map(Recording::loudest)
            .reduce(f32::max);
        let (on, next) = self.awake.look(Instant::now(), loudest);
        self.keep_awake.set(on);
        next
    }

    fn publish_status(&self) {
        self.write_status();
        self.hub.status_changed();
    }

    fn write_status(&self) {
        let mut s = self.status.lock().unwrap();
        s.short_recording = self.short.is_some();
        s.long_recording = self.long.is_some();
        s.meeting_recording = self.meeting.is_some();
        s.meeting = self.meeting.as_ref().map(|m| {
            Box::new(MeetingStatus {
            source: m.source.clone(),
            names: m.names.clone(),
            my_name: m.me.clone(),
            started_at: m.started_at,
            // asked now: it ends when its output is unplugged
            echo_cancel: self.audio.echo_cancelled(&m.mic),
            output_speaker: m.speaker,
            consent_key: mtg::CONSENT_KEY.into(),
            consent_text: mtg::CONSENT_TEXT.into(),
            })
        });
        s.mic_test = self.mic_test.is_some();
        s.paused = self.paused;
        s.queued_job_running = self.queued_running;
        s.gpu_wait_reason.clone_from(&self.gate.reason);
        s.gpu_idle_secs = self.gate.idle.map(|t| t.as_secs());
    }

    /// Save recordings in progress so a service stop loses nothing.
    fn shutdown(&mut self) {
        self.keep_awake.set(false);
        // a running memo or gespräch: the spool closes its files, the store files them
        if let Some(rec) = self.long.take() {
            let _ = self.audio.stop(&rec);
            if let Some(k) = self.long_spool.take() {
                self.spool.finish(k);
            }
        }
        if let Some(m) = self.meeting.take() {
            let _ = self.audio.stop(&m.mic);
            for (_, r) in &m.other {
                let _ = self.audio.stop(r);
            }
            let info = m.info();
            self.spool.meeting(m.spool, info.clone());
            self.spool.finish(m.spool);
            self.names.remember(&info.source, &info.others);
            self.store.save(Save::Names(self.names.clone()));
        }
        // the spool hands over first, then everything is stored
        self.spool.close();
        self.store.finish();
        if let Some(rec) = self.short.take() {
            let _ = self.audio.stop(&rec);
            let samples = rec.take();
            if !samples.is_empty() {
                match self.archive.add_recording(Kind::Snippet, 1, &[(self.cfg.mic_source(), samples)]) {
                    Ok(id) => log::info!("saved in-progress recording {id} on shutdown"),
                    Err(e) => log::error!("saving recording on shutdown: {e:#}"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notification_shows_the_start_and_pasted_text_has_no_control_characters() {
        assert_eq!(notice("  kurz  "), "kurz");
        let long = "wort ".repeat(100);
        let n = notice(&long);
        assert!(n.ends_with("wort…") && n.chars().count() <= NOTICE_CHARS + 1, "{n}");
        // cut between characters, never inside one
        assert_eq!(notice(&"ä".repeat(NOTICE_CHARS + 5)).chars().count(), NOTICE_CHARS + 1);

        assert_eq!(typed("Zeile eins\nZeile\tzwei"), "Zeile eins\nZeile\tzwei");
        assert_eq!(typed("ls\u{1b}[201~\nrm -rf x\u{7}\r"), "ls[201~\nrm -rf x");
        // nothing that turns the text around or hides in it
        assert_eq!(typed("echo \u{202e}dab\u{202c} \u{2066}x\u{2069}\u{200e}\u{200f}\u{061c}"), "echo dab x");
        assert_eq!(typed("a\u{200b}b\u{2060}c\u{feff}d"), "abcd");
        assert_eq!(typed("eins\u{2028}zwei\u{2029}drei"), "eins\nzwei\ndrei");
        // joiners are part of words and emoji
        assert_eq!(typed("می\u{200c}خواهم 👩\u{200d}💻"), "می\u{200c}خواهم 👩\u{200d}💻");
    }

    fn rec(id: u64) -> Recording {
        Recording::new(id)
    }

    fn shows(state: &overlay::State, r: &Recording, memo: bool) -> bool {
        state.same(&overlay::State::Recording { level: r.level.clone(), memo })
    }

    #[test]
    fn a_memo_loses_the_line_whisper_made_up_at_its_end() {
        use nurvoice_base::asr_proto::{Segment, Transcript};
        let r = RATE as usize;
        // 2 s of speech, a fading tail at about -46 dBFS, 2 s of silence (like memo 17)
        let mut samples = vec![0.0f32; r * 4 + r / 5];
        for (i, s) in samples[..r * 2].iter_mut().enumerate() {
            *s = 0.14 * (i as f32 * 0.07).sin();
        }
        for (i, s) in samples[r * 2..r * 2 + r / 5].iter_mut().enumerate() {
            *s = 0.007 * (i as f32 * 0.07).sin();
        }
        let seg = |a, b, t: &str| Segment::new(a, b, t);
        let mut raw = Transcript {
            text: "fände ich sehr unnötig Vielen Dank.".into(),
            segments: vec![seg(0, 2000, "fände ich sehr unnötig"), seg(2000, 2160, "Vielen Dank."), seg(2500, 4000, "Untertitel im Auftrag des ZDF")],
            elapsed: Duration::ZERO,
        };
        assert_eq!(drop_unheard(&mut raw, &samples), 2);
        assert_eq!(raw.text, "fände ich sehr unnötig");
        // nothing to drop: the text stays exactly as the engine wrote it
        let mut raw = Transcript { text: "Hallo,  Welt".into(), segments: vec![seg(0, 2000, "Hallo, Welt")], elapsed: Duration::ZERO };
        assert_eq!(drop_unheard(&mut raw, &samples), 0);
        assert_eq!(raw.text, "Hallo,  Welt");
        // an engine without segments keeps its text
        let mut raw = Transcript { text: "Vielen Dank.".into(), segments: vec![], elapsed: Duration::ZERO };
        assert_eq!(drop_unheard(&mut raw, &samples), 0);
        assert_eq!(raw.text, "Vielen Dank.");
    }

    struct FailingPaster(fn() -> anyhow::Error);

    impl Paster for FailingPaster {
        fn paste(&mut self, _keys: &[Key]) -> Result<()> {
            Err((self.0)())
        }
    }

    fn paste_with(err: fn() -> anyhow::Error) -> Option<Ev> {
        let (tx, rx) = channel();
        let paster: Box<dyn Paster> = Box::new(FailingPaster(err));
        paste_later(Arc::new(Mutex::new(paster)), paste_chord("ctrl+v"), tx);
        rx.recv_timeout(Duration::from_secs(5)).ok()
    }

    #[test]
    fn the_phones_dictation_only_goes_into_the_clipboard() {
        assert!(pastes(false), "the hotkey's dictation is typed in");
        assert!(!pastes(true), "the phone's is not");
    }

    #[test]
    fn a_blocked_paste_is_reported_and_other_failures_only_logged() {
        let ev = paste_with(|| PasteBlocked("Fenster mit Adminrechten.".into()).into());
        assert!(matches!(ev, Some(Ev::PasteBlocked(ref why)) if why == "Fenster mit Adminrechten."), "{ev:?}");
        assert!(paste_with(|| anyhow::anyhow!("uinput gone")).is_none());
    }

    #[test]
    fn overlay_shows_every_recording_including_the_mic_test() {
        let (short, long, test) = (rec(1), rec(2), rec(3));
        assert!(matches!(overlay_state(None, None, 0, None, None), overlay::State::Hidden));
        assert!(shows(&overlay_state(None, None, 0, None, Some(&test)), &test, true), "mic test alone");
        assert!(shows(&overlay_state(None, None, 0, Some(&long), Some(&test)), &long, true), "memo beats the test");
        assert!(matches!(overlay_state(None, None, 1, None, Some(&test)), overlay::State::Transcribing));
        assert!(shows(&overlay_state(Some(&short), None, 1, Some(&long), Some(&test)), &short, false), "dictation first");
    }

    #[test]
    fn a_tapped_dictation_keeps_its_pill_until_the_memo_takes_over() {
        let (tap, memo, gespraech) = (rec(1), rec(2), rec(3));
        // between the taps of a double tap: the same pill, also over a transcription
        assert!(shows(&overlay_state(None, Some(&tap), 0, None, None), &tap, false));
        assert!(shows(&overlay_state(None, Some(&tap), 1, None, None), &tap, false));
        // the second tap started the memo: it takes over the pill
        assert!(shows(&overlay_state(None, Some(&tap), 0, Some(&memo), None), &memo, true));
        // a tap during a gespräch goes straight back to the gespräch
        assert!(shows(&overlay_state(None, Some(&tap), 0, Some(&gespraech), None), &gespraech, true));
    }

    #[test]
    fn the_store_thread_archives_and_finish_waits_for_it() {
        let dir = std::env::temp_dir().join(format!("nurvoice-store-{}", std::process::id()));
        let (jobs_tx, jobs) = channel();
        let (events_tx, events) = channel();
        let mut store = Store::spawn(Archive::open(&dir).unwrap(), jobs_tx, events_tx).unwrap();
        let mic = Source::Mic { target: None };
        let info = MeetingInfo {
            source: MeetingSource::App { id: "TestCall".into(), name: String::new() },
            me: None,
            others: vec!["Sam".into()],
            voices: vec![],
        };
        // a gespräch as the spool hands it over: two files in its folder
        let spooled = dir.join("spool").join("1");
        let tracks: Vec<(Source, PathBuf)> = [2, 1]
            .iter()
            .enumerate()
            .map(|(i, secs)| {
                let p = spooled.join(format!("{i}.opus"));
                crate::opusfile::write(&p, &vec![0.1; RATE as usize * secs]).unwrap();
                (mic.clone(), p)
            })
            .collect();
        let s = Spooled { started_ms: 0, stopped_ms: 2000, recovered: false, share_allowed: true, kind: Kind::Meeting, dir: spooled.clone(), tracks, samples: RATE as usize * 2, meeting: Some(info.clone()) };
        store.save(Save::Spooled(s));
        store.save(Save::Snippet { stopped_ms: nurvoice_sync::now_ms(), source: mic, samples: vec![0.2; 800], params: AsrParams::default() });
        let mut names = NameMemory::default();
        names.remember(&info.source, &info.others);
        store.save(Save::Names(names.clone()));
        store.finish();
        let Ok(Ev::Saved { kind: Kind::Meeting, secs, tracks: 2, result: Ok(meeting) }) = events.try_recv() else {
            panic!("no Saved event")
        };
        assert_eq!(secs, 2.0);
        let Ok(Job::Transcribe { id, samples: Some(s), short: true, .. }) = jobs.try_recv() else {
            panic!("no dictation job")
        };
        assert_eq!(s.len(), 800, "the dictation goes on with its samples");
        let a = Archive::open(&dir).unwrap();
        let reasons = |id| a.timeline(id).unwrap().events().iter().map(|s| s.reason).collect::<Vec<_>>();
        assert_eq!(reasons(id), [Reason::Held, Reason::Stopped, Reason::Queued, Reason::Saved]);
        assert_eq!(a.kind(meeting).unwrap(), Kind::Meeting);
        assert_eq!(a.tracks(meeting).unwrap().len(), 2);
        assert_eq!(a.load_tracks(meeting).unwrap()[0].1.len(), RATE as usize * 2);
        assert!(!spooled.exists(), "the spool folder goes once the archive has the files");
        assert_eq!(a.meeting(meeting).unwrap(), Some(info), "source and names stored with the gespräch");
        assert_eq!(a.name_memory().unwrap(), names);
        assert_eq!(a.kind(id).unwrap(), Kind::Snippet);
        assert_eq!(a.meeting(id).unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dictation_that_cannot_be_stored_is_answered_in_its_turn() {
        let dir = std::env::temp_dir().join(format!("nurvoice-store-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (jobs_tx, jobs) = channel();
        let (events_tx, events) = channel();
        let archive = Archive::open(&dir).unwrap();
        let mut store = Store::spawn(Archive::open(&dir).unwrap(), jobs_tx, events_tx).unwrap();
        let mic = Source::Mic { target: None };
        store.save(Save::Snippet { stopped_ms: nurvoice_sync::now_ms(), source: mic.clone(), samples: vec![0.2; 800], params: AsrParams::default() });
        store.finish();
        let Ok(Job::Transcribe { short: true, .. }) = jobs.try_recv() else { panic!("no dictation job") };
        // the second one fails to be stored
        archive
            .db
            .execute_batch("CREATE TRIGGER no_more BEFORE INSERT ON recordings BEGIN SELECT RAISE(ABORT, 'disk full'); END;")
            .unwrap();
        let (jobs_tx, jobs) = channel();
        let (events_tx, events2) = channel();
        let mut store = Store::spawn(Archive::open(&dir).unwrap(), jobs_tx, events_tx).unwrap();
        store.save(Save::Snippet { stopped_ms: nurvoice_sync::now_ms(), source: mic, samples: vec![0.2; 800], params: AsrParams::default() });
        store.finish();
        // not straight to the control loop, where it could overtake the first one's answer
        assert!(events.try_recv().is_err() && events2.try_recv().is_err());
        let Ok(Job::ShortFailed(e)) = jobs.try_recv() else { panic!("the failure waits in the worker's queue") };
        assert!(e.contains("disk full"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_recording_action_has_its_sound() {
        use Action as A;
        use Target::{Meeting as G, Memo as M, Snippet as S};
        assert_eq!(action_sound(A::Start(S), true), Some(Sound::SnippetStart));
        assert_eq!(action_sound(A::Stop(S), true), Some(Sound::SnippetStop));
        assert_eq!(action_sound(A::Stop(S), false), Some(Sound::Cancel), "too short");
        assert_eq!(action_sound(A::Keep(S), true), None, "first tap of a double tap");
        assert_eq!(action_sound(A::Convert(S, M), true), Some(Sound::MemoStart), "the tap became the memo");
        assert_eq!(action_sound(A::Nothing, true), None);
        assert_eq!(action_sound(A::Start(M), true), Some(Sound::MemoStart));
        assert_eq!(action_sound(A::Stop(M), true), Some(Sound::MemoStop));
        assert_eq!(action_sound(A::Stop(M), false), Some(Sound::Cancel), "memo too short");
        assert_eq!(action_sound(A::Start(G), true), Some(Sound::MeetingStart));
        assert_eq!(action_sound(A::Stop(G), true), Some(Sound::MeetingStop));
    }

    #[test]
    fn results_sound_only_where_someone_waits() {
        let ok = |t: &str| Ok::<String, String>(t.into());
        assert_eq!(result_sound(true, &ok("hallo"), false), Some(Sound::Pasted));
        assert_eq!(result_sound(true, &ok("  "), false), Some(Sound::Cancel), "nothing recognized");
        assert_eq!(result_sound(true, &Err("boom".into()), false), Some(Sound::Error));
        assert_eq!(result_sound(false, &ok("memo"), true), Some(Sound::Done));
        assert_eq!(result_sound(false, &ok("memo"), false), None, "the idle GPU works through the queue quietly");
        assert_eq!(result_sound(false, &Err("aborted".into()), true), None, "yielded to a schnipsel, resumes later");
        assert_eq!(result_sound(false, &Err("model missing".into()), false), Some(Sound::Error));
    }

    #[test]
    fn only_a_memo_someone_waits_for_goes_to_the_clipboard() {
        let ok = |t: &str| Ok::<String, String>(t.into());
        assert!(copy_memo(Kind::Memo, true, true, false, &ok("text")));
        assert!(!copy_memo(Kind::Memo, false, true, false, &ok("text")), "switched off");
        assert!(!copy_memo(Kind::Meeting, true, true, false, &ok("text")), "a gespräch");
        assert!(!copy_memo(Kind::Memo, true, false, false, &ok("text")), "transcribed later by the idle GPU");
        assert!(!copy_memo(Kind::Memo, true, true, true, &ok("text")), "re-transcribed in the app");
        assert!(!copy_memo(Kind::Memo, true, true, false, &ok(" ")), "nothing recognized");
        assert!(!copy_memo(Kind::Memo, true, true, false, &Err("aborted".into())));
    }

    #[test]
    fn interrupted_batch_rechecks_gpu_before_resuming() {
        for (held, pending) in [(Some(Recording::new(1)), 0), (None, 1)] {
            let mut batch = true;
            let wait = nurvoice_gpu::GpuWait::Idle;
            assert!(wait.bypass(false, batch));
            assert!(yield_to_dictation(&mut batch, held.as_ref(), pending));
            assert!(!yield_to_dictation(&mut batch, None, 0));
            assert!(!wait.bypass(false, batch), "resume must check for new load");
            assert!(wait.bypass(true, batch), "explicit requests stay forced");
        }
    }

    #[test]
    fn the_queue_waits_from_key_down_until_dictation_is_delivered() {
        assert!(dictation_active(Some(&Recording::new(1)), 0));
        assert!(dictation_active(None, 1));
        assert!(!dictation_active(None, 0));
    }

    #[test]
    fn failed_dictation_replies_before_diagnostics_wait_for_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let archive = Archive::open(dir.path()).unwrap();
        let (row, _) = archive.reserve_dictation(320, nurvoice_sync::now_ms()).unwrap();
        let status = SharedStatus::default();
        let hub = Hub::new(status.clone(), Default::default(), Default::default(), None);
        let (events, rx) = channel();
        let mut worker = Worker {
            active: Some(ActiveJob::Dictation(vec![Station::now(Reason::Loading)])), transcribing: false,
            cfg: Config::default(), archive: archive.another().unwrap(), replacer: Replacer::new(&[]).unwrap(),
            asr: None, background: false, events, status, hub, long_job: AbortSignal::default(), delivered: false,
            dictating: Arc::new(AtomicBool::new(false)),
        };
        let tx = rusqlite::Transaction::new_unchecked(&archive.db, rusqlite::TransactionBehavior::Immediate).unwrap();
        let join = thread::spawn(move || worker.finish_dictation(row.id, Err(anyhow::anyhow!("failed"))));
        assert!(matches!(rx.recv_timeout(Duration::from_secs(2)),
            Ok(Ev::JobDone { id, short: true, result: Err(_) }) if id == row.id));
        assert!(rx.try_recv().is_err());
        tx.commit().unwrap();
        join.join().unwrap();
        assert!(matches!(rx.try_recv(), Ok(Ev::DictationFiled(id)) if id == row.id));
        let timeline = archive.timeline(row.id).unwrap();
        assert_eq!(timeline.events().last().unwrap().reason, Reason::Failed);
        assert_eq!(archive.row(row.id, true).unwrap().unwrap().status, Status::Failed);
    }

    /// Counts the jobs the placement was asked about for one model.
    struct CountingPlacer(&'static str, Arc<std::sync::atomic::AtomicUsize>);

    impl crate::place::Placer for CountingPlacer {
        fn place(&self, job: &crate::place::PlaceJob<'_>) -> Result<crate::place::Placement> {
            if job.model == self.0 {
                self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(crate::place::Placement::Local)
        }
    }

    #[test]
    fn the_audio_goes_to_a_peer_only_when_the_share_mode_lets_it_leave_and_a_dictation_only_unless_switched_off() {
        use crate::config::ShareMode;
        use nurvoice_base::ipc::ShareMark;
        let model = "placement-by-share-test";
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        crate::place::install(Some(Arc::new(CountingPlacer(model, calls.clone()))), None);
        let dir = tempfile::tempdir().unwrap();
        let archive = Archive::open(dir.path()).unwrap();
        let status = SharedStatus::default();
        let hub = Hub::new(status.clone(), Default::default(), Default::default(), None);
        let (events, _rx) = channel();
        let mut worker = Worker {
            active: None, transcribing: false,
            cfg: Config::default(), archive: archive.another().unwrap(), replacer: Replacer::new(&[]).unwrap(),
            asr: None, background: false, events, status, hub, long_job: AbortSignal::default(), delivered: false,
            dictating: Arc::new(AtomicBool::new(false)),
        };
        let spec = ChildSpec { model: dir.path().join(format!("{model}.bin")), ..worker.cfg.asr_child() };
        let asked = |w: &mut Worker, id: i64, short: bool| {
            let before = calls.load(std::sync::atomic::Ordering::SeqCst);
            let params = AsrParams::default();
            assert!(w.place(id, &spec, &[0.1; 320], &params, short, None).unwrap().is_none());
            calls.load(std::sync::atomic::Ordering::SeqCst) > before
        };
        let memo = |mark: Option<ShareMark>| {
            let r = archive.reserve_recording(Kind::Memo, 1, &[]).unwrap();
            if mark.is_some() {
                archive.set_share(r.id, mark).unwrap();
            }
            r.id
        };

        // the mode is not applied yet: nothing leaves
        let unknown = memo(None);
        assert!(!asked(&mut worker, unknown, false), "unknown mode");
        archive.set_share_mode(ShareMode::Blacklist);
        let (plain, local) = (memo(None), memo(Some(ShareMark::Local)));
        assert!(asked(&mut worker, plain, false), "blacklist, no mark: it may leave");
        assert!(!asked(&mut worker, local, false), "marked local");
        assert!(asked(&mut worker, plain, true), "a hotkey dictation may go as well");
        assert!(!asked(&mut worker, local, true), "but not one marked local");
        worker.cfg.node.place_dictation = Some(false);
        assert!(!asked(&mut worker, plain, true), "node.place_dictation = false keeps dictations here");
        assert!(asked(&mut worker, plain, false), "and does not touch the other jobs");
        worker.cfg.node.place_dictation = None;
        assert!(asked(&mut worker, 9999, false), "no row: the default of the mode");
        archive.set_share_mode(ShareMode::Whitelist);
        let (plain, shared) = (memo(None), memo(Some(ShareMark::Shared)));
        assert!(!asked(&mut worker, plain, false), "whitelist, no mark");
        assert!(!asked(&mut worker, 9999, false), "whitelist: a dictation without a row stays");
        assert!(asked(&mut worker, shared, false), "marked shared");
        assert!(asked(&mut worker, shared, true), "a dictation marked shared goes too");
        assert!(!asked(&mut worker, plain, true), "and one without the mark does not, under the whitelist");
        crate::place::install(None, None);
    }

    #[test]
    fn the_text_a_peer_sends_back_is_cleaned_like_a_local_one_before_it_is_typed() {
        use nurvoice_base::asr_proto::{Segment, Transcript};
        let raw = "ls\u{1b}[201~\nrm -rf x\u{7}\u{202e}\tend\u{2028}ok";
        let mut t = Transcript { text: raw.into(), segments: vec![Segment::new(0, 1, raw)], elapsed: Duration::from_secs(1) };
        clean_placed(&mut t);
        // what a local text keeps (line break, tab) stays; escape, bell, direction marks go
        let want = "ls[201~\nrm -rf x\tend\nok";
        assert_eq!(t.text, want);
        assert_eq!(t.segments[0].text, want);
        assert_eq!(typed(&t.text), want, "and typing it changes nothing more");
    }

    #[test]
    fn a_dispatched_file_cannot_switch_models_after_key_down_or_abort() {
        let dir = tempfile::tempdir().unwrap();
        for (held, cancelled) in [(true, false), (false, false), (false, true)] {
            let status = SharedStatus::default();
            let hub = Hub::new(status.clone(), Default::default(), Default::default(), None);
            let (events, _) = channel();
            let worker = Worker {
                active: None, transcribing: false,
                cfg: Config::default(), archive: Archive::open(dir.path()).unwrap(), replacer: Replacer::new(&[]).unwrap(),
                asr: None, background: false, events, status: status.clone(), hub, long_job: AbortSignal::default(), delivered: false,
                dictating: Arc::new(AtomicBool::new(held)),
            };
            let abort = AbortSignal::default();
            abort.begin();
            if cancelled {
                assert!(abort.cancel());
            } else if !held {
                assert!(abort.request());
            }
            let (reply, result) = tokio::sync::oneshot::channel();
            let work = NodeWork {
                progress: Default::default(),
                id: NodeWork::next_id(), samples: Arc::from([0.1; 320]), params: Default::default(), class: JobClass::Urgent,
                by_voice: false, phone: None, reply,
                child: Some(ChildSpec { model: dir.path().join("missing.bin"), ..worker.cfg.asr_child() }),
            };
            let (tx, rx) = channel();
            tx.send(Job::External(work, abort)).unwrap();
            drop(tx);
            worker.run(rx);
            let expected = if cancelled { NodeFailure::Cancelled } else { NodeFailure::Dictation };
            assert_eq!(result.blocking_recv().unwrap().unwrap_err(), expected);
            assert!(status.lock().unwrap().asr_error.is_none(), "never tried to load the other model");
        }
    }
}
