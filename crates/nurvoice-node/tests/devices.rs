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
    offered: Mutex<Vec<(String, DeviceId, [u8; 32])>>,
    bound: Mutex<Vec<(String, DeviceId)>>,
}

impl Introductions for Tokens {
    fn offer_bound(&self, name: &str, target: DeviceId, key: [u8; 32], _: Duration) -> Result<String, String> {
        self.offered.lock().unwrap().push((name.into(), target, key));
        Ok("code".into())
    }
    fn revoke(&self, device: DeviceId) -> Result<usize, String> {
        self.revoked.lock().unwrap().push(device);
        Ok(1)
    }
    fn bind_device(&self, client: &str, device: DeviceId) -> Result<(), String> {
        self.bound.lock().unwrap().push((client.into(), device));
        Ok(())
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
async fn a_tombstone_from_a_peer_strikes_the_token_and_a_forged_rejoin_does_not_lift_it() {
    let (node, book, toks) = setup();
    book.announce_self(new_device(9, DeviceRole::Full), &key(9), 1).unwrap();
    let victim = new_device(5, DeviceRole::Full);
    // the phone (the member whose token calls) is on the list
    book.announce(new_device(1, DeviceRole::Full), 100).unwrap();
    // the node scanned the victim; the victim signed its own start (only such an entry can carry a rejoin)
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
    theirs.remove(victim.id, &key(1), DeviceId::from_bytes(PHONE), 300).unwrap();
    let r = call(&node, From::Net(Some(OWN)), json_post("/v1/devices", &theirs.message(DeviceId::from_bytes(PHONE)))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(toks.revoked.lock().unwrap().as_slice(), [victim.id], "its token is struck at once");
    assert!(book.snapshot().live(&victim.id).is_none());

    // a rejoin that the device's key did not sign is turned down
    let mut forged = book.snapshot().get(&victim.id).unwrap().clone();
    forged.rejoin = Some(Rejoin { epoch: 1, at: 400, key: victim.key, sig: [3; 64] });
    let msg = DevicesMessage { device: DeviceId::from_bytes(PHONE), records: vec![forged], bind: None };
    call(&node, From::Net(Some(OWN)), json_post("/v1/devices", &msg)).await;
    assert!(book.snapshot().live(&victim.id).is_none());

    // the device's own signature does
    let mut mine = book.snapshot();
    mine.rejoin(victim.id, &key(5), 500).unwrap();
    call(&node, From::Net(Some(OWN)), json_post("/v1/devices", &mine.message(DeviceId::from_bytes(PHONE)))).await;
    assert!(book.snapshot().live(&victim.id).is_some());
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
    let mut phone_list = l.clone();
    phone_list.merge_from(Some(pc), answer.records.clone());
    phone_list.announce_self(phone.clone(), &key(7), 20).unwrap();
    let full = phone_list.get(&phone.id).unwrap().clone();
    assert!(full.origin.is_some() && full.admission.is_some());
    let mut third = DeviceList::new();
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
