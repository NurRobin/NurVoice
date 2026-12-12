use super::*;
use nurvoice_proto::sync::{Field, RecordingKind};
use nurvoice_sync::{MemoryStore, Replica};

fn device(b: u8) -> DeviceId {
    DeviceId::from_bytes([b; 16])
}

/// A replica with `n` title edits (plus the recording).
fn edits(origin: DeviceId, n: usize, t0: u64) -> Replica<MemoryStore> {
    let mut r = Replica::open_with_device(MemoryStore::new(), origin).unwrap();
    let (rec, _) = r
        .create_recording(RecordingKind::Memo, t0, 1, None, t0)
        .unwrap();
    for i in 0..n {
        r.set_field(
            rec,
            Field::UserTitle,
            Some(format!("title {i}")),
            t0 + i as u64 + 1,
        )
        .unwrap();
    }
    r
}

fn open(dir: &Path, cfg: CacheConfig) -> Cache {
    let blobs = Arc::new(FileBlobs::open(&dir.join("blobs")).unwrap());
    Cache::open(Some(&dir.join("cache.db")), device(9), blobs, cfg).unwrap()
}

fn push(c: &Cache, r: &Replica<MemoryStore>, now: u64) -> SyncResponse {
    let req = r
        .sync_request(Some(&c.version_vector()), None, None)
        .unwrap();
    c.sync_round("x", req, now).unwrap()
}

fn empty(d: DeviceId) -> SyncRequest {
    SyncRequest {
        timelines: Vec::new(),
        device: d,
        have: VersionVector::default(),
        ops: Vec::new(),
        limit: None,
        wait: None,
        tips: Vec::new(),
    }
}

#[test]
fn survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (p, d) = (device(1), device(2));
    let c = open(dir.path(), CacheConfig::default());
    c.add_member(d, "desk").unwrap();
    push(&c, &edits(p, 4, 1000), 2000);
    let before = (c.version_vector(), c.status().cached_ops);
    drop(c);
    let c = open(dir.path(), CacheConfig::default());
    assert_eq!((c.version_vector(), c.status().cached_ops), before);
    assert_eq!(before.1, 5);
    // the desk gets them and confirms: gone, also after a restart
    let resp = c.sync_round("desk", empty(d), 3000).unwrap();
    assert_eq!(resp.ops.len(), 5);
    let confirm = SyncRequest {
        have: resp.have.clone(),
        ..empty(d)
    };
    c.sync_round("desk", confirm, 3001).unwrap();
    assert_eq!(c.status().cached_ops, 0);
    drop(c);
    let c = open(dir.path(), CacheConfig::default());
    assert_eq!(c.status().cached_ops, 0);
    assert_eq!(c.version_vector().get(&p), 5);
}

#[test]
fn size_and_age_limits_drop_the_oldest() {
    let dir = tempfile::tempdir().unwrap();
    let (p, d) = (device(1), device(2));
    let c = open(
        dir.path(),
        CacheConfig {
            max_bytes: 1200,
            max_age_ms: 10_000,
            ..CacheConfig::default()
        },
    );
    c.add_member(d, "desk").unwrap();
    push(&c, &edits(p, 20, 1000), 2000);
    let s = c.status();
    assert!(s.cached_bytes <= 1200, "{s:?}");
    assert!(s.cached_ops > 0 && s.cached_ops < 21, "{s:?}");
    // the cache still counts what it dropped: nothing is sent again
    assert_eq!(c.version_vector().get(&p), 21);
    // what is left is the newest, as a gap-free run
    let resp = c.sync_round("desk", empty(d), 2001).unwrap();
    let seqs: Vec<u64> = resp.ops.iter().map(|o| o.seq).collect();
    assert_eq!(*seqs.last().unwrap(), 21);
    assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1));
    // later than max_age: everything goes
    c.blob_written(2000 + 10_001).unwrap();
    assert_eq!(c.status().cached_ops, 0);
}

#[test]
fn answers_interleave_origins_and_respect_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let c = open(dir.path(), CacheConfig::default());
    c.add_member(device(3), "third").unwrap();
    push(&c, &edits(device(1), 2, 1000), 5000);
    push(&c, &edits(device(2), 2, 1001), 5000);
    let mut req = SyncRequest {
        limit: Some(4),
        ..empty(device(3))
    };
    let a = c.sync_round("third", req.clone(), 5001).unwrap();
    assert!(a.more);
    assert_eq!(a.ops.len(), 4);
    let hlcs: Vec<_> = a.ops.iter().map(|o| o.hlc).collect();
    assert!(hlcs.windows(2).all(|w| w[0] < w[1]), "ordered by hlc");
    for op in &a.ops {
        req.have.advance(op);
    }
    let b = c.sync_round("third", req, 5002).unwrap();
    assert!(!b.more);
    assert_eq!(b.ops.len(), 2);
}

#[test]
fn a_gap_is_held_back_until_it_closes() {
    let dir = tempfile::tempdir().unwrap();
    let c = open(dir.path(), CacheConfig::default());
    c.add_member(device(3), "third").unwrap();
    let r = edits(device(1), 2, 1000);
    let (all, _) = r.ops_since(&VersionVector::default(), None).unwrap();
    let send = |ops: Vec<Op>| SyncRequest {
        ops,
        ..empty(device(1))
    };
    c.sync_round("p", send(vec![all[0].clone(), all[2].clone()]), 2000)
        .unwrap();
    assert_eq!(c.version_vector().get(&device(1)), 1);
    let resp = c.sync_round("third", empty(device(3)), 2000).unwrap();
    assert_eq!(resp.ops.len(), 1, "nothing above the gap goes out");
    c.sync_round("p", send(vec![all[1].clone()]), 2001).unwrap();
    assert_eq!(c.version_vector().get(&device(1)), 3);
}

#[test]
fn audio_whose_upload_broke_off_is_asked_for_again_after_every_device_had_the_op() {
    use nurvoice_proto::sync::{BlobRef, TrackRole};
    let dir = tempfile::tempdir().unwrap();
    let (phone, desk) = (device(1), device(2));
    let c = open(dir.path(), CacheConfig::default());
    c.add_member(desk, "desk").unwrap();
    let mut r = Replica::open_with_device(MemoryStore::new(), phone).unwrap();
    let (rec, _) = r.create_recording(RecordingKind::Memo, 1000, 1, None, 1000).unwrap();
    let audio = b"opus bytes".to_vec();
    let blob = BlobRef { hash: BlobHash::of(&audio), size: audio.len() as u64, mime: "audio/ogg".into() };
    r.add_track(rec, blob.clone(), TrackRole::Mic, 0, 1001).unwrap();
    let resp = push(&c, &r, 2000);
    assert_eq!(resp.want_blobs, [blob.hash]);
    // the upload breaks off; the desk takes the ops and confirms them
    let got = c.sync_round("desk", empty(desk), 3000).unwrap();
    let confirm = SyncRequest { have: got.have.clone(), ..empty(desk) };
    c.sync_round("desk", confirm, 3001).unwrap();
    // the phone comes back: the cache still wants the audio
    let again = c.sync_round("x", SyncRequest { have: r.version_vector().unwrap(), ..empty(phone) }, 4000).unwrap();
    assert_eq!(again.want_blobs, [blob.hash], "the op that references it stays until the audio is somewhere");
    c.blobs().put_whole(&blob.hash, &audio).unwrap();
    c.blob_held(&blob.hash, phone, 4001).unwrap();
    c.blob_held(&blob.hash, desk, 4002).unwrap();
    assert_eq!(c.status().cached_ops, 0, "with the audio on every device the ops go");
}

#[test]
fn a_claim_above_what_the_member_got_drops_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (p, d) = (device(1), device(2));
    let c = open(dir.path(), CacheConfig::default());
    c.add_member(d, "desk").unwrap();
    push(&c, &edits(p, 4, 1000), 2000);
    assert_eq!(c.status().cached_ops, 5);
    // the desk claims everything without having got anything
    let liar = SyncRequest {
        have: c.version_vector(),
        ..empty(d)
    };
    let resp = c.sync_round("desk", liar.clone(), 3000).unwrap();
    assert_eq!(c.status().cached_ops, 5, "nothing dropped on a bare claim");
    assert_eq!(resp.ops.len(), 5, "it is sent what it claims, again");
    let s = c.status();
    let desk = s.devices.iter().find(|m| m.device == d).unwrap();
    assert_eq!(desk.have.get(&p), 0, "counted as holding what it was shown to hold");
    // what was sent counts once the desk confirms it, also after a restart
    drop(c);
    let c = open(dir.path(), CacheConfig::default());
    c.sync_round("desk", liar, 3001).unwrap();
    assert_eq!(c.status().cached_ops, 0);
}

#[test]
fn what_a_member_sent_or_made_counts_as_held() {
    let dir = tempfile::tempdir().unwrap();
    let (p, d) = (device(1), device(2));
    let c = open(dir.path(), CacheConfig::default());
    c.add_member(d, "desk").unwrap();
    // the desk passes on the phone's ops (it got them directly) and makes its own
    let phone = edits(p, 2, 1000);
    let (ops, _) = phone.ops_since(&VersionVector::default(), None).unwrap();
    let mut have = phone.version_vector().unwrap();
    have.0.insert(d, 7);
    let resp = c
        .sync_round("desk", SyncRequest { have, ops, ..empty(d) }, 2000)
        .unwrap();
    assert!(resp.ops.is_empty(), "nothing to send back");
    let s = c.status();
    let desk = s.devices.iter().find(|m| m.device == d).unwrap();
    assert_eq!((desk.have.get(&p), desk.have.get(&d)), (3, 7));
}

#[test]
fn a_cache_from_before_the_credit_column_opens() {
    let dir = tempfile::tempdir().unwrap();
    let (p, d) = (device(1), device(2));
    {
        let c = open(dir.path(), CacheConfig::default());
        c.add_member(d, "desk").unwrap();
        push(&c, &edits(p, 2, 1000), 2000);
    }
    {
        let db = Connection::open(dir.path().join("cache.db")).unwrap();
        db.execute_batch("ALTER TABLE cache_members DROP COLUMN credit")
            .unwrap();
    }
    let c = open(dir.path(), CacheConfig::default());
    assert_eq!(c.status().cached_ops, 3);
    let resp = c.sync_round("desk", empty(d), 3000).unwrap();
    assert_eq!(resp.ops.len(), 3);
    let confirm = SyncRequest {
        have: resp.have,
        ..empty(d)
    };
    c.sync_round("desk", confirm, 3001).unwrap();
    assert_eq!(c.status().cached_ops, 0);
}

#[test]
fn a_purge_leaves_only_stubs_in_the_cache_also_for_later_ops() {
    use nurvoice_proto::sync::{BlobRef, TrackRole};
    let dir = tempfile::tempdir().unwrap();
    let (phone, desk, laptop) = (device(1), device(2), device(3));
    let c = open(dir.path(), CacheConfig::default());
    c.add_member(desk, "desk").unwrap();
    let mut r = Replica::open_with_device(MemoryStore::new(), phone).unwrap();
    let (rec, _) = r.create_recording(RecordingKind::Memo, 1000, 1, None, 1000).unwrap();
    r.set_field(rec, Field::UserNotes, Some("geheim".into()), 1001).unwrap();
    let audio = b"geheime opus bytes".to_vec();
    let blob = BlobRef { hash: BlobHash::of(&audio), size: audio.len() as u64, mime: "audio/ogg".into() };
    r.add_track(rec, blob.clone(), TrackRole::Mic, 0, 1002).unwrap();
    let keep = r.set_field(Uid::from_bytes([8; 16]), Field::UserTitle, Some("bleibt".into()), 1003).unwrap();
    push(&c, &r, 2000);
    c.blobs().put_whole(&blob.hash, &audio).unwrap();

    // a laptop that never saw the purge sends an op for the recording later
    let mut l = Replica::open_with_device(MemoryStore::new(), laptop).unwrap();
    let (ops, _) = r.ops_since(&VersionVector::default(), None).unwrap();
    l.receive(ops, 2000).unwrap();
    let late = l.set_field(rec, Field::UserTitle, Some("geheim-titel".into()), 2001).unwrap();
    r.purge(rec, 3000).unwrap();
    push(&c, &r, 3000);
    assert!(c.blobs().entry(&blob.hash).is_none(), "the audio of a purged recording goes");
    c.sync_round("laptop", SyncRequest { ops: vec![late], ..empty(laptop) }, 3001).unwrap();

    let raw = |c: &Cache| -> Vec<String> {
        let st = c.lock();
        let mut q = st.db.prepare("SELECT json FROM cache_ops").unwrap();
        q.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    };
    let check = |c: &Cache| {
        let ops = raw(c);
        assert!(ops.iter().all(|o| !o.contains("geheim")), "{ops:?}");
        assert!(ops.iter().any(|o| o.contains("bleibt")), "other recordings keep their content");
        // a member that is behind gets stubs and the purge
        let got = c.sync_round("desk", empty(desk), 4000).unwrap();
        let of_rec: Vec<&Op> = got.ops.iter().filter(|o| o.recording == rec).collect();
        assert!(of_rec.iter().all(|o| matches!(o.body, OpBody::Redacted | OpBody::Purged)), "{of_rec:?}");
        assert!(of_rec.iter().any(|o| o.body == OpBody::Purged));
        assert_eq!(got.ops.iter().find(|o| o.recording == keep.recording), Some(&keep));
    };
    check(&c);
    // the cache remembers the purge across a restart
    drop(c);
    let c = open(dir.path(), CacheConfig::default());
    let mut l2 = Replica::open_with_device(MemoryStore::new(), device(4)).unwrap();
    let later = l2.set_field(rec, Field::UserNotes, Some("geheim-2".into()), 5000).unwrap();
    c.sync_round("x", SyncRequest { ops: vec![later], ..empty(device(4)) }, 5000).unwrap();
    check(&c);
}

#[test]
fn a_round_that_fails_to_commit_leaves_memory_as_the_tables() {
    let dir = tempfile::tempdir().unwrap();
    let (p, d) = (device(1), device(2));
    let c = open(dir.path(), CacheConfig::default());
    c.add_member(d, "desk").unwrap();
    let mut more = edits(p, 2, 1000);
    push(&c, &more, 2000);
    let before = (c.version_vector(), c.status().cached_ops);
    let rec = more.recordings().unwrap()[0];
    for i in 0..4u64 {
        more.set_field(rec, Field::UserTitle, Some(format!("more {i}")), 1100 + i).unwrap();
    }
    // the member's row cannot be written: the round's transaction rolls back
    c.lock()
        .db
        .execute_batch(
            "CREATE TRIGGER no_members BEFORE UPDATE ON cache_members BEGIN SELECT RAISE(ABORT, 'disk full'); END;
             CREATE TRIGGER no_new_members BEFORE INSERT ON cache_members BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
    let req = more.sync_request(Some(&c.version_vector()), None, None).unwrap();
    assert!(!req.ops.is_empty());
    assert!(c.sync_round("x", req, 3000).is_err());
    assert_eq!((c.version_vector(), c.status().cached_ops), before, "nothing of the failed round in memory");
    c.lock().db.execute_batch("DROP TRIGGER no_members; DROP TRIGGER no_new_members;").unwrap();
    // and the round again goes through
    push(&c, &more, 4000);
    assert_eq!(c.version_vector().get(&p), 7);
    drop(c);
    let c = open(dir.path(), CacheConfig::default());
    assert_eq!(c.version_vector().get(&p), 7);
}

#[test]
fn a_log_that_went_apart_is_not_passed_on_and_the_member_sees_the_tip() {
    let dir = tempfile::tempdir().unwrap();
    let (p, d) = (device(1), device(2));
    let c = open(dir.path(), CacheConfig::default());
    c.add_member(d, "desk").unwrap();
    // the phone made ops 1..=4, the cache holds them
    push(&c, &edits(p, 3, 1000), 2000);
    assert_eq!(c.version_vector().get(&p), 4);
    // a restored copy that stamped seqs 1..=6 anew
    let restored = edits(p, 5, 5000);
    let (ops, _) = restored.ops_since(&VersionVector::default(), None).unwrap();
    let req = SyncRequest {
        have: restored.version_vector().unwrap(),
        ops,
        ..empty(p)
    };
    let resp = c.sync_round("x", req, 6000).unwrap();
    assert_eq!(c.version_vector().get(&p), 4, "nothing past the fork is kept");
    // the cache's stamp at the last seq both hold differs from the copy's
    let tip = resp.tips.iter().find(|t| t.hlc.device == p).unwrap();
    assert_eq!(tip.seq, 4);
    let (theirs, _) = restored.ops_since(&VersionVector::default(), None).unwrap();
    assert_ne!(theirs[3].hlc, tip.hlc);
}
