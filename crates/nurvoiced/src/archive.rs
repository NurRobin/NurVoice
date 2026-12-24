//! Recording archive: SQLite metadata plus one Ogg/Opus file per track.
//! Every recording is kept, short dictations included; transcripts are versioned
//! so a re-transcription never overwrites the previous result.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

use crate::asr::{AsrParams, Transcript};
use nurvoice_base::ai::{AiStatus, Summary, fallback_title};
use nurvoice_base::audio::{RATE, Source};
use nurvoice_base::asr_proto::Segment;
use nurvoice_base::meeting::{MeetingInfo, NameMemory, SpeakerSegment};
use crate::opusfile;
use nurvoice_proto::sync::{BlobHash, Field, Uid};
use nurvoice_sync::Store as _;
use nurvoice_proto::timeline::{Reason, Station, Timeline};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Push-to-talk dictation into the clipboard.
    Snippet,
    /// Toggled recording of the user alone.
    Memo,
    Meeting,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Snippet => "snippet",
            Kind::Memo => "memo",
            Kind::Meeting => "meeting",
        }
    }
    fn parse(s: &str) -> Kind {
        match s {
            "memo" | "note" => Kind::Memo,
            "meeting" => Kind::Meeting,
            _ => Kind::Snippet,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Waiting for an idle GPU.
    Queued,
    Transcribing,
    Done,
    Failed,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::Transcribing => "transcribing",
            Status::Done => "done",
            Status::Failed => "failed",
        }
    }
    fn parse(s: &str) -> Status {
        match s {
            "transcribing" => Status::Transcribing,
            "done" => Status::Done,
            "failed" => Status::Failed,
            _ => Status::Queued,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RecordingRow {
    pub id: i64,
    pub kind: Kind,
    pub project_id: i64,
    pub created_at: i64,
    pub duration_ms: i64,
    pub status: Status,
    /// The transcript shown: the version edited by hand, else the newest.
    /// None in a brief row.
    pub text: Option<String>,
    /// A brief row's start of the shown text (`PREVIEW_CHARS`); left out of
    /// whole rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// Id of the transcript version shown, as `Transcripts` lists them.
    pub shown_transcript: Option<i64>,
    #[serde(flatten)]
    pub notes: Notes,
    /// From the note file (or later the app); without `#`.
    pub tags: Vec<String>,
    /// The "Notes" section of the note file.
    pub user_notes: Option<String>,
    /// Source and names of a gespräch; None for everything else.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meeting: Option<MeetingInfo>,
    /// Path of its note file inside the note folder (`/` between parts);
    /// None while it has none or the user deleted it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The id it has on every device (sync); None only in an archive
    /// written by a version before sync and not migrated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    /// Versions of `user_notes` from other devices that lost against a
    /// concurrent edit, oldest first; empty without a conflict.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub note_conflicts: Vec<String>,
    /// Which device made it and whether the others get it.
    pub share: nurvoice_proto::swarm::RecordingShare,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TranscriptRow {
    pub id: i64,
    pub created_at: i64,
    pub model: String,
    pub params: serde_json::Value,
    pub text: String,
    pub segments: serde_json::Value,
    /// A gespräch's speaker separation of the other track (segments with a
    /// `speaker` number, no text); null when it did not run.
    #[serde(skip_serializing_if = "serde_json::Value::is_null")]
    pub speakers: serde_json::Value,
    pub elapsed_ms: i64,
    /// The recording's notes on the version they were made from; empty on the others.
    #[serde(flatten)]
    pub notes: Notes,
}

/// Title and AI notes of a recording, as List and Transcripts report them.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct Notes {
    /// The AI title, or the first words of the transcript.
    pub title: Option<String>,
    pub summary: Option<Summary>,
    /// None: never transcribed since AI notes exist, or a schnipsel.
    pub ai_status: Option<AiStatus>,
    /// Why the provider failed; the transcript stays as it is.
    pub ai_error: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TrackRow {
    pub id: i64,
    pub source: Source,
    pub path: PathBuf,
}

/// Called after each change of a recording with its brief row and whether a
/// transcript version was added (the IPC events, `events::Hub`).
pub type Watch = Arc<dyn Fn(&RecordingRow, bool) + Send + Sync>;

pub struct Archive {
    pub(crate) db: Connection,
    root: PathBuf,
    watch: Option<Watch>,
    /// The sync engine on this archive's file, shared by every `Archive`
    /// of the same file in this process (`sync::replica_for`).
    pub(crate) replica: crate::sync::SharedReplica,
}

/// A recording row from `reserve_recording`, waiting for its tracks.
#[derive(Debug, Clone, Copy)]
pub struct Reserved {
    pub id: i64,
    pub created: i64,
}

/// How much of the shown text a brief row carries: the list shows one line.
pub const PREVIEW_CHARS: usize = 160;

/// A page of `Archive::list_page`.
#[derive(Debug, Clone, Default)]
pub struct Page {
    pub limit: i64,
    /// rows carry `preview` instead of `text`
    pub brief: bool,
    /// only rows after this one (created_at, id), newest first
    pub before: Option<(i64, i64)>,
    /// only rows whose title or shown text contains it, ignoring case
    pub query: Option<String>,
}

/// One transcript version for `Archive::add_version`.
pub struct Version<'a> {
    pub raw_text: &'a str,
    pub text: &'a str,
    /// JSON array of the segments.
    pub segments: String,
    pub elapsed_ms: i64,
    /// Spoken words only, for the title from the first words.
    pub words: &'a str,
    /// JSON array of a gespräch's speaker separation (`TranscriptRow::speakers`).
    pub speakers: Option<String>,
}

/// Meta key of the remembered names.
const NAMES_KEY: &str = "meeting_names";

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS projects (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL
);
INSERT OR IGNORE INTO projects (id, name, created_at) VALUES (1, 'Inbox', unixepoch());
CREATE TABLE IF NOT EXISTS recordings (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    project_id INTEGER NOT NULL REFERENCES projects(id),
    created_at INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL,
    status TEXT NOT NULL,
    title TEXT
);
CREATE INDEX IF NOT EXISTS recordings_status ON recordings(status);
CREATE TABLE IF NOT EXISTS tracks (
    id INTEGER PRIMARY KEY,
    recording_id INTEGER NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
    source TEXT NOT NULL,
    path TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS transcripts (
    id INTEGER PRIMARY KEY,
    recording_id INTEGER NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    model TEXT NOT NULL,
    params TEXT NOT NULL,
    raw_text TEXT NOT NULL,
    text TEXT NOT NULL,
    segments TEXT NOT NULL,
    elapsed_ms INTEGER NOT NULL
);
"#;

/// Schema changes after SCHEMA, one per `PRAGMA user_version` step. Only
/// append; a step that ran is never edited.
const MIGRATIONS: &[&str] = &[
    // 1: AI notes per recording; action items and questions as JSON arrays
    "ALTER TABLE recordings ADD COLUMN summary TEXT;
     ALTER TABLE recordings ADD COLUMN action_items TEXT;
     ALTER TABLE recordings ADD COLUMN open_questions TEXT;
     ALTER TABLE recordings ADD COLUMN ai_status TEXT;
     ALTER TABLE recordings ADD COLUMN ai_error TEXT;
     ALTER TABLE recordings ADD COLUMN ai_transcript_id INTEGER;
     ALTER TABLE recordings ADD COLUMN ai_at INTEGER;",
    // 2: note folder. Tags, a title and notes of the user's own come
    // from the note file; shown_transcript_id is the version the file shows when
    // it is not the newest (one edited by hand). vault_files holds what NurVoice
    // last wrote to each file, so a change made elsewhere can be told apart.
    "ALTER TABLE recordings ADD COLUMN tags TEXT;
     ALTER TABLE recordings ADD COLUMN user_title TEXT;
     ALTER TABLE recordings ADD COLUMN user_notes TEXT;
     ALTER TABLE recordings ADD COLUMN shown_transcript_id INTEGER;
     CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
     CREATE TABLE vault_files (
         recording_id INTEGER PRIMARY KEY REFERENCES recordings(id) ON DELETE CASCADE,
         path TEXT NOT NULL,
         stem TEXT NOT NULL,
         hash TEXT NOT NULL,
         title TEXT NOT NULL,
         tags TEXT NOT NULL,
         notes TEXT NOT NULL,
         transcript TEXT NOT NULL,
         extra TEXT NOT NULL,
         deleted INTEGER NOT NULL DEFAULT 0
     );
     CREATE INDEX vault_files_path ON vault_files(path);",
    // 3: a gespräch's source and speaker names as JSON
    // (nurvoice_base::meeting::MeetingInfo); NULL for everything else
    "ALTER TABLE recordings ADD COLUMN meeting TEXT;",
    // 4: List orders by created_at and looks up each recording's newest
    // transcript; without these it reads every row before the LIMIT applies
    "CREATE INDEX IF NOT EXISTS transcripts_recording ON transcripts(recording_id, id);
     CREATE INDEX IF NOT EXISTS recordings_created ON recordings(created_at, id);",
    // 5: how long schnipsel keep their audio when the config says nothing
    // (meta snippet_audio_days, set in `migrate`); the index serves the rule
    "CREATE INDEX IF NOT EXISTS recordings_kind_created ON recordings(kind, created_at);",
    // 6: who spoke when on a gespräch's other track (the speaker separation,
    // JSON segments with a speaker number), kept so a new transcript version
    // of the same audio does not run the model again
    "ALTER TABLE transcripts ADD COLUMN speakers TEXT;",
    // 7: sync between devices (nurvoice-sync; its op log, clock and blob
    // table are the sync_* tables it keeps in this file). Every row gets a
    // global uid (UUIDv7) beside its local id. `synced` 0: a recording from
    // before sync whose state is not in the op log yet; the first sync
    // writes it there (`Archive::export_unsynced`). `trashed`: another
    // device moved it to the trash. `note_conflicts`: versions of the user's
    // notes that lost against a concurrent edit, JSON. `summary_uid`: the
    // synced summary the AI columns show. Tracks: `blob` is the SHA-256 of
    // the file, `present` 0 while the audio of a synced track has not
    // arrived, `offset_ms` where it starts against the recording.
    // paired_clients: the node API's tokens, kept as SHA-256 only.
    "CREATE TABLE paired_clients (
         token_sha256 TEXT PRIMARY KEY,
         name TEXT NOT NULL,
         own INTEGER NOT NULL,
         device TEXT,
         created_at INTEGER NOT NULL
     );
     ALTER TABLE projects ADD COLUMN uid TEXT;
     ALTER TABLE recordings ADD COLUMN uid TEXT;
     ALTER TABLE recordings ADD COLUMN synced INTEGER NOT NULL DEFAULT 0;
     ALTER TABLE recordings ADD COLUMN trashed INTEGER NOT NULL DEFAULT 0;
     ALTER TABLE recordings ADD COLUMN note_conflicts TEXT;
     ALTER TABLE recordings ADD COLUMN summary_uid TEXT;
     ALTER TABLE tracks ADD COLUMN uid TEXT;
     ALTER TABLE tracks ADD COLUMN blob TEXT;
     ALTER TABLE tracks ADD COLUMN offset_ms INTEGER NOT NULL DEFAULT 0;
     ALTER TABLE tracks ADD COLUMN present INTEGER NOT NULL DEFAULT 1;
     ALTER TABLE transcripts ADD COLUMN uid TEXT;",
    // 8: local changes whose ops are not in the sync log yet, written in
    // the same transaction as their rows (`sync::aspect` bits say what
    // changed); the entry goes once the ops are recorded
    "CREATE TABLE op_outbox (uid TEXT PRIMARY KEY, aspects INTEGER NOT NULL);",
    // 9: pairing tickets not redeemed yet: the one-time code as SHA-256
    // only, at most one per client name, until `expires_at` (Unix seconds)
    "CREATE TABLE pairing_codes (
         code_sha256 TEXT PRIMARY KEY,
         name TEXT NOT NULL UNIQUE,
         own INTEGER NOT NULL,
         expires_at INTEGER NOT NULL,
         created_at INTEGER NOT NULL
     );",
    "ALTER TABLE recordings ADD COLUMN timeline TEXT NOT NULL DEFAULT '[]';",
    "ALTER TABLE recordings ADD COLUMN phone_offset_ms INTEGER;",
    // 12: the device list (nurvoice_proto::devices, one JSON record per
    // device), pairing codes bound to the key of one listed device, and the
    // peers this node was introduced to at runtime
    "CREATE TABLE device_list (id TEXT PRIMARY KEY, json TEXT NOT NULL);
     ALTER TABLE pairing_codes ADD COLUMN target_device TEXT;
     ALTER TABLE pairing_codes ADD COLUMN target_key TEXT;
     CREATE TABLE linked_peers (key TEXT PRIMARY KEY, json TEXT NOT NULL);",
    // 13: what leaves this device: the mark of a recording (local/shared) and
    // whether its uid is in the log shared with the other devices
    "ALTER TABLE recordings ADD COLUMN share TEXT;
     ALTER TABLE recordings ADD COLUMN exposed INTEGER NOT NULL DEFAULT 1;",
    // 14: what a pairing is, 'app' (a QR-paired phone, may sync without a
    // device) or 'desktop' (bound to a device of the list). Rows from before
    // cannot be told apart (a desktop paired by QR looks like a phone), so
    // they are 'app': they keep syncing unbound until they bind or are
    // removed with `nurvoicectl unpair`.
    "ALTER TABLE paired_clients ADD COLUMN kind TEXT NOT NULL DEFAULT 'app';",
];

/// Days a new installation keeps the audio of a schnipsel; an
/// archive from before the rule keeps it for good unless the config says
/// otherwise.
pub const SNIPPET_AUDIO_DAYS_NEW: u32 = 30;

/// Meta key of that default for this archive: "30" or "0" (never).
const SNIPPET_DAYS_KEY: &str = "snippet_audio_days";

/// Columns of `Notes`, in the order `notes_from` reads them. A title from
/// the note file beats the AI's.
const NOTES_COLUMNS: &str =
    "coalesce(r.user_title, r.title), r.summary, r.action_items, r.open_questions, r.ai_status, r.ai_error";

/// The transcript a recording shows: the pinned version, else the newest.
const SHOWN_TEXT: &str = "coalesce(
    (SELECT t.text FROM transcripts t WHERE t.id = r.shown_transcript_id AND t.recording_id = r.id),
    (SELECT t.text FROM transcripts t WHERE t.recording_id = r.id ORDER BY t.id DESC LIMIT 1))";

/// The id of that transcript.
const SHOWN_ID: &str = "coalesce(
    (SELECT t.id FROM transcripts t WHERE t.id = r.shown_transcript_id AND t.recording_id = r.id),
    (SELECT t.id FROM transcripts t WHERE t.recording_id = r.id ORDER BY t.id DESC LIMIT 1))";

/// The note file of a recording, while it has one.
const NOTE_PATH: &str = "(SELECT v.path FROM vault_files v WHERE v.recording_id = r.id AND v.deleted = 0)";

/// `text` cut to at most `PREVIEW_CHARS` characters.
fn preview(text: &str) -> String {
    match text.char_indices().nth(PREVIEW_CHARS) {
        Some((i, _)) => text[..i].to_string(),
        None => text.to_string(),
    }
}

fn notes_from(r: &rusqlite::Row, first: usize) -> rusqlite::Result<Notes> {
    let list = |i: usize| -> rusqlite::Result<Vec<String>> {
        Ok(r.get::<_, Option<String>>(i)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default())
    };
    let summary = match r.get::<_, Option<String>>(first + 1)? {
        Some(overview) => Some(Summary { overview, action_items: list(first + 2)?, open_questions: list(first + 3)? }),
        None => None,
    };
    Ok(Notes {
        title: r.get(first)?,
        summary,
        ai_status: r.get::<_, Option<String>>(first + 4)?.as_deref().and_then(AiStatus::parse),
        ai_error: r.get(first + 5)?,
    })
}

/// A JSON string list from a column; empty when unset or unreadable.
fn json_list(v: Option<String>) -> Vec<String> {
    v.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

/// `fresh`: the database file did not exist before this start.
fn migrate(db: &mut Connection, fresh: bool) -> Result<()> {
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    // an archive a newer build migrated is not run by an older one: its rows
    // (shares, roles, bound tokens) would be read with rules that do not know them
    anyhow::ensure!(
        version <= MIGRATIONS.len() as i64,
        "this archive was written by a newer NurVoice (schema {version}, this build knows {}); update the program, or see the rollback notes in deploy/review/README.md",
        MIGRATIONS.len()
    );
    for (i, step) in MIGRATIONS.iter().enumerate().skip(version.max(0) as usize) {
        let tx = db.transaction()?;
        tx.execute_batch(step).with_context(|| format!("archive migration {}", i + 1))?;
        if i == 0 {
            backfill_titles(&tx)?;
        }
        if i == 1 {
            // the note folder is on by default for an archive created by this
            // version, off for one that existed before (no folder appears
            // unasked after an update); the config's `vault` overrides it
            tx.execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('vault_default', ?1)", [if fresh { "1" } else { "0" }])?;
        }
        if i == 6 {
            crate::sync::backfill_uids(&tx)?;
        }
        if i == 4 {
            // same idea for the audio of schnipsel: deleted after 30 days in
            // a new installation, kept as before in one that existed
            let days = if fresh { SNIPPET_AUDIO_DAYS_NEW.to_string() } else { "0".into() };
            tx.execute("INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)", [SNIPPET_DAYS_KEY, days.as_str()])?;
        }
        tx.pragma_update(None, "user_version", i as i64 + 1)?;
        tx.commit()?;
        log::info!("archive migrated to version {}", i + 1);
    }
    // the schema this archive needs, for tools that read the file; the check above is the guard
    db.execute("INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)", [SCHEMA_VERSION_KEY, &MIGRATIONS.len().to_string()])?;
    Ok(())
}

/// Meta key of the newest schema step this archive has had.
const SCHEMA_VERSION_KEY: &str = "schema_version";

/// Recordings transcribed before titles existed get the first words of their latest transcript.
fn backfill_titles(db: &Connection) -> Result<()> {
    let mut st = db.prepare(
        "SELECT r.id, (SELECT t.text FROM transcripts t WHERE t.recording_id = r.id ORDER BY t.id DESC LIMIT 1)
         FROM recordings r WHERE r.title IS NULL",
    )?;
    let rows = st
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, text) in rows {
        let title = text.as_deref().map(fallback_title).filter(|t| !t.is_empty());
        if let Some(t) = title {
            db.execute("UPDATE recordings SET title = ?2 WHERE id = ?1", params![id, t])?;
        }
    }
    Ok(())
}

/// A row of the SELECT in `list_page` and `row`.
fn row_from(r: &rusqlite::Row) -> rusqlite::Result<RecordingRow> {
    Ok(RecordingRow {
        id: r.get(0)?,
        kind: Kind::parse(&r.get::<_, String>(1)?),
        project_id: r.get(2)?,
        created_at: r.get(3)?,
        duration_ms: r.get(4)?,
        status: Status::parse(&r.get::<_, String>(5)?),
        text: r.get(6)?,
        preview: None,
        notes: notes_from(r, 7)?,
        tags: json_list(r.get(13)?),
        user_notes: r.get(14)?,
        meeting: r.get::<_, Option<String>>(15)?.and_then(|m| serde_json::from_str(&m).ok()),
        shown_transcript: r.get(16)?,
        note: r.get(17)?,
        uid: r.get(18)?,
        note_conflicts: json_list(r.get(19)?),
        // what the row itself says; `Archive::with_origin` adds the device
        share: nurvoice_proto::swarm::RecordingShare {
            recording: r.get::<_, i64>(0)?.to_string(),
            shared: Some(r.get(21)?),
            override_shared: crate::sync::mark_of(r.get::<_, Option<String>>(20)?.as_deref())
                .map(|m| m == nurvoice_base::ipc::ShareMark::Shared),
            ..Default::default()
        },
    })
}

/// A transcript edited by hand: the name in each "[mm:ss] Name: " head at
/// the start of a paragraph renamed, the rest of the text as it is.
fn heads_renamed(text: &str, pairs: &[(String, String)]) -> String {
    text.split("\n\n")
        .map(|p| {
            let Some((head, rest)) = p.strip_prefix('[').and_then(|r| r.split_once("] ")) else { return p.to_string() };
            let Some((name, said)) = rest.split_once(": ") else { return p.to_string() };
            match pairs.iter().find(|(old, _)| old == name) {
                Some((_, new)) => format!("[{head}] {new}: {said}"),
                None => p.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Removes files that may already be gone; a month folder left empty goes too.
pub(crate) fn remove_files(paths: &[PathBuf]) {
    for p in paths {
        match std::fs::remove_file(p) {
            Ok(()) => {
                if let Some(dir) = p.parent() {
                    // fails while the folder holds anything, which is fine
                    let _ = std::fs::remove_dir(dir);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => log::warn!("removing {}: {e}", p.display()),
        }
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl Archive {
    pub fn open(root: &Path) -> Result<Self> {
        std::fs::create_dir_all(root.join("audio"))?;
        let fresh = !root.join("nurvoice.db").exists();
        let mut db = Connection::open(root.join("nurvoice.db")).context("open nurvoice.db")?;
        // another connection (daemon and worker share the file) may be migrating
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch(SCHEMA)?;
        migrate(&mut db, fresh)?;
        // kinds were called short/note before the naming decision of 2026-11
        db.execute_batch(
            "UPDATE recordings SET kind = 'snippet' WHERE kind = 'short';
             UPDATE recordings SET kind = 'memo' WHERE kind = 'note';",
        )?;
        // a crash mid-transcription leaves rows in 'transcribing'
        let interrupted = db.prepare("SELECT id FROM recordings WHERE status = 'transcribing'")?
            .query_map([], |row| row.get::<_, i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        // ...and AI notes in 'running'
        db.execute("UPDATE recordings SET ai_status = 'queued' WHERE ai_status = 'running'", [])?;
        let replica = crate::sync::replica_for(&root.join("nurvoice.db"))?;
        let a = Self { db, root: root.to_path_buf(), watch: None, replica };
        for id in interrupted {
            a.stations(id, &[Station::now(Reason::Recovered), Station::now(Reason::Queued)]);
            a.set_status(id, Status::Queued)?;
        }
        a.load_local_only()?;
        // ops a crash or an error left out of the sync log
        a.flush_outbox(&mut crate::sync::lock(&a.replica));
        Ok(a)
    }

    /// Another connection to the same database for long reads beside the
    /// running daemon (an export), without the repairs `open` does at start
    /// (those would reset a transcription that runs right now).
    pub fn another(&self) -> Result<Self> {
        let db = Connection::open(self.root.join("nurvoice.db")).context("open nurvoice.db")?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch("PRAGMA foreign_keys = ON;")?;
        Ok(Self { db, root: self.root.clone(), watch: None, replica: self.replica.clone() })
    }

    /// `another` that reports its changes to the same watch.
    pub fn reopen(&self) -> Result<Self> {
        Ok(self.another()?.watched(self.watch.clone()))
    }

    /// Reports every change of a recording to `watch`.
    pub fn watched(mut self, watch: Option<Watch>) -> Self {
        self.watch = watch;
        self
    }

    /// Tells the watch about a change of `id`; a failed read only costs the event.
    pub(crate) fn changed(&self, id: i64, transcript: bool) {
        let Some(w) = &self.watch else { return };
        match self.row(id, true) {
            Ok(Some(row)) => w(&row, transcript),
            Ok(None) => {}
            Err(e) => log::warn!("event for recording {id}: {e:#}"),
        }
    }

    pub fn default_root() -> PathBuf {
        nurvoice_base::paths::data_root()
    }

    /// Run once, before the daemon starts any writers. Only remove scratch
    /// tracks matching audio/YYYY/MM/<recording>-<track>.opus.part.
    pub(crate) fn remove_partial_tracks(&self) {
        fn dirs(root: &Path, digits: usize) -> impl Iterator<Item = PathBuf> + use<> {
            std::fs::read_dir(root).into_iter().flatten().flatten().filter_map(move |entry| {
                let name = entry.file_name();
                let name = name.to_str()?;
                (name.len() == digits && name.bytes().all(|c| c.is_ascii_digit()) && entry.file_type().ok()?.is_dir())
                    .then(|| entry.path())
            })
        }
        for month in dirs(&self.root.join("audio"), 4).flat_map(|year| dirs(&year, 2)) {
            for entry in std::fs::read_dir(month).into_iter().flatten().flatten() {
                let name = entry.file_name();
                let Some((id, track)) = name.to_str().and_then(|n| n.strip_suffix(".opus.part")).and_then(|n| n.split_once('-')) else {
                    continue;
                };
                if id.parse::<u64>().is_ok() && track.parse::<u32>().is_ok() && entry.file_type().is_ok_and(|t| t.is_file())
                    && let Err(e) = std::fs::remove_file(entry.path())
                {
                    log::warn!("remove incomplete audio track: {e}");
                }
            }
        }
    }

    /// The folder this archive lives in (database and `audio`).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Store a finished recording: one Opus file per track, status `queued`.
    pub fn add_recording(&self, kind: Kind, project_id: i64, tracks: &[(Source, Vec<f32>)]) -> Result<i64> {
        let r = self.reserve_recording(kind, project_id, tracks)?;
        self.add_tracks(&r, tracks)?;
        Ok(r.id)
    }

    /// The row of a recording, status `queued`, before its audio is written:
    /// a schnipsel goes to transcription with this id while `add_tracks`
    /// encodes the Opus files. Reports the new row to the watch.
    pub fn reserve_recording(&self, kind: Kind, project_id: i64, tracks: &[(Source, Vec<f32>)]) -> Result<Reserved> {
        let samples = tracks.iter().map(|(_, s)| s.len()).max().unwrap_or(0);
        self.reserve(kind, project_id, samples)
    }

    fn reserve(&self, kind: Kind, project_id: i64, samples: usize) -> Result<Reserved> {
        self.reserve_as(crate::sync::new_uid(), kind, project_id, samples, &[], true)
    }

    pub(crate) fn reserve_dictation(&self, samples: usize, stopped_ms: u64) -> Result<(Reserved, [Station; 3])> {
        let start = stopped_ms.saturating_sub(samples as u64 * 1000 / RATE as u64);
        let events = [Station::at(Reason::Held, start), Station::at(Reason::Stopped, stopped_ms), Station::now(Reason::Queued)];
        Ok((self.reserve_as(crate::sync::new_uid(), Kind::Snippet, 1, samples, &events, true)?, events))
    }

    fn reserve_as(&self, uid: Uid, kind: Kind, project_id: i64, samples: usize, events: &[Station], share_allowed: bool) -> Result<Reserved> {
        let created = now();
        let duration_ms = samples as i64 * 1000 / RATE as i64;
        // whether it leaves the device is known before its first op
        let exposed = share_allowed && self.exposed_by_mode(None);
        let id = self.synced_insert(uid, !exposed, |a| {
            a.db.execute(
                "INSERT INTO recordings (kind, project_id, created_at, duration_ms, status, uid, synced, timeline, exposed)
                 VALUES (?1, ?2, ?3, ?4, 'queued', ?5, 1, ?6, ?7)",
                params![kind.as_str(), project_id, created, duration_ms, uid.to_string(), serde_json::to_string(events)?, exposed],
            )?;
            Ok(a.db.last_insert_rowid())
        }, |rep, now_ms, _| crate::sync::op_created(rep, uid, kind, created, duration_ms, now_ms))?;
        self.changed(id, false);
        Ok(Reserved { id, created })
    }

    /// One Opus file per track for a reserved recording, all in one transaction.
    pub fn add_tracks(&self, r: &Reserved, tracks: &[(Source, Vec<f32>)]) -> Result<()> {
        self.add_tracks_as(r, tracks, None)
    }

    /// `add_tracks` with the tracks' uids given (one per track).
    fn add_tracks_as(&self, r: &Reserved, tracks: &[(Source, Vec<f32>)], uids: Option<&[Uid]>) -> Result<()> {
        let month = time::OffsetDateTime::from_unix_timestamp(r.created)?
            .format(time::macros::format_description!("[year]/[month]"))?;
        let mut rows = Vec::with_capacity(tracks.len());
        for (i, (source, samples)) in tracks.iter().enumerate() {
            let rel = PathBuf::from("audio").join(&month).join(format!("{:06}-{i}.opus", r.id));
            opusfile::write(&self.root.join(&rel), samples)?;
            rows.push((source.clone(), rel.to_string_lossy().into_owned()));
        }
        self.insert_tracks_as(r.id, &rows, uids)
    }

    /// Track rows for files already in the archive's audio folder, one
    /// transaction; each becomes a synced track (`TrackAdded`).
    fn insert_tracks(&self, recording_id: i64, rows: &[(Source, String)]) -> Result<()> {
        self.insert_tracks_as(recording_id, rows, None)
    }

    fn insert_tracks_as(&self, recording_id: i64, rows: &[(Source, String)], uids: Option<&[Uid]>) -> Result<()> {
        let mut tracks = rows
            .iter()
            .map(|(source, path)| crate::sync::NewTrack::of_file(&self.root, source, path))
            .collect::<Result<Vec<_>>>()?;
        if let Some(uids) = uids {
            for (t, u) in tracks.iter_mut().zip(uids) {
                t.uid = *u;
            }
        }
        // one transaction: synced_write's
        self.synced_write(recording_id, crate::sync::aspect::TRACKS, |a| {
            for t in &tracks {
                a.db.execute(
                    "INSERT INTO tracks (recording_id, source, path, uid, blob) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![recording_id, serde_json::to_string(&t.source)?, t.path, t.uid.to_string(), t.blob.hash.to_string()],
                )?;
            }
            Ok(())
        }, |rep, rec, now_ms, _| {
            for t in &tracks {
                crate::sync::op_track(rep, rec, t, now_ms)?;
            }
            Ok(())
        })
    }

    /// A recording made by a node job: its uid, its tracks' uids and the
    /// first transcript's uid come from `job` (`sync::job_uid`), so the
    /// same job filed twice (a router that moved it to another node while
    /// the first one still ran) merges into one recording on every device.
    /// `scope` goes before each label: empty for the user's own jobs,
    /// "<client>/" for a foreign client's, so a job id it picks cannot
    /// name a recording of someone else. Answers the id, and whether it
    /// was there already.
    pub fn add_recording_for_job(
        &self,
        job: Uid,
        scope: &str,
        kind: Kind,
        project_id: i64,
        tracks: &[(Source, Vec<f32>)],
    ) -> Result<(i64, bool)> {
        let uid = crate::sync::job_uid(job, &format!("{scope}recording"));
        if let Some(id) = self.id_of(uid)? {
            return Ok((id, true));
        }
        let samples = tracks.iter().map(|(_, s)| s.len()).max().unwrap_or(0);
        let r = self.reserve_as(uid, kind, project_id, samples, &[], true)?;
        let uids: Vec<Uid> = (0..tracks.len()).map(|i| crate::sync::job_uid(job, &format!("{scope}track{i}"))).collect();
        self.add_tracks_as(&r, tracks, Some(&uids))?;
        Ok((r.id, false))
    }

    /// Whether a transcript version with this uid is here.
    pub fn has_transcript(&self, uid: Uid) -> Result<bool> {
        Ok(self.db.query_row("SELECT 1 FROM transcripts WHERE uid = ?1", [uid.to_string()], |_| Ok(())).optional()?.is_some())
    }

    /// Store a recording whose Opus files were written while it ran
    /// (spool.rs): the files move into the archive's audio folder, status
    /// `queued`. `samples`: length of the longest track.
    pub fn add_recording_files(&self, kind: Kind, project_id: i64, tracks: &[(Source, PathBuf)], samples: usize, share_allowed: bool) -> Result<i64> {
        let r = self.reserve_as(crate::sync::new_uid(), kind, project_id, samples, &[], share_allowed)?;
        let month = time::OffsetDateTime::from_unix_timestamp(r.created)?
            .format(time::macros::format_description!("[year]/[month]"))?;
        let mut rows = Vec::with_capacity(tracks.len());
        let undo = |rows: &[(Source, String)]| {
            for (_, rel) in rows {
                let _ = std::fs::remove_file(self.root.join(rel));
            }
            // also tells the other devices, which saw the reserved row
            let _ = self.purge(r.id);
        };
        for (i, (source, from)) in tracks.iter().enumerate() {
            let rel = PathBuf::from("audio").join(&month).join(format!("{:06}-{i}.opus", r.id));
            let to = self.root.join(&rel);
            let moved = to.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::copy(from, &to).map(|_| ()));
            if let Err(e) = moved {
                undo(&rows);
                return Err(e).with_context(|| format!("{} into the archive", from.display()));
            }
            rows.push((source.clone(), rel.to_string_lossy().into_owned()));
        }
        if let Err(e) = self.insert_tracks(r.id, &rows) {
            undo(&rows);
            return Err(e);
        }
        Ok(r.id)
    }

    pub fn tracks(&self, recording_id: i64) -> Result<Vec<TrackRow>> {
        let mut st = self.db.prepare("SELECT id, source, path FROM tracks WHERE recording_id = ?1 ORDER BY id")?;
        let rows = st
            .query_map([recording_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(id, src, path)| Ok(TrackRow { id, source: serde_json::from_str(&src)?, path: self.root.join(path) }))
            .collect()
    }

    /// Mixed-down samples of all tracks (Opus, or a synced M4A/MP3).
    pub fn load_audio(&self, recording_id: i64) -> Result<Vec<f32>> {
        let mut mix: Vec<f32> = Vec::new();
        for t in self.tracks(recording_id)? {
            let s = crate::audio_in::read_file(&t.path)?;
            if mix.len() < s.len() {
                mix.resize(s.len(), 0.0);
            }
            for (m, v) in mix.iter_mut().zip(s) {
                *m += v;
            }
        }
        Ok(mix)
    }

    /// Each track on its own (Opus, or a synced M4A/MP3), in track order.
    pub fn load_tracks(&self, recording_id: i64) -> Result<Vec<(Source, Vec<f32>)>> {
        self.tracks(recording_id)?.into_iter().map(|t| Ok((t.source, crate::audio_in::read_file(&t.path)?))).collect()
    }

    /// Source and names of a gespräch.
    pub fn set_meeting(&self, recording_id: i64, info: &MeetingInfo) -> Result<()> {
        self.db.execute("UPDATE recordings SET meeting = ?2 WHERE id = ?1", params![recording_id, serde_json::to_string(info)?])?;
        self.changed(recording_id, false);
        Ok(())
    }

    /// Source and names of a gespräch; None for other recordings and for
    /// gespräche from before speakers.
    pub fn meeting(&self, recording_id: i64) -> Result<Option<MeetingInfo>> {
        let v: Option<String> = self.db.query_row("SELECT meeting FROM recordings WHERE id = ?1", [recording_id], |r| r.get(0))?;
        Ok(v.and_then(|s| serde_json::from_str(&s).ok()))
    }

    /// The remembered names of the other side; empty when none.
    pub fn name_memory(&self) -> Result<NameMemory> {
        Ok(self.meta(NAMES_KEY)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default())
    }

    pub fn set_name_memory(&self, names: &NameMemory) -> Result<()> {
        self.set_meta(NAMES_KEY, &serde_json::to_string(names)?)
    }

    pub fn timeline(&self, id: i64) -> Result<Timeline> {
        let json: String = self.db.query_row("SELECT timeline FROM recordings WHERE id = ?1", [id], |r| r.get(0))?;
        Ok(serde_json::from_str(&json)?)
    }

    pub(crate) fn log_station(id: i64, s: &Station) {
        let source = if s.phone && s.pc_clock_reliable.is_none() { "phone" } else { "pc" };
        log::info!("timeline rec={id} station={s} at_ms={} source={source}", s.at_ms);
    }

    pub(crate) fn stations(&self, id: i64, events: &[Station]) {
        if let Err(e) = self.write_stations(id, events, None) {
            log::warn!("recording {id} timeline: {e}");
        }
    }

    pub(crate) fn phone_stations(&self, snapshot: &nurvoice_proto::sync::PhoneTimeline) -> Result<()> {
        // Never create a recording (or bring a purged one back) for diagnostics.
        if let Some(id) = self.id_of(snapshot.recording)? {
            self.write_stations(id, snapshot.events.events(), Some(snapshot.offset_ms))?;
        }
        Ok(())
    }

    /// Separate writers file audio and transcribe it concurrently. The
    /// first phone clock estimate stays fixed so retries are idempotent.
    fn write_stations(&self, id: i64, events: &[Station], offset: Option<i64>) -> Result<()> {
        if events.is_empty() { return Ok(()); }
        let tx = rusqlite::Transaction::new_unchecked(&self.db, rusqlite::TransactionBehavior::Immediate)?;
        let before = self.timeline(id)?;
        let mut timeline = before.clone();
        if let Some(estimate) = offset {
            let known: Option<i64> = tx.query_row("SELECT phone_offset_ms FROM recordings WHERE id=?1", [id], |r| r.get(0))?;
            let skew = known.unwrap_or(estimate);
            let native = before.events().iter().any(|s| !s.phone && s.reason == Reason::Arrived);
            let mut rows = Vec::new();
            for mut event in events.iter().copied() {
                // Prefer the local worker clock when this PC already filed the job.
                if native && event.pc_clock_reliable.is_some() { continue; }
                event.phone = true;
                event.at_ms = event.at_ms.saturating_add_signed(skew);
                rows.push(event);
            }
            timeline.merge(&rows.into());
        } else {
            if events.iter().any(|e| e.reason == Reason::Arrived) {
                // The phone's result poll may have beaten the local archive hook.
                let local: Vec<_> = before.events().iter().copied()
                    .filter(|s| !s.phone || s.pc_clock_reliable.is_none()).collect();
                timeline = local.into();
            }
            for &event in events { timeline.push(event); }
        }
        if timeline == before { return Ok(()); }
        tx.execute("UPDATE recordings SET timeline = ?2, phone_offset_ms = coalesce(phone_offset_ms, ?3) WHERE id = ?1",
            params![id, serde_json::to_string(&timeline)?, offset])?;
        tx.commit()?;
        for event in timeline.events() {
            if !before.events().iter().any(|s| (s.at_ms, s.reason, s.phone) == (event.at_ms, event.reason, event.phone)) {
                Self::log_station(id, event);
            }
        }
        Ok(())
    }

    pub fn set_status(&self, recording_id: i64, status: Status) -> Result<()> {
        self.db.execute("UPDATE recordings SET status = ?2 WHERE id = ?1", params![recording_id, status.as_str()])?;
        self.changed(recording_id, false);
        Ok(())
    }

    pub fn add_transcript(
        &self,
        recording_id: i64,
        model: &str,
        p: &AsrParams,
        raw: &Transcript,
        text: &str,
    ) -> Result<i64> {
        let version = Version {
            raw_text: &raw.text,
            text,
            segments: serde_json::to_string(&raw.segments)?,
            elapsed_ms: raw.elapsed.as_millis() as i64,
            words: text,
            speakers: None,
        };
        self.add_version(recording_id, model, p, &version)
    }

    /// A transcript version with segments of any shape (a gespräch's carry
    /// speakers); `words` is the text the first-words title comes from.
    pub fn add_version(&self, recording_id: i64, model: &str, p: &AsrParams, v: &Version) -> Result<i64> {
        self.add_version_as(crate::sync::new_uid(), recording_id, model, p, v)
    }

    /// `add_version` under a given uid.
    pub fn add_version_as(&self, uid: Uid, recording_id: i64, model: &str, p: &AsrParams, v: &Version) -> Result<i64> {
        let id = self.synced_write(recording_id, crate::sync::aspect::TRANSCRIPTS, |a| {
            a.db.execute(
                "INSERT INTO transcripts (recording_id, created_at, model, params, raw_text, text, segments, elapsed_ms, speakers, uid)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    recording_id,
                    now(),
                    model,
                    serde_json::to_string(p)?,
                    v.raw_text,
                    v.text,
                    v.segments,
                    v.elapsed_ms,
                    v.speakers,
                    uid.to_string()
                ],
            )?;
            let id = a.db.last_insert_rowid();
            // every transcribed recording has a title: the first words until AI notes
            // replace them; an AI title stays until the AI runs on the new version
            let title = fallback_title(v.words);
            a.db.execute(
                "UPDATE recordings SET status = 'done', title = CASE WHEN ai_status IS NOT 'done' THEN ?2 ELSE title END WHERE id = ?1",
                params![recording_id, (!title.is_empty()).then_some(title)],
            )?;
            Ok(id)
        }, |rep, rec, now_ms, id| crate::sync::op_transcript(&self.db, rep, rec, *id, now_ms))?;
        self.changed(recording_id, true);
        Ok(id)
    }

    /// Oldest recording waiting for transcription whose audio is all here
    /// (a synced one may still wait for its tracks, or for its first one:
    /// the recording can arrive before any audio of it).
    pub fn next_queued(&self) -> Result<Option<i64>> {
        self.next_queued_except(&[])
    }

    /// `next_queued`, passing over recordings with a track of these blobs
    /// (audio a node job of the phone transcribes or just did).
    pub fn next_queued_except(&self, blobs: &[BlobHash]) -> Result<Option<i64>> {
        let skip: Vec<String> = blobs.iter().map(|b| b.to_string()).collect();
        let marks = vec!["?"; skip.len()].join(", ");
        let sql = format!(
            "SELECT id FROM recordings r WHERE status = 'queued' AND trashed = 0
               AND EXISTS (SELECT 1 FROM tracks t WHERE t.recording_id = r.id AND t.present = 1)
               AND NOT EXISTS (SELECT 1 FROM tracks t WHERE t.recording_id = r.id AND t.present = 0)
               AND NOT EXISTS (SELECT 1 FROM tracks t WHERE t.recording_id = r.id AND t.blob IN ({marks}))
             ORDER BY created_at, id LIMIT 1"
        );
        Ok(self
            .db
            .query_row(&sql, rusqlite::params_from_iter(skip.iter()), |r| r.get(0))
            .optional()?)
    }

    /// The recording whose only track is the blob `hash` and that has no
    /// transcript but the phone's preview: one a node job of the phone
    /// just transcribed, waiting here for its text.
    pub fn untranscribed_with_blob(&self, hash: &BlobHash) -> Result<Option<i64>> {
        self.untranscribed_track(hash, None)
    }

    pub(crate) fn untranscribed_track(&self, hash: &BlobHash, recording: Option<Uid>) -> Result<Option<i64>> {
        Ok(self
            .db
            .query_row(
                "SELECT r.id FROM recordings r WHERE r.trashed = 0 AND (?3 IS NULL OR r.uid = ?3)
                   AND (SELECT count(*) FROM tracks t WHERE t.recording_id = r.id) = 1
                   AND EXISTS (SELECT 1 FROM tracks t WHERE t.recording_id = r.id AND t.blob = ?1)
                   AND NOT EXISTS (SELECT 1 FROM transcripts x WHERE x.recording_id = r.id AND x.model != ?2)
                 ORDER BY r.id LIMIT 1",
                params![hash.to_string(), crate::sync::PREVIEW_MODEL, recording.map(|uid| uid.to_string())],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// The newest `limit` recordings, whole rows.
    pub fn list(&self, limit: i64) -> Result<Vec<RecordingRow>> {
        self.list_page(&Page { limit, ..Default::default() })
    }

    /// One page of recordings, newest first. A search reads the whole shown
    /// texts and compares in Rust: SQLite's lower() and LIKE fold ASCII only,
    /// and "Ärger" should find "ärger".
    pub fn list_page(&self, p: &Page) -> Result<Vec<RecordingRow>> {
        let needle = p.query.as_deref().map(str::trim).filter(|q| !q.is_empty()).map(str::to_lowercase);
        // without a search a brief row needs only the start of the text
        let text = if p.brief && needle.is_none() {
            format!("substr({SHOWN_TEXT}, 1, {PREVIEW_CHARS})")
        } else {
            SHOWN_TEXT.to_string()
        };
        let cond = match p.before {
            Some(_) => "WHERE r.trashed = 0 AND (r.created_at < ?2 OR (r.created_at = ?2 AND r.id < ?3))",
            None => "WHERE r.trashed = 0 AND ?2 IS NULL AND ?3 IS NULL",
        };
        let sql = format!(
            "SELECT r.id, r.kind, r.project_id, r.created_at, r.duration_ms, r.status, {text},
                {NOTES_COLUMNS}, r.tags, r.user_notes, r.meeting, {SHOWN_ID}, {NOTE_PATH}, r.uid, r.note_conflicts, r.share, r.exposed
             FROM recordings r {cond} ORDER BY r.created_at DESC, r.id DESC LIMIT ?1"
        );
        let mut st = self.db.prepare(&sql)?;
        let (c, i) = p.before.map_or((None, None), |(c, i)| (Some(c), Some(i)));
        // a search filters after reading, so it cannot stop SQLite at `limit`
        let sql_limit = if needle.is_some() { -1 } else { p.limit };
        let mut out = Vec::new();
        let mut rows = st.query(params![sql_limit, c, i])?;
        while let Some(r) = rows.next()? {
            let mut row = row_from(r)?;
            if let Some(q) = &needle {
                let hit = row.text.as_deref().is_some_and(|t| t.to_lowercase().contains(q))
                    || row.notes.title.as_deref().is_some_and(|t| t.to_lowercase().contains(q));
                if !hit {
                    continue;
                }
            }
            if p.brief {
                row.preview = row.text.take().map(|t| preview(&t));
            }
            self.with_origin(&mut row)?;
            out.push(row);
            if p.limit >= 0 && out.len() as i64 >= p.limit {
                break;
            }
        }
        Ok(out)
    }

    /// One recording's row; None when there is none with this id.
    pub fn row(&self, id: i64, brief: bool) -> Result<Option<RecordingRow>> {
        let text = if brief { format!("substr({SHOWN_TEXT}, 1, {PREVIEW_CHARS})") } else { SHOWN_TEXT.to_string() };
        let sql = format!(
            "SELECT r.id, r.kind, r.project_id, r.created_at, r.duration_ms, r.status, {text},
                {NOTES_COLUMNS}, r.tags, r.user_notes, r.meeting, {SHOWN_ID}, {NOTE_PATH}, r.uid, r.note_conflicts, r.share, r.exposed
             FROM recordings r WHERE r.id = ?1"
        );
        let mut row = self.db.query_row(&sql, [id], row_from).optional()?;
        if brief && let Some(r) = row.as_mut() {
            r.preview = r.text.take().map(|t| preview(&t));
        }
        if let Some(r) = row.as_mut() {
            self.with_origin(r)?;
        }
        Ok(row)
    }

    pub fn transcripts(&self, recording_id: i64) -> Result<Vec<TranscriptRow>> {
        let mut st = self.db.prepare(
            &format!(
                "SELECT t.id, t.created_at, t.model, t.params, t.text, t.segments, t.elapsed_ms,
                    t.id = r.ai_transcript_id, {NOTES_COLUMNS}, t.speakers
             FROM transcripts t JOIN recordings r ON r.id = t.recording_id
             WHERE t.recording_id = ?1 ORDER BY t.id"
            ),
        )?;
        let rows = st
            .query_map([recording_id], |r| {
                Ok(TranscriptRow {
                    id: r.get(0)?,
                    created_at: r.get(1)?,
                    model: r.get(2)?,
                    params: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
                    text: r.get(4)?,
                    segments: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default(),
                    speakers: r.get::<_, Option<String>>(14)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(),
                    elapsed_ms: r.get(6)?,
                    notes: if r.get::<_, Option<bool>>(7)?.unwrap_or(false) { notes_from(r, 8)? } else { Notes::default() },
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// The speaker separation stored with the newest version that has one.
    pub fn speaker_turns(&self, recording_id: i64) -> Result<Option<Vec<Segment>>> {
        let v: Option<String> = self
            .db
            .query_row(
                "SELECT speakers FROM transcripts WHERE recording_id = ?1 AND speakers IS NOT NULL ORDER BY id DESC LIMIT 1",
                [recording_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(v.and_then(|s| serde_json::from_str(&s).ok()))
    }

    /// New names for the speakers of a gespräch (`info`, `lang` for the
    /// default labels): every version whose segments carry speakers gets its
    /// labels and text anew, a version edited by hand its "[mm:ss] Name:"
    /// heads; the AI title and notes get the names replaced where they
    /// appear (`meeting::renames`). Returns what was renamed.
    /// The voices' names go to the other devices as `SpeakerName` (voice n
    /// of the other side is speaker n of the synced segments).
    pub fn rename_speakers(&self, recording_id: i64, info: &MeetingInfo, lang: Option<&str>) -> Result<Vec<(String, String)>> {
        let old = self.meeting(recording_id)?.unwrap_or_default();
        let uid = crate::sync::synced_uid(&self.db, recording_id)?;
        // marked before the rows change, cleared once the ops are in the log
        if let Some(uid) = uid {
            crate::sync::mark_outbox(&self.db, uid, crate::sync::aspect::SPEAKERS)?;
        }
        let pairs = self.relabel_speakers(recording_id, info, lang)?;
        // after the archive's transaction, as every op of this archive
        if let Some(uid) = uid {
            let mut rep = crate::sync::lock(&self.replica);
            let mut any = false;
            let recorded = self.record_ops(&mut rep, uid, |rep, now| {
                any = crate::sync::op_speakers(rep, uid, Some(&old), info, now)?;
                Ok(())
            });
            if recorded && any {
                drop(rep);
                self.replica.local_change();
            }
        }
        Ok(pairs)
    }

    /// `rename_speakers` on this device only: names that came from another
    /// device.
    pub(crate) fn relabel_speakers(&self, recording_id: i64, info: &MeetingInfo, lang: Option<&str>) -> Result<Vec<(String, String)>> {
        let old = self.meeting(recording_id)?.unwrap_or_default();
        let pairs = nurvoice_base::meeting::renames(&old, info, lang);
        let tx = self.db.unchecked_transaction()?;
        let versions: Vec<(i64, String, String)> = {
            let mut st = tx.prepare("SELECT id, text, segments FROM transcripts WHERE recording_id = ?1")?;
            st.query_map([recording_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?
        };
        for (tid, text, segments) in versions {
            let segs: Vec<SpeakerSegment> = serde_json::from_str(&segments).unwrap_or_default();
            let (text, segments) = if segs.is_empty() {
                (heads_renamed(&text, &pairs), segments)
            } else {
                let mut segs = segs;
                nurvoice_base::meeting::relabel(&mut segs, info, lang);
                (nurvoice_base::meeting::render(&segs), serde_json::to_string(&segs)?)
            };
            tx.execute("UPDATE transcripts SET text = ?2, segments = ?3 WHERE id = ?1", params![tid, text, segments])?;
        }
        if !pairs.is_empty() {
            let (title, summary, actions, questions): (Option<String>, Option<String>, Option<String>, Option<String>) = tx.query_row(
                "SELECT title, summary, action_items, open_questions FROM recordings WHERE id = ?1",
                [recording_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            let swap = |s: Option<String>| s.map(|s| nurvoice_base::meeting::replace_names(&s, &pairs));
            let swap_list = |s: Option<String>| {
                s.map(|s| {
                    let list: Vec<String> = serde_json::from_str(&s).unwrap_or_default();
                    let list: Vec<String> = list.iter().map(|x| nurvoice_base::meeting::replace_names(x, &pairs)).collect();
                    serde_json::to_string(&list).unwrap_or(s)
                })
            };
            tx.execute(
                "UPDATE recordings SET title = ?2, summary = ?3, action_items = ?4, open_questions = ?5 WHERE id = ?1",
                params![recording_id, swap(title), swap(summary), swap_list(actions), swap_list(questions)],
            )?;
        }
        tx.execute("UPDATE recordings SET meeting = ?2 WHERE id = ?1", params![recording_id, serde_json::to_string(info)?])?;
        tx.commit()?;
        self.changed(recording_id, true);
        Ok(pairs)
    }

    pub fn kind(&self, recording_id: i64) -> Result<Kind> {
        let k: String = self.db.query_row("SELECT kind FROM recordings WHERE id = ?1", [recording_id], |r| r.get(0))?;
        Ok(Kind::parse(&k))
    }

    /// Id and text of the newest transcript version.
    pub fn latest_transcript(&self, recording_id: i64) -> Result<Option<(i64, String)>> {
        Ok(self
            .db
            .query_row(
                "SELECT id, text FROM transcripts WHERE recording_id = ?1 ORDER BY id DESC LIMIT 1",
                [recording_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub fn set_ai_status(&self, recording_id: i64, status: AiStatus) -> Result<()> {
        self.db.execute(
            "UPDATE recordings SET ai_status = ?2 WHERE id = ?1",
            params![recording_id, status.as_str()],
        )?;
        self.changed(recording_id, false);
        Ok(())
    }

    /// Stores what the provider made from transcript version `transcript_id`.
    /// Without a summary (short transcript) the old one is cleared.
    pub fn set_ai_notes(&self, recording_id: i64, transcript_id: i64, title: &str, summary: Option<&Summary>) -> Result<()> {
        let list = |l: &Vec<String>| serde_json::to_string(l).unwrap_or_else(|_| "[]".into());
        let uid = summary.map(|_| crate::sync::new_uid());
        self.synced_write(recording_id, crate::sync::aspect::SUMMARY, |a| {
            a.db.execute(
                "UPDATE recordings SET title = ?2, summary = ?3, action_items = ?4, open_questions = ?5,
                        ai_status = 'done', ai_error = NULL, ai_transcript_id = ?6, ai_at = ?7, summary_uid = ?8 WHERE id = ?1",
                params![
                    recording_id,
                    title,
                    summary.map(|s| s.overview.clone()),
                    summary.map(|s| list(&s.action_items)),
                    summary.map(|s| list(&s.open_questions)),
                    transcript_id,
                    now(),
                    uid.map(|u| u.to_string())
                ],
            )?;
            Ok(())
        }, |rep, rec, now_ms, _| match (summary, uid) {
            (Some(s), Some(uid)) => crate::sync::op_summary(&self.db, rep, rec, uid, transcript_id, s, now_ms),
            _ => Ok(()),
        })?;
        self.changed(recording_id, false);
        Ok(())
    }

    /// The provider failed on transcript version `transcript_id`: the error
    /// is kept, the title stays the first words, the transcript is untouched.
    pub fn set_ai_failed(&self, recording_id: i64, transcript_id: Option<i64>, error: &str) -> Result<()> {
        self.db.execute(
            "UPDATE recordings SET ai_status = 'failed', ai_error = ?2, ai_transcript_id = ?3, ai_at = ?4 WHERE id = ?1",
            params![recording_id, error, transcript_id, now()],
        )?;
        self.changed(recording_id, false);
        Ok(())
    }

    /// Recordings whose AI notes wait (left over from the last run).
    pub fn ai_queued(&self) -> Result<Vec<i64>> {
        let mut st = self.db.prepare("SELECT id FROM recordings WHERE ai_status = 'queued' ORDER BY created_at, id")?;
        let ids = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<i64>>>()?;
        Ok(ids)
    }

    pub fn transcript_count(&self, recording_id: i64) -> Result<i64> {
        Ok(self.db.query_row("SELECT count(*) FROM transcripts WHERE recording_id = ?1", [recording_id], |r| r.get(0))?)
    }

    // ------------------------------------------------------------ note folder

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self.db.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.db.execute("INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)", [key, value])?;
        Ok(())
    }

    /// Whether the note folder is on when the config does not say: on for an
    /// archive this version created, off for an older one.
    pub fn vault_default(&self) -> Result<bool> {
        Ok(self.meta("vault_default")?.as_deref() == Some("1"))
    }

    /// Days a schnipsel keeps its audio when the config sets none; 0: for good.
    pub fn snippet_audio_days_default(&self) -> Result<u32> {
        Ok(self.meta(SNIPPET_DAYS_KEY)?.and_then(|v| v.parse().ok()).unwrap_or(0))
    }

    /// Every recording's id, oldest first.
    pub fn ids(&self) -> Result<Vec<i64>> {
        let mut st = self.db.prepare("SELECT id FROM recordings ORDER BY created_at, id")?;
        let ids = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<i64>>>()?;
        Ok(ids)
    }

    /// Moves a recording to the trash, here and on every other device (a
    /// tombstone: it beats edits made elsewhere meanwhile). Rows and audio
    /// stay until the trash is emptied; lists, queue and note folder leave
    /// it out. What NurVoice knew about its note file is forgotten, so a
    /// restore writes the note anew. Files of the note folder are the
    /// caller's (`vault::own_files`), read before this.
    pub fn delete(&self, id: i64) -> Result<()> {
        self.synced_write(id, crate::sync::aspect::TRASH, |a| {
            let n = a.db.execute("UPDATE recordings SET trashed = 1 WHERE id = ?1 AND trashed = 0", [id])?;
            anyhow::ensure!(n == 1, "no recording {id}");
            a.db.execute("DELETE FROM vault_files WHERE recording_id = ?1", [id])?;
            Ok(())
        }, |rep, rec, now_ms, _| Ok(rep.delete(rec, now_ms).map(|_| ())?))?;
        Ok(())
    }

    /// Takes a recording out of the trash, here and on every other device.
    pub fn restore(&self, id: i64) -> Result<()> {
        self.synced_write(id, crate::sync::aspect::TRASH, |a| {
            let n = a.db.execute("UPDATE recordings SET trashed = 0 WHERE id = ?1 AND trashed = 1", [id])?;
            anyhow::ensure!(n == 1, "recording {id} is not in the trash");
            Ok(())
        }, |rep, rec, now_ms, _| Ok(rep.restore(rec, now_ms).map(|_| ())?))?;
        self.changed(id, false);
        Ok(())
    }

    /// Whether recording `id` is in the trash.
    pub fn is_trashed(&self, id: i64) -> Result<bool> {
        Ok(self.db.query_row("SELECT trashed FROM recordings WHERE id = ?1", [id], |r| r.get(0)).optional()?.unwrap_or(false))
    }

    /// The recordings in the trash, oldest first.
    pub fn trashed_ids(&self) -> Result<Vec<i64>> {
        let mut st = self.db.prepare("SELECT id FROM recordings WHERE trashed = 1 ORDER BY created_at, id")?;
        let ids = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<i64>>>()?;
        Ok(ids)
    }

    /// Deletes a recording for good: its row with transcript versions, AI
    /// notes and what NurVoice knew about its note file, then its audio
    /// files, on every device (a purge). There is no second copy to restore
    /// it from. Files of the note folder are the caller's
    /// (`vault::own_files`), read before this.
    pub fn purge(&self, id: i64) -> Result<()> {
        let files = self.track_files(id)?;
        let mut rep = crate::sync::lock(&self.replica);
        self.flush_outbox(&mut rep);
        let uid = crate::sync::synced_uid(&self.db, id)?;
        // the purge into the log first: rows gone without it would come
        // back from the other devices
        if let Some(uid) = uid {
            crate::sync::ops_fail_in_test()?;
            rep.purge(uid, nurvoice_sync::now_ms())?;
            self.replica.purged(uid);
        }
        match self.db.execute("DELETE FROM recordings WHERE id = ?1", [id]) {
            Ok(1) => {}
            Ok(_) => anyhow::bail!("no recording {id}"),
            Err(e) => {
                // the projection of the purge removes the rows later
                if let Some(uid) = uid {
                    rep.store_mut().mark_unprojected(uid)?;
                }
                return Err(e.into());
            }
        }
        let lost = self.release_files(files)?;
        crate::sync::blobs_gone(&mut rep, &lost);
        drop(rep);
        if uid.is_some() {
            self.replica.local_change();
        }
        Ok(())
    }

    /// Deletes the audio of a recording and keeps its text, title and notes.
    /// Reports the change to the watch. Only on this device: the other
    /// devices keep it, and it could come back from them on demand.
    pub fn delete_audio(&self, id: i64) -> Result<()> {
        let files = self.track_files(id)?;
        self.db.execute("DELETE FROM tracks WHERE recording_id = ?1", [id])?;
        let gone = self.release_files(files)?;
        crate::sync::evicted(self, &gone);
        self.changed(id, false);
        Ok(())
    }

    /// The files of a recording's tracks (relative to the archive) with
    /// their blobs, read before the rows go.
    pub(crate) fn track_files(&self, id: i64) -> Result<Vec<(String, Option<BlobHash>)>> {
        let rows: Vec<(String, Option<String>)> = self
            .db
            .prepare("SELECT path, blob FROM tracks WHERE recording_id = ?1")?
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows.into_iter().map(|(p, b)| (p, b.and_then(|b| BlobHash::parse(&b).ok()))).collect())
    }

    /// After the rows of some tracks went: removes their files unless a
    /// track of another recording still plays the same file (one blob can
    /// belong to several recordings). Answers the blobs whose bytes no
    /// track holds any more.
    pub(crate) fn release_files(&self, files: Vec<(String, Option<BlobHash>)>) -> Result<Vec<BlobHash>> {
        let mut gone = Vec::new();
        let mut lost = Vec::new();
        for (path, blob) in files {
            let used: bool =
                self.db.query_row("SELECT EXISTS (SELECT 1 FROM tracks WHERE path = ?1)", [&path], |r| r.get(0))?;
            if !used {
                gone.push(self.root.join(&path));
            }
            if let Some(b) = blob
                && !lost.contains(&b)
            {
                let held: bool = self.db.query_row(
                    "SELECT EXISTS (SELECT 1 FROM tracks WHERE blob = ?1 AND present = 1)",
                    [b.to_string()],
                    |r| r.get(0),
                )?;
                if !held {
                    lost.push(b);
                }
            }
        }
        remove_files(&gone);
        Ok(lost)
    }

    /// The retention rule for schnipsel: deletes the audio of every schnipsel
    /// created before `now` minus `days` that has a transcript. The text
    /// stays; memos and gespräche are never touched, and neither is a
    /// schnipsel whose transcription has not worked yet (its audio is all
    /// there is), nor one the user kept as a note: keeping it says so, and
    /// its note embeds the audio. `days` 0 deletes nothing. Answers how many
    /// recordings lost their audio.
    pub fn prune_snippet_audio(&self, days: u32, now: i64) -> Result<usize> {
        if days == 0 {
            return Ok(0);
        }
        let before = now - i64::from(days) * 86_400;
        let mut st = self.db.prepare(
            "SELECT t.recording_id, t.path FROM tracks t JOIN recordings r ON r.id = t.recording_id
             WHERE r.kind = 'snippet' AND r.created_at < ?1
               AND EXISTS (SELECT 1 FROM transcripts x WHERE x.recording_id = r.id)
               AND NOT EXISTS (SELECT 1 FROM vault_files v WHERE v.recording_id = r.id AND v.deleted = 0)",
        )?;
        let rows = st
            .query_map([before], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.is_empty() {
            return Ok(0);
        }
        let mut ids: Vec<i64> = rows.iter().map(|(id, _)| *id).collect();
        ids.dedup();
        let mut files = Vec::new();
        for id in &ids {
            files.extend(self.track_files(*id)?);
        }
        let tx = self.db.unchecked_transaction()?;
        for id in &ids {
            tx.execute("DELETE FROM tracks WHERE recording_id = ?1", [id])?;
        }
        tx.commit()?;
        let gone = self.release_files(files)?;
        crate::sync::evicted(self, &gone);
        Ok(ids.len())
    }

    /// Everything a note file shows of a recording.
    pub fn note_data(&self, recording_id: i64) -> Result<NoteData> {
        let (mut data, shown) = self.db.query_row(
            &format!(
                "SELECT r.kind, r.created_at, r.duration_ms, r.status, {NOTES_COLUMNS}, r.tags, r.user_notes,
                        r.shown_transcript_id
                 FROM recordings r WHERE r.id = ?1"
            ),
            [recording_id],
            |r| {
                let notes = notes_from(r, 4)?;
                let data = NoteData {
                    id: recording_id,
                    kind: Kind::parse(&r.get::<_, String>(0)?),
                    created_at: r.get(1)?,
                    duration_ms: r.get(2)?,
                    status: Status::parse(&r.get::<_, String>(3)?),
                    title: notes.title,
                    summary: notes.summary,
                    tags: json_list(r.get(10)?),
                    user_notes: r.get::<_, Option<String>>(11)?.unwrap_or_default(),
                    transcript: None,
                    versions: 0,
                };
                Ok((data, r.get::<_, Option<i64>>(12)?))
            },
        )?;
        let pick = |sql: &str, arg: i64| {
            self.db
                .query_row(sql, [arg], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
                })
                .optional()
        };
        const COLS: &str = "SELECT id, text, model, params FROM transcripts";
        let pinned = match shown {
            Some(t) => pick(&format!("{COLS} WHERE id = ?1 AND recording_id = {recording_id}"), t)?,
            None => None,
        };
        let shown = match pinned {
            Some(t) => Some(t),
            None => pick(&format!("{COLS} WHERE recording_id = ?1 ORDER BY id DESC LIMIT 1"), recording_id)?,
        };
        data.transcript = shown.map(|(id, text, model, params)| ShownTranscript {
            id,
            text,
            model,
            language: serde_json::from_str::<serde_json::Value>(&params)
                .ok()
                .and_then(|p| p.get("language").and_then(|l| l.as_str()).map(str::to_string)),
        });
        data.versions = self.transcript_count(recording_id)?;
        Ok(data)
    }

    /// None: back to the AI title or the first words.
    pub fn set_user_title(&self, recording_id: i64, title: Option<&str>) -> Result<()> {
        self.synced_write(recording_id, crate::sync::aspect::TITLE, |a| {
            a.db.execute("UPDATE recordings SET user_title = ?2 WHERE id = ?1", params![recording_id, title])?;
            Ok(())
        }, |rep, rec, now_ms, _| crate::sync::op_field(rep, rec, Field::UserTitle, title.map(str::to_string), now_ms))?;
        self.changed(recording_id, false);
        Ok(())
    }

    /// The set of tags; on other devices only what changed here counts
    /// (a tag added there meanwhile stays).
    pub fn set_tags(&self, recording_id: i64, tags: &[String]) -> Result<()> {
        self.set_tags_from(recording_id, tags, None)
    }

    /// `set_tags` for an editor that started from the set `base` (the note
    /// file as NurVoice wrote it): only what it added or removed counts, also
    /// against tags that another device changed since.
    pub fn set_tags_from(&self, recording_id: i64, tags: &[String], base: Option<&[String]>) -> Result<()> {
        self.synced_write(recording_id, crate::sync::aspect::TAGS, |a| {
            let row: Vec<String> = a
                .db
                .query_row("SELECT tags FROM recordings WHERE id = ?1", [recording_id], |r| r.get::<_, Option<String>>(0))?
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default();
            let merged: Vec<String> = match base {
                None => tags.to_vec(),
                Some(base) => {
                    let mut m: Vec<String> = row.into_iter().filter(|t| !base.contains(t) || tags.contains(t)).collect();
                    for t in tags {
                        if !m.contains(t) {
                            m.push(t.clone());
                        }
                    }
                    m
                }
            };
            a.db.execute("UPDATE recordings SET tags = ?2 WHERE id = ?1", params![recording_id, serde_json::to_string(&merged)?])?;
            Ok(())
        }, |rep, rec, now_ms, _| crate::sync::op_tags(rep, rec, tags, base, now_ms))?;
        self.changed(recording_id, false);
        Ok(())
    }

    /// The notes as the user edited the version shown; versions that lost
    /// a concurrent edit on another device stay as conflicts.
    pub fn set_user_notes(&self, recording_id: i64, notes: &str) -> Result<()> {
        let notes = (!notes.trim().is_empty()).then_some(notes);
        self.synced_write(recording_id, crate::sync::aspect::NOTES, |a| {
            a.db.execute("UPDATE recordings SET user_notes = ?2 WHERE id = ?1", params![recording_id, notes])?;
            Ok(())
        }, |rep, rec, now_ms, _| crate::sync::op_field(rep, rec, Field::UserNotes, notes.map(str::to_string), now_ms))?;
        self.changed(recording_id, false);
        Ok(())
    }

    /// The notes as an editor wrote them that started from the text `seen`
    /// (the note file as NurVoice wrote it). Only a version with that text
    /// is replaced: one another device wrote since stays as a conflict
    /// version. The row shows the merged notes afterwards.
    pub fn set_user_notes_from(&self, recording_id: i64, notes: &str, seen: &str) -> Result<()> {
        let notes = (!notes.trim().is_empty()).then_some(notes);
        let uid = crate::sync::synced_uid(&self.db, recording_id)?;
        let Some(uid) = uid else {
            // not in the sync log yet: nothing concurrent to keep
            return self.set_user_notes(recording_id, notes.unwrap_or_default());
        };
        let mut rep = crate::sync::lock(&self.replica);
        self.flush_outbox(&mut rep);
        rep.set_notes_seen(uid, notes.map(str::to_string), Some(seen), nurvoice_sync::now_ms())?;
        // the row from the merged state: shown version and conflicts
        let state = rep.recording(uid)?.unwrap_or_default();
        let conflicts: Vec<&str> = state.notes.conflicts().into_iter().map(|(_, v)| v).collect();
        let written = self.db.execute(
            "UPDATE recordings SET user_notes = ?2, note_conflicts = ?3 WHERE id = ?1",
            params![recording_id, state.notes(), (!conflicts.is_empty()).then(|| serde_json::to_string(&conflicts)).transpose()?],
        );
        if let Err(e) = written {
            // the op is in the log: the projection writes the row later
            rep.store_mut().mark_unprojected(uid)?;
            return Err(e.into());
        }
        drop(rep);
        self.replica.local_change();
        self.changed(recording_id, false);
        Ok(())
    }

    /// A transcript the user edited in the note file: a new version (model
    /// `manual`) that the file keeps showing, whatever is transcribed later.
    pub fn add_manual_transcript(&self, recording_id: i64, text: &str) -> Result<i64> {
        let uid = crate::sync::new_uid();
        let id = self.synced_write(recording_id, crate::sync::aspect::TRANSCRIPTS | crate::sync::aspect::SHOWN, |a| {
            a.db.execute(
                "INSERT INTO transcripts (recording_id, created_at, model, params, raw_text, text, segments, elapsed_ms, uid)
                 VALUES (?1, ?2, ?3, '{}', ?4, ?4, '[]', 0, ?5)",
                params![recording_id, now(), nurvoice_base::vault::MANUAL_MODEL, text, uid.to_string()],
            )?;
            let id = a.db.last_insert_rowid();
            a.db.execute(
                "UPDATE recordings SET shown_transcript_id = ?2, status = 'done' WHERE id = ?1",
                params![recording_id, id],
            )?;
            Ok(id)
        }, |rep, rec, now_ms, id| {
            crate::sync::op_transcript(&self.db, rep, rec, *id, now_ms)?;
            crate::sync::op_field(rep, rec, Field::ShownTranscript, Some(uid.to_string()), now_ms)
        })?;
        self.changed(recording_id, true);
        Ok(id)
    }

    /// Shows transcript version `transcript` of the recording. The newest
    /// version unpins (later transcriptions show as they come) unless it is
    /// one edited by hand, which stays shown whatever comes later.
    pub fn show_version(&self, recording_id: i64, transcript: i64) -> Result<()> {
        let model: Option<String> = self
            .db
            .query_row("SELECT model FROM transcripts WHERE id = ?1 AND recording_id = ?2", [transcript, recording_id], |r| r.get(0))
            .optional()?;
        let Some(model) = model else { anyhow::bail!("recording {recording_id} has no version {transcript}") };
        let newest: i64 =
            self.db.query_row("SELECT max(id) FROM transcripts WHERE recording_id = ?1", [recording_id], |r| r.get(0))?;
        let pin = (transcript != newest || model == nurvoice_base::vault::MANUAL_MODEL).then_some(transcript);
        self.synced_write(recording_id, crate::sync::aspect::SHOWN, |a| {
            a.db.execute("UPDATE recordings SET shown_transcript_id = ?2 WHERE id = ?1", params![recording_id, pin])?;
            Ok(())
        }, |rep, rec, now_ms, _| {
            let uid = match pin {
                Some(t) => crate::sync::transcript_uid(&self.db, t)?,
                None => None,
            };
            crate::sync::op_field(rep, rec, Field::ShownTranscript, uid.map(|u| u.to_string()), now_ms)
        })?;
        self.changed(recording_id, false);
        Ok(())
    }

    /// Memos and gespräche outside the trash, and every recording that has
    /// a note file (a schnipsel kept as a note, or one trashed elsewhere whose
    /// note has to go), oldest first.
    pub fn note_ids(&self) -> Result<Vec<i64>> {
        let mut st = self.db.prepare(
            "SELECT id FROM recordings WHERE (kind IN ('memo', 'meeting') AND trashed = 0)
                OR id IN (SELECT recording_id FROM vault_files) ORDER BY created_at, id",
        )?;
        let ids = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<i64>>>()?;
        Ok(ids)
    }

    pub fn vault_file(&self, recording_id: i64) -> Result<Option<VaultFile>> {
        self.vault_file_where("recording_id = ?1", recording_id.to_string())
    }

    /// The note file at `path` (relative to the folder, `/` between parts).
    pub fn vault_file_at(&self, path: &str) -> Result<Option<VaultFile>> {
        self.vault_file_where("path = ?1 AND deleted = 0", path.to_string())
    }

    fn vault_file_where(&self, cond: &str, arg: String) -> Result<Option<VaultFile>> {
        Ok(self
            .db
            .query_row(
                &format!(
                    "SELECT recording_id, path, stem, hash, title, tags, notes, transcript, extra, deleted
                     FROM vault_files WHERE {cond} LIMIT 1"
                ),
                [arg],
                |r| {
                    Ok(VaultFile {
                        recording_id: r.get(0)?,
                        path: r.get(1)?,
                        stem: r.get(2)?,
                        hash: r.get(3)?,
                        title: r.get(4)?,
                        tags: json_list(r.get(5)?),
                        notes: r.get(6)?,
                        transcript: r.get(7)?,
                        extra: r.get(8)?,
                        deleted: r.get(9)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn put_vault_file(&self, f: &VaultFile) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO vault_files (recording_id, path, stem, hash, title, tags, notes, transcript, extra, deleted)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                f.recording_id,
                f.path,
                f.stem,
                f.hash,
                f.title,
                serde_json::to_string(&f.tags)?,
                f.notes,
                f.transcript,
                f.extra,
                f.deleted
            ],
        )?;
        Ok(())
    }

    /// Schnipsel kept as notes whose note the user did not delete.
    pub fn kept_snippets(&self) -> Result<Vec<i64>> {
        let mut st = self.db.prepare(
            "SELECT v.recording_id FROM vault_files v JOIN recordings r ON r.id = v.recording_id
             WHERE r.kind = 'snippet' AND v.deleted = 0 ORDER BY r.created_at, r.id",
        )?;
        let ids = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<i64>>>()?;
        Ok(ids)
    }

    /// Forgets every note file (another folder, or the folder is gone).
    /// Forgets the note file of recording `id` (it went with the recording).
    pub fn forget_vault_file(&self, id: i64) -> Result<()> {
        self.db.execute("DELETE FROM vault_files WHERE recording_id = ?1", [id])?;
        Ok(())
    }

    pub fn clear_vault_files(&self) -> Result<()> {
        self.db.execute("DELETE FROM vault_files", [])?;
        Ok(())
    }
}

/// A recording as its note file shows it (`Archive::note_data`).
#[derive(Debug, Clone)]
pub struct NoteData {
    pub id: i64,
    pub kind: Kind,
    pub created_at: i64,
    pub duration_ms: i64,
    pub status: Status,
    /// The user's title, else the AI title, else the first words.
    pub title: Option<String>,
    pub summary: Option<Summary>,
    pub tags: Vec<String>,
    pub user_notes: String,
    /// The pinned version, else the newest; None before the first transcript.
    pub transcript: Option<ShownTranscript>,
    pub versions: i64,
}

#[derive(Debug, Clone)]
pub struct ShownTranscript {
    pub id: i64,
    pub text: String,
    pub model: String,
    pub language: Option<String>,
}

/// What NurVoice last wrote to (or took over from) a recording's note file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VaultFile {
    pub recording_id: i64,
    /// Relative to the folder, `/` between parts on every system.
    pub path: String,
    /// File name the note got first; its audio files keep it when the note is renamed.
    pub stem: String,
    /// `nurvoice_base::vault::content_hash` of the file as last seen.
    pub hash: String,
    pub title: String,
    pub tags: Vec<String>,
    pub notes: String,
    pub transcript: String,
    pub extra: String,
    /// The user deleted or moved the file away; it is not written again.
    pub deleted: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::lock;
    use nurvoice_proto::sync::Uid;
    use std::time::Duration;

    #[test]
    fn local_stations_survive_restart_and_go_with_the_recording() {
        let dir = std::env::temp_dir().join(format!("nurvoice-timeline-{}", std::process::id()));
        let a = Archive::open(&dir).unwrap();
        let id = recording(&a, Kind::Memo, 42, None);
        a.stations(id, &[Station::at(Reason::Queued, 1), Station::at(Reason::WaitingGpu, 2)]);
        let mut sample = Station::at(Reason::WaitingGpu, 3);
        sample.gpu_pct = Some(72);
        a.stations(id, &[sample, Station::at(Reason::Transcribing, 4)]);
        a.set_status(id, Status::Transcribing).unwrap();
        drop(a);
        let a = Archive::open(&dir).unwrap();
        let t = a.timeline(id).unwrap();
        assert_eq!(t.events()[1].at_ms, 2);
        assert_eq!(t.events()[1].gpu_pct, Some(72));
        assert_eq!(t.events().iter().map(|s| s.reason).collect::<Vec<_>>(),
            [Reason::Queued, Reason::WaitingGpu, Reason::Transcribing, Reason::Recovered, Reason::Queued]);
        a.delete(id).unwrap();
        a.purge(id).unwrap();
        assert!(a.timeline(id).is_err());
        drop(a);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn store_list_and_retranscribe() {
        let dir = std::env::temp_dir().join(format!("nurvoice-archive-{}", std::process::id()));
        let a = Archive::open(&dir).unwrap();
        let samples = vec![0.1f32; RATE as usize];
        let id = a.add_recording(Kind::Snippet, 1, &[(Source::Mic { target: None }, samples)]).unwrap();
        assert_eq!(a.next_queued().unwrap(), Some(id));
        assert_eq!(a.load_audio(id).unwrap().len(), RATE as usize);
        let t = Transcript { text: "hallo".into(), segments: vec![], elapsed: Duration::from_millis(5) };
        a.add_transcript(id, "turbo", &AsrParams::default(), &t, "hallo").unwrap();
        let p2 = AsrParams { beam_size: 5, ..Default::default() };
        a.add_transcript(id, "turbo", &p2, &t, "Hallo!").unwrap();
        assert_eq!(a.transcript_count(id).unwrap(), 2);
        let rows = a.list(10).unwrap();
        assert_eq!(rows[0].status, Status::Done);
        assert_eq!(rows[0].text.as_deref(), Some("Hallo!"));
        assert_eq!(rows[0].duration_ms, 1000);
        assert_eq!(rows[0].meeting, None);
        assert_eq!(a.next_queued().unwrap(), None);
        let info = MeetingInfo { me: Some("Alex".into()), others: vec!["Sam".into()], ..Default::default() };
        let m = a.add_recording(Kind::Meeting, 1, &[(Source::Mic { target: None }, vec![0.1; 160])]).unwrap();
        a.set_meeting(m, &info).unwrap();
        let rows = a.list(10).unwrap();
        assert_eq!(rows.iter().find(|r| r.id == m).unwrap().meeting.as_ref(), Some(&info), "the list carries the speakers");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn list_stays_fast_with_many_recordings() {
        let dir = std::env::temp_dir().join(format!("nurvoice-archive-many-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        {
            // an archive from before the indexes, filled with 5000 recordings
            // (every tenth a memo with a long text, each with two versions)
            let mut db = Connection::open(dir.join("nurvoice.db")).unwrap();
            db.execute_batch(SCHEMA).unwrap();
            for step in &MIGRATIONS[..3] {
                db.execute_batch(step).unwrap();
            }
            db.pragma_update(None, "user_version", 3).unwrap();
            let tx = db.transaction().unwrap();
            for i in 1..=5000i64 {
                let kind = if i % 10 == 0 { "memo" } else { "snippet" };
                tx.execute(
                    "INSERT INTO recordings (id, kind, project_id, created_at, duration_ms, status) VALUES (?1, ?2, 1, ?3, 6000, 'done')",
                    params![i, kind, 1_790_000_000 + i * 600],
                )
                .unwrap();
                let len = if i % 10 == 0 { 1200 } else { 60 };
                for v in 0..2 {
                    tx.execute(
                        "INSERT INTO transcripts (recording_id, created_at, model, params, raw_text, text, segments, elapsed_ms)
                         VALUES (?1, ?2, 'turbo', '{}', 'x', ?3, '[]', 300)",
                        params![i, 1_790_000_000 + i * 600, format!("{i}.{v} {}", "wort ".repeat(len))],
                    )
                    .unwrap();
                }
            }
            tx.commit().unwrap();
        }
        let a = Archive::open(&dir).unwrap();
        let plan: Vec<String> = a
            .db
            .prepare(&format!("EXPLAIN QUERY PLAN SELECT r.id, {SHOWN_TEXT} FROM recordings r ORDER BY r.created_at DESC, r.id DESC LIMIT 20"))
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let plan = plan.join("\n");
        assert!(plan.contains("recordings_created"), "the order comes from the index:\n{plan}");
        assert!(plan.contains("transcripts_recording"), "the newest version comes from the index:\n{plan}");
        assert!(!plan.contains("TEMP B-TREE"), "no sort over all rows:\n{plan}");
        a.list(20).unwrap();
        let t = std::time::Instant::now();
        let rows = a.list(20).unwrap();
        let took = t.elapsed();
        assert_eq!(rows.len(), 20);
        assert_eq!(rows[0].id, 5000, "newest first");
        assert_eq!(rows[19].id, 4981);
        assert!(rows[0].text.as_deref().unwrap().starts_with("5000.1 "), "the newest version is shown");
        assert_eq!(a.list(10_000).unwrap().len(), 5000);
        // without the indexes this takes hundreds of milliseconds even in release
        assert!(took < Duration::from_millis(100), "list 20 over 5000 recordings took {took:?}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_new_archive_has_the_note_folder_on_and_keeps_that() {
        let dir = std::env::temp_dir().join(format!("nurvoice-archive-fresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(Archive::open(&dir).unwrap().vault_default().unwrap());
        // the second start finds the file, but the decision is stored
        assert!(Archive::open(&dir).unwrap().vault_default().unwrap());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_archive_from_before_sync_loses_nothing_and_goes_into_the_log_whole() {
        let dir = std::env::temp_dir().join(format!("nurvoice-archive-v6-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("audio/2026/10")).unwrap();
        {
            // an archive as the version before sync left it (user_version 6)
            let mut db = Connection::open(dir.join("nurvoice.db")).unwrap();
            db.execute_batch(SCHEMA).unwrap();
            let tx = db.transaction().unwrap();
            for step in &MIGRATIONS[..6] {
                tx.execute_batch(step).unwrap();
            }
            tx.pragma_update(None, "user_version", 6).unwrap();
            tx.execute("INSERT INTO projects (id, name, created_at) VALUES (2, 'Umzug', 1790000000)", []).unwrap();
            tx.execute(
                "INSERT INTO recordings (id, kind, project_id, created_at, duration_ms, status, title, tags, user_title, user_notes,
                     summary, action_items, open_questions, ai_status, ai_transcript_id, meeting)
                 VALUES (1, 'meeting', 2, 1790000000, 1000, 'done', 'Erste Worte', '[\"a\",\"b\"]', 'Mein Titel', 'meins',
                     'kurz', '[\"tun\"]', '[]', 'done', 11, '{\"source\":{\"type\":\"desktop\"},\"me\":\"Alex\"}')",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO recordings (id, kind, project_id, created_at, duration_ms, status) VALUES (2, 'snippet', 1, 1790000100, 500, 'queued')",
                [],
            )
            .unwrap();
            for (tid, rid, model, text) in [(10, 1, "turbo", "alt"), (11, 1, "manual", "von Hand"), (12, 1, "turbo", "neu")] {
                tx.execute(
                    "INSERT INTO transcripts (id, recording_id, created_at, model, params, raw_text, text, segments, elapsed_ms)
                     VALUES (?1, ?2, 1790000050, ?3, '{\"language\":\"de\"}', ?4, ?4, '[{\"start_ms\":0,\"end_ms\":500,\"text\":\"x\"}]', 7)",
                    params![tid, rid, model, text],
                )
                .unwrap();
            }
            tx.execute("UPDATE recordings SET shown_transcript_id = 11 WHERE id = 1", []).unwrap();
            for (n, rid) in [(0, 1), (1, 1), (0, 2)] {
                let rel = format!("audio/2026/10/{rid:06}-{n}.opus");
                opusfile::write(&dir.join(&rel), &vec![0.1; 1600 * (n + 1)]).unwrap();
                let source = if n == 0 { r#"{"Mic":{"target":null}}"# } else { r#"{"Desktop":{"sink":null}}"# };
                tx.execute("INSERT INTO tracks (recording_id, source, path) VALUES (?1, ?2, ?3)", params![rid, source, rel]).unwrap();
            }
            tx.commit().unwrap();
        }
        let before = |a: &Archive| {
            let mut rows = a.list(10).unwrap();
            for r in &mut rows {
                r.uid = None;
            }
            serde_json::to_value(&rows).unwrap()
        };
        let a = Archive::open(&dir).unwrap();
        a.set_share_mode(Default::default());
        let v: i64 = a.db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v as usize, MIGRATIONS.len());
        let rows = a.list(10).unwrap();
        assert_eq!(rows.len(), 2);
        let m = rows.iter().find(|r| r.id == 1).unwrap();
        assert_eq!((m.notes.title.as_deref(), m.text.as_deref(), m.user_notes.as_deref()), (Some("Mein Titel"), Some("von Hand"), Some("meins")));
        assert_eq!(m.tags, ["a", "b"]);
        assert_eq!(m.meeting.as_ref().and_then(|i| i.me.as_deref()), Some("Alex"));
        assert_eq!(a.transcripts(1).unwrap().len(), 3);
        assert_eq!(a.tracks(1).unwrap().len(), 2);
        assert_eq!(a.next_queued().unwrap(), Some(2), "the queue is as it was");
        for table in ["projects", "recordings", "transcripts", "tracks"] {
            let missing: i64 = a.db.query_row(&format!("SELECT count(*) FROM {table} WHERE uid IS NULL"), [], |r| r.get(0)).unwrap();
            assert_eq!(missing, 0, "every row of {table} has a uid");
        }
        let uid = Uid::parse(m.uid.as_deref().unwrap()).unwrap();
        let mut ms = [0u8; 8];
        ms[2..].copy_from_slice(&uid.as_bytes()[..6]);
        assert_eq!(u64::from_be_bytes(ms), 1_790_000_000_000, "the uid keeps the recording's time");
        let shown = before(&a);
        assert!(crate::sync::states(&a).unwrap().is_empty(), "nothing in the log before the first sync");

        // the first sync writes it all into the log
        assert_eq!(a.export_unsynced().unwrap(), 2);
        assert_eq!(a.export_unsynced().unwrap(), 0, "only once");
        assert_eq!(before(&a), shown, "exporting changes nothing a view shows");
        let states = crate::sync::states(&a).unwrap();
        let s = &states[&uid];
        assert_eq!(s.created.as_ref().unwrap().kind, nurvoice_proto::sync::RecordingKind::Meeting);
        assert_eq!((s.title(), s.notes(), s.project()), (Some("Mein Titel"), Some("meins"), Some("Umzug")));
        assert_eq!(s.tags().collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(s.tracks.len(), 2);
        assert_eq!(s.transcripts.len(), 3);
        assert_eq!(s.shown_transcript().unwrap().1.text, "von Hand");
        assert_eq!(s.latest_summary().unwrap().1.text, "kurz");
        assert_eq!(s.latest_summary().unwrap().1.action_items, ["tun"]);

        // what another archive makes of it
        let other_dir = dir.with_extension("other");
        let _ = std::fs::remove_dir_all(&other_dir);
        let b = Archive::open(&other_dir).unwrap();
        let req = lock(&a.replica).sync_request(Some(&Default::default()), None, None).unwrap();
        crate::sync::serve_round(&b, req).unwrap();
        let mut theirs = before(&b);
        let mut ours = before(&a);
        // local only: ids, the queue status, the note file and whose it is
        for v in [&mut theirs, &mut ours] {
            for r in v.as_array_mut().unwrap() {
                let o = r.as_object_mut().unwrap();
                for k in ["id", "shown_transcript", "status", "project_id", "meeting", "note", "share"] {
                    o.remove(k);
                }
            }
        }
        assert_eq!(theirs, ours);
        std::fs::remove_dir_all(dir).ok();
        std::fs::remove_dir_all(other_dir).ok();
    }

    fn tmp_archive(tag: &str) -> (PathBuf, Archive) {
        let dir = std::env::temp_dir().join(format!("nurvoice-archive-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = Archive::open(&dir).unwrap();
        (dir, a)
    }

    #[test]
    fn recordings_from_either_fallback_stay_private_after_a_restart() {
        use crate::config::{Access, Config, Fallback, ShareMode};
        for fallback in [Fallback::Defaults, Fallback::LastGood] {
            let root = tempfile::tempdir().unwrap();
            let a = Archive::open(root.path()).unwrap();
            let mut cfg = Config::parse("[node]\nenabled = true\nshare = 'blacklist'").unwrap();
            let access = Access::apply(fallback, &mut cfg);
            a.configure_sharing(access.share);
            let writer = a.another().unwrap();
            let fresh = writer.reserve_dictation(16000, 1000).unwrap().0.id;
            let recovered = writer.add_recording_files(Kind::Memo, 1, &[], 16000, true).unwrap();
            drop(writer);
            drop(a);
            let a = Archive::open(root.path()).unwrap();
            a.set_share_mode(ShareMode::Blacklist);
            // The crash was under restrictions, but recovery itself is not.
            let earlier = a.add_recording_files(Kind::Meeting, 1, &[], 16000, false).unwrap();
            for id in [fresh, recovered, earlier] {
                assert!(!a.share_of(id).unwrap().1);
                assert!(!a.may_place(id));
            }
            let other = tempfile::tempdir().unwrap();
            let peer = Archive::open(other.path()).unwrap();
            let request = || lock(&peer.replica).sync_request(Some(&Default::default()), None, None).unwrap();
            assert!(crate::sync::serve_round(&a, request()).unwrap().0.ops.is_empty());
            a.reserve_recording(Kind::Snippet, 1, &[]).unwrap();
            assert!(!crate::sync::serve_round(&a, request()).unwrap().0.ops.is_empty());
        }
    }

    /// The mode used to be a default that applied from the first line: a
    /// dictation reserved before the node read its setting left the device.
    #[test]
    fn a_recording_made_before_the_share_mode_is_known_stays_on_the_device() {
        let (dir, a) = tmp_archive("mode-unknown");
        assert_eq!(a.share_mode(), None, "nobody applied a mode yet");
        let r = a.reserve_recording(Kind::Snippet, 1, &[]).unwrap();
        let uid = crate::sync::synced_uid(&a.db, r.id).unwrap().unwrap();
        assert!(!a.share_of(r.id).unwrap().1, "not offered");
        assert!(lock(&a.replica).is_kept_local(&uid), "its ops go under the shadow origin");
        // once the mode is applied, new recordings follow it
        a.set_share_mode(crate::config::ShareMode::Blacklist);
        let r2 = a.reserve_recording(Kind::Snippet, 1, &[]).unwrap();
        assert!(a.share_of(r2.id).unwrap().1);
        assert!(!lock(&a.replica).is_kept_local(&crate::sync::synced_uid(&a.db, r2.id).unwrap().unwrap()));
        // the audio goes to a peer only while the rule is known
        assert!(a.may_place(r2.id) && !a.may_place(r.id));
        a.configure_sharing(None);
        assert!(!a.may_place(r2.id));
        a.set_share_mode(crate::config::ShareMode::Blacklist);
        a.db.execute("INSERT INTO device_list (id, json) VALUES (?1, '{')", [a.device().to_string()]).unwrap();
        assert!(!a.may_place(r2.id) && a.share_mode().is_none());
        std::fs::remove_dir_all(dir).ok();
    }

    /// A recording from before sync is not in the log until its export; its
    /// mark already says what the list shows.
    #[test]
    fn a_mark_on_a_recording_from_before_sync_shows_at_once() {
        let (dir, a) = tmp_archive("mark-unsynced");
        a.set_share_mode(crate::config::ShareMode::Blacklist);
        let id = a.reserve_recording(Kind::Memo, 1, &[]).unwrap().id;
        a.db.execute("UPDATE recordings SET synced = 0 WHERE id = ?1", [id]).unwrap();
        use nurvoice_base::ipc::ShareMark;
        for (mark, shared) in [(ShareMark::Local, false), (ShareMark::Shared, true)] {
            a.set_share(id, Some(mark)).unwrap();
            assert_eq!(a.sharing(id).unwrap().unwrap().shared, Some(shared));
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// A second open of the archive (another thread, the worker) used to
    /// replace what the replica keeps local by what the rows say, and a
    /// recording whose row was not there yet was forgotten.
    #[test]
    fn opening_the_archive_again_never_forgets_a_recording_kept_local() {
        let (dir, a) = tmp_archive("keep-local");
        let uid = crate::sync::new_uid();
        lock(&a.replica).keep_local(uid, true);
        // no row for it yet
        let again = Archive::open(&dir).unwrap();
        assert!(lock(&again.replica).is_kept_local(&uid));
        again.load_local_only().unwrap();
        assert!(lock(&a.replica).is_kept_local(&uid));
        std::fs::remove_dir_all(dir).ok();
    }

    /// The decision to keep a recording local is made inside the hold that
    /// inserts it, whatever the replica said before.
    #[test]
    fn the_local_decision_is_applied_in_the_hold_that_inserts_the_recording() {
        let (dir, a) = tmp_archive("insert-hold");
        let (stays, leaves) = (crate::sync::new_uid(), crate::sync::new_uid());
        lock(&a.replica).keep_local(leaves, true);
        for (uid, local) in [(stays, true), (leaves, false)] {
            a.synced_insert(uid, local, |_| Ok(()), |_, _, _| Ok(())).unwrap();
        }
        assert!(lock(&a.replica).is_kept_local(&stays));
        assert!(!lock(&a.replica).is_kept_local(&leaves));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_archive_from_before_the_note_folder_keeps_its_rows_and_the_folder_off() {
        let dir = std::env::temp_dir().join(format!("nurvoice-archive-v1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        {
            // an archive as the version before the note folder left it
            let db = Connection::open(dir.join("nurvoice.db")).unwrap();
            db.execute_batch(SCHEMA).unwrap();
            db.execute_batch(MIGRATIONS[0]).unwrap();
            db.pragma_update(None, "user_version", 1).unwrap();
            db.execute("INSERT INTO recordings (kind, project_id, created_at, duration_ms, status) VALUES ('memo', 1, 1, 1000, 'done')", [])
                .unwrap();
        }
        let a = Archive::open(&dir).unwrap();
        assert!(!a.vault_default().unwrap(), "no folder appears unasked after an update");
        let v: i64 = a.db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v as usize, MIGRATIONS.len());
        let rows = a.list(10).unwrap();
        assert_eq!((rows.len(), rows[0].tags.len(), rows[0].user_notes.as_deref()), (1, 0, None));
        drop(a);
        assert!(!Archive::open(&dir).unwrap().vault_default().unwrap(), "and stays off");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn user_title_tags_notes_and_a_pinned_version() {
        let dir = std::env::temp_dir().join(format!("nurvoice-archive-user-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = Archive::open(&dir).unwrap();
        let id = a.add_recording(Kind::Memo, 1, &[(Source::Mic { target: None }, vec![0.0; 1600])]).unwrap();
        let t = Transcript { text: "x".into(), segments: vec![], elapsed: Duration::from_millis(1) };
        a.add_transcript(id, "turbo", &AsrParams { language: Some("de".into()), ..Default::default() }, &t, "erste").unwrap();
        a.set_user_title(id, Some("Mein Titel")).unwrap();
        a.set_tags(id, &["a".into(), "b".into()]).unwrap();
        a.set_user_notes(id, "meins").unwrap();
        let m = a.add_manual_transcript(id, "von Hand").unwrap();
        a.add_transcript(id, "turbo", &AsrParams::default(), &t, "später").unwrap();
        let r = &a.list(1).unwrap()[0];
        assert_eq!(r.notes.title.as_deref(), Some("Mein Titel"));
        assert_eq!((r.tags.clone(), r.user_notes.as_deref()), (vec!["a".to_string(), "b".into()], Some("meins")));
        assert_eq!(r.text.as_deref(), Some("von Hand"), "the pinned version, not the newest");
        let d = a.note_data(id).unwrap();
        let shown = d.transcript.unwrap();
        assert_eq!((shown.id, shown.model.as_str(), d.versions), (m, "manual", 3));
        a.set_user_title(id, None).unwrap();
        a.set_user_notes(id, "  ").unwrap();
        let r = &a.list(1).unwrap()[0];
        assert_eq!(r.notes.title.as_deref(), Some("später"), "back to the first words of the newest version");
        assert_eq!(r.user_notes, None);
        let v = a.note_data(id).unwrap();
        assert_eq!(v.title.as_deref(), Some("später"));
        std::fs::remove_dir_all(dir).ok();
    }

    /// A recording of `kind` with one track and, if `text`, a transcript,
    /// created at `created` (Unix seconds).
    fn recording(a: &Archive, kind: Kind, created: i64, text: Option<&str>) -> i64 {
        let id = a.add_recording(kind, 1, &[(Source::Mic { target: None }, vec![0.1; 1600])]).unwrap();
        a.db.execute("UPDATE recordings SET created_at = ?2 WHERE id = ?1", params![id, created]).unwrap();
        if let Some(t) = text {
            let tr = Transcript { text: t.into(), segments: vec![], elapsed: Duration::from_millis(1) };
            a.add_transcript(id, "turbo", &AsrParams::default(), &tr, t).unwrap();
        }
        id
    }

    #[test]
    fn delete_trashes_purge_takes_everything_and_delete_audio_keeps_the_text() {
        let dir = std::env::temp_dir().join(format!("nurvoice-archive-delete-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = Archive::open(&dir).unwrap();
        let tracks = vec![(Source::Mic { target: None }, vec![0.1; 1600]), (Source::Desktop { sink: None }, vec![0.1; 1600])];
        let gone = a.add_recording(Kind::Meeting, 1, &tracks).unwrap();
        let t = Transcript { text: "weg".into(), segments: vec![], elapsed: Duration::from_millis(1) };
        a.add_transcript(gone, "turbo", &AsrParams::default(), &t, "weg").unwrap();
        a.set_ai_notes(gone, 1, "Titel", Some(&Summary { overview: "kurz".into(), action_items: vec![], open_questions: vec![] })).unwrap();
        a.put_vault_file(&VaultFile { recording_id: gone, path: "2026/11/x.md".into(), ..Default::default() }).unwrap();
        let files: Vec<PathBuf> = a.tracks(gone).unwrap().into_iter().map(|t| t.path).collect();
        assert!(files.len() == 2 && files.iter().all(|f| f.exists()));
        let stays = recording(&a, Kind::Memo, now(), Some("bleibt"));

        a.delete(gone).unwrap();
        assert!(a.is_trashed(gone).unwrap(), "first into the trash");
        assert!(files.iter().all(|f| f.exists()), "the trash keeps the audio");
        assert!(a.list(10).unwrap().iter().all(|r| r.id != gone), "the list leaves it out");
        assert!(a.delete(gone).is_err(), "it is in the trash already");
        a.restore(gone).unwrap();
        assert!(!a.is_trashed(gone).unwrap());
        assert!(a.restore(gone).is_err(), "not in the trash any more");
        a.delete(gone).unwrap();
        assert_eq!(a.trashed_ids().unwrap(), vec![gone]);

        a.purge(gone).unwrap();
        assert!(files.iter().all(|f| !f.exists()), "the audio of every track is gone");
        assert!(a.row(gone, false).unwrap().is_none());
        for table in ["transcripts", "tracks", "vault_files"] {
            let n: i64 =
                a.db.query_row(&format!("SELECT count(*) FROM {table} WHERE recording_id = ?1"), [gone], |r| r.get(0)).unwrap();
            assert_eq!(n, 0, "{table} keeps nothing of the deleted recording");
        }
        assert!(a.purge(gone).is_err(), "a second purge says the recording is gone");
        assert_eq!(a.ids().unwrap(), vec![stays]);

        let audio = a.tracks(stays).unwrap()[0].path.clone();
        a.delete_audio(stays).unwrap();
        assert!(!audio.exists());
        assert!(a.tracks(stays).unwrap().is_empty());
        assert_eq!(a.row(stays, false).unwrap().unwrap().text.as_deref(), Some("bleibt"), "the text stays");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_retention_rule_takes_only_old_schnipsel_audio() {
        let dir = std::env::temp_dir().join(format!("nurvoice-archive-retention-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = Archive::open(&dir).unwrap();
        // the clock of the test: a fixed day, recordings around 30 days back
        let now = 1_800_000_000;
        let day = 86_400;
        let old = recording(&a, Kind::Snippet, now - 31 * day, Some("alt"));
        let fresh = recording(&a, Kind::Snippet, now - 29 * day, Some("neu"));
        let untranscribed = recording(&a, Kind::Snippet, now - 60 * day, None);
        let memo = recording(&a, Kind::Memo, now - 365 * day, Some("memo"));
        let meeting = recording(&a, Kind::Meeting, now - 365 * day, Some("gespräch"));
        let audio = |id| a.tracks(id).unwrap().first().map(|t| t.path.clone());
        let old_file = audio(old).unwrap();

        assert_eq!(a.prune_snippet_audio(0, now).unwrap(), 0, "0 days: never");
        assert!(old_file.exists());
        assert_eq!(a.prune_snippet_audio(30, now).unwrap(), 1);
        assert!(!old_file.exists() && audio(old).is_none(), "the old schnipsel lost its audio");
        assert_eq!(a.row(old, false).unwrap().unwrap().text.as_deref(), Some("alt"), "its text stays");
        for (id, what) in [(fresh, "a younger schnipsel"), (untranscribed, "a schnipsel without text"), (memo, "a memo"), (meeting, "a gespräch")] {
            assert!(audio(id).is_some_and(|p| p.exists()), "{what} keeps its audio");
        }
        // a day later the next one is due; running it twice changes nothing more
        assert_eq!(a.prune_snippet_audio(30, now + 2 * day).unwrap(), 1);
        assert!(audio(fresh).is_none());
        assert_eq!(a.prune_snippet_audio(30, now + 2 * day).unwrap(), 0);
        // 7 days reaches nothing the 30 did not
        assert_eq!(a.prune_snippet_audio(7, now + 2 * day).unwrap(), 0);
        assert!(audio(untranscribed).is_some() && audio(memo).is_some() && audio(meeting).is_some());
        // a schnipsel kept as a note keeps its audio; once its note is
        // deleted, the rule takes it like any other
        let kept = recording(&a, Kind::Snippet, now - 40 * day, Some("behalten"));
        a.put_vault_file(&VaultFile { recording_id: kept, path: "2026/11/k.md".into(), ..Default::default() }).unwrap();
        assert_eq!(a.prune_snippet_audio(30, now + 2 * day).unwrap(), 0, "kept as a note");
        assert!(audio(kept).is_some_and(|p| p.exists()));
        assert_eq!(a.row(kept, true).unwrap().unwrap().note.as_deref(), Some("2026/11/k.md"));
        let mut f = a.vault_file(kept).unwrap().unwrap();
        f.deleted = true;
        a.put_vault_file(&f).unwrap();
        assert_eq!(a.row(kept, true).unwrap().unwrap().note, None, "a deleted note is none");
        assert_eq!(a.prune_snippet_audio(30, now + 2 * day).unwrap(), 1);
        assert!(audio(kept).is_none());
        std::fs::remove_dir_all(dir).ok();
    }

    /// A typo in config.toml, then a restart, once deleted the audio of
    /// schnipsel older than 30 days: the defaults ran instead of the user's
    /// "keep for good".
    #[test]
    fn a_typo_in_the_config_never_shortens_the_retention() {
        use crate::config::{Fallback, Loaded};
        let dir = std::env::temp_dir().join(format!("nurvoice-archive-typo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = Archive::open(&dir.join("archive")).unwrap();
        let now = 1_800_000_000;
        let old = recording(&a, Kind::Snippet, now - 90 * 86_400, Some("alt"));
        let file = a.tracks(old).unwrap()[0].path.clone();
        assert_eq!(a.snippet_audio_days_default().unwrap(), 30, "the archive's own rule for a new installation");
        // what the service does with the config at start (`prune_if_due`)
        let prune = |l: Loaded| {
            let (cfg, access) = l.runtime();
            match access.retention(&cfg, &a).unwrap() {
                Some(days) => a.prune_snippet_audio(days, now).unwrap(),
                None => 0,
            }
        };

        let path = dir.join("config.toml");
        std::fs::write(&path, "snippet_audio_days = 30\n").unwrap();
        Loaded::at(&path);
        // The last good copy may be stale: it still says 30 days.
        std::fs::write(&path, "snippet_audio_days = 0\nsouunds = true\n").unwrap();
        let l = Loaded::at(&path);
        assert_eq!(l.fallback, Fallback::LastGood);
        assert_eq!(prune(l), 0);
        assert!(file.exists(), "the audio stays");
        // no copy to fall back on: nothing is deleted at all
        std::fs::remove_file(crate::config::last_good_path(&path)).unwrap();
        let l = Loaded::at(&path);
        assert_eq!(l.fallback, Fallback::Defaults);
        assert_eq!(prune(l), 0);
        assert!(file.exists(), "the audio stays");
        // only a rule the user made deletes: with 30 days it goes
        std::fs::write(&path, "snippet_audio_days = 30\n").unwrap();
        assert_eq!(prune(Loaded::at(&path)), 1);
        assert!(!file.exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_chosen_version_is_shown_and_the_newest_unpins() {
        let dir = std::env::temp_dir().join(format!("nurvoice-archive-show-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = Archive::open(&dir).unwrap();
        let id = recording(&a, Kind::Memo, now(), Some("eins"));
        let said = |t: &str| Transcript { text: t.into(), segments: vec![], elapsed: Duration::from_millis(1) };
        a.add_transcript(id, "turbo", &AsrParams::default(), &said("zwei"), "zwei").unwrap();
        let v: Vec<i64> = a.transcripts(id).unwrap().iter().map(|t| t.id).collect();
        let shown = |a: &Archive| {
            let r = a.row(id, false).unwrap().unwrap();
            (r.text.unwrap(), r.shown_transcript.unwrap(), a.note_data(id).unwrap().versions)
        };
        a.show_version(id, v[0]).unwrap();
        assert_eq!(shown(&a), ("eins".into(), v[0], 2));
        // pinned: a later transcription is one more version, the choice stays
        a.add_transcript(id, "turbo", &AsrParams::default(), &said("drei"), "drei").unwrap();
        assert_eq!(shown(&a).0, "eins");
        let v: Vec<i64> = a.transcripts(id).unwrap().iter().map(|t| t.id).collect();
        a.show_version(id, v[2]).unwrap();
        assert_eq!(shown(&a), ("drei".into(), v[2], 3));
        a.add_transcript(id, "turbo", &AsrParams::default(), &said("vier"), "vier").unwrap();
        assert_eq!(shown(&a).0, "vier", "the newest unpinned: new versions show again");
        // a hand-edited newest version stays pinned
        let m = a.add_manual_transcript(id, "von Hand").unwrap();
        a.show_version(id, m).unwrap();
        a.add_transcript(id, "turbo", &AsrParams::default(), &said("fünf"), "fünf").unwrap();
        assert_eq!(shown(&a).0, "von Hand");
        assert!(a.show_version(id, 999_999).is_err(), "another recording's or no version");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_new_archive_keeps_schnipsel_audio_30_days_an_old_one_for_good() {
        let dir = std::env::temp_dir().join(format!("nurvoice-archive-days-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(Archive::open(&dir).unwrap().snippet_audio_days_default().unwrap(), SNIPPET_AUDIO_DAYS_NEW);
        assert_eq!(Archive::open(&dir).unwrap().snippet_audio_days_default().unwrap(), 30, "stored, not guessed again");
        std::fs::remove_dir_all(&dir).ok();
        // an archive of the version before the rule (migration 4 done)
        std::fs::create_dir_all(&dir).unwrap();
        {
            let db = Connection::open(dir.join("nurvoice.db")).unwrap();
            db.execute_batch(SCHEMA).unwrap();
            for step in &MIGRATIONS[..4] {
                db.execute_batch(step).unwrap();
            }
            db.pragma_update(None, "user_version", 4).unwrap();
            db.execute("INSERT INTO meta (key, value) VALUES ('vault_default', '1')", []).unwrap();
            db.execute("INSERT INTO recordings (kind, project_id, created_at, duration_ms, status) VALUES ('snippet', 1, 0, 0, 'done')", [])
                .unwrap();
        }
        let a = Archive::open(&dir).unwrap();
        assert_eq!(a.snippet_audio_days_default().unwrap(), 0, "an existing installation keeps its audio");
        let v: i64 = a.db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v as usize, MIGRATIONS.len());
        assert_eq!(a.ids().unwrap().len(), 1, "nothing lost on the way");
        assert!(a.vault_default().unwrap(), "the earlier decision stays");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn old_kind_names_are_migrated() {
        let dir = std::env::temp_dir().join(format!("nurvoice-archive-kinds-{}", std::process::id()));
        let a = Archive::open(&dir).unwrap();
        for k in ["short", "note", "meeting"] {
            a.db.execute(
                "INSERT INTO recordings (kind, project_id, created_at, duration_ms, status) VALUES (?1, 1, 0, 0, 'done')",
                [k],
            )
            .unwrap();
        }
        drop(a);
        let a = Archive::open(&dir).unwrap();
        let mut st = a.db.prepare("SELECT kind FROM recordings ORDER BY kind").unwrap();
        let kinds: Vec<String> = st.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert_eq!(kinds, ["meeting", "memo", "snippet"]);
        std::fs::remove_dir_all(dir).ok();
    }

    /// The schema as it was before migrations existed (up to a3d294f).
    #[test]
    fn an_archive_from_a_newer_schema_is_not_opened_and_every_start_marks_the_schema() {
        let dir = tempfile::tempdir().unwrap();
        let a = Archive::open(dir.path()).unwrap();
        assert_eq!(a.meta(SCHEMA_VERSION_KEY).unwrap(), Some(MIGRATIONS.len().to_string()));
        drop(a);
        // a later build migrated one step further
        Connection::open(dir.path().join("nurvoice.db")).unwrap().pragma_update(None, "user_version", MIGRATIONS.len() as i64 + 1).unwrap();
        let err = Archive::open(dir.path()).err().expect("an older build must not run on it").to_string();
        assert!(err.contains("newer NurVoice"), "{err}");
        // and the file was left as it was
        let v: i64 = Connection::open(dir.path().join("nurvoice.db")).unwrap().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, MIGRATIONS.len() as i64 + 1);
    }

    const OLD_SCHEMA: &str = r#"
CREATE TABLE projects (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, created_at INTEGER NOT NULL);
INSERT INTO projects (id, name, created_at) VALUES (1, 'Inbox', 0);
CREATE TABLE recordings (id INTEGER PRIMARY KEY, kind TEXT NOT NULL, project_id INTEGER NOT NULL REFERENCES projects(id),
    created_at INTEGER NOT NULL, duration_ms INTEGER NOT NULL, status TEXT NOT NULL, title TEXT);
CREATE INDEX recordings_status ON recordings(status);
CREATE TABLE tracks (id INTEGER PRIMARY KEY, recording_id INTEGER NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
    source TEXT NOT NULL, path TEXT NOT NULL);
CREATE TABLE transcripts (id INTEGER PRIMARY KEY, recording_id INTEGER NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL, model TEXT NOT NULL, params TEXT NOT NULL, raw_text TEXT NOT NULL, text TEXT NOT NULL,
    segments TEXT NOT NULL, elapsed_ms INTEGER NOT NULL);
INSERT INTO recordings VALUES (1, 'memo', 1, 100, 5000, 'done', NULL);
INSERT INTO recordings VALUES (2, 'note', 1, 200, 9000, 'queued', NULL);
INSERT INTO recordings VALUES (3, 'meeting', 1, 300, 9000, 'done', 'Von Hand benannt');
INSERT INTO transcripts VALUES (1, 1, 100, 'turbo', '{}', 'roh', 'Erste Fassung', '[]', 10);
INSERT INTO transcripts VALUES (2, 1, 110, 'turbo', '{}', 'roh', 'Wir planen den Umzug ins neue Büro am Montag und packen vorher', '[]', 10);
INSERT INTO transcripts VALUES (3, 3, 300, 'turbo', '{}', 'roh', 'Hallo zusammen', '[]', 10);
"#;

    #[test]
    fn an_old_archive_is_migrated_without_losing_anything() {
        let dir = std::env::temp_dir().join(format!("nurvoice-archive-migrate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Connection::open(dir.join("nurvoice.db")).unwrap().execute_batch(OLD_SCHEMA).unwrap();

        let a = Archive::open(&dir).unwrap();
        let v: i64 = a.db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, MIGRATIONS.len() as i64);
        let rows = a.list(10).unwrap();
        assert_eq!(rows.len(), 3);
        let by_id = |id: i64| rows.iter().find(|r| r.id == id).unwrap().clone();
        // data and transcripts as before
        assert_eq!(by_id(1).text.as_deref(), Some("Wir planen den Umzug ins neue Büro am Montag und packen vorher"));
        assert_eq!(by_id(2).kind, Kind::Memo);
        assert_eq!(by_id(2).status, Status::Queued);
        assert_eq!(a.transcripts(1).unwrap().len(), 2);
        // titles from the first words of the latest version; a title already set stays
        assert_eq!(by_id(1).notes.title.as_deref(), Some("Wir planen den Umzug ins neue Büro am…"));
        assert_eq!(by_id(2).notes.title, None, "nothing to name yet");
        assert_eq!(by_id(3).notes.title.as_deref(), Some("Von Hand benannt"));
        assert_eq!(by_id(1).notes.ai_status, None);
        assert_eq!(by_id(1).notes.summary, None);
        // an archive from before the note folder keeps it off unless the config says so
        assert!(!a.vault_default().unwrap());
        assert_eq!(by_id(1).tags, Vec::<String>::new());
        assert_eq!(by_id(1).user_notes, None);

        // the new columns work, and a second open migrates nothing again
        let s = Summary { overview: "Umzug.".into(), action_items: vec!["Kisten packen".into()], open_questions: vec![] };
        a.set_ai_notes(1, 2, "Umzug ins neue Büro", Some(&s)).unwrap();
        drop(a);
        let a = Archive::open(&dir).unwrap();
        let r = a.list(10).unwrap().into_iter().find(|r| r.id == 1).unwrap();
        assert_eq!(r.notes, Notes { title: Some("Umzug ins neue Büro".into()), summary: Some(s), ai_status: Some(AiStatus::Done), ai_error: None });
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn notes_follow_the_transcript_version() {
        let dir = std::env::temp_dir().join(format!("nurvoice-archive-notes-{}", std::process::id()));
        let a = Archive::open(&dir).unwrap();
        let id = a.add_recording(Kind::Memo, 1, &[(Source::Mic { target: None }, vec![0.0; 1600])]).unwrap();
        let t = Transcript { text: "x".into(), segments: vec![], elapsed: Duration::from_millis(1) };
        let t1 = a.add_transcript(id, "turbo", &AsrParams::default(), &t, "Morgen kommt der Release raus").unwrap();
        assert_eq!(a.latest_transcript(id).unwrap(), Some((t1, "Morgen kommt der Release raus".into())));
        assert_eq!(a.kind(id).unwrap(), Kind::Memo);
        assert_eq!(a.list(1).unwrap()[0].notes.title.as_deref(), Some("Morgen kommt der Release raus"));

        a.set_ai_status(id, AiStatus::Queued).unwrap();
        assert_eq!(a.ai_queued().unwrap(), [id]);
        a.set_ai_failed(id, Some(t1), "keine Verbindung").unwrap();
        let r = &a.list(1).unwrap()[0];
        assert_eq!(r.notes.ai_status, Some(AiStatus::Failed));
        assert_eq!(r.notes.ai_error.as_deref(), Some("keine Verbindung"));
        assert_eq!(r.notes.title.as_deref(), Some("Morgen kommt der Release raus"), "the fallback title stays");
        assert_eq!(r.text.as_deref(), Some("Morgen kommt der Release raus"), "the transcript stays");
        assert!(a.ai_queued().unwrap().is_empty());

        a.set_ai_notes(id, t1, "Release morgen", None).unwrap();
        let t2 = a.add_transcript(id, "turbo", &AsrParams::default(), &t, "Übermorgen kommt der Release").unwrap();
        let versions = a.transcripts(id).unwrap();
        assert_eq!(versions[0].notes.title.as_deref(), Some("Release morgen"), "notes sit on the version they came from");
        assert_eq!(versions[0].notes.ai_status, Some(AiStatus::Done));
        assert_eq!(versions[1].id, t2);
        assert_eq!(versions[1].notes, Notes::default());
        // the AI title stays until the AI runs on the new version
        assert_eq!(a.list(1).unwrap()[0].notes.title.as_deref(), Some("Release morgen"));

        // a crash while running leaves the job queued for the next start
        a.set_ai_status(id, AiStatus::Running).unwrap();
        drop(a);
        assert_eq!(Archive::open(&dir).unwrap().ai_queued().unwrap(), [id]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn speakers_of_a_gespraech_are_renamed_everywhere() {
        use nurvoice_base::meeting::{self as mtg, Side, Voice};
        let dir = std::env::temp_dir().join(format!("nurvoice-archive-speakers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = Archive::open(&dir).unwrap();
        let mic = Source::Mic { target: None };
        let id = a.add_recording(Kind::Meeting, 1, &[(mic.clone(), vec![0.0; 1600]), (mic, vec![0.0; 1600])]).unwrap();
        let mut info = MeetingInfo {
            others: vec!["Team".into()],
            voices: vec![Voice { talk_ms: 3000, ..Default::default() }, Voice { talk_ms: 1000, ..Default::default() }],
            ..Default::default()
        };
        a.set_meeting(id, &info).unwrap();
        let seg = |start_ms, side, voice, text: &str| SpeakerSegment { start_ms, end_ms: start_ms + 900, side, speaker: String::new(), text: text.into(), voice };
        let mut segs = vec![seg(0, Side::Me, None, "Hallo."), seg(1000, Side::Other, Some(0), "Hi."), seg(2000, Side::Other, Some(1), "Servus.")];
        mtg::relabel(&mut segs, &info, Some("de"));
        let text = mtg::render(&segs);
        let turns = vec![Segment { speaker: Some(2), ..Segment::new(1000, 1900, "") }];
        let v = Version {
            raw_text: "",
            text: &text,
            segments: serde_json::to_string(&segs).unwrap(),
            elapsed_ms: 1,
            words: "Hallo. Hi. Servus.",
            speakers: Some(serde_json::to_string(&turns).unwrap()),
        };
        let t1 = a.add_version(id, "turbo", &AsrParams::default(), &v).unwrap();
        assert_eq!(a.speaker_turns(id).unwrap(), Some(turns), "kept for the next version");
        a.add_manual_transcript(id, "[00:01] Sprecher 1: Hi, von Hand.\n\n[00:02] Sprecher 2: Servus.").unwrap();
        let summary = Summary { overview: "Sprecher 1 und Sprecher 2 planen.".into(), action_items: vec!["Sprecher 2 schickt die Zahlen.".into()], open_questions: vec![] };
        a.set_ai_notes(id, t1, "Plan mit Sprecher 1", Some(&summary)).unwrap();

        info.voices[0].name = Some("Anna".into());
        info.voices[1].name = Some("Ben".into());
        info.me = Some("Alex".into());
        let renamed = a.rename_speakers(id, &info, Some("de")).unwrap();
        assert_eq!(renamed.len(), 2, "{renamed:?}: the default word for the user is not replaced in texts");
        let versions = a.transcripts(id).unwrap();
        assert_eq!(versions[0].text, "[00:00] Alex: Hallo.\n\n[00:01] Anna: Hi.\n\n[00:02] Ben: Servus.");
        assert_eq!(versions[0].segments[1]["speaker"], "Anna");
        assert_eq!(versions[0].speakers[0]["speaker"], 2);
        assert_eq!(versions[1].text, "[00:01] Anna: Hi, von Hand.\n\n[00:02] Ben: Servus.", "the hand-edited version: only its heads");
        let row = a.row(id, false).unwrap().unwrap();
        assert_eq!(row.notes.title.as_deref(), Some("Plan mit Anna"));
        let s = row.notes.summary.unwrap();
        assert_eq!((s.overview.as_str(), s.action_items[0].as_str()), ("Anna und Ben planen.", "Ben schickt die Zahlen."));
        assert_eq!(row.meeting.unwrap(), info);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn list_rows_keep_their_old_fields() {
        let dir = std::env::temp_dir().join(format!("nurvoice-archive-json-{}", std::process::id()));
        let a = Archive::open(&dir).unwrap();
        a.add_recording(Kind::Snippet, 1, &[(Source::Mic { target: None }, vec![0.0; 1600])]).unwrap();
        let v = serde_json::to_value(a.list(1).unwrap()).unwrap();
        let keys: Vec<&str> = v[0].as_object().unwrap().keys().map(String::as_str).collect();
        for k in ["id", "kind", "project_id", "created_at", "duration_ms", "status", "text", "title", "summary", "ai_status", "ai_error", "tags", "user_notes"] {
            assert!(keys.contains(&k), "{k} missing in {keys:?}");
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn brief_pages_search_and_the_watch() {
        let dir = std::env::temp_dir().join(format!("nurvoice-archive-pages-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let seen: Arc<std::sync::Mutex<Vec<(i64, String, bool)>>> = Default::default();
        let s2 = seen.clone();
        let watch: Watch = Arc::new(move |r: &RecordingRow, t: bool| {
            assert!(r.text.is_none(), "the watch gets brief rows");
            s2.lock().unwrap().push((r.id, format!("{:?}", r.status), t));
        });
        let a = Archive::open(&dir).unwrap().watched(Some(watch));
        let mic = || vec![(Source::Mic { target: None }, vec![0.0f32; 160])];
        let ids: Vec<i64> = (0..5).map(|_| a.add_recording(Kind::Snippet, 1, &mic()).unwrap()).collect();
        let long = format!("Ärger mit dem Release {}", "wort ".repeat(100));
        let t = Transcript { text: long.clone(), segments: vec![], elapsed: std::time::Duration::from_millis(5) };
        a.add_transcript(ids[1], "turbo", &AsrParams::default(), &t, &long).unwrap();
        a.set_status(ids[2], Status::Transcribing).unwrap();
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 7, "{seen:?}");
            assert_eq!(seen[5], (ids[1], "Done".into(), true), "a transcript says so");
            assert_eq!(seen[6], (ids[2], "Transcribing".into(), false));
        }
        // brief rows: the start of the text, the id of the version shown
        let rows = a.list_page(&Page { limit: 10, brief: true, ..Default::default() }).unwrap();
        let r1 = rows.iter().find(|r| r.id == ids[1]).unwrap();
        assert_eq!(r1.text, None);
        assert_eq!(r1.preview.as_deref().map(|p| p.chars().count()), Some(PREVIEW_CHARS));
        assert!(long.starts_with(r1.preview.as_deref().unwrap()));
        assert!(r1.shown_transcript.is_some());
        assert_eq!(rows.iter().find(|r| r.id == ids[0]).unwrap().preview, None, "no transcript, no preview");
        let v = serde_json::to_value(r1).unwrap();
        assert!(v.get("preview").is_some() && v["text"].is_null());
        // whole rows keep the text and leave the preview out
        let whole = serde_json::to_value(a.list(1).unwrap()).unwrap();
        assert!(whole[0].get("preview").is_none());
        // pages: newest first, each after the last row of the one before
        let p1 = a.list_page(&Page { limit: 2, brief: true, ..Default::default() }).unwrap();
        assert_eq!(p1.iter().map(|r| r.id).collect::<Vec<_>>(), [ids[4], ids[3]]);
        let last = p1.last().unwrap();
        let p2 = a.list_page(&Page { limit: 2, brief: true, before: Some((last.created_at, last.id)), ..Default::default() }).unwrap();
        assert_eq!(p2.iter().map(|r| r.id).collect::<Vec<_>>(), [ids[2], ids[1]]);
        let last = p2.last().unwrap();
        let p3 = a.list_page(&Page { limit: 2, brief: true, before: Some((last.created_at, last.id)), ..Default::default() }).unwrap();
        assert_eq!(p3.iter().map(|r| r.id).collect::<Vec<_>>(), [ids[0]]);
        // a search ignores case beyond ASCII and looks behind the preview
        for q in ["ärger", "ÄRGER", "release"] {
            let hits = a.list_page(&Page { limit: 10, brief: true, query: Some(q.into()), ..Default::default() }).unwrap();
            assert_eq!(hits.iter().map(|r| r.id).collect::<Vec<_>>(), [ids[1]], "{q}");
            assert!(hits[0].text.is_none());
        }
        let tail = format!("{} ende", "wort ".repeat(99));
        a.add_manual_transcript(ids[3], &tail).unwrap();
        let hits = a.list_page(&Page { limit: 10, brief: true, query: Some("ende".into()), ..Default::default() }).unwrap();
        assert_eq!(hits.iter().map(|r| r.id).collect::<Vec<_>>(), [ids[3]], "found in the text behind the preview");
        assert_eq!(a.row(ids[3], false).unwrap().unwrap().text.as_deref(), Some(tail.as_str()));
        assert!(a.row(999, true).unwrap().is_none());
        std::fs::remove_dir_all(dir).ok();
    }
}
