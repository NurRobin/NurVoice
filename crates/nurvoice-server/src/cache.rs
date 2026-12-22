//! The swarm cache: a router keeps ops and blobs until every device of
//! the swarm has them, so two devices that are never online at the same
//! time still sync through it.
//!
//! The cache is not a replica. It does not merge recordings; it keeps the
//! ops of each origin as a gap-free run above a floor (what was already
//! dropped), remembers each member's version vector from its last
//! `POST /v1/sync`, and drops what all members have
//! ([`VersionVector::common`]). A member's vector counts only up to what
//! the cache saw it hold (its own ops, ops it sent, ops the cache sent it),
//! and only a token paired with the member's device syncs as that member.
//! Blobs are dropped once every member holds
//! them: the origin of the op that references a blob holds it, and so does
//! a device that uploaded it completely or downloaded it to the end. The
//! cache never reads a blob, so end-to-end encrypted audio passes through
//! as ciphertext.
//!
//! A purge is passed on but nothing of the recording stays: its cached ops
//! become content-free stubs, later ops of it are stored as stubs, and its
//! audio is dropped unless another cached op still needs it.
//!
//! Limits: ops and blobs older than `max_age_ms`, and the oldest ones
//! beyond `max_bytes`, are dropped even when not every member has them; a
//! member that comes back after that gets them from another replica.
//! Everything is checked when something is written, never on a timer.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use nurvoice_node::{BoxFuture, Caller, SyncCaller, SyncStore};
use nurvoice_proto::api::{ApiError, ErrorCode};
use nurvoice_proto::sync::{
    BlobHash, DeviceId, Hlc, Op, OpBody, OpTip, SwarmDevice, SwarmStatus, SyncRequest, SyncResponse, Uid,
    VersionVector,
};
use rusqlite::{Connection, params};

use crate::blobs::FileBlobs;

#[derive(Clone, Debug)]
pub struct CacheConfig {
    /// Ops plus blobs, partial uploads included.
    pub max_bytes: u64,
    pub max_age_ms: u64,
    /// Most ops one sync answer carries (`more` says there is more).
    pub max_ops_per_round: usize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            max_bytes: 2 << 30,
            max_age_ms: 30 * 24 * 3600 * 1000,
            max_ops_per_round: 2000,
        }
    }
}

#[derive(Clone, Debug)]
struct OpMeta {
    hlc: Hlc,
    recording: Uid,
    /// Neither a purge nor a stub: there is something to redact.
    content: bool,
    bytes: u64,
    stored_ms: u64,
    blobs: Vec<BlobHash>,
}

#[derive(Default, Debug)]
struct OriginLog {
    /// Everything up to here was dropped (or never needed).
    floor: u64,
    ops: BTreeMap<u64, OpMeta>,
}

impl OriginLog {
    /// Highest seq of the gap-free run above the floor.
    fn top(&self) -> u64 {
        let mut s = self.floor;
        for k in self.ops.range(self.floor + 1..).map(|(k, _)| *k) {
            if k != s + 1 {
                break;
            }
            s = k;
        }
        s
    }
}

#[derive(Clone, Debug)]
struct Member {
    name: String,
    /// What the cache counts the member as holding: its own claim, but
    /// never above `credit`. Dropping goes by this.
    have: VersionVector,
    /// Per origin the top of what the member can be shown to hold: its
    /// own ops, the ops it sent, the ops the cache sent it, and what the
    /// cache dropped anyway.
    credit: VersionVector,
    last_seen_ms: u64,
}

impl Member {
    fn new(name: &str, last_seen_ms: u64) -> Self {
        Member {
            name: name.to_string(),
            have: VersionVector::default(),
            credit: VersionVector::default(),
            last_seen_ms,
        }
    }
}

/// Raises `credit` for `origin` through every seq of `seqs` that follows
/// on without a gap.
fn credit_run(credit: &mut VersionVector, origin: DeviceId, seqs: impl IntoIterator<Item = u64>) {
    let c = credit.0.entry(origin).or_insert(0);
    for s in seqs {
        if s == *c + 1 {
            *c = s;
        }
    }
}

struct State {
    db: Connection,
    origins: BTreeMap<DeviceId, OriginLog>,
    members: BTreeMap<DeviceId, Member>,
    holders: HashMap<BlobHash, BTreeSet<DeviceId>>,
    /// Recordings a purge was seen for; kept for good (a uid each), so an
    /// op that comes after the purge left the cache is still cut down.
    purged: HashSet<Uid>,
    op_bytes: u64,
}

pub struct Cache {
    device: DeviceId,
    cfg: CacheConfig,
    blobs: Arc<FileBlobs>,
    st: Mutex<State>,
    /// Counts rounds that brought new ops, for long polls.
    arrived: tokio::sync::watch::Sender<u64>,
}

impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cache")
            .field("device", &self.device)
            .finish_non_exhaustive()
    }
}

fn db_err(e: rusqlite::Error) -> ApiError {
    log::warn!("cache database: {e}");
    ApiError::new(ErrorCode::Internal, "the cache store failed")
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS cache_ops (
    origin TEXT NOT NULL, seq INTEGER NOT NULL, json TEXT NOT NULL,
    stored_ms INTEGER NOT NULL, PRIMARY KEY (origin, seq)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS cache_floor (origin TEXT PRIMARY KEY, seq INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS cache_members (
    device TEXT PRIMARY KEY, name TEXT NOT NULL, have TEXT NOT NULL,
    last_seen_ms INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS cache_holders (
    hash TEXT NOT NULL, device TEXT NOT NULL, PRIMARY KEY (hash, device)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS cache_purged (recording TEXT PRIMARY KEY);
";

impl Cache {
    /// Opens the cache database (`None`: in memory) next to `blobs`.
    pub fn open(
        path: Option<&Path>,
        device: DeviceId,
        blobs: Arc<FileBlobs>,
        cfg: CacheConfig,
    ) -> anyhow::Result<Self> {
        let db = match path {
            Some(p) => Connection::open(p)?,
            None => Connection::open_in_memory()?,
        };
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        db.execute_batch(SCHEMA)?;
        let has_credit = db
            .prepare("SELECT 1 FROM pragma_table_info('cache_members') WHERE name = 'credit'")?
            .exists([])?;
        if !has_credit {
            // members from before: their claim was all there was
            db.execute_batch("ALTER TABLE cache_members ADD COLUMN credit TEXT")?;
        }
        let st = State::load(db)?;
        Ok(Self {
            device,
            cfg,
            blobs,
            st: Mutex::new(st),
            arrived: tokio::sync::watch::Sender::new(0),
        })
    }
}

impl State {
    /// Everything the cache keeps in memory, from its tables.
    fn load(db: Connection) -> rusqlite::Result<Self> {
        let mut st = State {
            db,
            origins: BTreeMap::new(),
            members: BTreeMap::new(),
            holders: HashMap::new(),
            purged: HashSet::new(),
            op_bytes: 0,
        };
        st.fill()?;
        Ok(st)
    }

    fn fill(&mut self) -> rusqlite::Result<()> {
        let st = self;
        st.origins.clear();
        st.members.clear();
        st.holders.clear();
        st.purged.clear();
        st.op_bytes = 0;
        {
            let mut q = st.db.prepare("SELECT origin, seq FROM cache_floor")?;
            let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            for row in rows {
                let (o, s) = row?;
                if let Ok(o) = DeviceId::parse(&o) {
                    st.origins.entry(o).or_default().floor = s as u64;
                }
            }
            let mut q = st.db.prepare("SELECT json, stored_ms FROM cache_ops")?;
            let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            for row in rows {
                let (json, stored) = row?;
                let Ok(op) = serde_json::from_str::<Op>(&json) else {
                    log::warn!("cache: skipping an op this version cannot read");
                    continue;
                };
                st.op_bytes += json.len() as u64;
                st.origins
                    .entry(op.origin())
                    .or_default()
                    .ops
                    .insert(op.seq, OpMeta::of(&op, json.len() as u64, stored as u64));
            }
            let mut q = st
                .db
                .prepare("SELECT device, name, have, last_seen_ms, credit FROM cache_members")?;
            let rows = q.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })?;
            for row in rows {
                let (d, name, have, seen, credit) = row?;
                if let (Ok(d), Ok(have)) = (
                    DeviceId::parse(&d),
                    serde_json::from_str::<VersionVector>(&have),
                ) {
                    let credit = credit
                        .and_then(|c| serde_json::from_str(&c).ok())
                        .unwrap_or_else(|| have.clone());
                    st.members.insert(
                        d,
                        Member {
                            name,
                            have,
                            credit,
                            last_seen_ms: seen as u64,
                        },
                    );
                }
            }
            let mut q = st.db.prepare("SELECT recording FROM cache_purged")?;
            let rows = q.query_map([], |r| r.get::<_, String>(0))?;
            for row in rows {
                if let Ok(u) = Uid::parse(&row?) {
                    st.purged.insert(u);
                }
            }
            let mut q = st.db.prepare("SELECT hash, device FROM cache_holders")?;
            let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                let (h, d) = row?;
                if let (Ok(h), Ok(d)) = (BlobHash::parse(&h), DeviceId::parse(&d)) {
                    st.holders.entry(h).or_default().insert(d);
                }
            }
        }
        Ok(())
    }

    /// After a change whose transaction did not commit: memory as the
    /// tables are.
    fn reload(&mut self) {
        if let Err(e) = self.fill() {
            log::error!("cache: reloading after a failed round: {e}");
        }
    }
}

impl Cache {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn blobs(&self) -> &Arc<FileBlobs> {
        &self.blobs
    }

    /// Adds a device to the swarm before it ever synced (a paired device
    /// from the configuration). Nothing is dropped until it has synced.
    pub fn add_member(&self, device: DeviceId, name: &str) -> Result<(), ApiError> {
        let mut st = self.lock();
        if st.members.contains_key(&device) {
            return Ok(());
        }
        let m = Member::new(name, 0);
        save_member(&st.db, &device, &m).map_err(db_err)?;
        st.members.insert(device, m);
        Ok(())
    }

    /// Die Gerätedatei ist maßgeblich. Den Cache-Eintrag vorbereiten,
    /// aber vor dem atomaren Dateitausch weder veröffentlichen noch committen.
    pub(crate) fn with_new_member(&self, device: DeviceId, name: &str,
        persist: impl FnOnce() -> anyhow::Result<()>) -> anyhow::Result<()> {
        let mut st = self.lock();
        if st.members.contains_key(&device) { return persist(); }
        let member = Member::new(name, 0);
        let tx = st.db.transaction()?;
        save_member(&tx, &device, &member)?;
        persist()?;
        if let Err(e) = tx.commit() {
            // Die Kopplung ist bereits gespeichert. Beim Start stellt die
            // Gerätedatei diese abgeleitete Cache-Zeile wieder her.
            log::warn!("cache membership not persisted: {e}");
        }
        st.members.insert(device, member);
        Ok(())
    }

    /// Takes a device out of the swarm; what only it still lacked can go.
    pub fn remove_member(&self, device: &DeviceId, now_ms: u64) -> Result<bool, ApiError> {
        let mut st = self.lock();
        if st.members.remove(device).is_none() {
            return Ok(false);
        }
        st.db
            .execute(
                "DELETE FROM cache_members WHERE device = ?1",
                params![device.to_string()],
            )
            .map_err(db_err)?;
        self.prune(&mut st, now_ms)?;
        Ok(true)
    }

    /// The cache's own vector: per origin the top of its gap-free run.
    pub fn version_vector(&self) -> VersionVector {
        vector(&self.lock())
    }

    pub fn status(&self) -> SwarmStatus {
        let st = self.lock();
        SwarmStatus {
            devices: st
                .members
                .iter()
                .map(|(d, m)| SwarmDevice {
                    device: *d,
                    name: m.name.clone(),
                    have: m.have.clone(),
                    last_seen_ms: m.last_seen_ms,
                })
                .collect(),
            cached_ops: st.origins.values().map(|o| o.ops.len() as u64).sum(),
            cached_bytes: st.op_bytes + self.blobs.total_bytes(),
        }
    }

    /// `device` has the whole blob (uploaded or downloaded it to the end).
    pub fn blob_held(
        &self,
        hash: &BlobHash,
        device: DeviceId,
        now_ms: u64,
    ) -> Result<(), ApiError> {
        let mut st = self.lock();
        if st.holders.entry(*hash).or_default().insert(device) {
            st.db
                .execute(
                    "INSERT OR IGNORE INTO cache_holders (hash, device) VALUES (?1, ?2)",
                    params![hash.to_string(), device.to_string()],
                )
                .map_err(db_err)?;
        }
        self.prune(&mut st, now_ms)
    }

    /// Something was written to the blob directory: check the limits.
    pub fn blob_written(&self, now_ms: u64) -> Result<(), ApiError> {
        let mut st = self.lock();
        self.prune(&mut st, now_ms)
    }

    /// One `POST /v1/sync` round from swarm member `name`.
    pub fn sync_round(
        &self,
        name: &str,
        req: SyncRequest,
        now_ms: u64,
    ) -> Result<SyncResponse, ApiError> {
        let mut guard = self.lock();
        let st = &mut *guard;
        let (keys, more, new_ops, freed) = match self.take_in(st, name, &req, now_ms) {
            Ok(r) => r,
            Err(e) => {
                st.reload();
                return Err(e);
            }
        };
        // the audio of newly purged recordings, once that is committed
        for h in freed {
            self.blobs.remove(&h);
        }
        if new_ops > 0 {
            self.arrived.send_modify(|n| *n += 1);
        }

        let mut ops = Vec::with_capacity(keys.len());
        {
            let mut q = st
                .db
                .prepare_cached("SELECT json FROM cache_ops WHERE origin = ?1 AND seq = ?2")
                .map_err(db_err)?;
            for (origin, seq) in keys {
                let json: String = q
                    .query_row(params![origin.to_string(), seq as i64], |r| r.get(0))
                    .map_err(db_err)?;
                ops.push(serde_json::from_str::<Op>(&json).map_err(|e| {
                    log::warn!("cache: stored op unreadable: {e}");
                    ApiError::new(ErrorCode::Internal, "the cache store failed")
                })?);
            }
        }
        let want_blobs = self.wanted_from(st, &req.device);
        self.prune(st, now_ms)?;
        // the stamps where the member's log and the cache's meet, for the
        // member to notice a log of its own id that went apart
        let tips = st
            .origins
            .iter()
            .filter_map(|(o, log)| {
                let seq = log.top().min(req.have.get(o));
                log.ops.get(&seq).map(|m| OpTip { seq, hlc: m.hlc })
            })
            .collect();
        Ok(SyncResponse {
            timeline_clock_ms: None,
            device: self.device,
            have: vector(st),
            ops,
            more,
            want_blobs,
            tips,
        })
    }

    /// The part of a round that changes the cache: the member's ops, its
    /// vector, what goes out to it. One transaction; memory follows the
    /// tables as it goes, so the caller reloads it if this fails. Answers
    /// the ops to send, whether more wait, how many ops were new and the
    /// blobs a purge freed (deleted after the commit).
    #[allow(clippy::type_complexity)]
    fn take_in(
        &self,
        st: &mut State,
        name: &str,
        req: &SyncRequest,
        now_ms: u64,
    ) -> Result<(Vec<(DeviceId, u64)>, bool, usize, Vec<BlobHash>), ApiError> {
        let tx = st.db.transaction().map_err(db_err)?;
        let mut new_ops = 0usize;
        let mut newly_purged = Vec::new();
        for op in &req.ops {
            if op.body == OpBody::Purged && st.purged.insert(op.recording) {
                tx.execute(
                    "INSERT OR IGNORE INTO cache_purged (recording) VALUES (?1)",
                    params![op.recording.to_string()],
                )
                .map_err(db_err)?;
                newly_purged.push(op.recording);
            }
        }
        // Where the member's log of an origin has another op than the cache
        // under the same seq, the two went apart (a device restored from a
        // backup): what the member has from there on is not passed on.
        let mut apart: BTreeMap<DeviceId, u64> = BTreeMap::new();
        for op in &req.ops {
            if let Some(m) = st.origins.get(&op.origin()).and_then(|l| l.ops.get(&op.seq))
                && m.hlc != op.hlc
            {
                let s = apart.entry(op.origin()).or_insert(op.seq);
                *s = (*s).min(op.seq);
            }
        }
        // seqs the member sent, per origin: it holds those
        let mut sent: BTreeMap<DeviceId, BTreeSet<u64>> = BTreeMap::new();
        for op in &req.ops {
            let origin = op.origin();
            let log = st.origins.entry(origin).or_default();
            if op.seq == 0 || op.seq > i64::MAX as u64 {
                continue;
            }
            sent.entry(origin).or_default().insert(op.seq);
            if op.seq <= log.floor
                || log.ops.contains_key(&op.seq)
                || apart.get(&origin).is_some_and(|&s| op.seq > s)
            {
                continue;
            }
            let stub;
            let op = if op.body != OpBody::Purged && st.purged.contains(&op.recording) {
                stub = op.redacted();
                &stub
            } else {
                op
            };
            let json = serde_json::to_string(op).expect("ops serialize");
            tx.execute(
                "INSERT OR IGNORE INTO cache_ops (origin, seq, json, stored_ms) VALUES (?1, ?2, ?3, ?4)",
                params![origin.to_string(), op.seq as i64, json, now_ms as i64],
            )
            .map_err(db_err)?;
            let blobs: Vec<BlobHash> = op.body.blobs().map(|b| b.hash).collect();
            for h in &blobs {
                // the device that made the op has the blob
                if st.holders.entry(*h).or_default().insert(origin) {
                    tx.execute(
                        "INSERT OR IGNORE INTO cache_holders (hash, device) VALUES (?1, ?2)",
                        params![h.to_string(), origin.to_string()],
                    )
                    .map_err(db_err)?;
                }
            }
            st.op_bytes += json.len() as u64;
            new_ops += 1;
            log.ops.insert(
                op.seq,
                OpMeta {
                    blobs,
                    ..OpMeta::of(op, json.len() as u64, now_ms)
                },
            );
        }
        let mut freed = Vec::new();
        for rec in newly_purged {
            freed.extend(redact(&mut st.origins, &mut st.holders, &mut st.op_bytes, &tx, rec).map_err(db_err)?);
        }

        // The member's vector counts only as far as the cache can tell it
        // holds the ops: a claim above that would let the cache drop ops
        // the member never got. It is sent what lies between, again.
        let m = st
            .members
            .entry(req.device)
            .or_insert_with(|| Member::new(name, now_ms));
        m.name = name.to_string();
        m.last_seen_ms = now_ms;
        let own = req.have.get(&req.device);
        let c = m.credit.0.entry(req.device).or_insert(0);
        *c = (*c).max(own);
        for (o, log) in &st.origins {
            // what the cache dropped it can no longer hold back
            let c = m.credit.0.entry(*o).or_insert(0);
            *c = (*c).max(req.have.get(o).min(log.floor));
        }
        for (o, seqs) in &sent {
            credit_run(&mut m.credit, *o, seqs.iter().copied());
        }
        m.credit.0.retain(|_, s| *s > 0);
        m.have = VersionVector(
            req.have
                .0
                .iter()
                .map(|(o, &s)| (*o, s.min(m.credit.get(o))))
                .filter(|(_, s)| *s > 0)
                .collect(),
        );

        let limit = req
            .limit
            .map_or(self.cfg.max_ops_per_round, |l| {
                (l as usize).min(self.cfg.max_ops_per_round)
            })
            .max(1);
        let (keys, more) = ops_after(&st.origins, &m.have, limit);
        // what goes out now counts from the next round on; dropping still
        // waits for the member to claim it
        for (o, seq) in &keys {
            credit_run(&mut m.credit, *o, [*seq]);
        }
        save_member(&tx, &req.device, m).map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok((keys, more, new_ops, freed))
    }

    /// Blobs cached ops need that the cache lacks and `device` holds.
    fn wanted_from(&self, st: &State, device: &DeviceId) -> Vec<BlobHash> {
        let mut out = BTreeSet::new();
        for log in st.origins.values() {
            for meta in log.ops.values() {
                for h in &meta.blobs {
                    if !self.blobs.is_complete(h)
                        && st.holders.get(h).is_some_and(|s| s.contains(device))
                        && !held_by_all(st, h)
                    {
                        out.insert(*h);
                    }
                }
            }
        }
        out.into_iter().collect()
    }

    fn prune(&self, st: &mut State, now_ms: u64) -> Result<(), ApiError> {
        // ops every member has
        if !st.members.is_empty() {
            let common = VersionVector::common(st.members.values().map(|m| &m.have));
            let origins: Vec<DeviceId> = st.origins.keys().copied().collect();
            for o in origins {
                let log = &st.origins[&o];
                let mut upto = common.get(&o).min(log.top());
                // an op stays while the audio it references is neither here
                // nor on every device: it is what makes the cache ask the
                // holder for it (an upload that broke off goes on later).
                // Audio whose holder list went (on every device, or dropped
                // by a limit) holds nothing back.
                if upto > log.floor
                    && let Some((&seq, _)) = log.ops.range(log.floor + 1..=upto).find(|(_, m)| {
                    m.blobs.iter().any(|h| {
                        st.holders.contains_key(h) && !self.blobs.is_complete(h) && !held_by_all(st, h)
                    })
                }) {
                    upto = seq - 1;
                }
                if upto > log.floor {
                    drop_ops_upto(st, &o, upto).map_err(db_err)?;
                }
            }
        }
        // blobs every member holds, and holder lists nobody needs any more
        let referenced: HashSet<BlobHash> = st
            .origins
            .values()
            .flat_map(|l| l.ops.values().flat_map(|m| m.blobs.iter().copied()))
            .collect();
        let hashes: Vec<BlobHash> = st.holders.keys().copied().collect();
        for h in hashes {
            let done = held_by_all(st, &h);
            if done || (self.blobs.entry(&h).is_none() && !referenced.contains(&h)) {
                if done {
                    let freed = self.blobs.remove(&h);
                    if freed > 0 {
                        log::debug!("cache: blob {h} reached every device, {freed} bytes freed");
                    }
                }
                forget_holders(st, &h).map_err(db_err)?;
            }
        }
        // age
        let cutoff = now_ms.saturating_sub(self.cfg.max_age_ms);
        let origins: Vec<DeviceId> = st.origins.keys().copied().collect();
        for o in origins {
            while let Some((&seq, meta)) = st.origins[&o].ops.first_key_value()
                && meta.stored_ms < cutoff
            {
                log::info!("cache: op {o}/{seq} expired before every device had it");
                drop_ops_upto(st, &o, seq).map_err(db_err)?;
            }
        }
        for (h, e) in self.blobs.list() {
            if e.stored_ms < cutoff {
                log::info!("cache: blob {h} expired");
                self.blobs.remove(&h);
                forget_holders(st, &h).map_err(db_err)?;
            }
        }
        // size: oldest first
        while st.op_bytes + self.blobs.total_bytes() > self.cfg.max_bytes {
            let oldest_op = st
                .origins
                .iter()
                .filter_map(|(o, l)| l.ops.first_key_value().map(|(s, m)| (m.stored_ms, *o, *s)))
                .min();
            let oldest_blob = self
                .blobs
                .list()
                .into_iter()
                .map(|(h, e)| (e.stored_ms, h))
                .min();
            let op_first = match (oldest_op, oldest_blob) {
                (Some((t, ..)), Some((bt, _))) => t <= bt,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            if op_first {
                let (_, o, s) = oldest_op.expect("checked");
                log::warn!("cache: over its size limit, dropping op {o}/{s}");
                drop_ops_upto(st, &o, s).map_err(db_err)?;
            } else {
                let (_, h) = oldest_blob.expect("checked");
                log::warn!("cache: over its size limit, dropping blob {h}");
                self.blobs.remove(&h);
                forget_holders(st, &h).map_err(db_err)?;
            }
        }
        Ok(())
    }
}

impl OpMeta {
    fn of(op: &Op, bytes: u64, stored_ms: u64) -> Self {
        OpMeta {
            hlc: op.hlc,
            recording: op.recording,
            content: !matches!(op.body, OpBody::Purged | OpBody::Redacted),
            bytes,
            stored_ms,
            blobs: op.body.blobs().map(|b| b.hash).collect(),
        }
    }
}

/// Cuts the cached ops of a purged recording down to stubs and forgets the
/// audio no other cached op references; answers those blobs, whose files
/// the caller deletes once this is committed.
fn redact(
    origins: &mut BTreeMap<DeviceId, OriginLog>,
    holders: &mut HashMap<BlobHash, BTreeSet<DeviceId>>,
    op_bytes: &mut u64,
    db: &Connection,
    rec: Uid,
) -> rusqlite::Result<Vec<BlobHash>> {
    let mut freed: BTreeSet<BlobHash> = BTreeSet::new();
    for (origin, log) in origins.iter_mut() {
        for (seq, meta) in log.ops.iter_mut() {
            if meta.recording != rec || !meta.content {
                continue;
            }
            let json: String = db.query_row(
                "SELECT json FROM cache_ops WHERE origin = ?1 AND seq = ?2",
                params![origin.to_string(), *seq as i64],
                |r| r.get(0),
            )?;
            let Ok(op) = serde_json::from_str::<Op>(&json) else {
                continue;
            };
            let stub = serde_json::to_string(&op.redacted()).expect("ops serialize");
            db.execute(
                "UPDATE cache_ops SET json = ?3 WHERE origin = ?1 AND seq = ?2",
                params![origin.to_string(), *seq as i64, stub],
            )?;
            *op_bytes = *op_bytes - meta.bytes + stub.len() as u64;
            meta.bytes = stub.len() as u64;
            meta.content = false;
            freed.extend(std::mem::take(&mut meta.blobs));
        }
    }
    let still: HashSet<BlobHash> = origins
        .values()
        .flat_map(|l| l.ops.values().flat_map(|m| m.blobs.iter().copied()))
        .collect();
    let mut gone = Vec::new();
    for h in freed.into_iter().filter(|h| !still.contains(h)) {
        holders.remove(&h);
        db.execute("DELETE FROM cache_holders WHERE hash = ?1", params![h.to_string()])?;
        gone.push(h);
    }
    Ok(gone)
}

fn vector(st: &State) -> VersionVector {
    VersionVector(
        st.origins
            .iter()
            .map(|(o, l)| (*o, l.top()))
            .filter(|(_, s)| *s > 0)
            .collect(),
    )
}

fn held_by_all(st: &State, h: &BlobHash) -> bool {
    !st.members.is_empty()
        && st
            .holders
            .get(h)
            .is_some_and(|set| st.members.keys().all(|d| set.contains(d)))
}

fn save_member(db: &Connection, d: &DeviceId, m: &Member) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO cache_members (device, name, have, last_seen_ms, credit)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(device) DO UPDATE SET name = ?2, have = ?3, last_seen_ms = ?4, credit = ?5",
        params![
            d.to_string(),
            m.name,
            serde_json::to_string(&m.have).expect("vector serializes"),
            m.last_seen_ms as i64,
            serde_json::to_string(&m.credit).expect("vector serializes"),
        ],
    )?;
    Ok(())
}

fn forget_holders(st: &mut State, h: &BlobHash) -> rusqlite::Result<()> {
    st.holders.remove(h);
    st.db.execute(
        "DELETE FROM cache_holders WHERE hash = ?1",
        params![h.to_string()],
    )?;
    Ok(())
}

/// Drops the ops of `origin` up to `upto` and raises its floor there.
fn drop_ops_upto(st: &mut State, origin: &DeviceId, upto: u64) -> rusqlite::Result<()> {
    let log = st.origins.get_mut(origin).expect("origin exists");
    let keep = log.ops.split_off(&(upto + 1));
    let gone = std::mem::replace(&mut log.ops, keep);
    st.op_bytes -= gone.values().map(|m| m.bytes).sum::<u64>();
    log.floor = log.floor.max(upto);
    let o = origin.to_string();
    st.db.execute(
        "DELETE FROM cache_ops WHERE origin = ?1 AND seq <= ?2",
        params![o, upto as i64],
    )?;
    st.db.execute(
        "INSERT INTO cache_floor (origin, seq) VALUES (?1, ?2)
         ON CONFLICT(origin) DO UPDATE SET seq = ?2",
        params![o, log.floor as i64],
    )?;
    Ok(())
}

/// The ops a peer with vector `have` lacks: per origin the gap-free run
/// above what it has, interleaved by hlc, at most `limit`.
fn ops_after(
    origins: &BTreeMap<DeviceId, OriginLog>,
    have: &VersionVector,
    limit: usize,
) -> (Vec<(DeviceId, u64)>, bool) {
    let mut ranges = BTreeMap::new();
    let mut heap = BinaryHeap::new();
    for (o, log) in origins {
        let from = have.get(o).max(log.floor) + 1;
        let top = log.top();
        if from <= top {
            ranges.insert(*o, top);
            heap.push(Reverse((log.ops[&from].hlc, *o, from)));
        }
    }
    let mut out = Vec::new();
    while let Some(Reverse((_, o, seq))) = heap.pop() {
        if out.len() == limit {
            return (out, true);
        }
        out.push((o, seq));
        if seq < ranges[&o] {
            heap.push(Reverse((origins[&o].ops[&(seq + 1)].hlc, o, seq + 1)));
        }
    }
    (out, false)
}

/// The cache as the node's sync store.
#[derive(Clone, Debug)]
pub struct CacheSync(pub Arc<Cache>);

impl SyncStore for CacheSync {
    fn sync<'a>(
        &'a self,
        from: &'a SyncCaller,
        req: SyncRequest,
    ) -> BoxFuture<'a, Result<SyncResponse, ApiError>> {
        // a member is a device: only a token paired with the request's
        // device (or the local user) syncs, so no token can stand in for
        // another device or add one
        let name = match &from.caller {
            Caller::Local => Ok("local".to_string()),
            Caller::Client(c) if c.device == Some(req.device) => Ok(c.id.clone()),
            Caller::Client(_) => Err(ApiError::new(
                ErrorCode::Forbidden,
                "the cache syncs only with the device paired to the token",
            )),
        };
        let cache = self.0.clone();
        Box::pin(async move {
            let name = name?;
            tokio::task::spawn_blocking(move || {
                cache.sync_round(&name, req, nurvoice_sync::now_ms())
            })
            .await
            .unwrap_or_else(|e| {
                log::warn!("cache round panicked: {e}");
                Err(ApiError::new(ErrorCode::Internal, "the sync round failed"))
            })
        })
    }

    fn arrivals(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.0.arrived.subscribe())
    }
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;
