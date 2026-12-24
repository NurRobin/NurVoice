//! Storage behind the engine: the [`Store`] trait and [`MemoryStore`].
//!
//! A store keeps four things: the op log (only ops whose predecessors of the
//! same origin are there, so its per-origin maximum is the version vector),
//! ops held back because of a gap, the merged [`RecordingState`] per
//! recording, and which blobs the ops reference and which of them this
//! device has. The engine decides everything; a store only reads and writes.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;

use nurvoice_proto::sync::{BlobHash, BlobRef, DeviceId, Op, OpBody, Uid, VersionVector};

use crate::state::RecordingState;

/// The replica's own identity and clock, persisted with the ops.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Meta {
    pub device: DeviceId,
    /// [`nurvoice_proto::sync::HlcClock::last`].
    pub clock: (u64, u32),
    /// The device id this replica stamped with until it found out that a
    /// peer holds more ops of that id than it does itself (it was restored
    /// from a backup or copied to another device). Set while its own ops of
    /// that id are compared with the peers' copies.
    pub retired: Option<Retired>,
}

/// An origin this replica no longer stamps with, see [`Meta::retired`].
/// Its ops of it up to `upto` were made here; those up to `checked` are
/// known to be the same as the peers' copies.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Retired {
    pub origin: DeviceId,
    pub upto: u64,
    pub checked: u64,
}

/// Whether this device holds a blob's bytes. Local only, never synced.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BlobState {
    /// The bytes are on this device.
    Present,
    /// Left off this device on purpose ("not on this device"); not missing,
    /// can be fetched again on demand.
    Evicted,
}

/// Persistence of one replica. Calls between [`Store::begin`] and
/// [`Store::commit`] belong to one change; a store with transactions makes
/// them atomic, the others may ignore the three calls.
pub trait Store {
    type Error: std::error::Error + Send + Sync + 'static;

    fn begin(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    fn commit(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    /// Undoes the calls since `begin` where the store can.
    fn rollback(&mut self) {}

    fn meta(&self) -> Result<Option<Meta>, Self::Error>;
    fn set_meta(&mut self, meta: &Meta) -> Result<(), Self::Error>;

    /// Per origin the highest `seq` in the log.
    fn version_vector(&self) -> Result<VersionVector, Self::Error>;
    /// Appends an op whose `seq` is one past the log's last of its origin.
    fn append_op(&mut self, op: &Op) -> Result<(), Self::Error>;
    /// Up to `limit` ops of `origin` with `seq > after`, by `seq`.
    fn ops_after(&self, origin: DeviceId, after: u64, limit: usize)
    -> Result<Vec<Op>, Self::Error>;
    /// Takes the ops of `origin` with `seq > after` out of the log and
    /// answers them by `seq`; states and blob references stay.
    fn truncate_origin(&mut self, origin: DeviceId, after: u64)
    -> Result<Vec<Op>, Self::Error>;
    /// All ops of one recording, in no particular order.
    fn ops_of(&self, recording: Uid) -> Result<Vec<Op>, Self::Error>;
    /// Replaces every op of `recording` in the log and among the held-back
    /// ops with its [`Op::redacted`] stub, except [`OpBody::Purged`] ones.
    fn redact_recording(&mut self, recording: Uid) -> Result<(), Self::Error>;

    /// Keeps an op that arrived before its predecessors; a second copy of
    /// the same `(origin, seq)` is dropped.
    fn put_pending(&mut self, op: &Op) -> Result<(), Self::Error>;
    /// The held-back op `(origin, seq)`, left in place.
    fn pending(&self, origin: DeviceId, seq: u64) -> Result<Option<Op>, Self::Error>;
    /// Removes and returns the held-back op `(origin, seq)`.
    fn take_pending(&mut self, origin: DeviceId, seq: u64) -> Result<Option<Op>, Self::Error>;
    fn pending_count(&self) -> Result<u64, Self::Error>;
    /// Every held-back op, by `(origin, seq)`.
    fn all_pending(&self) -> Result<Vec<Op>, Self::Error>;

    fn state(&self, recording: Uid) -> Result<Option<RecordingState>, Self::Error>;
    fn put_state(&mut self, recording: Uid, state: &RecordingState) -> Result<(), Self::Error>;
    /// Every recording with a state, sorted.
    fn recordings(&self) -> Result<Vec<Uid>, Self::Error>;

    /// Notes that `recording` references the blob.
    fn add_blob_ref(&mut self, recording: Uid, blob: &BlobRef) -> Result<(), Self::Error>;
    /// Forgets the references of a purged recording.
    fn drop_blob_refs(&mut self, recording: Uid) -> Result<(), Self::Error>;
    /// The recordings whose ops reference the blob, sorted.
    fn blob_users(&self, hash: &BlobHash) -> Result<Vec<Uid>, Self::Error>;
    /// Whether one of them has an op outside the shadow logs
    /// ([`DeviceId::local_shadow`]).
    fn blob_shared(&self, hash: &BlobHash) -> Result<bool, Self::Error>;
    fn blob_state(&self, hash: &BlobHash) -> Result<Option<BlobState>, Self::Error>;
    /// `None` forgets it (the bytes are gone and should come back).
    fn set_blob_state(
        &mut self,
        hash: &BlobHash,
        state: Option<BlobState>,
    ) -> Result<(), Self::Error>;
    /// Referenced blobs without a [`BlobState`], one per hash, sorted by hash.
    fn missing_blobs(&self) -> Result<Vec<BlobRef>, Self::Error>;

    /// Notes that ops from a peer changed `recording` and the owner's own
    /// view of it (archive rows) has not caught up yet. Called inside the
    /// same transaction as the merge, so a crash or an error between merge
    /// and projection never loses the change. Stores whose owner keeps no
    /// view ignore it.
    fn mark_unprojected(&mut self, _recording: Uid) -> Result<(), Self::Error> {
        Ok(())
    }
    /// Recordings marked by [`Store::mark_unprojected`], sorted.
    fn unprojected(&self) -> Result<Vec<Uid>, Self::Error> {
        Ok(Vec::new())
    }
    /// The owner's view of `recording` caught up.
    fn clear_unprojected(&mut self, _recording: Uid) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// A store in memory: tests, a router's cache, a client that persists
/// elsewhere.
#[derive(Clone, Debug, Default)]
pub struct MemoryStore {
    meta: Option<Meta>,
    log: BTreeMap<DeviceId, Vec<Op>>,
    pending: BTreeMap<(DeviceId, u64), Op>,
    states: BTreeMap<Uid, RecordingState>,
    blob_refs: BTreeMap<BlobHash, (BlobRef, BTreeSet<Uid>)>,
    blobs: BTreeMap<BlobHash, BlobState>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Store for MemoryStore {
    type Error = Infallible;

    fn meta(&self) -> Result<Option<Meta>, Infallible> {
        Ok(self.meta)
    }

    fn set_meta(&mut self, meta: &Meta) -> Result<(), Infallible> {
        self.meta = Some(*meta);
        Ok(())
    }

    fn version_vector(&self) -> Result<VersionVector, Infallible> {
        Ok(VersionVector(
            self.log
                .iter()
                .filter_map(|(d, ops)| ops.last().map(|o| (*d, o.seq)))
                .collect(),
        ))
    }

    fn append_op(&mut self, op: &Op) -> Result<(), Infallible> {
        self.log.entry(op.origin()).or_default().push(op.clone());
        Ok(())
    }

    fn ops_after(&self, origin: DeviceId, after: u64, limit: usize) -> Result<Vec<Op>, Infallible> {
        let Some(ops) = self.log.get(&origin) else {
            return Ok(Vec::new());
        };
        // seq n sits at index n - 1
        let start = (after as usize).min(ops.len());
        Ok(ops[start..].iter().take(limit).cloned().collect())
    }

    fn truncate_origin(&mut self, origin: DeviceId, after: u64) -> Result<Vec<Op>, Infallible> {
        let Some(ops) = self.log.get_mut(&origin) else {
            return Ok(Vec::new());
        };
        let keep = (after as usize).min(ops.len());
        Ok(ops.split_off(keep))
    }

    fn ops_of(&self, recording: Uid) -> Result<Vec<Op>, Infallible> {
        Ok(self
            .log
            .values()
            .flatten()
            .filter(|o| o.recording == recording)
            .cloned()
            .collect())
    }

    fn redact_recording(&mut self, recording: Uid) -> Result<(), Infallible> {
        let ops = self.log.values_mut().flatten().chain(self.pending.values_mut());
        for op in ops.filter(|o| o.recording == recording && o.body != OpBody::Purged) {
            *op = op.redacted();
        }
        Ok(())
    }

    fn pending(&self, origin: DeviceId, seq: u64) -> Result<Option<Op>, Infallible> {
        Ok(self.pending.get(&(origin, seq)).cloned())
    }

    fn put_pending(&mut self, op: &Op) -> Result<(), Infallible> {
        self.pending
            .entry((op.origin(), op.seq))
            .or_insert_with(|| op.clone());
        Ok(())
    }

    fn take_pending(&mut self, origin: DeviceId, seq: u64) -> Result<Option<Op>, Infallible> {
        Ok(self.pending.remove(&(origin, seq)))
    }

    fn all_pending(&self) -> Result<Vec<Op>, Infallible> {
        Ok(self.pending.values().cloned().collect())
    }

    fn pending_count(&self) -> Result<u64, Infallible> {
        Ok(self.pending.len() as u64)
    }

    fn state(&self, recording: Uid) -> Result<Option<RecordingState>, Infallible> {
        Ok(self.states.get(&recording).cloned())
    }

    fn put_state(&mut self, recording: Uid, state: &RecordingState) -> Result<(), Infallible> {
        self.states.insert(recording, state.clone());
        Ok(())
    }

    fn recordings(&self) -> Result<Vec<Uid>, Infallible> {
        Ok(self.states.keys().copied().collect())
    }

    fn add_blob_ref(&mut self, recording: Uid, blob: &BlobRef) -> Result<(), Infallible> {
        self.blob_refs
            .entry(blob.hash)
            .or_insert_with(|| (blob.clone(), BTreeSet::new()))
            .1
            .insert(recording);
        Ok(())
    }

    fn drop_blob_refs(&mut self, recording: Uid) -> Result<(), Infallible> {
        self.blob_refs.retain(|_, (_, recs)| {
            recs.remove(&recording);
            !recs.is_empty()
        });
        Ok(())
    }

    fn blob_users(&self, hash: &BlobHash) -> Result<Vec<Uid>, Infallible> {
        Ok(self
            .blob_refs
            .get(hash)
            .map(|(_, recs)| recs.iter().copied().collect())
            .unwrap_or_default())
    }

    fn blob_shared(&self, hash: &BlobHash) -> Result<bool, Infallible> {
        let users = self.blob_users(hash)?;
        Ok(self
            .log
            .iter()
            .filter(|(origin, _)| !origin.is_local_shadow())
            .any(|(_, ops)| ops.iter().any(|o| users.contains(&o.recording))))
    }

    fn blob_state(&self, hash: &BlobHash) -> Result<Option<BlobState>, Infallible> {
        Ok(self.blobs.get(hash).copied())
    }

    fn set_blob_state(
        &mut self,
        hash: &BlobHash,
        state: Option<BlobState>,
    ) -> Result<(), Infallible> {
        match state {
            Some(s) => self.blobs.insert(*hash, s),
            None => self.blobs.remove(hash),
        };
        Ok(())
    }

    fn missing_blobs(&self) -> Result<Vec<BlobRef>, Infallible> {
        Ok(self
            .blob_refs
            .iter()
            .filter(|(h, _)| !self.blobs.contains_key(*h))
            .map(|(_, (b, _))| b.clone())
            .collect())
    }
}
