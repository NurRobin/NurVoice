//! The node API: OpenAI-compatible transcription, jobs, health, errors.
//!
//! `POST /v1/audio/transcriptions` takes the OpenAI form fields (`file`,
//! `model`, `language`, `prompt`, `response_format`, `temperature`,
//! `timestamp_granularities[]`) plus NurVoice extensions (`archive`,
//! `source`, `priority`, `job_id`, `recording`, `kind`, `async`). Without
//! `async=true` the answer is the transcription in the requested format,
//! exactly as OpenAI clients expect. With `async=true` the node answers
//! `202 Accepted` with a [`Job`], and the client long-polls
//! `GET /v1/jobs/{id}/result?wait=<s>`.
//!
//! Scheduling: a local dictation always runs first and is never routed;
//! then urgent own work, own recordings, and foreign services last
//! ([`JobClass`]). Jobs are idempotent by [`JobId`].

use serde::{Deserialize, Serialize};

use crate::sync::{DeviceId, RecordingKind, Uid};

uuid_id! {
    /// A transcription job; chosen by the client (UUIDv7) so a repeated
    /// upload finds the same job, or by the node when the client sends none.
    JobId
}

impl JobId {
    pub fn new() -> Self {
        Self(uuid::Uuid::now_v7())
    }
}

uuid_id! {
    /// One router-to-worker upload. Retries keep the JobId but not this ID.
    AttemptId
}

impl AttemptId {
    pub fn new() -> Self {
        Self(uuid::Uuid::now_v7())
    }
}

// --- transcription request ---------------------------------------------------

/// `response_format` as in the OpenAI API.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseFormat {
    /// `{"text": "..."}` ([`TranscriptionJson`]).
    #[default]
    Json,
    /// The plain text, `text/plain`.
    Text,
    /// [`TranscriptionVerbose`] with segments.
    VerboseJson,
    Srt,
    Vtt,
}

impl ResponseFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            ResponseFormat::Json => "json",
            ResponseFormat::Text => "text",
            ResponseFormat::VerboseJson => "verbose_json",
            ResponseFormat::Srt => "srt",
            ResponseFormat::Vtt => "vtt",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "json" => Self::Json,
            "text" => Self::Text,
            "verbose_json" => Self::VerboseJson,
            "srt" => Self::Srt,
            "vtt" => Self::Vtt,
            _ => return None,
        })
    }
}

/// `timestamp_granularities[]`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Granularity {
    Segment,
    Word,
}

/// What the client asks for; the node maps it to a [`JobClass`] by the
/// token's standing.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestedPriority {
    #[default]
    Normal,
    /// "Eilig" in the app: before other own recordings.
    Urgent,
    /// Whenever nothing else waits.
    Background,
}

impl RequestedPriority {
    pub fn as_str(self) -> &'static str {
        match self {
            RequestedPriority::Normal => "normal",
            RequestedPriority::Urgent => "urgent",
            RequestedPriority::Background => "background",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "normal" => Self::Normal,
            "urgent" => Self::Urgent,
            "background" => Self::Background,
            _ => return None,
        })
    }
}

/// Scheduling class, in run order: `Dictation < Urgent < Own < Foreign`
/// (smaller runs first). Within a class, first come first served.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobClass {
    /// The local hotkey dictation. Only the node itself creates it; never
    /// routed, never waits behind anything.
    Dictation,
    /// Own recordings marked urgent.
    Urgent,
    /// Own recordings (tokens of the user's own devices).
    Own,
    /// Other services and clients (tokens marked foreign); lowest.
    Foreign,
}

impl JobClass {
    /// The class of a network request. `own_token` is the token's standing
    /// as configured on the node; a foreign token cannot raise itself.
    pub fn for_request(p: RequestedPriority, own_token: bool) -> Self {
        match (own_token, p) {
            (false, _) | (true, RequestedPriority::Background) => JobClass::Foreign,
            (true, RequestedPriority::Urgent) => JobClass::Urgent,
            (true, RequestedPriority::Normal) => JobClass::Own,
        }
    }
}

/// The non-file form fields of `POST /v1/audio/transcriptions`.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct TranscriptionRequest {
    /// Model name; `None` or `whisper-1` means the node's configured model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// ISO-639-1; `None` lets the model detect it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default)]
    pub response_format: ResponseFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub timestamp_granularities: Vec<Granularity>,
    /// Keep the audio and transcript in the node's archive. Default false.
    #[serde(default)]
    pub archive: bool,
    /// Free tag of the client (`ios`, `n8n`, `obsidian`), stored with the
    /// job and, if archived, as the recording's source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default)]
    pub priority: RequestedPriority,
    /// Idempotency key; same as the `Idempotency-Key` header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<JobId>,
    /// The synced recording this audio belongs to: the result is then also
    /// stored as an `OpBody::TranscriptAdded` on it (implies archiving of
    /// the transcript, not of the uploaded file).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording: Option<Uid>,
    /// The phone owns and syncs this recording. Unlike `recording`, this
    /// only binds the cache lifetime and never asks for an archive write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone_recording: Option<Uid>,
    /// Kind of recording when `archive` creates one; default `memo`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<RecordingKind>,
    /// The audio must not reach an external service, on no way
    /// ([`Health::no_external`]). For a router also in
    /// [`crate::endpoints::WANTS_HEADER`], which it reads before this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_external: bool,
    /// Answer at once with a [`Job`] (202) instead of waiting for the text.
    #[serde(default, rename = "async")]
    pub r#async: bool,
}

/// Form field names, in the order [`TranscriptionRequest::to_form_fields`]
/// writes them.
pub mod form {
    pub const FILE: &str = "file";
    pub const MODEL: &str = "model";
    pub const LANGUAGE: &str = "language";
    pub const PROMPT: &str = "prompt";
    pub const RESPONSE_FORMAT: &str = "response_format";
    pub const TEMPERATURE: &str = "temperature";
    pub const TIMESTAMP_GRANULARITIES: &str = "timestamp_granularities[]";
    pub const ARCHIVE: &str = "archive";
    pub const SOURCE: &str = "source";
    pub const PRIORITY: &str = "priority";
    pub const JOB_ID: &str = "job_id";
    pub const RECORDING: &str = "recording";
    pub const PHONE_RECORDING: &str = "phone_recording";
    pub const KIND: &str = "kind";
    pub const NO_EXTERNAL: &str = "no_external";
    pub const ASYNC: &str = "async";
}

impl TranscriptionRequest {
    /// The text parts of the multipart body (the `file` part comes on top).
    /// Fields at their default are left out.
    pub fn to_form_fields(&self) -> Vec<(&'static str, String)> {
        let mut f = Vec::new();
        let mut opt = |k, v: &Option<String>| {
            if let Some(v) = v {
                f.push((k, v.clone()));
            }
        };
        opt(form::MODEL, &self.model);
        opt(form::LANGUAGE, &self.language);
        opt(form::PROMPT, &self.prompt);
        if self.response_format != ResponseFormat::Json {
            f.push((form::RESPONSE_FORMAT, self.response_format.as_str().into()));
        }
        if let Some(t) = self.temperature {
            f.push((form::TEMPERATURE, t.to_string()));
        }
        for g in &self.timestamp_granularities {
            f.push((
                form::TIMESTAMP_GRANULARITIES,
                match g {
                    Granularity::Segment => "segment".into(),
                    Granularity::Word => "word".into(),
                },
            ));
        }
        if self.archive {
            f.push((form::ARCHIVE, "true".into()));
        }
        if let Some(s) = &self.source {
            f.push((form::SOURCE, s.clone()));
        }
        if self.priority != RequestedPriority::Normal {
            f.push((form::PRIORITY, self.priority.as_str().into()));
        }
        if let Some(j) = &self.job_id {
            f.push((form::JOB_ID, j.to_string()));
        }
        if let Some(r) = &self.recording {
            f.push((form::RECORDING, r.to_string()));
        }
        if let Some(r) = &self.phone_recording {
            f.push((form::PHONE_RECORDING, r.to_string()));
        }
        if let Some(k) = self.kind {
            f.push((
                form::KIND,
                match k {
                    RecordingKind::Memo => "memo".into(),
                    RecordingKind::Note => "note".into(),
                    RecordingKind::Meeting => "meeting".into(),
                },
            ));
        }
        if self.no_external {
            f.push((form::NO_EXTERNAL, "true".into()));
        }
        if self.r#async {
            f.push((form::ASYNC, "true".into()));
        }
        f
    }

    /// Takes one text part of the multipart body. Unknown names are
    /// ignored (OpenAI clients send fields a node may not know); a known
    /// name with a bad value is an error naming the field.
    pub fn set_form_field(&mut self, name: &str, value: &str) -> Result<(), ApiError> {
        let bad = || {
            ApiError::new(ErrorCode::BadRequest, format!("invalid value for {name}"))
                .with_param(name)
        };
        let flag = |v: &str| match v {
            "true" | "1" => Ok(true),
            "false" | "0" | "" => Ok(false),
            _ => Err(bad()),
        };
        let some = |v: &str| (!v.is_empty()).then(|| v.to_string());
        match name {
            form::MODEL => self.model = some(value),
            form::LANGUAGE => self.language = some(value),
            form::PROMPT => self.prompt = some(value),
            form::RESPONSE_FORMAT => {
                self.response_format = ResponseFormat::parse(value).ok_or_else(bad)?
            }
            form::TEMPERATURE => self.temperature = Some(value.parse().map_err(|_| bad())?),
            form::TIMESTAMP_GRANULARITIES | "timestamp_granularities" => {
                self.timestamp_granularities.push(match value {
                    "segment" => Granularity::Segment,
                    "word" => Granularity::Word,
                    _ => return Err(bad()),
                })
            }
            form::ARCHIVE => self.archive = flag(value)?,
            form::SOURCE => self.source = some(value),
            form::PRIORITY => self.priority = RequestedPriority::parse(value).ok_or_else(bad)?,
            form::JOB_ID => self.job_id = Some(JobId::parse(value).map_err(|_| bad())?),
            form::RECORDING => self.recording = Some(Uid::parse(value).map_err(|_| bad())?),
            form::PHONE_RECORDING => self.phone_recording = Some(Uid::parse(value).map_err(|_| bad())?),
            form::KIND => {
                self.kind = Some(match value {
                    "memo" => RecordingKind::Memo,
                    "note" => RecordingKind::Note,
                    "meeting" => RecordingKind::Meeting,
                    _ => return Err(bad()),
                })
            }
            form::NO_EXTERNAL => self.no_external = flag(value)?,
            form::ASYNC => self.r#async = flag(value)?,
            _ => {}
        }
        Ok(())
    }
}

// --- transcription response --------------------------------------------------

/// `response_format=json`.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct TranscriptionJson {
    pub text: String,
}

/// One segment of `verbose_json`, field for field as OpenAI (times in
/// seconds), plus `speaker` when the node diarized.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Segment {
    pub id: u32,
    pub seek: u32,
    pub start: f64,
    pub end: f64,
    pub text: String,
    pub tokens: Vec<u32>,
    pub temperature: f32,
    pub avg_logprob: f32,
    pub compression_ratio: f32,
    pub no_speech_prob: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker: Option<u32>,
}

/// One word of `timestamp_granularities[]=word`.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Word {
    pub word: String,
    pub start: f64,
    pub end: f64,
}

/// `response_format=verbose_json`; also the `result` of a finished [`Job`].
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct TranscriptionVerbose {
    /// Always `transcribe`.
    #[serde(default = "transcribe")]
    pub task: String,
    /// Detected or given language (OpenAI writes the English name; NurVoice
    /// nodes write the ISO-639-1 code, clients accept both).
    pub language: String,
    /// Audio length in seconds.
    pub duration: f64,
    pub text: String,
    #[serde(default)]
    pub segments: Vec<Segment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub words: Option<Vec<Word>>,
    /// NurVoice: the model that actually ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// NurVoice: the job, also for synchronous requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<JobId>,
    /// NurVoice: the archived recording, when `archive` or `recording` was set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording: Option<Uid>,
}

fn transcribe() -> String {
    "transcribe".into()
}

// --- jobs -----------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Waiting; [`Job::position`] says how many run before it.
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl JobState {
    pub fn is_final(self) -> bool {
        matches!(
            self,
            JobState::Done | JobState::Failed | JobState::Cancelled
        )
    }
}

/// A transcription job as `GET /v1/jobs/{id}`, the 202 answer of an async
/// upload, and the long-poll answer return it.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Job {
    #[serde(default, skip_serializing_if = "crate::timeline::Timeline::is_empty")]
    pub timeline: crate::timeline::Timeline,
    pub id: JobId,
    pub state: JobState,
    pub class: JobClass,
    /// Jobs ahead of this one (0: next), while queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<u32>,
    /// 0.0..=1.0 while running, if the engine reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<f32>,
    /// The worker has the job but is waiting for GPU admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_wait_reason: Option<String>,
    /// Elapsed time in the current GPU wait, measured on the worker. A
    /// router need not share its clock or have access to the reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_wait_ms: Option<u64>,
    /// Unix ms.
    pub created_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default)]
    pub archive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording: Option<Uid>,
    /// The node that ran (or runs) it; differs from the asked node behind a
    /// router.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<DeviceId>,
    /// Set when `state` is `done`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<TranscriptionVerbose>,
    /// Set when `state` is `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ApiError>,
    /// Not final yet: ask again after this many seconds (the long poll's
    /// fallback "frag in N s nochmal").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_s: Option<u32>,
}

/// Stage-1 notification: what a node POSTs to a configured webhook or ntfy
/// topic when a job ends. No transcript text; the receiver fetches it.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct JobEvent {
    pub job: JobId,
    pub state: JobState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording: Option<Uid>,
    pub node: DeviceId,
}

// --- health ---------------------------------------------------------------

/// The roles of an installation as a bit set. In JSON a list of names:
/// `["collection", "compute", "router"]`; unknown names are ignored.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Roles(pub u8);

impl Roles {
    /// Archive and sync partner ("Sammlung").
    pub const COLLECTION: Roles = Roles(1);
    /// Runs transcription ("Rechner").
    pub const COMPUTE: Roles = Roles(2);
    /// Distributes jobs and caches sync traffic ("Verteiler").
    pub const ROUTER: Roles = Roles(4);
    pub const NONE: Roles = Roles(0);

    const NAMES: [(Roles, &'static str); 3] = [
        (Roles::COLLECTION, "collection"),
        (Roles::COMPUTE, "compute"),
        (Roles::ROUTER, "router"),
    ];

    pub fn contains(self, other: Roles) -> bool {
        self.0 & other.0 == other.0
    }
    pub fn insert(&mut self, other: Roles) {
        self.0 |= other.0;
    }
    pub fn names(self) -> impl Iterator<Item = &'static str> {
        Self::NAMES
            .into_iter()
            .filter(move |(r, _)| self.contains(*r))
            .map(|(_, n)| n)
    }
    pub fn from_name(name: &str) -> Option<Roles> {
        Self::NAMES
            .iter()
            .find(|(_, n)| *n == name)
            .map(|(r, _)| *r)
    }
    /// Comma-separated, as in the Bonjour TXT record.
    pub fn to_csv(self) -> String {
        self.names().collect::<Vec<_>>().join(",")
    }
    pub fn from_csv(s: &str) -> Roles {
        let mut r = Roles::NONE;
        s.split(',')
            .filter_map(|n| Roles::from_name(n.trim()))
            .for_each(|x| r.insert(x));
        r
    }
}

impl std::ops::BitOr for Roles {
    type Output = Roles;
    fn bitor(self, rhs: Roles) -> Roles {
        Roles(self.0 | rhs.0)
    }
}

impl std::fmt::Debug for Roles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Roles({})", self.to_csv())
    }
}

impl Serialize for Roles {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.names())
    }
}

impl<'de> Deserialize<'de> for Roles {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let names = Vec::<String>::deserialize(d)?;
        let mut r = Roles::NONE;
        names
            .iter()
            .filter_map(|n| Roles::from_name(n))
            .for_each(|x| r.insert(x));
        Ok(r)
    }
}

/// The transcription model of a compute node.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ModelStatus {
    /// Catalog name, e.g. `large-v3-turbo`.
    pub name: String,
    /// In memory right now (unloaded after idle time).
    pub loaded: bool,
    /// `cpu`, `cuda`, `vulkan`, `metal`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// The speaker separation model is here: a gespräch sent with
    /// `kind=meeting` comes back with `speaker` on its segments.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub speakers: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Vram {
    pub total_mb: u32,
    pub free_mb: u32,
}

/// `GET /health`. A router aggregates these to pick a node.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Health {
    /// [`crate::PROTOCOL_VERSION`].
    pub protocol: u32,
    /// Program version, e.g. `0.2.0`.
    pub version: String,
    pub roles: Roles,
    /// This worker sends audio to an external transcription service. Absence
    /// is not a privacy guarantee: older nodes do not report the capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_processor: Option<bool>,
    /// It keeps audio marked [`TranscriptionRequest::no_external`] from every
    /// external service: it refuses such a job when it would use one itself,
    /// and a router hands it only to the user's own nodes that say this too
    /// (`false` to an own device while it reaches none). Absent on an older
    /// node, which does not know the mark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_external: Option<bool>,
    /// Filled only for an authorized caller from here on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<DeviceId>,
    /// Whether the token of the caller is one of the user's own devices (a
    /// foreign client, a tester, is not). Only for an authorized caller with
    /// a token; an older node does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own: Option<bool>,
    /// Ids the node had before `device` (its replica took a new one after
    /// a restore from a backup): a client paired under one of them is
    /// still at the right node. Like `device`, only for an authorized caller.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub former_devices: Vec<DeviceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram: Option<Vram>,
    /// Jobs waiting (not counting the running one).
    #[serde(default)]
    pub queue_len: u32,
    /// Start of the oldest current wait for GPU admission (Unix ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_wait_since_ms: Option<u64>,
    /// A shared client sees only whether admission is blocked, not when
    /// another client's job entered that state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_waiting: Option<bool>,
    /// Class of the job running now, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running: Option<JobClass>,
    /// A hotkey dictation is being recorded or transcribed; a router sends
    /// nothing here meanwhile.
    #[serde(default)]
    pub dictation_active: bool,
    /// A router's nodes as it last saw them, so a client sees what stands
    /// behind it (models, speaker separation, load). Empty on a plain
    /// node; like `device`, only for an authorized caller.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<Host>,
    /// Measured speed per model ([`crate::placement`]); what a submitting
    /// device rates this node by. Only for an authorized caller; empty on
    /// a node that does not measure.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speeds: Vec<crate::placement::NodeSpeed>,
}

/// A node behind a router, in the router's `/health`.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Host {
    /// The name in the router's configuration.
    pub name: String,
    /// Its full `/health` as the router got it last; `None` while it
    /// cannot be reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<Health>,
    /// When it answered last (Unix ms); `None`: not since the router started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen_ms: Option<u64>,
}

impl Health {
    /// Audio marked [`TranscriptionRequest::no_external`] may go there: it
    /// says that it keeps to the mark, and it uses no such service itself.
    pub fn takes_no_external(&self) -> bool {
        self.no_external == Some(true) && self.external_processor != Some(true)
    }

    /// It can tell the voices of a gespräch apart, itself or a node behind it.
    pub fn speakers(&self) -> bool {
        self.model.as_ref().is_some_and(|m| m.speakers)
            || self.hosts.iter().filter_map(|h| h.health.as_ref()).any(Health::speakers)
    }
}

impl Health {
    pub fn waiting_for_gpu(&self) -> bool {
        self.gpu_wait_since_ms.is_some() || self.gpu_waiting == Some(true)
    }

    pub fn for_shared_client(mut self) -> Self {
        self.gpu_waiting = self.waiting_for_gpu().then_some(true);
        self.gpu_wait_since_ms = None;
        self.hosts.clear();
        self
    }

    /// The answer to a caller without a valid token over the network.
    pub fn public(&self) -> Health {
        Health {
            protocol: self.protocol,
            version: self.version.clone(),
            roles: self.roles,
            external_processor: self.external_processor,
            no_external: self.no_external,
            device: None,
            own: None,
            former_devices: Vec::new(),
            name: None,
            model: None,
            vram: None,
            queue_len: 0,
            running: None,
            gpu_wait_since_ms: None,
            gpu_waiting: None,
            dictation_active: false,
            hosts: Vec::new(),
            speeds: Vec::new(),
        }
    }
}

/// The body of `POST /v1/clipboard`: text the node puts on its clipboard
/// (never typed into the focused window).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ClipboardRequest {
    pub text: String,
}

// --- errors ---------------------------------------------------------------

/// Machine-readable error code; each implies an HTTP status.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// 400
    BadRequest,
    /// 401: no token or an unknown one ("Token ungültig").
    InvalidToken,
    /// 403: the token may not do this (e.g. foreign token on `/v1/sync`).
    Forbidden,
    /// 404
    NotFound,
    /// 409: idempotency key reused with other content, or an upload offset
    /// that does not match.
    Conflict,
    /// 413
    PayloadTooLarge,
    /// 415: audio the node cannot decode.
    UnsupportedMedia,
    /// 429: too many requests (Connect gateway, per handle).
    RateLimited,
    /// 503: the node is busy with work of a higher class ("PC beschäftigt");
    /// `retry_after_s` says when to ask again.
    Busy,
    /// 503: the model is not available (download missing, no GPU).
    ModelUnavailable,
    /// 503: a router has no reachable compute node.
    NoNode,
    /// The job was cancelled.
    Cancelled,
    /// 500
    Internal,
}

impl ErrorCode {
    pub fn http_status(self) -> u16 {
        match self {
            ErrorCode::BadRequest => 400,
            ErrorCode::InvalidToken => 401,
            ErrorCode::Forbidden => 403,
            ErrorCode::NotFound => 404,
            ErrorCode::Conflict => 409,
            ErrorCode::Cancelled => 409,
            ErrorCode::PayloadTooLarge => 413,
            ErrorCode::UnsupportedMedia => 415,
            ErrorCode::RateLimited => 429,
            ErrorCode::Busy | ErrorCode::ModelUnavailable | ErrorCode::NoNode => 503,
            ErrorCode::Internal => 500,
        }
    }

    /// The OpenAI `type` string for this code.
    pub fn openai_type(self) -> &'static str {
        match self {
            ErrorCode::InvalidToken | ErrorCode::Forbidden => "authentication_error",
            ErrorCode::RateLimited => "rate_limit_error",
            ErrorCode::Busy
            | ErrorCode::ModelUnavailable
            | ErrorCode::NoNode
            | ErrorCode::Internal => "server_error",
            _ => "invalid_request_error",
        }
    }
}

/// The error inside [`ErrorBody`]; also [`Job::error`].
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ApiError {
    pub message: String,
    /// OpenAI's `type`.
    #[serde(rename = "type")]
    pub kind: String,
    pub code: ErrorCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub param: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_s: Option<u32>,
}

impl ApiError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: code.openai_type().into(),
            code,
            param: None,
            retry_after_s: None,
        }
    }
    pub fn with_param(mut self, p: &str) -> Self {
        self.param = Some(p.into());
        self
    }
    pub fn with_retry(mut self, secs: u32) -> Self {
        self.retry_after_s = Some(secs);
        self
    }
    pub fn into_body(self) -> ErrorBody {
        ErrorBody { error: self }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.code, self.message)
    }
}
impl std::error::Error for ApiError {}

/// Body of every non-2xx answer, shaped like OpenAI's:
/// `{"error": {"message", "type", "code", "param"}}`.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: ApiError,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_fields_round_trip() {
        let r = TranscriptionRequest {
            model: Some("large-v3-turbo".into()),
            language: Some("de".into()),
            prompt: None,
            response_format: ResponseFormat::VerboseJson,
            temperature: Some(0.2),
            timestamp_granularities: vec![Granularity::Segment, Granularity::Word],
            archive: true,
            source: Some("ios".into()),
            priority: RequestedPriority::Urgent,
            job_id: Some(JobId::new()),
            recording: Some(Uid::new()),
            phone_recording: None,
            kind: Some(RecordingKind::Note),
            no_external: true,
            r#async: true,
        };
        let mut back = TranscriptionRequest::default();
        for (k, v) in r.to_form_fields() {
            back.set_form_field(k, &v).unwrap();
        }
        assert_eq!(back, r);
        let phone = TranscriptionRequest { phone_recording: Some(Uid::new()), ..Default::default() };
        let mut back = TranscriptionRequest::default();
        for (k, v) in phone.to_form_fields() { back.set_form_field(k, &v).unwrap(); }
        assert_eq!(back, phone);
        assert!(TranscriptionRequest::default().to_form_fields().is_empty());
        // sealed for the bridge it is JSON: an unmarked one is as it always was
        assert!(!serde_json::to_string(&phone).unwrap().contains("no_external"));
    }

    #[test]
    fn only_a_node_that_says_it_keeps_audio_inside_takes_marked_audio() {
        let health = |more: serde_json::Value| {
            let mut h = serde_json::json!({"protocol": 1, "version": "0", "roles": ["compute"]});
            h.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            serde_json::from_value::<Health>(h).unwrap().takes_no_external()
        };
        assert!(!health(serde_json::json!({})));
        assert!(!health(serde_json::json!({"external_processor": false})), "it does not know the mark");
        assert!(!health(serde_json::json!({"external_processor": true, "no_external": true})));
        assert!(health(serde_json::json!({"no_external": true})));
    }

    #[test]
    fn bad_and_unknown_form_fields() {
        let mut r = TranscriptionRequest::default();
        r.set_form_field("stream", "true").unwrap();
        let e = r.set_form_field("response_format", "xml").unwrap_err();
        assert_eq!(e.code, ErrorCode::BadRequest);
        assert_eq!(e.param.as_deref(), Some("response_format"));
        assert_eq!(e.code.http_status(), 400);
    }

    #[test]
    fn foreign_tokens_never_rise() {
        assert_eq!(
            JobClass::for_request(RequestedPriority::Urgent, false),
            JobClass::Foreign
        );
        assert_eq!(
            JobClass::for_request(RequestedPriority::Urgent, true),
            JobClass::Urgent
        );
        assert_eq!(
            JobClass::for_request(RequestedPriority::Background, true),
            JobClass::Foreign
        );
        let mut v = vec![
            JobClass::Foreign,
            JobClass::Own,
            JobClass::Dictation,
            JobClass::Urgent,
        ];
        v.sort();
        assert_eq!(
            v,
            [
                JobClass::Dictation,
                JobClass::Urgent,
                JobClass::Own,
                JobClass::Foreign
            ]
        );
    }

    #[test]
    fn roles_as_names() {
        let r = Roles::COLLECTION | Roles::ROUTER;
        assert_eq!(
            serde_json::to_string(&r).unwrap(),
            r#"["collection","router"]"#
        );
        let back: Roles = serde_json::from_str(r#"["router","collection","teapot"]"#).unwrap();
        assert_eq!(back, r);
        assert_eq!(Roles::from_csv(&r.to_csv()), r);
        assert!(!r.contains(Roles::COMPUTE));
    }

    #[test]
    fn health_json() {
        let h = Health {
            protocol: crate::PROTOCOL_VERSION,
            version: "0.2.0".into(),
            roles: Roles::COMPUTE | Roles::COLLECTION,
            external_processor: None,
            no_external: None,
            device: Some(DeviceId::new()),
            own: Some(true),
            former_devices: Vec::new(),
            name: Some("pc".into()),
            model: Some(ModelStatus {
                name: "large-v3-turbo".into(),
                loaded: false,
                backend: Some("cuda".into()),
                speakers: true,
            }),
            vram: Some(Vram {
                total_mb: 12288,
                free_mb: 9000,
            }),
            queue_len: 2,
            running: Some(JobClass::Own),
            gpu_wait_since_ms: Some(123),
            gpu_waiting: None,
            dictation_active: true,
            hosts: Vec::new(),
            speeds: Vec::new(),
        };
        let s = serde_json::to_string(&h).unwrap();
        assert_eq!(serde_json::from_str::<Health>(&s).unwrap(), h);
        let mut legacy = serde_json::to_value(&h).unwrap();
        legacy.as_object_mut().unwrap().remove("gpu_wait_since_ms");
        assert_eq!(serde_json::from_value::<Health>(legacy).unwrap().gpu_wait_since_ms, None);
        // a router: its nodes go along, speaker separation counts from behind
        let mut router = h.clone();
        router.model = None;
        router.hosts = vec![
            Host { name: "pc".into(), health: Some(h.clone()), seen_ms: Some(1) },
            Host { name: "laptop".into(), health: None, seen_ms: None },
        ];
        assert!(router.speakers() && !Health { hosts: Vec::new(), ..router.clone() }.speakers());
        let s = serde_json::to_string(&router).unwrap();
        assert_eq!(serde_json::from_str::<Health>(&s).unwrap(), router);
        assert!(router.public().hosts.is_empty());
        let p = serde_json::to_value(h.public()).unwrap();
        assert_eq!(
            p,
            serde_json::json!({"protocol":1,"version":"0.2.0","roles":["collection","compute"],"queue_len":0,"dictation_active":false})
        );
    }

    #[test]
    fn openai_shapes() {
        let e = ApiError::new(ErrorCode::Busy, "busy")
            .with_retry(30)
            .into_body();
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["error"]["type"], "server_error");
        assert_eq!(v["error"]["code"], "busy");
        assert_eq!(v["error"]["retry_after_s"], 30);

        // An OpenAI verbose_json answer parses (extra fields, English language name).
        let openai = r#"{"task":"transcribe","language":"german","duration":1.5,"text":"Hallo",
            "segments":[{"id":0,"seek":0,"start":0.0,"end":1.5,"text":"Hallo","tokens":[1,2],
            "temperature":0.0,"avg_logprob":-0.2,"compression_ratio":0.9,"no_speech_prob":0.01}],
            "usage":{"type":"duration","seconds":2}}"#;
        let v: TranscriptionVerbose = serde_json::from_str(openai).unwrap();
        assert_eq!(v.segments[0].text, "Hallo");
        assert_eq!(v.segments[0].speaker, None);
        let out = serde_json::to_value(&v).unwrap();
        assert!(out["segments"][0].get("speaker").is_none());
    }

    #[test]
    fn job_json() {
        let j = Job {
            timeline: Default::default(),
            id: JobId::new(),
            state: JobState::Queued,
            class: JobClass::Own,
            position: Some(1),
            progress: None,
            gpu_wait_reason: None,
            gpu_wait_ms: None,
            created_ms: 1,
            started_ms: None,
            finished_ms: None,
            source: Some("ios".into()),
            archive: false,
            recording: None,
            node: None,
            result: None,
            error: None,
            retry_after_s: Some(20),
        };
        let s = serde_json::to_string(&j).unwrap();
        assert_eq!(serde_json::from_str::<Job>(&s).unwrap(), j);
        assert!(!j.state.is_final());
    }
}
