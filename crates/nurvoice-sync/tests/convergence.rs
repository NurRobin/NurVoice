//! Property tests: replicas that make random interleaved changes and swap
//! ops in random order, with gaps and duplicates, end in the same state.
#![cfg(feature = "sqlite")]

use std::collections::BTreeMap;

use nurvoice_proto::sync::{
    BlobHash, BlobRef, DeviceId, Field, MAX_CLOCK_SKEW_MS, Op, OpBody, RecordingKind, TrackRole,
    Uid, VersionVector,
};
use nurvoice_sync::{MemoryStore, RecordingState, Replica, SqliteStore, Store};
use proptest::prelude::*;

/// Small deterministic generator for shuffles and duplicates.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in (1..v.len()).rev() {
            v.swap(i, self.below(i + 1));
        }
    }
    /// A shuffled copy where some ops appear twice and, unless `all`, some
    /// are left out.
    fn mess(&mut self, ops: &[Op], all: bool) -> Vec<Op> {
        let mut out = Vec::new();
        for op in ops {
            if all || self.below(3) > 0 {
                out.push(op.clone());
            }
            if self.below(4) == 0 {
                out.push(op.clone());
            }
        }
        self.shuffle(&mut out);
        out
    }
}

#[derive(Clone, Debug)]
enum Edit {
    Create(u8),
    Title(u8),
    ClearTitle,
    Notes(u8),
    ResolveNotes(u8),
    Project(u8),
    Speaker(u8, u8),
    AddTag(u8),
    RemoveTag(u8),
    Delete,
    Restore,
    Purge,
    Track(u8),
    Transcript(u8),
    ShowTranscript,
    Summary,
    Marker(u8),
}

fn edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        3 => (0..3u8).prop_map(Edit::Create),
        3 => (0..4u8).prop_map(Edit::Title),
        1 => Just(Edit::ClearTitle),
        4 => (0..4u8).prop_map(Edit::Notes),
        2 => (0..4u8).prop_map(Edit::ResolveNotes),
        1 => (0..3u8).prop_map(Edit::Project),
        1 => (0..2u8, 0..3u8).prop_map(|(a, b)| Edit::Speaker(a, b)),
        3 => (0..3u8).prop_map(Edit::AddTag),
        3 => (0..3u8).prop_map(Edit::RemoveTag),
        2 => Just(Edit::Delete),
        2 => Just(Edit::Restore),
        // rare, or most runs end with everything purged
        1 => Just(Edit::Purge),
        2 => (0..4u8).prop_map(Edit::Track),
        2 => (0..3u8).prop_map(Edit::Transcript),
        1 => Just(Edit::ShowTranscript),
        1 => Just(Edit::Summary),
        1 => (0..3u8).prop_map(Edit::Marker),
    ]
}

#[derive(Clone, Debug)]
enum Step {
    /// A local change on `replica` to recording `rec`, `advance` ms later.
    Edit {
        replica: usize,
        rec: u8,
        edit: Edit,
        advance: u16,
    },
    /// Some of `from`'s ops, shuffled, with duplicates and gaps.
    Deliver { from: usize, to: usize, seed: u64 },
    /// One `POST /v1/sync` round, possibly cut short by `limit`.
    Round {
        client: usize,
        server: usize,
        limit: Option<u8>,
        push: bool,
    },
}

fn steps(n: usize) -> impl Strategy<Value = Vec<Step>> {
    let step = prop_oneof![
        6 => (0..n, 0..2u8, edit(), 0..3000u16).prop_map(|(replica, rec, edit, advance)| Step::Edit {
            replica,
            rec,
            edit,
            advance
        }),
        2 => (0..n, 0..n, any::<u64>()).prop_map(|(from, to, seed)| Step::Deliver { from, to, seed }),
        1 => (0..n, 0..n, proptest::option::of(1..6u8), any::<bool>())
            .prop_map(|(client, server, limit, push)| Step::Round { client, server, limit, push }),
    ];
    prop::collection::vec(step, 1..60)
}

/// Per replica its clock offset; now and then one runs more than a day ahead.
fn offsets(n: usize) -> impl Strategy<Value = Vec<i64>> {
    prop::collection::vec(
        prop_oneof![
            9 => -5_000i64..5_000,
            1 => Just((MAX_CLOCK_SKEW_MS + 3_600_000) as i64),
        ],
        n,
    )
}

fn rec_id(n: u8) -> Uid {
    Uid::from_bytes([n + 1; 16])
}

struct World<S: Store> {
    replicas: Vec<Replica<S>>,
    offsets: Vec<i64>,
    time: u64,
}

impl<S: Store> World<S> {
    fn new(n: usize, offsets: Vec<i64>, mut mk: impl FnMut() -> S) -> Self {
        let replicas = (0..n)
            .map(|i| {
                Replica::open_with_device(mk(), DeviceId::from_bytes([0x10 + i as u8; 16])).unwrap()
            })
            .collect();
        Self {
            replicas,
            offsets,
            time: 1_700_000_000_000,
        }
    }

    fn wall(&self, i: usize) -> u64 {
        self.time.saturating_add_signed(self.offsets[i])
    }

    fn all_ops(&self, i: usize) -> Vec<Op> {
        self.replicas[i]
            .ops_since(&VersionVector::default(), None)
            .unwrap()
            .0
    }

    fn edit(&mut self, i: usize, rec: Uid, edit: &Edit) {
        let wall = self.wall(i);
        let r = &mut self.replicas[i];
        let state = r.recording(rec).unwrap().unwrap_or_default();
        match edit {
            Edit::Create(k) => {
                let kind = [
                    RecordingKind::Memo,
                    RecordingKind::Note,
                    RecordingKind::Meeting,
                ][*k as usize];
                r.record(
                    rec,
                    OpBody::RecordingCreated {
                        kind,
                        started_ms: wall,
                        duration_ms: 1000,
                        language: None,
                        source: Some(format!("r{i}")),
                    },
                    wall,
                )
                .unwrap();
            }
            Edit::Title(v) => {
                r.set_field(rec, Field::UserTitle, Some(format!("t{v}")), wall)
                    .unwrap();
            }
            Edit::ClearTitle => {
                r.set_field(rec, Field::UserTitle, None, wall).unwrap();
            }
            Edit::Notes(v) => {
                r.set_field(rec, Field::UserNotes, Some(format!("n{v}@{i}")), wall)
                    .unwrap();
            }
            Edit::ResolveNotes(v) => {
                r.resolve_notes(rec, Some(format!("resolved{v}")), wall)
                    .unwrap();
            }
            Edit::Project(v) => {
                r.set_field(rec, Field::Project, Some(format!("p{v}")), wall)
                    .unwrap();
            }
            Edit::Speaker(n, v) => {
                r.set_field(
                    rec,
                    Field::SpeakerName(*n as u32),
                    Some(format!("s{v}")),
                    wall,
                )
                .unwrap();
            }
            Edit::AddTag(t) => {
                r.add_tag(rec, &format!("tag{t}"), wall).unwrap();
            }
            Edit::RemoveTag(t) => {
                r.remove_tag(rec, &format!("tag{t}"), wall).unwrap();
            }
            Edit::Delete => {
                r.delete(rec, wall).unwrap();
            }
            Edit::Restore => {
                r.restore(rec, wall).unwrap();
            }
            Edit::Purge => {
                r.purge(rec, wall).unwrap();
            }
            Edit::Track(b) => {
                r.add_track(
                    rec,
                    BlobRef {
                        hash: BlobHash([*b; 32]),
                        size: 100 + *b as u64,
                        mime: "audio/ogg; codecs=opus".into(),
                    },
                    TrackRole::Mic,
                    0,
                    wall,
                )
                .unwrap();
            }
            Edit::Transcript(v) => {
                r.record(
                    rec,
                    OpBody::TranscriptAdded {
                        transcript: Uid::new(),
                        model: ["ios-speech", "large-v3", "manual"][*v as usize].into(),
                        language: Some("de".into()),
                        text: format!("text {v} from {i}"),
                        segments: vec![],
                        tracks: state.tracks.keys().copied().collect(),
                        elapsed_ms: None,
                    },
                    wall,
                )
                .unwrap();
            }
            Edit::ShowTranscript => {
                if let Some(t) = state.transcripts.keys().next() {
                    r.set_field(rec, Field::ShownTranscript, Some(t.to_string()), wall)
                        .unwrap();
                }
            }
            Edit::Summary => {
                let transcript = state
                    .shown_transcript()
                    .map(|(id, _)| id)
                    .unwrap_or_default();
                r.record(
                    rec,
                    OpBody::SummaryAdded {
                        summary: Uid::new(),
                        transcript,
                        model: "m".into(),
                        text: format!("summary from {i}"),
                        action_items: vec!["a".into()],
                        open_questions: vec![],
                    },
                    wall,
                )
                .unwrap();
            }
            Edit::Marker(at) => {
                r.record(
                    rec,
                    OpBody::MarkerAdded {
                        marker: Uid::new(),
                        at_ms: *at as u64 * 100,
                        label: None,
                    },
                    wall,
                )
                .unwrap();
            }
        }
    }

    fn step(&mut self, s: &Step) {
        match s {
            Step::Edit {
                replica,
                rec,
                edit,
                advance,
            } => {
                self.time += *advance as u64;
                self.edit(*replica, rec_id(*rec), edit);
            }
            Step::Deliver { from, to, seed } => {
                let ops = Rng::new(*seed).mess(&self.all_ops(*from), false);
                let wall = self.wall(*to);
                self.replicas[*to].receive(ops, wall).unwrap();
            }
            Step::Round {
                client,
                server,
                limit,
                push,
            } => {
                if client == server {
                    return;
                }
                let server_have = self.replicas[*server].version_vector().unwrap();
                let req = self.replicas[*client]
                    .sync_request(
                        push.then_some(&server_have),
                        limit.map(|l| l as usize),
                        limit.map(|l| l as u32),
                    )
                    .unwrap();
                let wall = self.wall(*server);
                let resp = self.replicas[*server].handle_sync(req, wall).unwrap();
                // beyond the limit only purges sent ahead of their stubs
                let ahead = resp.ops.iter().filter(|o| o.body == OpBody::Purged).count();
                assert!(resp.ops.len() <= limit.map_or(usize::MAX, |l| l as usize + ahead));
                let wall = self.wall(*client);
                self.replicas[*client].absorb(resp, wall).unwrap();
            }
        }
    }

    /// Everyone gets every op, messed up and in random chunks.
    fn exchange_all(&mut self, seed: u64) {
        let mut rng = Rng::new(seed);
        let mut union = Vec::new();
        for i in 0..self.replicas.len() {
            union.extend(self.all_ops(i));
        }
        for i in 0..self.replicas.len() {
            let mut ops = rng.mess(&union, true);
            let wall = self.wall(i);
            while !ops.is_empty() {
                let n = 1 + rng.below(ops.len());
                let chunk: Vec<Op> = ops.drain(..n).collect();
                self.replicas[i].receive(chunk, wall).unwrap();
            }
        }
    }

    fn states(&self, i: usize) -> BTreeMap<Uid, RecordingState> {
        let r = &self.replicas[i];
        r.recordings()
            .unwrap()
            .into_iter()
            .map(|id| (id, r.recording(id).unwrap().unwrap()))
            .collect()
    }
}

/// Folds ops one by one into a fresh observer whose clock reads `wall`.
fn observe(ops: Vec<Op>, wall: u64) -> BTreeMap<Uid, RecordingState> {
    let mut r =
        Replica::open_with_device(MemoryStore::new(), DeviceId::from_bytes([0xee; 16])).unwrap();
    for op in ops {
        r.receive([op], wall).unwrap();
    }
    assert_eq!(r.pending_count().unwrap(), 0);
    r.recordings()
        .unwrap()
        .into_iter()
        .map(|id| (id, r.recording(id).unwrap().unwrap()))
        .collect()
}

fn check<S: Store>(n: usize, offsets: Vec<i64>, steps: &[Step], seed: u64, mk: impl FnMut() -> S) {
    let mut w = World::new(n, offsets, mk);
    for s in steps {
        w.step(s);
    }
    // ops from a clock more than a day ahead wait until the others' clocks
    // come close enough; let that much time pass before the final exchange
    w.time += 2 * 3_600_000;
    w.exchange_all(seed);

    // convergence
    let vv = w.replicas[0].version_vector().unwrap();
    let states = w.states(0);
    for i in 0..n {
        assert_eq!(
            w.replicas[i].pending_count().unwrap(),
            0,
            "replica {i} waits"
        );
        assert_eq!(
            w.replicas[i].version_vector().unwrap(),
            vv,
            "vector of replica {i}"
        );
        assert_eq!(w.states(i), states, "state of replica {i}");
    }

    // idempotence: everything again changes nothing
    let all = w.all_ops(0);
    let wall = w.wall(0);
    let report = w.replicas[0].receive(all.clone(), wall).unwrap();
    assert_eq!(report.applied, 0);
    assert!(report.changed.is_empty());
    assert_eq!(w.states(0), states);

    // commutativity: two other orders, op by op, give the same states
    let mut rng = Rng::new(seed ^ 0x5eed);
    let mut a = all.clone();
    rng.shuffle(&mut a);
    let mut b = all.clone();
    b.reverse();
    assert_eq!(observe(a, w.time), states);
    assert_eq!(observe(b, w.time), states);

    // blobs: a blob is missing exactly where it is referenced and was not made
    for i in 0..n {
        let missing = w.replicas[i].missing_blobs().unwrap();
        for blob in &missing {
            assert!(w.replicas[i].blob_state(&blob.hash).unwrap().is_none());
            assert!(
                states
                    .values()
                    .any(|s| s.blobs().any(|b| b.hash == blob.hash))
            );
        }
        for s in states.values() {
            for b in s.blobs() {
                let have = w.replicas[i].blob_state(&b.hash).unwrap().is_some();
                assert!(have || missing.iter().any(|m| m.hash == b.hash));
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    #[test]
    fn two_replicas_converge((offsets, steps) in (offsets(2), steps(2)), seed in any::<u64>()) {
        check(2, offsets, &steps, seed, MemoryStore::new);
    }

    #[test]
    fn three_replicas_converge((offsets, steps) in (offsets(3), steps(3)), seed in any::<u64>()) {
        check(3, offsets, &steps, seed, MemoryStore::new);
    }
}

/// Full sync through rounds of at most `limit` ops; panics if it does not
/// finish in `max_rounds`.
fn sync_rounds<S: Store>(client: &mut Replica<S>, server: &mut Replica<S>, limit: usize, wall: u64, max_rounds: usize) {
    let mut server_have: Option<VersionVector> = None;
    for _ in 0..max_rounds {
        let req = client.sync_request(server_have.as_ref(), Some(limit), Some(limit as u32)).unwrap();
        let resp = server.handle_sync(req, wall).unwrap();
        let more = resp.more;
        server_have = Some(resp.have.clone());
        client.absorb(resp, wall).unwrap();
        if !more && !client.needs_push(server_have.as_ref().unwrap()).unwrap() {
            return;
        }
    }
    panic!("sync does not finish in {max_rounds} rounds");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]

    /// Purges further behind their stubs than a round carries: rounds with
    /// a small limit still finish, in either direction, and both sides end
    /// level.
    #[test]
    fn limited_rounds_get_past_old_purges(
        edits in prop::collection::vec((0..2usize, 0..6u8, 0..4u8), 4..40),
        purges in prop::collection::vec((0..2usize, 0..6u8, 0..40usize), 1..4),
        limit in 1..4usize,
        push in any::<bool>(),
    ) {
        let t = 1_700_000_000_000u64;
        let mut r: Vec<Replica<MemoryStore>> = (0..2)
            .map(|i| Replica::open_with_device(MemoryStore::new(), DeviceId::from_bytes([0x20 + i as u8; 16])).unwrap())
            .collect();
        // each side edits recordings of its own (0..3 or 3..6), a purge
        // comes after the edit it names
        let own = |side: usize, n: u8| rec_id(n % 3 + 3 * side as u8);
        for (i, &(side, n, what)) in edits.iter().enumerate() {
            let now = t + i as u64;
            let rec = own(side, n);
            if r[side].recording(rec).unwrap().is_none() {
                r[side].record(rec, OpBody::RecordingCreated {
                    kind: RecordingKind::Memo, started_ms: t, duration_ms: 1, language: None, source: None,
                }, now).unwrap();
            }
            match what {
                0 => { r[side].set_field(rec, Field::UserTitle, Some(format!("t{i}")), now).unwrap(); }
                1 => { r[side].add_tag(rec, "x", now).unwrap(); }
                2 => { r[side].set_field(rec, Field::UserNotes, Some(format!("n{i}")), now).unwrap(); }
                _ => {
                    r[side].add_track(rec, BlobRef { hash: BlobHash([n; 32]), size: 1, mime: "audio/ogg".into() },
                        TrackRole::Mic, 0, now).unwrap();
                }
            }
            for &(ps, pn, at) in &purges {
                if at == i && ps == side && r[side].recording(own(ps, pn)).unwrap().is_some() {
                    r[side].purge(own(ps, pn), now).unwrap();
                }
            }
        }
        let wall = t + 100_000;
        let (a, b) = r.split_at_mut(1);
        let (client, server) = if push { (&mut a[0], &mut b[0]) } else { (&mut b[0], &mut a[0]) };
        sync_rounds(client, server, limit, wall, 400);
        prop_assert_eq!(client.version_vector().unwrap(), server.version_vector().unwrap());
        prop_assert_eq!(client.pending_count().unwrap(), 0);
        prop_assert_eq!(server.pending_count().unwrap(), 0);
        let states = |x: &Replica<MemoryStore>| -> BTreeMap<Uid, RecordingState> {
            x.recordings().unwrap().into_iter().map(|u| (u, x.recording(u).unwrap().unwrap())).collect()
        };
        prop_assert_eq!(states(client), states(server));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn three_sqlite_replicas_converge((offsets, steps) in (offsets(3), steps(3)), seed in any::<u64>()) {
        check(3, offsets, &steps, seed, || SqliteStore::open_in_memory().unwrap());
    }

    /// The same ops give the same state in both stores.
    #[test]
    fn stores_agree((offsets, steps) in (offsets(2), steps(2)), seed in any::<u64>()) {
        let mut w = World::new(2, offsets, MemoryStore::new);
        for s in &steps {
            w.step(s);
        }
        w.time += 2 * 3_600_000;
        w.exchange_all(seed);
        let ops = w.all_ops(0);
        let mut sql = Replica::open(SqliteStore::open_in_memory().unwrap()).unwrap();
        sql.receive(Rng::new(seed).mess(&ops, true), w.time).unwrap();
        let states: BTreeMap<_, _> = sql
            .recordings()
            .unwrap()
            .into_iter()
            .map(|id| (id, sql.recording(id).unwrap().unwrap()))
            .collect();
        prop_assert_eq!(states, w.states(0));
        prop_assert_eq!(sql.version_vector().unwrap(), w.replicas[0].version_vector().unwrap());
        // the observer made nothing itself, so it misses every referenced blob
        let missing: Vec<_> = sql.missing_blobs().unwrap().into_iter().map(|b| b.hash).collect();
        let referenced: std::collections::BTreeSet<_> =
            w.states(0).values().flat_map(|s| s.blobs().map(|b| b.hash).collect::<Vec<_>>()).collect();
        prop_assert_eq!(missing, referenced.into_iter().collect::<Vec<_>>());
    }
}
