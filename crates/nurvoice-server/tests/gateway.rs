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

async fn local_request(
    s: &Server,
    method: &str,
    path: &str,
    token: Option<&str>,
    expected: u16,
) -> Value {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        request = request
            .extension(Peer::network())
            .header("Authorization", format!("Bearer {token}"));
    } else {
        request = request.extension(Peer::local());
    }
    let response = s
        .app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), expected);
    serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap()
}

#[tokio::test]
async fn gateway_owner_can_remove_a_device_without_a_cache() {
    use nurvoice_proto::devices::RedeemProof;
    use nurvoice_proto::grant::SigningKey;
    use nurvoice_proto::sync::DeviceId;
    let dir = tempfile::tempdir().unwrap();
    let id = DeviceId::new();
    let mut cfg = config(&dir);
    cfg.tokens[0].device = Some(id.to_string());
    let s = build(&cfg, None).unwrap();
    let code = device_code(&s).await;
    let proof = RedeemProof::sign(&SigningKey::from_bytes(&[4; 32]), id, s.device, &code);
    let answer = post(
        &s,
        PAIR_REDEEM,
        Peer::network(),
        None,
        json!({"code":code,"proof":proof}),
        200,
    )
    .await;
    let token = answer["token"].as_str().unwrap();
    let path = format!("/local/v1/devices/{id}");
    local_request(&s, "GET", "/local/v1/devices", Some(token), 403).await;
    let devices = local_request(&s, "GET", "/local/v1/devices", None, 200).await;
    assert_eq!(devices["devices"].as_array().unwrap().len(), 2);
    let refreshed: nurvoice_proto::swarm::Devices =
        serde_json::from_value(local_request(&s, "POST", "/local/v1/devices/refresh", None, 200).await).unwrap();
    assert!(refreshed.devices[0].local && refreshed.devices[0].kind.as_deref() == Some("server"));
    let phone = refreshed.devices.iter().find(|r| r.id == id.to_string()).unwrap();
    assert!(phone.reachable == Some(true) && phone.last_seen_ms.is_some());
    assert!(phone.receive.is_none() && phone.share_new.is_none() && !phone.editable);
    let rules = format!("{path}/rules");
    let patch = |body: &'static str, token: Option<&'static str>, status: u16| {
        let (app, rules) = (s.app.clone(), rules.clone());
        async move {
            let mut request = Request::patch(rules).extension(if token.is_some() { Peer::network() } else { Peer::local() });
            if let Some(t) = token {
                request = request.header("Authorization", format!("Bearer {t}"));
            }
            let response = app.oneshot(request.body(Body::from(body)).unwrap()).await.unwrap();
            assert_eq!(response.status(), status, "{body}");
        }
    };
    // an older app has no rules
    patch(r#"{"receive":false}"#, None, 503).await;
    let key = SigningKey::from_bytes(&[4; 32]);
    let exchange = |list: &nurvoice_proto::devices::DeviceList| {
        post(&s, "/v1/devices", Peer::network(), Some(token), serde_json::to_value(list.message(id)).unwrap(), 200)
    };
    let known = |answer: Value| {
        let m: nurvoice_proto::devices::DevicesMessage = serde_json::from_value(answer).unwrap();
        nurvoice_proto::devices::DeviceList::from_records(m.records)
    };
    let mut list = known(exchange(&Default::default()).await);
    list.init_rules(id, &key, true, true).unwrap();
    exchange(&list).await;
    patch(r#"{"receive":false}"#, Some("static"), 403).await;
    patch(r#"{"receive":false}"#, None, 200).await;
    patch(r#"{"receive":true}"#, None, 403).await;
    patch(r#"{"share_new":false,"receive":true}"#, None, 403).await;
    let row = |v: Value| v["devices"].as_array().unwrap().iter().find(|d| d["id"] == id.to_string()).unwrap().clone();
    let phone = row(local_request(&s, "GET", "/local/v1/devices", None, 200).await);
    assert_eq!((&phone["share_new"], &phone["receive"], &phone["editable"]), (&json!(true), &json!(false), &json!(true)));
    // the device hears of it and is the only one who can take it back
    let mut list = known(exchange(&Default::default()).await);
    assert_eq!(list.live(&id).unwrap().receives(), Some(false));
    list.set_rules(id, &key, id, nurvoice_proto::swarm::RulesPatch { share_new: None, receive: Some(true) }).unwrap();
    exchange(&list).await;
    assert_eq!(row(local_request(&s, "GET", "/local/v1/devices", None, 200).await)["receive"], json!(true));
    patch("{}", None, 400).await;
    patch(r#"{"tasks":[]}"#, None, 400).await;
    assert!(!devices.to_string().contains("ticket"));
    local_request(&s, "DELETE", &path, Some("static"), 403).await;
    local_request(
        &s,
        "DELETE",
        &format!("/local/v1/devices/{}", s.device),
        None,
        400,
    )
    .await;
    assert!(s.tokens.authenticate(token).is_some());
    local_request(&s, "DELETE", &path, None, 200).await;
    assert!(s.tokens.authenticate(token).is_none());
    let digest = nurvoice_proto::sync::BlobHash::of(b"static");
    assert!(s.tokens.authenticate("static").is_none());
    assert!(
        s.tokens
            .find_by_token_hash(&mut |h| h == &digest.0)
            .is_none()
    );
    drop(s);
    assert!(
        build(&cfg, None)
            .unwrap()
            .tokens
            .authenticate(token)
            .is_none()
    );
}

async fn pair_device(s: &Server, id: nurvoice_proto::sync::DeviceId, seed: u8) -> String {
    let code = device_code(s).await;
    let key = nurvoice_proto::grant::SigningKey::from_bytes(&[seed; 32]);
    let proof = nurvoice_proto::devices::RedeemProof::sign(&key, id, s.device, &code);
    post(
        s,
        PAIR_REDEEM,
        Peer::network(),
        None,
        json!({"code":code,"proof":proof}),
        200,
    )
    .await["token"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn removal_also_revokes_explicitly_bound_client_tokens() {
    use nurvoice_proto::sync::DeviceId;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(&dir);
    let id = DeviceId::new();
    cfg.tokens[0].device = Some(id.to_string());
    cfg.tokens[0].admin = false;
    cfg.tokens[0].own = false;
    cfg.tokens
        .push(toml::from_str("client = 'unbound'\ntoken = 'unbound'\nown = false").unwrap());
    let s = build(&cfg, None).unwrap();
    pair_device(&s, id, 11).await;
    local_request(&s, "DELETE", &format!("/local/v1/devices/{id}"), None, 200).await;
    assert!(s.tokens.authenticate("unbound").is_some());
    assert!(
        s.tokens.authenticate("static").is_none(),
        "Explizit gebundener Altzugang weiterhin gültig"
    );
}

/// `[[nodes]]` of joined.toml for `node` behind TLS; the task serves it.
async fn joined(node: &FakeNode) -> (String, tokio::task::JoinHandle<std::io::Result<()>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap());
    let cert = nurvoice_net::tls::NodeCert::generate(&[]).unwrap();
    let pin = nurvoice_proto::pairing::fingerprint_hex(&cert.fingerprint());
    let task = tokio::spawn(nurvoice_net::server::serve_tls(listener, cert.acceptor().unwrap(), node.node.net_handler()));
    let data = format!(
        "[[nodes]]\nname = '{}'\ndevice = '{}'\nurls = ['{url}']\ntoken = '{ROUTER_TOKEN}'\npin = '{pin}'",
        node.engine.name, node.device
    );
    (data, task)
}

/// A machine that runs the gateway's jobs as a client may be anybody's, also
/// when its ticket names the id of a listed device: nothing shows that it has
/// that device's key. It gets what is shared, and audio kept on the phone
/// only once the configuration calls it the user's own.
#[tokio::test]
async fn a_machine_with_the_id_of_a_listed_device_gets_no_kept_audio() {
    let desk = FakeNode::start(Fake::new("desk"), 23).await;
    let (joined, task) = joined(&desk).await;
    for how in ["joined", "configured", "own"] {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(&dir);
        if how == "joined" {
            write_private(&dir.path().join("joined.toml"), joined.as_bytes()).unwrap();
        } else {
            cfg.router.nodes.push(
                toml::from_str(&format!(
                    "name = 'desk'\ndevice = '{}'\nurls = ['http://{}']\ntoken = '{ROUTER_TOKEN}'\nown = {}",
                    desk.device, desk.addr, how == "own"
                ))
                .unwrap(),
            );
        }
        let s = build(&cfg, None).unwrap();
        // the listed device is another machine: its key is not the node's
        pair_device(&s, desk.device, 23).await;
        let upload = |kept: bool| {
            let fields: &[_] = if kept { &[("no_external", "true")] } else { &[] };
            let (ct, body) = common::multipart(fields, format!("{how} {kept}").as_bytes());
            let mut req = common::request("POST", "/v1/audio/transcriptions", Some("static"))
                .extension(Peer::network())
                .header("content-type", ct);
            if kept {
                req = req.header("NurVoice-Wants", "no-external");
            }
            s.app.clone().oneshot(req.body(Body::from(body)).unwrap())
        };
        let own = how == "own";
        assert_eq!(upload(false).await.unwrap().status(), 200, "{how}");
        assert_eq!(upload(true).await.unwrap().status(), if own { 200 } else { 503 }, "{how}");
        assert_eq!(desk.engine.started().contains(&format!("{how} true")), own, "{how}");
        let health = local_request(&s, "GET", "/health", Some("static"), 200).await;
        assert_eq!(health["no_external"], json!(own), "{how}");
    }
    task.abort();
}

#[tokio::test]
async fn removed_joined_and_static_targets_get_no_new_audio() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(&dir);
    let dest = FakeNode::start(Fake::new("desk"), 23).await;
    let (data, task) = joined(&dest).await;
    write_private(&dir.path().join("joined.toml"), data.as_bytes()).unwrap();
    let fixed = FakeNode::start(Fake::new("fixed"), 24).await;
    cfg.router.nodes.push(
        toml::from_str(&format!(
            "name = 'fixed'\ndevice = '{}'\nurls = ['http://{}']\ntoken = '{}'",
            fixed.device, fixed.addr, ROUTER_TOKEN
        ))
        .unwrap(),
    );
    let s = build(&cfg, None).unwrap();
    assert_eq!(s.router.as_ref().unwrap().hosts().await.len(), 2);
    pair_device(&s, fixed.device, 24).await;
    local_request(
        &s,
        "DELETE",
        &format!("/local/v1/devices/{}", fixed.device),
        None,
        200,
    )
    .await;
    let token = pair_device(&s, dest.device, 23).await;
    local_request(
        &s,
        "DELETE",
        &format!("/local/v1/devices/{}", dest.device),
        None,
        200,
    )
    .await;
    assert!(s.tokens.authenticate(&token).is_none());
    assert!(s.router.as_ref().unwrap().hosts().await.is_empty());
    let (ct, body) = common::multipart(&[], b"synthetic");
    let req = common::request("POST", "/v1/audio/transcriptions", Some("static"))
        .extension(Peer::network())
        .header("content-type", ct)
        .body(Body::from(body))
        .unwrap();
    let res = s.app.oneshot(req).await.unwrap();
    task.abort();
    assert!(!res.status().is_success());
    assert!(fixed.engine.started().is_empty());
    assert!(
        dest.engine.started().is_empty(),
        "Entfernter Rechner bearbeitet neuen Auftrag: {}",
        res.status()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn existing_devices_file_is_private_and_an_aborted_write_is_ignored() {
    use nurvoice_proto::sync::DeviceId;
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&dir);
    let path = dir.path().join("devices.json");
    let s = build(&cfg, None).unwrap();
    let tok = pair_device(&s, DeviceId::new(), 34).await;
    drop(s);
    let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(), 0o600);
    std::fs::write(dir.path().join("devices.json.tmp"), b"half").unwrap();
    let s = build(&cfg, None).unwrap();
    assert!(s.tokens.authenticate(&tok).is_some());
    pair_device(&s, DeviceId::new(), 35).await;
    assert_eq!(mode(), 0o600);
    drop(s);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert!(build(&cfg, None).is_err());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let _server = build(&cfg, None).unwrap();
    assert_eq!(mode(), 0o600);
}

#[tokio::test]
async fn only_one_writer_per_data_directory_even_with_cloned_handlers() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&dir);
    let first = build(&cfg, None).unwrap();
    let id = nurvoice_proto::sync::DeviceId::new();
    let token = pair_device(&first, id, 11).await;
    assert!(
        build(&cfg, None)
            .err()
            .unwrap()
            .to_string()
            .contains("already using")
    );
    local_request(
        &first,
        "DELETE",
        &format!("/local/v1/devices/{id}"),
        None,
        200,
    )
    .await;
    let handler = first.app.clone();
    drop(first);
    assert!(build(&cfg, None).is_err());
    drop(handler);
    assert!(dir.path().join("server.lock").is_file());
    assert!(
        build(&cfg, None)
            .unwrap()
            .tokens
            .authenticate(&token)
            .is_none()
    );
}

#[tokio::test]
async fn long_server_name_is_shortened_only_for_the_device_list() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(&dir);
    cfg.name = Some(format!("a{}", "ä".repeat(51)));
    let s = build(&cfg, None).unwrap();
    assert_eq!(s.name, cfg.name.unwrap());
    let list = local_request(&s, "GET", "/local/v1/devices", None, 200).await;
    assert_eq!(list["devices"][0]["name"], format!("a{}", "ä".repeat(49)));
}

#[tokio::test]
async fn removal_is_not_acknowledged_until_the_tombstone_is_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&dir);
    let s = build(&cfg, None).unwrap();
    let id = nurvoice_proto::sync::DeviceId::new();
    let token = pair_device(&s, id, 11).await;
    let path = format!("/local/v1/devices/{id}");
    let tmp = dir.path().join("devices.json.tmp");
    std::fs::create_dir(&tmp).unwrap();
    for _ in 0..3 {
        local_request(&s, "DELETE", &path, None, 500).await;
        assert!(s.tokens.authenticate(&token).is_some());
        let rows = local_request(&s, "GET", "/local/v1/devices", None, 200).await;
        assert!(
            rows["devices"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["id"] == id.to_string())
        );
    }
    std::fs::remove_dir(tmp).unwrap();
    local_request(&s, "DELETE", &path, None, 200).await;
    drop(s);
    assert!(
        build(&cfg, None)
            .unwrap()
            .tokens
            .authenticate(&token)
            .is_none()
    );
}

#[tokio::test]
async fn removing_a_worker_interrupts_the_pending_result_poll() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(&dir);
    let (engine, _gate) = Fake::gated("desk");
    let fixed = FakeNode::start(engine, 25).await;
    cfg.router.nodes.push(
        toml::from_str(&format!(
            "name = 'fixed'\ndevice = '{}'\nurls = ['http://{}']\ntoken = '{}'",
            fixed.device, fixed.addr, ROUTER_TOKEN
        ))
        .unwrap(),
    );
    let s = build(&cfg, None).unwrap();
    pair_device(&s, fixed.device, 25).await;
    let (ct, body) = common::multipart(&[], b"synthetic");
    let req = common::request("POST", "/v1/audio/transcriptions", Some("static"))
        .extension(Peer::network())
        .header("content-type", ct)
        .body(Body::from(body))
        .unwrap();
    let response = tokio::spawn(s.app.clone().oneshot(req));
    tokio::time::timeout(Duration::from_secs(5), async {
        while fixed.engine.started().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    local_request(
        &s,
        "DELETE",
        &format!("/local/v1/devices/{}", fixed.device),
        None,
        200,
    )
    .await;
    let res = tokio::time::timeout(Duration::from_secs(5), response)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!res.status().is_success());
}

#[tokio::test]
async fn only_the_owner_can_prepare_a_fresh_identity_for_repairing() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(&dir);
    cfg.device = Some(nurvoice_proto::sync::DeviceId::new().to_string());
    let server = build(&cfg, None).unwrap();
    let old = server.device;
    let key = std::fs::read(dir.path().join("iroh.key")).unwrap();
    let token = pair_device(&server, nurvoice_proto::sync::DeviceId::new(), 8).await;
    let renew = "/local/v1/devices/renew";
    post(
        &server,
        renew,
        Peer::network(),
        Some(&token),
        json!({"confirm":true}),
        403,
    )
    .await;
    post(&server, renew, Peer::local(), None, json!({}), 400).await;
    assert!(!dir.path().join("pending-identity").exists());
    post(
        &server,
        renew,
        Peer::local(),
        None,
        json!({"confirm":true}),
        200,
    )
    .await;
    drop(server);
    // cut off between the list and the id file: the next start finishes
    // the same request
    let interrupted = dir
        .path()
        .join(format!("renewed-{}.tmp", cfg.device.as_ref().unwrap()));
    std::fs::create_dir(&interrupted).unwrap();
    assert!(build(&cfg, None).is_err());
    std::fs::remove_dir(interrupted).unwrap();
    let fresh = build(&cfg, None).unwrap();
    assert_ne!(old, fresh.device);
    assert_ne!(key, std::fs::read(dir.path().join("iroh.key")).unwrap());
    assert!(fresh.tokens.authenticate(&token).is_none());
    assert!(fresh.tokens.authenticate("static").is_some());
    let new = fresh.device;
    let code = device_code(&fresh).await;
    let proof = nurvoice_proto::devices::RedeemProof::sign(
        &nurvoice_proto::grant::SigningKey::from_bytes(&[8; 32]),
        nurvoice_proto::sync::DeviceId::new(),
        new,
        &code,
    );
    let rejected = post(
        &fresh,
        PAIR_REDEEM,
        Peer::network(),
        None,
        json!({"code":code,"proof":proof}),
        403,
    )
    .await;
    assert!(rejected.get("token").is_none());
    let new_token = pair_device(&fresh, nurvoice_proto::sync::DeviceId::new(), 9).await;
    drop(fresh);
    let again = build(&cfg, None).unwrap();
    assert_eq!(again.device, new);
    assert!(again.tokens.authenticate(&new_token).is_some());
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

async fn device_code(s: &Server) -> String {
    let answer = post(
        s,
        "/local/v1/pair",
        Peer::local(),
        None,
        json!({"name":"phone", "own":true}),
        200,
    )
    .await;
    answer["uri"]
        .as_str()
        .unwrap()
        .parse::<PairingTicket>()
        .unwrap()
        .pairing_code
        .unwrap()
}

#[tokio::test]
async fn only_proven_devices_join_and_a_removal_survives_restart_and_replay() {
    use nurvoice_proto::devices::{DeviceList, DeviceRole, DevicesMessage, NewDevice, RedeemProof};
    use nurvoice_proto::endpoints::DEVICES;
    use nurvoice_proto::grant::SigningKey;
    use nurvoice_proto::sync::DeviceId;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&dir);
    let s = build(&cfg, None).unwrap();
    let id = DeviceId::new();
    let key = SigningKey::from_bytes(&[7; 32]);
    let mut list = DeviceList::new();
    list.announce_self(
        NewDevice {
            id,
            key: key.verifying_key().to_bytes(),
            name: "phone".into(),
            role: DeviceRole::Full,
            ticket: String::new(),
        },
        &key,
        10,
    )
    .unwrap();
    let code = device_code(&s).await;
    let proof = RedeemProof::sign(&key, id, s.device, &code);
    let request = json!({"code":code,"attempt":"a".repeat(32),"proof":proof});
    post(
        &s,
        PAIR_REDEEM,
        Peer::network(),
        None,
        json!({"code":code}),
        403,
    )
    .await;
    post(
        &s,
        PAIR_REDEEM,
        Peer::network(),
        None,
        json!({"code":code, "proof": RedeemProof::sign(&key, id, DeviceId::new(), &code)}),
        403,
    )
    .await;
    let foreign_code = offer(&s).await;
    let foreign = post(
        &s,
        PAIR_REDEEM,
        Peer::network(),
        None,
        json!({"code":foreign_code,"proof":RedeemProof::sign(&key, id, s.device, &foreign_code)}),
        200,
    )
    .await;
    assert_eq!(foreign["own"], false);
    assert!(foreign.get("issuer").is_none());
    for t in [foreign["token"].as_str().unwrap(), "static"] {
        post(
            &s,
            DEVICES,
            Peer::network(),
            Some(t),
            json!(list.message(id)),
            403,
        )
        .await;
    }
    let first = post(&s, PAIR_REDEEM, Peer::network(), None, request.clone(), 200).await;
    let answer = post(&s, PAIR_REDEEM, Peer::network(), None, request.clone(), 200).await;
    assert!(
        s.tokens
            .authenticate(first["token"].as_str().unwrap())
            .is_none()
    );
    let token = answer["token"].as_str().unwrap();
    let issuer: nurvoice_proto::devices::IssuerProof =
        serde_json::from_value(answer["issuer"].clone()).unwrap();
    assert!(issuer.verify(s.device, &proof));
    assert!(!issuer.verify(s.device, &RedeemProof::sign(&key, id, s.device, "other")));
    let state = std::fs::read_to_string(dir.path().join("devices.json")).unwrap();
    assert!(!state.contains(token) && !state.contains(&code));
    drop(s);
    let s = build(&cfg, None).unwrap();
    let client = s.tokens.authenticate(token).unwrap();
    assert!(client.own && client.device == Some(id));
    let response: DevicesMessage = serde_json::from_value(
        post(
            &s,
            DEVICES,
            Peer::network(),
            Some(token),
            json!(list.message(id)),
            200,
        )
        .await,
    )
    .unwrap();
    let mut list = DeviceList::from_records(response.records);
    list.remove(id, &key, id, 100).unwrap();
    post(
        &s,
        DEVICES,
        Peer::network(),
        Some(token),
        json!(list.message(id)),
        200,
    )
    .await;
    assert!(s.tokens.authenticate(token).is_none());
    drop(s);
    let s = build(&cfg, None).unwrap();
    assert!(s.tokens.authenticate(token).is_none());
    post(&s, PAIR_REDEEM, Peer::network(), None, request, 403).await;
    let code = device_code(&s).await;
    post(
        &s,
        PAIR_REDEEM,
        Peer::network(),
        None,
        json!({"code":code,"proof":RedeemProof::sign(&key, id, s.device, &code)}),
        403,
    )
    .await;
    drop(s);
    write_private(&dir.path().join("devices.json"), b"invalid").unwrap();
    assert!(build(&cfg, None).is_err());
}

#[cfg(feature = "worker")]
#[tokio::test]
async fn profiles_report_actual_tasks_and_only_routers_can_join() {
    use nurvoice_proto::devices::RedeemProof;
    use nurvoice_proto::grant::SigningKey;
    use nurvoice_proto::sync::DeviceId;
    for (profile, storage, tasks) in [
        ("gpu", "", vec!["compute"]),
        ("home", "", vec!["router", "compute", "cache"]),
        (
            "home",
            "storage = 'collection'",
            vec!["router", "compute", "collection"],
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg: Config = toml::from_str(&format!(
            "profile = '{profile}'\nname = 'server'\n{storage}\n\
             [listen]\nhttps = '127.0.0.1:7473'\npublic_urls = ['https://127.0.0.1:7473']\n\
             [worker]\nmodel = 'stub.bin'\nasr = 'stub'"
        ))
        .unwrap();
        cfg.data_dir = dir.path().to_owned();
        cfg.tokens
            .push(toml::from_str("client = 'admin'\ntoken = 'static'\nadmin = true").unwrap());
        let s = build(&cfg, None).unwrap();
        let code = device_code(&s).await;
        let proof = RedeemProof::sign(
            &SigningKey::from_bytes(&[5; 32]),
            DeviceId::new(),
            s.device,
            &code,
        );
        let answer = post(
            &s,
            PAIR_REDEEM,
            Peer::network(),
            None,
            json!({"code":code,"proof":proof}),
            200,
        )
        .await;
        let desc = &answer["issuer"]["record"]["profile"];
        assert_eq!(desc["profile"], profile);
        assert_eq!(desc["tasks"], json!(tasks));
        assert_eq!(s.cache.is_some(), tasks.contains(&"cache"));
        post(
            &s,
            "/local/v1/join",
            Peer::local(),
            None,
            json!({"ticket":"invalid"}),
            if tasks.contains(&"router") { 400 } else { 403 },
        )
        .await;
        if let Some(cache) = &s.cache {
            assert_eq!(cache.status().devices[0].device, proof.device);
            let path = format!("/v1/swarm/{}", proof.device);
            let token = answer["token"].as_str().unwrap();
            local_request(&s, "DELETE", &path, Some(token), 403).await;
            local_request(&s, "DELETE", &path, Some("static"), 403).await;
            assert!(s.tokens.authenticate(token).is_some());
            local_request(&s, "DELETE", &path, None, 200).await;
            assert!(cache.status().devices.is_empty());
            assert!(s.tokens.authenticate(token).is_none());
            drop(s);
            assert!(
                build(&cfg, None)
                    .unwrap()
                    .tokens
                    .authenticate(token)
                    .is_none()
            );
        }
    }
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
    drop(s);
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

#[tokio::test]
async fn a_fallback_is_a_route_even_with_no_configured_or_joined_nodes() {
    use nurvoice_server::router::FALLBACK_HEADER;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg: Config =
        toml::from_str("roles = ['router']\n[router]\nallow_fallback = true").unwrap();
    cfg.data_dir = dir.path().to_owned();
    assert!(cfg.router.nodes.is_empty() && cfg.listen.unix_path().is_none());
    cfg.check().unwrap();
    let s = build(&cfg, None).unwrap();
    let own = FakeNode::start(Fake::new("own"), 12).await;
    let (ct, body) = common::multipart(&[("response_format", "text")], b"file");
    let req = Request::post("/v1/audio/transcriptions")
        .extension(Peer::local())
        .header("content-type", ct)
        .header(FALLBACK_HEADER, format!("http://{}", own.addr))
        .body(Body::from(body))
        .unwrap();
    let res = s.app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(
        to_bytes(res.into_body(), 65536).await.unwrap(),
        "own: file\n"
    );
}

#[cfg(feature = "worker")]
#[tokio::test]
async fn a_local_router_enforces_limits_and_cannot_acquire_a_remote_route() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg: Config = toml::from_str(
        r#"
        roles = ["worker", "router"]
        [listen]
        unix = true
        [worker]
        asr = "unused"
        model = "unused"
        [[router.nodes]]
        name = "here"
        local = true
        [[tokens]]
        client = "limited"
        token = "test"
        max_upload_mb = 1
    "#,
    )
    .unwrap();
    cfg.data_dir = dir.path().to_owned();
    cfg.check().unwrap();
    let s = build(&cfg, None).unwrap();
    let err = post(
        &s,
        "/local/v1/join",
        Peer::local(),
        None,
        json!({"ticket":"not redeemed"}),
        403,
    )
    .await;
    assert!(
        err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("client limits")
    );
    let path = dir.path().join("joined.toml");
    assert!(!path.exists());
    let other = format!(
        "name = 'pc'\ndevice = '00000000-0000-4000-8000-000000000001'\n\
                         urls = ['https://127.0.0.1:7473']\ntoken = 'test'\npin = '{}'",
        "33".repeat(32)
    );
    cfg.router.nodes.push(toml::from_str(&other).unwrap());
    assert!(
        cfg.check()
            .unwrap_err()
            .to_string()
            .contains("client limits")
    );
    cfg.router.nodes.pop();
    cfg.router.allow_fallback = Some(true);
    assert!(
        cfg.check()
            .unwrap_err()
            .to_string()
            .contains("client limits")
    );
    cfg.router.allow_fallback = None;
    write_private(&path, format!("[[nodes]]\n{other}").as_bytes()).unwrap();
    assert!(
        cfg.check()
            .unwrap_err()
            .to_string()
            .contains("client limits")
    );
    assert_eq!(
        s.router.as_ref().unwrap().hosts().await.len(),
        1,
        "no hot reload of remote targets"
    );

    let (ct, body) = common::multipart(&[], &vec![0; (1 << 20) + 1]);
    let req = common::request("POST", "/v1/audio/transcriptions", Some("test"))
        .extension(Peer::network())
        .header("content-type", ct)
        .body(Body::from(body))
        .unwrap();
    let res = s.app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), 413);
}

/// Waits until the node behind the router has no job left to do.
async fn worker_stops(node: &FakeNode) {
    let stopped = async {
        loop {
            let req = Request::get("/v1/jobs").extension(Peer::local());
            let req = req.body(Body::empty()).unwrap();
            let res = node.node.router().oneshot(req).await.unwrap();
            let bytes = to_bytes(res.into_body(), 65536).await.unwrap();
            let jobs: Value = serde_json::from_slice(&bytes).unwrap();
            if jobs
                .as_array()
                .unwrap()
                .iter()
                .all(|j| j["state"] == "cancelled")
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), stopped)
        .await
        .expect("the worker still has the job of a removed device");
}

#[tokio::test]
async fn an_async_job_ends_with_the_removal_though_nobody_waits_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(&dir);
    let (engine, _gate) = Fake::gated("desk");
    let desk = FakeNode::start(engine, 28).await;
    cfg.router.nodes.push(
        toml::from_str(&format!(
            "name = 'desk'\ndevice = '{}'\nurls = ['http://{}']\ntoken = '{}'",
            desk.device, desk.addr, ROUTER_TOKEN
        ))
        .unwrap(),
    );
    let s = build(&cfg, None).unwrap();
    let sender = nurvoice_proto::sync::DeviceId::new();
    let token = pair_device(&s, sender, 29).await;
    let (ct, body) = common::multipart(&[("async", "true")], b"synthetic");
    let req = common::request("POST", "/v1/audio/transcriptions", Some(&token))
        .extension(Peer::network())
        .header("content-type", ct)
        .body(Body::from(body))
        .unwrap();
    let res = s.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), 202);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while desk.engine.started().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let path = format!("/local/v1/devices/{sender}");
    local_request(&s, "DELETE", &path, None, 200).await;
    worker_stops(&desk).await;
    let jobs = local_request(&s, "GET", "/v1/jobs", None, 200).await;
    assert_eq!(jobs[0]["state"], "cancelled");
}

/// Another member removes the server itself.
async fn remove_server(s: &Server, member: nurvoice_proto::sync::DeviceId, seed: u8, token: &str) {
    use nurvoice_proto::devices::{DeviceList, DeviceRole, DevicesMessage, NewDevice};
    use nurvoice_proto::endpoints::DEVICES;
    let key = nurvoice_proto::grant::SigningKey::from_bytes(&[seed; 32]);
    let me = NewDevice {
        id: member,
        key: key.verifying_key().to_bytes(),
        name: "phone".into(),
        role: DeviceRole::Full,
        ticket: String::new(),
    };
    let mut list = DeviceList::new();
    list.announce_self(me, &key, nurvoice_sync::now_ms())
        .unwrap();
    let mine = json!(list.message(member));
    let answer = post(s, DEVICES, Peer::network(), Some(token), mine, 200).await;
    let answer: DevicesMessage = serde_json::from_value(answer).unwrap();
    let mut list = DeviceList::from_records(answer.records);
    list.remove(s.device, &key, member, nurvoice_sync::now_ms())
        .unwrap();
    let mine = json!(list.message(member));
    post(s, DEVICES, Peer::network(), Some(token), mine, 200).await;
}

#[tokio::test]
async fn a_removed_server_pairs_no_own_device_but_keeps_its_clients() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&dir);
    let s = build(&cfg, None).unwrap();
    let phone = nurvoice_proto::sync::DeviceId::new();
    let token = pair_device(&s, phone, 31).await;
    let before = device_code(&s).await;
    remove_server(&s, phone, 31, &token).await;
    assert!(s.tokens.authenticate(&token).is_none());

    let own = json!({"name": "tablet", "own": true});
    post(&s, "/local/v1/pair", Peer::local(), None, own, 400).await;
    let redeem = |code: &str| {
        let key = nurvoice_proto::grant::SigningKey::from_bytes(&[32; 32]);
        let id = nurvoice_proto::sync::DeviceId::new();
        json!({"code": code, "proof": nurvoice_proto::devices::RedeemProof::sign(&key, id, s.device, code)})
    };
    post(&s, PAIR_REDEEM, Peer::network(), None, redeem(&before), 403).await;
    let foreign = offer(&s).await;
    let answer = post(
        &s,
        PAIR_REDEEM,
        Peer::network(),
        None,
        redeem(&foreign),
        200,
    )
    .await;
    let client = s
        .tokens
        .authenticate(answer["token"].as_str().unwrap())
        .unwrap();
    assert!(!client.own && client.device.is_none());
    assert!(s.tokens.authenticate("static").is_some());

    let confirm = json!({"confirm": true});
    post(
        &s,
        "/local/v1/devices/renew",
        Peer::local(),
        None,
        confirm,
        200,
    )
    .await;
    drop(s);
    let s = build(&cfg, None).unwrap();
    assert!(
        s.tokens
            .authenticate(answer["token"].as_str().unwrap())
            .is_some()
    );
    pair_device(&s, nurvoice_proto::sync::DeviceId::new(), 33).await;
}

#[tokio::test]
async fn a_removed_sender_gets_no_result_of_its_running_job() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(&dir);
    let (engine, gate) = Fake::gated("desk");
    let fixed = FakeNode::start(engine, 25).await;
    cfg.router.nodes.push(
        toml::from_str(&format!(
            "name = 'fixed'\ndevice = '{}'\nurls = ['http://{}']\ntoken = '{}'",
            fixed.device, fixed.addr, ROUTER_TOKEN
        ))
        .unwrap(),
    );
    let s = build(&cfg, None).unwrap();
    let sender = nurvoice_proto::sync::DeviceId::new();
    let token = pair_device(&s, sender, 25).await;
    let (ct, body) = common::multipart(&[], b"synthetic");
    let req = common::request("POST", "/v1/audio/transcriptions", Some(&token))
        .extension(Peer::network())
        .header("content-type", ct)
        .body(Body::from(body))
        .unwrap();
    let response = tokio::spawn(s.app.clone().oneshot(req));
    tokio::time::timeout(Duration::from_secs(5), async {
        while fixed.engine.started().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    local_request(
        &s,
        "DELETE",
        &format!("/local/v1/devices/{}", sender),
        None,
        200,
    )
    .await;
    assert!(s.tokens.authenticate(&token).is_none());
    worker_stops(&fixed).await;
    gate.add_permits(1);
    let res = tokio::time::timeout(Duration::from_secs(5), response)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        !res.status().is_success(),
        "a removed sender got a result: {}",
        res.status()
    );
}

#[tokio::test]
async fn a_failed_pairing_leaves_the_others_in_and_works_again_after_the_repair() {
    use nurvoice_proto::sync::DeviceId;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&dir);
    let s = build(&cfg, None).unwrap();
    let old = pair_device(&s, DeviceId::new(), 3).await;
    let code = device_code(&s).await;
    let key = nurvoice_proto::grant::SigningKey::from_bytes(&[4; 32]);
    let proof = nurvoice_proto::devices::RedeemProof::sign(&key, DeviceId::new(), s.device, &code);
    let body = json!({"code":code,"proof":proof,"attempt":"a".repeat(40)});
    let tmp = dir.path().join("devices.json.tmp");
    std::fs::create_dir(&tmp).unwrap();
    post(&s, PAIR_REDEEM, Peer::network(), None, body.clone(), 500).await;
    std::fs::remove_dir(tmp).unwrap();
    let existing = s.tokens.authenticate(&old).is_some();
    let answer = s
        .app
        .clone()
        .oneshot(
            Request::post(PAIR_REDEEM)
                .extension(Peer::network())
                .header("Content-Type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let new = s.tokens.authenticate(&old).is_some();
    let status = answer.status().as_u16();
    drop(s);
    assert!(
        build(&cfg, None)
            .unwrap()
            .tokens
            .authenticate(&old)
            .is_some()
    );
    assert_eq!((existing, status, new), (true, 200, true));
}

#[tokio::test]
async fn removals_hold_after_a_switch_from_a_profile_to_roles() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(&dir);
    let dest = FakeNode::start(Fake::new("desk"), 22).await;
    let id = dest.device;
    cfg.router.nodes.push(
        toml::from_str(&format!(
            "name='desk'\ndevice='{id}'\nurls=['http://{}']\ntoken='{}'",
            dest.addr, ROUTER_TOKEN
        ))
        .unwrap(),
    );
    cfg.tokens[0].device = Some(id.to_string());
    cfg.listen.unix = Some(nurvoice_server::config::UnixSocket::Path(
        dir.path().join("server.sock"),
    ));
    cfg.check().unwrap();
    let s = build(&cfg, None).unwrap();
    pair_device(&s, id, 22).await;
    local_request(&s, "DELETE", &format!("/local/v1/devices/{id}"), None, 200).await;
    assert!(s.tokens.authenticate("static").is_none());
    drop(s);
    let mut fallback: Config = toml::from_str(&format!("roles = ['router']\n[listen]\nhttps = '192.0.2.1:7473'\n[[tokens]]\nclient='owner'\ntoken='static'\nadmin=true\ndevice='{id}'")).unwrap();
    fallback.data_dir = dir.path().into();
    fallback.listen.unix = cfg.listen.unix.clone();
    fallback.router.nodes = cfg.router.nodes.clone();
    fallback.check().unwrap();
    {
        let reopened = build(&fallback, None).unwrap();
        let allowed = reopened.tokens.authenticate("static").is_some();
        let (ct, body) = common::multipart(&[], b"synthetic");
        let req = Request::post("/v1/audio/transcriptions")
            .extension(Peer::local())
            .header("content-type", ct)
            .body(Body::from(body))
            .unwrap();
        let res = reopened.app.oneshot(req).await.unwrap();
        assert_eq!(
            (
                allowed,
                dest.engine.started().len(),
                res.status().is_success()
            ),
            (false, 0, false),
            "the removal must hold under roles"
        );
    }
}

async fn upload_cut_by_removal(remove_sender: bool) {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(&dir);
    let dest = FakeNode::start(Fake::new("desk"), 27).await;
    cfg.router.nodes.push(
        toml::from_str(&format!(
            "name='desk'\ndevice='{}'\nurls=['http://{}']\ntoken='{}'",
            dest.device, dest.addr, ROUTER_TOKEN
        ))
        .unwrap(),
    );
    let s = build(&cfg, None).unwrap();
    let sender = nurvoice_proto::sync::DeviceId::new();
    let tok = pair_device(&s, sender, 26).await;
    pair_device(&s, dest.device, 27).await;
    let (ct, mut first) = common::multipart(&[], &vec![b'a'; 32768]);
    let last = first.split_off(16000);
    let (start, started) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    use futures_util::StreamExt;
    let stream = futures_util::stream::once(async move { Ok::<_, std::io::Error>(first) }).chain(
        futures_util::stream::once(async move {
            start.send(()).unwrap();
            wait.await.unwrap();
            Ok(last)
        }),
    );
    let req = common::request("POST", "/v1/audio/transcriptions", Some(&tok))
        .extension(Peer::network())
        .header("content-type", ct)
        .body(Body::from_stream(stream))
        .unwrap();
    let response = tokio::spawn(s.app.clone().oneshot(req));
    tokio::time::timeout(Duration::from_secs(3), started)
        .await
        .unwrap()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let id = if remove_sender { sender } else { dest.device };
    local_request(&s, "DELETE", &format!("/local/v1/devices/{id}"), None, 200).await;
    let _ = resume.send(());
    let res = tokio::time::timeout(Duration::from_secs(5), response)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        dest.engine.started().is_empty(),
        "transcribed after the removal, status {}",
        res.status()
    );
    assert!(!res.status().is_success());
}
#[tokio::test]
async fn an_upload_ends_when_its_target_is_removed() {
    upload_cut_by_removal(false).await;
}
#[tokio::test]
async fn an_upload_ends_when_its_sender_is_removed() {
    upload_cut_by_removal(true).await;
}

#[cfg(feature = "worker")]
#[tokio::test]
async fn a_device_is_listed_only_after_its_pairing_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg:Config=toml::from_str("profile='home'\n[listen]\nhttps='127.0.0.1:7473'\npublic_urls=['https://127.0.0.1:7473']\n[worker]\nmodel='stub.bin'\nasr='stub'").unwrap();
    cfg.data_dir = dir.path().to_owned();
    let s = build(&cfg, None).unwrap();
    let id = nurvoice_proto::sync::DeviceId::new();
    let code = device_code(&s).await;
    let key = nurvoice_proto::grant::SigningKey::from_bytes(&[11; 32]);
    let proof = nurvoice_proto::devices::RedeemProof::sign(&key, id, s.device, &code);
    let db = rusqlite::Connection::open(dir.path().join("cache.db")).unwrap();
    db.execute_batch("CREATE TRIGGER stop_save BEFORE INSERT ON cache_members BEGIN SELECT RAISE(FAIL,'io failed'); END;").unwrap();
    post(
        &s,
        PAIR_REDEEM,
        Peer::network(),
        None,
        json!({"code":code,"proof":proof}),
        500,
    )
    .await;
    db.execute_batch("DROP TRIGGER stop_save").unwrap();
    drop((db, s));
    let s = build(&cfg, None).unwrap();
    let list = local_request(&s, "GET", "/local/v1/devices", None, 200).await;
    let state: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("devices.json")).unwrap()).unwrap();
    assert!(state["tokens"].as_object().unwrap().is_empty());
    assert!(
        !list["devices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["id"] == id.to_string()),
        "listed without a stored pairing"
    );
}
#[tokio::test]
async fn an_unstored_removal_did_not_happen() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&dir);
    let s = build(&cfg, None).unwrap();
    let id = nurvoice_proto::sync::DeviceId::new();
    let token = pair_device(&s, id, 51).await;
    let tmp = dir.path().join("devices.json.tmp");
    std::fs::create_dir(&tmp).unwrap();
    local_request(&s, "DELETE", &format!("/local/v1/devices/{id}"), None, 500).await;
    assert!(s.tokens.authenticate(&token).is_some());
    drop(s);
    std::fs::remove_dir(tmp).unwrap();
    let s = build(&cfg, None).unwrap();
    assert!(
        s.tokens.authenticate(&token).is_some(),
        "nothing was stored, so nothing changed"
    );
}
