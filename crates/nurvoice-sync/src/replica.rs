//! [`Replica`]: one device's copy of the synced archive.
//!
//! It stamps local changes as ops, takes in ops from peers in any order and
//! any number of times, keeps the merged [`RecordingState`] of each recording
//! current, and answers what a peer lacks. Time comes in as an argument
//! (`wall_ms`, Unix milliseconds) so the engine never reads a clock or wakes
//! up by itself; [`now_ms`] is the usual source.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use nurvoice_proto::sync::{
    BlobHash, BlobRef, DeviceId, Field, Hlc, HlcClock, MAX_CLOCK_SKEW_MS, Op, OpBody, OpTip,
    RecordingKind, SyncRequest, SyncResponse, TrackRole, Uid, VersionVector,
};

use crate::state::RecordingState;
use crate::store::{BlobState, Meta, Retired, Store};

/// Highest `seq` taken in; higher ones are rejected, so a store can keep
/// seqs as signed 64-bit integers.
pub const MAX_SEQ: u64 = i64::MAX as u64;

/// How far ahead of the local wall clock an op may be stamped and still
/// wait with the held-back ops (ops up to [`MAX_CLOCK_SKEW_MS`] ahead are
/// merged at once). One further ahead is rejected, not held: as the first
/// copy of its seq it would otherwise block the origin's log until that time
/// comes. A peer offers it again later.
pub const MAX_HOLD_AHEAD_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// How many seqs past what is merged an origin's op may lie. Bounds the
/// held-back ops per origin.
pub const MAX_SEQ_GAP: u64 = 1 << 16;

/// Most ops one sync answer carries, whatever limit the request names (or
/// none); `more` tells the peer to ask again. Bounds what one request makes
/// the answering side read and hold.
pub const MAX_SYNC_OPS: usize = 10_000;

/// Unix time in milliseconds from the system clock.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The uid of what transcription job `job` files into a collection
/// (`label`: "recording", "track0", "transcript"): the same on every node
/// that runs the job, so a job filed twice (a router moved it to another
/// node while the first still ran) merges into one. Keeps the job id's
/// time, so it sorts like a UUIDv7.
#[cfg(feature = "hash")]
pub fn job_uid(job: Uid, label: &str) -> Uid {
    let mut seed = Vec::with_capacity(16 + label.len());
    seed.extend_from_slice(job.as_bytes());
    seed.extend_from_slice(label.as_bytes());
    let h = BlobHash::of(&seed).0;
    let mut b = [0u8; 16];
    b[..6].copy_from_slice(&job.as_bytes()[..6]);
    b[6..].copy_from_slice(&h[..10]);
    b[6] = 0x70 | (b[6] & 0x0f);
    b[8] = 0x80 | (b[8] & 0x3f);
    Uid::from_bytes(b)
}

/// What [`Replica::receive`] did with a batch.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct ApplyReport {
    /// Ops new to this replica and merged (including held-back ones that
    /// could now follow).
    pub applied: u64,
    /// Ops it had already.
    pub duplicates: u64,
    /// Ops waiting in the store after this batch because an earlier op of
    /// the same origin is still missing (from this batch or earlier ones).
    pub waiting: u64,
    /// Ops that cannot be valid (`seq` 0 or above [`MAX_SEQ`]), stamped
    /// more than [`MAX_HOLD_AHEAD_MS`] ahead, or more than [`MAX_SEQ_GAP`]
    /// past what is merged of their origin.
    pub rejected: u64,
    /// Redacted stubs of a recording that is not purged here: they wait
    /// (with the ops behind them) until the purge or the op's real content
    /// arrives, so a stub cannot take the place of content.
    pub unconfirmed_stubs: u64,
    /// Ops under an `(origin, seq)` this replica already holds (in the log
    /// or held back) with other content: not taken in, the copy held first
    /// stays. The sender's later ops of that origin are not taken in either,
    /// nor ops of an origin whose [`OpTip`] differs from the op here: they
    /// continue another log. Honest replicas send these only after a device
    /// was restored from a backup, until it took a new id.
    pub conflicting: u64,
    /// Ops stamped more than [`MAX_CLOCK_SKEW_MS`] ahead of the local wall
    /// clock: not taken in for now (later ops of their origin wait behind
    /// them); peers offer them again in later rounds, and once the local
    /// clock is close enough they are merged.
    pub clock_skewed: u64,
    /// Ops this replica had made under its retired device id that a peer
    /// holds with other content (see [`Replica::rotated_from`]): stamped
    /// anew under the current id.
    pub reissued: u64,
    /// The peer knew more ops of this replica's device id than the replica
    /// itself, or another op at a seq both hold (a restore from a backup or
    /// a copied device): it stamps with a new id from now on; this is the
    /// old one.
    pub rotated_from: Option<DeviceId>,
    /// Recordings whose state changed, for views to refresh.
    pub changed: BTreeSet<Uid>,
}

impl ApplyReport {
    /// True if something in the batch could not be taken in as it is:
    /// worth a line in the log.
    pub fn has_trouble(&self) -> bool {
        self.rejected > 0
            || self.unconfirmed_stubs > 0
            || self.conflicting > 0
            || self.clock_skewed > 0
            || self.reissued > 0
            || self.rotated_from.is_some()
    }

    /// Sums up a later batch into this report (`waiting` is the later one's).
    pub fn add(&mut self, other: ApplyReport) {
        self.reissued += other.reissued;
        self.rotated_from = self.rotated_from.or(other.rotated_from);
        self.applied += other.applied;
        self.duplicates += other.duplicates;
        self.waiting = other.waiting;
        self.rejected += other.rejected;
        self.conflicting += other.conflicting;
        self.clock_skewed += other.clock_skewed;
        self.unconfirmed_stubs += other.unconfirmed_stubs;
        self.changed.extend(other.changed);
    }
}

/// The sync engine of one device over a [`Store`].
pub struct Replica<S: Store> {
    store: S,
    clock: HlcClock,
    retired: Option<Retired>,
    /// Recordings this device keeps to itself: their ops are stamped under
    /// the device's local shadow origin, which is never offered to a peer.
    local_only: BTreeSet<Uid>,
}

impl<S: Store> Replica<S> {
    /// Opens the replica kept in `store`; an empty store gets a new random
    /// device id.
    pub fn open(store: S) -> Result<Self, S::Error> {
        Self::open_as(store, DeviceId::new)
    }

    /// Like [`Replica::open`], with the id an empty store should get.
    pub fn open_with_device(store: S, device: DeviceId) -> Result<Self, S::Error> {
        Self::open_as(store, || device)
    }

    fn open_as(mut store: S, new_device: impl FnOnce() -> DeviceId) -> Result<Self, S::Error> {
        let meta = match store.meta()? {
            Some(m) => m,
            None => {
                let m = Meta {
                    device: new_device(),
                    clock: (0, 0),
                    retired: None,
                };
                store.set_meta(&m)?;
                m
            }
        };
        let mut clock = HlcClock::new(meta.device);
        clock.last = meta.clock;
        Ok(Self {
            store,
            clock,
            retired: meta.retired,
            local_only: BTreeSet::new(),
        })
    }

    pub fn device(&self) -> DeviceId {
        self.clock.device
    }

    pub fn clock(&self) -> &HlcClock {
        &self.clock
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    /// Direct access, e.g. to the SQLite connection; changing the sync
    /// tables behind the engine's back breaks its invariants.
    pub fn store_mut(&mut self) -> &mut S {
        &mut self.store
    }

    pub fn into_store(self) -> S {
        self.store
    }

    /// Runs `f` between `begin` and `commit`; rolls back on error.
    fn atomically<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, S::Error>,
    ) -> Result<T, S::Error> {
        self.store.begin()?;
        let (clock, retired) = (self.clock, self.retired);
        match f(self).and_then(|v| {
            self.store.set_meta(&Meta {
                device: self.clock.device,
                clock: self.clock.last,
                retired: self.retired,
            })?;
            self.store.commit()?;
            Ok(v)
        }) {
            Ok(v) => Ok(v),
            Err(e) => {
                self.store.rollback();
                self.clock = clock;
                self.retired = retired;
                Err(e)
            }
        }
    }

    // --- reading -------------------------------------------------------------

    /// What this replica tells peers it holds. While ops of a retired
    /// device id are compared ([`Replica::rotated_from`]), only those found
    /// equal to the peers' copies count, so the peers send the rest again.
    pub fn version_vector(&self) -> Result<VersionVector, S::Error> {
        let mut vv = self.store.version_vector()?;
        // what is kept local does not exist for a peer
        vv.0.retain(|d, _| !d.is_local_shadow());
        if let Some(r) = self.retired {
            if r.checked == 0 {
                vv.0.remove(&r.origin);
            } else {
                vv.0.insert(r.origin, r.checked);
            }
        }
        Ok(vv)
    }

    /// The device id this replica stamped with before a peer showed that a
    /// restored or copied database had reused it, while its ops of that id
    /// are still being compared with the peers' copies.
    pub fn rotated_from(&self) -> Option<DeviceId> {
        self.retired.map(|r| r.origin)
    }

    /// The merged state of a recording, if any op of it arrived.
    pub fn recording(&self, recording: Uid) -> Result<Option<RecordingState>, S::Error> {
        self.store.state(recording)
    }

    /// Every recording known here, sorted by id.
    pub fn recordings(&self) -> Result<Vec<Uid>, S::Error> {
        self.store.recordings()
    }

    /// Recordings that peers changed and whose projection the store's owner
    /// has not confirmed with [`Replica::projected`] (only stores that keep
    /// such marks answer anything).
    pub fn unprojected(&self) -> Result<Vec<Uid>, S::Error> {
        self.store.unprojected()
    }

    /// The owner's view of `recording` shows its merged state now.
    pub fn projected(&mut self, recording: Uid) -> Result<(), S::Error> {
        self.store.clear_unprojected(recording)
    }

    /// Ops held back because of a gap.
    pub fn pending_count(&self) -> Result<u64, S::Error> {
        self.store.pending_count()
    }

    /// The ops a peer with vector `have` lacks, at most `limit` (all if
    /// `None`), and whether more are left. Per origin they come in `seq`
    /// order without gaps; origins are interleaved by stamp.
    ///
    /// A redacted stub only counts at the peer once the purge of its
    /// recording is at hand there. That purge may lie any number of ops
    /// further on, so with the first stub of a recording its purge comes
    /// along out of order, unless the peer holds it already. These go
    /// beyond `limit`: at most one per recording.
    pub fn ops_since(
        &self,
        have: &VersionVector,
        limit: Option<usize>,
    ) -> Result<(Vec<Op>, bool), S::Error> {
        let limit = limit.unwrap_or(usize::MAX);
        let mine = self.version_vector()?;
        let mut total: u64 = 0;
        let mut queues = Vec::new();
        for (&origin, &seq) in &mine.0 {
            let theirs = have.get(&origin);
            if seq > theirs {
                total += seq - theirs;
                let lacking = usize::try_from(seq - theirs).unwrap_or(usize::MAX);
                queues.push(
                    self.store
                        .ops_after(origin, theirs, limit.min(lacking))?
                        .into_iter()
                        .peekable(),
                );
            }
        }
        let mut out = Vec::new();
        let mut taken = 0usize;
        // purges sent ahead, and recordings whose stubs were looked at
        let mut ahead: BTreeSet<(DeviceId, u64)> = BTreeSet::new();
        let mut proven: BTreeSet<Uid> = BTreeSet::new();
        while taken < limit {
            let next = queues
                .iter_mut()
                .enumerate()
                .filter_map(|(i, q)| q.peek().map(|o| (o.hlc, i)))
                .min();
            let Some((_, i)) = next else { break };
            let Some(op) = queues[i].next() else { break };
            taken += 1;
            if ahead.contains(&(op.origin(), op.seq)) {
                continue;
            }
            if op.body == OpBody::Purged {
                proven.insert(op.recording);
            } else if op.body == OpBody::Redacted
                && proven.insert(op.recording)
                && let Some(purge) = self.purge_of(op.recording)?
                && !have.contains(&purge)
            {
                ahead.insert((purge.origin(), purge.seq));
                out.push(purge);
            }
            out.push(op);
        }
        let more = (taken as u64) < total;
        Ok((out, more))
    }

    /// A purge of `recording` this replica holds, in the log or held back.
    fn purge_of(&self, recording: Uid) -> Result<Option<Op>, S::Error> {
        let logged = self
            .store
            .ops_of(recording)?
            .into_iter()
            .filter(|o| o.body == OpBody::Purged)
            .min_by_key(|o| o.hlc);
        if logged.is_some() {
            return Ok(logged);
        }
        Ok(self
            .store
            .all_pending()?
            .into_iter()
            .filter(|o| o.recording == recording && o.body == OpBody::Purged)
            .min_by_key(|o| o.hlc))
    }

    /// Blobs that ops reference and this device neither has nor evicted, one
    /// per hash.
    pub fn missing_blobs(&self) -> Result<Vec<BlobRef>, S::Error> {
        self.store.missing_blobs()
    }

    pub fn blob_state(&self, hash: &BlobHash) -> Result<Option<BlobState>, S::Error> {
        self.store.blob_state(hash)
    }

    /// The recordings (not purged) whose ops name the blob: before its
    /// bytes are deleted along with one of them, whether others still
    /// need them.
    pub fn blob_users(&self, hash: &BlobHash) -> Result<Vec<Uid>, S::Error> {
        self.store.blob_users(hash)
    }

    /// Whether a recording that is not kept local names the blob: only then
    /// may its bytes go to another device, or be taken from one.
    pub fn blob_shared(&self, hash: &BlobHash) -> Result<bool, S::Error> {
        self.store.blob_shared(hash)
    }

    /// The bytes of a blob are stored on this device now.
    pub fn blob_stored(&mut self, hash: &BlobHash) -> Result<(), S::Error> {
        self.store.set_blob_state(hash, Some(BlobState::Present))
    }

    /// The bytes were removed on purpose and should not be fetched again
    /// unasked. Local only; makes no op.
    pub fn blob_evicted(&mut self, hash: &BlobHash) -> Result<(), S::Error> {
        self.store.set_blob_state(hash, Some(BlobState::Evicted))
    }

    /// The bytes are gone (lost, or wanted back after an eviction); the blob
    /// counts as missing again if an op references it.
    pub fn blob_lost(&mut self, hash: &BlobHash) -> Result<(), S::Error> {
        self.store.set_blob_state(hash, None)
    }

    // --- what stays on this device ---------------------------------------------

    /// Declares the recordings that stay on this device. Their ops (made
    /// from now on) go under the shadow origin and no peer is ever offered
    /// them; ops already in the shared log stay as they are.
    pub fn set_local_only(&mut self, uids: impl IntoIterator<Item = Uid>) {
        self.local_only = uids.into_iter().collect();
    }

    /// Keeps `recording` to this device (or stops doing so for later ops).
    pub fn keep_local(&mut self, recording: Uid, local: bool) {
        if local {
            self.local_only.insert(recording);
        } else {
            self.local_only.remove(&recording);
        }
    }

    pub fn is_kept_local(&self, recording: &Uid) -> bool {
        self.local_only.contains(recording)
    }

    /// The origin this device stamps `recording` with. A uid purged in the
    /// shadow log stays there for good: a late op of it in the shared log
    /// would tell the others of it and wait at them for a purge that is not
    /// theirs to see.
    fn origin_for(&self, recording: Uid) -> Result<DeviceId, S::Error> {
        let kept = self.local_only.contains(&recording)
            || (self.store.state(recording)?.is_some_and(|s| s.is_purged())
                && self.purge_of(recording)?.is_some_and(|p| p.origin().is_local_shadow()));
        Ok(if kept { self.device().local_shadow() } else { self.device() })
    }

    /// True when the first op of `recording` came from this device (shared
    /// or shadow log): it is this device's to give out or keep back.
    pub fn made_here(&self, recording: Uid) -> Result<bool, S::Error> {
        let me = self.device();
        Ok(self
            .store
            .ops_of(recording)?
            .iter()
            .find(|o| matches!(o.body, OpBody::RecordingCreated { .. }))
            .is_some_and(|o| o.origin() == me || o.origin().is_local_shadow()))
    }

    /// Moves a recording made here between the shared and the shadow log:
    /// its content is stated anew under a fresh uid, with fresh stamps in
    /// the old order, and the old uid is purged in the log it was in. For a
    /// shared one that purge reaches the other devices; the fresh copy never
    /// does. `also` runs in the same transaction, for the owner's own tables.
    /// `None`: not made here, purged, or in that log already.
    pub fn move_recording(
        &mut self,
        recording: Uid,
        local: bool,
        wall_ms: u64,
        also: impl FnOnce(&mut S, Uid) -> Result<(), S::Error>,
    ) -> Result<Option<Uid>, S::Error> {
        let mut ops = self.store.ops_of(recording)?;
        let was_local = |o: &Op| o.origin().is_local_shadow();
        if !self.made_here(recording)?
            || ops.iter().any(|o| o.body == OpBody::Purged)
            || ops.iter().all(was_local) == local
        {
            return Ok(None);
        }
        ops.sort_by_key(|o| o.hlc);
        let fresh = Uid::new();
        let (shared, shadow) = (self.device(), self.device().local_shadow());
        let (from, to) = if local { (shared, shadow) } else { (shadow, shared) };
        self.atomically(|r| {
            let logs = r.store.version_vector()?;
            let mut renamed = BTreeMap::new();
            for (seq, op) in (logs.get(&to) + 1..).zip(ops) {
                let hlc = Hlc { device: to, ..r.clock.now(wall_ms) };
                let body = rename_stamps(op.body, &renamed);
                renamed.insert(op.hlc, hlc);
                r.apply_new(&Op { seq, hlc, recording: fresh, body })?;
            }
            let hlc = Hlc { device: from, ..r.clock.now(wall_ms) };
            r.apply_new(&Op { seq: logs.get(&from) + 1, hlc, recording, body: OpBody::Purged })?;
            also(&mut r.store, fresh)
        })?;
        self.keep_local(recording, false);
        self.keep_local(fresh, local);
        Ok(Some(fresh))
    }

    // --- local changes -------------------------------------------------------

    /// Records a local change: stamps it, appends it to the log and merges
    /// it. A local [`OpBody::TrackAdded`] marks its blob as present, since
    /// this device produced it.
    pub fn record(&mut self, recording: Uid, body: OpBody, wall_ms: u64) -> Result<Op, S::Error> {
        self.record_after(recording, body, wall_ms, None)
    }

    /// `record` with a stamp above `floor` even when the clock is behind it:
    /// for ops that name a stamp they replace, which has to be older.
    fn record_after(
        &mut self,
        recording: Uid,
        body: OpBody,
        wall_ms: u64,
        floor: Option<Hlc>,
    ) -> Result<Op, S::Error> {
        self.atomically(|r| {
            let origin = r.origin_for(recording)?;
            let seq = r.store.version_vector()?.get(&origin) + 1;
            let mut hlc = r.clock.now(wall_ms);
            hlc.device = origin;
            if let Some(f) = floor.filter(|f| *f >= hlc) {
                // the value the editor replaces carries a stamp from a clock
                // too far ahead to follow: this op goes just above that one
                // alone, the clock itself stays
                hlc = match f.counter.checked_add(1) {
                    Some(c) => Hlc { ms: f.ms, counter: c, device: origin },
                    None => Hlc { ms: f.ms + 1, counter: 0, device: origin },
                };
            }
            let op = Op {
                seq,
                hlc,
                recording,
                body,
            };
            r.apply_new(&op)?;
            for blob in op.body.blobs() {
                r.store
                    .set_blob_state(&blob.hash, Some(BlobState::Present))?;
            }
            Ok(op)
        })
    }

    /// Creates a recording with a fresh id.
    pub fn create_recording(
        &mut self,
        kind: RecordingKind,
        started_ms: u64,
        duration_ms: u64,
        source: Option<String>,
        wall_ms: u64,
    ) -> Result<(Uid, Op), S::Error> {
        let id = Uid::new();
        let op = self.record(
            id,
            OpBody::RecordingCreated {
                kind,
                started_ms,
                duration_ms,
                language: None,
                source,
            },
            wall_ms,
        )?;
        Ok((id, op))
    }

    /// Adds an audio track whose bytes this device holds.
    pub fn add_track(
        &mut self,
        recording: Uid,
        blob: BlobRef,
        role: TrackRole,
        offset_ms: i64,
        wall_ms: u64,
    ) -> Result<(Uid, Op), S::Error> {
        let track = Uid::new();
        let op = self.record(
            recording,
            OpBody::TrackAdded {
                track,
                blob,
                role,
                offset_ms,
                label: None,
            },
            wall_ms,
        )?;
        Ok((track, op))
    }

    /// Sets a field as an editor that saw the value shown now. For notes the
    /// shown version is superseded and conflict versions stay; use
    /// [`Replica::resolve_notes`] to replace them all.
    pub fn set_field(
        &mut self,
        recording: Uid,
        field: Field,
        value: Option<String>,
        wall_ms: u64,
    ) -> Result<Op, S::Error> {
        let state = self.state_or_default(recording)?;
        let (supersedes, floor) = match field {
            Field::UserNotes => {
                let shown = state.field_hlc(&Field::UserNotes);
                (shown.into_iter().collect(), shown)
            }
            // a local edit replaces the value shown, even one stamped by a
            // peer whose clock runs ahead
            _ => (Vec::new(), state.field_hlc(&field)),
        };
        self.record_after(
            recording,
            OpBody::FieldSet {
                field,
                value,
                supersedes,
            },
            wall_ms,
            floor,
        )
    }

    /// Sets the notes as an editor that started from the text `seen`: only
    /// versions with that text are superseded (blanks around it do not
    /// count; `None` and empty are the same). A version another device wrote
    /// meanwhile stays as a conflict version beside the new one.
    pub fn set_notes_seen(
        &mut self,
        recording: Uid,
        value: Option<String>,
        seen: Option<&str>,
        wall_ms: u64,
    ) -> Result<Op, S::Error> {
        let seen = seen.map(str::trim).unwrap_or_default();
        let supersedes: Vec<Hlc> = self
            .state_or_default(recording)?
            .notes
            .values
            .iter()
            .filter(|(_, v)| v.as_deref().map(str::trim).unwrap_or_default() == seen)
            .map(|(h, _)| *h)
            .collect();
        let floor = supersedes.iter().max().copied();
        self.record_after(
            recording,
            OpBody::FieldSet {
                field: Field::UserNotes,
                value,
                supersedes,
            },
            wall_ms,
            floor,
        )
    }

    /// Sets the notes and closes every conflict version.
    pub fn resolve_notes(
        &mut self,
        recording: Uid,
        value: Option<String>,
        wall_ms: u64,
    ) -> Result<Op, S::Error> {
        let supersedes: Vec<Hlc> = self
            .state_or_default(recording)?
            .notes
            .values
            .keys()
            .copied()
            .collect();
        let floor = supersedes.iter().max().copied();
        self.record_after(
            recording,
            OpBody::FieldSet {
                field: Field::UserNotes,
                value,
                supersedes,
            },
            wall_ms,
            floor,
        )
    }

    pub fn add_tag(&mut self, recording: Uid, tag: &str, wall_ms: u64) -> Result<Op, S::Error> {
        self.record(
            recording,
            OpBody::TagAdded {
                tag: tag.to_owned(),
                add: Uid::new(),
            },
            wall_ms,
        )
    }

    /// Removes a tag as seen here; `None` if it is not set.
    pub fn remove_tag(
        &mut self,
        recording: Uid,
        tag: &str,
        wall_ms: u64,
    ) -> Result<Option<Op>, S::Error> {
        let removes: Vec<Uid> = match self.store.state(recording)? {
            Some(s) => s.tags.get(tag).into_iter().flatten().copied().collect(),
            None => Vec::new(),
        };
        if removes.is_empty() {
            return Ok(None);
        }
        self.record(
            recording,
            OpBody::TagRemoved {
                tag: tag.to_owned(),
                removes,
            },
            wall_ms,
        )
        .map(Some)
    }

    /// Moves a recording to the trash.
    pub fn delete(&mut self, recording: Uid, wall_ms: u64) -> Result<Op, S::Error> {
        self.record(recording, OpBody::Tombstone, wall_ms)
    }

    /// Takes a recording out of the trash; `None` if it is not in it.
    pub fn restore(&mut self, recording: Uid, wall_ms: u64) -> Result<Option<Op>, S::Error> {
        let Some(tombstone) = self.state_or_default(recording)?.latest_tombstone() else {
            return Ok(None);
        };
        self.record_after(recording, OpBody::Restored { tombstone }, wall_ms, Some(tombstone))
            .map(Some)
    }

    /// Removes a recording for good on every replica.
    pub fn purge(&mut self, recording: Uid, wall_ms: u64) -> Result<Op, S::Error> {
        self.record(recording, OpBody::Purged, wall_ms)
    }

    fn state_or_default(&self, recording: Uid) -> Result<RecordingState, S::Error> {
        Ok(self.store.state(recording)?.unwrap_or_default())
    }

    // --- ops from peers ------------------------------------------------------

    /// Takes in ops from a peer: any order, any duplicates, gaps allowed (a
    /// gapped op waits in the store until its predecessors arrive).
    ///
    /// The origin of an op is not checked against the sender: routers and
    /// replicas pass on ops of other devices. What is checked: an `(origin,
    /// seq)` held already with other content is refused
    /// ([`ApplyReport::conflicting`]), and an op stamped too far ahead waits
    /// ([`ApplyReport::clock_skewed`]).
    pub fn receive(
        &mut self,
        ops: impl IntoIterator<Item = Op>,
        wall_ms: u64,
    ) -> Result<ApplyReport, S::Error> {
        let mut by_origin: BTreeMap<DeviceId, BTreeMap<u64, Op>> = BTreeMap::new();
        let mut report = ApplyReport::default();
        for op in ops {
            if op.seq == 0
                || op.seq > MAX_SEQ
                || op.hlc.ms > wall_ms.saturating_add(MAX_HOLD_AHEAD_MS)
            {
                report.rejected += 1;
                continue;
            }
            match by_origin.entry(op.origin()).or_default().entry(op.seq) {
                Entry::Occupied(e) if e.get().same_as(&op) => report.duplicates += 1,
                Entry::Occupied(_) => report.conflicting += 1,
                Entry::Vacant(e) => {
                    e.insert(op);
                }
            }
        }
        let batch = self.atomically(|r| {
            let mut report = ApplyReport::default();
            r.check_retired(&mut by_origin, &mut report)?;
            // a stub counts once its recording is purged here or a purge of
            // it is at hand, in this batch or held back (its own origin's
            // purge waits behind it)
            let held = r.store.all_pending()?;
            let purging: BTreeSet<Uid> = by_origin
                .values()
                .flat_map(|ops| ops.values())
                .chain(held.iter())
                .filter(|op| op.body == OpBody::Purged)
                .map(|op| op.recording)
                .collect();
            let mut vv = r.store.version_vector()?;
            for (origin, ops) in by_origin {
                let mut ops = ops.into_iter();
                while let Some((seq, op)) = ops.next() {
                    let have = vv.get(&origin);
                    if seq <= have {
                        let held = r.store.ops_after(origin, seq - 1, 1)?;
                        if held.first().is_some_and(|h| h.same_as(&op)) {
                            report.duplicates += 1;
                            continue;
                        }
                        // the sender's log of this origin went another way
                        // from here: what it has after this is not a
                        // continuation of ours either
                        report.conflicting += 1 + ops.len() as u64;
                        break;
                    }
                    // a copy may wait from an earlier batch; the first one stays
                    let op = match r.store.pending(origin, seq)? {
                        // real content replaces a waiting stub of itself
                        Some(held) if held.same_as(&op) && held.body == OpBody::Redacted => {
                            r.store.take_pending(origin, seq)?;
                            op
                        }
                        Some(held) if held.same_as(&op) => held,
                        Some(held) => {
                            report.conflicting += 1;
                            held
                        }
                        None => op,
                    };
                    if seq > have.saturating_add(MAX_SEQ_GAP) {
                        report.rejected += 1;
                        continue;
                    }
                    if seq > have + 1 {
                        r.hold(&op)?;
                        continue;
                    }
                    r.store.take_pending(origin, seq)?;
                    if !r.apply_remote(&op, wall_ms, &purging, &mut report)? {
                        r.hold(&op)?;
                        continue;
                    }
                    vv.advance(&op);
                    // ops waiting for this one can follow now
                    while let Some(next) = r.store.take_pending(origin, vv.get(&origin) + 1)? {
                        if !r.apply_remote(&next, wall_ms, &purging, &mut report)? {
                            r.hold(&next)?;
                            break;
                        }
                        vv.advance(&next);
                    }
                }
            }
            // what one origin merged can let another's held-back ops follow
            // (a purge confirms the stubs of other origins); ops that still
            // cannot go were counted above already
            let mut retry = ApplyReport::default();
            loop {
                let mut moved = false;
                let origins: BTreeSet<DeviceId> =
                    r.store.all_pending()?.iter().map(Op::origin).collect();
                for origin in origins {
                    while let Some(next) = r.store.take_pending(origin, vv.get(&origin) + 1)? {
                        if !r.apply_remote(&next, wall_ms, &purging, &mut retry)? {
                            r.hold(&next)?;
                            break;
                        }
                        vv.advance(&next);
                        moved = true;
                    }
                }
                if !moved {
                    break;
                }
            }
            report.applied += retry.applied;
            report.changed.extend(retry.changed);
            report.waiting = r.store.pending_count()?;
            Ok(report)
        })?;
        report.add(batch);
        Ok(report)
    }

    // --- a restored or copied database -------------------------------------

    /// A peer that knows more ops of this replica's device id than the
    /// replica itself holds them from a copy of this database that went on
    /// stamping (a restore from an older backup, or a copied device): the
    /// seqs this replica stamped since would collide with the peer's. From
    /// now on it stamps with a new id; its ops of the old one are compared
    /// with the peers' copies as they come (`check_retired`). The same
    /// holds when the peer's [`OpTip`] of this id differs from the op here
    /// (`diverged`): the copy made more ops since than the peer knows.
    /// Answers the old id if it rotated.
    fn notice_peer_view(
        &mut self,
        peer_have: &VersionVector,
        diverged: &BTreeSet<DeviceId>,
    ) -> Result<Option<DeviceId>, S::Error> {
        let me = self.device();
        let mine = self.store.version_vector()?.get(&me);
        if (peer_have.get(&me) <= mine && !diverged.contains(&me)) || self.retired.is_some() {
            return Ok(None);
        }
        self.atomically(|r| {
            r.clock.device = DeviceId::new();
            r.retired = (mine > 0).then_some(Retired {
                origin: me,
                upto: mine,
                checked: 0,
            });
            Ok(Some(me))
        })
    }

    /// Takes a new device id on purpose, for a database known to be a
    /// restored or copied one (the caller saw that from outside), instead of
    /// waiting for a peer to show it. The old id is retired like in the
    /// reactive case: its ops stay valid and are compared with the peers'
    /// copies as they come. While such a comparison from an earlier rotation
    /// is still running, the replica already stamps with a fresh id and
    /// nothing changes. Answers the id the replica stamps with from now on.
    pub fn rotate_device(&mut self) -> Result<DeviceId, S::Error> {
        if self.retired.is_some() {
            return Ok(self.device());
        }
        let me = self.device();
        let mine = self.store.version_vector()?.get(&me);
        self.atomically(|r| {
            r.clock.device = DeviceId::new();
            r.retired = (mine > 0).then_some(Retired {
                origin: me,
                upto: mine,
                checked: 0,
            });
            Ok(r.clock.device)
        })
    }

    /// A new identity over a complete log (unlike a restored backup): the old
    /// sequence stays as it is.
    pub fn renew_identity(&mut self, device: DeviceId) -> Result<(), S::Error> {
        self.atomically(|r| { r.clock.device = device; Ok(()) })
    }

    /// Compares incoming ops of the retired origin with the ones this
    /// replica made under it. At the first that differs, the log of that
    /// origin is cut there and what this replica made from there on is
    /// stamped anew under its current id; the peer's ops then follow as
    /// any other. Until then the peer's ops past those made here wait.
    fn check_retired(
        &mut self,
        by_origin: &mut BTreeMap<DeviceId, BTreeMap<u64, Op>>,
        report: &mut ApplyReport,
    ) -> Result<(), S::Error> {
        let Some(mut ret) = self.retired else {
            return Ok(());
        };
        let Some(ops) = by_origin.get_mut(&ret.origin) else {
            return Ok(());
        };
        for (&seq, op) in ops.iter() {
            if seq <= ret.checked {
                continue;
            }
            if seq != ret.checked + 1 || seq > ret.upto {
                break;
            }
            let mine = self.store.ops_after(ret.origin, seq - 1, 1)?;
            if mine.first().is_some_and(|m| m.same_as(op)) {
                ret.checked = seq;
            } else {
                self.reissue_from(ret.origin, seq, report)?;
                self.retired = None;
                return Ok(());
            }
        }
        if ret.checked >= ret.upto {
            self.retired = None;
        } else {
            self.retired = Some(ret);
            ops.retain(|&seq, _| seq <= ret.upto);
        }
        Ok(())
    }

    /// Takes the ops of `origin` from `from` on out of the log and records
    /// them anew under the current id, keeping their stamps' time (and the
    /// stamps they name among each other). The states of their recordings
    /// are rebuilt from what is left before.
    fn reissue_from(
        &mut self,
        origin: DeviceId,
        from: u64,
        report: &mut ApplyReport,
    ) -> Result<(), S::Error> {
        let removed = self.store.truncate_origin(origin, from - 1)?;
        let me = self.device();
        let renamed: BTreeMap<Hlc, Hlc> = removed
            .iter()
            .map(|o| (o.hlc, Hlc { device: me, ..o.hlc }))
            .collect();
        let touched: BTreeSet<Uid> = removed.iter().map(|o| o.recording).collect();
        for &rec in &touched {
            let mut state = RecordingState::default();
            for op in self.store.ops_of(rec)? {
                state.apply(&op);
            }
            self.store.put_state(rec, &state)?;
        }
        let mut seq = self.store.version_vector()?.get(&me);
        for op in removed {
            // a stub's content went with a purge that holds anyway
            if op.body == OpBody::Redacted {
                continue;
            }
            seq += 1;
            let new = Op {
                seq,
                hlc: renamed[&op.hlc],
                recording: op.recording,
                body: rename_stamps(op.body, &renamed),
            };
            self.apply_new(&new)?;
            report.reissued += 1;
        }
        for rec in touched {
            self.store.mark_unprojected(rec)?;
            report.changed.insert(rec);
        }
        Ok(())
    }

    /// Keeps an op that cannot be merged yet. Of a recording purged here
    /// only the stub waits: its content must not outlive the purge on disk.
    /// A purge stays whole, an earlier one decides the recording's stamp.
    fn hold(&mut self, op: &Op) -> Result<(), S::Error> {
        if op.body != OpBody::Purged
            && self.store.state(op.recording)?.is_some_and(|s| s.is_purged())
        {
            self.store.put_pending(&op.redacted())
        } else {
            self.store.put_pending(op)
        }
    }

    /// Merges the next op of its origin; false (and nothing done) if it is
    /// stamped too far ahead of `wall_ms` to be taken in yet: it then waits
    /// with the held-back ops and is tried again when a peer offers it anew.
    fn apply_remote(
        &mut self,
        op: &Op,
        wall_ms: u64,
        purging: &BTreeSet<Uid>,
        report: &mut ApplyReport,
    ) -> Result<bool, S::Error> {
        if op.hlc.ms > wall_ms.saturating_add(MAX_CLOCK_SKEW_MS) {
            report.clock_skewed += 1;
            return Ok(false);
        }
        if op.body == OpBody::Redacted
            && !purging.contains(&op.recording)
            && !self.store.state(op.recording)?.is_some_and(|s| s.is_purged())
        {
            report.unconfirmed_stubs += 1;
            return Ok(false);
        }
        self.clock.observe(op.hlc, wall_ms);
        if self.apply_new(op)? {
            self.store.mark_unprojected(op.recording)?;
            report.changed.insert(op.recording);
        }
        report.applied += 1;
        Ok(true)
    }

    /// Appends an op that is next in its origin's log and merges it; true if
    /// the recording's state changed. Of a purged recording only the
    /// redacted stub goes into the log, and a purge redacts the ops before it.
    fn apply_new(&mut self, op: &Op) -> Result<bool, S::Error> {
        let existing = self.store.state(op.recording)?;
        let is_new = existing.is_none();
        let mut state = existing.unwrap_or_default();
        let changed = state.apply(op);
        if let OpBody::Purged = op.body {
            self.store.redact_recording(op.recording)?;
            self.store.drop_blob_refs(op.recording)?;
            self.store.append_op(op)?;
        } else if state.is_purged() {
            self.store.append_op(&op.redacted())?;
        } else {
            self.store.append_op(op)?;
            for blob in op.body.blobs() {
                self.store.add_blob_ref(op.recording, blob)?;
            }
        }
        // a stub alone does not make a recording known
        let shows = changed || (is_new && op.body != OpBody::Redacted);
        if shows {
            self.store.put_state(op.recording, &state)?;
        }
        Ok(shows)
    }

    /// Rebuilds a recording's state from its ops in the log, e.g. after a
    /// change of the merge rules.
    pub fn rebuild(&mut self, recording: Uid) -> Result<Option<RecordingState>, S::Error> {
        self.atomically(|r| {
            let ops = r.store.ops_of(recording)?;
            if ops.is_empty() {
                return Ok(None);
            }
            let mut state = RecordingState::default();
            for op in &ops {
                state.apply(op);
            }
            r.store.put_state(recording, &state)?;
            Ok(Some(state))
        })
    }

    // --- comparing logs with a peer ------------------------------------------

    /// The [`OpTip`]s for a peer: per origin of `have` (what this replica
    /// tells the peer it holds), the stamp at the last seq both hold, or at
    /// the end of `have` when the peer's vector is not known.
    pub fn tips(
        &self,
        have: &VersionVector,
        peer: Option<&VersionVector>,
    ) -> Result<Vec<OpTip>, S::Error> {
        let mut out = Vec::new();
        for (origin, &seq) in &have.0 {
            let seq = peer.map_or(seq, |p| seq.min(p.get(origin)));
            if seq == 0 {
                continue;
            }
            if let Some(op) = self.store.ops_after(*origin, seq - 1, 1)?.first()
                && op.seq == seq
            {
                out.push(OpTip { seq, hlc: op.hlc });
            }
        }
        Ok(out)
    }

    /// Origins whose op at a peer's tip has another stamp here: the two
    /// logs of that origin went apart. The retired id, while it is being
    /// compared, is left to that comparison.
    pub fn diverged(&self, tips: &[OpTip]) -> Result<BTreeSet<DeviceId>, S::Error> {
        let mut out = BTreeSet::new();
        for tip in tips {
            let origin = tip.hlc.device;
            if tip.seq == 0 || self.retired.is_some_and(|r| r.origin == origin) {
                continue;
            }
            if let Some(op) = self.store.ops_after(origin, tip.seq - 1, 1)?.first()
                && op.seq == tip.seq
                && op.hlc != tip.hlc
            {
                out.insert(origin);
            }
        }
        Ok(out)
    }

    /// What a peer's message holds that this replica takes in: its ops,
    /// without those of an origin whose log went apart from ours (counted
    /// as conflicting); the own id is not in `diverged` any more once it
    /// rotated.
    fn take_from_peer(
        &mut self,
        peer_have: &VersionVector,
        tips: &[OpTip],
        ops: Vec<Op>,
        wall_ms: u64,
    ) -> Result<ApplyReport, S::Error> {
        let diverged = self.diverged(tips)?;
        let rotated = self.notice_peer_view(peer_have, &diverged)?;
        let me = rotated.unwrap_or(self.device());
        let (ops, apart): (Vec<Op>, Vec<Op>) = ops
            .into_iter()
            .partition(|op| op.origin() == me || !diverged.contains(&op.origin()));
        let mut report = self.receive(ops, wall_ms)?;
        report.conflicting += apart.len() as u64;
        report.rotated_from = rotated;
        Ok(report)
    }

    // --- the sync round (POST /v1/sync) -------------------------------------

    /// The client's request. `server_have` is the server's vector from the
    /// previous round, if known; then the ops it lacks go along (at most
    /// `max_ops`).
    pub fn sync_request(
        &self,
        server_have: Option<&VersionVector>,
        max_ops: Option<usize>,
        limit: Option<u32>,
    ) -> Result<SyncRequest, S::Error> {
        let ops = match server_have {
            Some(have) => self.ops_since(have, max_ops)?.0,
            None => Vec::new(),
        };
        let have = self.version_vector()?;
        Ok(SyncRequest {
            timelines: Vec::new(),
            device: self.device(),
            tips: self.tips(&have, server_have)?,
            have,
            ops,
            limit,
            wait: None,
        })
    }

    /// The server's side: merges the request's ops and answers with what
    /// the client lacks and which blobs the server misses.
    pub fn handle_sync(
        &mut self,
        req: SyncRequest,
        wall_ms: u64,
    ) -> Result<SyncResponse, S::Error> {
        self.handle_sync_report(req, wall_ms).map(|(resp, _)| resp)
    }

    /// [`Replica::handle_sync`] that also tells what became of the request's
    /// ops, e.g. to log or refuse a client that sends conflicting ones.
    pub fn handle_sync_report(
        &mut self,
        req: SyncRequest,
        wall_ms: u64,
    ) -> Result<(SyncResponse, ApplyReport), S::Error> {
        let report = self.take_from_peer(&req.have, &req.tips, req.ops, wall_ms)?;
        // whatever the peer asks: one answer never carries the whole log
        let limit = req.limit.map_or(MAX_SYNC_OPS, |l| (l as usize).min(MAX_SYNC_OPS));
        let (ops, more) = self.ops_since(&req.have, Some(limit))?;
        let have = self.version_vector()?;
        let resp = SyncResponse {
            timeline_clock_ms: None,
            device: self.device(),
            tips: self.tips(&have, Some(&req.have))?,
            have,
            ops,
            more,
            want_blobs: self
                .store
                .missing_blobs()?
                .into_iter()
                .map(|b| b.hash)
                .collect(),
        };
        Ok((resp, report))
    }

    /// The client's side of the answer: merges its ops. Repeat the round
    /// while `resp.more`, while [`Replica::needs_push`] says the server
    /// lacks ops, and after a round whose report has
    /// [`ApplyReport::rotated_from`] (the server's answer was meant for the
    /// old id).
    pub fn absorb(&mut self, resp: SyncResponse, wall_ms: u64) -> Result<ApplyReport, S::Error> {
        self.take_from_peer(&resp.have, &resp.tips, resp.ops, wall_ms)
    }

    /// True if this replica holds ops a peer with vector `have` lacks.
    pub fn needs_push(&self, have: &VersionVector) -> Result<bool, S::Error> {
        Ok(!have.dominates(&self.version_vector()?))
    }
}

/// `body` with the stamps it names replaced where `renamed` has them.
fn rename_stamps(body: OpBody, renamed: &BTreeMap<Hlc, Hlc>) -> OpBody {
    let r = |h: Hlc| renamed.get(&h).copied().unwrap_or(h);
    match body {
        OpBody::FieldSet {
            field,
            value,
            supersedes,
        } => OpBody::FieldSet {
            field,
            value,
            supersedes: supersedes.into_iter().map(r).collect(),
        },
        OpBody::Restored { tombstone } => OpBody::Restored {
            tombstone: r(tombstone),
        },
        other => other,
    }
}
