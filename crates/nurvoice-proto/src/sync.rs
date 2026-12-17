//! Replica sync: ids, the hybrid logical clock, ops, version vectors, blobs.
//!
//! Every replica (PC archive, headless server, iOS app, a router's cache)
//! records each change to a recording as an [`Op`]. Ops of one device are
//! numbered without gaps (`seq` 1, 2, 3, ...), so what a replica has seen is
//! a [`VersionVector`]: per device the highest `seq` it holds contiguously.
//! Sync sends the ops the other side's vector lacks; audio travels
//! separately as content-addressed blobs.
//!
//! Three classes of data:
//! 1. Immutable, grow-only: recordings, audio tracks (blobs by hash),
//!    transcript versions, summaries, markers. Applying the same op twice
//!    changes nothing.
//! 2. Mutable per field ([`Field`]): last-writer-wins registers ordered by
//!    [`Hlc`] (device id breaks ties); tags are an observed-remove set
//!    ([`OpBody::TagAdded`] / [`OpBody::TagRemoved`]); notes keep a visible
//!    conflict version when both sides edited since their common state
//!    (`supersedes` of [`OpBody::FieldSet`]); deleting is a tombstone that
//!    beats edits.
//! 3. Local, never synced: queue, status, which audio is kept on this
//!    device. "Not on this device" is not a delete and makes no op.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ParseError;

uuid_id! {
    /// Global id of a synced row (recording, track, transcript version,
    /// summary, marker, tag instance): a UUIDv7, stored next to the local
    /// INTEGER id.
    Uid
}

impl Uid {
    /// A fresh UUIDv7 (time-ordered, random tail).
    pub fn new() -> Self {
        Self(uuid::Uuid::now_v7())
    }
}

uuid_id! {
    /// One replica: an installation or an app install. Random (UUIDv4),
    /// created once and kept; also the tie-breaker of [`Hlc`].
    DeviceId
}

impl DeviceId {
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4())
    }

    const SHADOW_TAG: &'static [u8; 9] = b"nv-local-";

    /// The origin under which a device stamps the ops of recordings it keeps
    /// to itself. Its log is never offered to a peer, so it has no gaps to
    /// explain and nothing of the recording leaves the device.
    pub fn local_shadow(&self) -> DeviceId {
        let mut b = [0u8; 16];
        b[..9].copy_from_slice(Self::SHADOW_TAG);
        b[9..].copy_from_slice(&self.as_bytes()[..7]);
        Self::from_bytes(b)
    }

    /// True for an id made by [`DeviceId::local_shadow`].
    pub fn is_local_shadow(&self) -> bool {
        self.as_bytes()[..9] == Self::SHADOW_TAG[..]
    }
}

// --- hybrid logical clock ---------------------------------------------------

/// Hybrid logical clock stamp. Ordered by `(ms, counter, device)`: wall time
/// in Unix milliseconds, a counter for events within the same millisecond or
/// while the wall clock lags behind a stamp already seen, and the device as
/// the final tie-breaker, so two stamps are never equal across devices.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
pub struct Hlc {
    pub ms: u64,
    pub counter: u32,
    pub device: DeviceId,
}

/// Stamps from more than this far ahead of the local wall clock are not
/// trusted ([`HlcClock::observe`] returns false): a peer with a broken clock
/// must not drag every replica into the future.
pub const MAX_CLOCK_SKEW_MS: u64 = 24 * 3600 * 1000;

/// The clock of one device. Keep one per replica, persist `last` with the
/// ops (the highest own or observed stamp restores it after a restart).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HlcClock {
    pub device: DeviceId,
    /// Highest `(ms, counter)` issued or observed.
    pub last: (u64, u32),
}

impl HlcClock {
    pub fn new(device: DeviceId) -> Self {
        Self {
            device,
            last: (0, 0),
        }
    }

    /// Stamp for a local event at wall time `wall_ms`; always greater than
    /// every stamp issued or observed before.
    pub fn now(&mut self, wall_ms: u64) -> Hlc {
        self.last = if wall_ms > self.last.0 {
            (wall_ms, 0)
        } else {
            // A full counter moves on to the next millisecond instead of
            // wrapping, which would put this stamp before earlier ones.
            match self.last.1.checked_add(1) {
                Some(c) => (self.last.0, c),
                None => (self.last.0 + 1, 0),
            }
        };
        Hlc {
            ms: self.last.0,
            counter: self.last.1,
            device: self.device,
        }
    }

    /// Takes a remote stamp into account so the next local stamp is greater.
    /// Returns false (and ignores it) when it lies more than
    /// [`MAX_CLOCK_SKEW_MS`] ahead of `wall_ms`.
    pub fn observe(&mut self, remote: Hlc, wall_ms: u64) -> bool {
        if remote.ms > wall_ms.saturating_add(MAX_CLOCK_SKEW_MS) {
            return false;
        }
        self.last = self.last.max((remote.ms, remote.counter));
        true
    }
}

// --- blobs ----------------------------------------------------------------

/// SHA-256 of a blob's bytes; text form is 64 lower-case hex digits.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlobHash(pub [u8; 32]);

impl BlobHash {
    pub const fn from_bytes(b: [u8; 32]) -> Self {
        Self(b)
    }

    pub fn parse(s: &str) -> Result<Self, ParseError> {
        hex32(s)
            .map(Self)
            .ok_or_else(|| ParseError::new("invalid BlobHash"))
    }

    /// Hash of a whole buffer.
    #[cfg(feature = "hash")]
    pub fn of(bytes: &[u8]) -> Self {
        let mut h = BlobHasher::default();
        h.update(bytes);
        h.finish()
    }
}

/// Incremental [`BlobHash`] for files read in pieces.
#[cfg(feature = "hash")]
#[derive(Default, Clone)]
pub struct BlobHasher(sha2::Sha256);

#[cfg(feature = "hash")]
impl BlobHasher {
    pub fn update(&mut self, bytes: &[u8]) {
        sha2::Digest::update(&mut self.0, bytes);
    }
    pub fn finish(self) -> BlobHash {
        BlobHash(sha2::Digest::finalize(self.0).into())
    }
}

/// Parses 64 hex digits into 32 bytes.
pub(crate) fn hex32(s: &str) -> Option<[u8; 32]> {
    let s = s.trim().as_bytes();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, pair) in s.chunks(2).enumerate() {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out[i] = (hi * 16 + lo) as u8;
    }
    Some(out)
}

pub(crate) fn write_hex(f: &mut fmt::Formatter<'_>, bytes: &[u8]) -> fmt::Result {
    for b in bytes {
        write!(f, "{b:02x}")?;
    }
    Ok(())
}

impl fmt::Display for BlobHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, &self.0)
    }
}
impl fmt::Debug for BlobHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BlobHash(")?;
        write_hex(f, &self.0)?;
        f.write_str(")")
    }
}
impl std::str::FromStr for BlobHash {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}
impl Serialize for BlobHash {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}
impl<'de> Deserialize<'de> for BlobHash {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// An immutable blob: an audio track as stored (Ogg Opus in the archive), or
/// an imported file.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct BlobRef {
    pub hash: BlobHash,
    pub size: u64,
    /// Media type, e.g. `audio/ogg; codecs=opus`, `audio/mp4`.
    pub mime: String,
}

// --- ops ------------------------------------------------------------------

/// What kind of recording, as in the archive's `recordings.kind`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingKind {
    /// Short dictation / snippet ("Schnipsel").
    Memo,
    /// Long note.
    Note,
    /// Conversation with several tracks and speakers ("Gespräch").
    Meeting,
}

/// Where a track's audio came from.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackRole {
    /// The recording device's microphone.
    Mic,
    /// The other side of a conversation (desktop or app output).
    System,
    /// A second microphone (phone next to the PC).
    Phone,
    /// Several sources mixed into one file.
    Mixed,
    /// A file brought in from outside (share sheet, voice message, video).
    Imported,
}

/// A timed piece of transcript text inside a synced transcript version.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct TimedText {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    /// Speaker number from diarization, from 0; names live in
    /// [`Field::SpeakerName`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<u32>,
    /// Index into [`OpBody::TranscriptAdded::tracks`] when the version spans
    /// several tracks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<u32>,
}

/// A mutable, last-writer-wins field of a recording.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    /// The user's title (`recordings.user_title`).
    UserTitle,
    /// Free notes (`recordings.user_notes`); conflicting concurrent edits
    /// keep the loser as a visible conflict version.
    UserNotes,
    /// Project by name (`projects.name`); absent means the inbox.
    Project,
    /// The pinned transcript version, as the [`Uid`] text of a
    /// [`OpBody::TranscriptAdded::transcript`].
    ShownTranscript,
    /// Display name of speaker number n.
    SpeakerName(u32),
}

/// One change. Applying the same op twice is a no-op; ops of one origin are
/// applied in `seq` order, ops of different origins in any order, and all
/// replicas that hold the same set of ops show the same state.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Op {
    /// Per-origin sequence number, from 1 without gaps; the origin is
    /// `hlc.device`.
    pub seq: u64,
    pub hlc: Hlc,
    /// The recording this op belongs to.
    pub recording: Uid,
    pub body: OpBody,
}

impl Op {
    pub fn origin(&self) -> DeviceId {
        self.hlc.device
    }

    /// The same op with its content dropped: what a replica keeps and passes
    /// on of an op of a purged recording.
    pub fn redacted(&self) -> Op {
        Op {
            seq: self.seq,
            hlc: self.hlc,
            recording: self.recording,
            body: OpBody::Redacted,
        }
    }

    /// True if `other` is this op or its redacted copy (or the other way
    /// round): same stamp, same recording, same content unless one side was
    /// redacted.
    pub fn same_as(&self, other: &Op) -> bool {
        self.seq == other.seq
            && self.hlc == other.hlc
            && self.recording == other.recording
            && (self.body == other.body
                || self.body == OpBody::Redacted
                || other.body == OpBody::Redacted)
    }
}

/// The change itself; in JSON an object with `"op": "<snake_case name>"`.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum OpBody {
    /// A recording exists. First op of every recording; a replica that gets
    /// other ops first keeps them until this one arrives.
    RecordingCreated {
        kind: RecordingKind,
        /// Start of the recording, Unix ms.
        started_ms: u64,
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        /// Free tag of the producing client (`ios`, `desk`, `share:whatsapp`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// An audio track; the bytes are the blob `blob.hash`.
    TrackAdded {
        track: Uid,
        blob: BlobRef,
        role: TrackRole,
        /// Start relative to the recording's start (several pieces after an
        /// interruption, or two microphones laid over each other).
        #[serde(default)]
        offset_ms: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// A transcript version. Versions only accumulate; which one is shown is
    /// [`Field::ShownTranscript`], else the newest by `hlc`. Hand-edited
    /// text is a version with model `manual`, the iOS preview one with
    /// model `ios-speech`.
    TranscriptAdded {
        transcript: Uid,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        text: String,
        #[serde(default)]
        segments: Vec<TimedText>,
        /// The tracks this version was made from.
        #[serde(default)]
        tracks: Vec<Uid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elapsed_ms: Option<u64>,
    },
    /// AI notes of one transcript version: summary, action items, open
    /// questions. Accumulate like transcripts; the newest by `hlc` is shown.
    SummaryAdded {
        summary: Uid,
        transcript: Uid,
        model: String,
        text: String,
        #[serde(default)]
        action_items: Vec<String>,
        #[serde(default)]
        open_questions: Vec<String>,
    },
    /// A marker tapped during recording.
    MarkerAdded {
        marker: Uid,
        at_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// Sets a [`Field`]; `None` clears it. The highest `hlc` wins.
    FieldSet {
        field: Field,
        value: Option<String>,
        /// The `hlc`s of the values the editor saw and replaces: the shown
        /// value, plus any conflict versions the user resolved with this
        /// edit. Required for [`Field::UserNotes`], optional elsewhere.
        ///
        /// Notes are a multi-value register: an op is superseded when a
        /// later op lists its `hlc` here. Of the notes ops not superseded,
        /// the highest `hlc` is the shown value and the others are visible
        /// conflict versions. This does not depend on arrival order, so all
        /// replicas agree. Other fields just take the highest `hlc`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        supersedes: Vec<Hlc>,
    },
    /// Adds a tag; `add` identifies this addition for the OR-set.
    TagAdded { tag: String, add: Uid },
    /// Removes the tag additions the remover had seen. A concurrent
    /// [`OpBody::TagAdded`] with an id not listed here keeps the tag.
    TagRemoved { tag: String, removes: Vec<Uid> },
    /// Moves the recording to the trash. Beats every field edit, earlier or
    /// later, until a [`OpBody::Restored`] names this tombstone.
    Tombstone,
    /// Takes a recording out of the trash: cancels the tombstones with
    /// `hlc <= tombstone`; a newer tombstone still wins.
    Restored { tombstone: Hlc },
    /// Gone for good (trash emptied). Irreversible; replicas drop content
    /// and may drop the blobs no other recording references.
    Purged,
    /// An op of a purged recording whose content was dropped: replicas keep
    /// only its place in the origin's log (`seq`, `hlc`, `recording`) so the
    /// log stays without gaps. Applies nothing.
    Redacted,
}

impl OpBody {
    /// Blobs this op needs to be complete.
    pub fn blobs(&self) -> impl Iterator<Item = &BlobRef> {
        match self {
            OpBody::TrackAdded { blob, .. } => Some(blob),
            _ => None,
        }
        .into_iter()
    }
}

// --- version vectors --------------------------------------------------------

/// Per device the highest `seq` held without gaps; absent means 0.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct VersionVector(pub BTreeMap<DeviceId, u64>);

impl VersionVector {
    pub fn get(&self, device: &DeviceId) -> u64 {
        self.0.get(device).copied().unwrap_or(0)
    }

    /// True if the op is covered (already held).
    pub fn contains(&self, op: &Op) -> bool {
        op.seq <= self.get(&op.origin())
    }

    /// Records an applied op. Only the next `seq` advances the vector;
    /// returns false for a duplicate or a gap (the caller keeps a gapped op
    /// back until the missing ones arrive).
    pub fn advance(&mut self, op: &Op) -> bool {
        let cur = self.0.entry(op.origin()).or_insert(0);
        if op.seq == *cur + 1 {
            *cur = op.seq;
            true
        } else {
            false
        }
    }

    /// Pointwise maximum.
    pub fn merge(&mut self, other: &VersionVector) {
        for (d, &s) in &other.0 {
            let e = self.0.entry(*d).or_insert(0);
            *e = (*e).max(s);
        }
    }

    /// Pointwise minimum over several vectors: what all of them hold. A
    /// router may drop cached ops at or below this for every device.
    pub fn common<'a>(mut all: impl Iterator<Item = &'a VersionVector>) -> VersionVector {
        let Some(first) = all.next() else {
            return VersionVector::default();
        };
        let mut out = first.clone();
        for v in all {
            out.0.retain(|d, s| {
                *s = (*s).min(v.get(d));
                *s > 0
            });
        }
        out
    }

    /// True if `self` holds everything `other` holds.
    pub fn dominates(&self, other: &VersionVector) -> bool {
        other.0.iter().all(|(d, &s)| self.get(d) >= s)
    }
}

// --- sync exchange ----------------------------------------------------------

/// A one-way diagnostics snapshot, never part of an op or a sync reply.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct PhoneTimeline {
    pub recording: Uid,
    pub events: crate::timeline::Timeline,
    pub offset_ms: i64,
}

pub const TIMELINE_BATCH: usize = 16;

/// Body of `POST /v1/sync`. A round:
/// 1. The client sends its vector (`have`) and, if it knows the server's
///    vector from an earlier round, the ops the server lacks.
/// 2. The server applies those ops and answers with its own vector, the ops
///    the client lacks (at most `limit`, `more` if there are further ones),
///    and the blobs it is missing (`want_blobs`).
/// 3. The client uploads the wanted blobs (`PUT /v1/blobs/{hash}`), applies
///    the ops, and repeats while `more` or while it has ops the server lacks.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct SyncRequest {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub timelines: Vec<PhoneTimeline>,
    pub device: DeviceId,
    pub have: VersionVector,
    #[serde(default)]
    pub ops: Vec<Op>,
    /// Upper bound of ops in the answer; the server may send fewer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Long poll: while the server has no ops the client lacks, it may hold
    /// the answer up to this many seconds and answers as soon as some
    /// arrive. A server that cannot wait answers at once; so does every
    /// server for a request that carries ops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<u32>,
    /// See [`OpTip`]; absent from older clients.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tips: Vec<OpTip>,
}

/// The stamp of the op the sender holds at `seq` of origin `hlc.device`,
/// where `seq` is as far as both sides hold that origin (or the sender's
/// end when it does not know the receiver's vector). The receiver compares
/// it with its own op at `seq`: a different stamp means the two logs of
/// that origin went apart, e.g. a device restored from a backup stamped new
/// ops under seqs its peers already hold. If the origin is the receiver's
/// own id, it takes a new one (as when a peer knows more of its ops than it
/// does); ops of another such origin it does not take in from that sender.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct OpTip {
    pub seq: u64,
    pub hlc: Hlc,
}

/// Answer of `POST /v1/sync`.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct SyncResponse {
    /// Only a paired, own-device desktop sync accepts phone diagnostics.
    /// Its clock lets the phone align its snapshot on the same connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline_clock_ms: Option<u64>,
    pub device: DeviceId,
    /// The server's vector after applying the request's ops.
    pub have: VersionVector,
    #[serde(default)]
    pub ops: Vec<Op>,
    #[serde(default)]
    pub more: bool,
    /// Blobs referenced by ops the server holds but whose bytes it lacks.
    #[serde(default)]
    pub want_blobs: Vec<BlobHash>,
    /// See [`OpTip`]; absent from older servers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tips: Vec<OpTip>,
}

/// One device of a swarm as a router sees it.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct SwarmDevice {
    pub device: DeviceId,
    #[serde(default)]
    pub name: String,
    /// What the device confirmed it holds.
    pub have: VersionVector,
    pub last_seen_ms: u64,
}

/// Answer of `GET /v1/swarm`.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct SwarmStatus {
    pub devices: Vec<SwarmDevice>,
    /// Ops and blob bytes the router holds until every device confirmed them.
    pub cached_ops: u64,
    pub cached_bytes: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(n: u8) -> DeviceId {
        DeviceId::from_bytes([n; 16])
    }

    fn op(d: u8, seq: u64, ms: u64, body: OpBody) -> Op {
        Op {
            seq,
            hlc: Hlc {
                ms,
                counter: 0,
                device: dev(d),
            },
            recording: Uid::from_bytes([9; 16]),
            body,
        }
    }

    #[test]
    fn hlc_orders_by_time_then_counter_then_device() {
        let a = Hlc {
            ms: 5,
            counter: 0,
            device: dev(2),
        };
        let b = Hlc {
            ms: 5,
            counter: 1,
            device: dev(1),
        };
        let c = Hlc {
            ms: 5,
            counter: 1,
            device: dev(3),
        };
        let d = Hlc {
            ms: 6,
            counter: 0,
            device: dev(0),
        };
        assert!(a < b && b < c && c < d);
    }

    #[test]
    fn a_full_counter_moves_to_the_next_millisecond() {
        let mut c = HlcClock::new(dev(1));
        assert!(c.observe(
            Hlc {
                ms: 1000,
                counter: u32::MAX,
                device: dev(2)
            },
            1000
        ));
        let s = c.now(1000);
        assert_eq!((s.ms, s.counter), (1001, 0));
    }

    #[test]
    fn clock_is_monotonic_and_follows_remote_stamps() {
        let mut c = HlcClock::new(dev(1));
        let s1 = c.now(1000);
        let s2 = c.now(999); // wall clock went back
        assert!(s2 > s1);
        assert_eq!((s2.ms, s2.counter), (1000, 1));
        assert!(c.observe(
            Hlc {
                ms: 5000,
                counter: 7,
                device: dev(2)
            },
            1000
        ));
        let s3 = c.now(1001);
        assert_eq!((s3.ms, s3.counter), (5000, 8));
        assert!(!c.observe(
            Hlc {
                ms: 1001 + MAX_CLOCK_SKEW_MS + 1,
                counter: 0,
                device: dev(2)
            },
            1001
        ));
        assert_eq!(
            c.now(6000),
            Hlc {
                ms: 6000,
                counter: 0,
                device: dev(1)
            }
        );
    }

    #[test]
    fn version_vector_advances_only_without_gaps() {
        let mut v = VersionVector::default();
        assert!(v.advance(&op(1, 1, 1, OpBody::Tombstone)));
        assert!(!v.advance(&op(1, 3, 1, OpBody::Tombstone)));
        assert!(!v.advance(&op(1, 1, 1, OpBody::Tombstone)));
        assert!(v.advance(&op(1, 2, 1, OpBody::Tombstone)));
        assert!(v.contains(&op(1, 2, 1, OpBody::Tombstone)));
        assert!(!v.contains(&op(2, 1, 1, OpBody::Tombstone)));

        let mut w = VersionVector::default();
        w.0.insert(dev(1), 1);
        w.0.insert(dev(2), 4);
        assert!(!v.dominates(&w));
        let common = VersionVector::common([&v, &w].into_iter());
        assert_eq!(common.0, BTreeMap::from([(dev(1), 1)]));
        v.merge(&w);
        assert_eq!(v.0, BTreeMap::from([(dev(1), 2), (dev(2), 4)]));
        assert!(v.dominates(&w));
    }

    #[test]
    fn ops_in_json() {
        let o = op(
            1,
            1,
            1700000000000,
            OpBody::FieldSet {
                field: Field::SpeakerName(2),
                value: Some("Anna".into()),
                supersedes: vec![],
            },
        );
        let j = serde_json::to_value(&o).unwrap();
        assert_eq!(j["body"]["op"], "field_set");
        assert_eq!(j["body"]["field"]["speaker_name"], 2);
        assert_eq!(j["hlc"]["device"], "01010101-0101-0101-0101-010101010101");
        assert_eq!(serde_json::from_value::<Op>(j).unwrap(), o);

        let t = op(
            2,
            1,
            1,
            OpBody::FieldSet {
                field: Field::UserTitle,
                value: None,
                supersedes: vec![],
            },
        );
        assert_eq!(
            serde_json::to_value(&t).unwrap()["body"]["field"],
            "user_title"
        );
        let all = [
            OpBody::RecordingCreated {
                kind: RecordingKind::Meeting,
                started_ms: 1,
                duration_ms: 2,
                language: None,
                source: Some("ios".into()),
            },
            OpBody::TrackAdded {
                track: Uid::new(),
                blob: BlobRef {
                    hash: BlobHash([1; 32]),
                    size: 10,
                    mime: "audio/ogg".into(),
                },
                role: TrackRole::Phone,
                offset_ms: -20,
                label: None,
            },
            OpBody::TranscriptAdded {
                transcript: Uid::new(),
                model: "ios-speech".into(),
                language: Some("de".into()),
                text: "Hallo".into(),
                segments: vec![TimedText {
                    start_ms: 0,
                    end_ms: 500,
                    text: "Hallo".into(),
                    speaker: Some(0),
                    track: None,
                }],
                tracks: vec![],
                elapsed_ms: None,
            },
            OpBody::SummaryAdded {
                summary: Uid::new(),
                transcript: Uid::new(),
                model: "m".into(),
                text: "s".into(),
                action_items: vec!["a".into()],
                open_questions: vec![],
            },
            OpBody::MarkerAdded {
                marker: Uid::new(),
                at_ms: 3,
                label: None,
            },
            OpBody::TagAdded {
                tag: "work".into(),
                add: Uid::new(),
            },
            OpBody::TagRemoved {
                tag: "work".into(),
                removes: vec![Uid::new()],
            },
            OpBody::Tombstone,
            OpBody::Restored {
                tombstone: Hlc {
                    ms: 1,
                    counter: 0,
                    device: dev(1),
                },
            },
            OpBody::Purged,
            OpBody::Redacted,
        ];
        for b in all {
            let o = op(1, 1, 1, b);
            let s = serde_json::to_string(&o).unwrap();
            assert_eq!(serde_json::from_str::<Op>(&s).unwrap(), o, "{s}");
        }
    }

    #[test]
    fn a_redacted_op_keeps_only_its_place() {
        let o = op(
            1,
            4,
            7,
            OpBody::FieldSet {
                field: Field::UserTitle,
                value: Some("secret".into()),
                supersedes: vec![],
            },
        );
        let r = o.redacted();
        assert_eq!((r.seq, r.hlc, r.recording), (o.seq, o.hlc, o.recording));
        assert_eq!(r.body, OpBody::Redacted);
        assert!(!serde_json::to_string(&r).unwrap().contains("secret"));
        assert!(o.same_as(&r) && r.same_as(&o) && o.same_as(&o));
        let mut other = o.clone();
        other.body = OpBody::Tombstone;
        assert!(!o.same_as(&other), "another body under the same (origin, seq)");
        let mut later = r.clone();
        later.hlc.ms += 1;
        assert!(!o.same_as(&later), "a stub with another stamp is not a copy");
    }

    #[test]
    fn readers_ignore_unknown_fields() {
        let s = r#"{"seq":1,"hlc":{"ms":1,"counter":0,"device":"01010101-0101-0101-0101-010101010101","x":1},
            "recording":"09090909-0909-0909-0909-090909090909","body":{"op":"tombstone","why":"later"},"extra":true}"#;
        assert_eq!(
            serde_json::from_str::<Op>(s).unwrap().body,
            OpBody::Tombstone
        );
    }

    #[test]
    fn sync_tips_are_optional_both_ways() {
        let d = dev(1);
        let old = format!(r#"{{"device":"{d}","have":{{}}}}"#);
        let req: SyncRequest = serde_json::from_str(&old).unwrap();
        assert!(req.tips.is_empty());
        assert!(!serde_json::to_string(&req).unwrap().contains("tips"));
        let resp: SyncResponse = serde_json::from_str(&old).unwrap();
        assert!(resp.tips.is_empty());
        let tip = OpTip {
            seq: 3,
            hlc: Hlc {
                ms: 9,
                counter: 1,
                device: d,
            },
        };
        let req = SyncRequest {
            tips: vec![tip],
            ..req
        };
        let back: SyncRequest =
            serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(back.tips, vec![tip]);
    }

    #[test]
    fn uids_are_v7_and_sort_by_time() {
        let a = Uid::new();
        let b = Uid::new();
        assert_eq!(a.0.get_version_num(), 7);
        assert!(a < b);
        assert_eq!(Uid::parse(&a.to_string()).unwrap(), a);
        assert!(Uid::parse("nope").is_err());
    }

    #[cfg(feature = "hash")]
    #[test]
    fn blob_hash_is_sha256() {
        let h = BlobHash::of(b"abc");
        assert_eq!(
            h.to_string(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let mut inc = BlobHasher::default();
        inc.update(b"a");
        inc.update(b"bc");
        assert_eq!(inc.finish(), h);
        assert_eq!(BlobHash::parse(&h.to_string()).unwrap(), h);
        assert_eq!(
            serde_json::from_str::<BlobHash>(&serde_json::to_string(&h).unwrap()).unwrap(),
            h
        );
        assert!(BlobHash::parse("ab").is_err());
    }
}
