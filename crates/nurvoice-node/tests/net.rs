//! The node served through nurvoice-net, and sync rounds answered by a
//! nurvoice-sync replica: the three crates working together.
#![cfg(all(feature = "net", feature = "replica"))]

mod common;

use std::sync::Arc;

use bytes::Bytes;
use common::*;
use http_body_util::Full;
use hyper::Request;
use nurvoice_net::client::{TcpRoute, read_body};
use nurvoice_net::tls::NodeCert;
use nurvoice_node::{MemoryBlobs, Node, ReplicaSync};
use nurvoice_proto::sync::{DeviceId, RecordingKind, SyncResponse};
use nurvoice_sync::{MemoryStore, Replica};
use tokio::net::TcpListener;

fn transcribe(audio: &[u8], token: Option<&str>) -> Request<Full<Bytes>> {
    let (ct, body) = multipart(&[("response_format", "text")], Some(audio));
    let mut b = Request::post("/v1/audio/transcriptions").header("content-type", ct);
    if let Some(t) = token {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    b.body(Full::new(Bytes::from(body))).unwrap()
}

async fn send(route: &TcpRoute, req: Request<Full<Bytes>>) -> (u16, Bytes) {
    let resp = route.send(req).await.unwrap();
    let status = resp.status().as_u16();
    (status, read_body(resp, 1 << 20).await.unwrap())
}

#[tokio::test]
async fn loopback_tcp_through_net_needs_a_token_unless_configured() {
    let mut cfg = config();
    cfg.loopback_without_token = true;
    let open = Node::builder(cfg)
        .tokens(tokens())
        .transcriber(Arc::new(Fake::default()))
        .build();
    for (n, tokenless) in [(node(Arc::new(Fake::default())), false), (open, true)] {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let server = tokio::spawn(nurvoice_net::server::serve_tcp(l, n.net_handler()));
        let route = TcpRoute::parse(&format!("http://{addr}"), None).unwrap();
        let (status, body) = send(&route, transcribe(b"lokal", None)).await;
        if tokenless {
            assert_eq!((status, &body[..]), (200, &b"lokal\n"[..]));
        } else {
            assert_eq!(status, 401);
        }
        let (status, body) = send(&route, transcribe(b"mit Token", Some(OWN))).await;
        assert_eq!((status, &body[..]), (200, &b"mit Token\n"[..]));
        server.abort();
    }
}

#[tokio::test]
async fn tls_through_net_needs_a_token_even_on_loopback() {
    let n = node(Arc::new(Fake::default()));
    let cert = NodeCert::generate(&[]).unwrap();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let server = tokio::spawn(nurvoice_net::server::serve_tls(
        l,
        cert.acceptor().unwrap(),
        n.net_handler(),
    ));
    let route = TcpRoute::parse(&format!("https://{addr}"), Some(cert.fingerprint())).unwrap();
    let (status, _) = send(&route, transcribe(b"x", None)).await;
    assert_eq!(status, 401);
    let (status, body) = send(&route, transcribe(b"mit Token", Some(OWN))).await;
    assert_eq!((status, &body[..]), (200, &b"mit Token\n"[..]));
    server.abort();
}

#[tokio::test]
async fn a_sync_round_reaches_the_replica_behind_the_node() {
    // the server's replica
    let server_replica =
        Replica::open_with_device(MemoryStore::new(), DeviceId::from_bytes([7; 16])).unwrap();
    let sync = Arc::new(ReplicaSync::new(server_replica));
    let n = Node::builder(config())
        .tokens(tokens())
        .transcriber(Arc::new(Fake::default()))
        .sync(sync.clone())
        .blobs(Arc::new(MemoryBlobs::new()))
        .build();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let server = tokio::spawn(nurvoice_net::server::serve_tcp(l, n.net_handler()));

    // the phone: the OWN token is paired with device [1; 16]
    let phone_id = DeviceId::from_bytes([1; 16]);
    let mut phone = Replica::open_with_device(MemoryStore::new(), phone_id).unwrap();
    let (rec, _) = phone
        .create_recording(RecordingKind::Memo, 1_000, 5_000, None, 1_000)
        .unwrap();
    // first round without knowing the server's vector: push everything
    let req = phone
        .sync_request(Some(&Default::default()), None, Some(100))
        .unwrap();
    let route = TcpRoute::parse(&format!("http://{addr}"), None).unwrap();
    let http = Request::post(nurvoice_proto::endpoints::SYNC)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {OWN}"))
        .header(
            nurvoice_proto::endpoints::DEVICE_HEADER,
            phone_id.to_string(),
        )
        .body(Full::new(Bytes::from(serde_json::to_vec(&req).unwrap())))
        .unwrap();
    let (status, body) = send(&route, http).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let resp: SyncResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(resp.device, DeviceId::from_bytes([7; 16]));
    assert_eq!(resp.have.get(&phone_id), 1);
    phone.absorb(resp, 2_000).unwrap();

    let r = sync.replica().lock().unwrap();
    assert!(r.recording(rec).unwrap().is_some(), "the recording arrived");
    drop(r);
    server.abort();
}
