//! The archive as a replica of the user's collection (protocol v1,
//! nurvoice-sync).
//!
//! The archive tables stay what list, detail, note folder and worker read.
//! Beside them nurvoice-sync keeps its op log, clock and blob table in the
//! same file (`sync_*`). Every local change of a synced field writes its row
//! and records the op while holding the replica's lock
//! (`Archive::synced_write`), so the log and the rows never disagree about
//! the order. Ops from other devices go the other way: the merged state of
//! each recording they touched is written into the rows
//! (`Archive::apply_remote`), without making ops of its own.
//!
//! What syncs: recordings, their tracks (audio as blobs by SHA-256),
//! transcript versions, AI summaries, title, notes, tags, project, the
//! shown version, trash and purge. What does not: the queue and status,
//! which audio this device keeps (`delete_audio` evicts, it does not
//! delete), the note folder's own bookkeeping.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use anyhow::{Context, Result};
use bytes::Bytes;
use nurvoice_base::ai::fallback_title;
use nurvoice_base::audio::Source;
use nurvoice_node::{BlobStat, BlobStore, BoxFuture, SyncCaller, SyncStore};
use nurvoice_proto::api::{ApiError, ErrorCode};
use nurvoice_proto::sync::{
    BlobHash, BlobHasher, BlobRef, Field, OpBody, RecordingKind, SyncRequest, SyncResponse, TimedText, TrackRole, Uid,
    VersionVector,
};
use nurvoice_sync::{BlobState, RecordingState, Replica, SqliteStore};
use rusqlite::{Connection, OptionalExtension, params};

use crate::archive::{Archive, Kind};
use crate::config::ShareMode;
use nurvoice_base::ipc::ShareMark;

pub type Rep = Replica<SqliteStore>;
pub type SharedReplica = Arc<ReplicaCell>;

/// The replica of one archive file and who wants to hear of local changes.
pub struct ReplicaCell {
    rep: Mutex<Rep>,
    pub(crate) on_purge: Mutex<Option<nurvoice_node::RecordingForgetter>>,
    /// Called after a local change went into the op log (not for ops from
    /// other devices): the peer sync's nudge.
    on_local: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Counts what went into the op log, from here or from others: what a
    /// device that waits here for ops wakes on.
    arrived: tokio::sync::watch::Sender<u64>,
    /// What a new recording of this device does about leaving it; unknown
    /// until the daemon or node applies its setting, and a recording made
    /// while it is unknown stays on this device.
    share: Mutex<Option<ShareMode>>,
    /// The device that made each recording a list showed. It never changes,
    /// and finding it reads the recording's ops.
    origins: Mutex<HashMap<Uid, nurvoice_proto::sync::DeviceId>>,
}

impl ReplicaCell {
    pub(crate) fn purged(&self, uid: Uid) {
        let forget = self.on_purge.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(forget) = forget {
            forget(uid);
        }
    }

    fn arrived(&self) {
        self.arrived.send_modify(|n| *n += 1);
    }

    pub(crate) fn local_change(&self) {
        self.arrived();
        let f = self.on_local.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(f) = f {
            f();
        }
    }
}

/// Archive meta: the `node.share` of the configuration that this device's
/// own sharing rule has taken over ([`crate::node::NodeHost`]).
pub(crate) const SHARE_APPLIED: &str = "share_applied";

/// Archive meta: a copy of this device's entry with its rules. An older
/// version that ran in between keeps the list, but not the rules in it.
pub(crate) const OWN_RULES: &str = "own_rules";

/// The value of [`SHARE_APPLIED`].
pub(crate) fn share_word(mode: ShareMode) -> &'static str {
    match mode {
        ShareMode::Blacklist => "blacklist",
        ShareMode::Whitelist => "whitelist",
    }
}

/// Media type of the archive's own tracks.
pub const OPUS_MIME: &str = "audio/ogg; codecs=opus";

/// Model name of the iPhone's preview transcript; a recording that has
/// only that one is still transcribed here.
pub const PREVIEW_MODEL: &str = "ios-speech";

/// Model name of the AI summaries this archive writes.
pub const SUMMARY_MODEL: &str = "ai";

/// Where synced audio from other devices lands, relative to the archive.
const BLOB_DIR: &str = "audio/blobs";
/// Uploads in progress.
const INCOMING_DIR: &str = "audio/incoming";

/// Ops per sync round in each direction.
const ROUND_OPS: usize = 500;

static REPLICAS: Mutex<Vec<(PathBuf, Weak<ReplicaCell>)>> = Mutex::new(Vec::new());

/// The replica on the database at `db_path`: one per file in this process,
/// so every `Archive` of the file stamps with the same clock and counts
/// the same sequence.
pub(crate) fn replica_for(db_path: &Path) -> Result<SharedReplica> {
    let key = db_path.canonicalize().unwrap_or_else(|_| db_path.to_path_buf());
    let mut reg = REPLICAS.lock().unwrap_or_else(|p| p.into_inner());
    reg.retain(|(_, w)| w.strong_count() > 0);
    if let Some(r) = reg.iter().find(|(p, _)| *p == key).and_then(|(_, w)| w.upgrade()) {
        return Ok(r);
    }
    // the archive rows are a view of the merged states: changes from peers
    // stay marked until they are in the rows
    let store = SqliteStore::open(&key).context("sync tables")?.tracking_projection();
    let r = Arc::new(ReplicaCell { rep: Mutex::new(Replica::open(store).context("sync replica")?), on_local: Mutex::new(None), arrived: tokio::sync::watch::Sender::new(0), on_purge: Mutex::new(None), share: Mutex::new(None), origins: Mutex::default() });
    reg.push((key, Arc::downgrade(&r)));
    Ok(r)
}

pub(crate) fn lock(r: &SharedReplica) -> std::sync::MutexGuard<'_, Rep> {
    r.rep.lock().unwrap_or_else(|p| p.into_inner())
}

pub fn new_uid() -> Uid {
    Uid::new()
}

pub use nurvoice_sync::job_uid;

/// A UUIDv7 whose time is `unix_secs` (a row from before sync keeps its
/// place in time order).
pub fn uid_at(unix_secs: i64) -> Uid {
    let mut b = *Uid::new().as_bytes();
    let ms = (unix_secs.max(0) as u64).saturating_mul(1000);
    b[..6].copy_from_slice(&ms.to_be_bytes()[2..]);
    Uid::from_bytes(b)
}

/// Migration 7: a uid for every row, then the indexes that need them.
pub(crate) fn backfill_uids(db: &Connection) -> Result<()> {
    let queries = [
        ("projects", "SELECT id, created_at FROM projects WHERE uid IS NULL"),
        ("recordings", "SELECT id, created_at FROM recordings WHERE uid IS NULL"),
        ("transcripts", "SELECT id, created_at FROM transcripts WHERE uid IS NULL"),
        ("tracks", "SELECT t.id, r.created_at FROM tracks t JOIN recordings r ON r.id = t.recording_id WHERE t.uid IS NULL"),
    ];
    for (table, sql) in queries {
        let rows: Vec<(i64, i64)> =
            db.prepare(sql)?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        let mut st = db.prepare(&format!("UPDATE {table} SET uid = ?2 WHERE id = ?1"))?;
        for (id, at) in rows {
            st.execute(params![id, uid_at(at).to_string()])?;
        }
    }
    db.execute_batch(
        "CREATE UNIQUE INDEX projects_uid ON projects(uid);
         CREATE UNIQUE INDEX recordings_uid ON recordings(uid);
         CREATE UNIQUE INDEX transcripts_uid ON transcripts(uid);
         CREATE UNIQUE INDEX tracks_uid ON tracks(uid);
         CREATE INDEX tracks_blob ON tracks(blob);
         CREATE INDEX recordings_synced ON recordings(synced);",
    )?;
    Ok(())
}

pub fn kind_to_proto(k: Kind) -> RecordingKind {
    match k {
        Kind::Snippet => RecordingKind::Memo,
        Kind::Memo => RecordingKind::Note,
        Kind::Meeting => RecordingKind::Meeting,
    }
}

pub fn kind_from_proto(k: RecordingKind) -> Kind {
    match k {
        RecordingKind::Memo => Kind::Snippet,
        RecordingKind::Note => Kind::Memo,
        RecordingKind::Meeting => Kind::Meeting,
    }
}

pub fn role_of(s: &Source) -> TrackRole {
    match s {
        Source::Mic { .. } => TrackRole::Mic,
        Source::Desktop { .. } | Source::App { .. } => TrackRole::System,
        Source::Phone { .. } => TrackRole::Phone,
    }
}

fn label_of(s: &Source) -> Option<String> {
    match s {
        Source::Mic { target } => target.clone(),
        Source::Desktop { sink } => sink.clone(),
        Source::App { app } => Some(app.clone()),
        Source::Phone { device } => device.clone(),
    }
}

/// The local source of a synced track.
pub fn source_of(role: TrackRole, label: Option<&str>) -> Source {
    match role {
        TrackRole::System => Source::Desktop { sink: None },
        TrackRole::Phone => Source::Phone { device: label.map(str::to_string) },
        TrackRole::Mic | TrackRole::Mixed | TrackRole::Imported => Source::Mic { target: None },
    }
}

/// A track about to be inserted: its file is in the archive already.
pub(crate) struct NewTrack {
    pub uid: Uid,
    pub source: Source,
    /// Relative to the archive.
    pub path: String,
    pub blob: BlobRef,
}

impl NewTrack {
    pub(crate) fn of_file(root: &Path, source: &Source, path: &str) -> Result<Self> {
        let (hash, size) = hash_file(&root.join(path))?;
        Ok(Self {
            uid: new_uid(),
            source: source.clone(),
            path: path.to_string(),
            blob: BlobRef { hash, size, mime: OPUS_MIME.into() },
        })
    }
}

pub(crate) fn hash_file(path: &Path) -> Result<(BlobHash, u64)> {
    let mut f = std::fs::File::open(path).with_context(|| format!("hashing {}", path.display()))?;
    let mut h = BlobHasher::default();
    let mut buf = vec![0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        size += n as u64;
    }
    Ok((h.finish(), size))
}

// ---------------------------------------------------------------- local ops

/// Notes that the ops of a local change to `uid` (what `aspects` names)
/// still have to go into the sync log.
pub(crate) fn mark_outbox(db: &Connection, uid: Uid, aspects: u32) -> Result<()> {
    db.execute(
        "INSERT INTO op_outbox (uid, aspects) VALUES (?1, ?2)
         ON CONFLICT(uid) DO UPDATE SET aspects = aspects | excluded.aspects",
        params![uid.to_string(), aspects],
    )?;
    Ok(())
}

/// The uid of a recording whose changes go into the op log; None for one
/// from before sync that is not exported yet (or no such row).
pub(crate) fn synced_uid(db: &Connection, id: i64) -> Result<Option<Uid>> {
    let row: Option<(Option<String>, i64)> =
        db.query_row("SELECT uid, synced FROM recordings WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    Ok(match row {
        Some((Some(u), 1)) => Some(Uid::parse(&u).map_err(|e| anyhow::anyhow!("recording {id}: uid {u}: {e}"))?),
        _ => None,
    })
}

/// What a local change touched, for catching up its ops when recording
/// them failed (`op_outbox.aspects`, bits).
pub(crate) mod aspect {
    pub const CREATED: u32 = 1;
    pub const TRACKS: u32 = 1 << 1;
    pub const TRANSCRIPTS: u32 = 1 << 2;
    pub const TITLE: u32 = 1 << 3;
    pub const NOTES: u32 = 1 << 4;
    pub const TAGS: u32 = 1 << 5;
    pub const SHOWN: u32 = 1 << 6;
    pub const TRASH: u32 = 1 << 7;
    pub const SUMMARY: u32 = 1 << 8;
    pub const SPEAKERS: u32 = 1 << 9;
}

#[cfg(test)]
thread_local! {
    /// Tests: recording the next ops fails, as a full disk or a locked
    /// database would make it.
    pub(crate) static FAIL_OPS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn ops_fail_in_test() -> Result<()> {
    #[cfg(test)]
    anyhow::ensure!(!FAIL_OPS.with(|f| f.get()), "ops fail (test)");
    Ok(())
}

impl Archive {
    /// Runs `write` on the rows of recording `id`, then records its ops,
    /// both under the replica's lock. The rows and an outbox entry naming
    /// `aspects` are one transaction; the entry goes once the ops are in
    /// the log. An op that fails is logged and caught up from the rows
    /// later (`flush_outbox`): at the next local change, before every sync
    /// round and when the archive opens.
    pub(crate) fn synced_write<T>(
        &self,
        id: i64,
        aspects: u32,
        write: impl FnOnce(&Self) -> Result<T>,
        ops: impl FnOnce(&mut Rep, Uid, u64, &T) -> Result<()>,
    ) -> Result<T> {
        let mut rep = lock(&self.replica);
        self.flush_outbox(&mut rep);
        // read before the write: a delete takes the row
        let uid = synced_uid(&self.db, id)?;
        let t = self.write_with_outbox(uid, aspects, write)?;
        if let Some(uid) = uid
            && self.record_ops(&mut rep, uid, |rep, now| ops(rep, uid, now, &t))
        {
            drop(rep);
            self.replica.local_change();
        }
        Ok(t)
    }

    /// `write` and, for a synced recording, its outbox entry in one
    /// transaction of the archive (the replica's own connection may write
    /// only after it is committed).
    fn write_with_outbox<T>(&self, uid: Option<Uid>, aspects: u32, write: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        let tx = self.db.unchecked_transaction()?;
        let t = write(self)?;
        if let Some(uid) = uid {
            mark_outbox(&tx, uid, aspects)?;
        }
        tx.commit()?;
        Ok(t)
    }

    /// Records the ops of a local change whose rows are written; true if
    /// they are in the log. Its outbox entry goes then; on failure it stays.
    pub(crate) fn record_ops(&self, rep: &mut Rep, uid: Uid, ops: impl FnOnce(&mut Rep, u64) -> Result<()>) -> bool {
        match ops_fail_in_test().and_then(|_| ops(rep, nurvoice_sync::now_ms())) {
            Ok(()) => {
                if let Err(e) = self.db.execute("DELETE FROM op_outbox WHERE uid = ?1", [uid.to_string()]) {
                    // harmless: catching up finds nothing missing
                    log::warn!("sync outbox entry of {uid}: {e}");
                }
                true
            }
            Err(e) => {
                log::error!("sync log of recording {uid}: {e:#}; caught up later from the archive");
                false
            }
        }
    }

    /// Catches up the ops of local changes whose recording failed (see
    /// `synced_write`). Entries that fail again stay.
    pub(crate) fn flush_outbox(&self, rep: &mut Rep) {
        let entries = self
            .db
            .prepare_cached("SELECT uid, aspects FROM op_outbox")
            .and_then(|mut st| st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>());
        let entries = match entries {
            Ok(e) => e,
            Err(e) => return log::warn!("sync outbox: {e}"),
        };
        let mut caught = false;
        for (uid, aspects) in entries {
            let Ok(u) = Uid::parse(&uid) else {
                let _ = self.db.execute("DELETE FROM op_outbox WHERE uid = ?1", [&uid]);
                continue;
            };
            match ops_fail_in_test().and_then(|_| self.catch_up(rep, u, aspects)) {
                Ok(()) => {
                    caught = true;
                    log::info!("sync: ops of recording {u} caught up from the archive");
                    if let Err(e) = self.db.execute("DELETE FROM op_outbox WHERE uid = ?1", [&uid]) {
                        log::warn!("sync outbox entry of {u}: {e}");
                    }
                }
                Err(e) => log::warn!("sync: ops of recording {u} still not in the log: {e:#}"),
            }
        }
        if caught {
            self.replica.local_change();
        }
    }

    /// Local changes whose ops wait in the outbox.
    pub(crate) fn outbox_len(&self) -> u64 {
        self.db.query_row("SELECT count(*) FROM op_outbox", [], |r| r.get::<_, i64>(0)).map(|n| n as u64).unwrap_or(0)
    }

    fn in_outbox(&self, uid: Uid) -> Result<bool> {
        Ok(self.db.query_row("SELECT 1 FROM op_outbox WHERE uid = ?1", [uid.to_string()], |_| Ok(())).optional()?.is_some())
    }

    /// The ops that make the merged state of `uid` show what its rows show
    /// in `aspects` (only what is missing or differs; a value another
    /// device set meanwhile is replaced, as the local edit would have).
    fn catch_up(&self, rep: &mut Rep, uid: Uid, aspects: u32) -> Result<()> {
        use aspect::*;
        let Some(id) = self.id_of(uid)? else { return Ok(()) };
        let now = nurvoice_sync::now_ms();
        let has = |a: u32| aspects & a != 0;
        if has(CREATED) && rep.recording(uid)?.is_none_or(|s| s.created.is_none()) {
            let (created, duration): (i64, i64) =
                self.db.query_row("SELECT created_at, duration_ms FROM recordings WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            op_created(rep, uid, self.kind(id)?, created, duration, now)?;
        }
        let state = rep.recording(uid)?.unwrap_or_default();
        if state.is_purged() {
            // purged on another device meanwhile: the projection removes the rows
            return Ok(());
        }
        if has(TRACKS) {
            let rows: Vec<(String, String, String)> = self
                .db
                .prepare("SELECT uid, source, path FROM tracks WHERE recording_id = ?1 AND uid IS NOT NULL ORDER BY id")?
                .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?;
            for (tuid, source, path) in rows {
                let tuid = Uid::parse(&tuid).map_err(|e| anyhow::anyhow!("track uid {tuid}: {e}"))?;
                if state.tracks.contains_key(&tuid) {
                    continue;
                }
                let source: Source = serde_json::from_str(&source).unwrap_or(Source::Mic { target: None });
                let mut t = match NewTrack::of_file(self.root(), &source, &path) {
                    Ok(t) => t,
                    Err(e) => {
                        log::warn!("sync: track {tuid} of recording {uid} left out: {e:#}");
                        continue;
                    }
                };
                t.uid = tuid;
                op_track(rep, uid, &t, now)?;
            }
        }
        if has(TRANSCRIPTS) {
            let rows: Vec<(i64, String)> = self
                .db
                .prepare("SELECT id, uid FROM transcripts WHERE recording_id = ?1 AND uid IS NOT NULL ORDER BY id")?
                .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            for (tid, tuid) in rows {
                if Uid::parse(&tuid).is_ok_and(|u| !state.transcripts.contains_key(&u)) {
                    op_transcript(&self.db, rep, uid, tid, now)?;
                }
            }
        }
        type Row = (Option<String>, Option<String>, Option<String>, Option<i64>, bool);
        let (title, notes, tags, shown, trashed): Row = self.db.query_row(
            "SELECT user_title, user_notes, tags, shown_transcript_id, trashed FROM recordings WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        if has(SUMMARY) {
            type SummaryRow = (Option<String>, String, Option<String>, Option<String>, Option<i64>);
            let row: Option<SummaryRow> = self
                .db
                .query_row(
                    "SELECT summary_uid, summary, action_items, open_questions, ai_transcript_id FROM recordings
                     WHERE id = ?1 AND summary IS NOT NULL",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;
            if let Some((Some(suid), overview, actions, questions, Some(tid))) = row
                && let Ok(suid) = Uid::parse(&suid)
                && !state.summaries.contains_key(&suid)
            {
                let list = |s: Option<String>| s.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
                let s = nurvoice_base::ai::Summary { overview, action_items: list(actions), open_questions: list(questions) };
                op_summary(&self.db, rep, uid, suid, tid, &s, now)?;
            }
        }
        if has(TITLE) && state.title() != title.as_deref() {
            op_field(rep, uid, Field::UserTitle, title, now)?;
        }
        if has(NOTES) && state.notes() != notes.as_deref() {
            op_field(rep, uid, Field::UserNotes, notes, now)?;
        }
        if has(TAGS) {
            let tags: Vec<String> = tags.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
            // rows that do not show what peers changed yet cannot tell a tag
            // removed here from one added there: then only add
            let base: Option<Vec<String>> =
                rep.unprojected()?.contains(&uid).then(|| state.tags().filter(|t| tags.iter().any(|x| x == t)).map(str::to_string).collect());
            op_tags(rep, uid, &tags, base.as_deref(), now)?;
        }
        if has(SHOWN) {
            let want = match shown {
                Some(t) => transcript_uid(&self.db, t)?.map(|u| u.to_string()),
                None => None,
            };
            if state.field(&Field::ShownTranscript) != want.as_deref() {
                op_field(rep, uid, Field::ShownTranscript, want, now)?;
            }
        }
        if has(TRASH) {
            if trashed && !state.is_deleted() {
                rep.delete(uid, now)?;
            } else if !trashed && state.is_deleted() {
                rep.restore(uid, now)?;
            }
        }
        if has(SPEAKERS)
            && let Some(info) = self.meeting(id)?
        {
            for (i, v) in info.voices.iter().enumerate() {
                let name = v.name.clone().filter(|n| !n.trim().is_empty());
                if state.speaker_name(i as u32) != name.as_deref() {
                    rep.set_field(uid, Field::SpeakerName(i as u32), name, now)?;
                }
            }
        }
        Ok(())
    }

    /// `f` runs after every local change that went into the op log, in
    /// the thread that made it; it should only hand the news on.
    pub fn on_local_change(&self, f: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.replica.on_local.lock().unwrap_or_else(|p| p.into_inner()) = f;
    }

    /// `synced_write` for a recording that `write` creates under `uid`.
    ///
    /// `local` (whether the recording stays on this device) is applied with
    /// the replica locked, in the same hold as the insert and the first op:
    /// nothing else can reset it between the decision and the op.
    pub(crate) fn synced_insert<T>(
        &self,
        uid: Uid,
        local: bool,
        write: impl FnOnce(&Self) -> Result<T>,
        ops: impl FnOnce(&mut Rep, u64, &T) -> Result<()>,
    ) -> Result<T> {
        let mut rep = lock(&self.replica);
        rep.keep_local(uid, local);
        self.flush_outbox(&mut rep);
        let t = self.write_with_outbox(Some(uid), aspect::CREATED, write)?;
        if self.record_ops(&mut rep, uid, |rep, now| ops(rep, now, &t)) {
            drop(rep);
            self.replica.local_change();
        }
        Ok(t)
    }

    /// This device's id in the swarm.
    pub fn device(&self) -> nurvoice_proto::sync::DeviceId {
        lock(&self.replica).device()
    }

    pub fn version_vector(&self) -> Result<VersionVector> {
        Ok(lock(&self.replica).version_vector()?)
    }

    /// Where each track starts against the recording (ms), in the order of
    /// `tracks`; 0 for the tracks recorded here.
    pub fn track_offsets(&self, recording_id: i64) -> Result<Vec<i64>> {
        Ok(self
            .db
            .prepare("SELECT offset_ms FROM tracks WHERE recording_id = ?1 ORDER BY id")?
            .query_map([recording_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// The recording with this uid.
    pub fn id_of(&self, uid: Uid) -> Result<Option<i64>> {
        Ok(self.db.query_row("SELECT id FROM recordings WHERE uid = ?1", [uid.to_string()], |r| r.get(0)).optional()?)
    }
}

pub(crate) fn op_created(rep: &mut Rep, uid: Uid, kind: Kind, created_secs: i64, duration_ms: i64, now_ms: u64) -> Result<()> {
    rep.record(
        uid,
        OpBody::RecordingCreated {
            kind: kind_to_proto(kind),
            started_ms: created_secs.max(0) as u64 * 1000,
            duration_ms: duration_ms.max(0) as u64,
            language: None,
            source: None,
        },
        now_ms,
    )?;
    Ok(())
}

pub(crate) fn op_track(rep: &mut Rep, rec: Uid, t: &NewTrack, now_ms: u64) -> Result<()> {
    rep.record(
        rec,
        OpBody::TrackAdded {
            track: t.uid,
            blob: t.blob.clone(),
            role: role_of(&t.source),
            offset_ms: 0,
            label: label_of(&t.source),
        },
        now_ms,
    )?;
    Ok(())
}

pub(crate) fn op_field(rep: &mut Rep, rec: Uid, field: Field, value: Option<String>, now_ms: u64) -> Result<()> {
    rep.set_field(rec, field, value, now_ms)?;
    Ok(())
}

/// Ops for an editor that turned the tag set `base` into `tags`: only its
/// additions and removals, so a tag another device added meanwhile stays.
/// `None`: the editor saw the synced set as it is now.
pub(crate) fn op_tags(rep: &mut Rep, rec: Uid, tags: &[String], base: Option<&[String]>, now_ms: u64) -> Result<()> {
    let have: BTreeSet<String> = rep.recording(rec)?.map(|s| s.tags().map(str::to_string).collect()).unwrap_or_default();
    let base: BTreeSet<String> = match base {
        Some(b) => b.iter().cloned().collect(),
        None => have.clone(),
    };
    let want: BTreeSet<String> = tags.iter().cloned().collect();
    for t in want.difference(&base).filter(|t| !have.contains(*t)) {
        rep.add_tag(rec, t, now_ms)?;
    }
    for t in base.difference(&want) {
        rep.remove_tag(rec, t, now_ms)?;
    }
    Ok(())
}

/// `SpeakerName` ops for the voices of a gespräch whose names differ from
/// `old` (all named ones without it). True if any was written.
pub(crate) fn op_speakers(
    rep: &mut Rep,
    rec: Uid,
    old: Option<&nurvoice_base::meeting::MeetingInfo>,
    new: &nurvoice_base::meeting::MeetingInfo,
    now_ms: u64,
) -> Result<bool> {
    let name = |m: Option<&nurvoice_base::meeting::MeetingInfo>, i: usize| {
        m.and_then(|m| m.voices.get(i)).and_then(|v| v.name.clone()).filter(|n| !n.trim().is_empty())
    };
    let mut any = false;
    for i in 0..new.voices.len() {
        let n = name(Some(new), i);
        if n != name(old, i) {
            rep.set_field(rec, Field::SpeakerName(i as u32), n, now_ms)?;
            any = true;
        }
    }
    Ok(any)
}

pub(crate) fn transcript_uid(db: &Connection, id: i64) -> Result<Option<Uid>> {
    let u: Option<Option<String>> = db.query_row("SELECT uid FROM transcripts WHERE id = ?1", [id], |r| r.get(0)).optional()?;
    Ok(u.flatten().and_then(|u| Uid::parse(&u).ok()))
}

/// Segments as the archive stores them (a schnipsel's ASR segments or a
/// gespräch's speaker segments) as synced timed text.
fn timed_text(segments: &str) -> Vec<TimedText> {
    let list: Vec<serde_json::Value> = serde_json::from_str(segments).unwrap_or_default();
    list.iter()
        .filter_map(|s| {
            let text = s.get("text")?.as_str()?.trim();
            if text.is_empty() {
                return None;
            }
            let ms = |k: &str| s.get(k).and_then(|v| v.as_i64()).unwrap_or(0).max(0) as u64;
            // a gespräch: microphone or other side, and which voice there
            let track = s.get("side").and_then(|v| v.as_str()).map(|side| u32::from(side != "me"));
            let speaker = match track {
                Some(_) => s.get("voice").and_then(|v| v.as_u64()).map(|v| v as u32),
                None => s.get("speaker").and_then(|v| v.as_u64()).map(|v| v as u32),
            };
            Some(TimedText { start_ms: ms("start_ms"), end_ms: ms("end_ms"), text: text.to_string(), speaker, track })
        })
        .collect()
}

/// Timed text as archive segments (`asr_proto::Segment`).
fn segments_json(t: &[TimedText]) -> String {
    let segs: Vec<nurvoice_base::asr_proto::Segment> = t
        .iter()
        .map(|s| nurvoice_base::asr_proto::Segment {
            start_ms: s.start_ms as i64,
            end_ms: s.end_ms as i64,
            text: s.text.clone(),
            speaker: s.speaker,
        })
        .collect();
    serde_json::to_string(&segs).unwrap_or_else(|_| "[]".into())
}

/// The op of transcript version `id` (a row already written).
pub(crate) fn op_transcript(db: &Connection, rep: &mut Rep, rec: Uid, id: i64, now_ms: u64) -> Result<()> {
    let (uid, recording_id, model, params, text, segments, elapsed): (String, i64, String, String, String, String, i64) = db
        .query_row(
            "SELECT uid, recording_id, model, params, text, segments, elapsed_ms FROM transcripts WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )?;
    let tracks: Vec<Uid> = db
        .prepare("SELECT uid FROM tracks WHERE recording_id = ?1 AND uid IS NOT NULL ORDER BY id")?
        .query_map([recording_id], |r| r.get::<_, String>(0))?
        .filter_map(|u| u.ok().and_then(|u| Uid::parse(&u).ok()))
        .collect();
    let language = serde_json::from_str::<serde_json::Value>(&params)
        .ok()
        .and_then(|p| p.get("language").and_then(|l| l.as_str()).map(str::to_string));
    rep.record(
        rec,
        OpBody::TranscriptAdded {
            transcript: Uid::parse(&uid).map_err(|e| anyhow::anyhow!("transcript uid {uid}: {e}"))?,
            model,
            language,
            text,
            segments: timed_text(&segments),
            tracks,
            elapsed_ms: (elapsed > 0).then_some(elapsed as u64),
        },
        now_ms,
    )?;
    Ok(())
}

pub(crate) fn op_summary(
    db: &Connection,
    rep: &mut Rep,
    rec: Uid,
    uid: Uid,
    transcript_id: i64,
    s: &nurvoice_base::ai::Summary,
    now_ms: u64,
) -> Result<()> {
    let Some(transcript) = transcript_uid(db, transcript_id)? else { return Ok(()) };
    rep.record(
        rec,
        OpBody::SummaryAdded {
            summary: uid,
            transcript,
            model: SUMMARY_MODEL.into(),
            text: s.overview.clone(),
            action_items: s.action_items.clone(),
            open_questions: s.open_questions.clone(),
        },
        now_ms,
    )?;
    Ok(())
}


/// The bytes of these blobs left this device with the last tracks that
/// held them. A recording that still names one had its audio deleted
/// here on purpose (evicted); for the others a later op naming them makes
/// them missing again.
pub(crate) fn blobs_gone(rep: &mut Rep, blobs: &[BlobHash]) {
    for b in blobs {
        if !matches!(rep.blob_state(b), Ok(Some(BlobState::Present))) {
            continue;
        }
        let r = match rep.blob_users(b) {
            Ok(users) if !users.is_empty() => rep.blob_evicted(b),
            Ok(_) => rep.blob_lost(b),
            Err(e) => Err(e),
        };
        if let Err(e) = r {
            log::warn!("blob {b} gone: {e}");
        }
    }
}

/// The audio left this device on purpose: not missing, not fetched again.
pub(crate) fn evicted(a: &Archive, blobs: &[BlobHash]) {
    if blobs.is_empty() {
        return;
    }
    let mut rep = lock(&a.replica);
    for b in blobs {
        if let Err(e) = rep.blob_evicted(b) {
            log::warn!("blob {b} evicted: {e}");
        }
    }
}

// ---------------------------------------------------- recordings before sync

impl Archive {
    /// Puts every recording from before sync into the op log (once; the
    /// first sync does it). Answers how many.
    pub fn export_unsynced(&self) -> Result<usize> {
        self.flush_outbox(&mut lock(&self.replica));
        let ids: Vec<i64> = self
            .db
            .prepare("SELECT id FROM recordings WHERE synced = 0 ORDER BY created_at, id")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in &ids {
            self.export_one(*id).with_context(|| format!("recording {id} into the sync log"))?;
        }
        if !ids.is_empty() {
            log::info!("sync: {} recording(s) from before sync are in the log now", ids.len());
        }
        Ok(ids.len())
    }

    fn export_one(&self, id: i64) -> Result<()> {
        let mut rep = lock(&self.replica);
        // rows a test or an old version wrote without a uid
        for (table, col) in [("recordings", "id"), ("transcripts", "recording_id"), ("tracks", "recording_id")] {
            let missing: Vec<i64> = self
                .db
                .prepare(&format!("SELECT id FROM {table} WHERE {col} = ?1 AND uid IS NULL"))?
                .query_map([id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for m in missing {
                self.db.execute(&format!("UPDATE {table} SET uid = ?2 WHERE id = ?1"), params![m, new_uid().to_string()])?;
            }
        }
        // a recording from before sync leaves the device by the mode, unless marked
        let (mark, uid): (Option<String>, Option<String>) =
            self.db.query_row("SELECT share, uid FROM recordings WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let exposed = self.exposed_by_mode(mark_of(mark.as_deref()));
        self.db.execute("UPDATE recordings SET exposed = ?2 WHERE id = ?1", params![id, exposed])?;
        if let Some(u) = uid.and_then(|u| Uid::parse(&u).ok()) {
            rep.keep_local(u, !exposed);
        }
        self.export_rows(&mut rep, id)
    }

    /// The ops that state the rows of recording `id` from scratch, under
    /// the uid it has now.
    fn export_rows(&self, rep: &mut Rep, id: i64) -> Result<()> {
        type Row = (String, String, i64, i64, Option<String>, Option<String>, Option<String>, Option<i64>, String);
        let (uid, kind, created, duration, title, notes, tags, shown, project): Row = self.db.query_row(
            "SELECT r.uid, r.kind, r.created_at, r.duration_ms, r.user_title, r.user_notes, r.tags, r.shown_transcript_id,
                    (SELECT p.name FROM projects p WHERE p.id = r.project_id)
             FROM recordings r WHERE r.id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get::<_, Option<String>>(8)?.unwrap_or_default())),
        )?;
        let rec = Uid::parse(&uid).map_err(|e| anyhow::anyhow!("uid {uid}: {e}"))?;
        let now = nurvoice_sync::now_ms();
        op_created(rep, rec, self.kind(id)?, created, duration, now)?;
        let _ = kind;
        let tracks: Vec<(i64, String, String, String)> = self
            .db
            .prepare("SELECT id, source, path, uid FROM tracks WHERE recording_id = ?1 ORDER BY id")?
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (tid, source, path, tuid) in tracks {
            let file = self.root().join(&path);
            let Ok((hash, size)) = hash_file(&file) else {
                log::warn!("sync: track {tid} of recording {id}: {} is missing, left out", file.display());
                continue;
            };
            self.db.execute("UPDATE tracks SET blob = ?2 WHERE id = ?1", params![tid, hash.to_string()])?;
            let source: Source = serde_json::from_str(&source).unwrap_or(Source::Mic { target: None });
            let t = NewTrack {
                uid: Uid::parse(&tuid).map_err(|e| anyhow::anyhow!("{e}"))?,
                source,
                path,
                blob: BlobRef { hash, size, mime: OPUS_MIME.into() },
            };
            op_track(rep, rec, &t, now)?;
        }
        let versions: Vec<i64> = self
            .db
            .prepare("SELECT id FROM transcripts WHERE recording_id = ?1 ORDER BY id")?
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for v in versions {
            op_transcript(&self.db, rep, rec, v, now)?;
        }
        if title.is_some() {
            op_field(rep, rec, Field::UserTitle, title, now)?;
        }
        if notes.is_some() {
            op_field(rep, rec, Field::UserNotes, notes, now)?;
        }
        let tags: Vec<String> = tags.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        if !tags.is_empty() {
            op_tags(rep, rec, &tags, None, now)?;
        }
        if let Some(t) = shown
            && let Some(u) = transcript_uid(&self.db, t)?
        {
            op_field(rep, rec, Field::ShownTranscript, Some(u.to_string()), now)?;
        }
        if !project.is_empty() && project != "Inbox" {
            op_field(rep, rec, Field::Project, Some(project), now)?;
        }
        if let Some(info) = self.meeting(id)? {
            op_speakers(rep, rec, None, &info, now)?;
        }
        type SummaryRow = (String, Option<String>, Option<String>, Option<i64>);
        let summary: Option<SummaryRow> = self.db.query_row(
            "SELECT summary, action_items, open_questions, ai_transcript_id FROM recordings WHERE id = ?1 AND summary IS NOT NULL",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        ).optional()?;
        if let Some((overview, actions, questions, Some(tid))) = summary {
            let list = |s: Option<String>| s.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
            let s = nurvoice_base::ai::Summary { overview, action_items: list(actions), open_questions: list(questions) };
            let suid = new_uid();
            op_summary(&self.db, rep, rec, suid, tid, &s, now)?;
            self.db.execute("UPDATE recordings SET summary_uid = ?2 WHERE id = ?1", params![id, suid.to_string()])?;
        }
        if self.is_trashed(id)? {
            rep.delete(rec, now)?;
        }
        self.db.execute("UPDATE recordings SET synced = 1 WHERE id = ?1", [id])?;
        Ok(())
    }
}

// ------------------------------------------------------------ what leaves

/// Whether a recording of this device is offered to the others, given the
/// mode and the mark of the recording. An unknown mode offers nothing.
pub(crate) fn exposed_in(mode: Option<ShareMode>, mark: Option<ShareMark>) -> bool {
    mode.is_some_and(|m| wants_exposed(m, mark))
}

/// The same for a known mode.
pub(crate) fn wants_exposed(mode: ShareMode, mark: Option<ShareMark>) -> bool {
    match mode {
        ShareMode::Blacklist => mark != Some(ShareMark::Local),
        ShareMode::Whitelist => mark == Some(ShareMark::Shared),
    }
}

pub(crate) fn mark_of(s: Option<&str>) -> Option<ShareMark> {
    match s {
        Some("local") => Some(ShareMark::Local),
        Some("shared") => Some(ShareMark::Shared),
        _ => None,
    }
}

fn mark_text(m: Option<ShareMark>) -> Option<&'static str> {
    m.map(|m| match m {
        ShareMark::Local => "local",
        ShareMark::Shared => "shared",
    })
}

impl Archive {
    /// What this device does with its new recordings: `Blacklist` offers
    /// all but those marked local, `Whitelist` only those marked shared. It
    /// never changes a recording that exists; the marks do.
    pub fn set_share_mode(&self, mode: ShareMode) {
        self.configure_sharing(Some(mode));
    }

    pub(crate) fn configure_sharing(&self, mode: Option<ShareMode>) {
        *self.replica.share.lock().unwrap_or_else(|p| p.into_inner()) = mode;
    }

    /// The mode now: this device's own rule in the device list once it has
    /// one, so that a block of another device counts from the moment it is
    /// stored. Until then, and while the node has not taken a stricter
    /// setting into the rule yet, the configuration.
    pub(crate) fn share_mode(&self) -> Option<ShareMode> {
        let configured = (*self.replica.share.lock().unwrap_or_else(|p| p.into_inner()))?;
        let shares = match self.own_rule() {
            Ok(None) => return Some(configured),
            Ok(Some(shares)) => shares,
            Err(e) => {
                log::error!("sharing rule: {e:#}; new recordings stay on this device");
                return None;
            }
        };
        let taken_over = configured == ShareMode::Blacklist
            || matches!(self.meta(SHARE_APPLIED), Ok(Some(m)) if m == share_word(configured));
        Some(if shares && taken_over { ShareMode::Blacklist } else { ShareMode::Whitelist })
    }

    /// `share_new` of this device's entry in the stored list.
    fn own_rule(&self) -> Result<Option<bool>> {
        let mut entries = self.db.prepare_cached(
            "SELECT json FROM device_list WHERE id = (SELECT value FROM sync_meta WHERE key = 'device')
             UNION ALL SELECT value FROM meta WHERE key = ?1",
        )?;
        for entry in entries.query_map([OWN_RULES], |r| r.get::<_, String>(0))? {
            let entry: nurvoice_proto::devices::DeviceRecord = serde_json::from_str(&entry?)?;
            if let Some(shares) = entry.shares_new() {
                return Ok(Some(shares));
            }
        }
        Ok(None)
    }

    /// Whether a recording with `mark` leaves this device by the mode; no
    /// mode set yet means it does not.
    pub(crate) fn exposed_by_mode(&self, mark: Option<ShareMark>) -> bool {
        exposed_in(self.share_mode(), mark)
    }

    /// Tells the replica which recordings stay on this device (at open).
    /// It adds to what the replica already keeps: a recording made right now
    /// has no row yet, and must not be forgotten by a second open.
    pub(crate) fn load_local_only(&self) -> Result<()> {
        let uids: Vec<Uid> = self
            .db
            .prepare("SELECT uid FROM recordings WHERE exposed = 0 AND uid IS NOT NULL")?
            .query_map([], |r| r.get::<_, String>(0))?
            .filter_map(|u| u.ok().and_then(|u| Uid::parse(&u).ok()))
            .collect();
        let mut rep = lock(&self.replica);
        for u in uids {
            rep.keep_local(u, true);
        }
        Ok(())
    }

    /// Whether the audio of recording `id` may go to another device (to be
    /// transcribed there). A later, more permissive default cannot release
    /// a recording kept local at creation. Only a live job without a row
    /// takes the current default.
    pub(crate) fn may_place(&self, id: i64) -> bool {
        match self.share_row(id) {
            Ok(Some((mark, exposed))) => exposed && self.exposed_by_mode(mark),
            Ok(None) => self.exposed_by_mode(None),
            Err(_) => false,
        }
    }

    fn share_row(&self, id: i64) -> rusqlite::Result<Option<(Option<ShareMark>, bool)>> {
        self.db.query_row("SELECT share, exposed FROM recordings WHERE id = ?1", [id], |r| {
            let mark = r.get::<_, Option<String>>(0)?;
            Ok((mark_of(mark.as_deref()), r.get(1)?))
        }).optional()
    }

    /// The device whose log has the recording's first op; `None` while the
    /// recording is in no log, which only one of this device can be. Reads
    /// the tables and not the replica: callers may hold its lock.
    fn origin_of(&self, uid: Uid) -> Result<Option<nurvoice_proto::sync::DeviceId>> {
        let mut known = self.replica.origins.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(d) = known.get(&uid) {
            return Ok(Some(*d));
        }
        let origin: Option<Vec<u8>> = self
            .db
            .prepare_cached(
                "SELECT origin FROM sync_ops WHERE recording = ?1 AND json_extract(op, '$.body.op') = 'recording_created'",
            )?
            .query_row([uid.as_bytes()], |r| r.get(0))
            .optional()?;
        let origin = origin.and_then(|o| o.try_into().ok()).map(nurvoice_proto::sync::DeviceId::from_bytes);
        if let Some(d) = origin {
            known.insert(uid, d);
        }
        Ok(origin)
    }

    /// Completes the share of a row: who made the recording, and that only
    /// that device decides about it.
    pub(crate) fn with_origin(&self, row: &mut crate::archive::RecordingRow) -> Result<()> {
        let me: String = self
            .db
            .prepare_cached("SELECT value FROM sync_meta WHERE key = 'device'")?
            .query_row([], |r| r.get(0))?;
        let uid = row.uid.as_deref().and_then(|u| Uid::parse(u).ok());
        let origin = match uid {
            Some(uid) => self.origin_of(uid)?,
            None => None,
        };
        let other = origin.filter(|o| !o.is_local_shadow() && o.to_string() != me);
        let share = &mut row.share;
        share.made_here = other.is_none();
        share.editable = share.made_here;
        share.origin = Some(other.map_or(me, |o| o.to_string()));
        if other.is_some() {
            // it arrived here, so it is shared, whatever mark the row has
            (share.shared, share.override_shared) = (Some(true), None);
            share.origin_name = self
                .db
                .prepare_cached("SELECT json_extract(json, '$.body.name') FROM device_list WHERE id = ?1")?
                .query_row([&share.origin], |r| r.get::<_, Option<String>>(0))
                .optional()?
                .flatten()
                .filter(|n| !n.is_empty());
        }
        Ok(())
    }

    /// Whether the others get recording `id`, as its row in a list says it.
    pub fn sharing(&self, id: i64) -> Result<Option<nurvoice_proto::swarm::RecordingShare>> {
        Ok(self.row(id, true)?.map(|r| r.share))
    }

    /// The mark of recording `id` and whether it is offered to the others now.
    pub fn share_of(&self, id: i64) -> Result<(Option<ShareMark>, bool)> {
        self.share_row(id)?.ok_or_else(|| anyhow::anyhow!("no recording {id}"))
    }

    /// Marks a recording local (kept on this device) or shared (offered),
    /// or back to the mode's default (`None`), also afterwards.
    ///
    /// Either way its content moves to a new uid in the other log
    /// ([`Replica::move_recording`]); keeping it back purges the old one at the
    /// others. Only the device that made a recording can do either.
    pub fn set_share(&self, id: i64, mark: Option<ShareMark>) -> Result<()> {
        let mut rep = lock(&self.replica);
        self.flush_outbox(&mut rep);
        let exposed: bool = self
            .db
            .query_row("SELECT exposed FROM recordings WHERE id = ?1", [id], |r| r.get(0))
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("no recording {id}"))?;
        let want = self.exposed_by_mode(mark);
        let Some(uid) = synced_uid(&self.db, id)?.filter(|_| want != exposed) else {
            // nothing leaves or comes back: a recording not in the log yet
            // is decided at its export, the same way
            self.db.execute("UPDATE recordings SET share = ?2, exposed = ?3 WHERE id = ?1", params![id, mark_text(mark), want])?;
            drop(rep);
            self.changed(id, false);
            return Ok(());
        };
        // the row moves with the ops, in the replica's transaction
        let moved = rep.move_recording(uid, !want, nurvoice_sync::now_ms(), |store, fresh| {
            let db = store.connection();
            db.execute(
                "UPDATE recordings SET share = ?2, exposed = ?3, uid = ?4 WHERE id = ?1",
                params![id, mark_text(mark), want, fresh.to_string()],
            )?;
            db.execute("UPDATE op_outbox SET uid = ?2 WHERE uid = ?1", params![uid.to_string(), fresh.to_string()])?;
            Ok(())
        })?;
        anyhow::ensure!(
            moved.is_some(),
            "recording {id} came from another device; only the device that made it can keep it back"
        );
        drop(rep);
        self.replica.local_change();
        self.changed(id, false);
        Ok(())
    }
}

// --------------------------------------------------------- remote changes

/// What a change from another device did to a local recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// New or changed; `transcript`: a transcript version arrived.
    Updated { transcript: bool },
    /// Purged on another device: gone here too (rows and audio).
    Removed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteChange {
    pub id: i64,
    pub change: Change,
}

/// Called with what ops from other devices changed (vault, queue, events).
pub type OnRemote = Arc<dyn Fn(&[RemoteChange]) + Send + Sync>;

impl Archive {
    /// Writes the merged state of each recording in `uids` into the rows
    /// and reports the changes to the watch. A recording that fails stays
    /// marked in the replica and is tried again by `project_pending`.
    pub fn apply_remote(&self, uids: impl IntoIterator<Item = Uid>) -> Result<Vec<RemoteChange>> {
        let mut out = Vec::new();
        let mut failed = 0usize;
        for uid in uids {
            let mut rep = lock(&self.replica);
            // local ops still to catch up from these rows: the rows would
            // lose that change; the recording stays marked until then
            if self.in_outbox(uid)? {
                continue;
            }
            let state = match rep.recording(uid)? {
                Some(s) => s,
                None => {
                    rep.projected(uid)?;
                    continue;
                }
            };
            let evicted: BTreeSet<BlobHash> = state
                .tracks
                .values()
                .filter(|t| matches!(rep.blob_state(&t.blob.hash), Ok(Some(BlobState::Evicted))))
                .map(|t| t.blob.hash)
                .collect();
            let change = match self.project(&mut rep, uid, &state, &evicted).and_then(|c| {
                if let Some(RemoteChange { id, change: Change::Updated { .. } }) = c {
                    self.project_speakers(id, &state)?;
                }
                Ok(c)
            }) {
                Ok(c) => {
                    rep.projected(uid)?;
                    c
                }
                Err(e) => {
                    log::error!("sync: recording {uid} into the archive: {e:#}");
                    failed += 1;
                    continue;
                }
            };
            drop(rep);
            if let Some(c) = change {
                if let Change::Updated { transcript } = c.change {
                    self.changed(c.id, transcript);
                }
                out.push(c);
            }
        }
        if failed > 0 {
            log::warn!("sync: {failed} recording(s) wait to be projected again");
        }
        Ok(out)
    }

    /// Projects every recording whose merged state changed through peers
    /// and is not in the rows yet (a round that broke off, a crash between
    /// merge and projection, a projection that failed).
    pub fn project_pending(&self) -> Result<Vec<RemoteChange>> {
        let pending = lock(&self.replica).unprojected()?;
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        log::info!("sync: {} recording(s) from earlier rounds into the archive", pending.len());
        self.apply_remote(pending)
    }

    /// Names of a gespräch's voices that another device set: the local
    /// labels follow (transcripts, notes), without ops of their own.
    fn project_speakers(&self, id: i64, state: &RecordingState) -> Result<()> {
        let Some(old) = self.meeting(id)? else { return Ok(()) };
        let mut info = old.clone();
        for (i, v) in info.voices.iter_mut().enumerate() {
            if state.field_hlc(&Field::SpeakerName(i as u32)).is_some() {
                v.name = state.speaker_name(i as u32).map(str::to_string).filter(|n| !n.trim().is_empty());
            }
        }
        if info != old {
            self.relabel_speakers(id, &info, None)?;
        }
        Ok(())
    }

    fn project(&self, rep: &mut Rep, uid: Uid, state: &RecordingState, evicted: &BTreeSet<BlobHash>) -> Result<Option<RemoteChange>> {
        let local: Option<i64> = self.id_of(uid)?;
        if state.is_purged() {
            self.replica.purged(uid);
            let Some(id) = local else { return Ok(None) };
            let files = self.track_files(id)?;
            // as a local delete: the note and its audio in the note folder go too
            let notes = crate::vault::own_files(self, id, true).unwrap_or_else(|e| {
                log::warn!("note folder files of recording {id}: {e:#}");
                Vec::new()
            });
            self.db.execute("DELETE FROM recordings WHERE id = ?1", [id])?;
            for (_, blob) in &files {
                // an upload that broke off: nothing continues it any more
                if let Some(blob) = blob {
                    let _ = std::fs::remove_file(self.root().join(INCOMING_DIR).join(format!("{blob}.part")));
                }
            }
            let lost = self.release_files(files)?;
            blobs_gone(rep, &lost);
            crate::vault::remove(&notes);
            return Ok(Some(RemoteChange { id, change: Change::Removed }));
        }
        let Some(created) = &state.created else { return Ok(None) };
        let tx = self.db.unchecked_transaction()?;
        let id = match local {
            Some(id) => id,
            None => {
                tx.execute(
                    "INSERT INTO recordings (kind, project_id, created_at, duration_ms, status, uid, synced)
                     VALUES (?1, 1, ?2, ?3, 'queued', ?4, 1)",
                    params![
                        kind_from_proto(created.kind).as_str(),
                        (created.started_ms / 1000) as i64,
                        created.duration_ms as i64,
                        uid.to_string()
                    ],
                )?;
                tx.last_insert_rowid()
            }
        };
        let known = |table: &str, u: &Uid| -> rusqlite::Result<bool> {
            tx.query_row(&format!("SELECT 1 FROM {table} WHERE uid = ?1"), [u.to_string()], |_| Ok(())).optional().map(|o| o.is_some())
        };
        let mut new_tracks = false;
        for (tuid, t) in &state.tracks {
            if known("tracks", tuid)? || evicted.contains(&t.blob.hash) {
                continue;
            }
            new_tracks = true;
            let path = format!("{BLOB_DIR}/{}", t.blob.hash);
            let present = self.root().join(&path).is_file();
            let source = source_of(t.role, t.label.as_deref());
            let offset = crate::align::accepted_offset(t.offset_ms, created.duration_ms);
            tx.execute(
                "INSERT INTO tracks (recording_id, source, path, uid, blob, offset_ms, present) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![id, serde_json::to_string(&source)?, path, tuid.to_string(), t.blob.hash.to_string(), offset, present],
            )?;
        }
        let mut versions: Vec<(&Uid, &nurvoice_sync::state::Transcript)> = state.transcripts.iter().collect();
        versions.sort_by_key(|(_, t)| t.hlc);
        let mut transcript = false;
        for (tuid, t) in versions {
            if known("transcripts", tuid)? {
                continue;
            }
            let params_json = serde_json::json!({ "language": t.language }).to_string();
            tx.execute(
                "INSERT INTO transcripts (recording_id, created_at, model, params, raw_text, text, segments, elapsed_ms, uid)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8)",
                params![
                    id,
                    (t.hlc.ms / 1000) as i64,
                    t.model,
                    params_json,
                    t.text,
                    segments_json(&t.segments),
                    t.elapsed_ms.unwrap_or(0) as i64,
                    tuid.to_string()
                ],
            )?;
            transcript = true;
        }
        let conflicts: Vec<&str> = state.notes.conflicts().into_iter().map(|(_, v)| v).collect();
        let tags: Vec<&str> = state.tags().collect();
        let project = match state.project() {
            None => 1,
            Some(name) => match tx.query_row("SELECT id FROM projects WHERE name = ?1", [name], |r| r.get::<_, i64>(0)).optional()? {
                Some(p) => p,
                None => {
                    tx.execute(
                        "INSERT INTO projects (name, created_at, uid) VALUES (?1, ?2, ?3)",
                        params![name, (created.started_ms / 1000) as i64, new_uid().to_string()],
                    )?;
                    tx.last_insert_rowid()
                }
            },
        };
        let shown: Option<i64> = match state.field(&Field::ShownTranscript) {
            Some(u) => tx
                .query_row("SELECT id FROM transcripts WHERE uid = ?1 AND recording_id = ?2", params![u, id], |r| r.get(0))
                .optional()?,
            None => None,
        };
        tx.execute(
            "UPDATE recordings SET user_title = ?2, user_notes = ?3, note_conflicts = ?4, tags = ?5, project_id = ?6,
                    shown_transcript_id = ?7, trashed = ?8, duration_ms = ?9, synced = 1 WHERE id = ?1",
            params![
                id,
                state.title(),
                state.notes(),
                (!conflicts.is_empty()).then(|| serde_json::to_string(&conflicts)).transpose()?,
                (!tags.is_empty()).then(|| serde_json::to_string(&tags)).transpose()?,
                project,
                shown,
                state.is_deleted(),
                created.duration_ms as i64
            ],
        )?;
        if let Some((suid, s)) = state.latest_summary() {
            let had: Option<String> = tx.query_row("SELECT summary_uid FROM recordings WHERE id = ?1", [id], |r| r.get(0))?;
            if had.as_deref() != Some(suid.to_string().as_str()) {
                let tid: Option<i64> = tx
                    .query_row("SELECT id FROM transcripts WHERE uid = ?1", [s.transcript.to_string()], |r| r.get(0))
                    .optional()?;
                tx.execute(
                    "UPDATE recordings SET summary = ?2, action_items = ?3, open_questions = ?4, ai_status = 'done',
                            ai_error = NULL, ai_transcript_id = ?5, summary_uid = ?6 WHERE id = ?1",
                    params![
                        id,
                        s.text,
                        serde_json::to_string(&s.action_items)?,
                        serde_json::to_string(&s.open_questions)?,
                        tid,
                        suid.to_string()
                    ],
                )?;
            }
        }
        // a real transcript of all the audio ends the wait; the iPhone's
        // preview does not, nor one made before more audio came (a second
        // piece after a call, the phone's track beside the PC's microphone)
        let live: Vec<&Uid> =
            state.tracks.iter().filter(|(_, t)| !evicted.contains(&t.blob.hash)).map(|(u, _)| u).collect();
        let finished = state.transcripts.values().any(|t| {
            t.model != PREVIEW_MODEL && (t.tracks.is_empty() || live.iter().all(|u| t.tracks.contains(u)))
        });
        if finished {
            tx.execute("UPDATE recordings SET status = 'done' WHERE id = ?1 AND status IN ('queued', 'failed')", [id])?;
        } else if new_tracks && local.is_some() {
            // transcribed again with all of it, as soon as the audio is here
            tx.execute("UPDATE recordings SET status = 'queued' WHERE id = ?1 AND status IN ('done', 'failed')", [id])?;
        }
        if let Some((_, t)) = state.shown_transcript() {
            let title = fallback_title(&t.text);
            if !title.is_empty() {
                tx.execute("UPDATE recordings SET title = ?2 WHERE id = ?1 AND title IS NULL", params![id, title])?;
            }
        }
        tx.commit()?;
        Ok(Some(RemoteChange { id, change: Change::Updated { transcript } }))
    }

    /// The bytes of `hash` are complete at `audio/blobs/<hash>`: tracks that
    /// waited for them can be played and transcribed. Answers their
    /// recordings.
    pub(crate) fn blob_arrived(&self, hash: &BlobHash) -> Result<Vec<i64>> {
        let mut rep = lock(&self.replica);
        rep.blob_stored(hash)?;
        let path = format!("{BLOB_DIR}/{hash}");
        let ids: Vec<i64> = self
            .db
            .prepare("SELECT DISTINCT recording_id FROM tracks WHERE blob = ?1 AND present = 0")?
            .query_map([hash.to_string()], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        self.db.execute("UPDATE tracks SET present = 1, path = ?2 WHERE blob = ?1 AND present = 0", params![hash.to_string(), path])?;
        drop(rep);
        for id in &ids {
            self.changed(*id, false);
        }
        Ok(ids)
    }

    /// The file holding the complete bytes of `hash`, if this device has it
    /// and a recording that is shared names it.
    pub(crate) fn blob_file(&self, hash: &BlobHash) -> Result<Option<PathBuf>> {
        if !lock(&self.replica).blob_shared(hash)? {
            return Ok(None);
        }
        let synced = self.root().join(BLOB_DIR).join(hash.to_string());
        if synced.is_file() {
            return Ok(Some(synced));
        }
        let p: Option<String> = self
            .db
            .query_row("SELECT path FROM tracks WHERE blob = ?1 AND present = 1 LIMIT 1", [hash.to_string()], |r| r.get(0))
            .optional()?;
        Ok(p.map(|p| self.root().join(p)).filter(|p| p.is_file()))
    }
}

// --------------------------------------------------------- serving a round

fn internal(e: impl std::fmt::Display) -> ApiError {
    log::warn!("sync: {e}");
    ApiError::new(ErrorCode::Internal, "the archive failed")
}

/// One server-side round on the archive: merge, answer, project.
pub fn serve_round(archive: &Archive, req: SyncRequest) -> Result<(SyncResponse, Vec<RemoteChange>)> {
    archive.export_unsynced()?;
    let mut changes = archive.project_pending()?;
    let peer = req.device.to_string();
    let (resp, report) = lock(&archive.replica).handle_sync_report(req, nurvoice_sync::now_ms())?;
    if report.applied > 0 {
        archive.replica.arrived();
    }
    note_round(&peer, &report, archive.outbox_len());
    merge_changes(&mut changes, archive.apply_remote(report.changed)?);
    Ok((resp, changes))
}

// ------------------------------------------------------------- health

/// What the status shows, and the peers whose last round failed.
#[derive(Default)]
struct Health {
    shown: nurvoice_base::ipc::SyncHealth,
    /// peer -> why its last round failed; a good round of another peer
    /// (the phone syncing with this node) does not clear it
    failing: BTreeMap<String, String>,
}

impl Health {
    /// `last_error` names every peer still failing.
    fn show_failing(&mut self) {
        self.shown.last_error = (!self.failing.is_empty())
            .then(|| self.failing.iter().map(|(p, e)| format!("{p}: {e}")).collect::<Vec<_>>().join("; "));
    }

    fn round(&mut self, peer: &str, r: &nurvoice_sync::ApplyReport, outbox: u64, now: i64) {
        let h = &mut self.shown;
        h.last_round = now;
        h.last_peer = Some(peer.to_string());
        h.applied += r.applied;
        h.waiting = r.waiting;
        h.rejected += r.rejected;
        h.unconfirmed_stubs += r.unconfirmed_stubs;
        h.conflicting += r.conflicting;
        h.clock_skewed += r.clock_skewed;
        h.reissued += r.reissued;
        if let Some(old) = r.rotated_from {
            h.rotated_from = Some(old.to_string());
        }
        h.outbox = outbox;
        self.failing.remove(peer);
        self.show_failing();
    }

    fn failure(&mut self, peer: &str, e: &anyhow::Error) {
        self.shown.last_peer = Some(peer.to_string());
        self.failing.insert(peer.to_string(), format!("{e:#}"));
        self.show_failing();
    }
}

static HEALTH: Mutex<Option<Health>> = Mutex::new(None);

/// How sync went since the daemon started (both roles), for the status.
pub fn health() -> Option<Box<nurvoice_base::ipc::SyncHealth>> {
    HEALTH.lock().unwrap_or_else(|p| p.into_inner()).as_ref().map(|h| Box::new(h.shown.clone()))
}

/// Logs what ops from `peer` could not be taken in as they are and counts
/// it for the status.
fn note_round(peer: &str, r: &nurvoice_sync::ApplyReport, outbox: u64) {
    if let Some(old) = r.rotated_from {
        log::warn!(
            "sync with {peer}: it holds more ops of this device's id {old} than this archive (restored from a backup or copied); \
             this device stamps under a new id from now on, its own ops of the old one are compared with the peer's"
        );
    }
    if r.has_trouble() {
        log::warn!(
            "sync with {peer}: {} op(s) applied, {} waiting, {} rejected, {} unconfirmed stub(s), {} conflicting, {} clock skewed, {} reissued",
            r.applied, r.waiting, r.rejected, r.unconfirmed_stubs, r.conflicting, r.clock_skewed, r.reissued
        );
    } else if r.waiting > 0 {
        log::info!("sync with {peer}: {} op(s) applied, {} waiting for earlier ones", r.applied, r.waiting);
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    HEALTH.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_default().round(peer, r, outbox, now);
}

fn note_failure(peer: &str, e: &anyhow::Error) {
    HEALTH.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_default().failure(peer, e);
}

struct Shared {
    archive: Mutex<Archive>,
    /// That of `archive`, which a round may hold for long.
    replica: SharedReplica,
    on_remote: OnRemote,
    /// Bytes announced for uploads in progress (`Upload-Length`).
    lengths: Mutex<HashMap<BlobHash, u64>>,
}

/// `POST /v1/sync` and `/v1/blobs/{hash}` on the archive, for nurvoice-node.
#[derive(Clone)]
pub struct ArchiveSync {
    shared: Arc<Shared>,
}

impl ArchiveSync {
    /// `archive`: a connection of its own (`Archive::reopen`).
    pub fn new(archive: Archive, on_remote: OnRemote) -> Self {
        let replica = archive.replica.clone();
        Self { shared: Arc::new(Shared { archive: Mutex::new(archive), replica, on_remote, lengths: Mutex::new(HashMap::new()) }) }
    }
}

impl Shared {
    fn archive(&self) -> std::sync::MutexGuard<'_, Archive> {
        self.archive.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn part(&self, hash: &BlobHash) -> PathBuf {
        self.archive().root().join(INCOMING_DIR).join(format!("{hash}.part"))
    }

    fn stat(&self, hash: &BlobHash) -> Result<Option<BlobStat>> {
        if let Some(f) = self.archive().blob_file(hash)? {
            let len = std::fs::metadata(&f)?.len();
            return Ok(Some(BlobStat { received: len, length: Some(len) }));
        }
        match std::fs::metadata(self.part(hash)) {
            Ok(m) => Ok(Some(BlobStat {
                received: m.len(),
                length: self.lengths.lock().unwrap_or_else(|p| p.into_inner()).get(hash).copied(),
            })),
            Err(_) => Ok(None),
        }
    }

    fn append(&self, hash: &BlobHash, offset: u64, length: u64, data: &[u8]) -> Result<BlobStat, ApiError> {
        let part = self.part(hash);
        // an upload that outlived its recording (kept back or purged meanwhile)
        if !lock(&self.archive().replica).blob_shared(hash).map_err(internal)? {
            let _ = std::fs::remove_file(&part);
            return Err(ApiError::new(ErrorCode::NotFound, "no recording has this audio"));
        }
        if let Some(dir) = part.parent() {
            std::fs::create_dir_all(dir).map_err(internal)?;
        }
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&part).map_err(internal)?;
        let have = f.metadata().map_err(internal)?.len();
        if have != offset {
            return Err(ApiError::new(ErrorCode::Conflict, format!("upload continues at {have}")));
        }
        f.write_all(data).map_err(internal)?;
        drop(f);
        let received = offset + data.len() as u64;
        self.lengths.lock().unwrap_or_else(|p| p.into_inner()).insert(*hash, length);
        if received < length {
            return Ok(BlobStat { received, length: Some(length) });
        }
        self.lengths.lock().unwrap_or_else(|p| p.into_inner()).remove(hash);
        let (got, _) = hash_file(&part).map_err(internal)?;
        if got != *hash || received != length {
            let _ = std::fs::remove_file(&part);
            return Err(ApiError::new(ErrorCode::Conflict, "content does not match the hash"));
        }
        let ids = {
            let archive = self.archive();
            let to = archive.root().join(BLOB_DIR).join(hash.to_string());
            std::fs::create_dir_all(to.parent().expect("inside the archive")).map_err(internal)?;
            std::fs::rename(&part, &to).map_err(internal)?;
            archive.blob_arrived(hash).map_err(internal)?
        };
        if !ids.is_empty() {
            let changes: Vec<RemoteChange> =
                ids.into_iter().map(|id| RemoteChange { id, change: Change::Updated { transcript: false } }).collect();
            (self.on_remote)(&changes);
        }
        Ok(BlobStat { received, length: Some(length) })
    }

    fn read(&self, hash: &BlobHash, offset: u64, max: usize) -> Result<Bytes, ApiError> {
        let Some(path) = self.archive().blob_file(hash).map_err(internal)? else {
            return Err(ApiError::new(ErrorCode::NotFound, "no such blob"));
        };
        let mut f = std::fs::File::open(path).map_err(internal)?;
        f.seek(SeekFrom::Start(offset)).map_err(internal)?;
        let mut buf = Vec::with_capacity(max);
        f.take(max as u64).read_to_end(&mut buf).map_err(internal)?;
        Ok(Bytes::from(buf))
    }
}

impl SyncStore for ArchiveSync {
    fn sync<'a>(&'a self, from: &'a SyncCaller, mut req: SyncRequest) -> BoxFuture<'a, Result<SyncResponse, ApiError>> {
        let shared = self.shared.clone();
        let own = from.caller.client().is_some_and(|c| c.own && c.device.is_none_or(|d| d == req.device));
        Box::pin(async move {
            let round = tokio::task::spawn_blocking(move || {
                let snapshots = std::mem::take(&mut req.timelines);
                let r = {
                    let a = shared.archive();
                    serve_round(&a, req).map(|(mut response, changes)| {
                        if own && snapshots.len() <= nurvoice_proto::sync::TIMELINE_BATCH {
                            let mut accepted = true;
                            for snapshot in &snapshots {
                                if let Err(e) = a.phone_stations(snapshot) {
                                    log::warn!("phone stations: {e}");
                                    accepted = false;
                                }
                            }
                            if accepted { response.timeline_clock_ms = Some(nurvoice_sync::now_ms()); }
                        }
                        (response, changes)
                    })
                };
                if let Ok((_, changes)) = &r
                    && !changes.is_empty()
                {
                    (shared.on_remote)(changes);
                }
                r.map(|(resp, _)| resp)
            })
            .await;
            match round {
                Ok(Ok(resp)) => Ok(resp),
                Ok(Err(e)) => Err(internal(format!("{e:#}"))),
                Err(e) => Err(internal(e)),
            }
        })
    }

    fn arrivals(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.shared.replica.arrived.subscribe())
    }
}

impl BlobStore for ArchiveSync {
    fn stat<'a>(&'a self, hash: &'a BlobHash) -> BoxFuture<'a, Result<Option<BlobStat>, ApiError>> {
        let shared = self.shared.clone();
        let hash = *hash;
        Box::pin(async move {
            tokio::task::spawn_blocking(move || shared.stat(&hash).map_err(internal)).await.map_err(internal)?
        })
    }

    fn append<'a>(&'a self, hash: &'a BlobHash, offset: u64, length: u64, data: Bytes) -> BoxFuture<'a, Result<BlobStat, ApiError>> {
        let shared = self.shared.clone();
        let hash = *hash;
        Box::pin(async move {
            tokio::task::spawn_blocking(move || shared.append(&hash, offset, length, &data)).await.map_err(internal)?
        })
    }

    fn read<'a>(&'a self, hash: &'a BlobHash, offset: u64, max: usize) -> BoxFuture<'a, Result<Bytes, ApiError>> {
        let shared = self.shared.clone();
        let hash = *hash;
        Box::pin(async move {
            tokio::task::spawn_blocking(move || shared.read(&hash, offset, max)).await.map_err(internal)?
        })
    }
}

// ------------------------------------------------------------- the client

/// What `sync_with` did.
#[derive(Debug, Default, Clone)]
pub struct SyncReport {
    pub rounds: u32,
    pub sent_ops: usize,
    pub received_ops: usize,
    pub changes: Vec<RemoteChange>,
    pub blobs_up: usize,
    pub blobs_down: usize,
}

/// A paired node to sync with.
#[derive(Clone, Debug)]
pub struct Remote {
    pub route: nurvoice_net::client::Route,
    pub token: String,
}

/// The peer gave no answer at all, as opposed to one that says no.
pub(crate) fn unreachable(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<nurvoice_net::NetError>())
}

async fn call(
    client: &nurvoice_net::client::Client,
    remote: &Remote,
    device: nurvoice_proto::sync::DeviceId,
    req: hyper::Request<http_body_util::Full<Bytes>>,
) -> Result<hyper::Response<hyper::body::Incoming>> {
    let mut req = req;
    let h = req.headers_mut();
    h.insert(hyper::header::AUTHORIZATION, format!("Bearer {}", remote.token).parse()?);
    h.insert(nurvoice_proto::endpoints::DEVICE_HEADER, device.to_string().parse()?);
    Ok(client.send(&remote.route, req).await?)
}

fn empty_body() -> http_body_util::Full<Bytes> {
    http_body_util::Full::new(Bytes::new())
}

/// Runs `f` on the archive on a blocking thread: SQLite and file work
/// would otherwise stall the node's runtime, which serves every request on
/// one thread.
pub(crate) async fn on_archive<T: Send + 'static>(archive: &Arc<Mutex<Archive>>, f: impl FnOnce(&Archive) -> Result<T> + Send + 'static) -> Result<T> {
    let a = archive.clone();
    tokio::task::spawn_blocking(move || f(&a.lock().unwrap_or_else(|p| p.into_inner()))).await?
}

/// What goes each way with one peer now ([`nurvoice_node::DeviceBook`]).
#[derive(Clone, Copy)]
pub struct Directions {
    /// The peer may be handed recordings.
    pub give: bool,
    /// This device takes recordings in.
    pub take: bool,
}

/// Asked before every piece that goes out: a rule may arrive in the middle
/// of a round.
pub type Allowed<'a> = &'a (dyn Fn() -> Directions + Sync);

/// [`sync_within`] with a peer no rule holds back from.
pub async fn sync_with(archive: &Arc<Mutex<Archive>>, client: &nurvoice_net::client::Client, remote: &Remote) -> Result<SyncReport> {
    sync_within(archive, client, remote, &|| Directions { give: true, take: true }).await
}

/// The client side: rounds against `remote` until both hold the same ops,
/// then the audio each side lacks. The archive is locked only between
/// network calls, and its work runs off the runtime thread.
pub async fn sync_within(archive: &Arc<Mutex<Archive>>, client: &nurvoice_net::client::Client, remote: &Remote, allowed: Allowed<'_>) -> Result<SyncReport> {
    let mut applied = nurvoice_sync::ApplyReport::default();
    let r = sync_rounds(archive, client, remote, allowed, &mut applied).await;
    let peer = remote.route.to_string();
    match &r {
        Ok(_) => {
            let outbox = on_archive(archive, |a| Ok(a.outbox_len())).await.unwrap_or(0);
            note_round(&peer, &applied, outbox);
        }
        Err(e) => note_failure(&peer, e),
    }
    r
}

async fn sync_rounds(
    archive: &Arc<Mutex<Archive>>,
    client: &nurvoice_net::client::Client,
    remote: &Remote,
    allowed: Allowed<'_>,
    total: &mut nurvoice_sync::ApplyReport,
) -> Result<SyncReport> {
    use nurvoice_proto::endpoints::{SYNC, blob_path};
    let mut report = SyncReport {
        changes: on_archive(archive, |a| {
            a.export_unsynced()?;
            a.project_pending()
        })
        .await?,
        ..SyncReport::default()
    };
    let mut device;
    let mut server_have: Option<VersionVector> = None;
    let mut uploaded: BTreeSet<BlobHash> = BTreeSet::new();
    loop {
        report.rounds += 1;
        anyhow::ensure!(report.rounds < 10_000, "sync does not converge");
        let have = server_have.clone();
        let mut req = on_archive(archive, move |a| Ok(lock(&a.replica).sync_request(have.as_ref(), Some(ROUND_OPS), Some(ROUND_OPS as u32))?)).await?;
        let now = allowed();
        if !now.give {
            req.ops.clear();
        }
        if !now.take {
            req.limit = Some(0);
        }
        // a restored or copied archive takes a new id while it syncs
        device = req.device;
        report.sent_ops += req.ops.len();
        let http = hyper::Request::post(SYNC)
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .body(http_body_util::Full::new(Bytes::from(serde_json::to_vec(&req)?)))?;
        let resp = call(client, remote, device, http).await?;
        let status = resp.status();
        let body = nurvoice_net::client::read_body(resp, 256 << 20).await?;
        anyhow::ensure!(status.is_success(), "sync: {status}: {}", String::from_utf8_lossy(&body));
        let mut resp: SyncResponse = serde_json::from_slice(&body)?;
        if !allowed().take {
            resp.ops.clear();
            resp.more = false;
        }
        let (have, more, want) = (resp.have.clone(), resp.more, resp.want_blobs.clone());
        report.received_ops += resp.ops.len();
        // into the rows at once: what is merged is projected even if a
        // later round breaks off (and stays marked if this fails)
        let (applied, projected) = on_archive(archive, move |a| {
            let mut applied = lock(&a.replica).absorb(resp, nurvoice_sync::now_ms())?;
            if applied.applied > 0 {
                a.replica.arrived();
            }
            let changed = std::mem::take(&mut applied.changed);
            Ok((applied, a.apply_remote(changed)?))
        })
        .await?;
        let rotated = applied.rotated_from.is_some();
        total.add(applied);
        merge_changes(&mut report.changes, projected);
        for hash in want {
            if !uploaded.insert(hash) {
                continue;
            }
            let file = on_archive(archive, move |a| a.blob_file(&hash)).await?;
            if let Some(file) = file.filter(|_| allowed().give) {
                upload(client, remote, device, &hash, &file).await.with_context(|| format!("upload of {hash}"))?;
                report.blobs_up += 1;
            }
        }
        let theirs = have.clone();
        let pushed = !allowed().give || !on_archive(archive, move |a| Ok(lock(&a.replica).needs_push(&theirs)?)).await?;
        server_have = Some(have);
        if !more && pushed && !rotated && report.rounds > 1 {
            break;
        }
    }
    // audio the other side has and this one lacks
    let missing = on_archive(archive, |a| Ok(lock(&a.replica).missing_blobs()?)).await?;
    for b in missing {
        if !allowed().take {
            break;
        }
        let http = hyper::Request::get(blob_path(&b.hash)).body(empty_body())?;
        let resp = call(client, remote, device, http).await?;
        if resp.status() == hyper::StatusCode::NOT_FOUND {
            continue;
        }
        anyhow::ensure!(resp.status().is_success(), "blob {}: {}", b.hash, resp.status());
        let bytes = nurvoice_net::client::read_body(resp, (b.size as usize).saturating_add(1)).await?;
        let hash = b.hash;
        let ids = on_archive(archive, move |a| -> Result<_> {
            if BlobHash::of(&bytes) != hash {
                log::warn!("sync: blob {hash} arrived damaged; it is asked for again next time");
                return Ok(None);
            }
            let to = a.root().join(BLOB_DIR).join(hash.to_string());
            std::fs::create_dir_all(to.parent().expect("inside the archive"))?;
            let tmp = to.with_extension("part");
            std::fs::write(&tmp, &bytes)?;
            std::fs::rename(&tmp, &to)?;
            Ok(Some(a.blob_arrived(&hash)?))
        })
        .await?;
        let Some(ids) = ids else { continue };
        report.blobs_down += 1;
        for id in ids {
            if !report.changes.iter().any(|c| c.id == id) {
                report.changes.push(RemoteChange { id, change: Change::Updated { transcript: false } });
            }
        }
    }
    Ok(report)
}

/// One list exchange with a peer: sends this node's list, joins the answer.
/// Nothing happens when this node is removed itself, or when the peer is
/// listed but removed or compute-only; the answer of a listed peer is taken
/// only from that device ([`nurvoice_node::DeviceBook::absorb`]). A peer the
/// list has not met (a pairing from before the list, or a configured peer) is
/// asked who it is, gets the proof that binds the token it holds of this
/// node, and its answer brings its own entry ([`nurvoice_node::DeviceBook::meet`]).
/// A peer without the list (an older version, or a compute-only device)
/// answers an error, which the caller treats as "no list there".
pub async fn exchange_devices(
    client: &nurvoice_net::client::Client,
    remote: &Remote,
    book: &nurvoice_node::DeviceBook,
    key: &nurvoice_proto::grant::SigningKey,
    peer: Option<nurvoice_node::ListPeer>,
) -> Result<()> {
    use nurvoice_node::ListPeer;
    if book.removed_self() {
        return Ok(());
    }
    let listed = peer.and_then(|p| book.peer_device(p));
    if listed.is_none() && peer.is_some_and(|p| book.peer_known(p)) {
        return Ok(());
    }
    let device = match listed {
        Some(d) => d,
        None => peer_device(client, remote, book.device()).await?,
    };
    let (listed, known) = (book.peer_device(ListPeer::Device(device)), book.peer_known(ListPeer::Device(device)));
    if listed.is_none() && known {
        return Ok(());
    }
    // a second time when the answer told this node of rules: the peer gets
    // its confirmation at once
    for _ in 0..2 {
        let msg = book.message_for(key, Some(device));
        let http = hyper::Request::post(nurvoice_proto::endpoints::DEVICES)
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .body(http_body_util::Full::new(Bytes::from(serde_json::to_vec(&msg)?)))?;
        let resp = call(client, remote, book.device(), http).await?;
        let status = resp.status();
        let body = nurvoice_net::client::read_body(resp, 4 << 20).await?;
        anyhow::ensure!(status.is_success(), "device list: {status}");
        let theirs: nurvoice_proto::devices::DevicesMessage = serde_json::from_slice(&body)?;
        let again = match listed {
            Some(_) => book.absorb(peer.filter(|p| book.peer_device(*p) == Some(device)).unwrap_or(ListPeer::Device(device)), theirs),
            None => {
                // only a route that proves the peer's key may bring its entry
                let authenticated = match &remote.route {
                    nurvoice_net::client::Route::Iroh(a) => Some(*a.id.as_bytes()),
                    nurvoice_net::client::Route::Tcp(_) => None,
                };
                book.meet(authenticated, peer, device, theirs).map(|()| false)
            }
        }
        .map_err(|e| anyhow::anyhow!("{}", e.message))?;
        if !again || book.removed_self() {
            break;
        }
    }
    Ok(())
}

/// The device id of the node at `remote`, from its health answer (which a
/// token of the node's own gets it in).
pub(crate) async fn peer_device(client: &nurvoice_net::client::Client, remote: &Remote, me: nurvoice_proto::sync::DeviceId) -> Result<nurvoice_proto::sync::DeviceId> {
    let http = hyper::Request::get(nurvoice_proto::endpoints::HEALTH).body(empty_body())?;
    let resp = call(client, remote, me, http).await?;
    let status = resp.status();
    let body = nurvoice_net::client::read_body(resp, 1 << 16).await?;
    anyhow::ensure!(status.is_success(), "health: {status}");
    let h: nurvoice_proto::api::Health = serde_json::from_slice(&body)?;
    h.device.ok_or_else(|| anyhow::anyhow!("the peer did not say which device it is"))
}

/// A long poll at `remote` (`SyncRequest::wait`): true once it holds ops
/// an archive with vector `have` lacks, false when the wait ran out. The
/// ops themselves come with the next `sync_with`.
pub async fn wait_for_ops(
    client: &nurvoice_net::client::Client,
    remote: &Remote,
    device: nurvoice_proto::sync::DeviceId,
    have: VersionVector,
    wait_s: u32,
) -> Result<bool> {
    let req = SyncRequest { timelines: Vec::new(), device, have, ops: Vec::new(), limit: Some(1), wait: Some(wait_s), tips: Vec::new() };
    let mut http = hyper::Request::post(nurvoice_proto::endpoints::SYNC)
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(http_body_util::Full::new(Bytes::from(serde_json::to_vec(&req)?)))?;
    http.extensions_mut()
        .insert(nurvoice_net::client::AnswerWithin::long_poll(std::time::Duration::from_secs(wait_s.into())));
    let resp = call(client, remote, device, http).await?;
    let status = resp.status();
    let body = nurvoice_net::client::read_body(resp, 16 << 20).await?;
    anyhow::ensure!(status.is_success(), "sync wait: {status}: {}", String::from_utf8_lossy(&body));
    let resp: SyncResponse = serde_json::from_slice(&body)?;
    Ok(!resp.ops.is_empty() || resp.more)
}

/// Adds `more` to `into`; a recording appears once (a removal wins, a
/// transcript sticks).
fn merge_changes(into: &mut Vec<RemoteChange>, more: Vec<RemoteChange>) {
    for c in more {
        match into.iter_mut().find(|x| x.id == c.id) {
            None => into.push(c),
            Some(x) => {
                x.change = match (x.change, c.change) {
                    (Change::Removed, _) | (_, Change::Removed) => Change::Removed,
                    (Change::Updated { transcript: a }, Change::Updated { transcript: b }) => {
                        Change::Updated { transcript: a || b }
                    }
                }
            }
        }
    }
}

/// Resumable upload: where the other side stands, then the rest.
async fn upload(
    client: &nurvoice_net::client::Client,
    remote: &Remote,
    device: nurvoice_proto::sync::DeviceId,
    hash: &BlobHash,
    file: &Path,
) -> Result<()> {
    use nurvoice_proto::endpoints::{UPLOAD_LENGTH, UPLOAD_OFFSET, blob_path};
    let path = file.to_path_buf();
    let bytes = tokio::task::spawn_blocking(move || std::fs::read(path)).await??;
    let head = hyper::Request::head(blob_path(hash)).body(empty_body())?;
    let resp = call(client, remote, device, head).await?;
    let offset: u64 = resp
        .headers()
        .get(UPLOAD_OFFSET)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
        .min(bytes.len() as u64);
    let put = hyper::Request::put(blob_path(hash))
        .header(UPLOAD_OFFSET, offset)
        .header(UPLOAD_LENGTH, bytes.len())
        .header(hyper::header::CONTENT_TYPE, "application/octet-stream")
        .body(http_body_util::Full::new(Bytes::copy_from_slice(&bytes[offset as usize..])))?;
    let resp = call(client, remote, device, put).await?;
    let status = resp.status();
    let body = nurvoice_net::client::read_body(resp, 1 << 16).await.unwrap_or_default();
    anyhow::ensure!(status.is_success(), "{status}: {}", String::from_utf8_lossy(&body));
    Ok(())
}

/// Recordings by uid for tests and tools: the merged state of each.
pub fn states(archive: &Archive) -> Result<BTreeMap<Uid, RecordingState>> {
    let rep = lock(&archive.replica);
    let mut out = BTreeMap::new();
    for u in rep.recordings()? {
        if let Some(s) = rep.recording(u)? {
            out.insert(u, s);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod health_tests {
    use super::Health;

    #[test]
    fn a_good_round_of_another_peer_keeps_a_failing_peer_shown() {
        let mut h = Health::default();
        let ok = nurvoice_sync::ApplyReport::default();
        h.failure("https://pc2:7473", &anyhow::anyhow!("connection refused"));
        h.round("phone-device", &ok, 0, 1);
        assert_eq!(h.shown.last_peer.as_deref(), Some("phone-device"));
        assert_eq!(h.shown.last_error.as_deref(), Some("https://pc2:7473: connection refused"));
        h.failure("iroh:abc", &anyhow::anyhow!("timed out"));
        assert_eq!(h.shown.last_error.as_deref(), Some("https://pc2:7473: connection refused; iroh:abc: timed out"));
        h.round("https://pc2:7473", &ok, 0, 2);
        h.round("iroh:abc", &ok, 0, 3);
        assert_eq!(h.shown.last_error, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_sync::MemoryStore;

    fn archive(name: &str) -> (PathBuf, Archive) {
        let dir = std::env::temp_dir().join(format!("nurvoice-syncunit-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = Archive::open(&dir).unwrap();
        (dir, a)
    }

    /// Ops of `from` that `to` lacks go into `to`'s replica; nothing is
    /// projected yet.
    fn merge_only(from: &mut Replica<MemoryStore>, to: &Archive) -> BTreeSet<Uid> {
        let have = to.version_vector().unwrap();
        let (ops, _) = from.ops_since(&have, None).unwrap();
        lock(&to.replica).receive(ops, nurvoice_sync::now_ms()).unwrap().changed
    }

    /// Both ways between two archives, projected.
    fn exchange(a: &Archive, b: &Archive) {
        for (from, to) in [(a, b), (b, a)] {
            let (ops, _) = lock(&from.replica).ops_since(&to.version_vector().unwrap(), None).unwrap();
            let changed = lock(&to.replica).receive(ops, nurvoice_sync::now_ms()).unwrap().changed;
            to.apply_remote(changed).unwrap();
        }
    }

    #[test]
    fn merged_ops_reach_the_rows_even_after_a_broken_round() {
        let (dir, a) = archive("unprojected");
        let mut phone = Replica::open(MemoryStore::new()).unwrap();
        let (rec, _) = phone.create_recording(RecordingKind::Note, 1_800_000_000_000, 1000, None, nurvoice_sync::now_ms()).unwrap();
        phone.set_field(rec, Field::UserTitle, Some("vom Handy".into()), nurvoice_sync::now_ms()).unwrap();
        // the round breaks off after the merge, before the projection
        assert!(merge_only(&mut phone, &a).contains(&rec));
        assert_eq!(a.id_of(rec).unwrap(), None);
        // a later round (or the next start) catches up
        let changes = a.project_pending().unwrap();
        let id = a.id_of(rec).unwrap().expect("projected");
        assert_eq!(changes.len(), 1);
        assert_eq!(a.row(id, false).unwrap().unwrap().notes.title.as_deref(), Some("vom Handy"));
        assert!(a.project_pending().unwrap().is_empty(), "and only once");
        // it waits for its audio: no transcription of nothing
        assert_eq!(a.next_queued().unwrap(), None, "a recording without any track yet is not transcribed");
        let audio = b"opus".to_vec();
        let blob = BlobRef { hash: BlobHash::of(&audio), size: 4, mime: OPUS_MIME.into() };
        phone.add_track(rec, blob.clone(), TrackRole::Phone, 0, nurvoice_sync::now_ms()).unwrap();
        let changed = merge_only(&mut phone, &a);
        a.apply_remote(changed).unwrap();
        assert_eq!(a.next_queued().unwrap(), None, "the audio is not here yet");
        std::fs::create_dir_all(a.root().join(BLOB_DIR)).unwrap();
        std::fs::write(a.root().join(BLOB_DIR).join(blob.hash.to_string()), &audio).unwrap();
        a.blob_arrived(&blob.hash).unwrap();
        assert_eq!(a.next_queued().unwrap(), Some(id));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_phone_job_and_its_synced_recording_end_with_one_transcript() {
        let (dir, a) = archive("phone-job");
        let mut phone = Replica::open(MemoryStore::new()).unwrap();
        let now = nurvoice_sync::now_ms;
        let audio = b"die aufnahme".to_vec();
        let blob = BlobRef { hash: BlobHash::of(&audio), size: audio.len() as u64, mime: OPUS_MIME.into() };
        let (rec, _) = phone.create_recording(RecordingKind::Note, 1_800_000_000_000, 1000, None, now()).unwrap();
        let (track, _) = phone.add_track(rec, blob.clone(), TrackRole::Phone, 0, now()).unwrap();
        let preview = |text: &str| OpBody::TranscriptAdded {
            transcript: Uid::new(),
            model: PREVIEW_MODEL.into(),
            language: None,
            text: text.into(),
            segments: Vec::new(),
            tracks: Vec::new(),
            elapsed_ms: None,
        };
        phone.record(rec, preview("vorschau"), now()).unwrap();
        let changed = merge_only(&mut phone, &a);
        a.apply_remote(changed).unwrap();
        std::fs::create_dir_all(a.root().join(BLOB_DIR)).unwrap();
        std::fs::write(a.root().join(BLOB_DIR).join(blob.hash.to_string()), &audio).unwrap();
        a.blob_arrived(&blob.hash).unwrap();
        let id = a.id_of(rec).unwrap().unwrap();
        // only the preview: the archive would transcribe it itself
        assert_eq!(a.next_queued().unwrap(), Some(id));
        // but the phone sent the same audio as a node job
        assert_eq!(a.next_queued_except(&[blob.hash]).unwrap(), None, "the phone's job has it");
        assert_eq!(a.next_queued_except(&[BlobHash::of(b"andere")]).unwrap(), Some(id));
        assert_eq!(a.untranscribed_with_blob(&blob.hash).unwrap(), Some(id));

        // the job's result, filed here under the uid the phone gives it
        let job = Uid::new();
        let uid = job_uid(job, "transcript");
        let text = "der text vom knoten";
        a.add_version_as(uid, id, "turbo", &crate::asr::AsrParams::default(), &crate::archive::Version {
            raw_text: text,
            text,
            segments: "[]".into(),
            elapsed_ms: 13_000,
            words: text,
            speakers: None,
        })
        .unwrap();
        assert_eq!(a.row(id, false).unwrap().unwrap().status, crate::archive::Status::Done);
        assert_eq!(a.untranscribed_with_blob(&blob.hash).unwrap(), None, "it has its text now");

        // the phone files its own copy of the same job
        phone
            .record(rec, OpBody::TranscriptAdded {
                transcript: uid,
                model: "turbo".into(),
                language: Some("de".into()),
                text: text.into(),
                segments: Vec::new(),
                tracks: vec![track],
                elapsed_ms: Some(75_000),
            }, now())
            .unwrap();
        let changed = merge_only(&mut phone, &a);
        a.apply_remote(changed).unwrap();
        let versions = a.transcripts(id).unwrap();
        let node: Vec<_> = versions.iter().filter(|t| t.model != PREVIEW_MODEL).collect();
        assert_eq!(node.len(), 1, "one version from the node, not two: {versions:?}");
        assert_eq!(a.next_queued().unwrap(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_second_piece_after_the_transcript_queues_the_recording_again() {
        let (dir, a) = archive("second-piece");
        let mut phone = Replica::open(MemoryStore::new()).unwrap();
        let now = nurvoice_sync::now_ms;
        let (rec, _) = phone.create_recording(RecordingKind::Note, 1_800_000_000_000, 1000, None, now()).unwrap();
        let blob = |b: &[u8]| BlobRef { hash: BlobHash::of(b), size: b.len() as u64, mime: OPUS_MIME.into() };
        let (t1, _) = phone.add_track(rec, blob(b"eins"), TrackRole::Phone, 0, now()).unwrap();
        phone
            .record(rec, OpBody::TranscriptAdded {
                transcript: Uid::new(),
                model: "turbo".into(),
                language: None,
                text: "erster Teil".into(),
                segments: Vec::new(),
                tracks: vec![t1],
                elapsed_ms: None,
            }, now())
            .unwrap();
        let changed = merge_only(&mut phone, &a);
        a.apply_remote(changed).unwrap();
        let id = a.id_of(rec).unwrap().unwrap();
        assert_eq!(a.row(id, false).unwrap().unwrap().status, crate::archive::Status::Done);
        // after a call, the second piece
        phone.add_track(rec, blob(b"zwei"), TrackRole::Phone, 60_000, now()).unwrap();
        let changed = merge_only(&mut phone, &a);
        a.apply_remote(changed).unwrap();
        assert_eq!(a.row(id, false).unwrap().unwrap().status, crate::archive::Status::Queued, "transcribed again with all of it");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_note_file_edit_keeps_what_the_phone_wrote_meanwhile() {
        let (dir, a) = archive("vault-base");
        let id = a.add_recording(Kind::Memo, 1, &[(Source::Mic { target: None }, vec![0.0; 1600])]).unwrap();
        a.set_user_notes(id, "Anfang").unwrap();
        a.set_tags(id, &["a".into()]).unwrap();
        a.export_unsynced().unwrap();
        let rec = Uid::parse(&a.row(id, false).unwrap().unwrap().uid.unwrap()).unwrap();
        // the phone has everything, then edits
        let mut phone = Replica::open(MemoryStore::new()).unwrap();
        let (ops, _) = lock(&a.replica).ops_since(&VersionVector::default(), None).unwrap();
        phone.receive(ops, nurvoice_sync::now_ms()).unwrap();
        phone.set_field(rec, Field::UserNotes, Some("Handy".into()), nurvoice_sync::now_ms()).unwrap();
        phone.add_tag(rec, "vom-handy", nurvoice_sync::now_ms()).unwrap();
        let changed = merge_only(&mut phone, &a);
        a.apply_remote(changed).unwrap();
        // the note file still showed "Anfang" and tag a when the user edited it
        a.set_user_notes_from(id, "Datei", "Anfang").unwrap();
        a.set_tags_from(id, &["a".into(), "datei".into()], Some(&["a".to_string()])).unwrap();
        let row = a.row(id, false).unwrap().unwrap();
        assert_eq!(row.user_notes.as_deref(), Some("Datei"));
        assert_eq!(row.note_conflicts, ["Handy"], "the phone's version stays visible");
        let mut tags = row.tags.clone();
        tags.sort();
        assert_eq!(tags, ["a", "datei", "vom-handy"], "the phone's tag stays");
        let state = lock(&a.replica).recording(rec).unwrap().unwrap();
        let mut synced: Vec<&str> = state.tags().collect();
        synced.sort();
        assert_eq!(synced, ["a", "datei", "vom-handy"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn speaker_names_go_both_ways() {
        use nurvoice_base::meeting::{MeetingInfo, Voice};
        let (dir, a) = archive("speakers");
        let mic = Source::Mic { target: None };
        let id = a.add_recording(Kind::Meeting, 1, &[(mic.clone(), vec![0.0; 1600]), (mic, vec![0.0; 1600])]).unwrap();
        let mut info = MeetingInfo { voices: vec![Voice::default(), Voice::default()], ..Default::default() };
        a.set_meeting(id, &info).unwrap();
        a.export_unsynced().unwrap();
        let rec = Uid::parse(&a.row(id, false).unwrap().unwrap().uid.unwrap()).unwrap();
        info.voices[0].name = Some("Anna".into());
        a.rename_speakers(id, &info, Some("de")).unwrap();
        assert_eq!(lock(&a.replica).recording(rec).unwrap().unwrap().speaker_name(0), Some("Anna"));
        // the phone names the second voice
        let mut phone = Replica::open(MemoryStore::new()).unwrap();
        let (ops, _) = lock(&a.replica).ops_since(&VersionVector::default(), None).unwrap();
        phone.receive(ops, nurvoice_sync::now_ms()).unwrap();
        phone.set_field(rec, Field::SpeakerName(1), Some("Ben".into()), nurvoice_sync::now_ms()).unwrap();
        let changed = merge_only(&mut phone, &a);
        let mine = a.version_vector().unwrap().get(&a.device());
        a.apply_remote(changed).unwrap();
        let m = a.meeting(id).unwrap().unwrap();
        assert_eq!((m.voices[0].name.as_deref(), m.voices[1].name.as_deref()), (Some("Anna"), Some("Ben")));
        assert_eq!(a.version_vector().unwrap().get(&a.device()), mine, "no echo of the phone's name");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn one_job_filed_on_two_nodes_is_one_recording() {
        let (da, a) = archive("job-a");
        let (db, b) = archive("job-b");
        let job = Uid::new();
        let tracks = [(Source::Phone { device: Some("iphone".into()) }, vec![0.1f32; 1600])];
        let (ia, fresh) = a.add_recording_for_job(job, "", Kind::Memo, 1, &tracks).unwrap();
        assert!(!fresh);
        assert_eq!(a.add_recording_for_job(job, "", Kind::Memo, 1, &tracks).unwrap(), (ia, true), "the same job twice here");
        let t = job_uid(job, "transcript");
        let v = crate::archive::Version { raw_text: "x", text: "x", segments: "[]".into(), elapsed_ms: 0, words: "x", speakers: None };
        a.add_version_as(t, ia, "turbo", &crate::asr::AsrParams::default(), &v).unwrap();
        let (ib, _) = b.add_recording_for_job(job, "", Kind::Memo, 1, &tracks).unwrap();
        b.add_version_as(t, ib, "turbo", &crate::asr::AsrParams::default(), &v).unwrap();
        exchange(&a, &b);
        for x in [&a, &b] {
            assert_eq!(x.ids().unwrap().len(), 1, "one recording");
            let rec = lock(&x.replica).recordings().unwrap();
            let state = lock(&x.replica).recording(rec[0]).unwrap().unwrap();
            assert_eq!((state.tracks.len(), state.transcripts.len()), (1, 1));
        }
        let _ = (std::fs::remove_dir_all(da), std::fs::remove_dir_all(db));
    }

    fn uid_of(a: &Archive, id: i64) -> Uid {
        Uid::parse(&a.row(id, false).unwrap().unwrap().uid.unwrap()).unwrap()
    }

    fn fail_ops(on: bool) {
        FAIL_OPS.with(|f| f.set(on));
    }

    #[test]
    fn local_changes_whose_ops_failed_are_caught_up_and_not_overwritten() {
        let (dir, a) = archive("outbox");
        let id = a.add_recording(Kind::Memo, 1, &[(Source::Mic { target: None }, vec![0.0; 1600])]).unwrap();
        let rec = uid_of(&a, id);
        let mut phone = Replica::open(MemoryStore::new()).unwrap();
        let (ops, _) = lock(&a.replica).ops_since(&VersionVector::default(), None).unwrap();
        phone.receive(ops, nurvoice_sync::now_ms()).unwrap();

        fail_ops(true);
        a.set_user_title(id, Some("lokal")).unwrap();
        a.set_tags(id, &["neu".into()]).unwrap();
        a.add_version(id, "turbo", &crate::asr::AsrParams::default(), &crate::archive::Version {
            raw_text: "hallo", text: "hallo", segments: "[]".into(), elapsed_ms: 1, words: "hallo", speakers: None,
        })
        .unwrap();
        a.delete(id).unwrap();
        let state = || lock(&a.replica).recording(rec).unwrap().unwrap();
        assert_eq!(state().title(), None, "the op failed");
        assert_eq!(a.outbox_len(), 1, "one entry per recording");
        // the phone renames it meanwhile: its change waits, the local title stays
        phone.set_field(rec, Field::UserNotes, Some("Handy".into()), nurvoice_sync::now_ms()).unwrap();
        let changed = merge_only(&mut phone, &a);
        a.apply_remote(changed).unwrap();
        let row = a.row(id, false).unwrap().unwrap();
        assert_eq!(row.notes.title.as_deref(), Some("lokal"));
        assert_eq!(row.user_notes, None, "projected once the local ops are in");
        // a restart, while the ops still fail, keeps the entry
        drop(Archive::open(&dir).unwrap());
        assert_eq!(a.outbox_len(), 1);

        fail_ops(false);
        // the next start (or local change, or sync round) catches up
        drop(Archive::open(&dir).unwrap());
        assert_eq!(a.outbox_len(), 0);
        let s = state();
        assert_eq!(s.title(), Some("lokal"));
        assert_eq!(s.tags().collect::<Vec<_>>(), ["neu"]);
        assert_eq!(s.transcripts.len(), 1);
        assert!(s.is_deleted());
        assert_eq!(s.notes(), Some("Handy"));
        a.project_pending().unwrap();
        let row = a.row(id, true).unwrap().unwrap();
        assert_eq!((row.notes.title.as_deref(), row.user_notes.as_deref()), (Some("lokal"), Some("Handy")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_purge_goes_into_the_log_before_the_rows_go() {
        let (dir, a) = archive("purge-order");
        let id = a.add_recording(Kind::Memo, 1, &[(Source::Mic { target: None }, vec![0.0; 1600])]).unwrap();
        let rec = uid_of(&a, id);
        // the op fails: nothing is deleted
        fail_ops(true);
        assert!(a.purge(id).is_err());
        fail_ops(false);
        assert!(a.id_of(rec).unwrap().is_some());
        assert!(!lock(&a.replica).recording(rec).unwrap().unwrap().is_purged());
        // the rows cannot go: the purge is in the log, the projection removes them later
        a.db.execute_batch("CREATE TRIGGER keep BEFORE DELETE ON recordings BEGIN SELECT RAISE(ABORT, 'locked'); END;").unwrap();
        assert!(a.purge(id).is_err());
        assert!(lock(&a.replica).recording(rec).unwrap().unwrap().is_purged());
        assert!(a.id_of(rec).unwrap().is_some());
        a.db.execute_batch("DROP TRIGGER keep;").unwrap();
        a.project_pending().unwrap();
        assert_eq!(a.id_of(rec).unwrap(), None);
        assert!(lock(&a.replica).unprojected().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn audio_two_recordings_share_stays_until_the_last_one_goes() {
        let (dir, a) = archive("shared-blob");
        let mut phone = Replica::open(MemoryStore::new()).unwrap();
        let now = nurvoice_sync::now_ms;
        let audio = b"same opus".to_vec();
        let blob = BlobRef { hash: BlobHash::of(&audio), size: audio.len() as u64, mime: OPUS_MIME.into() };
        let mut recs = Vec::new();
        for _ in 0..3 {
            let (rec, _) = phone.create_recording(RecordingKind::Note, 1_800_000_000_000, 1000, None, now()).unwrap();
            phone.add_track(rec, blob.clone(), TrackRole::Phone, 0, now()).unwrap();
            recs.push(rec);
        }
        let changed = merge_only(&mut phone, &a);
        a.apply_remote(changed).unwrap();
        let file = a.root().join(BLOB_DIR).join(blob.hash.to_string());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, &audio).unwrap();
        a.blob_arrived(&blob.hash).unwrap();
        // this device drops the audio of the first: the others keep playing it
        a.delete_audio(a.id_of(recs[0]).unwrap().unwrap()).unwrap();
        assert!(file.is_file());
        assert_eq!(lock(&a.replica).blob_state(&blob.hash).unwrap(), Some(BlobState::Present));
        // a purge elsewhere of the second
        phone.purge(recs[1], now()).unwrap();
        let changed = merge_only(&mut phone, &a);
        a.apply_remote(changed).unwrap();
        assert_eq!(a.id_of(recs[1]).unwrap(), None);
        assert!(file.is_file(), "the third recording still plays it");
        assert!(a.blob_file(&blob.hash).unwrap().is_some());
        // and a local purge of the last one
        a.purge(a.id_of(recs[2]).unwrap().unwrap()).unwrap();
        assert!(!file.exists());
        assert_eq!(
            lock(&a.replica).blob_state(&blob.hash).unwrap(),
            Some(BlobState::Evicted),
            "the first one still names it, its audio was deleted here on purpose"
        );
        assert!(lock(&a.replica).missing_blobs().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_uid_from_a_time_keeps_that_time() {
        let u = uid_at(1_800_000_000);
        let b = u.as_bytes();
        let mut ms = [0u8; 8];
        ms[2..].copy_from_slice(&b[..6]);
        assert_eq!(u64::from_be_bytes(ms), 1_800_000_000_000);
        assert_eq!(b[6] >> 4, 7, "still a version 7 uuid");
        assert!(uid_at(1) < uid_at(2));
    }

    #[test]
    fn meeting_segments_keep_side_and_voice() {
        let segs = r#"[{"start_ms":0,"end_ms":900,"side":"me","speaker":"Ich","text":"Hallo"},
                       {"start_ms":1000,"end_ms":2000,"side":"other","speaker":"Sam","text":"Servus","voice":1},
                       {"start_ms":2000,"end_ms":2100,"side":"other","speaker":"Sam","text":"  "}]"#;
        let t = timed_text(segs);
        assert_eq!(t.len(), 2, "empty text is left out");
        assert_eq!((t[0].track, t[0].speaker), (Some(0), None));
        assert_eq!((t[1].track, t[1].speaker), (Some(1), Some(1)));
        let plain = timed_text(r#"[{"start_ms":5,"end_ms":10,"text":"eins"}]"#);
        assert_eq!((plain[0].track, plain[0].speaker, plain[0].start_ms), (None, None, 5));
        let back: Vec<nurvoice_base::asr_proto::Segment> = serde_json::from_str(&segments_json(&plain)).unwrap();
        assert_eq!(back[0].text, "eins");
    }
}
