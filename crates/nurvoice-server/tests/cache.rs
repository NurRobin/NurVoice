//! The swarm cache over HTTP: two replicas (phone and desk) sync through
//! the server, and the cache empties once every member has everything.

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use common::*;
use http_body_util::Full;
use nurvoice_net::client::TcpRoute;
use nurvoice_node::{NetHandler, Node, NodeConfig};
use nurvoice_proto::api::Roles;
use nurvoice_proto::endpoints::{DEVICE_HEADER, SYNC, UPLOAD_LENGTH, UPLOAD_OFFSET, blob_path};
use nurvoice_proto::sync::{
    BlobHash, BlobRef, DeviceId, Field, RecordingKind, SwarmStatus, SyncResponse, TrackRole,
    VersionVector,
};
use nurvoice_server::blobs::FileBlobs;
use nurvoice_server::cache::{Cache, CacheConfig, CacheSync};
use nurvoice_sync::{MemoryStore, Replica};
use tokio::net::TcpListener;

struct CacheServer {
    cache: Arc<Cache>,
    route: TcpRoute,
    _dir: tempfile::TempDir,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Drop for CacheServer {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn cache_server(members: &[(DeviceId, &str)]) -> CacheServer {
    let dir = tempfile::tempdir().unwrap();
    let blobs = Arc::new(FileBlobs::open(&dir.path().join("blobs")).unwrap());
    let cache = Arc::new(
        Cache::open(
            Some(&dir.path().join("cache.db")),
            DeviceId::from_bytes([9; 16]),
            blobs.clone(),
            CacheConfig::default(),
        )
        .unwrap(),
    );
    for (d, n) in members {
        cache.add_member(*d, n).unwrap();
    }
    let tokens = Arc::new(client_tokens());
    let node = Node::builder(NodeConfig::new(
        DeviceId::from_bytes([9; 16]),
        "router",
        Roles::ROUTER,
    ))
    .tokens(tokens.clone())
    .sync(Arc::new(CacheSync(cache.clone())))
    .blobs(blobs)
    .build();
    let app = nurvoice_server::app::compose(&node, None, Some(&cache), gate(&tokens), tokens);
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let server = tokio::spawn(nurvoice_net::server::serve_tcp(
        l,
        NetHandler::for_router(app),
    ));
    CacheServer {
        cache,
        route: TcpRoute::parse(&format!("http://{addr}"), None).unwrap(),
        _dir: dir,
        server,
    }
}

/// A replica with its blob bytes and its token at the server.
struct Device {
    replica: Replica<MemoryStore>,
    blobs: HashMap<BlobHash, Vec<u8>>,
    token: &'static str,
    server_have: Option<VersionVector>,
}

impl Device {
    fn new(id: DeviceId, token: &'static str) -> Self {
        Device {
            replica: Replica::open_with_device(MemoryStore::new(), id).unwrap(),
            blobs: HashMap::new(),
            token,
            server_have: None,
        }
    }

    fn id(&self) -> DeviceId {
        self.replica.device()
    }

    /// Records a memo whose audio (already encrypted, as far as the cache
    /// can tell) is `audio`.
    fn record(&mut self, audio: &[u8], title: &str) {
        let now = nurvoice_sync::now_ms();
        let (rec, _) = self
            .replica
            .create_recording(RecordingKind::Memo, now, 1000, Some("test".into()), now)
            .unwrap();
        let hash = BlobHash::of(audio);
        self.blobs.insert(hash, audio.to_vec());
        self.replica
            .add_track(
                rec,
                BlobRef {
                    hash,
                    size: audio.len() as u64,
                    mime: "application/octet-stream".into(),
                },
                TrackRole::Mic,
                0,
                now,
            )
            .unwrap();
        self.replica
            .set_field(rec, Field::UserTitle, Some(title.into()), now)
            .unwrap();
    }

    /// Sync rounds until neither side lacks ops; uploads wanted blobs and
    /// downloads missing ones.
    async fn sync(&mut self, route: &TcpRoute) {
        self.sync_ops(route).await;
        for b in self.replica.missing_blobs().unwrap() {
            let r = send(
                route,
                request("GET", &blob_path(&b.hash), Some(self.token))
                    .header(DEVICE_HEADER, self.id().to_string())
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await;
            assert_eq!(r.status, 200, "{}", r.text());
            assert_eq!(BlobHash::of(&r.body), b.hash);
            self.blobs.insert(b.hash, r.body.to_vec());
            self.replica.blob_stored(&b.hash).unwrap();
        }
    }

    /// The sync rounds alone, no blob downloads.
    async fn sync_ops(&mut self, route: &TcpRoute) {
        for _ in 0..10 {
            let req = self
                .replica
                .sync_request(self.server_have.as_ref(), None, Some(1000))
                .unwrap();
            let r = send(
                route,
                request("POST", SYNC, Some(self.token))
                    .header("content-type", "application/json")
                    .header(DEVICE_HEADER, self.id().to_string())
                    .body(Full::new(Bytes::from(serde_json::to_vec(&req).unwrap())))
                    .unwrap(),
            )
            .await;
            assert_eq!(r.status, 200, "{}", r.text());
            let resp: SyncResponse = serde_json::from_slice(&r.body).unwrap();
            self.replica
                .absorb(resp.clone(), nurvoice_sync::now_ms())
                .unwrap();
            for h in &resp.want_blobs {
                if let Some(bytes) = self.blobs.get(h).cloned() {
                    self.put_blob(route, h, bytes).await;
                }
            }
            self.server_have = Some(resp.have.clone());
            if !resp.more && !self.replica.needs_push(&resp.have).unwrap() {
                break;
            }
        }
    }

    async fn put_blob(&self, route: &TcpRoute, h: &BlobHash, bytes: Vec<u8>) {
        let r = send(
            route,
            request("PUT", &blob_path(h), Some(self.token))
                .header(UPLOAD_OFFSET, "0")
                .header(UPLOAD_LENGTH, bytes.len().to_string())
                .header(DEVICE_HEADER, self.id().to_string())
                .body(Full::new(Bytes::from(bytes)))
                .unwrap(),
        )
        .await;
        assert!(r.status.is_success(), "{} {}", r.status, r.text());
    }
}

async fn status(route: &TcpRoute, token: &str) -> SwarmStatus {
    let r = get(route, "/v1/swarm", Some(token)).await;
    assert_eq!(r.status, 200, "{}", r.text());
    serde_json::from_slice(&r.body).unwrap()
}

fn ciphertext(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7919 % 251) as u8).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cache_empties_once_every_device_has_everything() {
    let cs = cache_server(&[(phone_device(), "phone"), (desk_device(), "desk")]).await;
    let mut phone = Device::new(phone_device(), PHONE);
    let mut desk = Device::new(desk_device(), DESK);
    let audio = ciphertext(200_000);
    phone.record(&audio, "Einkaufsliste");
    phone.sync(&cs.route).await;

    let s = status(&cs.route, PHONE).await;
    assert_eq!(s.cached_ops, 3);
    assert!(
        s.cached_bytes > audio.len() as u64,
        "the blob is cached: {s:?}"
    );
    assert_eq!(s.devices.len(), 2);

    desk.sync(&cs.route).await;
    let rec = desk.replica.recordings().unwrap()[0];
    let state = desk.replica.recording(rec).unwrap().unwrap();
    assert!(state.is_complete());
    assert_eq!(desk.blobs[&BlobHash::of(&audio)], audio);
    // the desk downloaded the blob to the end: both hold it, it is gone
    assert!(cs.cache.blobs().list().is_empty());
    // the ops stay until the desk reports that it has them
    assert_eq!(status(&cs.route, PHONE).await.cached_ops, 3);

    desk.sync(&cs.route).await;
    let s = status(&cs.route, DESK).await;
    assert_eq!((s.cached_ops, s.cached_bytes), (0, 0), "{s:?}");
    // the cache still knows how far it got, so nothing comes back
    assert_eq!(cs.cache.version_vector().get(&phone_device()), 3);
    phone.sync(&cs.route).await;
    assert_eq!(status(&cs.route, PHONE).await.cached_ops, 0);

    // the desk answers: it travels through the cache the same way
    let r = desk.replica.recordings().unwrap()[0];
    desk.replica
        .set_field(
            r,
            Field::UserNotes,
            Some("Milch".into()),
            nurvoice_sync::now_ms(),
        )
        .unwrap();
    desk.sync(&cs.route).await;
    assert_eq!(status(&cs.route, DESK).await.cached_ops, 1);
    phone.sync(&cs.route).await;
    phone.sync(&cs.route).await;
    assert_eq!(status(&cs.route, DESK).await.cached_ops, 0);
    assert_eq!(
        phone.replica.version_vector().unwrap(),
        desk.replica.version_vector().unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_device_releases_what_only_it_lacked() {
    let gone = DeviceId::from_bytes([5; 16]);
    let cs = cache_server(&[
        (phone_device(), "phone"),
        (desk_device(), "desk"),
        (gone, "old tablet"),
    ])
    .await;
    let mut phone = Device::new(phone_device(), PHONE);
    let mut desk = Device::new(desk_device(), DESK);
    phone.record(&ciphertext(5000), "a");
    phone.sync(&cs.route).await;
    desk.sync(&cs.route).await;
    desk.sync(&cs.route).await;
    let s = status(&cs.route, PHONE).await;
    assert_eq!(s.cached_ops, 3, "the tablet still lacks them");
    assert!(s.cached_bytes > 5000);

    let path = format!("/v1/swarm/{gone}");
    let del = |token: &'static str| {
        let route = cs.route.clone();
        let path = path.clone();
        async move {
            send(
                &route,
                request("DELETE", &path, Some(token))
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
        }
    };
    assert_eq!(del(PHONE).await.status, 403, "only an admin");
    assert_eq!(del(FOREIGN).await.status, 403);
    let r = del(DESK).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let s: SwarmStatus = serde_json::from_slice(&r.body).unwrap();
    assert_eq!((s.cached_ops, s.cached_bytes), (0, 0));
    assert_eq!(s.devices.len(), 2);
    assert_eq!(del(DESK).await.status, 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_own_devices_sync_through_the_cache() {
    let cs = cache_server(&[(phone_device(), "phone")]).await;
    let r = get(&cs.route, "/v1/swarm", Some(FOREIGN)).await;
    assert_eq!(r.status, 403);
    let mut stranger = Device::new(DeviceId::from_bytes([6; 16]), FOREIGN);
    let req = stranger.replica.sync_request(None, None, None).unwrap();
    let r = send(
        &cs.route,
        request("POST", SYNC, Some(stranger.token))
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(serde_json::to_vec(&req).unwrap())))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, 403);
    stranger.server_have = None;
    // the phone's token is bound to the phone's device
    let mut thief = Device::new(DeviceId::from_bytes([6; 16]), PHONE);
    let req = thief.replica.sync_request(None, None, None).unwrap();
    let r = send(
        &cs.route,
        request("POST", SYNC, Some(thief.token))
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(serde_json::to_vec(&req).unwrap())))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, 403);
    thief.server_have = None;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_device_hears_of_new_ops_at_once() {
    let cs = cache_server(&[(phone_device(), "phone"), (desk_device(), "desk")]).await;
    let mut phone = Device::new(phone_device(), PHONE);
    let desk = Device::new(desk_device(), DESK);
    let mut req = desk.replica.sync_request(None, None, Some(1)).unwrap();
    req.wait = Some(30);
    let body = serde_json::to_vec(&req).unwrap();
    let route = cs.route.clone();
    let waiting = tokio::spawn(async move {
        send(
            &route,
            request("POST", SYNC, Some(DESK))
                .header("content-type", "application/json")
                .header(DEVICE_HEADER, desk_device().to_string())
                .body(Full::new(Bytes::from(body)))
                .unwrap(),
        )
        .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!waiting.is_finished(), "nothing there yet: the cache holds the answer");
    phone.record(b"kurz", "Notiz");
    phone.sync(&cs.route).await;
    let r = tokio::time::timeout(std::time::Duration::from_secs(5), waiting).await.unwrap().unwrap();
    assert_eq!(r.status, 200, "{}", r.text());
    let resp: SyncResponse = serde_json::from_slice(&r.body).unwrap();
    assert!(!resp.ops.is_empty(), "the phone's ops wake the desk");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_without_a_paired_device_adds_no_member() {
    let cs = cache_server(&[(phone_device(), "phone")]).await;
    let mut phone = Device::new(phone_device(), PHONE);
    phone.record(&ciphertext(100), "a");
    phone.sync(&cs.route).await;
    let script = Device::new(DeviceId::from_bytes([7; 16]), LOOSE);
    let req = script.replica.sync_request(None, None, None).unwrap();
    let r = send(
        &cs.route,
        request("POST", SYNC, Some(LOOSE))
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(serde_json::to_vec(&req).unwrap())))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.text());
    let s = status(&cs.route, PHONE).await;
    assert_eq!(s.devices.len(), 1, "{s:?}");
}

/// Downloads `h` to the end with `token`, naming `named` in the device header.
async fn fetch(route: &TcpRoute, h: &BlobHash, token: &str, named: Option<DeviceId>) -> Reply {
    let mut b = request("GET", &blob_path(h), Some(token));
    if let Some(d) = named {
        b = b.header(DEVICE_HEADER, d.to_string());
    }
    send(route, b.body(Full::new(Bytes::new())).unwrap()).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blob_counts_for_the_tokens_device_not_the_header() {
    let cs = cache_server(&[(phone_device(), "phone"), (desk_device(), "desk")]).await;
    let mut phone = Device::new(phone_device(), PHONE);
    let mut desk = Device::new(desk_device(), DESK);
    let audio = ciphertext(5000);
    let hash = BlobHash::of(&audio);
    phone.record(&audio, "a");
    phone.sync(&cs.route).await;
    desk.sync_ops(&cs.route).await;
    desk.sync_ops(&cs.route).await;
    let s = status(&cs.route, PHONE).await;
    assert!(s.cached_bytes >= 5000, "the desk lacks the audio");

    // the phone's token cannot speak for the desk
    let r = fetch(&cs.route, &hash, PHONE, Some(desk_device())).await;
    assert_eq!(r.status, 403, "{}", r.text());
    // a token without a paired device gets the blob, but counts for nobody
    let r = fetch(&cs.route, &hash, LOOSE, Some(desk_device())).await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert!(status(&cs.route, PHONE).await.cached_bytes >= 5000, "kept for the desk");

    // the desk's own token counts, header or not
    let r = fetch(&cs.route, &hash, DESK, None).await;
    assert_eq!(r.status, 200, "{}", r.text());
    until("the blob is dropped", || cs.cache.status().cached_bytes < 5000).await;
}
