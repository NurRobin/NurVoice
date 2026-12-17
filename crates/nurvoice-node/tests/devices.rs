//! The device list endpoints and the rules around them, over the router
//! with an in-memory token side.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::*;
use nurvoice_node::{DeviceBook, Introductions, MemoryBlobs, MemoryRows, Node, SyncCaller, SyncStore};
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
    fn revoke(&self, device: DeviceId, _name: &str) -> Result<usize, String> {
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
    let book = Arc::new(DeviceBook::open(DeviceId::from_bytes(PC), Arc::new(MemoryRows::default()), toks.clone()).unwrap());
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
    book.remove(target.id, 200).unwrap();
    assert_eq!(call(&node, From::Net(Some(OWN)), ask(target.id)).await.status, StatusCode::FORBIDDEN);
    assert!(!book.may_redeem(&target.id));
    assert_eq!(toks.offered.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_tombstone_from_a_peer_strikes_the_token_and_a_forged_rejoin_does_not_lift_it() {
    let (node, book, toks) = setup();
    let victim = new_device(5, DeviceRole::Full);
    book.announce(victim.clone(), 100).unwrap();

    // another own device sends a list with the tombstone
    let mut theirs = DeviceList::new();
    theirs.announce(victim.clone(), DeviceId::from_bytes(PHONE), 100).unwrap();
    theirs.remove(victim.id, DeviceId::from_bytes(PHONE), 300).unwrap();
    let r = call(&node, From::Net(Some(OWN)), json_post("/v1/devices", &theirs.message(DeviceId::from_bytes(PHONE)))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(toks.revoked.lock().unwrap().as_slice(), [victim.id], "its token is struck at once");
    assert!(book.snapshot().live(&victim.id).is_none());

    // a rejoin that the device's key did not sign is turned down
    let mut forged = book.snapshot().get(&victim.id).unwrap().clone();
    forged.rejoin = Some(Rejoin { epoch: 1, at: 400, key: victim.key, sig: [3; 64] });
    let msg = DevicesMessage { device: DeviceId::from_bytes(PHONE), records: vec![forged] };
    call(&node, From::Net(Some(OWN)), json_post("/v1/devices", &msg)).await;
    assert!(book.snapshot().live(&victim.id).is_none());

    // the device's own signature does
    let mut mine = book.snapshot();
    mine.rejoin(victim.id, &key(5), 500).unwrap();
    call(&node, From::Net(Some(OWN)), json_post("/v1/devices", &mine.message(DeviceId::from_bytes(PHONE)))).await;
    assert!(book.snapshot().live(&victim.id).is_some());
}

#[tokio::test]
async fn migration_a_token_from_before_the_list_writes_its_entry_and_is_bound() {
    let (node, book, toks) = setup();
    // the OWN test token has a device already; a legacy one has none
    let legacy = StaticTokensNoDevice::node(book.clone());
    let phone = new_device(7, DeviceRole::Full);
    let mut l = DeviceList::new();
    l.announce(phone.clone(), phone.id, 10).unwrap();
    let r = call(&legacy, From::Net(Some("legacy-token")), json_post("/v1/devices", &l.message(phone.id))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert!(book.snapshot().live(&phone.id).is_some(), "the entry is written");
    assert_eq!(toks.bound.lock().unwrap().as_slice(), [("old-phone".to_string(), phone.id)]);
    let answer: DevicesMessage = serde_json::from_slice(&r.body).unwrap();
    assert!(answer.records.iter().any(|r| r.id == phone.id));
    drop(node);
}

struct StaticTokensNoDevice;
impl StaticTokensNoDevice {
    fn node(book: Arc<DeviceBook>) -> Node {
        let t = nurvoice_node::StaticTokens::new().with("legacy-token", nurvoice_node::ClientInfo::own("old-phone"));
        Node::builder(config()).tokens(Arc::new(t)).devices(book).build()
    }
}

#[tokio::test]
async fn a_compute_only_device_gets_neither_sync_nor_the_list() {
    let (node, book, _) = setup();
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
    let r = call(&node, From::Net(Some(OWN)), json_post("/v1/devices", &DevicesMessage { device: DeviceId::from_bytes(PHONE), records: vec![] })).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // a node that is compute-only itself serves none of it
    let bare = Node::builder(config()).tokens(tokens()).build();
    assert_eq!(call(&bare, From::Net(Some(OWN)), sync_req()).await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        call(&bare, From::Net(Some(OWN)), json_post("/v1/devices", &DevicesMessage { device: DeviceId::from_bytes(PHONE), records: vec![] })).await.status,
        StatusCode::NOT_FOUND
    );
}
