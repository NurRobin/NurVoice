//! The device list endpoints and the rules around them, over the router
//! with an in-memory token side.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::*;
use nurvoice_node::{DeviceBook, Introductions, ListPeer, MemoryBlobs, MemoryRows, Node, SyncCaller, SyncStore};
use nurvoice_proto::api::ApiError;
use nurvoice_proto::devices::*;
use nurvoice_proto::grant::SigningKey;
use nurvoice_proto::sync::{DeviceId, SyncRequest, SyncResponse, VersionVector};

/// The PC's id; the phone of `common::tokens()` is device `[1; 16]`.
const PC: [u8; 16] = [9; 16];
const PHONE: [u8; 16] = [1; 16];

#[derive(Default)]
struct Tokens {
    revoked: Mutex<Vec<DeviceId>>,
    fail_once: Mutex<Option<DeviceId>>,
    offered: Mutex<Vec<(String, DeviceId, [u8; 32])>>,
    bound: Mutex<Vec<(String, DeviceId)>>,
    /// Devices this node holds a bound token of.
    held: Mutex<Vec<DeviceId>>,
}

impl Introductions for Tokens {
    fn offer_bound(&self, name: &str, target: DeviceId, key: [u8; 32], _: Duration) -> Result<String, String> {
        self.offered.lock().unwrap().push((name.into(), target, key));
        Ok("code".into())
    }
    fn revoke(&self, device: DeviceId) -> Result<usize, String> {
        self.revoked.lock().unwrap().push(device);
        if self.fail_once.lock().unwrap().take() == Some(device) { return Err("locked".into()); }
        Ok(1)
    }
    fn bind_device(&self, client: &str, device: DeviceId) -> Result<(), String> {
        self.bound.lock().unwrap().push((client.into(), device));
        Ok(())
    }
    fn bound_devices(&self) -> Result<Vec<DeviceId>, String> {
        Ok(self.held.lock().unwrap().clone())
    }
}

struct Echo;
impl SyncStore for Echo {
    fn sync<'a>(
        &'a self,
        _from: &'a SyncCaller,
        req: SyncRequest,
    ) -> nurvoice_node::BoxFuture<'a, Result<SyncResponse, ApiError>> {
        Box::pin(async move {
            Ok(SyncResponse {
                timeline_clock_ms: None,
                device: DeviceId::from_bytes(PC),
                have: req.have,
                ops: Vec::new(),
                more: false,
                want_blobs: Vec::new(),
                tips: Vec::new(),
            })
        })
    }
}

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn new_device(seed: u8, role: DeviceRole) -> NewDevice {
    NewDevice {
        id: DeviceId::from_bytes([seed; 16]),
        key: key(seed).verifying_key().to_bytes(),
        name: format!("dev{seed}"),
        role,
        ticket: String::new(),
    }
}

/// The local clock: removals that come straight from their signer must be current.
fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
}

#[test]
fn failed_storage_keeps_the_old_list_until_a_local_or_remote_retry_succeeds() {
    use nurvoice_node::DeviceRows;
    #[derive(Default)]
    struct Rows(Mutex<bool>);
    impl DeviceRows for Rows {
        fn load(&self) -> Result<Vec<DeviceRecord>,String> { Ok(vec![]) }
        fn save(&self, _: &[DeviceRecord]) -> Result<(),String> {
            if *self.0.lock().unwrap() { Err("disk full".into()) } else { Ok(()) }
        }
    }
    let rows = Arc::new(Rows::default());
    let toks = Arc::new(Tokens::default());
    let me = DeviceId::from_bytes(PC);
    let book = DeviceBook::open(me,Arc::new(key(9)),rows.clone(),toks.clone()).unwrap();
    book.announce_self(new_device(9, DeviceRole::Full),&key(9),1).unwrap();
    for seed in [1,2,3] {
        let d = new_device(seed,DeviceRole::Full);
        book.announce(d.clone(),2).unwrap();
        book.announce_self(d,&key(seed),3).unwrap();
    }
    let mut watch = book.changes();
    for seed in [2,3] {
        let id = DeviceId::from_bytes([seed;16]);
        let phone = DeviceId::from_bytes(PHONE);
        let mut peer = book.snapshot();
        peer.remove(id,&key(1),phone,4).unwrap();
        let remove = || if seed == 2 { book.remove(id,&key(9),4) } else { book.absorb(ListPeer::Device(phone),peer.message(phone)).map(drop) };
        *rows.0.lock().unwrap() = true;
        assert!(remove().is_err() && remove().is_err());
        assert!(book.live_record(&id).is_some() && !watch.has_changed().unwrap());
        assert!(!book.is_removed(&id) && book.peer_syncs(ListPeer::Device(id)));
        assert!(!toks.revoked.lock().unwrap().contains(&id));
        *rows.0.lock().unwrap() = false;
        remove().unwrap();
        assert!(book.is_removed(&id) && watch.has_changed().unwrap());
        watch.mark_unchanged();
        assert!(toks.revoked.lock().unwrap().contains(&id));
    }
}

#[test]
fn a_failed_token_cleanup_retries_even_with_an_unchanged_tombstone() {
    let toks = Arc::new(Tokens::default());
    let me = DeviceId::from_bytes(PC);
    let book = DeviceBook::open(me,Arc::new(key(9)),Arc::new(MemoryRows::default()),toks.clone()).unwrap();
    book.announce_self(new_device(9, DeviceRole::Full),&key(9),1).unwrap();
    let id = DeviceId::from_bytes(PHONE);
    book.adopt(new_device(1,DeviceRole::Full),2).unwrap();
    *toks.fail_once.lock().unwrap() = Some(id);
    assert!(book.remove(id,&key(9),3).is_err());
    assert!(book.is_removed(&id));
    book.remove(id,&key(9),3).unwrap();
    assert_eq!(*toks.revoked.lock().unwrap(),[id,id]);
}

/// A phone that is removed in the middle of a transfer: what it still
/// sends is not taken, and nothing more is handed to it.
#[tokio::test]
async fn a_removal_ends_the_running_transfers_of_the_device() {
    use futures_util::StreamExt;
    use nurvoice_proto::sync::BlobHash;
    let hash = BlobHash::of(b"half and half");
    let upload = multipart(&[], Some(&[b'a'; 4000]));
    let cut = |all: Vec<u8>| {
        let (go, wait) = tokio::sync::oneshot::channel::<()>();
        let (seen, reached) = tokio::sync::oneshot::channel::<()>();
        let rest = all[all.len() / 2..].to_vec();
        let first = futures_util::stream::iter([Ok::<_, std::io::Error>(all[..all.len() / 2].to_vec())]);
        let body = Body::from_stream(first.chain(futures_util::stream::once(async move {
            let _ = seen.send(());
            let _ = wait.await;
            Ok(rest)
        })));
        (body, reached, go)
    };
    for path in ["/v1/audio/transcriptions", "blob"] {
        let engine = Arc::new(Fake::default());
        let (_, book, _) = setup();
        let node = Node::builder(config())
            .tokens(tokens())
            .transcriber(engine.clone())
            .sync(Arc::new(Echo))
            .blobs(Arc::new(MemoryBlobs::new()))
            .devices(book.clone())
            .build();
        book.announce_self(new_device(9, DeviceRole::Full), &key(9), 1).unwrap();
        book.adopt(new_device(1, DeviceRole::Full), 2).unwrap();
        let (req, all) = if path == "blob" {
            let r = Request::put(format!("/v1/blobs/{hash}")).header("upload-offset", 0).header("upload-length", 13);
            (r, b"half and half".to_vec())
        } else {
            (Request::post(path).header("content-type", &upload.0), upload.1.clone())
        };
        let (body, reached, go) = cut(all);
        let running = call(&node, From::Net(Some(OWN)), req.body(body).unwrap());
        let remove = async {
            reached.await.unwrap();
            book.remove_other(DeviceId::from_bytes(PHONE)).unwrap();
        };
        let both = async { tokio::join!(running, remove).0 };
        let r = tokio::time::timeout(Duration::from_secs(5), both).await.expect("ends without the rest");
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{path}");
        assert!(go.send(()).is_err(), "{path}: the rest is not read");
        assert!(engine.started().is_empty());
    }
}

fn setup() -> (Node, Arc<DeviceBook>, Arc<Tokens>) {
    let toks = Arc::new(Tokens::default());
    let book = Arc::new(DeviceBook::open(DeviceId::from_bytes(PC), Arc::new(key(9)), Arc::new(MemoryRows::default()), toks.clone()).unwrap());
    let node = Node::builder(config())
        .tokens(tokens())
        .sync(Arc::new(Echo))
        .blobs(Arc::new(MemoryBlobs::new()))
        .devices(book.clone())
        .build();
    (node, book, toks)
}

fn json_post<T: serde::Serialize>(path: &str, body: &T) -> Request<Body> {
    Request::post(path).header("content-type", "application/json").body(Body::from(serde_json::to_vec(body).unwrap())).unwrap()
}

fn sync_req() -> Request<Body> {
    json_post(
        "/v1/sync",
        &SyncRequest {
            timelines: Vec::new(),
            device: DeviceId::from_bytes(PHONE),
            have: VersionVector::default(),
            ops: Vec::new(),
            limit: None,
            wait: None,
            tips: Vec::new(),
        },
    )
}

#[tokio::test]
async fn an_introduction_code_is_issued_only_for_a_listed_device_that_is_not_removed() {
    let (node, book, toks) = setup();
    book.announce_self(new_device(9, DeviceRole::Full), &key(9), 1).unwrap();
    let target = new_device(5, DeviceRole::Full);
    let ask = |id: DeviceId| json_post("/v1/pair/introduce", &IntroduceRequest { target: id });

    // not on the list: no code
    let r = call(&node, From::Net(Some(OWN)), ask(target.id)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    book.announce(target.clone(), 100).unwrap();
    let r = call(&node, From::Net(Some(OWN)), ask(target.id)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let (name, dev, k) = toks.offered.lock().unwrap()[0].clone();
    assert_eq!((dev, k), (target.id, target.key), "the code is bound to the target's key");
    assert!(name.starts_with("dev5 "), "{name}");
    // a foreign token and a compute-only target get nothing
    assert_eq!(call(&node, From::Net(Some(FOREIGN)), ask(target.id)).await.status, StatusCode::FORBIDDEN);
    let cpu = new_device(6, DeviceRole::ComputeOnly);
    book.announce(cpu.clone(), 101).unwrap();
    assert_eq!(call(&node, From::Net(Some(OWN)), ask(cpu.id)).await.status, StatusCode::FORBIDDEN);
    // removed: the tombstone beats the introduction
    book.remove(target.id, &key(9), 200).unwrap();
    assert_eq!(call(&node, From::Net(Some(OWN)), ask(target.id)).await.status, StatusCode::FORBIDDEN);
    assert!(!book.may_redeem(&target.id));
    assert_eq!(toks.offered.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_tombstone_from_a_peer_strikes_the_token_and_a_self_signed_rejoin_does_not_lift_it() {
    let (node, book, toks) = setup();
    book.announce_self(new_device(9, DeviceRole::Full), &key(9), 1).unwrap();
    let victim = new_device(5, DeviceRole::Full);
    // the phone (the member whose token calls) is on the list
    book.announce(new_device(1, DeviceRole::Full), 100).unwrap();
    // the node scanned the victim; the victim signed its own start
    book.announce(victim.clone(), 100).unwrap();
    let mut own = book.snapshot();
    own.announce_self(victim.clone(), &key(5), 101).unwrap();
    let r = call(&node, From::Net(Some(OWN)), json_post("/v1/devices", &own.message(DeviceId::from_bytes(PHONE)))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert!(book.snapshot().live(&victim.id).is_some());
    assert!(book.snapshot().get(&victim.id).unwrap().origin.is_some());

    // another own device sends a list with the tombstone, signed by the phone
    let mut theirs = book.snapshot();
    theirs.announce_self(new_device(1, DeviceRole::Full), &key(1), 150).unwrap();
    theirs.remove(victim.id, &key(1), DeviceId::from_bytes(PHONE), now_ms()).unwrap();
    let r = call(&node, From::Net(Some(OWN)), json_post("/v1/devices", &theirs.message(DeviceId::from_bytes(PHONE)))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(toks.revoked.lock().unwrap().as_slice(), [victim.id], "its token is struck at once");
    assert!(book.snapshot().live(&victim.id).is_none());

    // the device signs a rejoin for itself, as an older version allowed, and a member's list carries it
    let victim_rec = book.snapshot().get(&victim.id).unwrap().clone();
    let mut msg = serde_json::to_value(DevicesMessage { device: DeviceId::from_bytes(PHONE), records: vec![victim_rec], bind: None }).unwrap();
    let mut signed = b"nurvoice-rejoin-v1\0".to_vec();
    signed.extend_from_slice(victim.id.as_bytes());
    signed.extend_from_slice(&victim.key);
    signed.extend_from_slice(&1u32.to_be_bytes());
    signed.extend_from_slice(&400u64.to_be_bytes());
    let sig = nurvoice_proto::grant::sig_hex(&nurvoice_proto::grant::sign_message(&key(5), &signed));
    msg["records"][0]["rejoin"] = serde_json::json!({ "epoch": 1, "at": 400, "key": nurvoice_proto::pairing::fingerprint_hex(&victim.key), "sig": sig });
    let r = call(&node, From::Net(Some(OWN)), json_post("/v1/devices", &msg)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert!(book.snapshot().live(&victim.id).is_none(), "nothing lifts a removal");
}

/// 64 entries, each with rules and what it confirms of 64 others, are more
/// than the 256 KiB an earlier version took.
#[tokio::test]
async fn a_full_list_with_every_restriction_fits_into_a_message() {
    let (node, book, _) = setup();
    book.announce_self(new_device(9, DeviceRole::Full), &key(9), 1).unwrap();
    book.announce(new_device(1, DeviceRole::Full), 100).unwrap();
    let mut msg = serde_json::to_value(book.snapshot().message(DeviceId::from_bytes(PHONE))).unwrap();
    for (size, status) in [(600 << 10, StatusCode::OK), (1100 << 10, StatusCode::PAYLOAD_TOO_LARGE)] {
        msg["later"] = "x".repeat(size).into();
        assert_eq!(call(&node, From::Net(Some(OWN)), json_post("/v1/devices", &msg)).await.status, status);
    }
}

#[tokio::test]
async fn migration_a_token_from_before_the_list_is_bound_only_by_a_proof_of_its_device_key() {
    let (node, book, toks) = setup();
    book.announce_self(new_device(9, DeviceRole::Full), &key(9), 1).unwrap();
    // the OWN test token has a device already; a legacy one has none
    let legacy = StaticTokensNoDevice::node(book.clone());
    let phone = new_device(7, DeviceRole::Full);
    let mut l = DeviceList::new();
    l.announce_self(phone.clone(), &key(7), 10).unwrap();
    let post = |bind: Option<BindProof>| {
        let mut m = l.message(phone.id);
        m.bind = bind;
        json_post("/v1/devices", &m)
    };
    let pc = DeviceId::from_bytes(PC);
    let good = BindProof::sign(&key(7), phone.id, pc);

    // the entry alone binds nothing, nor does a proof of another key, for
    // another node, or a stranger's replay of the list
    for bind in [None, Some(BindProof::sign(&key(8), phone.id, pc)), Some(BindProof::sign(&key(7), phone.id, DeviceId::from_bytes([3; 16])))] {
        let r = call(&legacy, From::Net(Some("legacy-token")), post(bind)).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text());
    }
    assert!(toks.bound.lock().unwrap().is_empty(), "nothing was bound");
    assert!(book.snapshot().get(&phone.id).is_none(), "and nothing was listed");

    // a token of someone else's never binds, whatever it proves
    let foreign = StaticTokensNoDevice::foreign_node(book.clone());
    let r = call(&foreign, From::Net(Some("foreign-token")), post(Some(good.clone()))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text());
    assert!(toks.bound.lock().unwrap().is_empty() && book.snapshot().get(&phone.id).is_none());

    // the device's own proof binds the own token to a device the list has not seen:
    // this node takes it in and countersigns, and takes nothing else of the message
    let attacker = new_device(4, DeviceRole::Full);
    let mut with_extra = l.clone();
    with_extra.announce_self(attacker.clone(), &key(4), 11).unwrap();
    let mut m = with_extra.message(phone.id);
    m.bind = Some(good);
    let r = call(&legacy, From::Net(Some("legacy-token")), json_post("/v1/devices", &m)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(toks.bound.lock().unwrap().as_slice(), [("old-phone".to_string(), phone.id)]);
    assert!(book.snapshot().get(&attacker.id).is_none(), "the binding request merges nothing");
    let listed = book.snapshot().live(&phone.id).cloned().expect("the device is listed now");
    assert_eq!(listed.key, phone.key);
    assert_eq!(listed.admission.map(|a| a.by), Some(DeviceId::from_bytes(PC)), "and countersigned by this node");
    let answer: DevicesMessage = serde_json::from_slice(&r.body).unwrap();
    assert!(answer.records.iter().any(|r| r.id == phone.id));
    // the phone joins the answer, signs the start this node countersigned, and
    // a third device that knows this node takes it in
    // (the phone paired with this node, so it takes the node in itself)
    let mut phone_list = l.clone();
    phone_list.merge_from(Some(pc), answer.records.clone());
    phone_list.countersign(pc, phone.id, &key(7)).unwrap();
    phone_list.merge_from(Some(pc), answer.records.clone());
    phone_list.announce_self(phone.clone(), &key(7), 20).unwrap();
    let full = phone_list.get(&phone.id).unwrap().clone();
    assert!(full.origin.is_some() && full.admission.is_some());
    let third_dev = new_device(6, DeviceRole::Full);
    let mut third = DeviceList::new();
    third.announce_self(third_dev.clone(), &key(6), 5).unwrap();
    third.merge_from(Some(pc), answer.records.clone());
    third.countersign(pc, third_dev.id, &key(6)).unwrap();
    third.merge_from(Some(pc), answer.records.clone());
    assert!(third.get(&phone.id).is_none(), "not before the device signed it");
    third.merge(vec![full]);
    assert!(third.live(&phone.id).is_some());
    drop(node);
}

#[tokio::test]
async fn once_a_list_exists_a_token_without_a_device_uses_neither_the_list_nor_an_introduction() {
    let (_, book, _) = setup();
    book.announce_self(new_device(9, DeviceRole::Full), &key(9), 1).unwrap();
    let legacy = StaticTokensNoDevice::node(book.clone());
    // an app paired by QR code has no device key: it still syncs
    let sync = call(&legacy, From::Net(Some("legacy-token")), sync_req()).await;
    assert_eq!(sync.status, StatusCode::OK, "{}", sync.text());
    let r = call(&legacy, From::Net(Some("legacy-token")), json_post("/v1/devices", &DevicesMessage::default())).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text());
    let ask = json_post("/v1/pair/introduce", &IntroduceRequest { target: DeviceId::from_bytes([5; 16]) });
    assert_eq!(call(&legacy, From::Net(Some("legacy-token")), ask).await.status, StatusCode::FORBIDDEN);
    // before any list exists nothing changes for it
    let (_, empty, _) = setup();
    let legacy = StaticTokensNoDevice::node(empty);
    let r = call(&legacy, From::Net(Some("legacy-token")), json_post("/v1/devices", &DevicesMessage::default())).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
}

#[tokio::test]
async fn an_unbound_desktop_token_does_not_sync_once_a_list_exists_but_an_app_does() {
    let (_, book, _) = setup();
    let node = |kind| {
        let t = nurvoice_node::StaticTokens::new().with("t", nurvoice_node::ClientInfo { kind, ..nurvoice_node::ClientInfo::own("c") });
        Node::builder(config()).tokens(Arc::new(t)).sync(Arc::new(Echo)).blobs(Arc::new(MemoryBlobs::new())).devices(book.clone()).build()
    };
    let blob = || Request::head(format!("/v1/blobs/{}", nurvoice_proto::sync::BlobHash::from_bytes([3; 32]))).body(Body::empty()).unwrap();
    // no list yet: nothing changes for either
    assert_eq!(call(&node(nurvoice_node::PairKind::Desktop), From::Net(Some("t")), sync_req()).await.status, StatusCode::OK);
    book.announce_self(new_device(9, DeviceRole::Full), &key(9), 1).unwrap();
    let desktop = call(&node(nurvoice_node::PairKind::Desktop), From::Net(Some("t")), sync_req()).await;
    assert_eq!(desktop.status, StatusCode::FORBIDDEN, "{}", desktop.text());
    assert_eq!(call(&node(nurvoice_node::PairKind::Desktop), From::Net(Some("t")), blob()).await.status, StatusCode::FORBIDDEN);
    assert_eq!(call(&node(nurvoice_node::PairKind::App), From::Net(Some("t")), sync_req()).await.status, StatusCode::OK);
}

#[tokio::test]
async fn an_answer_is_taken_only_from_an_own_device_of_the_list_that_says_it_is() {
    let (_, book, _) = setup();
    let pc = new_device(9, DeviceRole::Full);
    book.announce_self(pc.clone(), &key(9), 1).unwrap();
    let (peer, cpu, stranger) = (new_device(5, DeviceRole::Full), new_device(6, DeviceRole::ComputeOnly), new_device(7, DeviceRole::Full));
    book.announce(peer.clone(), 2).unwrap();
    book.announce(cpu.clone(), 2).unwrap();
    // the peer's list: it took `extra` in (a scan) and `extra` signed its own entry
    let answer = |from: &NewDevice, extra: &NewDevice| {
        let mut l = book.snapshot();
        l.announce_self(peer.clone(), &key(5), 4).unwrap();
        if l.get(&extra.id).is_none() {
            l.announce(extra.clone(), peer.id, &key(5), 5).unwrap();
        }
        l.announce_self(extra.clone(), &key(extra.id.as_bytes()[0]), 6).unwrap();
        DevicesMessage { device: from.id, records: l.records().cloned().collect(), bind: None }
    };
    // a peer that is not on the list, a compute-only one
    assert!(book.absorb(ListPeer::Device(stranger.id), answer(&stranger, &stranger)).is_err());
    assert!(book.absorb(ListPeer::Device(cpu.id), answer(&cpu, &cpu)).is_err());
    assert!(book.snapshot().get(&stranger.id).is_none());
    // a listed peer that answers as another device
    assert!(book.absorb(ListPeer::Device(peer.id), answer(&stranger, &stranger)).is_err());
    // a route whose key is nobody's, a route of the right key but another device id
    assert!(book.absorb(ListPeer::Key([1; 32]), answer(&peer, &stranger)).is_err());
    assert!(book.absorb(ListPeer::Key(peer.key), answer(&stranger, &stranger)).is_err());
    assert!(book.snapshot().get(&stranger.id).is_none());
    // the right peer: its signed entries are taken
    book.absorb(ListPeer::Device(peer.id), answer(&peer, &stranger)).unwrap();
    assert!(book.snapshot().live(&stranger.id).is_some());
    book.absorb(ListPeer::Key(peer.key), answer(&peer, &peer)).unwrap();
    assert_eq!(book.peer_device(ListPeer::Key(peer.key)), Some(peer.id));
    // a tombstone signed by a device that is not on the list is not taken
    let mut theirs = DeviceList::from_records(book.snapshot().records().cloned());
    let outsider = new_device(8, DeviceRole::Full);
    theirs = DeviceList::from_records(theirs.records().cloned().chain(std::iter::once({
        let mut o = DeviceList::new();
        o.announce_self(outsider.clone(), &key(8), 1).unwrap();
        o.get(&outsider.id).unwrap().clone()
    })));
    theirs.remove(peer.id, &key(8), outsider.id, 9).unwrap();
    let msg = DevicesMessage { device: peer.id, records: theirs.records().cloned().collect(), bind: None };
    book.absorb(ListPeer::Device(peer.id), msg).unwrap();
    assert!(book.snapshot().live(&peer.id).is_some());

    // this node removed itself: no exchange at all
    book.remove(pc.id, &key(9), 20).unwrap();
    assert!(book.removed_self());
    assert!(book.absorb(ListPeer::Device(peer.id), answer(&peer, &peer)).is_err());
}

struct StaticTokensNoDevice;
impl StaticTokensNoDevice {
    fn node(book: Arc<DeviceBook>) -> Node {
        let t = nurvoice_node::StaticTokens::new().with("legacy-token", nurvoice_node::ClientInfo::own("old-phone"));
        Node::builder(config())
            .tokens(Arc::new(t))
            .sync(Arc::new(Echo))
            .blobs(Arc::new(MemoryBlobs::new()))
            .devices(book)
            .build()
    }

    fn foreign_node(book: Arc<DeviceBook>) -> Node {
        let t = nurvoice_node::StaticTokens::new().with("foreign-token", nurvoice_node::ClientInfo::foreign("n8n"));
        Node::builder(config())
            .tokens(Arc::new(t))
            .sync(Arc::new(Echo))
            .blobs(Arc::new(MemoryBlobs::new()))
            .devices(book)
            .build()
    }
}

#[tokio::test]
async fn a_compute_only_device_gets_neither_sync_nor_the_list() {
    let (node, book, _) = setup();
    book.announce_self(new_device(9, DeviceRole::Full), &key(9), 1).unwrap();
    // the phone of the test token is a full device: sync works
    let mut phone = new_device(1, DeviceRole::Full);
    phone.id = DeviceId::from_bytes(PHONE);
    book.announce(phone.clone(), 100).unwrap();
    assert_eq!(call(&node, From::Net(Some(OWN)), sync_req()).await.status, StatusCode::OK);
    // the list says that device only computes: no sync, no blobs, no list
    phone.role = DeviceRole::ComputeOnly;
    book.announce(phone, 200).unwrap();
    assert_eq!(call(&node, From::Net(Some(OWN)), sync_req()).await.status, StatusCode::FORBIDDEN);
    let blob = Request::head(format!("/v1/blobs/{}", nurvoice_proto::sync::BlobHash::from_bytes([3; 32]))).body(Body::empty()).unwrap();
    assert_eq!(call(&node, From::Net(Some(OWN)), blob).await.status, StatusCode::FORBIDDEN);
    let r = call(&node, From::Net(Some(OWN)), json_post("/v1/devices", &DevicesMessage { device: DeviceId::from_bytes(PHONE), records: vec![], bind: None })).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // a node that is compute-only itself serves none of it
    let bare = Node::builder(config()).tokens(tokens()).build();
    assert_eq!(call(&bare, From::Net(Some(OWN)), sync_req()).await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        call(&bare, From::Net(Some(OWN)), json_post("/v1/devices", &DevicesMessage { device: DeviceId::from_bytes(PHONE), records: vec![], bind: None })).await.status,
        StatusCode::NOT_FOUND
    );
}

/// A peer's own list: its signed entry and `extra` ones.
fn peer_message(peer: &NewDevice, extra: &[&NewDevice]) -> DevicesMessage {
    let mut l = DeviceList::new();
    l.announce_self(peer.clone(), &key(peer.id.as_bytes()[0]), 5).unwrap();
    for e in extra {
        l.announce_self((*e).clone(), &key(e.id.as_bytes()[0]), 6).unwrap();
    }
    l.message(peer.id)
}

#[tokio::test]
async fn meet_takes_one_entry_of_a_peer_whose_route_proves_its_key() {
    let (_, book, _) = setup();
    book.announce_self(new_device(9, DeviceRole::Full), &key(9), 1).unwrap();
    let (peer, other, attacker) = (new_device(5, DeviceRole::Full), new_device(6, DeviceRole::Full), new_device(4, DeviceRole::Full));
    let msg = peer_message(&peer, &[&attacker]);
    let refused = |auth: Option<[u8; 32]>, route: Option<ListPeer>| book.meet(auth, route, peer.id, msg.clone()).is_err();
    // a URL peer proves no key
    assert!(refused(None, None));
    assert!(refused(None, Some(ListPeer::Device(peer.id))));
    // another key than the entry's
    assert!(refused(Some(other.key), None));
    // a route made for another device, or for another key
    assert!(refused(Some(peer.key), Some(ListPeer::Device(other.id))));
    assert!(refused(Some(peer.key), Some(ListPeer::Key(other.key))));
    // an answer that is another device's
    assert!(book.meet(Some(peer.key), None, other.id, msg.clone()).is_err());
    assert!(book.snapshot().get(&peer.id).is_none() && book.snapshot().get(&attacker.id).is_none());
    // the right route: the peer's own entry, nothing of the other records
    book.meet(Some(peer.key), Some(ListPeer::Key(peer.key)), peer.id, msg.clone()).unwrap();
    let l = book.snapshot();
    assert!(l.live(&peer.id).is_some_and(|r| r.origin_valid() && r.admission.is_none()));
    assert!(l.get(&attacker.id).is_none(), "the one entry only");
    // a device the list knows is not met again, and a key it has is not taken twice
    assert!(book.meet(Some(peer.key), None, peer.id, msg).is_err());
    let mut twin = peer_message(&peer, &[]);
    twin.device = other.id;
    twin.records[0].id = other.id;
    assert!(book.meet(Some(peer.key), None, other.id, twin).is_err());
}

#[tokio::test]
async fn a_met_entry_removes_nobody_until_this_node_countersigned_it() {
    let (_, book, toks) = setup();
    let pc = DeviceId::from_bytes(PC);
    book.announce_self(new_device(9, DeviceRole::Full), &key(9), 1).unwrap();
    let (peer, victim) = (new_device(5, DeviceRole::Full), new_device(3, DeviceRole::Full));
    book.announce(victim.clone(), 2).unwrap();
    book.meet(Some(peer.key), None, peer.id, peer_message(&peer, &[])).unwrap();
    // the peer's list with its removal of the victim, current
    let mut theirs = book.snapshot();
    theirs.remove(victim.id, &key(5), peer.id, now_ms()).unwrap();
    let msg = theirs.message(peer.id);
    // known, not listed: no code is redeemed for it and no job goes there; its answer is read,
    // but a removal of a device that is not a member's counts for nothing
    let route = ListPeer::Key(peer.key);
    assert!(book.peer_known(route) && !book.peer_listed(route) && book.peer_syncs(route), "no job, but the sync that brings the countersignature");
    assert!(!book.may_redeem(&peer.id));
    book.absorb(route, msg.clone()).unwrap();
    assert!(book.snapshot().live(&victim.id).is_some(), "the entry is not countersigned");
    // the peer comes in with its own token: this node countersigns it, and the removal counts
    let client = nurvoice_node::ClientInfo { device: Some(peer.id), ..nurvoice_node::ClientInfo::own("peer") };
    book.exchange(&client, msg).unwrap();
    assert!(book.peer_listed(route) && book.may_redeem(&peer.id));
    let l = book.snapshot();
    assert_eq!(l.get(&peer.id).unwrap().admission.map(|a| a.by), Some(pc));
    assert!(l.live(&victim.id).is_none());
    assert_eq!(toks.revoked.lock().unwrap().as_slice(), [victim.id]);
}

/// A list from before countersignatures: every entry signed by its device, none vouched for.
fn legacy_rows(seeds: &[u8]) -> Arc<MemoryRows> {
    use nurvoice_node::DeviceRows;
    let rows = Arc::new(MemoryRows::default());
    let mut all = Vec::new();
    for (i, s) in seeds.iter().enumerate() {
        let mut l = DeviceList::new();
        l.announce_self(new_device(*s, DeviceRole::Full), &key(*s), 10 + i as u64).unwrap();
        all.extend(l.records().cloned());
    }
    rows.save(&all).unwrap();
    rows
}

#[tokio::test]
async fn loading_a_legacy_list_countersigns_what_this_node_holds_a_token_of_and_the_removal_spreads() {
    let toks = Arc::new(Tokens::default());
    let (b, c) = (new_device(6, DeviceRole::Full), new_device(7, DeviceRole::Full));
    toks.held.lock().unwrap().extend([b.id, c.id]);
    let rows = legacy_rows(&[9, 6, 7]);
    let book = DeviceBook::open(DeviceId::from_bytes(PC), Arc::new(key(9)), rows, toks).unwrap();
    let pc = DeviceId::from_bytes(PC);
    let l = book.snapshot();
    assert_eq!(l.get(&b.id).unwrap().admission.map(|a| a.by), Some(pc));
    assert_eq!(l.get(&c.id).unwrap().admission.map(|a| a.by), Some(pc));
    assert!(l.is_member(&pc), "the node that took the others in is the founder");
    // the old device b removes c; a second replica and a phone-like one take it
    let mut by_b = l.clone();
    by_b.remove(c.id, &key(6), b.id, now_ms()).unwrap();
    for mut replica in [l.clone(), DeviceList::from_records(l.records().cloned())] {
        assert_eq!(replica.merge_from(Some(b.id), by_b.records().cloned()).removed, [c.id]);
    }
    // without the migration the same removal is not taken
    use nurvoice_node::DeviceRows;
    let mut old = DeviceList::from_records(legacy_rows(&[9, 6, 7]).load().unwrap());
    assert!(old.merge_from(Some(b.id), by_b.records().cloned()).rejected >= 1);
    assert!(old.live(&c.id).is_some());
}

#[tokio::test]
async fn only_the_key_of_a_live_full_member_may_be_given_a_dictation() {
    let (_, book, _) = setup();
    book.announce_self(new_device(9, DeviceRole::Full), &key(9), 1).unwrap();
    let (full, compute, gone, plain) = (new_device(2, DeviceRole::Full), new_device(3, DeviceRole::ComputeOnly), new_device(4, DeviceRole::Full), new_device(5, DeviceRole::Full));
    for d in [&full, &compute, &gone] {
        book.announce(d.clone(), 2).unwrap();
    }
    book.announce_self(full.clone(), &key(2), 4).unwrap();
    book.remove(gone.id, &key(9), now_ms()).unwrap();
    // introduced itself only: no member took it in
    let mut theirs = DeviceList::new();
    theirs.announce_self(plain.clone(), &key(5), 3).unwrap();
    book.meet(Some(plain.key), None, plain.id, theirs.message(plain.id)).unwrap();
    assert!(book.is_full_member_key(&full.key));
    assert!(!book.is_full_member_key(&compute.key), "compute-only");
    assert!(!book.is_full_member_key(&gone.key), "removed");
    assert!(!book.is_full_member_key(&plain.key), "nobody took it in");
    assert!(!book.is_full_member_key(&[0; 32]), "not on the list");
}

/// A replica that wakes long polls, as a cache does.
struct Holding(nurvoice_node::ReplicaSync<nurvoice_sync::MemoryStore>, tokio::sync::watch::Sender<u64>);

impl SyncStore for Holding {
    fn sync<'a>(&'a self, from: &'a SyncCaller, req: SyncRequest) -> nurvoice_node::BoxFuture<'a, Result<SyncResponse, ApiError>> {
        self.0.sync(from, req)
    }
    fn arrivals(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.1.subscribe())
    }
}

/// The phone changes a rule on its own copy and hands the list over.
fn phone_says(book: &DeviceBook, patch: nurvoice_proto::swarm::RulesPatch) {
    let phone = DeviceId::from_bytes(PHONE);
    let mut list = book.snapshot();
    list.init_rules(phone, &key(1), true, true).unwrap();
    if !patch.is_empty() {
        list.set_rules(phone, &key(1), phone, patch).unwrap();
    }
    list.confirm_rules(phone, &key(1)).unwrap();
    book.absorb(ListPeer::Device(phone), list.message(phone)).unwrap();
}

#[tokio::test]
async fn a_device_that_receives_nothing_gets_it_on_no_way_and_still_hands_over() {
    use http_body_util::BodyExt;
    use nurvoice_node::{ClientInfo, StaticTokens};
    use nurvoice_proto::swarm::RulesPatch;
    use nurvoice_proto::sync::{BlobHash, BlobRef, RecordingKind, TrackRole};
    use nurvoice_sync::{MemoryStore, Replica};
    use tower::ServiceExt;

    let phone = DeviceId::from_bytes(PHONE);
    let book = Arc::new(DeviceBook::open(DeviceId::from_bytes(PC), Arc::new(key(9)), Arc::new(MemoryRows::default()), Arc::new(Tokens::default())).unwrap());
    book.announce_self(new_device(9, DeviceRole::Full), &key(9), 1).unwrap();
    book.init_rules(true).unwrap();
    book.announce(new_device(1, DeviceRole::Full), 2).unwrap();
    book.announce_self(new_device(1, DeviceRole::Full), &key(1), 3).unwrap();
    phone_says(&book, RulesPatch::default());
    let replica = Arc::new(Mutex::new(Replica::open_with_device(MemoryStore::new(), DeviceId::from_bytes(PC)).unwrap()));
    let store = Arc::new(Holding(nurvoice_node::ReplicaSync::shared(replica.clone()), tokio::sync::watch::channel(0).0));
    let tokens = StaticTokens::new()
        .with(OWN, ClientInfo { device: Some(phone), ..ClientInfo::own("phone") })
        .with("app", ClientInfo::own("old app"));
    let node = Node::builder(config()).tokens(Arc::new(tokens)).sync(store.clone()).blobs(Arc::new(MemoryBlobs::new())).devices(book.clone()).build();

    let audio = vec![7u8; (2 << 20) + 5];
    let blob = BlobRef { hash: BlobHash::of(&audio), size: audio.len() as u64, mime: "audio/mp4".into() };
    let path = format!("/v1/blobs/{}", blob.hash);
    let put = |data: &[u8], hash: BlobHash| {
        Request::put(format!("/v1/blobs/{hash}")).header("Upload-Length", data.len()).body(Body::from(data.to_vec())).unwrap()
    };
    assert_eq!(call(&node, From::Local, put(&audio, blob.hash)).await.status, StatusCode::NO_CONTENT);
    let record = |r: &Mutex<Replica<MemoryStore>>, blob: Option<BlobRef>| {
        let mut r = r.lock().unwrap();
        let (id, _) = r.create_recording(RecordingKind::Memo, 1, 1, None, now_ms()).unwrap();
        if let Some(blob) = blob {
            r.add_track(id, blob, TrackRole::Mic, 0, now_ms()).unwrap();
        }
        id
    };
    record(&replica, Some(blob.clone()));
    let mine = Mutex::new(Replica::open_with_device(MemoryStore::new(), phone).unwrap());
    let ask = |token: &'static str, wait: Option<u32>| {
        let mut req = mine.lock().unwrap().sync_request(Some(&VersionVector::default()), None, None).unwrap();
        if wait.is_some() {
            req.ops.clear();
        }
        req.wait = wait;
        let (node, req) = (node.clone(), json_post("/v1/sync", &req));
        async move {
            let r = call(&node, From::Net(Some(token)), req).await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.text());
            serde_json::from_value::<SyncResponse>(r.json()).unwrap()
        }
    };
    let get = || Request::get(&path).body(Body::empty()).unwrap();
    assert_eq!(ask(OWN, None).await.ops.len(), 2);
    assert_eq!(ask("app", None).await.ops.len(), 2);

    // a download under way, a poll that is answered already, then the block
    let mut download = get();
    download.headers_mut().insert("authorization", format!("Bearer {OWN}").parse().unwrap());
    download.extensions_mut().insert(nurvoice_node::Peer::network());
    let mut body = node.router().oneshot(download).await.unwrap().into_body();
    assert!(body.frame().await.unwrap().is_ok());
    let block = RulesPatch { share_new: None, receive: Some(false) };
    let rules = book.set_rules(phone, block).unwrap();
    assert!(!rules.receive && rules.receive_status.unwrap().effective, "the one who hands out is this node");
    assert!(body.collect().await.is_err(), "the rest of the audio stays here");
    assert_eq!(call(&node, From::Net(Some(OWN)), get()).await.status, StatusCode::FORBIDDEN);
    let own = record(&mine, Some(BlobRef { hash: BlobHash::of(b"mine"), size: 4, mime: "audio/mp4".into() }));
    let r = ask(OWN, None).await;
    assert!(r.ops.is_empty() && !r.more);
    assert_eq!(r.have.get(&phone), 2, "its own recording arrived");
    assert!(replica.lock().unwrap().recording(own).unwrap().is_some() && r.want_blobs.contains(&BlobHash::of(b"mine")));
    assert_eq!(call(&node, From::Net(Some(OWN)), put(b"mine", BlobHash::of(b"mine"))).await.status, StatusCode::NO_CONTENT);
    // nobody knows which device the old app is: it may be the phone
    assert!(ask("app", None).await.ops.is_empty());

    // a held poll is not answered by what arrives, but once the phone allows it again
    let held = tokio::spawn(ask(OWN, Some(60)));
    tokio::time::sleep(Duration::from_millis(100)).await;
    record(&replica, None);
    store.1.send_modify(|n| *n += 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!held.is_finished());
    phone_says(&book, RulesPatch { share_new: None, receive: Some(true) });
    store.1.send_modify(|n| *n += 1);
    let r = tokio::time::timeout(Duration::from_secs(5), held).await.unwrap().unwrap();
    assert_eq!(r.ops.iter().filter(|o| o.origin() == DeviceId::from_bytes(PC)).count(), 3);

    // this node receives nothing itself: it takes nothing and tells an older
    // caller, which knows no rules, that there is nothing to send
    book.set_rules(DeviceId::from_bytes(PC), block).unwrap();
    let late = record(&mine, Some(BlobRef { hash: BlobHash::of(b"late"), size: 4, mime: "audio/mp4".into() }));
    let r = ask(OWN, None).await;
    assert!(replica.lock().unwrap().recording(late).unwrap().is_none() && r.want_blobs.is_empty());
    assert!(!mine.lock().unwrap().needs_push(&r.have).unwrap());
    assert!(!r.ops.is_empty(), "handing out goes on");
    assert_eq!(call(&node, From::Net(Some(OWN)), put(b"late", BlobHash::of(b"late"))).await.status, StatusCode::FORBIDDEN);
}

/// A device that only waits here has no other way to hear of a removal or a
/// rule: its poll ends with every change of the list it does not have yet, also
/// with one from just before the poll, and only once each. An older version
/// would not come for the list and goes on waiting.
#[tokio::test]
async fn a_held_poll_ends_when_the_device_list_is_a_newer_one() {
    use nurvoice_proto::swarm::RulesPatch;
    let (phone, me) = (DeviceId::from_bytes(PHONE), DeviceId::from_bytes(PC));
    let book = Arc::new(DeviceBook::open(me, Arc::new(key(9)), Arc::new(MemoryRows::default()), Arc::new(Tokens::default())).unwrap());
    book.announce_self(new_device(9, DeviceRole::Full), &key(9), 1).unwrap();
    book.init_rules(true).unwrap();
    book.adopt(new_device(1, DeviceRole::Full), 2).unwrap();
    book.adopt(new_device(3, DeviceRole::Full), 3).unwrap();
    let replica = nurvoice_sync::Replica::open_with_device(nurvoice_sync::MemoryStore::new(), me).unwrap();
    let store = Holding(nurvoice_node::ReplicaSync::shared(Arc::new(Mutex::new(replica))), tokio::sync::watch::channel(0).0);
    let node = Node::builder(config()).tokens(tokens()).sync(Arc::new(store)).devices(book.clone()).build();
    // the phone's side of the list
    let mut theirs = DeviceList::new();
    theirs.announce_self(new_device(1, DeviceRole::Full), &key(1), 2).unwrap();
    let exchange = async |list: &DeviceList| {
        let r = call(&node, From::Net(Some(OWN)), json_post("/v1/devices", &list.message(phone))).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    };
    let wait = || {
        let body = SyncRequest {
            timelines: Vec::new(), device: phone, have: VersionVector::default(), ops: Vec::new(), limit: Some(1), wait: Some(60), tips: Vec::new(),
        };
        let (node, req) = (node.clone(), json_post("/v1/sync", &body));
        tokio::spawn(async move { call(&node, From::Net(Some(OWN)), req).await })
    };
    let held = async |poll: tokio::task::JoinHandle<Reply>| {
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!poll.is_finished(), "nothing new");
        poll
    };
    let answered = async |poll: tokio::task::JoinHandle<Reply>| {
        let r = tokio::time::timeout(Duration::from_secs(5), poll).await.expect("the poll ends").unwrap();
        assert_eq!(r.status, StatusCode::OK, "{}", r.text());
        assert_eq!(serde_json::from_value::<SyncResponse>(r.json()).unwrap().ops, []);
    };

    // without rules on its entry it is an older version
    exchange(&theirs).await;
    let old = held(wait()).await;
    book.set_rules(me, RulesPatch { share_new: Some(false), receive: None }).unwrap();
    held(old).await.abort();

    theirs.init_rules(phone, &key(1), true, true).unwrap();
    theirs.confirm_rules(phone, &key(1)).unwrap();
    exchange(&theirs).await;
    let poll = held(wait()).await;
    book.set_rules(phone, RulesPatch { share_new: Some(false), receive: None }).unwrap();
    answered(poll).await;
    // told: it does not ask for the list in vain over and over
    held(wait()).await.abort();
    exchange(&theirs).await;
    // between its exchange and its poll
    book.remove_other(DeviceId::from_bytes([3; 16])).unwrap();
    answered(wait()).await;
    exchange(&theirs).await;
    held(wait()).await.abort();
}
