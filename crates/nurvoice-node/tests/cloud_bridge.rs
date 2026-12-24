//! The cloud over the bridge, end to end on loopback: a local NurVoice
//! Connect whose gate guards the node's mailbox, the node with its cloud
//! entrance and bridge worker, and a device that seals version 3 uploads
//! with a grant and its device key.
#![cfg(feature = "bridge-worker")]

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::Full;
use hyper::Request;
use nurvoice_bridge::{ClientProof, KeyPair, UploadHeader, seal_upload_cloud_file};
use nurvoice_net::client::{TcpRoute, read_body};
use nurvoice_node::bridge::worker::BridgeWorker;
use nurvoice_node::cloud::{FREE_POOL_KEY, now_s};
use nurvoice_node::{
    AudioUsage, BoxFuture, CancelToken, Cloud, CloudConfig, Node, TranscribeJob, Transcriber,
};
use nurvoice_proto::api::{ApiError, ErrorCode, Job, JobId, JobState, TranscriptionRequest, TranscriptionVerbose};
use nurvoice_proto::connect::bridge_mailbox;
use nurvoice_proto::grant::{
    AnchorKind, GRANT_VERSION, Grant, GrantClass, HEADER_DEVICE_SIG, HEADER_DEVICE_TIME, SigningKey, put_message,
    sig_hex, sign_message,
};
use nurvoice_proto::pairing::fingerprint_hex;
use nurvoice_proto::sync::DeviceId;

/// Records every log line, whatever its level.
struct Capture;
static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, r: &log::Record) {
        LINES.lock().unwrap().push(format!("{} {}", r.target(), r.args()));
    }
    fn flush(&self) {}
}

fn capture_logs() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        log::set_logger(&Capture).unwrap();
        log::set_max_level(log::LevelFilter::Trace);
    });
}

fn logged() -> String {
    LINES.lock().unwrap().join("\n")
}

/// Hears the audio bytes as text; can be told to fail the next job.
#[derive(Default)]
struct Engine {
    runs: AtomicUsize,
    fail_next: AtomicBool,
    /// Counts one second of audio per byte against the day, like an engine
    /// that knows the length.
    metered: AtomicBool,
}

impl Transcriber for Engine {
    fn transcribe<'a>(
        &'a self,
        job: &'a TranscribeJob,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Box::pin(async move {
            self.runs.fetch_add(1, Ordering::SeqCst);
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Err(ApiError::new(ErrorCode::ModelUnavailable, "the model is not there"));
            }
            if self.metered.load(Ordering::SeqCst) {
                job.charge_audio(job.audio.bytes.len() as f64)?;
            }
            Ok(common::heard(&String::from_utf8_lossy(&job.audio.bytes)))
        })
    }
}

fn gate_key() -> SigningKey {
    SigningKey::from_bytes(&[9; 32])
}

fn dev(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn bucket_hex(n: u8) -> String {
    format!("{n:02x}").repeat(32)
}

fn grant(device: &SigningKey, bucket_byte: u8) -> String {
    let now = now_s();
    Grant {
        v: GRANT_VERSION,
        anchor: AnchorKind::Apple,
        bucket: bucket_hex(bucket_byte),
        class: GrantClass::Beta,
        processor: "media".into(),
        device_key: fingerprint_hex(&device.verifying_key().to_bytes()),
        issued_at: now - 10,
        expires_at: now + 3600,
        receipt_hash: None,
    }
    .sign(&gate_key())
    .to_token()
}

struct Env {
    dir: tempfile::TempDir,
    connect: String,
    node: Node,
    node_key: KeyPair,
    engine: Arc<Engine>,
    usage: Arc<AudioUsage>,
    _stop: tokio::sync::oneshot::Sender<()>,
}

impl Env {
    fn mailbox(&self) -> String {
        bridge_mailbox(&self.node_key.public())
    }

    fn worker(&self) -> tokio::task::JoinHandle<()> {
        let w = BridgeWorker::new(
            self.node.clone(),
            self.node_key.clone(),
            &self.connect,
        )
        .unwrap()
        .remember_in(&self.dir.path().join("bridge.done"));
        tokio::spawn(w.run())
    }
}

async fn start(cfg: impl FnOnce(&mut CloudConfig)) -> Env {
    capture_logs();
    nurvoice_connect::install_crypto();
    let dir = tempfile::tempdir().unwrap();
    let node_key = KeyPair::generate();
    let key_file = dir.path().join("gate.key");
    std::fs::write(&key_file, [9u8; 32]).unwrap();
    let text = format!(
        "data_dir = {:?}\n[bridge]\nenabled = true\nopen_mailboxes = true\n\
         [gate]\nteam_id = \"TEAMID1234\"\nbundle_id = \"app.example.voice\"\n\
         signing_key_path = {:?}\ncloud_mailbox = {:?}\n",
        dir.path().display().to_string(),
        key_file.display().to_string(),
        bridge_mailbox(&node_key.public()),
    );
    let ccfg = nurvoice_connect::config::Config::from_toml(&text).unwrap();
    let state = nurvoice_connect::AppState::from_config(&ccfg).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(nurvoice_connect::serve(listener, Arc::new(state), async move {
        let _ = stopped.await;
    }));
    let mut cc = CloudConfig::new(vec![gate_key().verifying_key()]);
    cfg(&mut cc);
    let engine = Arc::new(Engine::default());
    let usage = Arc::new(AudioUsage::in_memory());
    let node = Node::builder(common::config())
        .tokens(common::tokens())
        .transcriber(engine.clone())
        .usage(usage.clone())
        .cloud(Arc::new(Cloud::new(cc)))
        .build();
    Env {
        dir,
        connect: format!("http://{addr}"),
        node,
        node_key,
        engine,
        usage,
        _stop: stop,
    }
}

async fn http(method: &str, url: &str, headers: &[(String, String)], body: Vec<u8>) -> (u16, Vec<u8>) {
    let rest = url.strip_prefix("http://").unwrap();
    let (authority, path) = rest.split_at(rest.find('/').unwrap());
    let route = TcpRoute::parse(&format!("http://{authority}"), None).unwrap();
    let mut req = Request::builder().method(method).uri(path);
    for (n, v) in headers {
        req = req.header(n, v);
    }
    let resp = route.send(req.body(Full::new(Bytes::from(body))).unwrap()).await.unwrap();
    let status = resp.status().as_u16();
    (status, read_body(resp, 1 << 26).await.unwrap().to_vec())
}

/// What a device sends: the sealed version 3 object, put into the node's
/// mailbox with the grant and a signature of `put_signer` on the put.
struct Sent {
    job: JobId,
    status: u16,
    reply: KeyPair,
}

async fn put_cloud_upload(
    env: &Env,
    device: &SigningKey,
    put_signer: &SigningKey,
    grant: &str,
    job: JobId,
    text: &str,
) -> Sent {
    let reply = KeyPair::generate();
    let header = UploadHeader {
        version: 0,
        client: ClientProof {
            device: DeviceId::new().to_string(),
            proof: String::new(),
        },
        cloud: None,
        request: TranscriptionRequest {
            job_id: Some(job),
            r#async: true,
            ..Default::default()
        },
        mime: "audio/mp4".into(),
        file_name: Some("memo.m4a".into()),
        reply_key: fingerprint_hex(&reply.public()),
        reply_mailbox: bridge_mailbox(&reply.public()),
    };
    let audio = env.dir.path().join(format!("{job}.m4a"));
    let sealed = env.dir.path().join(format!("{job}.nvb"));
    std::fs::write(&audio, text.as_bytes()).unwrap();
    seal_upload_cloud_file(&env.node_key.public(), &header, grant, device, now_s(), &audio, &sealed).unwrap();
    let object = format!("{job}.upload");
    let now = now_s();
    let sig = sign_message(put_signer, &put_message(&env.mailbox(), &object, now, grant));
    let (status, _) = http(
        "PUT",
        &format!("{}/connect/v1/bridge/{}/{object}", env.connect, env.mailbox()),
        &[
            ("authorization".into(), format!("Grant {grant}")),
            (HEADER_DEVICE_TIME.into(), now.to_string()),
            (HEADER_DEVICE_SIG.into(), sig_hex(&sig)),
            ("content-type".into(), "application/octet-stream".into()),
        ],
        std::fs::read(&sealed).unwrap(),
    )
    .await;
    Sent { job, status, reply }
}

/// The job the node sealed into the reply mailbox, once it is there.
async fn result_of(env: &Env, s: &Sent) -> Option<Job> {
    let url = format!(
        "{}/connect/v1/bridge/{}/{}.result",
        env.connect,
        bridge_mailbox(&s.reply.public()),
        s.job
    );
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(15) {
        let (status, body) = http("GET", &url, &[], vec![]).await;
        if status == 200 {
            let plain = nurvoice_bridge::open_result(&s.reply, &env.node_key.public(), &s.job.to_string(), &body).unwrap();
            return Some(serde_json::from_slice(&plain).unwrap());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

/// The waiting state the node put into the reply mailbox, once it is there.
async fn wait_of(env: &Env, s: &Sent) -> Option<Job> {
    let url = format!(
        "{}/connect/v1/bridge/{}/{}.wait",
        env.connect,
        bridge_mailbox(&s.reply.public()),
        s.job
    );
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(15) {
        let (status, body) = http("GET", &url, &[], vec![]).await;
        if status == 200 {
            let plain = nurvoice_bridge::open_wait(&s.reply, &env.node_key.public(), &s.job.to_string(), &body).unwrap();
            return Some(serde_json::from_slice(&plain).unwrap());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

async fn mailbox_objects(env: &Env) -> usize {
    let (_, body) = http(
        "GET",
        &format!("{}/connect/v1/bridge/{}", env.connect, env.mailbox()),
        &[],
        vec![],
    )
    .await;
    serde_json::from_slice::<serde_json::Value>(&body).unwrap()["objects"]
        .as_array()
        .map_or(0, Vec::len)
}

#[tokio::test]
async fn a_cloud_upload_runs_and_the_log_holds_only_the_bucket_label() {
    let env = start(|_| {}).await;
    let _worker = env.worker();
    let d = dev(1);
    let g = grant(&d, 0xab);
    let secret = "Geheimer Satz Nummer 4711";
    let s = put_cloud_upload(&env, &d, &d, &g, JobId::new(), secret).await;
    assert_eq!(s.status, 201);
    let job = result_of(&env, &s).await.expect("a result comes back");
    assert_eq!(job.state, JobState::Done);
    assert_eq!(job.result.as_ref().unwrap().text, secret);

    let log = logged();
    assert!(!log.contains(secret), "the transcript is in the log:\n{log}");
    // a word, not the number: ids and addresses in the log can hold those digits
    assert!(!log.contains("Geheimer"), "part of the transcript is in the log");
    let bucket = bucket_hex(0xab);
    assert!(!log.contains(&bucket), "the whole bucket is in the log");
    assert!(
        !log.contains(&fingerprint_hex(&d.verifying_key().to_bytes())),
        "the whole device key is in the log"
    );
    assert!(!log.contains(&g), "the grant is in the log");
    // the label is what a log may say
    assert!(log.contains(&format!("apple:{}", &bucket[..8])), "no bucket label in the log:\n{log}");
}

#[tokio::test]
async fn the_gate_refuses_a_put_with_a_grant_and_the_wrong_device_key() {
    let env = start(|_| {}).await;
    let _worker = env.worker();
    let (x, y) = (dev(1), dev(2));
    let g = grant(&x, 1);
    // signed by Y: Connect takes no byte of it
    let s = put_cloud_upload(&env, &x, &y, &g, JobId::new(), "stolen grant").await;
    assert_eq!(s.status, 401);
    assert_eq!(mailbox_objects(&env).await, 0);
    // the right key goes through
    let s = put_cloud_upload(&env, &x, &x, &g, JobId::new(), "own grant").await;
    assert_eq!(s.status, 201);
    assert_eq!(result_of(&env, &s).await.unwrap().state, JobState::Done);
}

#[tokio::test]
async fn a_job_that_failed_over_the_bridge_needs_a_new_id_and_a_done_one_does_not_run_again() {
    let env = start(|_| {}).await;
    let _worker = env.worker();
    let d = dev(1);
    let g = grant(&d, 1);

    // the first run fails
    env.engine.fail_next.store(true, Ordering::SeqCst);
    let job = JobId::new();
    let s = put_cloud_upload(&env, &d, &d, &g, job, "versuch").await;
    let r = result_of(&env, &s).await.unwrap();
    assert_eq!(r.state, JobState::Failed);
    assert_eq!(env.engine.runs.load(Ordering::SeqCst), 1);

    // the same id again: the gate never reuses an object name while its
    // record lives, so the app asks for a new id on retry (the failed
    // result is still in its mailbox, written once)
    let again = put_cloud_upload(&env, &d, &d, &g, job, "versuch").await;
    assert_eq!(again.status, 409);
    assert_eq!(env.engine.runs.load(Ordering::SeqCst), 1);

    // a retry with a new id comes back done
    let fresh = put_cloud_upload(&env, &d, &d, &g, JobId::new(), "versuch").await;
    assert_eq!(result_of(&env, &fresh).await.unwrap().state, JobState::Done);
    assert_eq!(env.engine.runs.load(Ordering::SeqCst), 2);

    // a job that is done is not run again by the same upload either
    let again = put_cloud_upload(&env, &d, &d, &g, fresh.job, "versuch").await;
    assert_eq!(again.status, 409);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(env.engine.runs.load(Ordering::SeqCst), 2);
    assert_eq!(mailbox_objects(&env).await, 0, "and nothing is left in the mailbox");
}

#[tokio::test]
async fn with_the_free_budget_used_up_an_upload_waits_in_the_mailbox() {
    let env = start(|c| c.free_secs_per_day = Some(2)).await;
    let worker = env.worker();
    let (d1, d2, d3) = (dev(1), dev(2), dev(3));
    // two buckets use the budget (1.5 s each)
    for (d, b) in [(&d1, 1u8), (&d2, 2)] {
        let s = put_cloud_upload(&env, d, d, &grant(d, b), JobId::new(), "voll").await;
        assert_eq!(result_of(&env, &s).await.unwrap().state, JobState::Done);
    }
    assert!(env.usage.used_ms(FREE_POOL_KEY, std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64) >= 2000);

    // the third waits: no result, no failure, the object stays in the mailbox
    let g3 = grant(&d3, 3);
    let s3 = put_cloud_upload(&env, &d3, &d3, &g3, JobId::new(), "wartet").await;
    assert_eq!(s3.status, 201);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(mailbox_objects(&env).await, 1, "it waits in the mailbox");
    assert_eq!(env.engine.runs.load(Ordering::SeqCst), 2);
    let url = format!("{}/connect/v1/bridge/{}/{}.result", env.connect, bridge_mailbox(&s3.reply.public()), s3.job);
    assert_eq!(http("GET", &url, &[], vec![]).await.0, 404, "no failed result either");
    // the app is told once that it waits, until when and why
    let w = wait_of(&env, &s3).await.expect("a waiting state is put for the app");
    assert_eq!(w.state, JobState::Queued);
    assert!(w.retry_after_s.is_some_and(|s| s > 0));
    assert_eq!(w.error.unwrap().param.as_deref(), Some("budget"));

    // budget free (a new day): the next look at the mailbox runs it
    env.usage.forget(FREE_POOL_KEY);
    worker.abort();
    let _worker = env.worker();
    assert_eq!(result_of(&env, &s3).await.expect("it runs").state, JobState::Done);
    assert_eq!(env.engine.runs.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn audio_longer_than_the_days_rest_waits_in_the_mailbox_and_too_long_audio_fails() {
    let env = start(|c| c.beta.secs = 10).await;
    env.engine.metered.store(true, Ordering::SeqCst);
    let _worker = env.worker();
    let d = dev(1);
    let g = grant(&d, 1);
    // 6 of 10 seconds
    let first = put_cloud_upload(&env, &d, &d, &g, JobId::new(), "aaaaaa").await;
    assert_eq!(result_of(&env, &first).await.unwrap().state, JobState::Done);

    // 6 more fit a day but not its rest: it waits, there is no failed result
    let second = put_cloud_upload(&env, &d, &d, &g, JobId::new(), "bbbbbb").await;
    assert_eq!(second.status, 201);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(env.engine.runs.load(Ordering::SeqCst), 2);
    assert_eq!(mailbox_objects(&env).await, 1, "it waits in the mailbox");
    let url = format!(
        "{}/connect/v1/bridge/{}/{}.result",
        env.connect,
        bridge_mailbox(&second.reply.public()),
        second.job
    );
    assert_eq!(http("GET", &url, &[], vec![]).await.0, 404, "no failed result either");
    let w = wait_of(&env, &second).await.expect("a waiting state is put for the app");
    assert_eq!(w.state, JobState::Queued);
    assert!(w.retry_after_s.is_some_and(|s| s > 0));
    assert_eq!(w.error.unwrap().param.as_deref(), Some("daily_limit"));

    // a day that is over: the next look at the mailbox runs it
    env.usage
        .forget(&nurvoice_node::cloud::quota_key(&[0; 32], &nurvoice_proto::grant::BucketId::new(AnchorKind::Apple, bucket_hex(1))));
    _worker.abort();
    let _worker = env.worker();
    assert_eq!(result_of(&env, &second).await.expect("it runs").state, JobState::Done);

    // audio longer than a whole day's allowance can never run: it fails
    // (another bucket, the refused attempt takes the day of its own)
    let d2 = dev(2);
    let g2 = grant(&d2, 2);
    let long = put_cloud_upload(&env, &d2, &d2, &g2, JobId::new(), "01234567890").await;
    let job = result_of(&env, &long).await.expect("a failed result");
    assert_eq!(job.state, JobState::Failed);
    let e = job.error.unwrap();
    assert_eq!((e.code, e.retry_after_s), (ErrorCode::RateLimited, None));
}

#[tokio::test]
async fn a_grant_the_node_refuses_at_pickup_is_answered_with_a_failed_result() {
    // blocked on this node only (the gate let it in): 403
    let blocked = start(|c| c.blocked = vec![(AnchorKind::Apple, bucket_hex(7)[..16].to_string())]).await;
    let _w = blocked.worker();
    let d = dev(1);
    let s = put_cloud_upload(&blocked, &d, &d, &grant(&d, 7), JobId::new(), "gesperrt").await;
    assert_eq!(s.status, 201);
    let job = result_of(&blocked, &s).await.expect("the app is told");
    assert_eq!(job.state, JobState::Failed);
    let e = job.error.unwrap();
    assert_eq!(e.code.http_status(), 403);
    // the fixed marker the app recognises the node's refusal by
    assert_eq!(e.param.as_deref(), Some(nurvoice_proto::grant::PARAM_GRANT_REFUSED));
    assert_eq!(blocked.engine.runs.load(Ordering::SeqCst), 0);
    assert_eq!(mailbox_objects(&blocked).await, 0, "the upload is cleared away");

    // issued before this node's cut-off: 401
    let cut = start(|c| c.not_before = now_s() + 600).await;
    let _w = cut.worker();
    let s = put_cloud_upload(&cut, &d, &d, &grant(&d, 8), JobId::new(), "zu alt").await;
    let job = result_of(&cut, &s).await.expect("the app is told");
    assert_eq!(job.state, JobState::Failed);
    let e = job.error.unwrap();
    assert_eq!(e.code.http_status(), 401);
    assert_eq!(e.param.as_deref(), Some(nurvoice_proto::grant::PARAM_GRANT_REFUSED));
    assert_eq!(cut.engine.runs.load(Ordering::SeqCst), 0);
}
