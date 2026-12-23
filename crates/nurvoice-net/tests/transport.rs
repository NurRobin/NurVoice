//! Transport tests on loopback only: no relay, no Bonjour on the network,
//! nothing outside this process.

use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use iroh::{EndpointAddr, SecretKey};
use nurvoice_net::client::{Client, Route, TcpRoute, read_body};
use nurvoice_net::p2p::{P2p, P2pConfig};
use nurvoice_net::relay::RelayPolicy;
use nurvoice_net::route::{Cause, Failure, NodeTarget, PathKind, Selector};
use nurvoice_net::tls::NodeCert;
use nurvoice_net::{Body, NetError, Peer, empty, full};
use nurvoice_proto::api::{ApiError, ErrorCode, Health, Roles};
use nurvoice_proto::endpoints::HEALTH;
use nurvoice_proto::sync::DeviceId;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::TcpListener;

const TOKEN: &str = "good-token";

fn json(status: StatusCode, v: &impl serde::Serialize) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(full(serde_json::to_vec(v).unwrap()))
        .unwrap()
}

/// A tiny node: `/health` (full with the right token, public otherwise),
/// `/echo` (answers with the peer kind and the request body), and in busy
/// mode 503 for everything.
#[derive(Clone)]
struct Node {
    device: DeviceId,
    busy: bool,
}

impl Node {
    async fn handle(self, req: Request<Incoming>) -> Response<Body> {
        if self.busy {
            return json(
                StatusCode::SERVICE_UNAVAILABLE,
                &ApiError::new(ErrorCode::Busy, "dictation running")
                    .with_retry(4)
                    .into_body(),
            );
        }
        let peer = req
            .extensions()
            .get::<Peer>()
            .cloned()
            .expect("peer extension");
        match req.uri().path() {
            HEALTH => {
                let authorized = peer.is_local()
                    || req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        == Some(&format!("Bearer {TOKEN}"));
                let h = Health {
                    protocol: 1,
                    version: "test".into(),
                    external_processor: None,
                    no_external: None,
                    roles: Roles::COMPUTE,
                    device: Some(self.device),
                    own: None,
                    former_devices: Vec::new(),
                    name: Some("testnode".into()),
                    model: None,
                    vram: None,
                    queue_len: 0,
                    running: None,
                    gpu_wait_since_ms: None,
                    gpu_waiting: None,
                    dictation_active: false,
                    hosts: Vec::new(),
                    speeds: Vec::new(),
                };
                json(StatusCode::OK, &if authorized { h } else { h.public() })
            }
            "/echo" => {
                let kind = match peer {
                    Peer::Tcp(_) => "tcp".to_string(),
                    Peer::Tls(_) => "tls".to_string(),
                    Peer::Unix => "unix".to_string(),
                    Peer::Iroh(id) => format!("iroh:{id}"),
                };
                let body = req.into_body().collect().await.unwrap().to_bytes();
                let mut out = format!("{kind}\n").into_bytes();
                out.extend_from_slice(&body);
                Response::new(full(out))
            }
            _ => json(
                StatusCode::NOT_FOUND,
                &ApiError::new(ErrorCode::NotFound, "no such path").into_body(),
            ),
        }
    }

    fn handler(self) -> impl nurvoice_net::server::Handler {
        move |req| self.clone().handle(req)
    }
}

async fn iroh_pair(accept_server: bool) -> (P2p, P2p) {
    let cfg = |accept| P2pConfig {
        secret_key: SecretKey::generate(),
        relays: RelayPolicy::disabled(),
        bind: vec!["127.0.0.1:0".parse().unwrap()],
        direct: true,
        accept,
        linger: Duration::from_millis(700),
        connect_timeout: Duration::from_secs(1),
    };
    let server = P2p::bind(cfg(accept_server)).await.unwrap();
    let client = P2p::bind(cfg(false)).await.unwrap();
    (server, client)
}

fn direct_addr(p: &P2p) -> EndpointAddr {
    let sock = p
        .bound_sockets()
        .into_iter()
        .find(SocketAddr::is_ipv4)
        .expect("ipv4 socket");
    EndpointAddr::new(p.id()).with_ip_addr(sock)
}

async fn body_text(resp: Response<Incoming>) -> String {
    String::from_utf8(read_body(resp, 1 << 20).await.unwrap().to_vec()).unwrap()
}

async fn tls_node(node: Node, cert: &NodeCert) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let acceptor = cert.acceptor().unwrap();
    tokio::spawn(nurvoice_net::server::serve_tls(l, acceptor, node.handler()));
    addr
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_endpoints_exchange_http_over_iroh_without_relay() {
    let (server, client) = iroh_pair(true).await;
    let node = Node {
        device: DeviceId::new(),
        busy: false,
    };
    let s = server.clone();
    tokio::spawn(async move { s.serve(node.handler()).await });

    let addr = direct_addr(&server);
    let req = Request::post("/echo")
        .body(full("hallo über iroh"))
        .unwrap();
    let resp = client.send(addr.clone(), req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        body_text(resp).await,
        format!("iroh:{}\nhallo über iroh", client.id())
    );

    // The kept connection carries further requests, also in parallel.
    let mut tasks = Vec::new();
    for i in 0..8 {
        let (c, a) = (client.clone(), addr.clone());
        tasks.push(tokio::spawn(async move {
            let big = vec![b'x'; 200_000 + i];
            let resp = c
                .send(a, Request::post("/echo").body(full(big)).unwrap())
                .await
                .unwrap();
            body_text(resp).await.len()
        }));
    }
    for (i, t) in tasks.into_iter().enumerate() {
        let expected = format!("iroh:{}\n", client.id()).len() + 200_000 + i;
        assert_eq!(t.await.unwrap(), expected);
    }

    // A full URI is sent in origin form; the node sees the same path.
    let resp = client
        .send(
            addr.clone(),
            Request::get("http://ignored.example/health")
                .body(empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let h: Health = serde_json::from_slice(&read_body(resp, 1 << 16).await.unwrap()).unwrap();
    assert!(
        h.device.is_none(),
        "an iroh peer without token is not local"
    );

    // Idle: the kept connection is closed after the linger time, so iroh's
    // keep-alives stop; the next request simply connects again.
    assert_eq!(client.kept_connections(), 1);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(client.kept_connections(), 0, "connection lingered out");
    let resp = client
        .send(
            addr.clone(),
            Request::post("/echo").body(full("again")).unwrap(),
        )
        .await
        .unwrap();
    assert!(body_text(resp).await.ends_with("again"));

    // A slow reader of a large answer keeps the connection: the lease lasts
    // until the body is read (a small body is buffered at once and does not).
    let resp = client
        .send(
            addr.clone(),
            Request::post("/echo")
                .body(full(vec![b's'; 8 << 20]))
                .unwrap(),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(client.kept_connections(), 1, "response still unread");
    assert!(read_body(resp, 16 << 20).await.unwrap().len() > 8 << 20);

    client.close().await;
    server.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn endpoint_that_does_not_accept_refuses_connections() {
    let (server, client) = iroh_pair(false).await;
    let req = Request::get(HEALTH).body(empty()).unwrap();
    // iroh drops the handshake (no ALPN offered), so the client sees an
    // error or nothing at all; it never gets an answer, and gives up after
    // its connect timeout (1 s here) by itself.
    let r = tokio::time::timeout(
        Duration::from_secs(3),
        client.send(direct_addr(&server), req),
    )
    .await;
    assert!(
        matches!(r, Ok(Err(NetError::Iroh(_) | NetError::Timeout))),
        "{r:?}"
    );
    client.close().await;
    server.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tls_pinning_accepts_the_paired_certificate_only() {
    let cert = NodeCert::generate(&["testnode.local".into()]).unwrap();
    let addr = tls_node(
        Node {
            device: DeviceId::new(),
            busy: false,
        },
        &cert,
    )
    .await;
    let url = format!("https://{addr}");

    let good = TcpRoute::parse(&url, Some(cert.fingerprint())).unwrap();
    let resp = good
        .send(Request::post("/echo").body(full("x")).unwrap())
        .await
        .unwrap();
    assert_eq!(body_text(resp).await, "tls\nx");

    let other = NodeCert::generate(&[]).unwrap();
    let bad = TcpRoute::parse(&url, Some(other.fingerprint())).unwrap();
    match bad.send(Request::get(HEALTH).body(empty()).unwrap()).await {
        Err(NetError::PinMismatch { expected, got }) => {
            assert_eq!(expected, other.fingerprint());
            assert_eq!(got, cert.fingerprint());
        }
        r => panic!("expected a pin mismatch, got {r:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_loopback_http_counts_as_local() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let device = DeviceId::new();
    tokio::spawn(nurvoice_net::server::serve_tcp(
        l,
        Node {
            device,
            busy: false,
        }
        .handler(),
    ));
    let route = Route::Tcp(TcpRoute::parse(&format!("http://{addr}"), None).unwrap());
    let resp = Client::default()
        .send(&route, Request::get(HEALTH).body(empty()).unwrap())
        .await
        .unwrap();
    let h: Health = serde_json::from_slice(&read_body(resp, 1 << 16).await.unwrap()).unwrap();
    assert_eq!(h.device, Some(device), "loopback needs no token");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unix_socket_serves_the_same_api() {
    let path = std::env::temp_dir().join(format!("nurvoice-net-test-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let l = tokio::net::UnixListener::bind(&path).unwrap();
    tokio::spawn(nurvoice_net::server::serve_unix(
        l,
        Node {
            device: DeviceId::new(),
            busy: false,
        }
        .handler(),
    ));
    let stream = tokio::net::UnixStream::connect(&path).await.unwrap();
    let resp = nurvoice_net::client::send_on(
        stream,
        "localhost",
        Request::post("/echo").body(full("u")).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(body_text(resp).await, "unix\nu");
    std::fs::remove_file(&path).unwrap();
}

fn closed_port_url() -> String {
    // Bind and drop: nothing listens there afterwards.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let a = l.local_addr().unwrap();
    drop(l);
    format!("https://{a}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selector_prefers_url_falls_back_to_iroh_and_explains_failures() {
    let device = DeviceId::new();
    let cert = NodeCert::generate(&[]).unwrap();
    let node = Node {
        device,
        busy: false,
    };
    let tls_addr = tls_node(node.clone(), &cert).await;
    let (server, client) = iroh_pair(true).await;
    let s = server.clone();
    let h = node.handler();
    tokio::spawn(async move { s.serve(h).await });

    let mut sel = Selector::new(Client::new(Some(client.clone())));
    sel.url_timeout = Duration::from_secs(3);
    sel.iroh_timeout = Duration::from_secs(10);
    let target = NodeTarget {
        device,
        token: TOKEN.into(),
        urls: vec![format!("https://{tls_addr}")],
        tls_sha256: Some(cert.fingerprint()),
        iroh: Some(direct_addr(&server)),
    };

    // URL first.
    let ok = sel.select(&target, &[]).await.unwrap();
    assert_eq!(ok.kind, PathKind::Url);
    assert_eq!(ok.health.device, Some(device));
    assert!(ok.attempts.is_empty());
    assert!(!ok.busy());

    // URL dead (VPN off, PC moved): iroh takes over, the URL failure is kept.
    let mut t2 = target.clone();
    t2.urls = vec![closed_port_url()];
    let ok = sel.select(&t2, &[]).await.unwrap();
    assert_eq!(ok.kind, PathKind::Iroh);
    assert_eq!(ok.attempts.len(), 1);
    assert!(
        matches!(ok.attempts[0].failure, Failure::Unreachable(_)),
        "{:?}",
        ok.attempts
    );

    // Wrong token on every way.
    let mut t3 = target.clone();
    t3.token = "revoked".into();
    let err = sel.select(&t3, &[]).await.unwrap_err();
    assert_eq!(err.cause, Cause::TokenInvalid);
    assert_eq!(err.attempts.len(), 2);

    // A different certificate at the URL is reported even though iroh worked
    // for the earlier check; here iroh is absent.
    let mut t4 = target.clone();
    t4.iroh = None;
    t4.tls_sha256 = Some(NodeCert::generate(&[]).unwrap().fingerprint());
    let err = sel.select(&t4, &[]).await.unwrap_err();
    assert_eq!(err.cause, Cause::FingerprintMismatch);

    // Nothing answers, network present, no relays configured: offline.
    let mut t5 = target.clone();
    t5.iroh = None;
    t5.urls = vec![closed_port_url()];
    let err = sel.select(&t5, &[]).await.unwrap_err();
    assert_eq!(err.cause, Cause::NodeOffline);

    // No way configured at all.
    let mut t6 = target.clone();
    t6.iroh = None;
    t6.urls.clear();
    assert_eq!(
        sel.select(&t6, &[]).await.unwrap_err().cause,
        Cause::NotConfigured
    );

    client.close().await;
    server.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn home_network_addresses_race_and_the_paired_one_wins() {
    let device = DeviceId::new();
    let cert = NodeCert::generate(&[]).unwrap();
    let real = tls_node(
        Node {
            device,
            busy: false,
        },
        &cert,
    )
    .await;
    // takes the connection and never answers (a firewalled or dead address)
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    // another NurVoice node with its own certificate (a neighbour's PC)
    let stranger = tls_node(
        Node {
            device: DeviceId::new(),
            busy: false,
        },
        &NodeCert::generate(&[]).unwrap(),
    )
    .await;
    let found = nurvoice_net::discovery::Found {
        device,
        instance: "desk".into(),
        roles: Roles::COMPUTE,
        proto: 1,
        fingerprint_short: None,
        addrs: vec![silent.local_addr().unwrap(), stranger, real],
    };
    let mut sel = Selector::new(Client::default());
    sel.lan_timeout = Duration::from_secs(5);
    let target = NodeTarget {
        device,
        token: TOKEN.into(),
        urls: vec![],
        tls_sha256: Some(cert.fingerprint()),
        iroh: None,
    };
    let started = std::time::Instant::now();
    let ok = sel.select(&target, &[found]).await.unwrap();
    assert_eq!(ok.kind, PathKind::Lan);
    assert_eq!(ok.route.to_string(), format!("https://{real}"));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the silent address held the race up: {:?}",
        started.elapsed()
    );
    assert!(
        ok.attempts
            .iter()
            .any(|a| a.failure == Failure::PinMismatch),
        "{:?}",
        ok.attempts
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_node_is_reported_as_busy() {
    let device = DeviceId::new();
    let cert = NodeCert::generate(&[]).unwrap();
    let addr = tls_node(Node { device, busy: true }, &cert).await;
    let sel = Selector::new(Client::default());
    let target = NodeTarget {
        device,
        token: TOKEN.into(),
        urls: vec![format!("https://{addr}")],
        tls_sha256: Some(cert.fingerprint()),
        iroh: None,
    };
    let err = sel.select(&target, &[]).await.unwrap_err();
    assert_eq!(
        err.cause,
        Cause::NodeBusy {
            retry_after_s: Some(4)
        }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreachable_relay_is_named() {
    // A relay URL on a loopback port where nothing listens.
    let dead = RelayPolicy::parse_urls([closed_port_url().as_str()]).unwrap();
    let client = P2p::bind(P2pConfig {
        secret_key: SecretKey::generate(),
        relays: RelayPolicy::only(dead.clone()),
        bind: vec!["127.0.0.1:0".parse().unwrap()],
        direct: true,
        accept: false,
        linger: Duration::from_secs(10),
        connect_timeout: nurvoice_net::p2p::CONNECT_TIMEOUT,
    })
    .await
    .unwrap();
    assert!(client.relay_state().configured);
    assert!(!client.relay_state().connected);

    let mut sel = Selector::new(Client::new(Some(client.clone())));
    sel.iroh_timeout = Duration::from_secs(3);
    let remote = SecretKey::generate().public();
    let target = NodeTarget {
        device: DeviceId::new(),
        token: TOKEN.into(),
        urls: vec![],
        tls_sha256: None,
        iroh: Some(EndpointAddr::new(remote).with_relay_url(dead[0].clone())),
    };
    let err = sel.select(&target, &[]).await.unwrap_err();
    assert_eq!(err.cause, Cause::RelayUnreachable, "{:?}", err.attempts);
    client.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ticket_addr_lists_relays_for_pairing() {
    // A relay that never connects (closed loopback port); the ticket still names it.
    let relays = RelayPolicy::parse_urls([closed_port_url().as_str()]).unwrap();
    let p = P2p::bind(P2pConfig {
        secret_key: SecretKey::generate(),
        relays: RelayPolicy::only(relays.clone()),
        bind: vec!["127.0.0.1:0".parse().unwrap()],
        direct: true,
        accept: true,
        linger: Duration::from_secs(10),
        connect_timeout: nurvoice_net::p2p::CONNECT_TIMEOUT,
    })
    .await
    .unwrap();
    let t = p.ticket_addr();
    assert_eq!(&t.endpoint_id, p.id().as_bytes());
    assert_eq!(t.relays, vec![relays[0].to_string()]);
    p.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_only_endpoint_needs_a_relay() {
    let mut cfg = P2pConfig::new(SecretKey::generate());
    cfg.relays = RelayPolicy::disabled();
    cfg.direct = false;
    assert!(
        P2p::bind(cfg).await.is_err(),
        "no relay and no IP: no way at all"
    );
}

/// A TLS node whose answers take `delay`.
async fn slow_tls_node(node: Node, cert: &NodeCert, delay: Duration) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let acceptor = cert.acceptor().unwrap();
    let h = move |req: Request<Incoming>| {
        let node = node.clone();
        async move {
            tokio::time::sleep(delay).await;
            node.handle(req).await
        }
    };
    tokio::spawn(nurvoice_net::server::serve_tls(l, acceptor, h));
    addr
}

/// An iroh binder that counts its calls and hands out `p2p`.
fn counting_bind(p2p: P2p) -> (nurvoice_net::route::IrohBind, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let bind: nurvoice_net::route::IrohBind = Arc::new(move || {
        c.fetch_add(1, Ordering::SeqCst);
        let p = p2p.clone();
        Box::pin(async move { Ok(p) })
    });
    (bind, calls)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_url_that_answers_first_waits_briefly_for_the_home_network() {
    let device = DeviceId::new();
    let cert = NodeCert::generate(&[]).unwrap();
    let node = Node {
        device,
        busy: false,
    };
    // the home network answers 400 ms in, after the URL started (250 ms)
    // and answered
    let lan = slow_tls_node(node.clone(), &cert, Duration::from_millis(400)).await;
    let url = tls_node(node, &cert).await;
    let found = nurvoice_net::discovery::Found {
        device,
        instance: "desk".into(),
        roles: Roles::COMPUTE,
        proto: 1,
        fingerprint_short: None,
        addrs: vec![lan],
    };
    let target = NodeTarget {
        device,
        token: TOKEN.into(),
        urls: vec![format!("https://{url}")],
        tls_sha256: Some(cert.fingerprint()),
        iroh: None,
    };
    let ok = Selector::new(Client::default())
        .select(&target, &[found])
        .await
        .unwrap();
    assert_eq!(ok.kind, PathKind::Lan, "{:?}", ok.attempts);
    assert_eq!(ok.route.to_string(), format!("https://{lan}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn iroh_is_bound_only_when_the_direct_ways_take_too_long() {
    let device = DeviceId::new();
    let cert = NodeCert::generate(&[]).unwrap();
    let node = Node {
        device,
        busy: false,
    };
    let url = tls_node(node.clone(), &cert).await;
    let (server, client) = iroh_pair(true).await;
    let (s, h) = (server.clone(), node.handler());
    tokio::spawn(async move { s.serve(h).await });
    let target = NodeTarget {
        device,
        token: TOKEN.into(),
        urls: vec![format!("https://{url}")],
        tls_sha256: Some(cert.fingerprint()),
        iroh: Some(direct_addr(&server)),
    };

    // the URL answers: iroh is never bound
    let (bind, calls) = counting_bind(client.clone());
    let sel = Selector::new(Client::default()).with_iroh_bind(bind);
    let ok = sel.select(&target, &[]).await.unwrap();
    assert_eq!(ok.kind, PathKind::Url);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "iroh bound for nothing");

    // the URL takes the connection and never answers (a VPN address that
    // drops everything): iroh starts after IROH_DELAY, not after the URL's
    // timeout, and the selected client carries the endpoint bound on demand
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut t2 = target.clone();
    t2.urls = vec![format!("https://{}", silent.local_addr().unwrap())];
    let (bind, calls) = counting_bind(client.clone());
    let mut sel = Selector::new(Client::default()).with_iroh_bind(bind);
    sel.url_timeout = Duration::from_secs(10);
    let started = std::time::Instant::now();
    let ok = sel.select(&t2, &[]).await.unwrap();
    assert_eq!(ok.kind, PathKind::Iroh);
    let took = started.elapsed();
    assert!(
        took >= nurvoice_net::route::IROH_DELAY && took < Duration::from_secs(6),
        "{took:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(ok.client.p2p.is_some());
    let resp = ok
        .client
        .send(&ok.route, Request::get(HEALTH).body(empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // the URL fails at once (nothing listens): iroh does not wait
    let mut t3 = target.clone();
    t3.urls = vec![closed_port_url()];
    let (bind, _) = counting_bind(client.clone());
    let started = std::time::Instant::now();
    let ok = Selector::new(Client::default())
        .with_iroh_bind(bind)
        .select(&t3, &[])
        .await
        .unwrap();
    assert_eq!(ok.kind, PathKind::Iroh);
    assert!(
        started.elapsed() < nurvoice_net::route::IROH_DELAY,
        "{:?}",
        started.elapsed()
    );
    client.close().await;
    server.close().await;
}
