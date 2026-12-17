//! The cloud entrance: a grant from the gate instead of a token. A grant
//! makes a foreign client owned by its device key and counted by its
//! bucket; it is bound to the device key by the transport (iroh) or by a
//! signature on the request; this node's cut-off, blocklist and limits
//! apply. Without a `[cloud]` the entrance is off.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::*;
use http_body_util::BodyExt;
use nurvoice_node::cloud::{FREE_POOL_KEY, now_s};
use nurvoice_node::{AudioUsage, ClassLimit, Cloud, CloudConfig, Node, Peer, Period};
use nurvoice_proto::api::{ApiError, ErrorCode, Job};
use nurvoice_node::{BoxFuture, CancelToken, TranscribeJob, Transcriber};
use nurvoice_proto::api::TranscriptionVerbose;
use nurvoice_proto::grant::{
    AnchorKind, GRANT_VERSION, Grant, GrantClass, HEADER_DEVICE_SIG, HEADER_DEVICE_TIME, SigningKey, request_message,
    sig_hex, sign_message,
};
use nurvoice_proto::pairing::fingerprint_hex;
use tower::ServiceExt;

fn gate() -> SigningKey {
    SigningKey::from_bytes(&[9; 32])
}

fn device(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn pubkey(k: &SigningKey) -> [u8; 32] {
    k.verifying_key().to_bytes()
}

fn bucket(n: u8) -> String {
    format!("{n:02x}").repeat(32)
}

struct Mint {
    anchor: AnchorKind,
    bucket: String,
    class: GrantClass,
    processor: &'static str,
    issued_at: i64,
    expires_at: i64,
}

impl Mint {
    fn new(bucket_byte: u8) -> Self {
        let now = now_s();
        Mint {
            anchor: AnchorKind::Apple,
            bucket: bucket(bucket_byte),
            class: GrantClass::Beta,
            processor: "media",
            issued_at: now - 10,
            expires_at: now + 3600,
        }
    }
    fn bucket_id(&self) -> nurvoice_proto::grant::BucketId {
        nurvoice_proto::grant::BucketId::new(self.anchor, self.bucket.clone())
    }
    fn token(&self, device: &SigningKey) -> String {
        Grant {
            v: GRANT_VERSION,
            anchor: self.anchor,
            bucket: self.bucket.clone(),
            class: self.class,
            processor: self.processor.into(),
            device_key: fingerprint_hex(&pubkey(device)),
            issued_at: self.issued_at,
            expires_at: self.expires_at,
            receipt_hash: None,
        }
        .sign(&gate())
        .to_token()
    }
}

fn config() -> CloudConfig {
    CloudConfig::new(vec![gate().verifying_key()])
}

fn cloud_node(cfg: CloudConfig, usage: Option<Arc<AudioUsage>>, engine: Arc<Fake>) -> Node {
    let mut b = Node::builder(common::config())
        .tokens(tokens())
        .transcriber(engine)
        .cloud(Arc::new(Cloud::new(cfg)));
    if let Some(u) = usage {
        b = b.usage(u);
    }
    b.build()
}

/// How a request arrives.
#[derive(Clone)]
enum Via {
    /// An iroh stream whose remote key the transport proved.
    Iroh([u8; 32]),
    /// Plain network; the request is signed by this key (or not at all).
    Http(Option<SigningKey>),
}

struct Answer {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: bytes::Bytes,
}

impl Answer {
    fn job(&self) -> Job {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }
    fn jobs(&self) -> Vec<Job> {
        serde_json::from_slice(&self.body).unwrap()
    }
}

/// `req` with `grant` presented over `via`. `time` is what an HTTP
/// signature says the time is.
async fn send_at(node: &Node, via: &Via, grant: &str, time: i64, mut req: Request<Body>, body_len: usize) -> Answer {
    req.headers_mut()
        .insert("authorization", format!("Grant {grant}").parse().unwrap());
    req.headers_mut()
        .insert("content-length", body_len.to_string().parse().unwrap());
    match via {
        Via::Iroh(key) => {
            req.extensions_mut().insert(Peer::iroh(*key));
        }
        Via::Http(key) => {
            req.extensions_mut()
                .insert(Peer::tcp("192.0.2.178:50000".parse().unwrap()));
            if let Some(k) = key {
                let target = req.uri().path_and_query().unwrap().as_str().to_string();
                let msg = request_message(req.method().as_str(), &target, body_len as u64, time, grant);
                req.headers_mut()
                    .insert(HEADER_DEVICE_TIME, time.to_string().parse().unwrap());
                req.headers_mut()
                    .insert(HEADER_DEVICE_SIG, sig_hex(&sign_message(k, &msg)).parse().unwrap());
            }
        }
    }
    let resp = node.router().oneshot(req).await.unwrap();
    Answer {
        status: resp.status(),
        headers: resp.headers().clone(),
        body: resp.into_body().collect().await.unwrap().to_bytes(),
    }
}

async fn send(node: &Node, via: &Via, grant: &str, req: Request<Body>, body_len: usize) -> Answer {
    send_at(node, via, grant, now_s(), req, body_len).await
}

/// An async upload with the audio `text`, and its length.
fn post(text: &[u8]) -> (Request<Body>, usize) {
    let (ct, body) = multipart(&[("async", "true")], Some(text));
    let len = body.len();
    (
        Request::post("/v1/audio/transcriptions")
            .header("content-type", ct)
            .body(Body::from(body))
            .unwrap(),
        len,
    )
}

async fn upload(node: &Node, via: &Via, grant: &str, text: &[u8]) -> Answer {
    let (req, len) = post(text);
    send(node, via, grant, req, len).await
}

async fn jobs(node: &Node, via: &Via, grant: &str) -> Vec<Job> {
    send(node, via, grant, get("/v1/jobs"), 0).await.jobs()
}

fn error_code(a: &Answer) -> String {
    serde_json::from_slice::<serde_json::Value>(&a.body).unwrap()["error"]["code"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn a_grant_makes_a_foreign_client_owned_by_its_device_key() {
    let n = cloud_node(config(), None, Arc::new(Fake::default()));
    let d = device(1);
    let g = Mint::new(1).token(&d);
    let via = Via::Iroh(pubkey(&d));
    let a = upload(&n, &via, &g, b"hallo cloud").await;
    assert_eq!(a.status, StatusCode::ACCEPTED, "{}", String::from_utf8_lossy(&a.body));
    // foreign: no archive, no sync, no recordings
    let (req, len) = {
        let (ct, body) = multipart(&[("archive", "true")], Some(b"x"));
        let len = body.len();
        (Request::post("/v1/audio/transcriptions").header("content-type", ct).body(Body::from(body)).unwrap(), len)
    };
    assert_eq!(send(&n, &via, &g, req, len).await.status, StatusCode::FORBIDDEN);
    let sync = Request::post("/v1/sync").body(Body::from("{}")).unwrap();
    assert!(!send(&n, &via, &g, sync, 2).await.status.is_success());
    // the job is the device's
    assert_eq!(jobs(&n, &via, &g).await.len(), 1);
}

#[tokio::test]
async fn bucket_a_sees_and_cancels_nothing_of_bucket_b() {
    let (fake, _gate) = Fake::gated();
    let n = cloud_node(config(), None, fake.clone());
    let (da, db) = (device(1), device(2));
    let (ga, gb) = (Mint::new(1).token(&da), Mint::new(2).token(&db));
    let (va, vb) = (Via::Iroh(pubkey(&da)), Via::Iroh(pubkey(&db)));
    let job = upload(&n, &va, &ga, b"a-private").await.job();
    // B's list is empty, and the id alone gets B nothing
    assert!(jobs(&n, &vb, &gb).await.is_empty());
    let path = format!("/v1/jobs/{}", job.id);
    assert_eq!(send(&n, &vb, &gb, get(&path), 0).await.status, StatusCode::NOT_FOUND);
    let cancel = Request::delete(&path).body(Body::empty()).unwrap();
    assert_eq!(send(&n, &vb, &gb, cancel, 0).await.status, StatusCode::NOT_FOUND);
    // A still has it, running, not cancelled
    let mine = jobs(&n, &va, &ga).await;
    assert_eq!(mine.len(), 1);
    assert!(!mine[0].state.is_final(), "{:?}", mine[0].state);
    // a second device of the same bucket is another owner: it does not see it either
    let d2 = device(3);
    let g2 = Mint::new(1).token(&d2);
    assert!(jobs(&n, &Via::Iroh(pubkey(&d2)), &g2).await.is_empty());
    // A can cancel its own
    let cancel = Request::delete(&path).body(Body::empty()).unwrap();
    assert_eq!(send(&n, &va, &ga, cancel, 0).await.status, StatusCode::OK);
}

#[tokio::test]
async fn an_expired_grant_is_refused() {
    let n = cloud_node(config(), None, Arc::new(Fake::default()));
    let d = device(1);
    let now = now_s();
    let g = Mint {
        issued_at: now - 7200,
        expires_at: now - 3600,
        ..Mint::new(1)
    }
    .token(&d);
    let a = upload(&n, &Via::Iroh(pubkey(&d)), &g, b"x").await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    assert!(String::from_utf8_lossy(&a.body).contains("expired"));
}

#[tokio::test]
async fn the_nodes_cut_off_and_blocklist_refuse_grants() {
    let d = device(1);
    let via = Via::Iroh(pubkey(&d));
    let now = now_s();
    // not_before: everything issued before is void, newer is fine
    let n = cloud_node(
        CloudConfig {
            not_before: now - 5,
            ..config()
        },
        None,
        Arc::new(Fake::default()),
    );
    let old = Mint::new(1).token(&d); // issued at now - 10
    assert_eq!(upload(&n, &via, &old, b"x").await.status, StatusCode::UNAUTHORIZED);
    let fresh = Mint {
        issued_at: now,
        ..Mint::new(1)
    }
    .token(&d);
    assert_eq!(upload(&n, &via, &fresh, b"x").await.status, StatusCode::ACCEPTED);

    // the blocklist: anchor:prefix of the bucket
    let n = cloud_node(
        CloudConfig {
            blocked: vec![(AnchorKind::Apple, bucket(1)[..8].to_string())],
            ..config()
        },
        None,
        Arc::new(Fake::default()),
    );
    let blocked = Mint::new(1).token(&d);
    assert_eq!(upload(&n, &via, &blocked, b"x").await.status, StatusCode::FORBIDDEN);
    // another bucket is not blocked, and the same identifier under another
    // anchor is another bucket
    let other = Mint::new(2).token(&d);
    assert_eq!(upload(&n, &via, &other, b"x").await.status, StatusCode::ACCEPTED);
    let google = Mint {
        anchor: AnchorKind::Google,
        ..Mint::new(1)
    }
    .token(&d);
    assert_eq!(upload(&n, &via, &google, b"x").await.status, StatusCode::ACCEPTED);
    // a class this node does not serve is refused, a key it does not trust too
    let paid = Mint {
        class: GrantClass::Pack,
        ..Mint::new(3)
    }
    .token(&d);
    assert_eq!(upload(&n, &via, &paid, b"x").await.status, StatusCode::FORBIDDEN);
    let mut forged = Mint::new(4).token(&d);
    forged.push('A');
    assert_eq!(upload(&n, &via, &forged, b"x").await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_grant_for_key_x_is_worth_nothing_with_key_y() {
    let n = cloud_node(config(), None, Arc::new(Fake::default()));
    let (x, y) = (device(1), device(2));
    let g = Mint::new(1).token(&x);
    // over iroh: the transport's key is the proof
    assert_eq!(
        upload(&n, &Via::Iroh(pubkey(&y)), &g, b"x").await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(upload(&n, &Via::Iroh(pubkey(&x)), &g, b"x").await.status, StatusCode::ACCEPTED);
    // over plain HTTP: the request must be signed by X
    let (req, len) = post(b"x");
    assert_eq!(
        send(&n, &Via::Http(None), &g, req, len).await.status,
        StatusCode::UNAUTHORIZED,
        "a grant alone, unsigned"
    );
    let (req, len) = post(b"x");
    assert_eq!(
        send(&n, &Via::Http(Some(y.clone())), &g, req, len).await.status,
        StatusCode::UNAUTHORIZED,
        "signed by Y"
    );
    let (req, len) = post(b"x");
    assert_eq!(
        send(&n, &Via::Http(Some(x.clone())), &g, req, len).await.status,
        StatusCode::ACCEPTED,
        "signed by X"
    );
    // the five-minute window
    let (req, len) = post(b"x");
    assert_eq!(
        send_at(&n, &Via::Http(Some(x.clone())), &g, now_s() - 600, req, len).await.status,
        StatusCode::UNAUTHORIZED,
        "a signature from ten minutes ago"
    );
    // the signature covers the target and the grant: X's signature for one
    // path does not open another, and does not carry over to another grant
    let g2 = Mint::new(2).token(&x);
    let mut req = Request::get("/v1/jobs").body(Body::empty()).unwrap();
    let msg = request_message("GET", "/v1/jobs", 0, now_s(), &g);
    req.headers_mut().insert(HEADER_DEVICE_TIME, now_s().to_string().parse().unwrap());
    req.headers_mut().insert(HEADER_DEVICE_SIG, sig_hex(&sign_message(&x, &msg)).parse().unwrap());
    req.headers_mut().insert("authorization", format!("Grant {g2}").parse().unwrap());
    req.extensions_mut().insert(Peer::tcp("192.0.2.178:50000".parse().unwrap()));
    assert_eq!(n.router().oneshot(req).await.unwrap().status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_nodes_without_cloud_section_refuse_grants() {
    let n = Node::builder(common::config())
        .tokens(tokens())
        .transcriber(Arc::new(Fake::default()))
        .build();
    let d = device(1);
    let g = Mint::new(1).token(&d);
    assert_eq!(
        upload(&n, &Via::Iroh(pubkey(&d)), &g, b"x").await.status,
        StatusCode::UNAUTHORIZED
    );
}

/// Counts jobs against the bucket: two jobs of 1.5 s each use up a limit of
/// 3 s, whichever of the bucket's devices sent them; the same identifier
/// under another anchor has a day of its own.
#[tokio::test]
async fn allowances_are_counted_per_bucket_and_anchor() {
    let n = cloud_node(
        CloudConfig {
            beta: ClassLimit::per_day(3, 4),
            ..config()
        },
        None,
        Arc::new(Fake::default()),
    );
    let (d1, d2) = (device(1), device(2));
    let (g1, g2) = (Mint::new(1).token(&d1), Mint::new(1).token(&d2));
    let (v1, v2) = (Via::Iroh(pubkey(&d1)), Via::Iroh(pubkey(&d2)));
    for _ in 0..2 {
        let j = upload(&n, &v1, &g1, b"x").await.job();
        let r = send(&n, &v1, &g1, get(&format!("/v1/jobs/{}?wait=5", j.id)), 0).await;
        assert_eq!(r.job().state, nurvoice_proto::api::JobState::Done);
        // each of them is a new job: vary the audio so the ids differ
        assert!(!j.id.to_string().is_empty());
        tokio::task::yield_now().await;
    }
    // used up for the bucket, on its other device as well
    let a = upload(&n, &v2, &g2, b"y").await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS, "{}", String::from_utf8_lossy(&a.body));
    // the same identifier under another anchor is another bucket
    let google = Mint {
        anchor: AnchorKind::Google,
        ..Mint::new(1)
    }
    .token(&d2);
    assert_eq!(upload(&n, &v2, &google, b"y").await.status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn a_used_up_global_budget_makes_jobs_wait_instead_of_failing() {
    let usage = Arc::new(AudioUsage::in_memory());
    let n = cloud_node(
        CloudConfig {
            free_secs_per_day: Some(3),
            ..config()
        },
        Some(usage.clone()),
        Arc::new(Fake::default()),
    );
    let run = |seed: u8, bucket_byte: u8, text: &'static [u8]| {
        let n = n.clone();
        async move {
            let d = device(seed);
            let g = Mint::new(bucket_byte).token(&d);
            let via = Via::Iroh(pubkey(&d));
            let a = upload(&n, &via, &g, text).await;
            if a.status == StatusCode::ACCEPTED {
                let j = a.job();
                send(&n, &via, &g, get(&format!("/v1/jobs/{}?wait=5", j.id)), 0).await;
            }
            (a, via, g)
        }
    };
    // two buckets use the 3 s of the day
    assert_eq!(run(1, 1, b"eins").await.0.status, StatusCode::ACCEPTED);
    assert_eq!(run(2, 2, b"zwei").await.0.status, StatusCode::ACCEPTED);
    // a third bucket's job waits: 429 with the time until the next day, and
    // no failed job is left behind
    let (a, via, g) = run(3, 3, b"drei").await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS, "{}", String::from_utf8_lossy(&a.body));
    assert_eq!(error_code(&a), "rate_limited");
    let retry: u64 = a.headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((1..=86_400).contains(&retry), "{retry}");
    assert!(jobs(&n, &via, &g).await.is_empty(), "nothing failed, nothing queued");
    // budget freed (a new day): the same upload goes through
    usage.forget(FREE_POOL_KEY);
    assert_eq!(run(3, 3, b"drei").await.0.status, StatusCode::ACCEPTED);
}

#[cfg(feature = "net")]
#[test]
fn the_device_key_is_the_iroh_key() {
    use nurvoice_net::Peer as NetPeer;
    let seed = [5u8; 32];
    let id = nurvoice_net::iroh::SecretKey::from_bytes(&seed).public();
    // the grant's device key is the Ed25519 key of the device's iroh key
    assert_eq!(pubkey(&SigningKey::from_bytes(&seed)), *id.as_bytes());
    let peer = Peer::from(&NetPeer::Iroh(id));
    assert_eq!(peer.key, Some(*id.as_bytes()));
    assert!(!peer.local);
    assert_eq!(Peer::from(&NetPeer::Unix).key, None);
    assert_eq!(Peer::from(&NetPeer::Tcp("127.0.0.1:1".parse().unwrap())).key, None);
}

/// An engine that knows the length before it transcribes: one second per
/// byte of the upload.
struct Metered;

impl Transcriber for Metered {
    fn transcribe<'a>(
        &'a self,
        job: &'a TranscribeJob,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Box::pin(async move {
            let secs = job.audio.bytes.len() as f64;
            job.charge_audio(secs)?;
            Ok(TranscriptionVerbose {
                duration: secs,
                ..heard("ok")
            })
        })
    }
}

/// Audio longer than the rest of the bucket's day, but short enough for a
/// whole day, waits for the next day (429 with `Retry-After`, nothing is
/// left behind); audio longer than a whole day's allowance still fails.
#[tokio::test]
async fn a_job_longer_than_the_days_rest_waits_instead_of_failing() {
    let usage = Arc::new(AudioUsage::in_memory());
    let mut b = Node::builder(common::config())
        .tokens(tokens())
        .transcriber(Arc::new(Metered))
        .cloud(Arc::new(Cloud::new(CloudConfig {
            beta: ClassLimit::per_day(10, 4),
            ..config()
        })));
    b = b.usage(usage.clone());
    let n = b.build();
    let d = device(1);
    let (g, via) = (Mint::new(1).token(&d), Via::Iroh(pubkey(&d)));
    let wait = |j: Job| {
        let (n, via, g) = (n.clone(), via.clone(), g.clone());
        async move { send(&n, &via, &g, get(&format!("/v1/jobs/{}?wait=5", j.id)), 0).await }
    };

    // never fits a day (another bucket: the refused attempt uses up the
    // day of its own): a failed job, no retry time
    let d2 = device(2);
    let (g2, via2) = (Mint::new(2).token(&d2), Via::Iroh(pubkey(&d2)));
    let long = upload(&n, &via2, &g2, &[b'a'; 11]).await;
    assert_eq!(long.status, StatusCode::ACCEPTED);
    let r = send(&n, &via2, &g2, get(&format!("/v1/jobs/{}?wait=5", long.job().id)), 0).await;
    assert_eq!(r.status, StatusCode::OK, "{}", String::from_utf8_lossy(&r.body));
    let failed = r.job();
    assert_eq!(failed.state, nurvoice_proto::api::JobState::Failed);
    let e = failed.error.unwrap();
    assert_eq!((e.code, e.retry_after_s), (ErrorCode::RateLimited, None));

    // fits the day, not its rest: waits
    let done = upload(&n, &via, &g, &[b'b'; 6]).await;
    assert_eq!(wait(done.job()).await.job().state, nurvoice_proto::api::JobState::Done);
    let again = upload(&n, &via, &g, &[b'c'; 6]).await;
    assert_eq!(again.status, StatusCode::ACCEPTED);
    let r = wait(again.job()).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(error_code(&r), "rate_limited");
    let retry: u64 = r.headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((1..=86_400).contains(&retry), "{retry}");
    assert!(
        jobs(&n, &via, &g).await.iter().all(|j| j.state != nurvoice_proto::api::JobState::Failed),
        "no failed job is left behind for it"
    );
    // a new day: the same audio goes through
    usage.forget(&nurvoice_node::cloud::quota_key(&[0; 32], &Mint::new(1).bucket_id()));
    let ok = upload(&n, &via, &g, &[b'c'; 6]).await;
    assert_eq!(wait(ok.job()).await.job().state, nurvoice_proto::api::JobState::Done);
}

/// The ledger file names a bucket by its label and a short hash, never by
/// the bucket id a gate's records could be matched with; two buckets (and
/// two anchors) stay apart.
#[tokio::test]
async fn the_usage_file_holds_no_bucket_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("usage.json");
    let usage = Arc::new(AudioUsage::open(&path));
    let n = cloud_node(config(), Some(usage.clone()), Arc::new(Fake::default()));
    let d = device(1);
    let (via, id) = (Via::Iroh(pubkey(&d)), Mint::new(0xab));
    let g = id.token(&d);
    let j = upload(&n, &via, &g, b"x").await.job();
    send(&n, &via, &g, get(&format!("/v1/jobs/{}?wait=5", j.id)), 0).await;
    let key = nurvoice_node::cloud::quota_key(&[0; 32], &id.bucket_id());
    assert!(key.starts_with("cloud/apple:abababab-"), "{key}");
    assert_eq!(key.len(), "cloud/apple:abababab-".len() + 16);
    let mut text = String::new();
    for _ in 0..100 {
        text = std::fs::read_to_string(&path).unwrap_or_default();
        if text.contains(&key) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(text.contains(&key), "{text}");
    assert!(!text.contains(&bucket(0xab)), "{text}");
    let other = nurvoice_node::cloud::quota_key(&[0; 32], &Mint { anchor: AnchorKind::Google, ..Mint::new(0xab) }.bucket_id());
    let second = nurvoice_node::cloud::quota_key(&[0; 32], &Mint::new(0xac).bucket_id());
    assert!(key != other && key != second && other != second);
}

// --- P3: the free sample, subscriptions, processors, counting -------------

fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn error_param(a: &Answer) -> String {
    serde_json::from_slice::<serde_json::Value>(&a.body).unwrap()["error"]["param"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn retry_after(a: &Answer) -> u64 {
    a.headers["retry-after"].to_str().unwrap().parse().unwrap()
}

fn node_with(cfg: CloudConfig, usage: &Arc<AudioUsage>, engine: Arc<dyn Transcriber>) -> Node {
    Node::builder(common::config())
        .tokens(tokens())
        .transcriber(engine)
        .cloud(Arc::new(Cloud::new(cfg)))
        .usage(usage.clone())
        .build()
}

async fn finish(n: &Node, via: &Via, g: &str, a: &Answer) -> Answer {
    send(n, via, g, get(&format!("/v1/jobs/{}?wait=5", a.job().id)), 0).await
}

/// The free sample is once and for good, not per day; it counts into the
/// free budget; when it is used up the job waits for a purchase and runs
/// as soon as a grant of class subscription for the same bucket arrives.
#[tokio::test]
async fn the_free_sample_is_used_once_and_then_waits_for_a_purchase() {
    let usage = Arc::new(AudioUsage::in_memory());
    let cfg = CloudConfig {
        trial: ClassLimit { secs: 10, period: Period::Total, active_jobs: 4 },
        subscription: ClassLimit { secs: 600, period: Period::Month, active_jobs: 4 },
        free_secs_per_day: Some(1000),
        processor: "groq".into(),
        external_processor: true,
        ..config()
    };
    let n = node_with(cfg, &usage, Arc::new(Metered));
    let d = device(1);
    let via = Via::Iroh(pubkey(&d));
    let trial = Mint { class: GrantClass::Trial, processor: "groq", ..Mint::new(1) };
    let g = trial.token(&d);

    // 6 s and 4 s: exactly the sample
    for audio in [&[b'a'; 6][..], &[b'b'; 4][..]] {
        let a = upload(&n, &via, &g, audio).await;
        assert_eq!(a.status, StatusCode::ACCEPTED, "{}", String::from_utf8_lossy(&a.body));
        assert_eq!(finish(&n, &via, &g, &a).await.job().state, nurvoice_proto::api::JobState::Done);
    }
    let now = wall_ms();
    let key = nurvoice_node::cloud::quota_key_in(&[0; 32], &trial.bucket_id(), Period::Total);
    assert!(key.ends_with("/total"), "{key}");
    assert_eq!(usage.used_in(&key, Period::Total, now), 10_000);
    // not a day's row: tomorrow it is still gone
    assert_eq!(usage.used_in(&key, Period::Total, now + 3 * 86_400_000), 10_000);
    // and it counted into the global free budget
    assert_eq!(usage.used_ms(FREE_POOL_KEY, now), 10_000);

    // used up: the next job waits for a purchase, nothing failed or queued
    let a = upload(&n, &via, &g, &[b'c'; 3]).await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS, "{}", String::from_utf8_lossy(&a.body));
    assert_eq!((error_code(&a).as_str(), error_param(&a).as_str()), ("rate_limited", "trial_used"));
    assert!(retry_after(&a) >= 1);
    assert!(jobs(&n, &via, &g).await.iter().all(|j| j.state == nurvoice_proto::api::JobState::Done));
    // a reinstall (another device key, the same Apple account) is no new sample
    let d2 = device(2);
    let (via2, g2) = (Via::Iroh(pubkey(&d2)), trial.token(&d2));
    assert_eq!(upload(&n, &via2, &g2, &[b'c'; 3]).await.status, StatusCode::TOO_MANY_REQUESTS);

    // the purchase: a grant of class subscription for the same bucket; the
    // same audio runs, counted under the month, and not into the free budget
    let sub = Mint { class: GrantClass::Subscription, processor: "groq", ..Mint::new(1) };
    let gs = sub.token(&d);
    let a = upload(&n, &via, &gs, &[b'c'; 3]).await;
    assert_eq!(a.status, StatusCode::ACCEPTED, "{}", String::from_utf8_lossy(&a.body));
    assert_eq!(finish(&n, &via, &gs, &a).await.job().state, nurvoice_proto::api::JobState::Done);
    let month = nurvoice_node::cloud::quota_key_in(&[0; 32], &sub.bucket_id(), Period::Month);
    assert_eq!(usage.used_in(&month, Period::Month, now), 3_000);
    assert_eq!(usage.used_ms(FREE_POOL_KEY, now), 10_000, "a subscription is not free capacity");
    assert_eq!(usage.used_in(&key, Period::Total, now), 10_000, "the sample stays used up");

    // the app uploads a waiting job again under a new id after the purchase;
    // the old upload still lies in the mailbox with its trial grant. The node
    // tries it again and again, and it never runs: no second count
    let old = upload(&n, &via, &g, &[b'c'; 3]).await;
    assert_eq!(old.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(error_param(&old), "trial_used");
    assert_eq!(usage.used_in(&month, Period::Month, now), 3_000, "the old copy is not counted");
}

/// 15 hours a month per bucket: at the limit the job waits until the month
/// is over, nothing is charged for it, and the subscription never stands
/// behind the free budget.
#[tokio::test]
async fn a_subscription_has_a_monthly_allowance_and_never_waits_for_the_free_budget() {
    let usage = Arc::new(AudioUsage::in_memory());
    let cfg = CloudConfig {
        subscription: ClassLimit { secs: 10, period: Period::Month, active_jobs: 4 },
        free_secs_per_day: Some(1),
        processor: "groq".into(),
        external_processor: true,
        ..config()
    };
    let n = node_with(cfg, &usage, Arc::new(Metered));
    let d = device(1);
    let via = Via::Iroh(pubkey(&d));
    let sub = Mint { class: GrantClass::Subscription, processor: "groq", ..Mint::new(1) };
    let g = sub.token(&d);
    // the free budget is used up (2 s of beta audio against 1 s a day)
    let (db, gb) = (device(9), Mint { processor: "groq", ..Mint::new(9) });
    let (viab, gtok) = (Via::Iroh(pubkey(&db)), gb.token(&db));
    let a = upload(&n, &viab, &gtok, b"xx").await;
    finish(&n, &viab, &gtok, &a).await;
    assert_eq!(upload(&n, &viab, &gtok, b"y").await.status, StatusCode::TOO_MANY_REQUESTS);

    // the subscriber is not held back by it
    let a = upload(&n, &via, &g, &[b'a'; 7]).await;
    assert_eq!(a.status, StatusCode::ACCEPTED, "{}", String::from_utf8_lossy(&a.body));
    assert_eq!(finish(&n, &via, &g, &a).await.job().state, nurvoice_proto::api::JobState::Done);
    let key = nurvoice_node::cloud::quota_key_in(&[0; 32], &sub.bucket_id(), Period::Month);
    let now = wall_ms();
    assert_eq!(usage.used_in(&key, Period::Month, now), 7_000);

    // 5 s fit a month, not its rest: waits until the month is over
    let a = upload(&n, &via, &g, &[b'b'; 5]).await;
    assert_eq!(a.status, StatusCode::ACCEPTED);
    let r = finish(&n, &via, &g, &a).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(error_param(&r), "monthly_limit");
    let until_month_end = Period::Month.secs_until_next(now).unwrap();
    assert!(retry_after(&r).abs_diff(until_month_end) <= 5, "{} vs {until_month_end}", retry_after(&r));
    assert!(jobs(&n, &via, &g).await.iter().all(|j| j.state != nurvoice_proto::api::JobState::Failed));
    // nothing was charged for the waiting job
    assert_eq!(usage.used_in(&key, Period::Month, now), 7_000);
    // 3 s still fit
    let a = upload(&n, &via, &g, &[b'c'; 3]).await;
    assert_eq!(finish(&n, &via, &g, &a).await.job().state, nurvoice_proto::api::JobState::Done);
    // now the month is full: the next one waits at arrival
    let a = upload(&n, &via, &g, b"d").await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(error_param(&a), "monthly_limit");
    // a new month starts empty
    assert_eq!(usage.used_in(&key, Period::Month, now + 32 * 86_400_000), 0);
}

/// A grant names who computes; a node serves only its own processor.
#[tokio::test]
async fn a_grant_for_another_processor_is_refused() {
    let d = device(1);
    let via = Via::Iroh(pubkey(&d));
    let media = cloud_node(config(), None, Arc::new(Fake::default()));
    let groq_grant = Mint { processor: "groq", ..Mint::new(1) }.token(&d);
    let a = upload(&media, &via, &groq_grant, b"x").await;
    assert_eq!(a.status, StatusCode::FORBIDDEN, "{}", String::from_utf8_lossy(&a.body));
    assert_eq!(upload(&media, &via, &Mint::new(1).token(&d), b"x").await.status, StatusCode::ACCEPTED);

    let groq = cloud_node(
        CloudConfig { processor: "groq".into(), ..config() },
        None,
        Arc::new(Fake::default()),
    );
    let media_grant = Mint::new(1).token(&d);
    assert_eq!(upload(&groq, &via, &media_grant, b"x").await.status, StatusCode::FORBIDDEN);
    assert_eq!(upload(&groq, &via, &groq_grant, b"x").await.status, StatusCode::ACCEPTED);
}

/// The processor bills at least `min_billed_secs` per request: a shorter
/// recording counts as that long against the allowance.
#[tokio::test]
async fn the_minimum_billing_counts_against_the_allowance() {
    let usage = Arc::new(AudioUsage::in_memory());
    let cfg = CloudConfig {
        subscription: ClassLimit { secs: 30, period: Period::Month, active_jobs: 4 },
        min_billed_secs: 10,
        processor: "groq".into(),
        external_processor: true,
        ..config()
    };
    let n = node_with(cfg, &usage, Arc::new(Metered));
    let d = device(1);
    let (via, mint) = (Via::Iroh(pubkey(&d)), Mint { class: GrantClass::Subscription, processor: "groq", ..Mint::new(1) });
    let g = mint.token(&d);
    let key = nurvoice_node::cloud::quota_key_in(&[0; 32], &mint.bucket_id(), Period::Month);
    let now = wall_ms();
    for (audio, total) in [(&b"ab"[..], 10_000), (&b"abc"[..], 20_000)] {
        let a = upload(&n, &via, &g, audio).await;
        assert_eq!(finish(&n, &via, &g, &a).await.job().state, nurvoice_proto::api::JobState::Done);
        assert_eq!(usage.used_in(&key, Period::Month, now), total, "2 s and 3 s are 10 s each");
    }
    // 12 s do not fit the 10 s that are left: the job waits
    let a = upload(&n, &via, &g, &[b'z'; 12]).await;
    let r = finish(&n, &via, &g, &a).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", String::from_utf8_lossy(&r.body));
    // 4 s count as 10 and fit exactly
    let a = upload(&n, &via, &g, &[b'y'; 4]).await;
    assert_eq!(finish(&n, &via, &g, &a).await.job().state, nurvoice_proto::api::JobState::Done);
    assert_eq!(usage.used_in(&key, Period::Month, now), 30_000);
    assert_eq!(upload(&n, &via, &g, b"q").await.status, StatusCode::TOO_MANY_REQUESTS);
}

/// An engine that fails the first time after it counted the audio (the
/// result got lost, the app sends the job again under its id).
struct FailsOnce(std::sync::atomic::AtomicU32);

impl Transcriber for FailsOnce {
    fn transcribe<'a>(
        &'a self,
        job: &'a TranscribeJob,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Box::pin(async move {
            job.charge_audio(job.audio.bytes.len() as f64)?;
            if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return Err(ApiError::new(ErrorCode::Internal, "lost"));
            }
            Ok(TranscriptionVerbose { duration: 3.0, ..heard("ok") })
        })
    }
}

/// The same job id with the same audio costs once, with at most two free
/// repeats; other audio under the id, or a third repeat, counts again.
#[tokio::test]
async fn the_same_job_id_with_the_same_audio_costs_once() {
    let usage = Arc::new(AudioUsage::in_memory());
    let n = node_with(
        CloudConfig { beta: ClassLimit::per_day(1000, 8), ..config() },
        &usage,
        Arc::new(FailsOnce(Default::default())),
    );
    let d = device(1);
    let (via, mint) = (Via::Iroh(pubkey(&d)), Mint::new(1));
    let g = mint.token(&d);
    let key = nurvoice_node::cloud::quota_key(&[0; 32], &mint.bucket_id());
    let now = wall_ms();
    let send_job = |id: &str, audio: &[u8]| {
        let (ct, body) = multipart(&[("async", "true"), ("job_id", id)], Some(audio));
        let len = body.len();
        let req = Request::post("/v1/audio/transcriptions").header("content-type", ct).body(Body::from(body)).unwrap();
        let (n, via, g) = (n.clone(), via.clone(), g.clone());
        async move { send(&n, &via, &g, req, len).await }
    };
    let id = "0192f1e4-7a3b-7c00-8000-000000000001";
    let audio = [b'a'; 3];
    // first run: counted, then lost
    let a = send_job(id, &audio).await;
    assert_eq!(a.status, StatusCode::ACCEPTED, "{}", String::from_utf8_lossy(&a.body));
    assert_eq!(finish(&n, &via, &g, &a).await.job().state, nurvoice_proto::api::JobState::Failed);
    assert_eq!(usage.used_ms(&key, now), 3_000);
    // the app sends it again: runs, costs nothing more
    let a = send_job(id, &audio).await;
    assert_eq!(finish(&n, &via, &g, &a).await.job().state, nurvoice_proto::api::JobState::Done);
    assert_eq!(usage.used_ms(&key, now), 3_000);
    // other audio under the same id is not a repeat (and is a conflict while the job is kept)
    let other = send_job(id, b"different").await;
    assert_eq!(other.status, StatusCode::CONFLICT, "{}", String::from_utf8_lossy(&other.body));
}
