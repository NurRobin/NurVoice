//! Gateway control plane and hot reload, also in a build without worker.
mod common;

use axum::body::{Body, to_bytes};
use axum::http::Request;
use common::{Fake, FakeNode, ROUTER_TOKEN};
use nurvoice_net::keys::write_private;
use nurvoice_node::{Peer, TokenStore};
use nurvoice_proto::endpoints::PAIR_REDEEM;
use nurvoice_proto::pairing::PairingTicket;
use nurvoice_server::app::{Server, build};
use nurvoice_server::config::Config;
use serde_json::{Value, json};
use tower::ServiceExt;

fn config(dir: &tempfile::TempDir) -> Config {
    let mut cfg: Config = toml::from_str(
        r#"
        profile = "gateway"
        name = "gateway"
        [listen]
        https = "192.0.2.1:7473"
        [[tokens]]
        client = "owner"
        token = "static"
        admin = true
    "#,
    )
    .unwrap();
    cfg.data_dir = dir.path().to_owned();
    cfg
}

async fn post(
    s: &Server,
    path: &str,
    peer: Peer,
    token: Option<&str>,
    body: Value,
    status: u16,
) -> Value {
    let mut req = Request::post(path)
        .header("Content-Type", "application/json")
        .extension(peer);
    if let Some(t) = token {
        req = req.header("Authorization", format!("Bearer {t}"));
    }
    let response = s
        .app
        .clone()
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), status);
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn offer(s: &Server) -> String {
    let out = post(
        s,
        "/local/v1/pair",
        Peer::local(),
        None,
        json!({"name":"automation"}),
        200,
    )
    .await;
    assert_eq!(out["valid_for_secs"], 600);
    let t: PairingTicket = out["uri"].as_str().unwrap().parse().unwrap();
    assert_eq!(t.addrs, ["https://192.0.2.1:7473"]);
    assert!(t.tls_sha256.is_some() && t.token.is_empty() && t.bridge_key.is_none());
    t.pairing_code.unwrap()
}

#[tokio::test]
async fn only_the_socket_can_manage_pairings_and_clients_never_inherit_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(&dir);
    let s = build(&cfg, None).unwrap();
    for path in ["/local/v1/pair", "/local/v1/join"] {
        post(&s, path, Peer::network(), Some("static"), json!({}), 403).await;
        post(
            &s,
            path,
            Peer::tcp("127.0.0.1:1234".parse().unwrap()),
            None,
            json!({}),
            401,
        )
        .await;
    }
    let stale = offer(&s).await;
    let code = offer(&s).await;
    post(
        &s,
        PAIR_REDEEM,
        Peer::network(),
        None,
        json!({"code": stale}),
        403,
    )
    .await;
    let req = json!({"code": code, "attempt": "a".repeat(32)});
    let first = post(&s, PAIR_REDEEM, Peer::network(), None, req.clone(), 200).await;
    assert_eq!(first["own"], false);
    let old = first["token"].as_str().unwrap();
    post(
        &s,
        PAIR_REDEEM,
        Peer::network(),
        None,
        json!({"code":code,"attempt":"b".repeat(32)}),
        403,
    )
    .await;
    let second = post(&s, PAIR_REDEEM, Peer::network(), None, req, 200).await;
    let token = second["token"].as_str().unwrap();
    assert!(s.tokens.authenticate(old).is_none());
    let client = s.tokens.authenticate(token).unwrap();
    assert!(!client.own && client.device.is_none() && !client.may_register_push());
    let next = offer(&s).await;
    assert!(s.tokens.authenticate(token).is_some());
    let new = post(
        &s,
        PAIR_REDEEM,
        Peer::network(),
        None,
        json!({"code": next}),
        200,
    )
    .await;
    post(
        &s,
        PAIR_REDEEM,
        Peer::network(),
        None,
        json!({"code": next}),
        403,
    )
    .await;
    let new = new["token"].as_str().unwrap();
    assert!(s.tokens.authenticate(token).is_none());
    assert_ne!(s.tokens.authenticate(new).unwrap().id, client.id);
    let file = dir.path().join("clients.toml");
    let contents = std::fs::read_to_string(&file).unwrap();
    assert!(!contents.contains(new) && !contents.contains(&next));
    write_private(&file, b"invalid").unwrap();
    assert!(s.tokens.authenticate(new).is_none());
    assert!(s.tokens.authenticate("static").unwrap().own);
    cfg.local_without_token = false;
    // Without owner access this gateway cannot bootstrap through join.
    cfg.router.nodes.push(
        toml::from_str(
            r#"
        name = "desk"
        device = "00000000-0000-4000-8000-000000000002"
        urls = ["http://127.0.0.1:7473"]
        token = "test"
    "#,
        )
        .unwrap(),
    );
    post(
        &build(&cfg, None).unwrap(),
        "/local/v1/pair",
        Peer::local(),
        None,
        json!({}),
        401,
    )
    .await;
}

#[tokio::test]
async fn joined_nodes_reload_beside_static_nodes_and_disappear_on_removal_or_damage() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(&dir);
    let fixed = FakeNode::start(Fake::new("fixed"), 1).await;
    let other = FakeNode::start(Fake::new("other"), 2).await;
    let node = |n: &FakeNode| {
        format!(
            "name = {:?}\ndevice = \"{}\"\nurls = [\"http://{}\"]\ntoken = \"{}\"",
            n.engine.name, n.device, n.addr, ROUTER_TOKEN
        )
    };
    cfg.router
        .nodes
        .push(toml::from_str(&node(&fixed)).unwrap());
    let router = build(&cfg, None).unwrap().router.unwrap();
    assert_eq!(router.hosts().await.len(), 1);
    let path = dir.path().join("joined.toml");
    let plain = format!("[[nodes]]\n{}", node(&other));
    write_private(&path, plain.as_bytes()).unwrap();
    let hosts = router.hosts().await;
    assert_eq!(hosts.len(), 1, "HTTP is only for static nodes");
    assert_eq!(hosts[0].health.as_ref().unwrap().device, Some(fixed.device));
    let tls = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}", tls.local_addr().unwrap());
    let cert = nurvoice_net::tls::NodeCert::generate(&[]).unwrap();
    let pin = nurvoice_proto::pairing::fingerprint_hex(&cert.fingerprint());
    let task = tokio::spawn(nurvoice_net::server::serve_tls(
        tls,
        cert.acceptor().unwrap(),
        other.node.net_handler(),
    ));
    let data = plain.replace("urls = [", &format!("urls = [\"{url}\", "));
    write_private(&path, data.as_bytes()).unwrap();
    assert_eq!(router.hosts().await.len(), 1, "HTTPS needs a pin");
    let data = format!("{data}\npin = \"{pin}\"");
    write_private(&path, data.as_bytes()).unwrap();
    let hosts = router.hosts().await;
    assert_eq!(hosts.len(), 2);
    assert_eq!(hosts[1].health.as_ref().unwrap().device, Some(other.device));
    task.abort();
    write_private(&path, format!("{plain}\npin = \"{pin}\"").as_bytes()).unwrap();
    assert_eq!(router.hosts().await.len(), 1, "a pin does not secure HTTP");
    write_private(&path, b"broken").unwrap();
    assert_eq!(router.hosts().await.len(), 1);
    write_private(&path, data.as_bytes()).unwrap();
    assert_eq!(router.hosts().await.len(), 2);
    std::fs::remove_file(path).unwrap();
    assert_eq!(router.hosts().await.len(), 1);
}

#[tokio::test]
async fn a_client_ticket_needs_a_usable_client_route() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(&dir);
    cfg.listen.https = None;
    for urls in [
        vec![],
        vec!["https://192.0.2.1:7473".into()],
        vec!["bad".into()],
        vec!["http://127.0.0.1:0".into()],
        vec!["http://127.0.0.1:99999".into()],
        vec!["http://127.0.0.1:hello".into()],
        vec!["http://[::1]:0".into()],
    ] {
        cfg.listen.public_urls = urls;
        let error = post(
            &build(&cfg, None).unwrap(),
            "/local/v1/pair",
            Peer::local(),
            None,
            json!({"name":"test"}),
            400,
        )
        .await;
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains("public_urls")
        );
    }
}
