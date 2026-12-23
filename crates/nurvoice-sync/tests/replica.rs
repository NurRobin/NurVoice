//! Scenarios of the engine: sync rounds, gaps, clocks, blobs, persistence.
#![cfg(feature = "sqlite")]

use nurvoice_proto::sync::{
    BlobHash, BlobRef, DeviceId, Field, Hlc, MAX_CLOCK_SKEW_MS, Op, OpBody, RecordingKind,
    SyncRequest, TrackRole, Uid, VersionVector,
};
use nurvoice_sync::{BlobState, MemoryStore, Replica, SqliteStore, Store};

const T: u64 = 1_700_000_000_000;

fn mem(n: u8) -> Replica<MemoryStore> {
    Replica::open_with_device(MemoryStore::new(), DeviceId::from_bytes([n; 16])).unwrap()
}

fn blob(n: u8) -> BlobRef {
    BlobRef {
        hash: BlobHash([n; 32]),
        size: 1000,
        mime: "audio/ogg; codecs=opus".into(),
    }
}

/// Full sync between a client and a server through `POST /v1/sync` rounds
/// of at most `limit` ops; returns the number of rounds.
fn sync<A: Store, B: Store>(client: &mut Replica<A>, server: &mut Replica<B>, limit: u32) -> usize {
    let mut server_have: Option<VersionVector> = None;
    for round in 1..100 {
        let req = client
            .sync_request(server_have.as_ref(), Some(limit as usize), Some(limit))
            .unwrap();
        let resp = server.handle_sync(req, T).unwrap();
        // beyond the limit only purges sent ahead of their stubs
        let ahead = resp.ops.iter().filter(|o| o.body == OpBody::Purged).count();
        assert!(resp.ops.len() <= limit as usize + ahead);
        let more = resp.more;
        server_have = Some(resp.have.clone());
        let r = client.absorb(resp, T).unwrap();
        if !more && r.rotated_from.is_none() && !client.needs_push(server_have.as_ref().unwrap()).unwrap() {
            return round;
        }
    }
    panic!("sync does not finish");
}

#[test]
fn sync_rounds_bring_both_sides_level() {
    let mut phone = mem(1);
    let mut pc = mem(2);
    let (rec, _) = phone
        .create_recording(RecordingKind::Memo, T, 4000, Some("ios".into()), T)
        .unwrap();
    phone
        .add_track(rec, blob(7), TrackRole::Mic, 0, T + 1)
        .unwrap();
    phone
        .set_field(rec, Field::UserTitle, Some("Einkauf".into()), T + 2)
        .unwrap();
    phone.add_tag(rec, "privat", T + 3).unwrap();
    for i in 0..10 {
        pc.create_recording(RecordingKind::Meeting, T, 1, None, T + i)
            .unwrap();
    }

    let rounds = sync(&mut phone, &mut pc, 3);
    assert!(rounds > 3, "the limit splits the exchange");
    assert_eq!(
        phone.version_vector().unwrap(),
        pc.version_vector().unwrap()
    );
    assert_eq!(pc.recordings().unwrap().len(), 11);
    let s = pc.recording(rec).unwrap().unwrap();
    assert_eq!(s.title(), Some("Einkauf"));
    assert!(s.has_tag("privat"));
    assert_eq!(s, phone.recording(rec).unwrap().unwrap());

    // the PC lacks the audio until it is uploaded
    assert_eq!(pc.missing_blobs().unwrap(), vec![blob(7)]);
    let req = phone.sync_request(None, None, None).unwrap();
    let resp = pc.handle_sync(req, T).unwrap();
    assert_eq!(resp.want_blobs, vec![blob(7).hash]);
    assert!(phone.missing_blobs().unwrap().is_empty());
    pc.blob_stored(&blob(7).hash).unwrap();
    assert!(pc.missing_blobs().unwrap().is_empty());

    // "not on this device" is no delete and not missing either
    phone.blob_evicted(&blob(7).hash).unwrap();
    assert!(phone.missing_blobs().unwrap().is_empty());
    assert_eq!(
        phone.blob_state(&blob(7).hash).unwrap(),
        Some(BlobState::Evicted)
    );
    phone.blob_lost(&blob(7).hash).unwrap();
    assert_eq!(phone.missing_blobs().unwrap(), vec![blob(7)]);
}

#[test]
fn gapped_ops_wait_for_their_predecessors() {
    let mut a = mem(1);
    let rec = Uid::from_bytes([5; 16]);
    let ops: Vec<Op> = (0..4)
        .map(|i| {
            a.set_field(rec, Field::UserTitle, Some(format!("v{i}")), T + i)
                .unwrap()
        })
        .collect();

    let mut b = mem(2);
    let r = b
        .receive([ops[3].clone(), ops[2].clone(), ops[2].clone()], T)
        .unwrap();
    assert_eq!((r.applied, r.duplicates, r.waiting), (0, 1, 2));
    assert!(b.recording(rec).unwrap().is_none());
    assert_eq!(b.version_vector().unwrap(), VersionVector::default());

    let r = b.receive([ops[1].clone()], T).unwrap();
    assert_eq!((r.applied, r.waiting), (0, 3));

    let r = b.receive([ops[0].clone()], T).unwrap();
    assert_eq!((r.applied, r.waiting), (4, 0));
    assert_eq!(b.recording(rec).unwrap().unwrap().title(), Some("v3"));
    assert_eq!(b.version_vector().unwrap().get(&a.device()), 4);

    let r = b.receive(ops.clone(), T).unwrap();
    assert_eq!((r.applied, r.duplicates), (0, 4));
    assert!(r.changed.is_empty());
}

#[test]
fn invalid_seqs_are_rejected() {
    let mut a = mem(1);
    let rec = Uid::from_bytes([5; 16]);
    let mut op = a.delete(rec, T).unwrap();
    op.seq = 0;
    let mut b = mem(2);
    let r = b.receive([op.clone()], T).unwrap();
    assert_eq!(r.rejected, 1);
    op.seq = u64::MAX;
    assert_eq!(b.receive([op], T).unwrap().rejected, 1);
    assert_eq!(b.pending_count().unwrap(), 0);
}

#[test]
fn clock_follows_peers_but_not_a_broken_one() {
    let mut a = mem(1);
    let mut b = mem(2);
    let rec = Uid::from_bytes([5; 16]);

    // b's clock is ten seconds ahead: a's next stamp still comes after
    let ahead = b
        .set_field(rec, Field::UserTitle, Some("b".into()), T + 10_000)
        .unwrap();
    a.receive([ahead.clone()], T).unwrap();
    let mine = a
        .set_field(rec, Field::UserTitle, Some("a".into()), T)
        .unwrap();
    assert!(mine.hlc > ahead.hlc);
    assert_eq!(a.recording(rec).unwrap().unwrap().title(), Some("a"));

    // a stamp two days ahead waits, and the clock stays put
    let mut broken = mem(3);
    let far = broken
        .set_field(
            rec,
            Field::Project,
            Some("x".into()),
            T + 2 * MAX_CLOCK_SKEW_MS,
        )
        .unwrap();
    let r = a.receive([far.clone()], T).unwrap();
    assert_eq!((r.applied, r.clock_skewed, r.waiting), (0, 1, 1));
    assert_eq!(a.recording(rec).unwrap().unwrap().project(), None);
    assert_eq!(a.version_vector().unwrap().get(&broken.device()), 0);
    let next = a.delete(rec, T + 1).unwrap();
    assert!(next.hlc.ms < T + MAX_CLOCK_SKEW_MS);
    // once the local clock is close enough, the op offered again is merged
    let r = a.receive([far], T + MAX_CLOCK_SKEW_MS + 1).unwrap();
    assert_eq!((r.applied, r.clock_skewed, r.waiting), (1, 0, 0));
    assert_eq!(a.recording(rec).unwrap().unwrap().project(), Some("x"));
}

#[test]
fn ops_from_far_ahead_hold_back_their_successors() {
    let mut broken = mem(3);
    let rec = Uid::from_bytes([5; 16]);
    let future = T + 2 * MAX_CLOCK_SKEW_MS;
    // a tombstone from the future and a restore that names it: neither may
    // land before its time, or the restore could cancel deletes to come
    broken.delete(rec, future).unwrap();
    broken.restore(rec, future + 1).unwrap();
    let (ops, _) = broken.ops_since(&VersionVector::default(), None).unwrap();
    let mut a = mem(1);
    let r = a.receive(ops.clone(), T).unwrap();
    assert_eq!((r.applied, r.clock_skewed, r.waiting), (0, 1, 2));
    assert!(a.recording(rec).unwrap().is_none());
    let r = a.receive(ops, future).unwrap();
    assert_eq!((r.applied, r.waiting), (2, 0));
    assert!(!a.recording(rec).unwrap().unwrap().is_deleted());
}

#[test]
fn ops_from_absurdly_far_ahead_are_not_held() {
    let mut broken = mem(3);
    let rec = Uid::from_bytes([5; 16]);
    broken
        .delete(rec, T + nurvoice_sync::MAX_HOLD_AHEAD_MS + 1)
        .unwrap();
    let (ops, _) = broken.ops_since(&VersionVector::default(), None).unwrap();
    let mut a = mem(1);
    let r = a.receive(ops, T).unwrap();
    assert_eq!((r.applied, r.rejected, r.waiting), (0, 1, 0));
}

#[test]
fn concurrent_notes_show_a_conflict_until_resolved() {
    let mut a = mem(1);
    let mut b = mem(2);
    let rec = Uid::from_bytes([5; 16]);
    a.set_field(rec, Field::UserNotes, Some("Basis".into()), T)
        .unwrap();
    sync(&mut a, &mut b, 50);

    a.set_field(rec, Field::UserNotes, Some("von A".into()), T + 10)
        .unwrap();
    b.set_field(rec, Field::UserNotes, Some("von B".into()), T + 20)
        .unwrap();
    // a edits again on top of its own version: still one conflict, not two
    a.set_field(rec, Field::UserNotes, Some("von A, mehr".into()), T + 30)
        .unwrap();
    sync(&mut a, &mut b, 50);

    for r in [&a, &b] {
        let s = r.recording(rec).unwrap().unwrap();
        assert_eq!(s.notes(), Some("von A, mehr"));
        let conflicts: Vec<&str> = s.notes.conflicts().into_iter().map(|(_, v)| v).collect();
        assert_eq!(conflicts, vec!["von B"]);
    }

    b.resolve_notes(rec, Some("beides".into()), T + 40).unwrap();
    sync(&mut a, &mut b, 50);
    let s = a.recording(rec).unwrap().unwrap();
    assert_eq!(s.notes(), Some("beides"));
    assert!(s.notes.conflicts().is_empty());
}

#[test]
fn delete_beats_a_concurrent_edit_and_restore_brings_it_back() {
    let mut a = mem(1);
    let mut b = mem(2);
    let (rec, _) = a
        .create_recording(RecordingKind::Note, T, 1, None, T)
        .unwrap();
    sync(&mut a, &mut b, 50);
    a.delete(rec, T + 10).unwrap();
    b.set_field(rec, Field::UserTitle, Some("neu".into()), T + 20)
        .unwrap();
    b.add_tag(rec, "wichtig", T + 21).unwrap();
    sync(&mut a, &mut b, 50);
    let s = b.recording(rec).unwrap().unwrap();
    assert!(s.is_deleted());
    assert_eq!(s.title(), Some("neu"));

    assert!(b.restore(rec, T + 30).unwrap().is_some());
    assert!(
        b.restore(rec, T + 31).unwrap().is_none(),
        "nothing left to restore"
    );
    sync(&mut a, &mut b, 50);
    let s = a.recording(rec).unwrap().unwrap();
    assert!(!s.is_deleted());
    assert!(s.has_tag("wichtig"));

    assert!(a.remove_tag(rec, "wichtig", T + 40).unwrap().is_some());
    assert!(a.remove_tag(rec, "fehlt", T + 41).unwrap().is_none());
    a.add_track(rec, blob(3), TrackRole::Mic, 0, T + 42)
        .unwrap();
    sync(&mut a, &mut b, 50);
    assert_eq!(b.missing_blobs().unwrap(), vec![blob(3)]);

    a.purge(rec, T + 50).unwrap();
    sync(&mut a, &mut b, 50);
    let s = b.recording(rec).unwrap().unwrap();
    assert!(s.is_purged() && s.is_deleted());
    assert!(s.tracks.is_empty() && s.title().is_none());
    assert!(
        b.missing_blobs().unwrap().is_empty(),
        "a purged recording wants no audio"
    );
}

#[test]
fn transcripts_accumulate_and_one_can_be_pinned() {
    let mut a = mem(1);
    let mut b = mem(2);
    let rec = Uid::from_bytes([5; 16]);
    let t = |id: u8, model: &str, text: &str| OpBody::TranscriptAdded {
        transcript: Uid::from_bytes([id; 16]),
        model: model.into(),
        language: None,
        text: text.into(),
        segments: vec![],
        tracks: vec![],
        elapsed_ms: None,
    };
    a.record(rec, t(1, "ios-speech", "vorab"), T).unwrap();
    b.record(rec, t(2, "large-v3", "genau"), T + 5).unwrap();
    sync(&mut a, &mut b, 50);
    let s = a.recording(rec).unwrap().unwrap();
    assert_eq!(s.transcripts.len(), 2);
    assert_eq!(s.shown_transcript().unwrap().1.text, "genau");

    a.set_field(
        rec,
        Field::ShownTranscript,
        Some(Uid::from_bytes([1; 16]).to_string()),
        T + 9,
    )
    .unwrap();
    sync(&mut a, &mut b, 50);
    assert_eq!(
        b.recording(rec)
            .unwrap()
            .unwrap()
            .shown_transcript()
            .unwrap()
            .1
            .text,
        "vorab"
    );
}

#[test]
fn ops_since_respects_limit_and_order() {
    let mut a = mem(1);
    let mut b = mem(2);
    let rec = Uid::from_bytes([5; 16]);
    for i in 0..5 {
        a.set_field(rec, Field::UserTitle, Some(format!("a{i}")), T + 2 * i)
            .unwrap();
        b.set_field(rec, Field::Project, Some(format!("b{i}")), T + 2 * i + 1)
            .unwrap();
    }
    let ops = b.ops_since(&VersionVector::default(), None).unwrap().0;
    a.receive(ops, T + 100).unwrap();

    let (all, more) = a.ops_since(&VersionVector::default(), None).unwrap();
    assert!(!more);
    assert_eq!(all.len(), 10);
    let stamps: Vec<Hlc> = all.iter().map(|o| o.hlc).collect();
    let mut sorted = stamps.clone();
    sorted.sort();
    assert_eq!(stamps, sorted, "interleaved by stamp");

    let (part, more) = a.ops_since(&VersionVector::default(), Some(4)).unwrap();
    assert!(more);
    assert_eq!(part, all[..4]);

    let mut have = VersionVector::default();
    have.0.insert(a.device(), 5);
    have.0.insert(b.device(), 3);
    let (rest, more) = a.ops_since(&have, None).unwrap();
    assert!(!more);
    assert_eq!(rest.iter().map(|o| o.seq).collect::<Vec<_>>(), vec![4, 5]);
    assert!(rest.iter().all(|o| o.origin() == b.device()));
}

#[test]
fn sqlite_store_keeps_everything_across_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nurvoice.db");
    let rec;
    let device;
    let last;
    {
        let mut r = Replica::open(SqliteStore::open(&path).unwrap()).unwrap();
        device = r.device();
        let (id, _) = r
            .create_recording(RecordingKind::Meeting, T, 60_000, Some("desk".into()), T)
            .unwrap();
        rec = id;
        r.add_track(rec, blob(1), TrackRole::Mic, 0, T + 1).unwrap();
        r.set_field(rec, Field::SpeakerName(1), Some("Anna".into()), T + 2)
            .unwrap();
        // an op from elsewhere that waits for its predecessor
        let mut other = mem(9);
        other.add_tag(rec, "x", T).unwrap();
        let second = other.add_tag(rec, "y", T + 1).unwrap();
        assert_eq!(r.receive([second], T + 3).unwrap().waiting, 1);
        last = r.clock().last;
        drop(r);

        let mut r = Replica::open(SqliteStore::open(&path).unwrap()).unwrap();
        assert_eq!(r.device(), device);
        assert_eq!(r.clock().last, last);
        let s = r.recording(rec).unwrap().unwrap();
        assert_eq!(s.speaker_name(1), Some("Anna"));
        assert_eq!(s.created.as_ref().unwrap().source.as_deref(), Some("desk"));
        assert_eq!(
            r.blob_state(&blob(1).hash).unwrap(),
            Some(BlobState::Present)
        );
        assert_eq!(r.pending_count().unwrap(), 1);
        let rep = r
            .receive(
                [other.ops_since(&VersionVector::default(), None).unwrap().0[0].clone()],
                T + 4,
            )
            .unwrap();
        assert_eq!((rep.applied, rep.waiting), (2, 0));
        let s = r.recording(rec).unwrap().unwrap();
        assert!(s.has_tag("x") && s.has_tag("y"));

        // a rebuild from the log gives the same state
        let rebuilt = r.rebuild(rec).unwrap().unwrap();
        assert_eq!(rebuilt, s);
        // the next local op continues the sequence and the clock
        let op = r.delete(rec, T).unwrap();
        assert_eq!(op.seq, 4);
        assert!((op.hlc.ms, op.hlc.counter) > last);
    }
    // the sync tables sit beside the archive's own and leave user_version alone
    let db = rusqlite_conn(&path);
    let v: i64 = db
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(v, 0);
    SqliteStore::new(db).unwrap(); // migrating again is a no-op
}

fn rusqlite_conn(path: &std::path::Path) -> rusqlite::Connection {
    rusqlite::Connection::open(path).unwrap()
}

#[test]
fn an_edit_replaces_a_value_from_a_clock_ahead() {
    let mut ahead = mem(1);
    let (rec, _) = ahead
        .create_recording(RecordingKind::Memo, T, 1, None, T)
        .unwrap();
    // close to a day ahead: merged, the local clock follows
    let future = T + MAX_CLOCK_SKEW_MS - 1000;
    ahead
        .set_field(rec, Field::UserTitle, Some("Zukunft".into()), future)
        .unwrap();
    let mut here = mem(2);
    let (ops, _) = ahead.ops_since(&VersionVector::default(), None).unwrap();
    assert_eq!(here.receive(ops, T).unwrap().clock_skewed, 0);
    here.set_field(rec, Field::UserTitle, Some("jetzt".into()), T + 1)
        .unwrap();
    assert_eq!(here.recording(rec).unwrap().unwrap().title(), Some("jetzt"), "the edit wins over the value it saw");
    let (ops, _) = here.ops_since(&ahead.version_vector().unwrap(), None).unwrap();
    ahead.receive(ops, future).unwrap();
    assert_eq!(ahead.recording(rec).unwrap().unwrap().title(), Some("jetzt"), "everywhere");
}

/// An op under an `(origin, seq)` already held, but with other content.
fn forged(op: &Op, title: &str) -> Op {
    let mut f = op.clone();
    f.body = OpBody::FieldSet {
        field: Field::UserTitle,
        value: Some(title.into()),
        supersedes: vec![],
    };
    f
}

#[test]
fn another_body_under_a_held_seq_is_refused() {
    let (mut a, mut b) = (mem(1), mem(2));
    let (rec, _) = a.create_recording(RecordingKind::Memo, T, 1, None, T).unwrap();
    let title = a.set_field(rec, Field::UserTitle, Some("echt".into()), T + 1).unwrap();
    sync(&mut b, &mut a, 100);

    // a third device sends a's op 2 again with another title
    let mallory = DeviceId::from_bytes([9; 16]);
    let req = SyncRequest {
        timelines: Vec::new(),
        device: mallory,
        have: VersionVector::default(),
        ops: vec![forged(&title, "falsch")],
        limit: None,
        wait: None,
        tips: Vec::new(),
    };
    let (_, r) = b.handle_sync_report(req, T + 2).unwrap();
    assert_eq!((r.applied, r.duplicates, r.conflicting), (0, 0, 1));
    assert_eq!(b.recording(rec).unwrap().unwrap().title(), Some("echt"));
    let (log, _) = b.ops_since(&VersionVector::default(), None).unwrap();
    assert!(log.contains(&title));

    // the honest copy, passed on by a device that is not its origin, is a
    // plain duplicate: relays stay allowed
    let req = SyncRequest {
        timelines: Vec::new(),
        device: mallory,
        have: VersionVector::default(),
        ops: vec![title.clone()],
        limit: None,
        wait: None,
        tips: Vec::new(),
    };
    let (_, r) = b.handle_sync_report(req, T + 2).unwrap();
    assert_eq!((r.duplicates, r.conflicting), (1, 0));

    // two copies in one batch: the first stays
    let next = a.set_field(rec, Field::Project, Some("p".into()), T + 3).unwrap();
    let r = b.receive([next.clone(), forged(&next, "falsch")], T + 3).unwrap();
    assert_eq!((r.applied, r.conflicting), (1, 1));
    assert_eq!(b.recording(rec).unwrap().unwrap().title(), Some("echt"));

    // held back behind a gap: the copy waiting first stays
    let gap = a.add_tag(rec, "x", T + 4).unwrap();
    let after = a.add_tag(rec, "y", T + 5).unwrap();
    b.receive([after.clone()], T + 5).unwrap();
    let r = b.receive([forged(&after, "falsch")], T + 5).unwrap();
    assert_eq!(r.conflicting, 1);
    let r = b.receive([gap], T + 5).unwrap();
    assert_eq!((r.applied, r.waiting), (2, 0));
    let s = b.recording(rec).unwrap().unwrap();
    assert_eq!(s.title(), Some("echt"));
    assert!(s.has_tag("y"));
}

fn purged_log_has_no_content<S: Store>(r: &Replica<S>, rec: Uid) {
    let (ops, _) = r.ops_since(&VersionVector::default(), None).unwrap();
    let of_rec: Vec<&Op> = ops.iter().filter(|o| o.recording == rec).collect();
    assert!(!of_rec.is_empty());
    for op in of_rec {
        assert!(
            matches!(op.body, OpBody::Purged | OpBody::Redacted),
            "content left: {op:?}"
        );
    }
    assert!(!serde_json::to_string(&ops).unwrap().contains("geheim"));
}

#[test]
fn a_purge_leaves_only_stubs_in_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = Replica::open_with_device(
        SqliteStore::open(&dir.path().join("sync.db")).unwrap(),
        DeviceId::from_bytes([1; 16]),
    )
    .unwrap();
    let mut b = mem(2);
    let (rec, _) = a
        .create_recording(RecordingKind::Memo, T, 1, Some("geheim-quelle".into()), T)
        .unwrap();
    a.add_track(rec, blob(3), TrackRole::Mic, 0, T + 1).unwrap();
    a.set_field(rec, Field::UserNotes, Some("geheim".into()), T + 2).unwrap();
    let keep = a
        .set_field(Uid::from_bytes([8; 16]), Field::UserTitle, Some("bleibt".into()), T + 2)
        .unwrap();
    sync(&mut b, &mut a, 100);

    // b edits while a purges; a third device's op waits in a's held-back
    // ops behind a gap
    let late = b.set_field(rec, Field::UserTitle, Some("geheim-titel".into()), T + 3).unwrap();
    let mut c = mem(3);
    c.add_tag(rec, "geheim-1", T + 3).unwrap();
    let gapped = c.add_tag(rec, "geheim-2", T + 3).unwrap();
    a.receive([gapped], T + 3).unwrap();
    a.purge(rec, T + 4).unwrap();
    purged_log_has_no_content(&a, rec);

    // ops that arrive after the purge go in as stubs too
    let r = a.receive([late], T + 5).unwrap();
    assert_eq!(r.applied, 1);
    let (ops, _) = c.ops_since(&VersionVector::default(), None).unwrap();
    a.receive(ops, T + 5).unwrap();
    assert_eq!(a.pending_count().unwrap(), 0);
    purged_log_has_no_content(&a, rec);
    let raw: Vec<String> = a
        .store()
        .connection()
        .prepare("SELECT op FROM sync_ops UNION ALL SELECT op FROM sync_pending")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(raw.iter().all(|o| !o.contains("geheim")), "{raw:?}");
    assert!(raw.iter().any(|o| o.contains("bleibt")), "other recordings keep their content");
    assert_eq!(a.recording(rec).unwrap().unwrap().created, None);

    // b, which still holds the content, takes the stubs as duplicates and
    // redacts its own copies with the purge
    let (ops, _) = a.ops_since(&VersionVector::default(), None).unwrap();
    let r = b.receive(ops, T + 6).unwrap();
    assert_eq!(r.conflicting, 0);
    purged_log_has_no_content(&b, rec);
    assert_eq!(b.recording(rec).unwrap(), a.recording(rec).unwrap());
    assert_eq!(b.recording(keep.recording).unwrap().unwrap().title(), Some("bleibt"));
    assert!(b.missing_blobs().unwrap().is_empty());
}

#[test]
fn ops_held_back_after_a_purge_wait_only_as_stubs() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = Replica::open_with_device(
        SqliteStore::open(&dir.path().join("sync.db")).unwrap(),
        DeviceId::from_bytes([1; 16]),
    )
    .unwrap();
    let mut c = mem(3);
    let (rec, _) = a.create_recording(RecordingKind::Memo, T, 1, None, T).unwrap();
    let (ops, _) = a.ops_since(&VersionVector::default(), None).unwrap();
    c.receive(ops, T).unwrap();
    a.purge(rec, T + 1).unwrap();

    // c never saw the purge: one op behind a gap, one stamped far ahead
    c.add_tag(rec, "geheim-1", T + 2).unwrap();
    let gapped = c.add_tag(rec, "geheim-2", T + 2).unwrap();
    let r = a.receive([gapped], T + 2).unwrap();
    assert_eq!(r.waiting, 1);
    let mut d = mem(4);
    let ahead = T + 2 + MAX_CLOCK_SKEW_MS + 60_000;
    let skewed = d.set_field(rec, Field::UserNotes, Some("geheim-3".into()), ahead).unwrap();
    let r = a.receive([skewed.clone()], T + 2).unwrap();
    assert_eq!((r.clock_skewed, r.waiting), (1, 2));
    let raw: Vec<String> = a
        .store()
        .connection()
        .prepare("SELECT op FROM sync_pending")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(raw.len(), 2);
    assert!(raw.iter().all(|o| !o.contains("geheim")), "{raw:?}");

    // the gap closes and the clock catches up: stubs in the log
    let (ops, _) = c.ops_since(&VersionVector::default(), None).unwrap();
    a.receive(ops, T + 3).unwrap();
    a.receive([skewed], ahead).unwrap();
    assert_eq!(a.pending_count().unwrap(), 0);
    purged_log_has_no_content(&a, rec);
}

#[test]
fn notes_from_a_seen_text_keep_a_newer_version() {
    let (mut a, mut b) = (mem(1), mem(2));
    let (rec, _) = a.create_recording(RecordingKind::Memo, T, 1, None, T).unwrap();
    a.set_field(rec, Field::UserNotes, Some("Anfang".into()), T + 1).unwrap();
    sync(&mut b, &mut a, 100);
    b.set_field(rec, Field::UserNotes, Some("B".into()), T + 2).unwrap();
    sync(&mut b, &mut a, 100);
    // A's editor still showed "Anfang"
    a.set_notes_seen(rec, Some("A".into()), Some(" Anfang\n"), T + 3).unwrap();
    let s = a.recording(rec).unwrap().unwrap();
    assert_eq!(s.notes(), Some("A"));
    assert_eq!(s.notes.conflicts().into_iter().map(|(_, v)| v).collect::<Vec<_>>(), ["B"]);
}

#[test]
fn a_stub_does_not_take_the_place_of_content() {
    let mut a = mem(1);
    let rec = Uid::from_bytes([5; 16]);
    let op = a.set_field(rec, Field::UserNotes, Some("echt".into()), T).unwrap();
    let mut b = mem(2);
    // a forged stub of a recording nobody purged waits
    let r = b.receive([op.redacted()], T).unwrap();
    assert_eq!((r.applied, r.unconfirmed_stubs, r.waiting), (0, 1, 1));
    assert!(b.recording(rec).unwrap().is_none());
    // the real op replaces it
    let r = b.receive([op], T).unwrap();
    assert_eq!((r.applied, r.waiting), (1, 0));
    assert_eq!(b.recording(rec).unwrap().unwrap().notes(), Some("echt"));
}

#[test]
fn stubs_followed_by_their_purge_go_through_in_one_batch() {
    let mut a = mem(1);
    let rec = Uid::from_bytes([5; 16]);
    a.set_field(rec, Field::UserNotes, Some("geheim".into()), T).unwrap();
    a.add_tag(rec, "x", T + 1).unwrap();
    a.purge(rec, T + 2).unwrap();
    let (ops, _) = a.ops_since(&VersionVector::default(), None).unwrap();
    assert!(ops.iter().any(|o| o.body == OpBody::Redacted));
    let mut b = mem(2);
    let r = b.receive(ops, T + 3).unwrap();
    assert_eq!((r.unconfirmed_stubs, r.waiting), (0, 0));
    assert!(b.recording(rec).unwrap().is_none_or(|s| s.is_purged()));
}

/// The PC holds 600 recordings and purged its oldest one: between the
/// stubs of that recording and its purge lie more ops than one round
/// carries.
fn pc_with_an_old_purge() -> (Replica<MemoryStore>, Uid) {
    let mut pc = mem(2);
    let (first, _) = pc
        .create_recording(RecordingKind::Memo, T, 1000, None, T)
        .unwrap();
    pc.set_field(first, Field::UserTitle, Some("alt".into()), T + 1)
        .unwrap();
    for i in 0..600 {
        pc.create_recording(RecordingKind::Memo, T, 1000, None, T + 2 + i)
            .unwrap();
    }
    pc.purge(first, T + 700).unwrap();
    (pc, first)
}

fn assert_level<A: Store, B: Store>(a: &Replica<A>, b: &Replica<B>) {
    assert_eq!(a.version_vector().unwrap(), b.version_vector().unwrap());
    assert_eq!(a.pending_count().unwrap(), 0);
    assert_eq!(b.pending_count().unwrap(), 0);
    let states = |r: &dyn Fn(Uid) -> Option<nurvoice_sync::RecordingState>, ids: Vec<Uid>| {
        ids.into_iter().map(|u| (u, r(u))).collect::<Vec<_>>()
    };
    assert_eq!(
        states(&|u| a.recording(u).unwrap(), a.recordings().unwrap()),
        states(&|u| b.recording(u).unwrap(), b.recordings().unwrap()),
    );
}

#[test]
fn a_purge_far_behind_its_stubs_does_not_stall_rounds_of_500() {
    // a new phone pulls from the PC
    let (mut pc, first) = pc_with_an_old_purge();
    let mut phone = mem(1);
    let rounds = sync(&mut phone, &mut pc, 500);
    assert!(rounds <= 3, "{rounds} rounds");
    assert_level(&phone, &pc);
    assert!(phone.recording(first).unwrap().is_none_or(|s| s.is_purged()));
    assert_eq!(phone.recordings().unwrap().len(), pc.recordings().unwrap().len());

    // the PC pushes to a new phone that serves
    let (mut pc, first) = pc_with_an_old_purge();
    let mut phone = mem(1);
    let rounds = sync(&mut pc, &mut phone, 500);
    assert!(rounds <= 4, "{rounds} rounds");
    assert_level(&phone, &pc);
    assert!(phone.recording(first).unwrap().is_none_or(|s| s.is_purged()));
}

#[test]
fn every_round_moves_on_past_an_old_purge() {
    let (pc, _) = pc_with_an_old_purge();
    let mut phone = mem(1);
    let (ops, more) = pc.ops_since(&phone.version_vector().unwrap(), Some(500)).unwrap();
    assert!(more);
    assert_eq!(ops.len(), 501, "500 in order and the purge ahead of its stubs");
    let r = phone.receive(ops, T + 1000).unwrap();
    assert_eq!(r.unconfirmed_stubs, 0);
    assert_eq!(r.applied, 500);
    // the purge waits for its turn, nothing else does
    assert_eq!(r.waiting, 1);
    // a phone that holds the purge already gets nothing extra
    let mut done = mem(3);
    sync(&mut done, &mut pc_with_an_old_purge().0, 1000);
    let (ops, _) = pc.ops_since(&done.version_vector().unwrap(), Some(500)).unwrap();
    assert!(ops.is_empty());
}

/// A phone that synced, then went on: what a backup of it holds and what
/// the PC knows of it afterwards.
fn phone_after_a_backup() -> (Replica<MemoryStore>, Replica<MemoryStore>, Uid) {
    let mut phone = mem(1);
    let mut pc = mem(2);
    let (rec, _) = phone
        .create_recording(RecordingKind::Note, T, 1000, None, T)
        .unwrap();
    phone
        .set_field(rec, Field::UserTitle, Some("eins".into()), T + 1)
        .unwrap();
    sync(&mut phone, &mut pc, 500);
    let backup = Replica::open(phone.store().clone()).unwrap();
    // after the backup: five more ops, all on the PC
    phone
        .set_field(rec, Field::UserTitle, Some("zwei".into()), T + 10)
        .unwrap();
    phone.add_tag(rec, "nach-backup", T + 11).unwrap();
    for i in 0..3 {
        phone
            .create_recording(RecordingKind::Memo, T, 1, None, T + 12 + i)
            .unwrap();
    }
    sync(&mut phone, &mut pc, 500);
    (backup, pc, rec)
}

/// What the restored phone does before it syncs: three ops under seqs the
/// PC holds with other content, one of them naming another's stamp.
fn edit_after_restore(r: &mut Replica<MemoryStore>, rec: Uid) {
    r.set_field(rec, Field::UserNotes, Some("nach restore".into()), T + 100)
        .unwrap();
    r.delete(rec, T + 101).unwrap();
    r.restore(rec, T + 102).unwrap().unwrap();
}

fn assert_restored_state<S: Store>(r: &Replica<S>, rec: Uid) {
    let s = r.recording(rec).unwrap().unwrap();
    assert_eq!(s.title(), Some("zwei"), "what the PC got before the restore");
    assert_eq!(s.tags().collect::<Vec<_>>(), ["nach-backup"]);
    assert_eq!(s.notes(), Some("nach restore"), "what was made after the restore");
    assert!(!s.is_deleted(), "the restore names the tombstone under its new stamp");
    assert_eq!(r.recordings().unwrap().len(), 4);
}

#[test]
fn a_restored_phone_takes_a_new_id_and_nothing_diverges() {
    let (mut phone, mut pc, rec) = phone_after_a_backup();
    let old = phone.device();
    edit_after_restore(&mut phone, rec);
    let pc_before = pc.version_vector().unwrap().get(&old);

    sync(&mut phone, &mut pc, 500);
    assert_ne!(phone.device(), old, "the phone stamps with a new id");
    assert_eq!(phone.rotated_from(), None, "the comparison is through");
    assert_eq!(
        pc.version_vector().unwrap().get(&old),
        pc_before,
        "the PC keeps the old id's ops as they were"
    );
    assert_level(&phone, &pc);
    assert_restored_state(&phone, rec);
    assert_restored_state(&pc, rec);
    // and further changes flow as usual
    phone
        .set_field(rec, Field::UserTitle, Some("drei".into()), T + 200)
        .unwrap();
    sync(&mut phone, &mut pc, 500);
    assert_eq!(pc.recording(rec).unwrap().unwrap().title(), Some("drei"));
}

#[test]
fn a_restored_server_notices_it_from_the_client_and_nothing_diverges() {
    // here the restored replica serves and the PC is the client
    let (mut phone, mut pc, rec) = phone_after_a_backup();
    let old = phone.device();
    edit_after_restore(&mut phone, rec);
    let rounds = sync(&mut pc, &mut phone, 2);
    assert!(rounds < 50);
    assert_ne!(phone.device(), old);
    assert_level(&phone, &pc);
    assert_restored_state(&phone, rec);
    assert_restored_state(&pc, rec);
}

/// More ops after the restore than the PC holds of the old id past the
/// backup: the PC's vector of that id alone shows nothing.
fn edit_a_lot_after_restore(r: &mut Replica<MemoryStore>, rec: Uid) {
    edit_after_restore(r, rec);
    for i in 0..6 {
        r.add_tag(rec, &format!("r{i}"), T + 110 + i).unwrap();
    }
}

fn assert_restored_state_with_tags<S: Store>(r: &Replica<S>, rec: Uid) {
    let s = r.recording(rec).unwrap().unwrap();
    assert_eq!(s.title(), Some("zwei"), "what the PC got before the restore");
    let mut tags: Vec<_> = s.tags().map(str::to_string).collect();
    tags.sort();
    assert_eq!(tags, ["nach-backup", "r0", "r1", "r2", "r3", "r4", "r5"]);
    assert_eq!(s.notes(), Some("nach restore"));
    assert!(!s.is_deleted());
    assert_eq!(r.recordings().unwrap().len(), 4);
}

#[test]
fn a_restored_phone_ahead_of_the_pc_notices_it_by_the_tip() {
    let (mut phone, mut pc, rec) = phone_after_a_backup();
    let old = phone.device();
    edit_a_lot_after_restore(&mut phone, rec);
    let pc_before = pc.version_vector().unwrap().get(&old);
    assert!(
        phone.version_vector().unwrap().get(&old) > pc_before,
        "the phone holds more of its old id than the PC"
    );

    sync(&mut phone, &mut pc, 500);
    assert_ne!(phone.device(), old, "the phone stamps with a new id");
    assert_eq!(phone.rotated_from(), None, "the comparison is through");
    assert_eq!(pc.version_vector().unwrap().get(&old), pc_before);
    assert_level(&phone, &pc);
    assert_restored_state_with_tags(&phone, rec);
    assert_restored_state_with_tags(&pc, rec);
}

#[test]
fn a_restored_phone_ahead_that_pushes_first_changes_nothing_on_the_pc() {
    let (mut phone, mut pc, rec) = phone_after_a_backup();
    let old = phone.device();
    // what the phone knew of the PC when the backup was made
    let stale = phone.version_vector().unwrap();
    edit_a_lot_after_restore(&mut phone, rec);
    let pc_before = pc.version_vector().unwrap();

    let req = phone.sync_request(Some(&stale), Some(500), Some(500)).unwrap();
    assert!(!req.ops.is_empty());
    let (resp, r) = pc.handle_sync_report(req, T).unwrap();
    assert_eq!(r.applied, 0, "nothing past the fork is taken in");
    assert!(r.conflicting > 0);
    assert_eq!(pc.version_vector().unwrap(), pc_before);
    let a = phone.absorb(resp, T).unwrap();
    assert_eq!(a.rotated_from, Some(old));

    sync(&mut phone, &mut pc, 500);
    assert_level(&phone, &pc);
    assert_restored_state_with_tags(&phone, rec);
    assert_restored_state_with_tags(&pc, rec);
}

#[test]
fn a_restored_server_ahead_of_the_client_notices_it_by_the_tip() {
    let (mut phone, mut pc, rec) = phone_after_a_backup();
    let old = phone.device();
    edit_a_lot_after_restore(&mut phone, rec);
    sync(&mut pc, &mut phone, 2);
    assert_ne!(phone.device(), old);
    assert_level(&phone, &pc);
    assert_restored_state_with_tags(&phone, rec);
    assert_restored_state_with_tags(&pc, rec);
}

#[test]
fn a_third_replica_does_not_mix_two_logs_of_one_origin() {
    // the PC holds the old id's ops past the backup; a laptop got the
    // restored phone's other ops under the same seqs
    let (mut phone, mut pc, rec) = phone_after_a_backup();
    let old = phone.device();
    let mut laptop = mem(3);
    sync(&mut laptop, &mut phone, 500);
    let at_backup = laptop.version_vector().unwrap();
    edit_a_lot_after_restore(&mut phone, rec);
    // the laptop pulls straight from the phone's log, the old id unchanged
    let (ops, _) = phone.ops_since(&at_backup, None).unwrap();
    laptop.receive(ops, T).unwrap();
    assert_eq!(phone.device(), old);
    let pc_before = pc.version_vector().unwrap().get(&old);

    // the laptop knows the PC's vector and sends what the PC lacks: only
    // ops past the PC's end, which do not continue the PC's log
    let req = laptop.sync_request(Some(&pc.version_vector().unwrap()), None, None).unwrap();
    assert!(req.ops.iter().all(|o| o.origin() != old || o.seq > pc_before));
    let (_, r) = pc.handle_sync_report(req, T).unwrap();
    assert!(r.conflicting > 0);
    assert_eq!(pc.version_vector().unwrap().get(&old), pc_before, "the tip kept them out");
}

#[test]
fn a_restored_phone_without_changes_only_takes_a_new_id() {
    let (mut phone, mut pc, rec) = phone_after_a_backup();
    let old = phone.device();
    let mut report = None;
    let mut server_have = None;
    for _ in 0..10 {
        let req = phone.sync_request(server_have.as_ref(), Some(500), Some(500)).unwrap();
        let resp = pc.handle_sync(req, T).unwrap();
        server_have = Some(resp.have.clone());
        let more = resp.more;
        let r = phone.absorb(resp, T).unwrap();
        if r.rotated_from.is_some() {
            report = Some(r.clone());
        }
        assert_eq!(r.reissued, 0);
        if !more && r.rotated_from.is_none() && !phone.needs_push(server_have.as_ref().unwrap()).unwrap() {
            break;
        }
    }
    assert_eq!(report.unwrap().rotated_from, Some(old));
    assert_ne!(phone.device(), old);
    assert_level(&phone, &pc);
    let s = phone.recording(rec).unwrap().unwrap();
    assert_eq!(s.title(), Some("zwei"));
}

#[test]
fn a_rotation_survives_a_restart_in_the_middle_of_the_comparison() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("phone.db");
    let (backup, mut pc, rec) = phone_after_a_backup();
    // the backup as a SQLite database
    let mut phone = Replica::open_with_device(SqliteStore::open(&path).unwrap(), backup.device()).unwrap();
    let (ops, _) = backup.ops_since(&VersionVector::default(), None).unwrap();
    phone.receive(ops, T).unwrap();
    let old = phone.device();
    phone
        .set_field(rec, Field::UserNotes, Some("nach restore".into()), T + 100)
        .unwrap();
    // one round with room for a single op: the rotation, nothing compared yet
    let req = phone.sync_request(None, Some(1), Some(1)).unwrap();
    let resp = pc.handle_sync(req, T).unwrap();
    phone.absorb(resp, T).unwrap();
    let new = phone.device();
    assert_ne!(new, old);
    drop(phone);
    let mut phone = Replica::open(SqliteStore::open(&path).unwrap()).unwrap();
    assert_eq!((phone.device(), phone.rotated_from()), (new, Some(old)));
    sync(&mut phone, &mut pc, 1);
    assert_level(&phone, &pc);
    let s = pc.recording(rec).unwrap().unwrap();
    assert_eq!((s.title(), s.notes()), (Some("zwei"), Some("nach restore")));
}

#[test]
fn rotating_on_purpose_after_a_restore_keeps_old_ops_and_diverges_nothing() {
    let (mut phone, mut pc, rec) = phone_after_a_backup();
    let old = phone.device();
    // the app saw the restore: a new id before any sync
    let new = phone.rotate_device().unwrap();
    assert_ne!(new, old);
    assert_eq!(phone.device(), new);
    assert_eq!(phone.rotated_from(), Some(old));
    // asking again while the comparison runs changes nothing
    assert_eq!(phone.rotate_device().unwrap(), new);
    edit_after_restore(&mut phone, rec);

    sync(&mut phone, &mut pc, 500);
    assert_eq!(phone.device(), new);
    assert_eq!(phone.rotated_from(), None, "the comparison is through");
    assert_level(&phone, &pc);
    assert_restored_state(&phone, rec);
    assert_restored_state(&pc, rec);
}

#[test]
fn a_recording_kept_local_never_reaches_a_peer_and_does_not_hold_sync_back() {
    let mut laptop = mem(1);
    let mut pc = mem(2);
    let (shared, _) = laptop.create_recording(RecordingKind::Memo, T, 1000, None, T).unwrap();
    let (kept, _) = {
        let id = Uid::new();
        laptop.keep_local(id, true);
        let op = laptop
            .record(
                id,
                OpBody::RecordingCreated { kind: RecordingKind::Memo, started_ms: T, duration_ms: 1000, language: None, source: None },
                T + 1,
            )
            .unwrap();
        (id, op)
    };
    laptop.set_field(kept, Field::UserTitle, Some("geheim".into()), T + 2).unwrap();
    laptop.set_field(shared, Field::UserTitle, Some("offen".into()), T + 3).unwrap();
    // the origin of the kept one is not the device's, and is not in its vector
    assert!(laptop.version_vector().unwrap().0.keys().all(|d| !d.is_local_shadow()));
    assert_eq!(laptop.version_vector().unwrap().get(&laptop.device()), 2, "created and title of the shared one");
    assert!(laptop.recording(kept).unwrap().is_some(), "it is here");
    assert!(laptop.made_here(kept).unwrap());

    let rounds = sync(&mut laptop, &mut pc, 100);
    assert!(rounds <= 3, "{rounds}");
    assert!(pc.recording(kept).unwrap().is_none());
    assert_eq!(pc.recording(shared).unwrap().unwrap().title(), Some("offen"));
    assert!(!laptop.needs_push(&pc.version_vector().unwrap()).unwrap());
    assert!(pc.version_vector().unwrap().0.keys().all(|d| !d.is_local_shadow()));
}

/// Everything of a recording but its uid and stamps.
fn content(r: &nurvoice_sync::RecordingState) -> impl PartialEq + std::fmt::Debug + use<> {
    (
        r.title().map(str::to_owned),
        r.notes().map(str::to_owned),
        r.tags().map(str::to_owned).collect::<Vec<_>>(),
        r.tracks.keys().copied().collect::<Vec<_>>(),
        r.shown_transcript().map(|(id, t)| (id, t.text.clone())),
        r.is_deleted(),
    )
}

#[test]
fn a_recording_moves_between_the_logs_with_all_it_has() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("phone.db");
    let mut phone = Replica::open(SqliteStore::open(&path).unwrap()).unwrap();
    let mut pc = mem(2);
    let blob = BlobRef { hash: BlobHash::of(b"audio"), size: 5, mime: "audio/mp4".into() };
    let id = Uid::new();
    phone.keep_local(id, true);
    let created = OpBody::RecordingCreated { kind: RecordingKind::Memo, started_ms: T, duration_ms: 1000, language: None, source: None };
    phone.record(id, created, T).unwrap();
    phone.add_track(id, blob.clone(), TrackRole::Mic, 0, T + 1).unwrap();
    phone.set_field(id, Field::UserTitle, Some("eins".into()), T + 2).unwrap();
    phone.set_field(id, Field::UserNotes, Some("alt".into()), T + 2).unwrap();
    phone.set_field(id, Field::UserNotes, Some("neu".into()), T + 2).unwrap();
    phone.add_tag(id, "liste", T + 3).unwrap();
    phone.add_tag(id, "weg", T + 3).unwrap();
    phone.remove_tag(id, "weg", T + 3).unwrap();
    phone.delete(id, T + 4).unwrap();
    phone.restore(id, T + 4).unwrap();
    phone.blob_evicted(&blob.hash).unwrap();
    let before = content(&phone.recording(id).unwrap().unwrap());
    assert!(!phone.blob_shared(&blob.hash).unwrap());
    let nothing = |_: &mut SqliteStore, _: Uid| Ok(());
    assert_eq!(phone.move_recording(id, true, T + 5, nothing).unwrap(), None, "it is there already");

    // shared: the other device gets it whole and nothing of the old uid
    let shared = phone.move_recording(id, false, T + 5, nothing).unwrap().unwrap();
    assert!(phone.recording(id).unwrap().unwrap().is_purged() && !phone.is_kept_local(&shared));
    assert_eq!(content(&phone.recording(shared).unwrap().unwrap()), before);
    assert!(phone.blob_shared(&blob.hash).unwrap());
    assert_eq!(phone.blob_state(&blob.hash).unwrap(), Some(BlobState::Evicted), "the bytes did not come back by it");
    // a late write under the old uid stays out of the shared log
    phone.set_field(id, Field::UserTitle, Some("zu spät".into()), T + 6).unwrap();
    sync(&mut phone, &mut pc, 500);
    assert_eq!(content(&pc.recording(shared).unwrap().unwrap()), before);
    assert!(pc.recording(id).unwrap().is_none() && pc.missing_blobs().unwrap() == [blob.clone()]);
    assert_eq!(pc.pending_count().unwrap(), 0);
    let (sent, _) = phone.ops_since(&VersionVector::default(), None).unwrap();
    assert!(sent.iter().all(|o| o.recording != id && !o.origin().is_local_shadow()));

    // edited at the other device, then kept back: gone there, whole here
    pc.set_field(shared, Field::UserTitle, Some("vom PC".into()), T + 10).unwrap();
    pc.set_field(shared, Field::UserNotes, Some("PC-Notiz".into()), T + 10).unwrap();
    assert_eq!(pc.move_recording(shared, true, T + 11, |_, _| Ok(())).unwrap(), None, "not made there");
    sync(&mut phone, &mut pc, 500);
    // the owner's tables fail: nothing of it happened
    let failed = phone.move_recording(shared, true, T + 11, |_, _| Err(nurvoice_sync::SqliteError::Corrupt("test")));
    assert!(failed.is_err() && !phone.recording(shared).unwrap().unwrap().is_purged());
    let kept = phone.move_recording(shared, true, T + 12, nothing).unwrap().unwrap();
    phone.set_field(kept, Field::UserTitle, Some("geheim".into()), T + 13).unwrap();
    sync(&mut phone, &mut pc, 500);
    let state = phone.recording(kept).unwrap().unwrap();
    assert_eq!((state.title(), state.notes(), state.notes.conflicts().len()), (Some("geheim"), Some("PC-Notiz"), 0));
    assert!(pc.recording(shared).unwrap().unwrap().is_purged() && pc.missing_blobs().unwrap().is_empty());
    let (ops, _) = pc.ops_since(&VersionVector::default(), None).unwrap();
    assert!(ops.iter().all(|o| o.recording != kept));
    assert!(!serde_json::to_string(&ops).unwrap().contains("geheim"));
    assert!(!phone.blob_shared(&blob.hash).unwrap() && !pc.blob_shared(&blob.hash).unwrap());
    assert!(!phone.needs_push(&pc.version_vector().unwrap()).unwrap());

    // the logs are whole after a restart
    drop(phone);
    let mut phone = Replica::open(SqliteStore::open(&path).unwrap()).unwrap();
    phone.set_local_only([kept]);
    let again = phone.move_recording(kept, false, T + 20, nothing).unwrap().unwrap();
    sync(&mut phone, &mut pc, 500);
    assert_eq!(pc.recording(again).unwrap().unwrap().title(), Some("geheim"));
}
