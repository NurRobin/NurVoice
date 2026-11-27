//! The bridge end to end on 127.0.0.1: only envelopes, limits, long-poll.
//! With `open_mailboxes`, so that any mailbox id can be read back; who may
//! read a mailbox is tested in `gateway.rs`.
#![cfg(feature = "bridge")]

use std::sync::Arc;
use std::time::{Duration, Instant};

use nurvoice_connect::config::Config;
use nurvoice_connect::{AppState, install_crypto, serve};
use nurvoice_proto::api::{ErrorBody, ErrorCode};
use nurvoice_proto::connect::{BridgeCipher, BridgeEnvelope, bridge_mailbox};
use serde_json::Value;
use tokio::sync::oneshot;

struct Server {
    base: String,
    client: reqwest::Client,
    _dir: tempfile::TempDir,
    _stop: oneshot::Sender<()>,
}

async fn start(extra: &str) -> Server {
    install_crypto();
    let dir = tempfile::tempdir().unwrap();
    let text = format!(
        "data_dir = {:?}\n[bridge]\nenabled = true\nopen_mailboxes = true\n{extra}",
        dir.path().display().to_string()
    );
    let cfg = Config::from_toml(&text).unwrap();
    let state = AppState::from_config(&cfg).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    tokio::spawn(serve(listener, Arc::new(state), async move {
        let _ = stopped.await;
    }));
    Server {
        base: format!("http://{addr}/connect/v1/bridge"),
        client: reqwest::Client::new(),
        _dir: dir,
        _stop: stop,
    }
}

fn envelope(payload: &[u8]) -> Vec<u8> {
    let mut b = BridgeEnvelope {
        cipher: BridgeCipher::X25519XChaCha20Poly1305,
        ephemeral_key: [7; 32],
        nonce_prefix: [9; 19],
        chunk_size: 0,
    }
    .header_bytes()
    .to_vec();
    b.extend_from_slice(payload);
    b.extend_from_slice(&[0xEE; 16]);
    b
}

const OBJ: &str = "0192f1e4-7a3b-7c00-8000-000000000001.upload";

#[tokio::test]
async fn put_get_list_delete() {
    let s = start("").await;
    let mb = bridge_mailbox(&[1; 32]);
    let url = format!("{}/{mb}/{OBJ}", s.base);
    let body = envelope(b"ciphertext");
    let r = s.client.put(&url).body(body.clone()).send().await.unwrap();
    assert_eq!(r.status(), 201);
    let r = s.client.get(&url).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.bytes().await.unwrap().as_ref(), body.as_slice());

    let list: Value = s
        .client
        .get(format!("{}/{mb}", s.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["objects"][0]["name"], OBJ);
    assert_eq!(list["objects"][0]["size"], body.len());

    assert_eq!(s.client.delete(&url).send().await.unwrap().status(), 204);
    let r = s.client.get(&url).send().await.unwrap();
    assert_eq!(r.status(), 404);
    assert!(r.headers().contains_key("retry-after"));
    assert_eq!(s.client.delete(&url).send().await.unwrap().status(), 404);
}

#[tokio::test]
async fn only_envelopes_and_valid_names() {
    let s = start("").await;
    let mb = bridge_mailbox(&[2; 32]);
    let put = |path: String, body: Vec<u8>| s.client.put(path).body(body).send();
    let r = put(
        format!("{}/{mb}/{OBJ}", s.base),
        b"plain audio, not encrypted......................................................"
            .to_vec(),
    )
    .await
    .unwrap();
    assert_eq!(r.status(), 400);
    let r = put(
        format!("{}/{mb}/{OBJ}", s.base),
        envelope(b"")[..40].to_vec(),
    )
    .await
    .unwrap();
    assert_eq!(r.status(), 400);
    let r = put(format!("{}/{mb}/notes.txt", s.base), envelope(b"x"))
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = put(format!("{}/NOT-A-MAILBOX/{OBJ}", s.base), envelope(b"x"))
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    // nothing half-written stays behind
    let list: Value = s
        .client
        .get(format!("{}/{mb}/", s.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["objects"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn size_limits() {
    let s = start("max_object_bytes = 1000\nmax_mailbox_bytes = 1500").await;
    let mb = bridge_mailbox(&[3; 32]);
    let r = s
        .client
        .put(format!("{}/{mb}/{OBJ}", s.base))
        .body(envelope(&[0; 2000]))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 413);
    assert_eq!(
        r.json::<ErrorBody>().await.unwrap().error.code,
        ErrorCode::PayloadTooLarge
    );
    let ok = envelope(&[0; 800]);
    let a = "0192f1e4-7a3b-7c00-8000-00000000000a.upload";
    let b = "0192f1e4-7a3b-7c00-8000-00000000000b.upload";
    assert_eq!(
        s.client
            .put(format!("{}/{mb}/{a}", s.base))
            .body(ok.clone())
            .send()
            .await
            .unwrap()
            .status(),
        201
    );
    // the same object again does not count twice
    assert_eq!(
        s.client
            .put(format!("{}/{mb}/{a}", s.base))
            .body(ok.clone())
            .send()
            .await
            .unwrap()
            .status(),
        201
    );
    // a second one would overflow the mailbox
    assert_eq!(
        s.client
            .put(format!("{}/{mb}/{b}", s.base))
            .body(ok)
            .send()
            .await
            .unwrap()
            .status(),
        413
    );
}

#[tokio::test]
async fn long_poll_wakes_on_upload() {
    let s = start("").await;
    let mb = bridge_mailbox(&[4; 32]);
    let obj = "0192f1e4-7a3b-7c00-8000-000000000002.result";
    let url = format!("{}/{mb}/{obj}", s.base);
    let waiter = {
        let client = s.client.clone();
        let url = url.clone();
        tokio::spawn(async move {
            let t = Instant::now();
            let r = client.get(format!("{url}?wait=30")).send().await.unwrap();
            (r.status(), r.bytes().await.unwrap(), t.elapsed())
        })
    };
    let lister = {
        let client = s.client.clone();
        let url = format!("{}/{mb}?wait=30", s.base);
        tokio::spawn(async move {
            client
                .get(url)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiter.is_finished());
    let body = envelope(b"result");
    assert_eq!(
        s.client
            .put(&url)
            .body(body.clone())
            .send()
            .await
            .unwrap()
            .status(),
        201
    );
    let (status, bytes, took) = waiter.await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(bytes.as_ref(), body.as_slice());
    assert!(took < Duration::from_secs(10), "{took:?}");
    let list = lister.await.unwrap();
    assert_eq!(list["objects"][0]["name"], obj);
}

#[tokio::test]
async fn long_poll_times_out_with_retry_hint() {
    let s = start("").await;
    let mb = bridge_mailbox(&[5; 32]);
    let t = Instant::now();
    let r = s
        .client
        .get(format!("{}/{mb}/{OBJ}?wait=1", s.base))
        .send()
        .await
        .unwrap();
    assert!(t.elapsed() >= Duration::from_millis(900));
    assert_eq!(r.status(), 404);
    assert_eq!(r.headers()["retry-after"], "1");
}

#[tokio::test]
async fn waiters_are_capped() {
    let s = start("max_waiters = 1").await;
    let mb = bridge_mailbox(&[6; 32]);
    let first = {
        let client = s.client.clone();
        let url = format!("{}/{mb}?wait=3", s.base);
        tokio::spawn(async move { client.get(url).send().await.unwrap().status() })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let r = s
        .client
        .get(format!("{}/{mb}?wait=3", s.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 503);
    assert_eq!(first.await.unwrap(), 200);
}
