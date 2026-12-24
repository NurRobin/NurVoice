//! Sync and blob endpoints over the router.

mod common;

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::*;
use nurvoice_node::{BoxFuture, MemoryBlobs, Node, SyncCaller, SyncStore};
use nurvoice_proto::api::ApiError;
use nurvoice_proto::sync::{BlobHash, DeviceId, SyncRequest, SyncResponse, VersionVector};

#[derive(Default)]
struct EchoSync {
    seen: Mutex<Vec<SyncCaller>>,
}

impl SyncStore for EchoSync {
    fn sync<'a>(
        &'a self,
        from: &'a SyncCaller,
        req: SyncRequest,
    ) -> BoxFuture<'a, Result<SyncResponse, ApiError>> {
        self.seen.lock().unwrap().push(from.clone());
        Box::pin(async move {
            Ok(SyncResponse {
                timeline_clock_ms: None,
                device: DeviceId::from_bytes([7; 16]),
                have: req.have,
                ops: Vec::new(),
                more: false,
                want_blobs: vec![BlobHash::from_bytes([3; 32])],
                tips: Vec::new(),
            })
        })
    }
}

fn replica_node(sync: Arc<EchoSync>) -> Node {
    let mut cfg = config();
    cfg.max_upload_bytes = 64 << 20;
    Node::builder(cfg)
        .tokens(tokens())
        .sync(sync)
        .blobs(Arc::new(MemoryBlobs::new()))
        .build()
}

fn sync_req(device: [u8; 16]) -> Request<Body> {
    let req = SyncRequest {
        timelines: Vec::new(),
        device: DeviceId::from_bytes(device),
        have: VersionVector::default(),
        ops: Vec::new(),
        limit: Some(100),
        wait: None,
        tips: Vec::new(),
    };
    Request::post("/v1/sync")
        .header("content-type", "application/json")
        .header("nurvoice-device", DeviceId::from_bytes(device).to_string())
        .body(Body::from(serde_json::to_vec(&req).unwrap()))
        .unwrap()
}

#[tokio::test]
async fn sync_goes_to_the_store() {
    let sync = Arc::new(EchoSync::default());
    let n = replica_node(sync.clone());
    let rejected = call(&n, From::Net(Some(FOREIGN)), sync_req([1; 16])).await;
    assert_eq!(rejected.status, StatusCode::FORBIDDEN);
    assert!(sync.seen.lock().unwrap().is_empty());
    let r = call(&n, From::Net(Some(OWN)), sync_req([1; 16])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let resp: SyncResponse = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(resp.want_blobs, vec![BlobHash::from_bytes([3; 32])]);
    assert_eq!(
        sync.seen.lock().unwrap()[0].device,
        Some(DeviceId::from_bytes([1; 16]))
    );
    // the phone's token cannot sync as another device
    let r = call(&n, From::Net(Some(OWN)), sync_req([2; 16])).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // header and body must agree
    let mut req = sync_req([1; 16]);
    req.headers_mut().insert(
        "nurvoice-device",
        DeviceId::from_bytes([9; 16]).to_string().parse().unwrap(),
    );
    assert_eq!(
        call(&n, From::Local, req).await.status,
        StatusCode::BAD_REQUEST
    );
    // broken JSON is an OpenAI-style error, not a plain-text rejection
    let req = Request::post("/v1/sync").header("content-type", "application/json").body(Body::from("{")).unwrap();
    let r = call(&n, From::Local, req).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["error"]["code"], "bad_request");
    // without a token, only a body that says it is JSON (no web page form)
    let body = serde_json::to_vec(&SyncRequest {
        timelines: Vec::new(),
        device: DeviceId::from_bytes([1; 16]),
        have: VersionVector::default(),
        ops: Vec::new(),
        limit: None,
        wait: None,
        tips: Vec::new(),
    })
    .unwrap();
    let req = Request::post("/v1/sync").header("content-type", "text/plain").body(Body::from(body)).unwrap();
    assert_eq!(call(&n, From::Local, req).await.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    // a node without a sync store does not serve the path
    let bare = node(Arc::new(Fake::default()));
    assert_eq!(
        call(&bare, From::Local, sync_req([1; 16])).await.status,
        StatusCode::NOT_FOUND
    );
}

fn put(hash: &BlobHash, offset: u64, length: u64, data: &[u8]) -> Request<Body> {
    Request::put(format!("/v1/blobs/{hash}"))
        .header("upload-offset", offset)
        .header("upload-length", length)
        .body(Body::from(data.to_vec()))
        .unwrap()
}

fn head(hash: &BlobHash) -> Request<Body> {
    Request::head(format!("/v1/blobs/{hash}"))
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn blob_upload_resumes() {
    let n = replica_node(Arc::default());
    let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    let hash = BlobHash::of(&data);
    let len = data.len() as u64;
    let me = From::Net(Some(OWN));

    let r = call(&n, me, head(&hash)).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.headers["upload-offset"], "0");

    // first part (larger than one store chunk), then the connection "breaks"
    let r = call(&n, me, put(&hash, 0, len, &data[..1_500_000])).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(r.headers["upload-offset"], "1500000");
    let r = call(&n, me, head(&hash)).await;
    assert_eq!(r.headers["upload-offset"], "1500000");
    assert_eq!(r.headers["upload-length"], len.to_string());

    // not complete yet: not readable
    let get_req = || {
        Request::get(format!("/v1/blobs/{hash}"))
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(call(&n, me, get_req()).await.status, StatusCode::NOT_FOUND);

    // a wrong offset is a conflict that names the right one
    let r = call(&n, me, put(&hash, 10, len, &data[10..20])).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.headers["upload-offset"], "1500000");

    let r = call(&n, me, put(&hash, 1_500_000, len, &data[1_500_000..])).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(r.headers["upload-offset"], len.to_string());

    let r = call(&n, me, get_req()).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.headers["content-length"], len.to_string());
    assert_eq!(&r.body[..], &data[..]);

    let mut req = get_req();
    req.headers_mut()
        .insert("range", "bytes=1000-1009".parse().unwrap());
    let r = call(&n, me, req).await;
    assert_eq!(r.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(r.headers["content-range"], format!("bytes 1000-1009/{len}"));
    assert_eq!(&r.body[..], &data[1000..1010]);

    let mut req = get_req();
    req.headers_mut()
        .insert("range", format!("bytes={len}-").parse().unwrap());
    assert_eq!(
        call(&n, me, req).await.status,
        StatusCode::RANGE_NOT_SATISFIABLE
    );

    // uploading a complete blob again is a no-op
    let r = call(&n, me, put(&hash, 0, len, &data[..10])).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn blob_rules() {
    let n = replica_node(Arc::default());
    let data = b"falscher inhalt";
    let claimed = BlobHash::of(b"etwas anderes");
    let r = call(&n, From::Local, put(&claimed, 0, data.len() as u64, data)).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(
        call(&n, From::Local, head(&claimed)).await.headers["upload-offset"],
        "0"
    );

    let good = BlobHash::of(data);
    // more than announced
    let r = call(&n, From::Local, put(&good, 0, 3, data)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // without Upload-Length
    let req = Request::put(format!("/v1/blobs/{good}"))
        .body(Body::from(&data[..]))
        .unwrap();
    let r = call(&n, From::Local, req).await;
    assert_eq!(r.json()["error"]["param"], "Upload-Length");
    // bad hash, foreign token
    let r = call(
        &n,
        From::Local,
        Request::get("/v1/blobs/xyz").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = call(&n, From::Net(Some(FOREIGN)), head(&good)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // too large for this node
    let r = call(&n, From::Local, put(&good, 0, 1 << 40, data)).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
}

/// A token store whose one pairing can be taken away.
struct Revocable(Mutex<bool>);

impl nurvoice_node::TokenStore for Revocable {
    fn authenticate(&self, token: &str) -> Option<nurvoice_node::ClientInfo> {
        (token == OWN && *self.0.lock().unwrap()).then(|| nurvoice_node::ClientInfo::own("phone"))
    }
}

/// A store with a long poll: it says when something arrived.
struct Waiting {
    arrived: tokio::sync::watch::Sender<u64>,
    /// Whether what it holds is for the caller.
    more: Mutex<bool>,
    asked: Mutex<u32>,
}

impl SyncStore for Waiting {
    fn sync<'a>(
        &'a self,
        _from: &'a SyncCaller,
        req: SyncRequest,
    ) -> BoxFuture<'a, Result<SyncResponse, ApiError>> {
        *self.asked.lock().unwrap() += 1;
        let more = *self.more.lock().unwrap();
        Box::pin(async move {
            Ok(SyncResponse {
                timeline_clock_ms: None,
                device: DeviceId::from_bytes([7; 16]),
                have: req.have,
                ops: Vec::new(),
                more,
                want_blobs: Vec::new(),
                tips: Vec::new(),
            })
        })
    }

    fn arrivals(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.arrived.subscribe())
    }
}

/// A long poll is answered once there is something for the client, not by what
/// is not for it. A client whose pairing is removed meanwhile gets nothing of
/// what arrives afterwards.
#[tokio::test]
async fn a_held_sync_gives_nothing_to_a_client_unpaired_meanwhile() {
    let tokens = Arc::new(Revocable(Mutex::new(true)));
    let store = Arc::new(Waiting {
        arrived: tokio::sync::watch::channel(0u64).0,
        more: Mutex::new(false),
        asked: Mutex::new(0),
    });
    let n = Node::builder(config())
        .tokens(tokens.clone())
        .sync(store.clone())
        .build();
    let held = |n: Node| {
        let body = serde_json::to_vec(&SyncRequest {
            timelines: Vec::new(),
            device: DeviceId::from_bytes([1; 16]),
            have: VersionVector::default(),
            ops: Vec::new(),
            limit: None,
            wait: Some(30),
            tips: Vec::new(),
        })
        .unwrap();
        let req = Request::post("/v1/sync")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        tokio::spawn(async move { call(&n, From::Net(Some(OWN)), req).await })
    };
    let asked = |times: u32| {
        let store = store.clone();
        async move {
            for _ in 0..1000 {
                if *store.asked.lock().unwrap() == times {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            panic!("the store was not asked {times} times");
        }
    };

    // still paired: what arrives is answered, unless it is not for the client
    let first = held(n.clone());
    asked(1).await;
    store.arrived.send_modify(|v| *v += 1);
    asked(2).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!first.is_finished());
    *store.more.lock().unwrap() = true;
    store.arrived.send_modify(|v| *v += 1);
    let r = first.await.unwrap();
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json()["more"], true);
    asked(3).await;
    *store.more.lock().unwrap() = false;

    // unpaired while the answer is held: no second look into the store
    let second = held(n.clone());
    asked(4).await;
    *tokens.0.lock().unwrap() = false;
    store.arrived.send_modify(|v| *v += 1);
    let r = second.await.unwrap();
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.text());
    assert_eq!(r.json()["error"]["code"], "invalid_token");
    assert_eq!(*store.asked.lock().unwrap(), 4);
}
