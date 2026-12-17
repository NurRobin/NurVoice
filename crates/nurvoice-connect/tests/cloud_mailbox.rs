//! The cloud mailbox (`gate.cloud_mailbox`) takes no byte without a grant
//! this gate signed and the device key's signature on the put. Every other
//! mailbox stays as it was.
#![cfg(feature = "bridge")]

use std::sync::Arc;
use std::time::Duration;

use nurvoice_connect::config::Config;
use nurvoice_connect::{AppState, install_crypto, serve};
use nurvoice_proto::connect::{BridgeCipher, BridgeEnvelope, bridge_mailbox};
use nurvoice_proto::grant::{
    AnchorKind, GRANT_VERSION, Grant, GrantClass, HEADER_DEVICE_SIG, HEADER_DEVICE_TIME, SigningKey, put_message,
    sig_hex, sign_message,
};
use nurvoice_proto::pairing::fingerprint_hex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const OBJ: &str = "0192f1e4-7a3b-7c00-8000-000000000001.upload";

struct Server {
    addr: std::net::SocketAddr,
    client: reqwest::Client,
    state: Arc<AppState>,
    cloud: String,
    _dir: tempfile::TempDir,
    _stop: tokio::sync::oneshot::Sender<()>,
}

fn gate() -> SigningKey {
    SigningKey::from_bytes(&[9; 32])
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

async fn start(extra_gate: &str) -> Server {
    install_crypto();
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("gate.key");
    std::fs::write(&key, [9u8; 32]).unwrap();
    let cloud = bridge_mailbox(&[0x42; 32]);
    let text = format!(
        "data_dir = {:?}\n[bridge]\nenabled = true\nopen_mailboxes = true\n\
         [gate]\nteam_id = \"TEAMID1234\"\nbundle_id = \"app.example.voice\"\n\
         signing_key_path = {:?}\ncloud_mailbox = {cloud:?}\n{extra_gate}",
        dir.path().display().to_string(),
        key.display().to_string(),
    );
    let state = Arc::new(AppState::from_config(&Config::from_toml(&text).unwrap()).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(serve(listener, state.clone(), async move {
        let _ = stopped.await;
    }));
    Server {
        addr,
        client: reqwest::Client::new(),
        state,
        cloud,
        _dir: dir,
        _stop: stop,
    }
}

fn envelope() -> Vec<u8> {
    let mut b = BridgeEnvelope {
        cipher: BridgeCipher::X25519XChaCha20Poly1305,
        ephemeral_key: [7; 32],
        nonce_prefix: [9; 19],
        chunk_size: 0,
    }
    .header_bytes()
    .to_vec();
    b.extend_from_slice(b"ciphertext");
    b.extend_from_slice(&[0xEE; 16]);
    b
}

fn grant_for(device: &SigningKey, bucket: &str, issued: i64, expires: i64) -> String {
    Grant {
        v: GRANT_VERSION,
        anchor: AnchorKind::Apple,
        bucket: bucket.into(),
        class: GrantClass::Beta,
        processor: "media".into(),
        device_key: fingerprint_hex(&device.verifying_key().to_bytes()),
        issued_at: issued,
        expires_at: expires,
        receipt_hash: None,
    }
    .sign(&gate())
    .to_token()
}

impl Server {
    fn url(&self, mailbox: &str) -> String {
        format!("http://{}/connect/v1/bridge/{mailbox}/{OBJ}", self.addr)
    }

    /// An object of the cloud mailbox.
    fn url_of(&self, object: &str) -> String {
        format!("http://{}/connect/v1/bridge/{}/{object}", self.addr, self.cloud)
    }

    fn signed_for(&self, object: &str, grant: &str, signer: &SigningKey, time: i64) -> Vec<(&'static str, String)> {
        let sig = sign_message(signer, &put_message(&self.cloud, object, time, grant));
        vec![
            ("authorization", format!("Grant {grant}")),
            (HEADER_DEVICE_TIME, time.to_string()),
            (HEADER_DEVICE_SIG, sig_hex(&sig)),
        ]
    }

    async fn put(&self, mailbox: &str, headers: Vec<(&str, String)>) -> u16 {
        let mut r = self.client.put(self.url(mailbox)).body(envelope());
        for (k, v) in headers {
            r = r.header(k, v);
        }
        r.send().await.unwrap().status().as_u16()
    }

    /// The headers of a put made with `grant`, signed by `signer` at `time`.
    fn signed(&self, grant: &str, signer: &SigningKey, time: i64) -> Vec<(&'static str, String)> {
        let sig = sign_message(signer, &put_message(&self.cloud, OBJ, time, grant));
        vec![
            ("authorization", format!("Grant {grant}")),
            (HEADER_DEVICE_TIME, time.to_string()),
            (HEADER_DEVICE_SIG, sig_hex(&sig)),
        ]
    }

    fn nothing_stored(&self) {
        let b = self.state.bridge.as_ref().unwrap();
        assert_eq!((b.total_bytes(), b.reserved_bytes()), (0, 0));
    }
}

#[tokio::test]
async fn the_cloud_mailbox_takes_no_byte_without_a_grant() {
    let s = start("").await;
    // nothing, a bearer, a malformed or a foreign grant: refused
    assert_eq!(s.put(&s.cloud, vec![]).await, 401);
    assert_eq!(s.put(&s.cloud, vec![("authorization", "Bearer abc".into())]).await, 401);
    assert_eq!(s.put(&s.cloud, vec![("authorization", "Grant abc.def".into())]).await, 401);
    let foreign = Grant {
        v: GRANT_VERSION,
        anchor: AnchorKind::Apple,
        bucket: "ab".repeat(32),
        class: GrantClass::Beta,
        processor: "media".into(),
        device_key: fingerprint_hex(&SigningKey::from_bytes(&[1; 32]).verifying_key().to_bytes()),
        issued_at: now() - 10,
        expires_at: now() + 600,
        receipt_hash: None,
    }
    .sign(&SigningKey::from_bytes(&[5; 32]))
    .to_token();
    let d = SigningKey::from_bytes(&[1; 32]);
    assert_eq!(s.put(&s.cloud, s.signed(&foreign, &d, now())).await, 401, "another gate's grant");
    s.nothing_stored();

    // the decision is made on the headers: a request that announces a body
    // and never sends it is answered at once
    let mut tcp = tokio::net::TcpStream::connect(s.addr).await.unwrap();
    tcp.write_all(
        format!(
            "PUT /connect/v1/bridge/{}/{OBJ} HTTP/1.1\r\nHost: x\r\nContent-Length: 100000\r\n\r\n",
            s.cloud
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut head = [0u8; 12];
    tokio::time::timeout(Duration::from_secs(3), tcp.read_exact(&mut head))
        .await
        .expect("answered without the body")
        .unwrap();
    assert_eq!(&head, b"HTTP/1.1 401");
    s.nothing_stored();
    // the object is not there
    let got = s.client.get(s.url(&s.cloud)).send().await.unwrap();
    assert_eq!(got.status(), 404);
}

#[tokio::test]
async fn a_valid_grant_with_its_device_signature_is_taken() {
    let s = start("").await;
    let d = SigningKey::from_bytes(&[1; 32]);
    let g = grant_for(&d, &"ab".repeat(32), now() - 10, now() + 3600);
    assert_eq!(s.put(&s.cloud, s.signed(&g, &d, now())).await, 201);
    assert_eq!(s.client.get(s.url(&s.cloud)).send().await.unwrap().status(), 200);
}

#[tokio::test]
async fn an_expired_grant_a_wrong_key_and_a_stale_signature_take_nothing() {
    let s = start("").await;
    let (x, y) = (SigningKey::from_bytes(&[1; 32]), SigningKey::from_bytes(&[2; 32]));
    let expired = grant_for(&x, &"ab".repeat(32), now() - 7200, now() - 3600);
    assert_eq!(s.put(&s.cloud, s.signed(&expired, &x, now())).await, 401);
    let g = grant_for(&x, &"ab".repeat(32), now() - 10, now() + 3600);
    // the grant of X, signed by Y
    assert_eq!(s.put(&s.cloud, s.signed(&g, &y, now())).await, 401);
    // a signature two hours old
    assert_eq!(s.put(&s.cloud, s.signed(&g, &x, now() - 7200)).await, 401);
    // a signature for another object or mailbox does not carry over
    let other = sign_message(&x, &put_message(&s.cloud, "0192f1e4-7a3b-7c00-8000-000000000002.upload", now(), &g));
    assert_eq!(
        s.put(
            &s.cloud,
            vec![
                ("authorization", format!("Grant {g}")),
                (HEADER_DEVICE_TIME, now().to_string()),
                (HEADER_DEVICE_SIG, sig_hex(&other)),
            ]
        )
        .await,
        401
    );
    // a grant without the signature
    assert_eq!(s.put(&s.cloud, vec![("authorization", format!("Grant {g}"))]).await, 401);
    s.nothing_stored();
}

#[tokio::test]
async fn a_put_signed_within_the_hour_is_taken_and_a_late_one_is_told_so() {
    let s = start("").await;
    let d = SigningKey::from_bytes(&[1; 32]);
    let g = grant_for(&d, &"ab".repeat(32), now() - 10, now() + 7200);
    // a background upload that started 50 minutes after it was signed
    assert_eq!(s.put(&s.cloud, s.signed(&g, &d, now() - 3000)).await, 201);
    let o = "0192f1e4-7a3b-7c00-8000-000000000009.upload";
    let mut late = s.client.put(s.url_of(o)).body(envelope());
    for (k, v) in s.signed_for(o, &g, &d, now() - 4000) {
        late = late.header(k, v);
    }
    let r = late.send().await.unwrap();
    assert_eq!(r.status(), 401);
    let body = r.text().await.unwrap();
    assert!(body.contains(nurvoice_proto::grant::MSG_STALE_TIME), "{body}");
}

#[tokio::test]
async fn a_bucket_cannot_fill_the_cloud_mailbox() {
    let s = start("cloud_bucket_max_objects = 2\n").await;
    let d = SigningKey::from_bytes(&[1; 32]);
    let g = grant_for(&d, &"ab".repeat(32), now() - 10, now() + 3600);
    let obj = |n: u8| format!("0192f1e4-7a3b-7c00-8000-0000000001{n:02}.upload");
    let put = |o: String| {
        let mut r = s.client.put(s.url_of(&o)).body(envelope());
        for (k, v) in s.signed_for(&o, &g, &d, now()) {
            r = r.header(k, v);
        }
        async move { r.send().await.unwrap() }
    };
    assert_eq!(put(obj(1)).await.status(), 201);
    assert_eq!(put(obj(2)).await.status(), 201);
    let full = put(obj(3)).await;
    assert_eq!(full.status(), 429);
    assert!(full.headers().get("retry-after").is_some());
    // another bucket is not affected
    let other = grant_for(&d, &"cd".repeat(32), now() - 10, now() + 3600);
    let o = obj(4);
    let mut r = s.client.put(s.url_of(&o)).body(envelope());
    for (k, v) in s.signed_for(&o, &other, &d, now()) {
        r = r.header(k, v);
    }
    assert_eq!(r.send().await.unwrap().status(), 201);
}

#[tokio::test]
async fn an_address_has_a_smaller_share_of_the_cloud_mailbox() {
    // one object counts at least 256 KiB; the share holds one
    let s = start("cloud_max_bytes_per_ip = 300000\n").await;
    let d = SigningKey::from_bytes(&[1; 32]);
    let obj = |n: u8| format!("0192f1e4-7a3b-7c00-8000-0000000002{n:02}.upload");
    let mut codes = Vec::new();
    for n in 0..2u8 {
        // two buckets, so the bucket limits are not what answers
        let g = grant_for(&d, &format!("{n:02x}").repeat(32), now() - 10, now() + 3600);
        let o = obj(n);
        let mut r = s.client.put(s.url_of(&o)).body(envelope());
        for (k, v) in s.signed_for(&o, &g, &d, now()) {
            r = r.header(k, v);
        }
        codes.push(r.send().await.unwrap().status().as_u16());
    }
    assert_eq!(codes, [201, 429]);
}

#[tokio::test]
async fn the_gates_cut_off_and_blocklist_apply_and_other_mailboxes_stay_open() {
    let blocked = "ab".repeat(32);
    let s = start(&format!("not_before = {}\nblocked_buckets = [\"apple:{}\"]\n", now() - 5, &blocked[..8])).await;
    let d = SigningKey::from_bytes(&[1; 32]);
    // issued before the cut-off
    let old = grant_for(&d, &"cd".repeat(32), now() - 100, now() + 3600);
    assert_eq!(s.put(&s.cloud, s.signed(&old, &d, now())).await, 401);
    // a blocked bucket
    let b = grant_for(&d, &blocked, now(), now() + 3600);
    assert_eq!(s.put(&s.cloud, s.signed(&b, &d, now())).await, 403);
    s.nothing_stored();
    // another mailbox needs no grant
    assert_eq!(s.put(&bridge_mailbox(&[0x43; 32]), vec![]).await, 201);
}

#[test]
fn the_cloud_mailbox_must_be_a_mailbox_name() {
    let text = "[bridge]\nenabled = true\n[gate]\nteam_id = \"T\"\nbundle_id = \"b\"\ncloud_mailbox = \"nope\"\n";
    assert!(Config::from_toml(text).is_err());
}

/// Starts a put of `object` over raw TCP and sends all but the last bytes:
/// the request stays in flight until the returned stream is dropped or fed.
async fn put_in_flight(s: &Server, object: &str, grant: &str, d: &SigningKey) -> tokio::net::TcpStream {
    let body = envelope();
    let mut head = format!(
        "PUT /connect/v1/bridge/{}/{object} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n",
        s.cloud,
        body.len()
    );
    for (k, v) in s.signed_for(object, grant, d, now()) {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let mut tcp = tokio::net::TcpStream::connect(s.addr).await.unwrap();
    tcp.write_all(head.as_bytes()).await.unwrap();
    tcp.write_all(&body[..body.len() - 5]).await.unwrap();
    tcp
}

async fn put_cloud(s: &Server, object: &str, grant: &str, d: &SigningKey) -> u16 {
    let mut r = s.client.put(s.url_of(object)).body(envelope());
    for (k, v) in s.signed_for(object, grant, d, now()) {
        r = r.header(k, v);
    }
    r.send().await.unwrap().status().as_u16()
}

#[tokio::test]
async fn a_retry_during_an_open_upload_is_told_to_wait_and_cannot_keep_a_dropped_object() {
    let s = start("").await;
    let d = SigningKey::from_bytes(&[1; 32]);
    let g = grant_for(&d, &"ab".repeat(32), now() - 10, now() + 3600);
    let o = "0192f1e4-7a3b-7c00-8000-000000000301.upload";
    // A holds the name and is still sending
    let a = put_in_flight(&s, o, &g, &d).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    // B, same bucket, address and size, is no "known retry": it waits
    let mut r = s.client.put(s.url_of(o)).body(envelope());
    for (k, v) in s.signed_for(o, &g, &d, now()) {
        r = r.header(k, v);
    }
    let r = r.send().await.unwrap();
    assert_eq!(r.status(), 429);
    assert!(r.headers().get("retry-after").is_some());
    // A fails (connection lost): its record goes and nothing is stored
    drop(a);
    tokio::time::sleep(Duration::from_millis(300)).await;
    s.nothing_stored();
    // so the retry is a fresh, charged upload
    assert_eq!(put_cloud(&s, o, &g, &d).await, 201);
    // and now a finished one: a repeat is known
    assert_eq!(put_cloud(&s, o, &g, &d).await, 201);
}

#[tokio::test]
async fn a_refused_upload_over_a_stored_object_keeps_its_charge() {
    let s = start("cloud_bucket_max_objects = 1\n").await;
    let d = SigningKey::from_bytes(&[1; 32]);
    let g = grant_for(&d, &"ab".repeat(32), now() - 10, now() + 3600);
    let o = "0192f1e4-7a3b-7c00-8000-000000000302.upload";
    // the bridge holds other bytes under the name than the sender brings
    let dir = s._dir.path().join("bridge").join(&s.cloud);
    std::fs::create_dir_all(&dir).unwrap();
    let mut other = envelope();
    *other.last_mut().unwrap() ^= 1;
    std::fs::write(dir.join(o), other).unwrap();
    assert_eq!(put_cloud(&s, o, &g, &d).await, 409);
    // the object is in the bridge, so the bucket's room stays taken
    let o2 = "0192f1e4-7a3b-7c00-8000-000000000303.upload";
    assert_eq!(put_cloud(&s, o2, &g, &d).await, 429);
}
