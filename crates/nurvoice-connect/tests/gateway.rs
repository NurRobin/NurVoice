//! The HTTP API end to end on 127.0.0.1, push in disabled mode (no APNs key,
//! nothing leaves the machine).

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use nurvoice_connect::apns::{PushMessage, PushSender, SendFuture, SendOutcome};
use nurvoice_connect::attest::AttestationVerifier;
use nurvoice_connect::config::Config;
use nurvoice_connect::{AppState, install_crypto, serve};
use nurvoice_proto::api::{ErrorBody, ErrorCode};
use nurvoice_proto::connect::{PushRegistered, WakeResult};
use serde_json::{Value, json};
use tokio::sync::oneshot;

const TOPIC: &str = "app.example.voice";

struct Server {
    base: String,
    client: reqwest::Client,
    dir: tempfile::TempDir,
    _stop: oneshot::Sender<()>,
}

async fn start_with(toml: &str, tweak: impl FnOnce(&mut AppState)) -> Server {
    install_crypto();
    let dir = tempfile::tempdir().unwrap();
    let text = format!("data_dir = {:?}\n{toml}", dir.path().display().to_string());
    let cfg = Config::from_toml(&text).unwrap();
    let mut state = AppState::from_config(&cfg).unwrap();
    tweak(&mut state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    tokio::spawn(serve(listener, Arc::new(state), async move {
        let _ = stopped.await;
    }));
    Server {
        base: format!("http://{addr}"),
        client: reqwest::Client::new(),
        dir,
        _stop: stop,
    }
}

async fn start(toml: &str) -> Server {
    start_with(toml, |_| {}).await
}

fn token(n: u8) -> String {
    format!("{n:02x}").repeat(32)
}

impl Server {
    async fn post(&self, path: &str, body: Value) -> reqwest::Response {
        self.client
            .post(format!("{}{path}", self.base))
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    async fn register(&self, token: &str) -> PushRegistered {
        let r = self
            .post(
                "/connect/v1/push/register",
                json!({"platform": "apns_sandbox", "token": token, "topic": TOPIC}),
            )
            .await;
        assert_eq!(r.status(), 200, "{:?}", r.text().await);
        r.json().await.unwrap()
    }

    async fn wake(&self, handle: &str) -> reqwest::Response {
        self.post(
            "/connect/v1/push/wake",
            json!({"handle": handle, "kind": "background"}),
        )
        .await
    }
}

async fn error_code(r: reqwest::Response) -> ErrorCode {
    r.json::<ErrorBody>().await.unwrap().error.code
}

#[tokio::test]
async fn register_and_wake_in_disabled_mode() {
    let s = start("").await;
    let health: Value = reqwest::get(format!("{}/health", s.base))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["push"], "disabled");
    assert_eq!(health["bridge"], false);

    let reg = s.register(&token(1)).await;
    assert_eq!(reg.limit_per_hour, 60);
    let r = s.wake(&reg.handle.0).await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.json::<WakeResult>().await.unwrap(),
        WakeResult { delivered: false }
    );

    // alert and job id are fine too
    let r = s
        .post(
            "/connect/v1/push/wake",
            json!({"handle": reg.handle.0, "kind": "alert", "key": "transcript_ready",
                   "job": "0192f1e4-7a3b-7c00-8000-000000000001"}),
        )
        .await;
    assert_eq!(r.status(), 200);
    // a Live Activity update does not fit a device token
    let r = s
        .post(
            "/connect/v1/push/wake",
            json!({"handle": reg.handle.0, "kind": "live_activity", "state": "running"}),
        )
        .await;
    assert_eq!(r.status(), 400);
}

#[tokio::test]
async fn unknown_and_malformed() {
    let s = start("").await;
    let r = s.wake("AAAAAAAAAAAAAAAAAAAAAAAAAA").await;
    assert_eq!(r.status(), 404);
    assert_eq!(error_code(r).await, ErrorCode::NotFound);
    let r = s.wake("../../etc/passwd").await;
    assert_eq!(r.status(), 404);
    let r = s.post("/connect/v1/push/wake", json!({"nope": 1})).await;
    assert_eq!(r.status(), 400);
    let r = s
        .post(
            "/connect/v1/push/register",
            json!({"platform": "apns", "token": "xyz", "topic": TOPIC}),
        )
        .await;
    assert_eq!(r.status(), 400);
    assert_eq!(
        r.json::<ErrorBody>().await.unwrap().error.param.as_deref(),
        Some("token")
    );
    // oversized bodies are cut off before parsing
    let big = "a".repeat(64 * 1024);
    let r = s
        .post(
            "/connect/v1/push/register",
            json!({"platform": "apns", "token": big, "topic": TOPIC}),
        )
        .await;
    assert_eq!(r.status(), 413);
}

#[tokio::test]
async fn only_the_issuer_can_confirm_legacy_unregistration() {
    use nurvoice_connect::store::handle_key;
    use nurvoice_proto::connect::PushHandle;

    // Same deterministic CryptoKit vector as the iOS tests (nonce 00..0b).
    let handle = PushHandle("A".repeat(26));
    let sealed = "BvRpyXwU6Ex0hTu5aqeTBQABAgMEBQYHCAkKC8xrAuUxf6FSv1CoasatL766c9md34ZULdRuKJ+DQMF2UH10IYjHNQZtpg==";
    let wrong = "BvRpyXwU6Ex0hTu5aqeTBQABAgMEBQYHCAkKC89oAeYyfKJRvFOracWuLL25cNqe3IVXLtdt+mVQk7fPPcYijpIOeXijqQ==";
    let s = start("").await;
    let other = start("").await;
    let old = s.register(&token(8)).await;
    rusqlite::Connection::open(s.dir.path().join("connect.sqlite"))
        .unwrap()
        .execute(
            "UPDATE handles SET key = ?1 WHERE key = ?2",
            [handle_key(&handle), handle_key(&old.handle)],
        )
        .unwrap();
    let new = s.register(&token(8)).await;
    let del = |server: &Server, packet: &str| {
        server.client.delete(format!("{}/connect/v1/push/register", server.base))
            .header("authorization", format!("LegacyPushV1 {packet}"))
            .send()
    };
    assert_eq!(del(&other, sealed).await.unwrap().status(), 404);
    assert_eq!(del(&s, wrong).await.unwrap().status(), 404);
    assert_eq!(del(&s, &sealed[..20]).await.unwrap().status(), 404);
    assert_eq!(s.wake(&handle.0).await.status(), 200);
    let r = del(&s, sealed).await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.text().await.unwrap(), "BzT8UvhI7F/JsczSf0vwaw59CsJCeA2DyKrCDA/xfSo=");
    assert_eq!(s.wake(&handle.0).await.status(), 404);
    assert_eq!(del(&s, sealed).await.unwrap().status(), 404);
    assert_eq!(s.wake(&new.handle.0).await.status(), 200);
}

#[tokio::test]
async fn unregister_and_previous() {
    let s = start("").await;
    let a = s.register(&token(2)).await;
    // token rotation with the old handle as proof keeps the handle
    let r = s
        .post(
            "/connect/v1/push/register",
            json!({"platform": "apns_sandbox", "token": token(3), "topic": TOPIC, "previous": a.handle}),
        )
        .await;
    let b: PushRegistered = r.json().await.unwrap();
    assert_eq!(a.handle, b.handle);

    let del = |h: &str| {
        s.client
            .delete(format!("{}/connect/v1/push/register", s.base))
            .bearer_auth(h)
            .send()
    };
    assert_eq!(del(&a.handle.0).await.unwrap().status(), 204);
    assert_eq!(del(&a.handle.0).await.unwrap().status(), 404);
    assert_eq!(s.wake(&a.handle.0).await.status(), 404);
    let r = s
        .client
        .delete(format!("{}/connect/v1/push/register", s.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
}

#[tokio::test]
async fn per_handle_throttling() {
    let s = start("[push]\nlimit_per_hour = 2\nburst = 2").await;
    let reg = s.register(&token(4)).await;
    let other = s.register(&token(5)).await;
    assert_eq!(reg.limit_per_hour, 2);
    assert_eq!(s.wake(&reg.handle.0).await.status(), 200);
    assert_eq!(s.wake(&reg.handle.0).await.status(), 200);
    let r = s.wake(&reg.handle.0).await;
    assert_eq!(r.status(), 429);
    let retry: u32 = r.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    // one wake every 30 minutes
    assert!((1700..=1800).contains(&retry), "{retry}");
    assert_eq!(error_code(r).await, ErrorCode::RateLimited);
    // another handle has its own budget
    assert_eq!(s.wake(&other.handle.0).await.status(), 200);
}

#[tokio::test]
async fn per_ip_throttling() {
    let s = start("[limits]\nper_ip_per_minute = 1\nper_ip_burst = 3").await;
    for _ in 0..3 {
        assert_eq!(s.wake("AAAAAAAAAAAAAAAAAAAAAAAAAA").await.status(), 404);
    }
    let r = s.wake("AAAAAAAAAAAAAAAAAAAAAAAAAA").await;
    assert_eq!(r.status(), 429);
    assert!(r.headers().contains_key("retry-after"));
    // health is not counted, so monitoring cannot lock anybody out
    assert_eq!(
        reqwest::get(format!("{}/health", s.base))
            .await
            .unwrap()
            .status(),
        200
    );
}

#[tokio::test]
async fn registrations_per_ip() {
    let s = start("[push]\nregister_per_ip_per_hour = 2").await;
    s.register(&token(6)).await;
    s.register(&token(7)).await;
    let r = s
        .post(
            "/connect/v1/push/register",
            json!({"platform": "apns", "token": token(8), "topic": TOPIC}),
        )
        .await;
    assert_eq!(r.status(), 429);
}

#[tokio::test]
async fn forwarded_for_buckets_only_when_trusted() {
    const LIMITS: &str = "[limits]\nper_ip_per_minute = 1\nper_ip_burst = 1";
    async fn wake_from(s: &Server, ip: &str) -> u16 {
        s.client
            .post(format!("{}/connect/v1/push/wake", s.base))
            .header("x-forwarded-for", ip)
            .json(&json!({"handle": "AAAAAAAAAAAAAAAAAAAAAAAAAA", "kind": "background"}))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }
    // the test client connects from 127.0.0.1, here the trusted proxy
    let s = start(&format!(
        "trust_forwarded_for = true\ntrusted_proxies = [\"127.0.0.1/32\"]\n{LIMITS}"
    ))
    .await;
    assert_eq!(wake_from(&s, "192.0.2.10").await, 404);
    assert_eq!(wake_from(&s, "192.0.2.10").await, 429);
    assert_eq!(wake_from(&s, "192.0.2.11").await, 404);

    // a caller that is not a listed proxy cannot choose its own bucket
    let s = start(&format!(
        "trust_forwarded_for = true\ntrusted_proxies = [\"10.212.41.0/28\"]\n{LIMITS}"
    ))
    .await;
    assert_eq!(wake_from(&s, "192.0.2.10").await, 404);
    assert_eq!(wake_from(&s, "192.0.2.11").await, 429);
}

#[tokio::test]
async fn handle_reveals_nothing_about_the_token() {
    let s = start("").await;
    let t = token(0xab);
    let a = s.register(&t).await.handle.0;
    let b = s.register(&t).await.handle.0;
    // random, not derived: the same token gets a different handle each time
    assert_ne!(a, b);
    for h in [&a, &b] {
        assert_eq!(h.len(), 26);
        assert!(
            h.bytes()
                .all(|c| c.is_ascii_uppercase() || (b'2'..=b'7').contains(&c))
        );
        let decoded = nurvoice_proto::base32::decode(h).unwrap();
        assert_eq!(decoded.len(), 16);
        assert!(!t.contains(&h.to_ascii_lowercase()));
        // no 4-byte run of the token turns up in the handle bytes
        let token_bytes: Vec<u8> = (0..t.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&t[i..i + 2], 16).unwrap())
            .collect();
        assert!(
            !decoded
                .windows(4)
                .any(|w| token_bytes.windows(4).any(|x| x == w))
        );
    }
    // without a proven app the earlier handle stays (see
    // token_holder_cannot_drop_handles)
    assert_eq!(s.wake(&a).await.status(), 200);
    // the database keeps no handle in clear
    let db = std::fs::read(s.dir.path().join("connect.sqlite")).unwrap_or_default();
    let wal = std::fs::read(s.dir.path().join("connect.sqlite-wal")).unwrap_or_default();
    for bytes in [db, wal] {
        assert!(!bytes.windows(b.len()).any(|w| w == b.as_bytes()));
    }
}

#[tokio::test]
async fn attestation_required() {
    let s =
        start("[attest]\nmode = \"require\"\napp_ids = [\"TEAMID1234.app.example.voice\"]").await;
    let r = s
        .post(
            "/connect/v1/push/register",
            json!({"platform": "apns", "token": token(9), "topic": TOPIC}),
        )
        .await;
    assert_eq!(r.status(), 403);
    let r = s
        .post(
            "/connect/v1/push/register",
            json!({"platform": "apns", "token": token(9), "topic": TOPIC, "attestation": "bm8="}),
        )
        .await;
    assert_eq!(r.status(), 403);
    // mode log only watches
    let s = start("[attest]\nmode = \"log\"\napp_ids = [\"TEAMID1234.app.example.voice\"]").await;
    s.register(&token(9)).await;
}

/// Accepts exactly the attestation "ok".
struct FakeAttest;

impl AttestationVerifier for FakeAttest {
    fn verify(&self, a: &str, _token: &str, _topic: &str, _now: i64) -> Result<(), String> {
        (a == "ok").then_some(()).ok_or_else(|| "not ok".into())
    }
}

#[tokio::test]
async fn token_holder_cannot_drop_handles() {
    let s = start_with(
        "[attest]\nmode = \"log\"\napp_ids = [\"TEAMID1234.app.example.voice\"]",
        |state| {
            let push = Arc::get_mut(state.push.as_mut().unwrap()).unwrap();
            push.attest = Some(Box::new(FakeAttest));
        },
    )
    .await;
    let register = |attestation: Option<&'static str>| {
        let mut body = json!({"platform": "apns", "token": token(14), "topic": TOPIC});
        if let Some(a) = attestation {
            body["attestation"] = json!(a);
        }
        s.post("/connect/v1/push/register", body)
    };
    let handle = |r: reqwest::Response| async move {
        assert_eq!(r.status(), 200);
        r.json::<PushRegistered>().await.unwrap().handle.0
    };
    let app = handle(register(Some("ok")).await).await;
    // someone who learned the token, unattested (or with a forged
    // attestation): gets a handle, but the app's handle survives
    let stranger = handle(register(None).await).await;
    let forged = handle(register(Some("forged")).await).await;
    for h in [&app, &stranger, &forged] {
        assert_eq!(s.wake(h).await.status(), 200);
    }
    // the attested app itself (after a re-install) does clean up
    let fresh = handle(register(Some("ok")).await).await;
    for h in [&app, &stranger, &forged] {
        assert_eq!(s.wake(h).await.status(), 404);
    }
    assert_eq!(s.wake(&fresh).await.status(), 200);
}

#[tokio::test]
async fn topics_allowlist() {
    let s = start("[push]\ntopics = [\"app.example.voice\"]").await;
    s.register(&token(10)).await;
    let r = s
        .post(
            "/connect/v1/push/register",
            json!({"platform": "apns", "token": token(10), "topic": "app.example.other"}),
        )
        .await;
    assert_eq!(r.status(), 403);
}

const ACTIVITY: &str = "/connect/v1/push/activity";
const JOB: &str = "0192f1e4-7a3b-7c00-8000-000000000001";

async fn capture_activity(
    config: &str,
) -> (Server, tokio::sync::mpsc::UnboundedReceiver<PushMessage>) {
    use tokio::sync::mpsc;
    struct Capture(mpsc::UnboundedSender<PushMessage>);
    impl PushSender for Capture {
        fn send<'a>(&'a self, msg: &'a PushMessage, _: &'a str) -> SendFuture<'a> {
            self.0.send(msg.clone()).unwrap();
            Box::pin(async move {
                if msg.push_type == "liveactivity" && msg.token == token(3) {
                    SendOutcome::Gone
                } else {
                    SendOutcome::Delivered
                }
            })
        }
        fn enabled(&self) -> bool {
            true
        }
    }
    let (tx, rx) = mpsc::unbounded_channel();
    let s = start_with(config, |state| {
        Arc::get_mut(state.push.as_mut().unwrap()).unwrap().sender = Box::new(Capture(tx));
    })
    .await;
    (s, rx)
}

fn binding(handle: &str, device: u8, activity: u8) -> Value {
    json!({"handle": handle, "device_token": token(device), "activity_token": token(activity), "jobs": [JOB]})
}

#[tokio::test]
async fn activity_capacity_is_retryable_and_unregister_frees_the_slot() {
    let s = start("[limits]\nmax_tracked = 1").await;
    let a = s.register(&token(1)).await.handle.0;
    let b = s.register(&token(2)).await.handle.0;
    assert_eq!(s.post(ACTIVITY, binding(&a, 1, 3)).await.status(), 204);
    let full = s.post(ACTIVITY, binding(&b, 2, 4)).await;
    assert_eq!(full.status(), 503);
    assert_eq!(full.headers()["retry-after"], "60");
    assert_eq!(error_code(full).await, ErrorCode::Busy);
    let deleted = s
        .client
        .delete(format!("{}/connect/v1/push/register", s.base))
        .bearer_auth(&a)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 204);
    assert_eq!(s.post(ACTIVITY, binding(&b, 2, 4)).await.status(), 204);
}

#[tokio::test]
async fn attested_replacement_frees_activity_capacity() {
    let s = start_with(
        "[limits]\nmax_tracked = 1\n[attest]\nmode = \"log\"\napp_ids = [\"TEAMID1234.app.example.voice\"]",
        |state| Arc::get_mut(state.push.as_mut().unwrap()).unwrap().attest = Some(Box::new(FakeAttest)),
    ).await;
    let old = s.register(&token(14)).await.handle.0;
    assert_eq!(s.post(ACTIVITY, binding(&old, 14, 3)).await.status(), 204);
    let r = s.post("/connect/v1/push/register", json!({
        "platform": "apns", "token": token(14), "topic": TOPIC, "attestation": "ok"
    })).await;
    let fresh = r.json::<PushRegistered>().await.unwrap().handle.0;
    assert_eq!(s.post(ACTIVITY, binding(&old, 14, 3)).await.status(), 404);
    assert_eq!(s.post(ACTIVITY, binding(&fresh, 14, 4)).await.status(), 204);
}

#[tokio::test]
async fn oversized_bindings_do_not_store_or_send() {
    let (s, mut rx) = capture_activity("[limits]\nmax_tracked = 1").await;
    let a = s.register(&token(1)).await.handle.0;
    let b = s.register(&token(2)).await.handle.0;
    let mut body = binding(&a, 1, 3);
    body["activity_token"] = json!("ab".repeat(201));
    assert_eq!(s.post(ACTIVITY, body).await.status(), 400);
    let mut body = binding(&a, 1, 3);
    body["jobs"] = json!(vec![JOB; 33]);
    assert_eq!(s.post(ACTIVITY, body).await.status(), 400);
    let mut body = binding(&a, 1, 3);
    body["padding"] = json!("x".repeat(16 * 1024));
    assert_eq!(s.post(ACTIVITY, body).await.status(), 413);
    assert_eq!(s.post(ACTIVITY, binding(&b, 2, 4)).await.status(), 204);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn failed_completion_survives_gone_and_sends_once_per_token_across_handles() {
    use tokio::time::{Duration, timeout};
    let (s, mut rx) = capture_activity("").await;
    let a = s.register(&token(1)).await.handle.0;
    let b = s.register(&token(2)).await.handle.0;
    let failed =
        |handle: &str| json!({"handle": handle, "kind": "alert", "key": "job_failed", "job": JOB});
    assert_eq!(
        s.post("/connect/v1/push/wake", failed(&a)).await.status(),
        200
    );
    assert_eq!(rx.recv().await.unwrap().push_type, "alert");
    for id in [3, 4] {
        assert_eq!(s.post(ACTIVITY, binding(&a, 1, id)).await.status(), 204);
        let msg = timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(msg.token, token(id));
        assert_eq!(msg.push_type, "liveactivity");
        assert_eq!(msg.priority, 10);
        let aps = &msg.payload["aps"];
        assert_eq!(aps["event"], "end");
        assert_eq!(aps["content-state"], json!({"state": "failed"}));
        assert_eq!(
            aps["dismissal-date"],
            aps["timestamp"].as_u64().unwrap() + 900
        );
        assert!(aps.get("alert").is_none());
        assert!(aps.get("sound").is_none());
    }
    for id in [4, 3, 4] {
        assert_eq!(s.post(ACTIVITY, binding(&a, 1, id)).await.status(), 204);
    }
    assert_eq!(s.post(ACTIVITY, binding(&a, 1, 5)).await.status(), 204);
    let third = timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
    assert_eq!(third.token, token(5));
    let limited = s.post(ACTIVITY, binding(&a, 1, 6)).await;
    assert_eq!(limited.status(), 429);
    assert!(limited.headers().contains_key("retry-after"));
    assert_eq!(s.post(ACTIVITY, binding(&a, 1, 4)).await.status(), 204);
    assert_eq!(s.post(ACTIVITY, binding(&b, 2, 4)).await.status(), 204);
    for handle in [&a, &b] {
        assert_eq!(
            s.post("/connect/v1/push/wake", failed(handle))
                .await
                .status(),
            200
        );
        assert_eq!(rx.recv().await.unwrap().push_type, "alert");
    }
    assert!(
        timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn activity_end_is_separate_from_the_device_alert() {
    use tokio::time::{Duration, timeout};
    let (s, mut rx) = capture_activity("").await;
    let handle = s.register(&token(1)).await.handle.0;
    let job = JOB;
    let path = ACTIVITY;
    let mut binding = json!({"handle": handle, "device_token": token(2),
                             "activity_token": token(3), "jobs": [job]});
    assert_eq!(s.post(path, binding.clone()).await.status(), 404);
    binding["device_token"] = json!(token(1));
    assert_eq!(s.post(path, binding.clone()).await.status(), 204);
    let alert = json!({"handle": handle, "kind": "alert", "key": "transcript_ready",
                       "job": job, "collapse_id": job});
    assert_eq!(s.post("/connect/v1/push/wake", alert).await.status(), 200);
    let mut sent = Vec::new();
    for _ in 0..2 {
        sent.push(timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap());
    }
    sent.sort_by_key(|msg| msg.push_type);
    assert_eq!(sent[0].push_type, "alert");
    assert_eq!(sent[0].collapse_id.as_deref(), Some(job));
    assert_eq!(sent[0].token, token(1));
    let end = &sent[1];
    assert_eq!(end.push_type, "liveactivity");
    assert_eq!(end.token, token(3));
    assert!(end.sandbox);
    assert_eq!(end.topic, format!("{TOPIC}.push-type.liveactivity"));
    assert_eq!(end.payload["aps"]["event"], "end");
    assert_eq!(end.payload["aps"]["content-state"], json!({"state": "done"}));
    assert!(end.payload["aps"].get("alert").is_none());
    assert_eq!(s.wake(&handle).await.status(), 200);
    assert_eq!(rx.recv().await.unwrap().push_type, "background");
    binding["jobs"] = json!([]);
    assert_eq!(s.post(path, binding).await.status(), 400);
}

/// Stands in for APNs: counts sends and answers with a fixed outcome.
struct FakeApns {
    outcome: SendOutcome,
    sent: Arc<AtomicUsize>,
}

impl PushSender for FakeApns {
    fn send<'a>(&'a self, msg: &'a PushMessage, _tag: &'a str) -> SendFuture<'a> {
        assert_eq!(msg.payload["aps"], json!({"content-available": 1}));
        self.sent.fetch_add(1, Ordering::SeqCst);
        let o = self.outcome.clone();
        Box::pin(async move { o })
    }
    fn enabled(&self) -> bool {
        true
    }
}

fn with_fake(outcome: SendOutcome, sent: Arc<AtomicUsize>) -> impl FnOnce(&mut AppState) {
    move |state| {
        let push = Arc::get_mut(state.push.as_mut().unwrap()).unwrap();
        push.sender = Box::new(FakeApns { outcome, sent });
    }
}

#[tokio::test]
async fn delivered_and_gone() {
    let sent = Arc::new(AtomicUsize::new(0));
    let s = start_with("", with_fake(SendOutcome::Delivered, sent.clone())).await;
    let reg = s.register(&token(11)).await;
    let r = s.wake(&reg.handle.0).await;
    assert_eq!(
        r.json::<WakeResult>().await.unwrap(),
        WakeResult { delivered: true }
    );
    assert_eq!(sent.load(Ordering::SeqCst), 1);

    // APNs says the token is gone: the handle goes, the node hears not_found
    let s = start_with("[limits]\nmax_tracked = 1", with_fake(SendOutcome::Gone, sent.clone())).await;
    let reg = s.register(&token(12)).await;
    assert_eq!(s.post(ACTIVITY, binding(&reg.handle.0, 12, 3)).await.status(), 204);
    let r = s.wake(&reg.handle.0).await;
    assert_eq!(r.status(), 404);
    assert_eq!(s.wake(&reg.handle.0).await.status(), 404);
    assert_eq!(
        sent.load(Ordering::SeqCst),
        2,
        "the second wake never reaches APNs"
    );

    let fresh = s.register(&token(13)).await;
    assert_eq!(s.post(ACTIVITY, binding(&fresh.handle.0, 13, 4)).await.status(), 204);

    let s = start_with("", with_fake(SendOutcome::Failed("x".into()), sent.clone())).await;
    let reg = s.register(&token(13)).await;
    let r = s.wake(&reg.handle.0).await;
    assert_eq!(r.status(), 503);
    assert!(r.headers().contains_key("retry-after"));
}

#[tokio::test]
async fn push_can_be_switched_off() {
    let s = start("[push]\nenabled = false").await;
    let r = s
        .post(
            "/connect/v1/push/register",
            json!({"platform": "apns", "token": token(1), "topic": TOPIC}),
        )
        .await;
    assert_eq!(r.status(), 404);
}

#[tokio::test]
async fn the_gate_is_off_without_its_section() {
    let s = start("").await;
    assert_eq!(s.post("/connect/v1/grant", json!({})).await.status(), 404);
    assert_eq!(s.post("/connect/v1/grant/forget", json!({})).await.status(), 404);
    let r = s.client.get(format!("{}/connect/v1/grant/key", s.base)).send().await.unwrap();
    assert_eq!(r.status(), 404);
    let h: Value = s.client.get(format!("{}/health", s.base)).send().await.unwrap().json().await.unwrap();
    assert_eq!(h["gate"], false);
}

#[tokio::test]
async fn the_gate_publishes_its_key_and_refuses_bad_requests() {
    let s = start(
        "[gate]\nteam_id = \"TEAMID1234\"\nbundle_id = \"app.example.voice\"\nnot_before = 1700000000",
    )
    .await;
    let get = || s.client.get(format!("{}/connect/v1/grant/key", s.base)).send();
    let key: nurvoice_proto::grant::GateKey = get().await.unwrap().json().await.unwrap();
    assert_eq!(key.v, 1);
    assert_eq!(key.key.len(), 64);
    assert_eq!(key.not_before, Some(1_700_000_000));
    let again: nurvoice_proto::grant::GateKey = get().await.unwrap().json().await.unwrap();
    assert_eq!(key, again);
    assert!(nurvoice_proto::pairing::parse_hex32(&key.key).is_some());

    let r = s
        .client
        .post(format!("{}/connect/v1/grant", s.base))
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    // well-formed, but nothing proves anything: refused as unproven, in
    // the shared error body
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let r = s
        .post(
            "/connect/v1/grant",
            json!({
                "key_id": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                "attestation": "AAAA",
                "app_transaction": "a.b.c",
                "device_key": token(1),
                "timestamp": now,
                "device_verification_id": "0a1b2c3d-0000-4000-8000-00000000aaaa",
            }),
        )
        .await;
    assert_eq!(r.status(), 401);
    let body: ErrorBody = r.json().await.unwrap();
    assert_eq!(body.error.code, ErrorCode::InvalidToken);
    // forgetting is a grant request: the same proof, here missing
    let r = s
        .client
        .post(format!("{}/connect/v1/grant/forget", s.base))
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = s
        .post(
            "/connect/v1/grant/forget",
            json!({
                "key_id": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                "assertion": "AAAA",
                "app_transaction": "a.b.c",
                "device_key": token(1),
                "timestamp": now,
                "device_verification_id": "0a1b2c3d-0000-4000-8000-00000000aaaa",
            }),
        )
        .await;
    assert_eq!(r.status(), 401);
    let h: Value = s.client.get(format!("{}/health", s.base)).send().await.unwrap().json().await.unwrap();
    assert_eq!(h["gate"], true);
}

mod bridge_owner {
    use super::*;
    use nurvoice_bridge::{KeyPair, mailbox_access};
    use nurvoice_proto::connect::{BridgeCipher, BridgeEnvelope, bridge_mailbox};
    use nurvoice_proto::endpoints::{BRIDGE_GATEWAY_KEY, BRIDGE_MAILBOX_KEY, bridge_path};
    use nurvoice_proto::pairing::{fingerprint_hex, parse_hex32};
    use reqwest::StatusCode;

    const OBJECT: &str = "0192f1e4-7a3b-7c00-8000-000000000001.upload";

    fn envelope(fill: u8) -> Vec<u8> {
        let mut b = BridgeEnvelope {
            cipher: BridgeCipher::X25519XChaCha20Poly1305,
            ephemeral_key: [7; 32],
            nonce_prefix: [9; 19],
            chunk_size: 0,
        }
        .header_bytes()
        .to_vec();
        b.extend(std::iter::repeat_n(fill, 64 + BridgeEnvelope::TAG_LEN));
        b
    }

    impl Server {
        fn as_owner(&self, r: reqwest::RequestBuilder, owner: &KeyPair, gateway: &[u8; 32]) -> reqwest::RequestBuilder {
            let proof = mailbox_access(owner, gateway).unwrap();
            r.header(BRIDGE_MAILBOX_KEY, fingerprint_hex(&owner.public()))
                .header("Authorization", format!("Bearer {}", fingerprint_hex(&proof)))
        }
    }

    /// A mailbox takes objects from anyone who knows its key, but lists,
    /// hands out and deletes them only for the holder of the secret key;
    /// a stored name is never overwritten.
    #[tokio::test]
    async fn a_mailbox_opens_only_to_its_owner() {
        let s = start("[bridge]\nenabled = true\n").await;
        let (owner, stranger) = (KeyPair::generate(), KeyPair::generate());
        let mailbox = bridge_mailbox(&owner.public());
        let object = format!("{}{}", s.base, bridge_path(&mailbox, OBJECT));
        let listing = format!("{}/connect/v1/bridge/{mailbox}", s.base);

        // a sender needs no proof, and learns the gateway's key
        let put = s.client.put(&object).body(envelope(1)).send().await.unwrap();
        assert_eq!(put.status(), StatusCode::CREATED);
        let gateway = parse_hex32(put.headers()[BRIDGE_GATEWAY_KEY].to_str().unwrap()).unwrap();

        // without proof: nothing, for listing, reading and deleting alike
        for r in [s.client.get(&listing), s.client.get(&object), s.client.delete(&object)] {
            let resp = r.send().await.unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
            assert!(resp.headers().contains_key(BRIDGE_GATEWAY_KEY));
        }
        // a proof of another key pair, also under the owner's public key
        let other = s.as_owner(s.client.get(&listing), &stranger, &gateway).send().await.unwrap();
        assert_eq!(other.status(), StatusCode::UNAUTHORIZED);
        let forged = s
            .client
            .get(&listing)
            .header(BRIDGE_MAILBOX_KEY, fingerprint_hex(&owner.public()))
            .header(
                "Authorization",
                format!("Bearer {}", fingerprint_hex(&mailbox_access(&stranger, &gateway).unwrap())),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(forged.status(), StatusCode::UNAUTHORIZED);

        // the same bytes again are fine, other bytes do not replace them
        let again = s.client.put(&object).body(envelope(1)).send().await.unwrap();
        assert_eq!(again.status(), StatusCode::CREATED);
        let other = s.client.put(&object).body(envelope(2)).send().await.unwrap();
        assert_eq!(other.status(), StatusCode::CONFLICT);

        // the owner lists, reads what was stored first, and deletes
        let list: Value = s.as_owner(s.client.get(&listing), &owner, &gateway).send().await.unwrap().json().await.unwrap();
        assert_eq!(list["objects"].as_array().unwrap().len(), 1);
        let got = s.as_owner(s.client.get(&object), &owner, &gateway).send().await.unwrap();
        assert_eq!(got.status(), StatusCode::OK);
        assert_eq!(got.bytes().await.unwrap().to_vec(), envelope(1));
        let del = s.as_owner(s.client.delete(&object), &owner, &gateway).send().await.unwrap();
        assert_eq!(del.status(), StatusCode::NO_CONTENT);
    }

    /// The switch for the time nodes and apps are updated.
    #[tokio::test]
    async fn open_mailboxes_behave_as_before() {
        let s = start("[bridge]\nenabled = true\nopen_mailboxes = true\n").await;
        let mailbox = bridge_mailbox(&KeyPair::generate().public());
        let object = format!("{}{}", s.base, bridge_path(&mailbox, OBJECT));
        assert_eq!(s.client.put(&object).body(envelope(1)).send().await.unwrap().status(), StatusCode::CREATED);
        assert_eq!(s.client.get(&object).send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(s.client.delete(&object).send().await.unwrap().status(), StatusCode::NO_CONTENT);
    }
}
