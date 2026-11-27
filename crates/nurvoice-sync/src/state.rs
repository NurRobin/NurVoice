//! The merged state of one recording.
//!
//! [`RecordingState::apply`] folds ops into the state so that the result
//! depends only on the *set* of ops applied, never on their order or on
//! duplicates. Every rule below is built for that:
//!
//! - Immutable items (tracks, transcript versions, summaries, markers) are a
//!   grow-only map by their [`Uid`]. Two ops naming the same id keep the one
//!   with the smaller [`Hlc`].
//! - Plain fields are last-writer-wins registers: the highest `hlc` wins.
//! - Notes are a multi-value register: values whose `hlc` a later op lists in
//!   `supersedes` drop out (the superseded stamps are remembered, so the order
//!   of arrival does not matter); of the rest, the highest `hlc` is shown and
//!   the others are conflict versions. Only stamps below the op's own count:
//!   an op cannot supersede what was written after it.
//! - Tags are an observed-remove set: a removal names the addition ids it
//!   saw; an addition whose id was removed never comes back.
//! - Tombstones: the recording is deleted while some tombstone is newer than
//!   every restore. Edits keep being merged underneath and show again after a
//!   restore. A restore names a tombstone older than itself; one that names a
//!   later stamp is ignored, so it cannot cancel tombstones still to come.
//! - Purged is final: everything but the purge stamp is dropped and every
//!   other op is ignored ([`OpBody::Redacted`] stubs apply nothing anyway).
//! - Track offsets are clamped to [`MAX_TRACK_OFFSET_MS`]; they come from
//!   peers and feed sample arithmetic.

use std::collections::{BTreeMap, BTreeSet};

use nurvoice_proto::sync::{
    BlobRef, Field, Hlc, Op, OpBody, RecordingKind, TimedText, TrackRole, Uid,
};
use serde::{Deserialize, Serialize};

/// Largest `|offset_ms|` a track keeps; a peer's value beyond it is clamped
/// when the op is merged.
pub const MAX_TRACK_OFFSET_MS: i64 = 24 * 3600 * 1000;

/// Smallest bound of [`RecordingState::track_offset_ms`], for recordings
/// whose stated duration is short or not known yet.
pub const MIN_OFFSET_BOUND_MS: i64 = 6 * 3600 * 1000;

/// A map serialized as a list of `[key, value]` pairs, for keys that are not
/// strings in JSON ([`Field`], [`Hlc`]).
mod pairs {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<K: Serialize, V: Serialize, S: Serializer>(
        m: &BTreeMap<K, V>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        s.collect_seq(m.iter())
    }

    pub fn deserialize<'de, K, V, D>(d: D) -> Result<BTreeMap<K, V>, D::Error>
    where
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Ok(Vec::<(K, V)>::deserialize(d)?.into_iter().collect())
    }
}

/// What [`OpBody::RecordingCreated`] said.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Created {
    pub hlc: Hlc,
    pub kind: RecordingKind,
    pub started_ms: u64,
    pub duration_ms: u64,
    pub language: Option<String>,
    pub source: Option<String>,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Track {
    pub hlc: Hlc,
    pub blob: BlobRef,
    pub role: TrackRole,
    pub offset_ms: i64,
    pub label: Option<String>,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Transcript {
    pub hlc: Hlc,
    pub model: String,
    pub language: Option<String>,
    pub text: String,
    pub segments: Vec<TimedText>,
    pub tracks: Vec<Uid>,
    pub elapsed_ms: Option<u64>,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Summary {
    pub hlc: Hlc,
    pub transcript: Uid,
    pub model: String,
    pub text: String,
    pub action_items: Vec<String>,
    pub open_questions: Vec<String>,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Marker {
    pub hlc: Hlc,
    pub at_ms: u64,
    pub label: Option<String>,
}

/// A last-writer-wins value; `None` is a cleared field.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Register {
    pub hlc: Hlc,
    pub value: Option<String>,
}

/// The notes: a multi-value register.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct Notes {
    /// The versions no op superseded yet.
    #[serde(with = "pairs")]
    pub values: BTreeMap<Hlc, Option<String>>,
    /// Every stamp some op listed in `supersedes`.
    pub superseded: BTreeSet<Hlc>,
}

impl Notes {
    /// The shown version: the highest stamp not superseded.
    pub fn shown(&self) -> Option<(Hlc, Option<&str>)> {
        self.values
            .iter()
            .next_back()
            .map(|(h, v)| (*h, v.as_deref()))
    }

    /// The other versions, oldest first; cleared ones are left out.
    pub fn conflicts(&self) -> Vec<(Hlc, &str)> {
        let mut it = self.values.iter();
        it.next_back();
        it.filter_map(|(h, v)| v.as_deref().map(|v| (*h, v)))
            .collect()
    }

    fn apply(&mut self, hlc: Hlc, value: &Option<String>, supersedes: &[Hlc]) -> bool {
        let mut changed = false;
        for s in supersedes.iter().filter(|s| **s < hlc) {
            changed |= self.superseded.insert(*s);
            changed |= self.values.remove(s).is_some();
        }
        if !self.superseded.contains(&hlc) && !self.values.contains_key(&hlc) {
            self.values.insert(hlc, value.clone());
            changed = true;
        }
        changed
    }
}

/// Everything synced about one recording, merged from its ops.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct RecordingState {
    /// None until [`OpBody::RecordingCreated`] arrived; ops that came
    /// earlier are merged already and show once it is there.
    pub created: Option<Created>,
    pub tracks: BTreeMap<Uid, Track>,
    pub transcripts: BTreeMap<Uid, Transcript>,
    pub summaries: BTreeMap<Uid, Summary>,
    pub markers: BTreeMap<Uid, Marker>,
    /// Every field but [`Field::UserNotes`].
    #[serde(with = "pairs")]
    pub fields: BTreeMap<Field, Register>,
    pub notes: Notes,
    /// Live addition ids per tag; a tag is set while it has one.
    pub tags: BTreeMap<String, BTreeSet<Uid>>,
    /// Addition ids some removal named.
    pub tags_removed: BTreeSet<Uid>,
    /// Tombstones newer than `restored`.
    pub tombstones: BTreeSet<Hlc>,
    /// The highest stamp a [`OpBody::Restored`] named.
    pub restored: Option<Hlc>,
    /// The first [`OpBody::Purged`].
    pub purged: Option<Hlc>,
}

/// Inserts `item` under `id` unless an item with a smaller or equal stamp is
/// there; true if the map changed.
fn insert_first<T>(map: &mut BTreeMap<Uid, T>, id: Uid, item: T, hlc: impl Fn(&T) -> Hlc) -> bool {
    match map.get(&id) {
        Some(old) if hlc(old) <= hlc(&item) => false,
        _ => {
            map.insert(id, item);
            true
        }
    }
}

impl RecordingState {
    /// Merges one op; true if the state changed. Applying an op twice, or
    /// ops in another order, gives the same state.
    pub fn apply(&mut self, op: &Op) -> bool {
        let hlc = op.hlc;
        match &op.body {
            OpBody::Purged => {
                if self.purged.is_some_and(|p| p <= hlc) {
                    return false;
                }
                *self = RecordingState {
                    purged: Some(hlc),
                    ..RecordingState::default()
                };
                true
            }
            OpBody::Redacted => false,
            _ if self.purged.is_some() => false,
            OpBody::RecordingCreated {
                kind,
                started_ms,
                duration_ms,
                language,
                source,
            } => {
                if self.created.as_ref().is_some_and(|c| c.hlc <= hlc) {
                    return false;
                }
                self.created = Some(Created {
                    hlc,
                    kind: *kind,
                    started_ms: *started_ms,
                    duration_ms: *duration_ms,
                    language: language.clone(),
                    source: source.clone(),
                });
                true
            }
            OpBody::Tombstone => {
                if self.restored.is_some_and(|r| hlc <= r) {
                    return false;
                }
                self.tombstones.insert(hlc)
            }
            OpBody::Restored { tombstone } => {
                if *tombstone >= hlc || self.restored.is_some_and(|r| *tombstone <= r) {
                    return false;
                }
                self.restored = Some(*tombstone);
                self.tombstones.retain(|t| t > tombstone);
                true
            }
            OpBody::TrackAdded {
                track,
                blob,
                role,
                offset_ms,
                label,
            } => insert_first(
                &mut self.tracks,
                *track,
                Track {
                    hlc,
                    blob: blob.clone(),
                    role: *role,
                    offset_ms: (*offset_ms).clamp(-MAX_TRACK_OFFSET_MS, MAX_TRACK_OFFSET_MS),
                    label: label.clone(),
                },
                |t| t.hlc,
            ),
            OpBody::TranscriptAdded {
                transcript,
                model,
                language,
                text,
                segments,
                tracks,
                elapsed_ms,
            } => insert_first(
                &mut self.transcripts,
                *transcript,
                Transcript {
                    hlc,
                    model: model.clone(),
                    language: language.clone(),
                    text: text.clone(),
                    segments: segments.clone(),
                    tracks: tracks.clone(),
                    elapsed_ms: *elapsed_ms,
                },
                |t| t.hlc,
            ),
            OpBody::SummaryAdded {
                summary,
                transcript,
                model,
                text,
                action_items,
                open_questions,
            } => insert_first(
                &mut self.summaries,
                *summary,
                Summary {
                    hlc,
                    transcript: *transcript,
                    model: model.clone(),
                    text: text.clone(),
                    action_items: action_items.clone(),
                    open_questions: open_questions.clone(),
                },
                |s| s.hlc,
            ),
            OpBody::MarkerAdded {
                marker,
                at_ms,
                label,
            } => insert_first(
                &mut self.markers,
                *marker,
                Marker {
                    hlc,
                    at_ms: *at_ms,
                    label: label.clone(),
                },
                |m| m.hlc,
            ),
            OpBody::FieldSet {
                field: Field::UserNotes,
                value,
                supersedes,
            } => self.notes.apply(hlc, value, supersedes),
            OpBody::FieldSet { field, value, .. } => match self.fields.get(field) {
                Some(r) if r.hlc >= hlc => false,
                _ => {
                    self.fields.insert(
                        field.clone(),
                        Register {
                            hlc,
                            value: value.clone(),
                        },
                    );
                    true
                }
            },
            OpBody::TagAdded { tag, add } => {
                if self.tags_removed.contains(add) {
                    return false;
                }
                self.tags.entry(tag.clone()).or_default().insert(*add)
            }
            OpBody::TagRemoved { tag, removes } => {
                let mut changed = false;
                for id in removes {
                    changed |= self.tags_removed.insert(*id);
                }
                if let Some(adds) = self.tags.get_mut(tag) {
                    let before = adds.len();
                    adds.retain(|a| !removes.contains(a));
                    changed |= adds.len() != before;
                    if adds.is_empty() {
                        self.tags.remove(tag);
                    }
                }
                changed
            }
        }
    }

    /// The recording's first op has arrived.
    pub fn is_complete(&self) -> bool {
        self.created.is_some()
    }

    /// In the trash or purged.
    pub fn is_deleted(&self) -> bool {
        self.purged.is_some() || !self.tombstones.is_empty()
    }

    pub fn is_purged(&self) -> bool {
        self.purged.is_some()
    }

    /// The newest tombstone, which a restore has to name.
    pub fn latest_tombstone(&self) -> Option<Hlc> {
        self.tombstones.last().copied()
    }

    /// The current value of a field; notes give the shown version.
    pub fn field(&self, field: &Field) -> Option<&str> {
        match field {
            Field::UserNotes => self.notes.shown().and_then(|(_, v)| v),
            f => self.fields.get(f).and_then(|r| r.value.as_deref()),
        }
    }

    /// The stamp of the value a field shows now (also for a cleared one).
    pub fn field_hlc(&self, field: &Field) -> Option<Hlc> {
        match field {
            Field::UserNotes => self.notes.shown().map(|(h, _)| h),
            f => self.fields.get(f).map(|r| r.hlc),
        }
    }

    pub fn title(&self) -> Option<&str> {
        self.field(&Field::UserTitle)
    }

    pub fn notes(&self) -> Option<&str> {
        self.field(&Field::UserNotes)
    }

    pub fn project(&self) -> Option<&str> {
        self.field(&Field::Project)
    }

    pub fn speaker_name(&self, n: u32) -> Option<&str> {
        self.field(&Field::SpeakerName(n))
    }

    /// Tags set now, sorted.
    pub fn tags(&self) -> impl Iterator<Item = &str> {
        self.tags.keys().map(String::as_str)
    }

    pub fn has_tag(&self, tag: &str) -> bool {
        self.tags.contains_key(tag)
    }

    /// The transcript shown: the pinned version if it exists here, else the
    /// newest by stamp.
    pub fn shown_transcript(&self) -> Option<(Uid, &Transcript)> {
        let pinned = self
            .field(&Field::ShownTranscript)
            .and_then(|s| Uid::parse(s).ok())
            .and_then(|id| self.transcripts.get(&id).map(|t| (id, t)));
        pinned.or_else(|| {
            self.transcripts
                .iter()
                .max_by_key(|(_, t)| t.hlc)
                .map(|(id, t)| (*id, t))
        })
    }

    /// The newest summary by stamp.
    pub fn latest_summary(&self) -> Option<(Uid, &Summary)> {
        self.summaries
            .iter()
            .max_by_key(|(_, s)| s.hlc)
            .map(|(id, s)| (*id, s))
    }

    /// A track's offset bounded by the recording: at most the stated
    /// duration, or [`MIN_OFFSET_BOUND_MS`] when that is shorter or unknown,
    /// either way.
    pub fn track_offset_ms(&self, track: &Track) -> i64 {
        let duration = self
            .created
            .as_ref()
            .map_or(0, |c| c.duration_ms.min(MAX_TRACK_OFFSET_MS as u64) as i64);
        let bound = duration.max(MIN_OFFSET_BOUND_MS);
        track.offset_ms.clamp(-bound, bound)
    }

    /// Blobs of the tracks.
    pub fn blobs(&self) -> impl Iterator<Item = &BlobRef> {
        self.tracks.values().map(|t| &t.blob)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_proto::sync::{BlobHash, DeviceId};

    fn h(ms: u64, d: u8) -> Hlc {
        Hlc {
            ms,
            counter: 0,
            device: DeviceId::from_bytes([d; 16]),
        }
    }

    fn op(ms: u64, d: u8, body: OpBody) -> Op {
        Op {
            seq: 1,
            hlc: h(ms, d),
            recording: Uid::from_bytes([7; 16]),
            body,
        }
    }

    fn notes(ms: u64, d: u8, v: &str, sup: &[Hlc]) -> Op {
        op(
            ms,
            d,
            OpBody::FieldSet {
                field: Field::UserNotes,
                value: Some(v.into()),
                supersedes: sup.to_vec(),
            },
        )
    }

    fn fold(ops: &[Op]) -> RecordingState {
        let mut s = RecordingState::default();
        for o in ops {
            s.apply(o);
        }
        s
    }

    #[test]
    fn last_writer_wins_per_field() {
        let a = op(
            5,
            1,
            OpBody::FieldSet {
                field: Field::UserTitle,
                value: Some("a".into()),
                supersedes: vec![],
            },
        );
        let b = op(
            5,
            2,
            OpBody::FieldSet {
                field: Field::UserTitle,
                value: Some("b".into()),
                supersedes: vec![],
            },
        );
        let p = op(
            1,
            1,
            OpBody::FieldSet {
                field: Field::Project,
                value: Some("Arbeit".into()),
                supersedes: vec![],
            },
        );
        for ops in [
            vec![a.clone(), b.clone(), p.clone()],
            vec![b.clone(), p.clone(), a.clone()],
        ] {
            let s = fold(&ops);
            assert_eq!(s.title(), Some("b"), "device breaks the tie");
            assert_eq!(s.project(), Some("Arbeit"));
        }
    }

    #[test]
    fn concurrent_notes_keep_a_conflict_version() {
        let base = notes(1, 1, "base", &[]);
        let mine = notes(5, 1, "mine", &[base.hlc]);
        let theirs = notes(6, 2, "theirs", &[base.hlc]);
        let s = fold(&[base.clone(), mine.clone(), theirs.clone()]);
        assert_eq!(s.notes(), Some("theirs"));
        assert_eq!(s.notes.conflicts(), vec![(mine.hlc, "mine")]);
        assert_eq!(fold(&[theirs.clone(), mine.clone(), base.clone()]), s);

        // resolving names both versions
        let fix = notes(7, 1, "both", &[mine.hlc, theirs.hlc]);
        let r = fold(&[fix.clone(), base.clone(), theirs.clone(), mine.clone()]);
        assert_eq!(r.notes(), Some("both"));
        assert!(r.notes.conflicts().is_empty());
        assert_eq!(r, fold(&[base, mine, theirs, fix]));
    }

    #[test]
    fn sequential_notes_edits_do_not_conflict() {
        let a = notes(1, 1, "a", &[]);
        let b = notes(2, 2, "b", &[a.hlc]);
        let c = notes(3, 1, "c", &[b.hlc]);
        let s = fold(&[c, a, b]);
        assert_eq!(s.notes(), Some("c"));
        assert!(s.notes.conflicts().is_empty());
    }

    #[test]
    fn observed_remove_tags() {
        let add1 = Uid::from_bytes([1; 16]);
        let add2 = Uid::from_bytes([2; 16]);
        let a1 = op(
            1,
            1,
            OpBody::TagAdded {
                tag: "work".into(),
                add: add1,
            },
        );
        let rm = op(
            3,
            1,
            OpBody::TagRemoved {
                tag: "work".into(),
                removes: vec![add1],
            },
        );
        // a concurrent addition the remover did not see survives
        let a2 = op(
            2,
            2,
            OpBody::TagAdded {
                tag: "work".into(),
                add: add2,
            },
        );
        assert!(!fold(&[a1.clone(), rm.clone()]).has_tag("work"));
        assert!(!fold(&[rm.clone(), a1.clone()]).has_tag("work"));
        let s = fold(&[rm.clone(), a2.clone(), a1.clone()]);
        assert!(s.has_tag("work"));
        assert_eq!(s, fold(&[a1, a2, rm]));
    }

    #[test]
    fn tombstone_beats_edits_until_restored() {
        let t1 = op(5, 1, OpBody::Tombstone);
        let edit = op(
            9,
            2,
            OpBody::FieldSet {
                field: Field::UserTitle,
                value: Some("later".into()),
                supersedes: vec![],
            },
        );
        let s = fold(&[t1.clone(), edit.clone()]);
        assert!(s.is_deleted());
        assert_eq!(s.title(), Some("later"));

        let restore = op(10, 1, OpBody::Restored { tombstone: t1.hlc });
        let t2 = op(8, 2, OpBody::Tombstone); // concurrent, after t1
        let r = fold(&[restore.clone(), t1.clone(), edit.clone()]);
        assert!(!r.is_deleted());
        assert_eq!(r, fold(&[t1.clone(), edit.clone(), restore.clone()]));
        let still = fold(&[t1.clone(), t2.clone(), restore.clone()]);
        assert!(still.is_deleted(), "a newer tombstone still wins");
        assert_eq!(still, fold(&[restore, t2, t1]));
    }

    #[test]
    fn purged_drops_content_in_any_order() {
        let track = op(
            2,
            1,
            OpBody::TrackAdded {
                track: Uid::from_bytes([3; 16]),
                blob: BlobRef {
                    hash: BlobHash([1; 32]),
                    size: 1,
                    mime: "audio/ogg".into(),
                },
                role: TrackRole::Mic,
                offset_ms: 0,
                label: None,
            },
        );
        let purge = op(1, 2, OpBody::Purged);
        let a = fold(&[track.clone(), purge.clone()]);
        let b = fold(&[purge, track]);
        assert_eq!(a, b);
        assert!(a.is_purged() && a.tracks.is_empty());
    }

    #[test]
    fn purged_keeps_nothing_but_its_stamp() {
        let created = op(
            1,
            1,
            OpBody::RecordingCreated {
                kind: RecordingKind::Memo,
                started_ms: 1,
                duration_ms: 2,
                language: Some("de".into()),
                source: Some("ios".into()),
            },
        );
        let t = op(2, 1, OpBody::Tombstone);
        let purge = op(3, 2, OpBody::Purged);
        let late = op(4, 1, OpBody::Restored { tombstone: t.hlc });
        let s = fold(&[created.clone(), t.clone(), purge.clone(), late.clone()]);
        assert_eq!(
            s,
            RecordingState {
                purged: Some(purge.hlc),
                ..Default::default()
            }
        );
        assert_eq!(s, fold(&[late, purge, t, created]));
    }

    #[test]
    fn a_restore_naming_a_later_tombstone_is_ignored() {
        let t = op(10, 1, OpBody::Tombstone);
        // stamped before the tombstone it names: forged or broken
        let early = op(5, 2, OpBody::Restored { tombstone: t.hlc });
        let s = fold(&[early.clone(), t.clone()]);
        assert!(s.is_deleted());
        assert_eq!(s.restored, None);
        assert_eq!(s, fold(&[t.clone(), early]));
        // a restore that names a stamp far in the future cannot cancel
        // tombstones still to come
        let future = op(6, 2, OpBody::Restored { tombstone: h(u64::MAX, 9) });
        let later = op(20, 1, OpBody::Tombstone);
        assert!(fold(&[future, later]).is_deleted());
    }

    #[test]
    fn notes_cannot_supersede_later_versions() {
        let later = notes(10, 1, "later", &[]);
        // stamped before the version it claims to replace
        let early = notes(5, 2, "early", &[later.hlc]);
        let s = fold(&[later.clone(), early.clone()]);
        assert_eq!(s.notes(), Some("later"));
        assert_eq!(s.notes.conflicts(), vec![(early.hlc, "early")]);
        assert_eq!(s, fold(&[early, later]));
    }

    #[test]
    fn track_offsets_from_peers_are_bounded() {
        let track = |id: u8, offset_ms: i64| {
            op(
                2,
                1,
                OpBody::TrackAdded {
                    track: Uid::from_bytes([id; 16]),
                    blob: BlobRef {
                        hash: BlobHash([id; 32]),
                        size: 1,
                        mime: "audio/ogg".into(),
                    },
                    role: TrackRole::Phone,
                    offset_ms,
                    label: None,
                },
            )
        };
        let created = op(
            1,
            1,
            OpBody::RecordingCreated {
                kind: RecordingKind::Meeting,
                started_ms: 0,
                duration_ms: 8 * 3600 * 1000,
                language: None,
                source: None,
            },
        );
        let s = fold(&[track(1, i64::MAX), track(2, i64::MIN), track(3, -1500)]);
        let off = |s: &RecordingState, id: u8| s.tracks[&Uid::from_bytes([id; 16])].offset_ms;
        assert_eq!(off(&s, 1), MAX_TRACK_OFFSET_MS);
        assert_eq!(off(&s, 2), -MAX_TRACK_OFFSET_MS);
        assert_eq!(off(&s, 3), -1500);
        let t1 = &s.tracks[&Uid::from_bytes([1; 16])];
        assert_eq!(s.track_offset_ms(t1), MIN_OFFSET_BOUND_MS, "no duration known yet");
        let with = fold(&[created, track(1, i64::MAX)]);
        let t1 = &with.tracks[&Uid::from_bytes([1; 16])];
        assert_eq!(with.track_offset_ms(t1), 8 * 3600 * 1000, "the recording's duration");
    }

    #[test]
    fn same_id_twice_keeps_the_earlier() {
        let id = Uid::from_bytes([4; 16]);
        let m = |ms, at| {
            op(
                ms,
                1,
                OpBody::MarkerAdded {
                    marker: id,
                    at_ms: at,
                    label: None,
                },
            )
        };
        let s = fold(&[m(5, 50), m(3, 30)]);
        assert_eq!(s.markers[&id].at_ms, 30);
        assert_eq!(s, fold(&[m(3, 30), m(5, 50)]));
    }

    #[test]
    fn state_round_trips_through_json() {
        let base = notes(1, 1, "n", &[]);
        let s = fold(&[
            base.clone(),
            notes(2, 2, "m", &[h(0, 9)]),
            op(
                3,
                1,
                OpBody::FieldSet {
                    field: Field::SpeakerName(2),
                    value: Some("Anna".into()),
                    supersedes: vec![],
                },
            ),
            op(
                4,
                1,
                OpBody::TagAdded {
                    tag: "x".into(),
                    add: Uid::from_bytes([5; 16]),
                },
            ),
            op(5, 1, OpBody::Tombstone),
        ]);
        let j = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<RecordingState>(&j).unwrap(), s);
        assert_eq!(s.speaker_name(2), Some("Anna"));
    }
}
