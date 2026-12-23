//! A server removed from the device list, with its own worker. In a file of
//! its own: the worker starts child processes, which hold a copy of every
//! open file of this process until they run, also of the lock on another
//! test's data directory.
#![cfg(feature = "worker")]
mod common;

use axum::body::{Body, to_bytes};
use axum::http::Request;
use nurvoice_node::Peer;
use nurvoice_proto::endpoints::PAIR_REDEEM;
use nurvoice_proto::pairing::PairingTicket;
use nurvoice_server::app::{Server, build};
use nurvoice_server::config::Config;
use serde_json::{Value, json};
use tower::ServiceExt;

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
async fn a_removed_server_still_computes_for_the_clients_of_its_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let toml = |head: &str| -> Config {
        let mut cfg: Config = toml::from_str(&format!(
            "{head}\n[listen]\nhttps = '192.0.2.1:7473'\n[worker]\nmodel = 'stub.bin'\nasr = 'stub'\nffmpeg = ''\n\
             [[tokens]]\nclient = 'owner'\ntoken = 'static'"
        ))
        .unwrap();
        cfg.data_dir = dir.path().to_owned();
        cfg
    };
    let s = build(&toml("profile = 'gpu'\n[router]"), None).unwrap();
    let phone = nurvoice_proto::sync::DeviceId::new();
    let token = pair_device(&s, phone, 34).await;
    remove_server(&s, phone, 34, &token).await;
    let ask = async |s: &Server| {
        let (ct, body) = common::multipart(&[], b"synthetic");
        let req = common::request("POST", "/v1/audio/transcriptions", Some("static"))
            .extension(Peer::network())
            .header("content-type", ct)
            .body(Body::from(body))
            .unwrap();
        let res = s.app.clone().oneshot(req).await.unwrap();
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        body["error"]["code"].as_str().unwrap().to_owned()
    };
    // the worker refuses bytes that are no audio; what counts is that it was
    // chosen. Without ffmpeg, so that the answer is the same on every machine.
    assert_ne!(ask(&s).await, "no_node");
    drop(s);
    let s = build(
        &toml("roles = ['router', 'worker']\n[[router.nodes]]\nname = 'here'\nlocal = true"),
        None,
    )
    .unwrap();
    assert_ne!(ask(&s).await, "no_node");
}
