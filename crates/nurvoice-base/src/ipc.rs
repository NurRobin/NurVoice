//! Protocol between the UI (or `nurvoicectl`) and the daemon: one JSON object
//! per line over a local socket, a request line answered by one response line.
//!
//! ```text
//! > {"v":1,"method":"List","params":{"limit":20}}
//! < {"v":1,"ok":{"type":"Recordings","data":[...]}}
//! > {"v":1,"method":"Ping"}
//! < {"v":1,"ok":{"type":"Pong","data":{"protocol":1,"daemon":"0.1.0","pid":4242}}}
//! < {"v":1,"err":{"kind":"InvalidArgs","message":"..."}}
//! ```
//!
//! `v` is the protocol version. A daemon answers a request of another version
//! with an error of kind `Version` instead of guessing. Transport (socket,
//! named pipe) lives in the `nurvoice-ipc` crate.
//!
//! Events: a connection that sends `Subscribe` gets `Done` and from then on
//! only event lines, pushed whenever the daemon's state changes. It sends no
//! further requests; a client opens another connection for those.
//!
//! ```text
//! > {"v":1,"method":"Subscribe","params":{"levels":false}}
//! < {"v":1,"ok":{"type":"Done"}}
//! < {"v":1,"event":{"type":"Status","data":{...}}}
//! < {"v":1,"event":{"type":"Recording","data":{"id":7,...}}}
//! ```
//!
//! Everything added for events is optional on the wire, so the version stays
//! 1: a client that never subscribes sees no difference, and a daemon from
//! before events answers `Subscribe` with `InvalidArgs` (unknown method),
//! after which a client falls back to asking in intervals.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ai::{AiConfig, AiTestResult, Secret};
use crate::meeting::{AudioApp, MeetingDefaults, MeetingLevels, MeetingSource, MeetingStatus};
use crate::ports::InputDevice;

/// Whether a recording may leave this device for the user's other devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareMark {
    /// Only on this device (also after it was shared: the others drop it).
    Local,
    /// Offered to the others (also in the whitelist mode).
    Shared,
}

/// Bumped on any incompatible change of `Request` or `Response`.
pub const VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum Request {
    Ping,
    /// The latest recordings, newest first. `brief`: rows carry a `preview`
    /// of the shown text instead of the whole `text` (the list needs no more;
    /// a daemon from before ignores it and sends the text). `before`: the page
    /// after this row (its `created_at` and `id`). `query`: only recordings
    /// whose title or shown text contains it, ignoring case.
    List {
        limit: u32,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        brief: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<Cursor>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
    },
    /// Bypass the GPU-idle wait: one recording, or every queued one.
    TranscribeNow { id: Option<i64> },
    /// Transcribe a local file without recording or pasting. Only `keep`
    /// adds a memo to the archive. `path` is absolute on the daemon host.
    TranscribeFile {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        keep: bool,
    },
    /// New transcript version; `params` overrides the configured ASR parameters,
    /// e.g. `{"language":"en","beam_size":1}`.
    Retranscribe {
        id: i64,
        #[serde(default)]
        params: Value,
    },
    /// Transcript versions of one recording.
    Transcripts { id: i64 },
    /// Marks a recording local or shared for sync between the user's own
    /// devices, or back to the default of the daemon's mode (`None`). Works
    /// afterwards too: sharing sends it to the others, keeping it local
    /// removes it there. Only on the device that made the recording.
    SetShare {
        id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mark: Option<ShareMark>,
    },
    /// Local, content-free station history, in Unix milliseconds.
    Timeline { id: i64 },
    /// Waits for the next chord on the grabbed keyboards and returns it instead
    /// of acting on it ("ctrl+alt+space"); Escape or the timeout give "".
    CaptureHotkey { timeout_secs: u32 },
    /// Records the microphone with this gain and noise suppression until
    /// `MicTestStop`. An empty `mic` means the configured microphone, never
    /// the system default.
    MicTestStart { mic: String, gain_db: f64, denoise: bool },
    /// Peak of the last buffer of the running test, 0..1.
    MicTestLevel,
    /// Ends the test; answers with level figures, the WAV and the transcript.
    MicTestStop,
    Status,
    /// Capture devices for the microphone setting.
    ListMicrophones,
    /// The GPU the daemon watches.
    GpuInfo,
    /// Saves recordings in progress and exits.
    Shutdown,
    /// Asks the provider in `config` for a title of a sample text, without
    /// saving anything. `api_key`: a key typed in but not stored yet; else the
    /// keyring entry `config.api_key_ref`.
    AiTest {
        config: AiConfig,
        #[serde(default)]
        api_key: Option<Secret>,
    },
    /// Model IDs the provider in `config` offers (HTTP providers only).
    AiModels {
        config: AiConfig,
        #[serde(default)]
        api_key: Option<Secret>,
    },
    /// AI title and summary again from the newest transcript; the result
    /// shows up in List. Fails when AI notes are off.
    Resummarize { id: i64 },
    /// Transcribes the built-in test sentence with `model` (catalog id or
    /// path; empty: the configured one) in the transcription child of
    /// `variant` ("vulkan", "cpu", "cuda") and compares it with the known
    /// text. An ONNX model runs the sentence on the card (`cuda`) and on the
    /// processor and passes only when the card was faster
    /// (`AccelTestResult::cpu_ms`). Changes no setting; the caller saves one
    /// if it passed.
    AccelTest { variant: String, model: String },
    /// Puts one recording, typically a schnipsel, into the note folder
    /// (memos and gespräche are there anyway). Answers with the note's path
    /// relative to the folder; fails when the folder is off.
    KeepAsNote { id: i64 },
    /// Writes a diagnostics bundle (zip) into the data directory for the user
    /// to pass on: version, platform, status, config without keys and
    /// replacements, the last `log_lines` log lines, crash reports, GPU,
    /// microphones and models. Never audio, transcripts or keys.
    Diagnose {
        #[serde(default)]
        log_lines: Option<u32>,
    },
    /// Apps that play sound right now, to record one of them as the other
    /// side of a gespräch. Empty where only the whole desktop can be recorded
    /// (`MeetingDefaults::app_capture`).
    ListAudioApps,
    /// Starts a gespräch: the microphone plus `source` as the other side,
    /// whose people are `names`. Left out: the last source and the names
    /// remembered for the source (what the shortcut does). `me`: the user's
    /// name for the microphone track, which also becomes the `my_name` the
    /// daemon uses from now on ("" for the default); left out: the setting.
    /// Fails while one runs.
    MeetingStart {
        #[serde(default)]
        source: Option<MeetingSource>,
        #[serde(default)]
        names: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        me: Option<String>,
    },
    /// Changes source, names or the user's name of the running gespräch;
    /// left out stays. A new source records from now on, what came before stays.
    MeetingUpdate {
        #[serde(default)]
        source: Option<MeetingSource>,
        #[serde(default)]
        names: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        me: Option<String>,
    },
    /// Live peaks of both tracks of the running gespräch, for the meters of
    /// the meeting window; zeros while none runs.
    MeetingLevels,
    /// Ends the running gespräch and stores it.
    MeetingStop,
    /// What the meeting window starts with: last or given source, remembered
    /// names, the user's name, whether single apps can be recorded.
    MeetingDefaults {
        #[serde(default)]
        source: Option<MeetingSource>,
    },
    /// Forgets the remembered names of one source, or all of them.
    ForgetNames {
        #[serde(default)]
        source: Option<MeetingSource>,
    },
    /// Renames the speakers of a finished gespräch: `me` the microphone
    /// track ("" the default), `others` the other side as one label,
    /// `voices` each voice the speaker separation told apart, in the order
    /// of `MeetingInfo::voices` ("" its default "Speaker n"). Left out stays.
    /// Every transcript version, the AI notes and the note file follow; the
    /// new names are remembered for the gespräch's source. Fails for anything
    /// but a gespräch and while it is being transcribed.
    SetSpeakers {
        id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        me: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        others: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        voices: Option<Vec<String>>,
    },
    /// Moves a recording to the trash, on every synced device too: lists,
    /// queue and note folder leave it out, and the note file and audio
    /// NurVoice wrote for it into the note folder go (only files that carry
    /// its id). Its audio and text stay until `EmptyTrash`; `Restore` brings
    /// it back. Subscribers get `Event::Removed`. Fails while the recording
    /// is being transcribed.
    Delete { id: i64 },
    /// Takes a recording out of the trash (on every synced device); its note
    /// is written again.
    Restore { id: i64 },
    /// Deletes every recording in the trash for good, on every synced
    /// device: audio, transcript versions, AI notes. Answers how many.
    EmptyTrash,
    /// Deletes only the audio of a recording, in the archive and the note
    /// folder; text, title and notes stay. Fails for a recording without
    /// text, whose audio is all there is.
    DeleteAudio { id: i64 },
    /// `Delete` for every recording (into the trash); one being transcribed
    /// or recorded stays. Answers how many were moved.
    DeleteAll,
    /// Writes one recording (`id`) or all of them as Markdown notes (the
    /// format of the note folder, `vault`) with their audio into a new
    /// folder inside `dir`. Answers with that folder.
    Export {
        #[serde(default)]
        id: Option<i64>,
        dir: String,
    },
    /// Sets the tags of a recording (without `#`, doubles and blanks
    /// dropped); its note file shows them. Subscribers get `Event::Recording`.
    SetTags { id: i64, tags: Vec<String> },
    /// Shows transcript version `transcript` (an id of `Transcripts`) in
    /// list, detail and note file. The newest version that is no hand-edited
    /// one unpins: later transcriptions are shown again as they come.
    ShowVersion { id: i64, transcript: i64 },
    /// Switches the note folder on or off and moves it to `dir` (left out:
    /// as configured; "": the default `~/NurVoice`) without a restart; a
    /// new place is filled with every note. `audio`: copy the audio into the
    /// folder (left out: as configured). The caller keeps the config file;
    /// the daemon only applies the values. Answers once the folder runs.
    SetVault {
        on: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dir: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        audio: Option<bool>,
    },
    /// Pairs a device or service with the node API (`[node]` must be on).
    /// Answers with the pairing ticket, which the app shows as a QR code.
    /// It carries a one-time code that works for `valid_for_secs` (default
    /// 10 minutes, at most 24 hours); the client redeems it once for a
    /// token of its own, replacing an earlier pairing of the same name. A
    /// newer ticket for the name makes this one void. `own`: one of the
    /// user's devices (sync, priority, dictation); false: a foreign service
    /// that may only transcribe, last in line.
    Pair {
        name: String,
        #[serde(default = "own_default")]
        own: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        valid_for_secs: Option<u64>,
    },
    /// Pairs this node with another one as a client, from that node's
    /// ticket (`NV1…` or the link): redeems its code and answers the
    /// `[[node.peers]]` entry to add to the config.
    PairPeer { ticket: String },
    /// Removes the pairing of `name` and a ticket for it not redeemed yet;
    /// its token stops working at once.
    Unpair { name: String },
    /// The paired clients, without their tokens.
    PairedClients,
    /// Syncs with every `[[node.peers]]` entry now instead of after the
    /// next local change. Fails without peers or with the node API off.
    SyncNow,
    /// Stops the AI notes of recording `id` while they wait or run: the
    /// recording's AI status becomes failed with a note that it was
    /// cancelled. A program provider is stopped; an HTTP request runs out,
    /// and its answer is dropped.
    CancelAi { id: i64 },
    /// Turns this connection into an event stream (see the module docs). The
    /// first event is the current `Status`. `levels`: also the levels of a
    /// running gespräch, in steps and only when one changes.
    /// `app`: this is the app's window, which `Event::Open` may ask to show a
    /// recording; it answers that with `Shown`.
    Subscribe {
        #[serde(default)]
        levels: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        app: bool,
    },
    /// One recording as `List` with `brief` shows it (`Response::Recordings`,
    /// empty when there is none).
    Recording { id: i64 },
    /// The app shows recording `id` to the user, so a notification about it
    /// is done with; None: its window came to the front without one.
    Shown {
        #[serde(default)]
        id: Option<i64>,
    },
}

fn own_default() -> bool {
    true
}

/// `Pair`: what the phone scans.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingInfo {
    /// `NURVOICE://PAIR/NV1…`, the content of the QR code.
    pub uri: String,
    /// The same ticket as text to type or paste (`NV1…`).
    pub code: String,
    /// The node's shown name.
    pub node: String,
    /// The client the ticket was made for.
    pub client: String,
    /// When the ticket's code stops working (Unix seconds); 0 from a daemon
    /// before one-time codes.
    #[serde(default)]
    pub expires_at: i64,
    /// How long it works from now on, in seconds.
    #[serde(default)]
    pub valid_for_secs: u64,
}

/// `PairPeer`: the `[[node.peers]]` entry for the other node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// The other node's shown name.
    pub node: String,
    /// "https://host:port", empty when it is reached over iroh.
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iroh: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relays: Vec<String>,
    /// This node's device token there.
    pub token: String,
}

/// One entry of `PairedClients`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedClient {
    pub name: String,
    pub own: bool,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds of its last request with its token, to the minute or
    /// so; None before the first one, or from a daemon before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<i64>,
    /// Its id on the device list, when the pairing is bound to one of the
    /// own devices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

/// A row of `List` to page from: the next page starts after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub created_at: i64,
    pub id: i64,
}

impl Request {
    /// `List` the way old clients send it: whole rows, newest first.
    pub fn list(limit: u32) -> Self {
        Request::List { limit, brief: false, before: None, query: None }
    }
}

impl Request {
    /// Requests that may block for seconds (waiting for a key, the control
    /// loop, a transcription or a driver), so adapters run them off their
    /// event loop.
    pub fn is_slow(&self) -> bool {
        matches!(
            self,
            Request::CaptureHotkey { .. }
                | Request::TranscribeFile { .. }
                | Request::MicTestStart { .. }
                | Request::MicTestStop
                | Request::ListMicrophones
                | Request::GpuInfo
                | Request::Shutdown
                | Request::AiTest { .. }
                | Request::AiModels { .. }
                | Request::AccelTest { .. }
                | Request::KeepAsNote { .. }
                | Request::SetVault { .. }
                | Request::Diagnose { .. }
                | Request::Delete { .. }
                | Request::DeleteAudio { .. }
                | Request::DeleteAll
                | Request::Restore { .. }
                | Request::EmptyTrash
                | Request::Export { .. }
                | Request::ListAudioApps
                | Request::MeetingStart { .. }
                | Request::MeetingUpdate { .. }
                | Request::MeetingStop
                | Request::SetSpeakers { .. }
                | Request::PairPeer { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum Response {
    Pong(Pong),
    /// Accepted; nothing to report.
    Done,
    /// Rows of `List` as the archive stores them.
    Recordings(Value),
    Transcription {
        text: String,
        /// Effective language setting, "auto" for detection.
        language: String,
        model: String,
        segments: Vec<crate::asr_proto::Segment>,
    },
    /// Rows of `Transcripts`.
    Transcripts(Value),
    Timeline(Value),
    /// Captured chord, "" on Escape or timeout.
    Hotkey(String),
    Level(f64),
    MicTest(MicTestResult),
    Status(StatusInfo),
    Microphones(Vec<InputDevice>),
    /// None where the daemon cannot measure a GPU.
    Gpu(Option<GpuReport>),
    AiTest(AiTestResult),
    AiModels(Vec<String>),
    AccelTest(AccelTestResult),
    /// Path of a note file, relative to the note folder.
    Note(String),
    Diagnose(DiagnoseInfo),
    /// How many recordings `Delete`, `DeleteAudio`, `DeleteAll` or
    /// `EmptyTrash` removed.
    Deleted(u32),
    Export(ExportInfo),
    AudioApps(Vec<AudioApp>),
    MeetingDefaults(Box<MeetingDefaults>),
    MeetingLevels(MeetingLevels),
    Pairing(PairingInfo),
    Peer(PeerEntry),
    PairedClients(Vec<PairedClient>),
}

/// What the daemon pushes on a subscribed connection.
// a few events a second at most, each serialized right away: boxing the
// status would only add an allocation per event
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum Event {
    /// The status changed (recording, transcribing, hotkeys, gespräch ...);
    /// also the first event of every subscription. The GPU figures in it are
    /// only as fresh as the last change of something else.
    Status(StatusInfo),
    /// A recording is new or changed (status, transcript, title, AI notes);
    /// a brief row of `List`.
    Recording(Value),
    /// A transcript version of this recording was added; whoever shows its
    /// versions fetches them again.
    Transcript { id: i64 },
    /// A recording was deleted; whoever lists it drops the row.
    Removed { id: i64 },
    /// The daemon's configuration changed while it runs (the own name of a
    /// gespräch); whoever shows settings reads them again.
    Config,
    /// Levels of the running gespräch in steps of the meter, only to
    /// subscribers that asked for them, and only when a step changes.
    Levels(LevelSteps),
    /// The user clicked a notification: come to the front and show this
    /// recording (None: just come). `token` lets the window take the focus.
    /// Only to the app (`Subscribe` with `app`), which answers with `Shown`.
    Open {
        id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
    },
    /// The client did not keep up; the daemon ends the stream after this.
    /// Reconnect and fetch the state once.
    Lagged,
}

/// Levels of microphone and other side as lit segments of a meter with
/// `LevelSteps::MAX` segments on a -60..0 dB scale.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LevelSteps {
    pub mic: u8,
    pub other: u8,
}

impl LevelSteps {
    pub const MAX: u8 = 32;

    /// A peak 0..1 as lit segments: one per 60/32 dB above -60 dBFS.
    pub fn step(peak: f64) -> u8 {
        let db = 20.0 * peak.max(1e-5).log10();
        let frac = ((db + 60.0) / 60.0).clamp(0.0, 1.0);
        (frac * Self::MAX as f64).ceil() as u8
    }

    pub fn of(levels: crate::meeting::MeetingLevels) -> Self {
        Self { mic: Self::step(levels.mic), other: Self::step(levels.other) }
    }

    /// A step as the meter's 0..1 value: exactly `step` segments lit.
    pub fn fraction(step: u8) -> f32 {
        f32::from(step.min(Self::MAX)) / f32::from(Self::MAX)
    }
}

/// What `Export` wrote.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ExportInfo {
    /// The new folder.
    pub path: String,
    /// Notes written (one per recording).
    pub notes: u32,
    /// Audio files copied.
    pub audio: u32,
}

/// A written diagnostics bundle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiagnoseInfo {
    /// The zip file.
    pub path: String,
    /// Names of the files inside.
    pub files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pong {
    pub protocol: u32,
    /// Version of the daemon binary.
    pub daemon: String,
    pub pid: u32,
}

/// What the daemon is doing right now.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusInfo {
    pub short_recording: bool,
    pub long_recording: bool,
    #[serde(default)]
    pub meeting_recording: bool,
    pub mic_test: bool,
    pub queued_job_running: Option<i64>,
    pub gpu_idle_secs: Option<u64>,
    /// Why the next queued job is waiting, cleared when it starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_wait_reason: Option<String>,
    pub last_gpu_util: Option<u32>,
    pub last_vram_free_mb: Option<u64>,
    /// The GPU's memory at that sample (used plus free).
    #[serde(default)]
    pub last_vram_total_mb: Option<u64>,
    /// Model the transcription child holds right now; `None` while none runs.
    #[serde(default)]
    pub asr_model: Option<String>,
    /// What that model can do (language choice, timestamps, translation ...).
    #[serde(default)]
    pub asr_caps: Option<crate::asr_proto::Caps>,
    /// The transcription child is starting and loading its model.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub asr_loading: bool,
    /// Why the model did not load the last time it was asked to; cleared by
    /// the next load that works.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asr_error: Option<String>,
    /// Why config.toml was not taken (an unknown key, a wrong value): the
    /// service runs on what it last accepted, at its start on the last good
    /// copy of the file or else the defaults, until the file is fixed. None
    /// while the file is fine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_error: Option<String>,
    /// The service started on a fallback. Independent of later file edits.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub config_restricted: bool,
    /// The valid file differs from the settings selected at startup.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub config_restart: bool,
    /// The configured speech model is not on disk (not downloaded yet, or
    /// removed): a dictation cannot be transcribed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub model_missing: bool,
    /// The user paused the hotkeys (tray menu): they start no recording
    /// until resumed. Not kept over a restart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    /// Whether the hotkeys can work.
    #[serde(default)]
    pub hotkeys: HotkeyState,
    /// Keyboards the hotkeys are read from (the Linux grab); 0 with none, or
    /// without access to them.
    #[serde(default)]
    pub keyboards: u32,
    /// Whether the daemon may write /dev/uinput, which the paste keyboard
    /// and the mirrors of grabbed keyboards need (Linux); None elsewhere.
    #[serde(default)]
    pub uinput: Option<bool>,
    /// How the recording indicator reaches the screen.
    #[serde(default)]
    pub overlay: OverlayKind,
    /// The newest crash report the user has not seen yet, found when the
    /// daemon started (`crash::last_unseen`).
    #[serde(default)]
    pub last_crash: Option<Box<crate::crash::CrashInfo>>,
    /// The running gespräch: source, names, echo cancellation, loudspeaker
    /// and the consent note; None while none runs.
    #[serde(default)]
    pub meeting: Option<Box<MeetingStatus>>,
    /// Days a schnipsel keeps its audio, as the daemon applies it (config or
    /// the archive's default); 0 for good. None from a daemon before the rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet_audio_days: Option<u32>,
    /// The note folder as the daemon runs it; None from a daemon before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault: Option<VaultStatus>,
    /// How syncing with other devices went since the daemon started; None
    /// before the first round.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync: Option<Box<SyncHealth>>,
    /// The node API's connections (home network, relay, bridge, push,
    /// peers); None while the node is off, or from a daemon before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<Box<NetStatus>>,
}

/// The node API's connections in `StatusInfo`. Each part changes only when
/// something happens there (a relay connects, a sync round ends, a push
/// goes out), never on a clock.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetStatus {
    pub lan: LanStatus,
    /// None while iroh is off.
    pub relay: Option<RelayStatus>,
    /// None without a Connect bridge.
    pub bridge: Option<BridgeStatus>,
    /// None before the first notification went out.
    pub push: Option<PushStatus>,
    /// The `[[node.peers]]` entries, in the order of the config.
    pub peers: Vec<PeerStatus>,
    /// A sync round with the peers runs.
    pub syncing: bool,
    /// Another number whenever `GET /local/v1/devices` would answer something
    /// else: a device came, went, was added, removed or renamed. Starts anew
    /// with the daemon.
    pub devices_revision: u64,
}

/// The home network: whether the node is announced over Bonjour, and the
/// addresses it is reachable at there ("192.0.2.20:47321").
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LanStatus {
    pub bonjour: bool,
    pub addrs: Vec<String>,
}

/// iroh's home relay.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RelayStatus {
    /// Some relay is configured at all (`relays = ["none"]` turns them off).
    pub configured: bool,
    /// The relay connected right now; None while none is.
    pub connected: Option<String>,
    /// The last connection error of a relay.
    pub last_error: Option<String>,
}

/// The Connect bridge's mailbox poll.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BridgeStatus {
    /// The last listing went through.
    pub ok: bool,
    /// Unix seconds since it is in this state.
    pub since: i64,
    /// While failing: Unix seconds of the next try.
    pub next_try: Option<i64>,
    pub last_error: Option<String>,
}

/// The last job notification (push, webhook, ntfy).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PushStatus {
    /// Unix seconds.
    pub at: i64,
    pub sent: u32,
    pub failed: u32,
    /// Why the last failed one failed.
    pub error: Option<String>,
}

/// Syncing with one `[[node.peers]]` entry since the daemon started.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerStatus {
    /// Its address or iroh endpoint, as the config names it.
    pub name: String,
    /// Unix seconds of the last round that went through; 0 none yet.
    pub last_ok: i64,
    /// Unix seconds of the last round, either way; 0 none yet.
    pub last_try: i64,
    /// Why the last round failed; None when it went through.
    pub last_error: Option<String>,
    /// The last round failed because there was no connection.
    pub unreachable: bool,
    /// Its id on the device list, once known.
    pub device: Option<String>,
}

/// Sync with other devices in `StatusInfo`: the counts of ops that could
/// not be taken in as they came, summed over the rounds since the daemon
/// started, and what is left now.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncHealth {
    /// Unix seconds of the last round that went through, either way.
    pub last_round: i64,
    /// The device or address of the last round.
    pub last_peer: Option<String>,
    /// Why the last round failed; None when it went through.
    pub last_error: Option<String>,
    pub applied: u64,
    /// Ops held back after the last round because an earlier one of their
    /// device is still missing.
    pub waiting: u64,
    /// Invalid ops, or stamped too far ahead.
    pub rejected: u64,
    /// Stubs of purged recordings that wait for the purge.
    pub unconfirmed_stubs: u64,
    /// Ops under a number already held with other content.
    pub conflicting: u64,
    /// Ops from a clock too far ahead, waiting until this one catches up.
    pub clock_skewed: u64,
    /// Own ops stamped anew after the device id was found reused.
    pub reissued: u64,
    /// The device id this archive gave up because a peer held more of its
    /// ops (restored from a backup or copied).
    pub rotated_from: Option<String>,
    /// Local changes whose ops wait to go into the sync log.
    pub outbox: u64,
}

/// The note folder in `StatusInfo`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultStatus {
    pub on: bool,
    /// The folder in use, or the one it would use when switched on.
    pub dir: String,
    /// Audio is copied into the folder and embedded in the notes.
    #[serde(default = "yes")]
    pub audio: bool,
}

fn yes() -> bool {
    true
}

/// What the hotkey backend holds.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HotkeyState {
    /// Not started yet, or a daemon from before this field.
    #[default]
    Unknown,
    /// Linux: this many keyboards are grabbed; 0 when none matched.
    Keyboards { count: u32 },
    /// Windows: the keyboard hook runs and sees every keyboard.
    Hook,
    /// The daemon may not open `device` ("/dev/input" or "/dev/uinput"), so
    /// no hotkey works.
    NoAccess { device: String },
}

/// How the recording indicator reaches the screen.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayKind {
    /// Not decided yet, or a daemon from before this field.
    #[default]
    Unknown,
    /// Switched off in the config.
    Off,
    /// Linux: a layer-shell surface (KDE Plasma, Sway, Hyprland ...).
    LayerShell,
    /// Linux: an X11 window, where the compositor has no layer shell (GNOME)
    /// or the session is X11.
    X11,
    /// No way to draw it: a notification announces each recording.
    Notification,
    /// Windows: a layered window of its own.
    Window,
}

impl HotkeyState {
    /// The Linux grab's state from what its device threads saw: grabbed
    /// keyboards win; with none, a refused open explains why.
    pub fn of_grab(grabbed: u32, input_denied: bool, uinput_denied: bool) -> Self {
        match (grabbed, input_denied, uinput_denied) {
            (n, _, _) if n > 0 => HotkeyState::Keyboards { count: n },
            (_, true, _) => HotkeyState::NoAccess { device: "/dev/input".into() },
            (_, _, true) => HotkeyState::NoAccess { device: "/dev/uinput".into() },
            _ => HotkeyState::Keyboards { count: 0 },
        }
    }

    /// The hotkeys can fire.
    pub fn ready(&self) -> bool {
        matches!(self, HotkeyState::Keyboards { count } if *count > 0) || *self == HotkeyState::Hook
    }
}

impl StatusInfo {
    /// Something records; a restart now would cut it.
    pub fn recording(&self) -> bool {
        self.short_recording || self.long_recording || self.meeting_recording || self.mic_test
    }
}

/// Level figures of a microphone test, in dBFS.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MicStats {
    pub secs: f32,
    pub peak_db: f32,
    /// Loud 20 ms windows (90th percentile): the speech.
    pub speech_db: f32,
    /// Quiet 20 ms windows (10th percentile): the background.
    pub noise_db: f32,
    pub clipped_pct: f32,
    /// 16-bit WAV of the test for listening back.
    pub wav: String,
}

/// A finished microphone test: the figures plus what Whisper understood, or
/// why it understood nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MicTestResult {
    #[serde(flatten)]
    pub stats: MicStats,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuReport {
    pub name: String,
    pub vram_total_mb: u64,
    /// None when the current load could not be read.
    pub vram_free_mb: Option<u64>,
    #[serde(default)]
    pub vendor: crate::ports::GpuVendor,
    /// Builds of the transcription child installed next to the daemon
    /// ("cpu", "cuda", "vulkan").
    #[serde(default)]
    pub asr_variants: Vec<String>,
}

/// Outcome of `AccelTest`: what the child heard against the known sentence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccelTestResult {
    pub passed: bool,
    /// Word error rate, 0 = every word right.
    pub wer: f64,
    /// Words that were wrong, missing or extra.
    pub errors: u32,
    pub words: u32,
    pub heard: String,
    pub expected: String,
    /// Load plus transcription; for an ONNX model the card's transcription alone.
    pub elapsed_ms: u64,
    /// ONNX models only: the same sentence on the processor, transcription
    /// alone; the card passes only when `elapsed_ms` is below it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorKind {
    /// The request was understood but did not work.
    Failed,
    /// Bad parameters or an unknown method.
    InvalidArgs,
    /// The request speaks another protocol version.
    Version,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
}

impl Error {
    pub fn failed(e: impl std::fmt::Display) -> Self {
        Self { kind: ErrorKind::Failed, message: e.to_string() }
    }
    pub fn invalid(e: impl std::fmt::Display) -> Self {
        Self { kind: ErrorKind::InvalidArgs, message: e.to_string() }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// Answers requests; the daemon implements it once, and every transport
/// (the local socket) calls it. May block, see `Request::is_slow`.
pub trait Handler: Send + Sync + 'static {
    fn handle(&self, req: Request) -> Result<Response, Error>;

    /// Long-running socket requests can stop when their caller goes away.
    fn handle_connected(&self, req: Request, _connected: &dyn Fn() -> bool) -> Result<Response, Error> {
        self.handle(req)
    }

    /// Events for one subscribed connection, until the receiver is dropped
    /// or the sender side gives up on it. The socket transport calls this for
    /// `Subscribe`; `handle` never sees that request.
    fn subscribe(&self, levels: bool, app: bool) -> Result<std::sync::mpsc::Receiver<Event>, Error> {
        let _ = (levels, app);
        Err(Error::invalid("this transport sends no events"))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventLine {
    pub v: u32,
    pub event: Event,
}

/// One event as a line without the trailing newline.
pub fn encode_event(event: &Event) -> String {
    serde_json::to_string(&EventLine { v: VERSION, event: event.clone() }).expect("events always serialize")
}

/// Parses a line of a subscribed connection: an event, or None for a line
/// that is none (an event type a newer daemon added is skipped this way).
pub fn decode_event(line: &str) -> Result<Option<Event>, String> {
    let raw: Value = serde_json::from_str(line).map_err(|e| format!("bad event: {e}"))?;
    match raw.get("event") {
        None => Err(format!("not an event: {line}")),
        Some(e) => Ok(serde_json::from_value::<Event>(e.clone()).ok()),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestLine {
    pub v: u32,
    #[serde(flatten)]
    pub req: Request,
}

// one answer per request, serialized right away
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Ok(Response),
    Err(Error),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponseLine {
    pub v: u32,
    #[serde(flatten)]
    pub outcome: Outcome,
}

/// One request as a line without the trailing newline.
pub fn encode_request(req: &Request) -> String {
    serde_json::to_string(&RequestLine { v: VERSION, req: req.clone() }).expect("requests always serialize")
}

/// Parses a request line; the error is the response line to send back.
pub fn decode_request(line: &str) -> Result<Request, Error> {
    let raw: Value = serde_json::from_str(line).map_err(|e| Error::invalid(format!("not JSON: {e}")))?;
    match raw.get("v").and_then(Value::as_u64) {
        Some(v) if v == VERSION as u64 => {}
        v => {
            return Err(Error {
                kind: ErrorKind::Version,
                message: format!("protocol version {v:?} not supported, the daemon speaks {VERSION}"),
            });
        }
    }
    serde_json::from_value::<RequestLine>(raw).map(|l| l.req).map_err(|e| Error::invalid(format!("bad request: {e}")))
}

pub fn encode_response(outcome: Result<Response, Error>) -> String {
    let outcome = match outcome {
        Ok(r) => Outcome::Ok(r),
        Err(e) => Outcome::Err(e),
    };
    // a Value with non-string map keys cannot occur: every Value here came from JSON
    serde_json::to_string(&ResponseLine { v: VERSION, outcome }).unwrap_or_else(|e| {
        serde_json::to_string(&ResponseLine { v: VERSION, outcome: Outcome::Err(Error::failed(e)) }).unwrap()
    })
}

/// Parses a response line. The outer error means the line itself was broken.
pub fn decode_response(line: &str) -> Result<Result<Response, Error>, String> {
    let l: ResponseLine = serde_json::from_str(line).map_err(|e| format!("bad response: {e}"))?;
    Ok(match l.outcome {
        Outcome::Ok(r) => Ok(r),
        Outcome::Err(e) => Err(e),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn every_request() -> Vec<Request> {
        vec![
            Request::Ping,
            Request::list(20),
            Request::List { limit: 200, brief: true, before: Some(Cursor { created_at: 1_700_000_000, id: 42 }), query: None },
            Request::List { limit: 50, brief: true, before: None, query: Some("Release".into()) },
            Request::Subscribe { levels: false, app: false },
            Request::Subscribe { levels: true, app: true },
            Request::Recording { id: 7 },
            Request::Shown { id: Some(7) },
            Request::Shown { id: None },
            Request::TranscribeNow { id: None },
            Request::TranscribeNow { id: Some(7) },
            Request::TranscribeFile { path: "/tmp/a b.opus".into(), language: Some("de".into()), model: Some("tiny".into()), keep: true },
            Request::TranscribeFile { path: "/tmp/a.wav".into(), language: None, model: None, keep: false },
            Request::Retranscribe { id: 7, params: json!({"beam_size": 1}) },
            Request::Transcripts { id: 7 },
            Request::Timeline { id: 7 },
            Request::CaptureHotkey { timeout_secs: 15 },
            Request::MicTestStart { mic: String::new(), gain_db: 6.0, denoise: true },
            Request::MicTestLevel,
            Request::MicTestStop,
            Request::Status,
            Request::ListMicrophones,
            Request::GpuInfo,
            Request::Shutdown,
            Request::AiTest { config: crate::ai::PRESETS[0].config(), api_key: Some(Secret("sk-x".into())) },
            Request::AiModels { config: AiConfig::default(), api_key: None },
            Request::Resummarize { id: 7 },
            Request::AccelTest { variant: "vulkan".into(), model: String::new() },
            Request::KeepAsNote { id: 7 },
            Request::SetTags { id: 7, tags: vec!["arbeit".into(), "idee".into()] },
            Request::ShowVersion { id: 7, transcript: 12 },
            Request::SetVault { on: true, dir: None, audio: None },
            Request::SetVault { on: false, dir: Some("/srv/notizen".into()), audio: Some(false) },
            Request::Diagnose { log_lines: None },
            Request::Diagnose { log_lines: Some(50) },
            Request::ListAudioApps,
            Request::MeetingStart { source: None, names: None, me: None },
            Request::MeetingStart {
                source: Some(MeetingSource::App { id: "TestCall".into(), name: "Test Call".into() }),
                names: Some(vec!["Sam".into()]),
                me: None,
            },
            Request::MeetingUpdate { source: Some(MeetingSource::Desktop), names: None, me: Some("Alex".into()) },
            Request::MeetingLevels,
            Request::MeetingStop,
            Request::MeetingDefaults { source: None },
            Request::ForgetNames { source: Some(MeetingSource::Desktop) },
            Request::ForgetNames { source: None },
            Request::SetSpeakers { id: 4, me: None, others: None, voices: Some(vec!["Anna".into(), String::new()]) },
            Request::SetSpeakers { id: 5, me: Some(String::new()), others: Some(vec!["Sam".into()]), voices: None },
            Request::PairedClients,
            Request::SyncNow,
            Request::CancelAi { id: 7 },
        ]
    }

    #[test]
    fn requests_round_trip() {
        for req in every_request() {
            let line = encode_request(&req);
            assert!(!line.contains('\n'));
            assert_eq!(decode_request(&line).unwrap(), req, "{line}");
        }
    }

    #[test]
    fn wire_format_is_flat_and_readable() {
        assert_eq!(encode_request(&Request::Ping), r#"{"v":1,"method":"Ping"}"#);
        // the old shape stays byte for byte what old daemons parse
        assert_eq!(encode_request(&Request::list(3)), r#"{"v":1,"method":"List","params":{"limit":3}}"#);
        assert_eq!(decode_request(r#"{"v":1,"method":"List","params":{"limit":3}}"#).unwrap(), Request::list(3));
        assert_eq!(
            encode_request(&Request::List { limit: 3, brief: true, before: Some(Cursor { created_at: 5, id: 9 }), query: None }),
            r#"{"v":1,"method":"List","params":{"limit":3,"brief":true,"before":{"created_at":5,"id":9}}}"#
        );
        assert_eq!(decode_request(r#"{"v":1,"method":"Subscribe","params":{}}"#).unwrap(), Request::Subscribe { levels: false, app: false });
        // hand-written lines without optional parts
        assert_eq!(decode_request(r#"{"v":1,"method":"Status"}"#).unwrap(), Request::Status);
        assert_eq!(decode_request(r#"{"v":1,"method":"Diagnose","params":{}}"#).unwrap(), Request::Diagnose { log_lines: None });
        assert_eq!(
            decode_request(r#"{"v":1,"method":"MeetingStart","params":{}}"#).unwrap(),
            Request::MeetingStart { source: None, names: None, me: None }
        );
        assert_eq!(
            decode_request(r#"{"v":1,"method":"MeetingStart","params":{"source":{"type":"app","id":"TestCall"},"names":["Sam"]}}"#)
                .unwrap(),
            Request::MeetingStart {
                source: Some(MeetingSource::App { id: "TestCall".into(), name: String::new() }),
                names: Some(vec!["Sam".into()]),
                me: None,
            }
        );
        assert_eq!(encode_request(&Request::MeetingStop), r#"{"v":1,"method":"MeetingStop"}"#);
        assert_eq!(
            decode_request(r#"{"v":1,"method":"SetVault","params":{"on":true}}"#).unwrap(),
            Request::SetVault { on: true, dir: None, audio: None }
        );
        // a status without the note folder (an older daemon) still reads
        let st: StatusInfo = serde_json::from_str(r#"{"short_recording":false,"long_recording":false,"mic_test":false,"queued_job_running":null,"gpu_idle_secs":null,"last_gpu_util":null,"last_vram_free_mb":null}"#).unwrap();
        assert_eq!(st.vault, None);
        assert_eq!(st.net, None);
        // a pairing from a daemon before last_seen, and the new requests by hand
        let p: PairedClient = serde_json::from_str(r#"{"name":"Phone","own":true,"created_at":5}"#).unwrap();
        assert_eq!(p.last_seen, None);
        assert_eq!(encode_request(&Request::SyncNow), r#"{"v":1,"method":"SyncNow"}"#);
        assert_eq!(decode_request(r#"{"v":1,"method":"CancelAi","params":{"id":3}}"#).unwrap(), Request::CancelAi { id: 3 });
        let v: VaultStatus = serde_json::from_str(r#"{"on":true,"dir":"/x"}"#).unwrap();
        assert!(v.audio, "audio is copied unless the daemon says otherwise");
        assert_eq!(
            decode_request(r#"{"v":1,"method":"Retranscribe","params":{"id":3}}"#).unwrap(),
            Request::Retranscribe { id: 3, params: Value::Null }
        );
        let ok = encode_response(Ok(Response::Level(0.5)));
        assert_eq!(ok, r#"{"v":1,"ok":{"type":"Level","data":0.5}}"#);
        assert_eq!(encode_response(Ok(Response::Done)), r#"{"v":1,"ok":{"type":"Done"}}"#);
        let err = encode_response(Err(Error::invalid("nope")));
        assert_eq!(err, r#"{"v":1,"err":{"kind":"InvalidArgs","message":"nope"}}"#);
    }

    #[test]
    fn ai_requests_are_readable_and_hide_the_key_in_debug() {
        let line = r#"{"v":1,"method":"AiModels","params":{"config":{"provider":"openai","url":"http://localhost:11434"}}}"#;
        match decode_request(line).unwrap() {
            Request::AiModels { config, api_key: None } => {
                assert_eq!(config.url, "http://localhost:11434");
                assert!(!config.enabled, "a partial config is off");
            }
            r => panic!("{r:?}"),
        }
        let req = Request::AiTest { config: AiConfig::default(), api_key: Some(Secret("sk-geheim".into())) };
        assert!(!format!("{req:?}").contains("geheim"));
        assert!(req.is_slow());
        assert!(!Request::Resummarize { id: 1 }.is_slow());
        // the note folder's thread may be busy with a first export
        assert!(Request::KeepAsNote { id: 1 }.is_slow());
    }

    #[test]
    fn other_versions_and_garbage_are_refused() {
        let e = decode_request(r#"{"v":2,"method":"Ping"}"#).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Version);
        assert_eq!(decode_request(r#"{"method":"Ping"}"#).unwrap_err().kind, ErrorKind::Version);
        assert_eq!(decode_request(r#"{"v":1,"method":"Explode"}"#).unwrap_err().kind, ErrorKind::InvalidArgs);
        assert_eq!(decode_request("hello").unwrap_err().kind, ErrorKind::InvalidArgs);
    }

    #[test]
    fn responses_round_trip() {
        let stats = MicStats { secs: 2.0, peak_db: -3.0, speech_db: -20.0, noise_db: -60.0, clipped_pct: 0.0, wav: "/tmp/x.wav".into() };
        let all = vec![
            Response::Pong(Pong { protocol: VERSION, daemon: "0.1.0".into(), pid: 1 }),
            Response::Done,
            Response::Recordings(json!([{"id": 1, "kind": "snippet"}])),
            Response::Transcripts(json!([])),
            Response::Timeline(json!([])),
            Response::Transcription {
                text: "hello".into(), language: "en".into(), model: "tiny".into(),
                segments: vec![crate::asr_proto::Segment::new(0, 750, "hello")],
            },
            Response::Hotkey("ctrl+a".into()),
            Response::Level(0.25),
            Response::MicTest(MicTestResult { stats: stats.clone(), text: Some("hallo".into()), error: None }),
            Response::Status(StatusInfo { mic_test: true, ..Default::default() }),
            Response::Status(StatusInfo { hotkeys: HotkeyState::Keyboards { count: 2 }, ..Default::default() }),
            Response::Status(StatusInfo { hotkeys: HotkeyState::NoAccess { device: "/dev/uinput".into() }, ..Default::default() }),
            Response::Status(StatusInfo { hotkeys: HotkeyState::Hook, ..Default::default() }),
            Response::Status(StatusInfo {
                hotkeys: HotkeyState::Keyboards { count: 2 },
                keyboards: 2,
                uinput: Some(true),
                overlay: OverlayKind::X11,
                ..Default::default()
            }),
            Response::Microphones(vec![InputDevice { id: "alsa_input.usb".into(), name: "USB".into() }]),
            Response::Gpu(Some(GpuReport {
                name: "RTX".into(),
                vram_total_mb: 8192,
                vram_free_mb: None,
                vendor: crate::ports::GpuVendor::Nvidia,
                asr_variants: vec!["cpu".into(), "cuda".into()],
            })),
            Response::AccelTest(AccelTestResult {
                passed: false,
                wer: 0.25,
                errors: 4,
                words: 16,
                heard: "x".into(),
                expected: "y".into(),
                elapsed_ms: 900,
                cpu_ms: Some(400),
            }),
            Response::Gpu(None),
            Response::AiTest(AiTestResult { title: "Release am Freitag".into(), elapsed_ms: 812 }),
            Response::AiModels(vec!["claude-haiku-5-5".into()]),
            Response::Diagnose(DiagnoseInfo { path: "/d/nurvoice-diagnose.zip".into(), files: vec!["info.txt".into()] }),
            Response::AudioApps(vec![AudioApp {
                id: "Firefox".into(),
                name: "Firefox".into(),
                icon: Some("firefox".into()),
                binary: Some("firefox".into()),
                streams: 2,
            }]),
            Response::MeetingDefaults(Box::new(MeetingDefaults {
                source: MeetingSource::Desktop,
                names: vec!["Sam".into()],
                app_capture: true,
                consent_key: crate::meeting::CONSENT_KEY.into(),
                ..Default::default()
            })),
            Response::MeetingLevels(MeetingLevels { mic: 0.25, other: 0.5 }),
            Response::Status(StatusInfo {
                meeting_recording: true,
                meeting: Some(Box::new(MeetingStatus {
                    source: MeetingSource::App { id: "TestCall".into(), name: String::new() },
                    names: vec!["Sam".into()],
                    echo_cancel: true,
                    output_speaker: Some(false),
                    ..Default::default()
                })),
                ..Default::default()
            }),
            Response::PairedClients(vec![
                PairedClient { name: "Phone".into(), own: true, created_at: 5, last_seen: Some(9), device: Some("0b6c1f2e-5a51-4c7e-9a70-1d2f3a4b5c01".into()) },
                PairedClient { name: "Old".into(), own: false, created_at: 5, last_seen: None, device: None },
            ]),
            Response::Status(StatusInfo {
                net: Some(Box::new(NetStatus {
                    lan: LanStatus { bonjour: true, addrs: vec!["192.0.2.20:47321".into()] },
                    relay: Some(RelayStatus { configured: true, connected: None, last_error: Some("dns".into()) }),
                    bridge: Some(BridgeStatus { ok: false, since: 3, next_try: Some(9), last_error: Some("502".into()) }),
                    push: Some(PushStatus { at: 4, sent: 1, failed: 1, error: Some("timeout".into()) }),
                    peers: vec![PeerStatus { name: "https://10.0.0.2:47321".into(), last_ok: 1, last_try: 2, last_error: Some("refused".into()), unreachable: true, device: Some("d".into()) }],
                    syncing: true,
                    devices_revision: 3,
                })),
                ..Default::default()
            }),
            Response::Status(StatusInfo {
                last_crash: Some(Box::new(crate::crash::CrashInfo {
                    file: "nurvoiced-20261114T032245Z-42.txt".into(),
                    program: "nurvoiced".into(),
                    version: "0.1.0".into(),
                    time: "2026-11-14T03:22:45Z".into(),
                    message: "boom".into(),
                })),
                ..Default::default()
            }),
        ];
        for r in all {
            let line = encode_response(Ok(r.clone()));
            assert_eq!(decode_response(&line).unwrap().unwrap(), r, "{line}");
        }
        let e = decode_response(&encode_response(Err(Error::failed("x")))).unwrap().unwrap_err();
        assert_eq!(e, Error::failed("x"));
    }

    #[test]
    fn events_round_trip_and_unknown_ones_are_skipped() {
        let all = vec![
            Event::Status(StatusInfo { short_recording: true, ..Default::default() }),
            Event::Recording(json!({"id": 7, "kind": "memo", "status": "done", "preview": "hallo"})),
            Event::Transcript { id: 7 },
            Event::Config,
            Event::Levels(LevelSteps { mic: 12, other: 0 }),
            Event::Lagged,
        ];
        for e in all {
            let line = encode_event(&e);
            assert!(!line.contains('\n'));
            assert_eq!(decode_event(&line).unwrap(), Some(e), "{line}");
        }
        assert_eq!(encode_event(&Event::Transcript { id: 3 }), r#"{"v":1,"event":{"type":"Transcript","data":{"id":3}}}"#);
        assert_eq!(encode_event(&Event::Config), r#"{"v":1,"event":{"type":"Config"}}"#);
        // a newer daemon's event type is no error, just nothing to act on
        assert_eq!(decode_event(r#"{"v":1,"event":{"type":"Weather","data":1}}"#).unwrap(), None);
        // a response line on an event stream is
        assert!(decode_event(r#"{"v":1,"ok":{"type":"Done"}}"#).is_err());
    }

    #[test]
    fn level_steps_match_the_meter() {
        assert_eq!(LevelSteps::step(0.0), 0);
        assert_eq!(LevelSteps::step(1e-6), 0);
        assert_eq!(LevelSteps::step(1.0), LevelSteps::MAX);
        assert_eq!(LevelSteps::step(2.0), LevelSteps::MAX);
        // -30 dBFS is half the scale
        assert_eq!(LevelSteps::step(10f64.powf(-30.0 / 20.0)), 16);
        assert_eq!(LevelSteps::step(10f64.powf(-29.0 / 20.0)), 17);
        // the meter lights segment i while its value is above i / 32
        for step in 0..=LevelSteps::MAX {
            let v = LevelSteps::fraction(step);
            let lit = (0..LevelSteps::MAX).filter(|i| v > f32::from(*i) / f32::from(LevelSteps::MAX)).count();
            assert_eq!(lit, step as usize);
        }
    }

    #[test]
    fn hotkey_state_from_the_grab_and_on_the_wire() {
        assert_eq!(HotkeyState::of_grab(2, true, true), HotkeyState::Keyboards { count: 2 });
        assert_eq!(HotkeyState::of_grab(0, true, false), HotkeyState::NoAccess { device: "/dev/input".into() });
        assert_eq!(HotkeyState::of_grab(0, false, true), HotkeyState::NoAccess { device: "/dev/uinput".into() });
        assert_eq!(HotkeyState::of_grab(0, false, false), HotkeyState::Keyboards { count: 0 });
        assert!(HotkeyState::Keyboards { count: 1 }.ready() && HotkeyState::Hook.ready());
        assert!(!HotkeyState::Keyboards { count: 0 }.ready() && !HotkeyState::Unknown.ready());
        let v = serde_json::to_value(StatusInfo { hotkeys: HotkeyState::Keyboards { count: 1 }, ..Default::default() }).unwrap();
        assert_eq!(v["hotkeys"], json!({"state": "keyboards", "count": 1}));
        // a status from a daemon without the field
        let old: StatusInfo = serde_json::from_value(json!({"short_recording": false, "long_recording": false, "mic_test": false,
            "queued_job_running": null, "gpu_idle_secs": null, "last_gpu_util": null, "last_vram_free_mb": null})).unwrap();
        assert_eq!(old.hotkeys, HotkeyState::Unknown);
        assert_eq!(old.last_crash, None);
        assert_eq!((old.keyboards, old.uinput, old.overlay), (0, None, OverlayKind::Unknown));
    }

    /// What `nurvoicectl status` prints for the desktop: grabbed keyboards,
    /// access to /dev/uinput and the kind of indicator.
    #[test]
    fn status_names_keyboards_uinput_and_overlay() {
        let s = StatusInfo {
            hotkeys: HotkeyState::NoAccess { device: "/dev/input".into() },
            keyboards: 0,
            uinput: Some(false),
            overlay: OverlayKind::LayerShell,
            ..Default::default()
        };
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["hotkeys"], json!({"state": "no_access", "device": "/dev/input"}));
        assert_eq!((&v["keyboards"], &v["uinput"], &v["overlay"]), (&json!(0), &json!(false), &json!("layer_shell")));
        for (kind, name) in [
            (OverlayKind::Unknown, "unknown"),
            (OverlayKind::Off, "off"),
            (OverlayKind::X11, "x11"),
            (OverlayKind::Notification, "notification"),
            (OverlayKind::Window, "window"),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), json!(name));
        }
        let back: StatusInfo = serde_json::from_value(v).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn mic_test_result_is_flat() {
        let stats = MicStats { secs: 1.0, peak_db: 0.0, speech_db: 0.0, noise_db: 0.0, clipped_pct: 0.0, wav: "w".into() };
        let v = serde_json::to_value(MicTestResult { stats, text: Some("t".into()), error: None }).unwrap();
        assert_eq!(v["speech_db"], 0.0);
        assert_eq!(v["text"], "t");
        assert!(v.get("error").is_none());
    }
}
