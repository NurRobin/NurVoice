//! [`SqliteStore`]: the sync tables in a SQLite database.
//!
//! The tables are prefixed `sync_` so they can live in the archive's
//! `nurvoice.db` next to its own tables. They are versioned by the key
//! `schema` in `sync_meta`, not by `PRAGMA user_version`, which belongs to the
//! archive. Ids and hashes are 16- and 32-byte BLOBs, ops and states JSON.

use std::path::Path;

use nurvoice_proto::sync::{BlobHash, BlobRef, DeviceId, Op, OpBody, Uid, VersionVector};
use rusqlite::{Connection, OptionalExtension, params};

use crate::state::RecordingState;
use crate::store::{BlobState, Meta, Retired, Store};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sync_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
";

/// Schema steps, one per `sync_meta.schema` version. Only append; a step
/// that ran is never edited.
const MIGRATIONS: &[&str] = &[
    // 1: op log, held-back ops, merged state, blob references and presence
    "CREATE TABLE sync_ops (
         origin BLOB NOT NULL,
         seq INTEGER NOT NULL,
         recording BLOB NOT NULL,
         op TEXT NOT NULL,
         PRIMARY KEY (origin, seq)
     ) WITHOUT ROWID;
     CREATE INDEX sync_ops_recording ON sync_ops(recording);
     CREATE TABLE sync_pending (
         origin BLOB NOT NULL,
         seq INTEGER NOT NULL,
         op TEXT NOT NULL,
         PRIMARY KEY (origin, seq)
     ) WITHOUT ROWID;
     CREATE TABLE sync_state (
         recording BLOB PRIMARY KEY,
         state TEXT NOT NULL
     ) WITHOUT ROWID;
     CREATE TABLE sync_blob_refs (
         hash BLOB NOT NULL,
         recording BLOB NOT NULL,
         size INTEGER NOT NULL,
         mime TEXT NOT NULL,
         PRIMARY KEY (hash, recording)
     ) WITHOUT ROWID;
     CREATE INDEX sync_blob_refs_recording ON sync_blob_refs(recording);
     CREATE TABLE sync_blobs (
         hash BLOB PRIMARY KEY,
         state TEXT NOT NULL
     ) WITHOUT ROWID;",
    // 2: recordings changed by peers whose projection is still to come
    "CREATE TABLE sync_unprojected (recording BLOB PRIMARY KEY) WITHOUT ROWID;",
];

/// Errors of [`SqliteStore`].
#[derive(Debug)]
pub enum SqliteError {
    Sql(rusqlite::Error),
    /// A stored op or state that does not parse.
    Json(serde_json::Error),
    /// A stored value of the wrong shape.
    Corrupt(&'static str),
}

impl std::fmt::Display for SqliteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SqliteError::Sql(e) => write!(f, "sync store: {e}"),
            SqliteError::Json(e) => write!(f, "sync store: bad JSON: {e}"),
            SqliteError::Corrupt(what) => write!(f, "sync store: corrupt {what}"),
        }
    }
}

impl std::error::Error for SqliteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SqliteError::Sql(e) => Some(e),
            SqliteError::Json(e) => Some(e),
            SqliteError::Corrupt(_) => None,
        }
    }
}

impl From<rusqlite::Error> for SqliteError {
    fn from(e: rusqlite::Error) -> Self {
        SqliteError::Sql(e)
    }
}

impl From<serde_json::Error> for SqliteError {
    fn from(e: serde_json::Error) -> Self {
        SqliteError::Json(e)
    }
}

type Result<T> = std::result::Result<T, SqliteError>;

/// The sync tables on one connection.
pub struct SqliteStore {
    db: Connection,
    /// Whether [`Store::mark_unprojected`] keeps marks (see
    /// [`SqliteStore::tracking_projection`]).
    track_projection: bool,
}

impl SqliteStore {
    /// Opens (or creates) the database file and its sync tables.
    pub fn open(path: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        Self::new(db)
    }

    /// A database that lives as long as the store (tests, a router's cache).
    pub fn open_in_memory() -> Result<Self> {
        Self::new(Connection::open_in_memory()?)
    }

    /// Uses an open connection, e.g. a second one on the archive's file;
    /// creates or migrates the sync tables.
    pub fn new(mut db: Connection) -> Result<Self> {
        // the content of a purged recording's ops is overwritten, not just
        // unlinked into free pages
        db.pragma_update(None, "secure_delete", true)?;
        db.execute_batch(SCHEMA)?;
        migrate(&mut db)?;
        Ok(Self { db, track_projection: false })
    }

    /// Keeps the marks of [`Store::mark_unprojected`]: for an owner that
    /// projects merged states into tables of its own and clears each mark
    /// once that is done. Without it nothing is marked.
    pub fn tracking_projection(mut self) -> Self {
        self.track_projection = true;
        self
    }

    pub fn connection(&self) -> &Connection {
        &self.db
    }

    pub fn into_connection(self) -> Connection {
        self.db
    }

    fn meta_value(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .prepare_cached("SELECT value FROM sync_meta WHERE key = ?1")?
            .query_row([key], |r| r.get(0))
            .optional()?)
    }

    fn set_meta_value(&self, key: &str, value: &str) -> Result<()> {
        self.db
            .prepare_cached("INSERT OR REPLACE INTO sync_meta (key, value) VALUES (?1, ?2)")?
            .execute([key, value])?;
        Ok(())
    }

    fn ops(&self, sql: &str, p: impl rusqlite::Params) -> Result<Vec<Op>> {
        let mut st = self.db.prepare_cached(sql)?;
        let rows = st.query_map(p, |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }
}

fn migrate(db: &mut Connection) -> Result<()> {
    let version: usize = db
        .query_row(
            "SELECT value FROM sync_meta WHERE key = 'schema'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|v| {
            v.parse()
                .map_err(|_| SqliteError::Corrupt("sync_meta.schema"))
        })
        .transpose()?
        .unwrap_or(0);
    for (i, step) in MIGRATIONS.iter().enumerate().skip(version) {
        let tx = db.transaction()?;
        tx.execute_batch(step)?;
        tx.execute(
            "INSERT OR REPLACE INTO sync_meta (key, value) VALUES ('schema', ?1)",
            [(i + 1).to_string()],
        )?;
        tx.commit()?;
    }
    Ok(())
}

/// SQLite integers are signed; seqs above `i64::MAX` never reach a store
/// ([`crate::replica::MAX_SEQ`]) and sizes that large do not exist.
fn int(v: u64) -> i64 {
    v.min(i64::MAX as u64) as i64
}

fn device(bytes: [u8; 16]) -> DeviceId {
    DeviceId::from_bytes(bytes)
}

fn blob_state_str(s: BlobState) -> &'static str {
    match s {
        BlobState::Present => "present",
        BlobState::Evicted => "evicted",
    }
}

impl Store for SqliteStore {
    type Error = SqliteError;

    fn begin(&mut self) -> Result<()> {
        self.db.execute_batch("BEGIN IMMEDIATE")?;
        Ok(())
    }

    fn commit(&mut self) -> Result<()> {
        self.db.execute_batch("COMMIT")?;
        Ok(())
    }

    fn rollback(&mut self) {
        if !self.db.is_autocommit() {
            let _ = self.db.execute_batch("ROLLBACK");
        }
    }

    fn meta(&self) -> Result<Option<Meta>> {
        let Some(dev) = self.meta_value("device")? else {
            return Ok(None);
        };
        let device = DeviceId::parse(&dev).map_err(|_| SqliteError::Corrupt("sync_meta.device"))?;
        let ms = self.meta_value("clock_ms")?.unwrap_or_default();
        let counter = self.meta_value("clock_counter")?.unwrap_or_default();
        // "<origin> <upto> <checked>"
        let retired = match self.meta_value("retired")? {
            None => None,
            Some(v) => {
                let corrupt = || SqliteError::Corrupt("sync_meta.retired");
                let mut parts = v.split(' ');
                let origin = DeviceId::parse(parts.next().unwrap_or_default()).map_err(|_| corrupt())?;
                let mut num = || parts.next().and_then(|p| p.parse::<u64>().ok()).ok_or_else(corrupt);
                let upto = num()?;
                Some(Retired { origin, upto, checked: num()? })
            }
        };
        Ok(Some(Meta {
            device,
            clock: (ms.parse().unwrap_or(0), counter.parse().unwrap_or(0)),
            retired,
        }))
    }

    fn set_meta(&mut self, meta: &Meta) -> Result<()> {
        self.set_meta_value("device", &meta.device.to_string())?;
        self.set_meta_value("clock_ms", &meta.clock.0.to_string())?;
        self.set_meta_value("clock_counter", &meta.clock.1.to_string())?;
        match meta.retired {
            Some(r) => self.set_meta_value("retired", &format!("{} {} {}", r.origin, r.upto, r.checked)),
            None => {
                self.db
                    .prepare_cached("DELETE FROM sync_meta WHERE key = 'retired'")?
                    .execute([])?;
                Ok(())
            }
        }
    }

    fn version_vector(&self) -> Result<VersionVector> {
        let mut st = self
            .db
            .prepare_cached("SELECT origin, max(seq) FROM sync_ops GROUP BY origin")?;
        let rows = st.query_map([], |r| Ok((device(r.get(0)?), r.get::<_, i64>(1)? as u64)))?;
        let mut vv = VersionVector::default();
        for row in rows {
            let (d, s) = row?;
            vv.0.insert(d, s);
        }
        Ok(vv)
    }

    fn append_op(&mut self, op: &Op) -> Result<()> {
        self.db
            .prepare_cached(
                "INSERT OR IGNORE INTO sync_ops (origin, seq, recording, op) VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![
                op.origin().as_bytes(),
                int(op.seq),
                op.recording.as_bytes(),
                serde_json::to_string(op)?
            ])?;
        Ok(())
    }

    fn ops_after(&self, origin: DeviceId, after: u64, limit: usize) -> Result<Vec<Op>> {
        self.ops(
            "SELECT op FROM sync_ops WHERE origin = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
            params![origin.as_bytes(), int(after), int(limit as u64)],
        )
    }

    fn truncate_origin(&mut self, origin: DeviceId, after: u64) -> Result<Vec<Op>> {
        let ops = self.ops(
            "SELECT op FROM sync_ops WHERE origin = ?1 AND seq > ?2 ORDER BY seq",
            params![origin.as_bytes(), int(after)],
        )?;
        self.db
            .prepare_cached("DELETE FROM sync_ops WHERE origin = ?1 AND seq > ?2")?
            .execute(params![origin.as_bytes(), int(after)])?;
        Ok(ops)
    }

    fn ops_of(&self, recording: Uid) -> Result<Vec<Op>> {
        self.ops(
            "SELECT op FROM sync_ops WHERE recording = ?1",
            [recording.as_bytes()],
        )
    }

    fn redact_recording(&mut self, recording: Uid) -> Result<()> {
        for op in self.ops_of(recording)? {
            if matches!(op.body, OpBody::Purged | OpBody::Redacted) {
                continue;
            }
            self.db
                .prepare_cached("UPDATE sync_ops SET op = ?3 WHERE origin = ?1 AND seq = ?2")?
                .execute(params![
                    op.origin().as_bytes(),
                    int(op.seq),
                    serde_json::to_string(&op.redacted())?
                ])?;
        }
        // held-back ops have no recording column; there are few of them
        let held = self.ops("SELECT op FROM sync_pending", [])?;
        for op in held {
            if op.recording != recording || matches!(op.body, OpBody::Purged | OpBody::Redacted) {
                continue;
            }
            self.db
                .prepare_cached("UPDATE sync_pending SET op = ?3 WHERE origin = ?1 AND seq = ?2")?
                .execute(params![
                    op.origin().as_bytes(),
                    int(op.seq),
                    serde_json::to_string(&op.redacted())?
                ])?;
        }
        Ok(())
    }

    fn pending(&self, origin: DeviceId, seq: u64) -> Result<Option<Op>> {
        Ok(self
            .ops(
                "SELECT op FROM sync_pending WHERE origin = ?1 AND seq = ?2",
                params![origin.as_bytes(), int(seq)],
            )?
            .pop())
    }

    fn put_pending(&mut self, op: &Op) -> Result<()> {
        self.db
            .prepare_cached(
                "INSERT OR IGNORE INTO sync_pending (origin, seq, op) VALUES (?1, ?2, ?3)",
            )?
            .execute(params![
                op.origin().as_bytes(),
                int(op.seq),
                serde_json::to_string(op)?
            ])?;
        Ok(())
    }

    fn take_pending(&mut self, origin: DeviceId, seq: u64) -> Result<Option<Op>> {
        let op: Option<String> = self
            .db
            .prepare_cached("DELETE FROM sync_pending WHERE origin = ?1 AND seq = ?2 RETURNING op")?
            .query_row(params![origin.as_bytes(), int(seq)], |r| r.get(0))
            .optional()?;
        Ok(op.map(|s| serde_json::from_str(&s)).transpose()?)
    }

    fn all_pending(&self) -> Result<Vec<Op>> {
        self.ops("SELECT op FROM sync_pending ORDER BY origin, seq", params![])
    }

    fn pending_count(&self) -> Result<u64> {
        Ok(self
            .db
            .prepare_cached("SELECT count(*) FROM sync_pending")?
            .query_row([], |r| r.get::<_, i64>(0))? as u64)
    }

    fn state(&self, recording: Uid) -> Result<Option<RecordingState>> {
        let s: Option<String> = self
            .db
            .prepare_cached("SELECT state FROM sync_state WHERE recording = ?1")?
            .query_row([recording.as_bytes()], |r| r.get(0))
            .optional()?;
        Ok(s.map(|s| serde_json::from_str(&s)).transpose()?)
    }

    fn put_state(&mut self, recording: Uid, state: &RecordingState) -> Result<()> {
        self.db
            .prepare_cached("INSERT OR REPLACE INTO sync_state (recording, state) VALUES (?1, ?2)")?
            .execute(params![recording.as_bytes(), serde_json::to_string(state)?])?;
        Ok(())
    }

    fn recordings(&self) -> Result<Vec<Uid>> {
        let mut st = self
            .db
            .prepare_cached("SELECT recording FROM sync_state ORDER BY recording")?;
        let rows = st.query_map([], |r| r.get::<_, [u8; 16]>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(Uid::from_bytes(row?));
        }
        Ok(out)
    }

    fn add_blob_ref(&mut self, recording: Uid, blob: &BlobRef) -> Result<()> {
        self.db
            .prepare_cached(
                "INSERT OR IGNORE INTO sync_blob_refs (hash, recording, size, mime) VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![blob.hash.0, recording.as_bytes(), int(blob.size), blob.mime])?;
        Ok(())
    }

    fn drop_blob_refs(&mut self, recording: Uid) -> Result<()> {
        self.db
            .prepare_cached("DELETE FROM sync_blob_refs WHERE recording = ?1")?
            .execute([recording.as_bytes()])?;
        Ok(())
    }

    fn blob_users(&self, hash: &BlobHash) -> Result<Vec<Uid>> {
        let mut st = self
            .db
            .prepare_cached("SELECT recording FROM sync_blob_refs WHERE hash = ?1 ORDER BY recording")?;
        let rows = st.query_map([hash.0], |r| r.get::<_, [u8; 16]>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(Uid::from_bytes(row?));
        }
        Ok(out)
    }

    fn blob_shared(&self, hash: &BlobHash) -> Result<bool> {
        let shadow = DeviceId::from_bytes([0; 16]).local_shadow();
        Ok(self
            .db
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM sync_blob_refs r JOIN sync_ops o ON o.recording = r.recording
                  WHERE r.hash = ?1 AND substr(o.origin, 1, 9) <> substr(?2, 1, 9))",
            )?
            .query_row(params![hash.0, shadow.as_bytes()], |r| r.get(0))?)
    }

    fn blob_state(&self, hash: &BlobHash) -> Result<Option<BlobState>> {
        let s: Option<String> = self
            .db
            .prepare_cached("SELECT state FROM sync_blobs WHERE hash = ?1")?
            .query_row([hash.0], |r| r.get(0))
            .optional()?;
        Ok(match s.as_deref() {
            None => None,
            Some("present") => Some(BlobState::Present),
            Some("evicted") => Some(BlobState::Evicted),
            Some(_) => return Err(SqliteError::Corrupt("sync_blobs.state")),
        })
    }

    fn set_blob_state(&mut self, hash: &BlobHash, state: Option<BlobState>) -> Result<()> {
        match state {
            Some(s) => self
                .db
                .prepare_cached("INSERT OR REPLACE INTO sync_blobs (hash, state) VALUES (?1, ?2)")?
                .execute(params![hash.0, blob_state_str(s)])?,
            None => self
                .db
                .prepare_cached("DELETE FROM sync_blobs WHERE hash = ?1")?
                .execute([hash.0])?,
        };
        Ok(())
    }

    fn missing_blobs(&self) -> Result<Vec<BlobRef>> {
        // one row per hash: the reference of the smallest recording id
        let mut st = self.db.prepare_cached(
            "SELECT r.hash, r.size, r.mime FROM sync_blob_refs r
             WHERE NOT EXISTS (SELECT 1 FROM sync_blobs b WHERE b.hash = r.hash)
               AND r.recording = (SELECT min(r2.recording) FROM sync_blob_refs r2 WHERE r2.hash = r.hash)
             ORDER BY r.hash",
        )?;
        let rows = st.query_map([], |r| {
            Ok(BlobRef {
                hash: BlobHash(r.get(0)?),
                size: r.get::<_, i64>(1)? as u64,
                mime: r.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn mark_unprojected(&mut self, recording: Uid) -> Result<()> {
        if self.track_projection {
            self.db
                .prepare_cached("INSERT OR IGNORE INTO sync_unprojected (recording) VALUES (?1)")?
                .execute([recording.as_bytes()])?;
        }
        Ok(())
    }

    fn unprojected(&self) -> Result<Vec<Uid>> {
        let mut st = self.db.prepare_cached("SELECT recording FROM sync_unprojected ORDER BY recording")?;
        let rows = st.query_map([], |r| r.get::<_, [u8; 16]>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(Uid::from_bytes(row?));
        }
        Ok(out)
    }

    fn clear_unprojected(&mut self, recording: Uid) -> Result<()> {
        self.db
            .prepare_cached("DELETE FROM sync_unprojected WHERE recording = ?1")?
            .execute([recording.as_bytes()])?;
        Ok(())
    }
}
