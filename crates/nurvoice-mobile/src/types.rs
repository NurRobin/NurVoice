//! Records and enums that cross the Swift boundary. Ids travel as their
//! text form (UUIDs, 64-hex hashes), times as Unix milliseconds.

use std::collections::HashMap;

use nurvoice_proto::sync::{RecordingKind, TrackRole};

/// What the app passes when it opens the core.
#[derive(Clone, Debug, uniffi::Record)]
pub struct CoreConfig {
    /// Directory for the database, the audio files and staging files
    /// (Application Support, with iOS Data Protection).
    pub data_dir: String,
    /// `source` tag sent with transcription requests, e.g. `ios`.
    pub source: String,
    /// NurVoice Connect base URL (`https://...`); `None` turns the bridge
    /// and the Connect relay default off. There is no built-in default.
    pub connect_url: Option<String>,
    /// iroh relays to use when a ticket names none; empty means the n0
    /// relays.
    pub relay_urls: Vec<String>,
    /// Use iroh at all (binds an endpoint on demand).
    pub iroh_enabled: bool,
    /// Use the bridge when no direct way works.
    pub bridge_enabled: bool,
}

/// The node kinds of a [`nurvoice_proto::api::Roles`] set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum Role {
    Collection,
    Compute,
    Router,
}

/// A paired node as the app shows it. The token never leaves the core.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct PairedNode {
    pub device: String,
    pub name: String,
    pub roles: Vec<Role>,
    /// Base URLs in the order to try.
    pub addrs: Vec<String>,
    /// SHA-256 of the pinned TLS certificate (64 hex).
    pub tls_sha256: Option<String>,
    /// iroh endpoint id (64 hex).
    pub iroh_id: Option<String>,
    pub relays: Vec<String>,
    /// The node takes bridge uploads (its ticket carries a bridge key).
    pub bridge: bool,
    /// The NurVoice Connect server the node uses (from its ticket), for an
    /// app without a Connect address of its own.
    pub connect_url: Option<String>,
    pub paired_ms: u64,
    /// The node the app talks to.
    pub active: bool,
    /// What the user chose: `Some(true)` their own PC, `Some(false)` someone
    /// else's machine, `None` not asked yet (nothing flows to it until then).
    pub own: Option<bool>,
    /// What the node said of itself; only a suggestion for the choice.
    pub claims_own: Option<bool>,
    /// The switch of a machine that is not the user's own.
    pub enabled: bool,
}

/// A node found by the app's Bonjour browse (`NWBrowser` for
/// `_nurvoice._tcp`), resolved to addresses.
#[derive(Clone, Debug, uniffi::Record)]
pub struct LanService {
    /// TXT `id`.
    pub device: String,
    /// TXT `fp`.
    pub fingerprint_short: Option<String>,
    /// `ip:port` (IPv6 as `[addr]:port`).
    pub addrs: Vec<String>,
    /// TXT `roles` (csv).
    pub roles: String,
    /// TXT `proto`.
    pub proto: u32,
    pub instance: String,
}

/// Which of the three ways reached the node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum PathKind {
    HomeNetwork,
    Url,
    Iroh,
}

/// The way to the active node that answered last.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct RouteInfo {
    pub path: PathKind,
    /// For an iroh route: whether the data goes straight between the two
    /// devices (`true`) or through a relay (`false`), as iroh last reported
    /// it; `None` before it said, and for the other ways.
    pub iroh_direct: Option<bool>,
    /// The route as text (`https://192.0.2.20:7473`, `iroh:<id>`).
    pub route: String,
    /// Base URL for URLSession transfers; `None` for iroh (the app cannot
    /// reach the node itself then; the core sends, or the bridge is used).
    pub base_url: Option<String>,
    /// The fingerprint URLSession must pin for `base_url` (64 hex).
    pub pinned_sha256: Option<String>,
    pub node_name: String,
    pub roles: Vec<Role>,
    pub queue_len: u32,
    /// Busy right now (dictation or a running job).
    pub busy: bool,
    pub model: Option<String>,
    /// The node, or one behind it (a router's `hosts`), tells the voices of
    /// a gespräch apart (its speaker model is there); without it a gespräch
    /// comes back as one block.
    pub speakers: bool,
    /// The nodes behind a router, as it saw them last; empty for a PC
    /// reached directly.
    pub hosts: Vec<HostInfo>,
    pub checked_ms: u64,
    /// The ways tried before this one and why each failed, as
    /// [`crate::net::attempt_text`] writes them
    /// (`lan https://192.0.2.20:7473: timeout`), for the PC's page.
    pub tried: Vec<String>,
}

/// A node behind a router (its `/health` passed on).
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct HostInfo {
    /// The name in the router's configuration.
    pub name: String,
    /// It answered the router's last check.
    pub reachable: bool,
    /// Its own name, when it answered.
    pub node_name: Option<String>,
    pub device: Option<String>,
    pub roles: Vec<Role>,
    pub model: Option<String>,
    /// Its speaker model is there.
    pub speakers: bool,
    pub queue_len: u32,
    /// Dictating or working on a job.
    pub busy: bool,
    /// When it answered last (Unix ms); `None`: not since the router started.
    pub seen_ms: Option<u64>,
}

/// Why the queue cannot go on right now; shown next to the item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum BlockReason {
    /// No node paired.
    NotPaired,
    NoNetwork,
    /// Upload rule: Wi-Fi only.
    WaitingForWifi,
    /// Upload rule: file larger than the cellular limit.
    CellularLimit,
    /// Upload rule: not in Low Power Mode.
    LowPowerMode,
    /// The node does not answer: PC asleep or off, VPN down.
    NodeOffline,
    /// Reachable but working on something else; it waits its turn.
    NodeBusy,
    /// The node rejected the token: pair again.
    TokenInvalid,
    /// The node presented another certificate than the paired one.
    FingerprintMismatch,
    /// Another node answered at the paired address.
    WrongNode,
    /// Only iroh is possible and no relay is reachable.
    RelayUnreachable,
    /// Only iroh works; background transfers need the bridge or the app
    /// in the foreground.
    ForegroundOnly,
    /// The cloud is on and no node is paired, but the phone holds no usable
    /// grant: the app has to get one (App Attest, see `cloud_grant_request`).
    CloudNeedsGrant,
    /// The cloud asked the job to wait (daily limit or budget used up). Not
    /// an error: it runs by itself at `retry_at_ms` or after.
    CloudWaiting,
    /// The cloud blocked this allowance (403).
    CloudRefused,
    /// The grant names another processor than the user agreed to: the app
    /// asks once (`cloud_consent_accept`).
    CloudNeedsConsent,
}

/// Why the cloud holds a job back, from the `param` of the node's waiting
/// state. Set while the item is [`BlockReason::CloudWaiting`]; the app
/// offers a purchase for `TrialUsed` and `MonthlyLimit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum WaitReason {
    /// The free sample is used up: the job waits for a subscription.
    TrialUsed,
    /// The month's allowance is used up: it runs when the next month starts.
    MonthlyLimit,
    /// The day's allowance is used up.
    DailyLimit,
    /// The free capacity of the whole cloud is used up for today.
    Budget,
    /// The processor was busy or failed; the node tries again.
    ProcessorBusy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum PreviewStep {
    Started,
    Saved,
    Skipped,
    Failed,
    Cancelled,
}

/// Stage of a queue item, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, uniffi::Enum)]
pub enum QueueStage {
    /// Audio is on the phone, nothing sent yet.
    Recorded,
    Uploading,
    /// The node has it and it waits in the node's queue.
    Waiting,
    Transcribing,
    Transcribed,
    /// A summary arrived for the recording.
    Summarized,
    Failed,
    Cancelled,
}

/// The way an item travels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum Via {
    Direct,
    Bridge,
}

/// Where a terminal failure occurred.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FailureOrigin {
    Transport,
    NodeJob,
}

/// One transcription job of the phone.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct QueueItem {
    pub id: i64,
    pub job: String,
    pub recording: String,
    pub track: Option<String>,
    pub stage: QueueStage,
    pub blocked: Option<BlockReason>,
    /// Text for a failure or a block, for a details view.
    pub detail: Option<String>,
    pub urgent: bool,
    pub size: u64,
    pub sent: u64,
    /// Place in the node's queue (0: next).
    pub position: Option<u32>,
    /// 0..1 while the node transcribes.
    pub progress: Option<f32>,
    pub attempts: u32,
    pub via: Option<Via>,
    pub node_confirmed: bool,
    pub failure_origin: Option<FailureOrigin>,
    pub created_ms: u64,
    pub updated_ms: u64,
    /// Earliest time for the next attempt.
    pub retry_at_ms: Option<u64>,
    /// Where the job runs or ran: the paired node's name, or `"cloud"`.
    /// `None` until the first upload was planned.
    pub origin: Option<String>,
    /// Why a waiting cloud job waits, when the node said.
    pub wait_reason: Option<WaitReason>,
}

/// Upload rules set in the app.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct UploadRules {
    pub wifi_only: bool,
    /// Largest file sent over cellular (0: none).
    pub cellular_max_bytes: u64,
    pub pause_in_low_power: bool,
    /// Also upload the audio into the node's collection (sync of blobs).
    pub sync_audio: bool,
}

impl Default for UploadRules {
    fn default() -> Self {
        UploadRules {
            wifi_only: false,
            cellular_max_bytes: 50 * 1024 * 1024,
            pause_in_low_power: true,
            sync_audio: true,
        }
    }
}

/// The phone's network as `NWPathMonitor` and `ProcessInfo` see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum NetworkKind {
    None,
    Wifi,
    Cellular,
    Wired,
    Other,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct NetworkConditions {
    pub network: NetworkKind,
    /// `NWPath.isExpensive` (cellular or a personal hotspot).
    pub expensive: bool,
    /// `NWPath.isConstrained` (Low Data Mode).
    pub constrained: bool,
    /// `ProcessInfo.isLowPowerModeEnabled`.
    pub low_power: bool,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct HttpHeader {
    pub name: String,
    pub value: String,
}

/// What a background transfer is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum TransferPurpose {
    /// Multipart upload to `/v1/audio/transcriptions` (upload task).
    Transcription,
    /// Long poll of the job result (download task).
    JobResult,
    /// One piece of a resumable blob upload (upload task).
    BlobChunk,
    /// Sealed upload object to the bridge (upload task).
    BridgeUpload,
    /// Waiting for the sealed result on the bridge (download task).
    BridgeResult,
    /// Audio of a recording from the node (download or streaming).
    BlobDownload,
    /// A request the app streams itself in the foreground, outside the
    /// queue (the phone as a radio microphone for the PC).
    Live,
}

/// A request the app runs on its background `URLSession`.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct TransferRequest {
    /// Put into `URLSessionTask.taskDescription`; passed back on completion.
    pub transfer_id: String,
    pub purpose: TransferPurpose,
    pub item_id: Option<i64>,
    pub method: String,
    pub url: String,
    pub headers: Vec<HttpHeader>,
    /// Body for an upload task; the core removes it once the transfer ended.
    pub body_file: Option<String>,
    /// Pin this server certificate (SHA-256 of the DER, 64 hex) in
    /// `urlSession(_:didReceive:completionHandler:)`; `None` for public
    /// HTTPS (the bridge) that uses normal CA trust.
    pub pinned_sha256: Option<String>,
    /// Do not start before this time (Unix ms), e.g. after `Retry-After`.
    pub not_before_ms: Option<u64>,
}

/// The finished transfer as the app got it.
#[derive(Clone, Debug, uniffi::Record)]
pub struct TransferResponse {
    pub status: u16,
    pub headers: Vec<HttpHeader>,
    /// Small bodies inline …
    pub body: Option<Vec<u8>>,
    /// … or the downloaded file (download tasks).
    pub body_file: Option<String>,
}

/// A local notification the app should show.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct Notice {
    pub kind: NoticeKind,
    pub recording: String,
    pub title: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum NoticeKind {
    TranscriptReady,
    JobFailed,
    PairAgain,
}

/// What a finished transfer led to.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct TransferOutcome {
    pub item: Option<QueueItem>,
    /// Start these next (e.g. the result poll after an upload).
    pub follow_up: Vec<TransferRequest>,
    pub notice: Option<Notice>,
    /// A sync round would bring something (new ops or wanted blobs).
    pub sync_suggested: bool,
}

/// One timed piece of a transcript, for the preview and the player.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct TimedSegment {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    pub speaker: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct SegmentView {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    pub speaker: Option<u32>,
    /// The speaker's name if one was set.
    pub speaker_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct TranscriptView {
    pub id: String,
    pub model: String,
    /// `ios-speech`: Apple's on-device preview, replaced by the PC's.
    pub preview: bool,
    pub language: Option<String>,
    pub text: String,
    pub segments: Vec<SegmentView>,
    /// Where it was made: the name of the device that ran it, or `"cloud"`;
    /// `None` for the phone's own preview and when it is not known.
    pub place: Option<String>,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct SummaryView {
    pub id: String,
    pub model: String,
    pub text: String,
    pub action_items: Vec<String>,
    pub open_questions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct MarkerView {
    pub id: String,
    pub at_ms: u64,
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct TrackView {
    pub id: String,
    pub hash: String,
    pub size: u64,
    pub mime: String,
    pub role: TrackRole,
    pub offset_ms: i64,
    /// Local file if the audio is on this device.
    pub local_path: Option<String>,
}

/// A row of the recordings list.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct RecordingSummary {
    pub id: String,
    pub kind: Option<RecordingKind>,
    pub started_ms: u64,
    pub duration_ms: u64,
    pub title: Option<String>,
    pub project: Option<String>,
    pub tags: Vec<String>,
    pub deleted: bool,
    /// Model of the shown transcript.
    pub transcript_model: Option<String>,
    pub has_summary: bool,
    /// Visible note conflict versions.
    pub conflicts: u32,
    /// Start of the shown transcript.
    pub excerpt: Option<String>,
    pub audio_on_device: bool,
    pub queue_stage: Option<QueueStage>,
    /// Which device made it and whether the others get it.
    pub share: crate::swarm::RecordingShare,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct NoteVersion {
    /// The version's stamp as text, for `resolve_notes`.
    pub stamp: String,
    pub device: String,
    pub at_ms: u64,
    pub text: String,
}

/// Everything about one recording.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct RecordingDetail {
    pub summary: RecordingSummary,
    pub source: Option<String>,
    pub language: Option<String>,
    pub notes: Option<String>,
    /// Concurrent note edits that lost; resolve with `resolve_notes`.
    pub note_conflicts: Vec<NoteVersion>,
    pub transcript: Option<TranscriptView>,
    /// Every transcript version, newest first.
    pub transcripts: Vec<TranscriptView>,
    pub latest_summary: Option<SummaryView>,
    pub markers: Vec<MarkerView>,
    pub tracks: Vec<TrackView>,
    pub speaker_names: HashMap<u32, String>,
    pub keep_audio: bool,
}

/// An entry of the sync conflict list.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct NoteConflict {
    pub recording: String,
    pub title: Option<String>,
    pub shown: Option<String>,
    pub versions: Vec<NoteVersion>,
}

/// Which recordings to list.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct ListFilter {
    /// Only recordings without a project (the inbox).
    pub inbox_only: bool,
    pub project: Option<String>,
    pub tag: Option<String>,
    pub kind: Option<RecordingKind>,
    /// The trash instead of the live recordings.
    pub trash: bool,
    pub limit: u32,
    pub offset: u32,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct SearchHit {
    pub recording: RecordingSummary,
    /// Matching text with the hits in `[` `]`.
    pub snippet: String,
    /// Which part matched best: title, notes, transcript, tags, project.
    pub field: String,
}

#[derive(Clone, Debug, Default, PartialEq, uniffi::Record)]
pub struct SyncReport {
    pub rounds: u32,
    pub sent_ops: u64,
    pub received_ops: u64,
    pub changed_recordings: u32,
    pub blobs_uploaded: u32,
    /// Blobs the node wants that are not on this device any more.
    pub blobs_unavailable: u32,
    pub conflicts: u32,
    /// Ops from the node that could not be taken in as they are, summed
    /// over the rounds (see `nurvoice_sync::ApplyReport`): invalid ones,
    /// stubs of a recording not purged here, another op under a seq held
    /// here already, stamps too far ahead of this phone's clock.
    pub rejected: u64,
    pub conflicting: u64,
    pub clock_skewed: u64,
    pub unconfirmed_stubs: u64,
}

/// The storage overview with "free up space".
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct StorageOverview {
    pub database_bytes: u64,
    pub audio_bytes: u64,
    pub audio_files: u32,
    /// Audio that may go: transcribed, on the node, not marked "keep".
    pub freeable_bytes: u64,
    pub freeable_files: u32,
    /// Upload bodies and chunks waiting for their transfer.
    pub staging_bytes: u64,
    pub recordings: u32,
    pub recordings_in_trash: u32,
    /// Audio that only exists here (not yet on any node).
    pub only_here_bytes: u64,
}

/// How much audio to keep on the phone.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct RetentionPolicy {
    /// Keep audio of recordings younger than this many days.
    pub keep_days: u32,
    /// Stop once this many bytes are free (0: free all that may go).
    pub target_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct FreedSpace {
    pub files: u32,
    pub bytes: u64,
}

/// A track just stored.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct AudioAdded {
    pub track: String,
    pub hash: String,
    pub size: u64,
    pub path: String,
}
