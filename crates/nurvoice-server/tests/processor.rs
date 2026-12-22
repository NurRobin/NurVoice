//! The worker role through a processor: the audio goes to an
//! OpenAI-compatible endpoint (a local fake here), the allowance is
//! counted before it leaves and given back when no text comes.
#![cfg(feature = "worker")]

mod common;

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use nurvoice_node::cloud::{FREE_POOL_KEY, now_s, quota_key_in};
use nurvoice_node::{AudioUsage, ClassLimit, Cloud, CloudConfig, Node, NodeConfig, Peer, Period, StaticTokens, Transcriber};
use nurvoice_processor::{Provider, Settings};
use nurvoice_proto::api::{Job, JobState, Roles};
use nurvoice_proto::grant::{AnchorKind, BucketId, GRANT_VERSION, Grant, GrantClass, SigningKey};
use nurvoice_proto::pairing::fingerprint_hex;
use nurvoice_proto::sync::DeviceId;
use nurvoice_server::processor::{ProcessorConfig, ProcessorWorker};
use tower::ServiceExt;

type CapturedRequest = (String, Vec<u8>);

/// What the fake answers, in order; the last one repeats.
struct Fake {
    url: String,
    seen: Arc<Mutex<Vec<CapturedRequest>>>,
}

fn fake(replies: Vec<(u16, Option<&'static str>, &'static str, u64)>) -> Fake {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
    let log = seen.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { return };
            let (log, queue) = (log.clone(), queue.clone());
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                let end = loop {
                    let n = s.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break p + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..end]).to_string();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                    .unwrap_or(0);
                while buf.len() < end + len {
                    let n = s.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                log.lock().unwrap().push((head, buf[end..].to_vec()));
                let (status, retry, body, delay) = {
                    let mut q = queue.lock().unwrap();
                    if q.len() > 1 { q.pop_front().unwrap() } else { *q.front().unwrap() }
                };
                std::thread::sleep(Duration::from_millis(delay));
                let retry = retry.map(|r| format!("Retry-After: {r}\r\n")).unwrap_or_default();
                let _ = write!(
                    s,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n{retry}Connection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    Fake { url, seen }
}

const GOOD: &str = r#"{"language":"german","duration":1.0,"text":" Guten Morgen.","segments":[{"id":0,"start":0.0,"end":1.0,"text":" Guten Morgen."}]}"#;

fn wav(seconds: f32) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    let spec = hound::WavSpec { channels: 1, sample_rate: 16_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut w = hound::WavWriter::new(&mut out, spec).unwrap();
    for i in 0..(seconds * 16_000.0) as usize {
        w.write_sample(((i as f32 * 0.03).sin() * 3000.0) as i16).unwrap();
    }
    w.finalize().unwrap();
    out.into_inner()
}

fn worker(f: &Fake, key_file: Option<&std::path::Path>, timeout_secs: u64) -> Arc<ProcessorWorker> {
    worker_max(f, key_file, timeout_secs, nurvoice_server::processor::DEFAULT_MAX_REQUEST_BYTES)
}

fn worker_max(f: &Fake, key_file: Option<&std::path::Path>, timeout_secs: u64, max_request: usize) -> Arc<ProcessorWorker> {
    Arc::new(
        ProcessorWorker::new(ProcessorConfig {
            settings: Settings {
                provider: Provider::OpenAiCompatible,
                endpoint: f.url.clone(),
                model: "whisper-large-v3-turbo".into(),
                api_key_file: key_file.map(Into::into),
                timeout_secs,
            },
            ffmpeg: None,
            language: None,
            max_request_bytes: max_request,
        })
        .unwrap(),
    )
}

fn gate() -> SigningKey {
    SigningKey::from_bytes(&[9; 32])
}

struct Env {
    node: Node,
    usage: Arc<AudioUsage>,
    device: SigningKey,
    bucket: BucketId,
}

fn env(engine: Arc<ProcessorWorker>, mutate: impl FnOnce(&mut CloudConfig)) -> Env {
    let mut cc = CloudConfig::new(vec![gate().verifying_key()]);
    cc.processor = "groq".into();
    cc.external_processor = true;
    cc.min_billed_secs = 10;
    cc.subscription = ClassLimit { secs: 100, period: Period::Month, active_jobs: 4 };
    mutate(&mut cc);
    let usage = Arc::new(AudioUsage::in_memory());
    let mut nc = NodeConfig::new(DeviceId::from_bytes([4; 16]), "worker", Roles::COMPUTE);
    nc.concurrency = 2;
    let node = Node::builder(nc)
        .tokens(Arc::new(StaticTokens::default()))
        .transcriber(engine as Arc<dyn Transcriber>)
        .cloud(Arc::new(Cloud::new(cc)))
        .usage(usage.clone())
        .build();
    Env { node, usage, device: SigningKey::from_bytes(&[1; 32]), bucket: BucketId::new(AnchorKind::Apple, "ab".repeat(32)) }
}

impl Env {
    fn grant(&self, class: GrantClass) -> String {
        Grant {
            v: GRANT_VERSION,
            anchor: self.bucket.anchor,
            bucket: self.bucket.bucket.clone(),
            class,
            processor: "groq".into(),
            device_key: fingerprint_hex(&self.device.verifying_key().to_bytes()),
            issued_at: now_s() - 10,
            expires_at: now_s() + 3600,
            receipt_hash: None,
        }
        .sign(&gate())
        .to_token()
    }

    async fn call(&self, grant: &str, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, bytes::Bytes) {
        let mut req = req;
        req.headers_mut().insert("authorization", format!("Grant {grant}").parse().unwrap());
        req.extensions_mut().insert(Peer::iroh(self.device.verifying_key().to_bytes()));
        let r = self.node.router().oneshot(req).await.unwrap();
        let (status, headers) = (r.status(), r.headers().clone());
        (status, headers, r.into_body().collect().await.unwrap().to_bytes())
    }

    /// Uploads `audio` and waits for the job; the answer of the wait.
    async fn run(&self, grant: &str, audio: &[u8]) -> (StatusCode, axum::http::HeaderMap, bytes::Bytes) {
        let (ct, body) = common::multipart(&[("async", "true")], audio);
        let len = body.len();
        let post = Request::post("/v1/audio/transcriptions")
            .header("content-type", ct)
            .header("content-length", len)
            .body(Body::from(body))
            .unwrap();
        let (status, headers, body) = self.call(grant, post).await;
        if status != StatusCode::ACCEPTED {
            return (status, headers, body);
        }
        let job: Job = serde_json::from_slice(&body).unwrap();
        let wait = Request::get(format!("/v1/jobs/{}?wait=10", job.id)).header("content-length", 0).body(Body::empty()).unwrap();
        self.call(grant, wait).await
    }

    fn month(&self, now_ms: u64) -> u64 {
        let key = quota_key_in(&[0; 32], &self.bucket, Period::Month);
        self.usage.used_in(&key, Period::Month, now_ms)
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
}

fn error_of(body: &[u8]) -> serde_json::Value {
    serde_json::from_slice::<serde_json::Value>(body).unwrap()["error"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cloud_job_is_transcribed_by_the_processor_and_counts_its_minimum_billing() {
    let f = fake(vec![(200, None, GOOD, 0)]);
    let dir = std::env::temp_dir().join(format!("nurvoice-server-processor-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let key = dir.join("key");
    std::fs::write(&key, "gsk_test\n").unwrap();
    let e = env(worker(&f, Some(&key), 5), |_| {});
    let g = e.grant(GrantClass::Subscription);
    let (status, _, body) = e.run(&g, &wav(1.0)).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let job: Job = serde_json::from_slice(&body).unwrap();
    assert_eq!(job.state, JobState::Done);
    let r = job.result.unwrap();
    assert_eq!((r.text.as_str(), r.language.as_str()), ("Guten Morgen.", "german"));
    assert_eq!(r.model.as_deref(), Some("whisper-large-v3-turbo"));
    assert_eq!((r.segments.len(), r.segments[0].end), (1, 1.0));
    // a second of audio counts as the 10 s the processor bills
    assert_eq!(e.month(now_ms()), 10_000);
    // not free capacity
    assert_eq!(e.usage.used_ms(FREE_POOL_KEY, now_ms()), 0);
    // the request: the key from the file, the model, the audio as decoded
    let seen = f.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].0.starts_with("POST /v1/audio/transcriptions"), "{}", seen[0].0);
    assert!(seen[0].0.to_ascii_lowercase().contains("authorization: bearer gsk_test"));
    let body = String::from_utf8_lossy(&seen[0].1);
    assert!(body.contains("whisper-large-v3-turbo") && body.contains("filename=\"audio.wav\""));
    assert!(body.contains("Content-Type: audio/wav") || body.contains("content-type: audio/wav"), "{body}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_processor_gets_the_decoded_wav_not_the_clients_bytes() {
    let f = fake(vec![(200, None, GOOD, 0)]);
    let e = env(worker(&f, None, 5), |_| {});
    let g = e.grant(GrantClass::Subscription);
    // trailing junk after the WAV: the client's bytes differ from what was decoded
    let mut upload = wav(1.0);
    upload.extend_from_slice(b"TRAILING-JUNK-THE-PROCESSOR-MUST-NOT-SEE");
    let (status, _, _) = e.run(&g, &upload).await;
    assert_eq!(status, StatusCode::OK);
    let seen = f.seen.lock().unwrap();
    let body = &seen[0].1;
    assert!(!body.windows(5).any(|w| w == b"TRAIL"), "the client's bytes stay home");
    let at = body.windows(4).position(|w| w == b"RIFF").expect("a WAV is sent");
    let r = hound::WavReader::new(std::io::Cursor::new(&body[at..])).unwrap();
    let spec = r.spec();
    assert_eq!((spec.channels, spec.sample_rate, spec.bits_per_sample), (1, 16_000, 16));
    assert_eq!(r.len(), 16_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audio_over_the_request_limit_is_refused_and_not_counted() {
    let f = fake(vec![(200, None, GOOD, 0)]);
    // 1 s is 32 044 bytes of WAV
    let e = env(worker_max(&f, None, 5, 32_043), |_| {});
    let g = e.grant(GrantClass::Subscription);
    let (status, _, body) = e.run(&g, &wav(1.0)).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let job: Job = serde_json::from_slice(&body).unwrap();
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(serde_json::to_value(job.error.unwrap().code).unwrap(), "payload_too_large");
    assert_eq!(e.month(now_ms()), 0, "not counted");
    assert!(f.seen.lock().unwrap().is_empty(), "nothing left for the processor");
    // exactly the limit passes
    let e = env(worker_max(&f, None, 5, 32_044), |_| {});
    let (status, _, body) = e.run(&e.grant(GrantClass::Subscription), &wav(1.0)).await;
    assert_eq!(serde_json::from_slice::<Job>(&body).unwrap().state, JobState::Done, "{status}");
}

/// Silence as Ogg/Opus: minutes of audio in a small upload.
fn opus_silence(seconds: usize) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("silence.opus");
    nurvoice_base::opusfile::write(&path, &vec![0.0; seconds * 16_000]).unwrap();
    std::fs::read(path).unwrap()
}

#[test]
fn decoding_stops_at_what_the_request_can_hold() {
    use nurvoice_server::processor::decode_limit;
    // the WAV of the limit's samples is just over the request limit
    for max in [32_043usize, 32_044, 24 * 1024 * 1024] {
        assert!(44 + decode_limit(max) * 2 > max);
    }
    // so long silence is seen to be too long within the limit
    let bytes = opus_silence(120);
    let e = nurvoice_server::decode::to_16k_mono_within(&bytes, None, decode_limit(64_000)).unwrap_err();
    assert_eq!(serde_json::to_value(e.code).unwrap(), "payload_too_large");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_silence_in_a_small_upload_is_refused_as_too_long_for_the_processor() {
    let f = fake(vec![(200, None, GOOD, 0)]);
    let e = env(worker_max(&f, None, 5, 64_000), |_| {});
    let (status, _, body) = e.run(&e.grant(GrantClass::Subscription), &opus_silence(120)).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let job: Job = serde_json::from_slice(&body).unwrap();
    assert_eq!(job.state, JobState::Failed);
    let err = job.error.unwrap();
    assert_eq!(serde_json::to_value(err.code).unwrap(), "payload_too_large");
    assert!(err.message.contains("processor"), "{}", err.message);
    assert_eq!(e.month(now_ms()), 0);
    assert!(f.seen.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_processor_makes_the_job_wait_and_charges_nothing() {
    let f = fake(vec![(429, Some("30"), "{}", 0), (503, None, "down", 0), (200, None, GOOD, 0)]);
    let e = env(worker(&f, None, 5), |_| {});
    let g = e.grant(GrantClass::Subscription);
    let audio = wav(1.0);
    for (retry, n) in [("30", 1), ("60", 2)] {
        let (status, headers, body) = e.run(&g, &audio).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{}", String::from_utf8_lossy(&body));
        assert_eq!(headers["retry-after"], retry);
        let err = error_of(&body);
        assert_eq!((err["code"].as_str(), err["param"].as_str()), (Some("rate_limited"), Some("processor_busy")));
        assert!(!String::from_utf8_lossy(&body).contains("down"), "the processor's words stay out");
        assert_eq!(e.month(now_ms()), 0, "nothing is charged for a job that waits");
        assert_eq!(f.seen.lock().unwrap().len(), n);
    }
    // the processor is back: the same audio runs and is charged once
    let (status, _, body) = e.run(&g, &audio).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(e.month(now_ms()), 10_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_processor_times_out_into_waiting() {
    let f = fake(vec![(200, None, GOOD, 3000)]);
    let e = env(worker(&f, None, 1), |_| {});
    let g = e.grant(GrantClass::Subscription);
    let (status, headers, _) = e.run(&g, &wav(1.0)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(headers.contains_key("retry-after"));
    assert_eq!(e.month(now_ms()), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_key_or_audio_fails_the_job_without_charging() {
    for (status, code) in [(401, "model_unavailable"), (400, "bad_request"), (413, "payload_too_large")] {
        let f = fake(vec![(status, None, r#"{"error":{"message":"secret detail"}}"#, 0)]);
        let e = env(worker(&f, None, 5), |_| {});
        let g = e.grant(GrantClass::Subscription);
        let (st, _, body) = e.run(&g, &wav(1.0)).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let job: Job = serde_json::from_slice(&body).unwrap();
        assert_eq!(job.state, JobState::Failed);
        let err = job.error.unwrap();
        assert_eq!(serde_json::to_value(err.code).unwrap(), code, "{status}");
        assert!(!err.message.contains("secret"), "{}", err.message);
        assert_eq!(e.month(now_ms()), 0);
        assert_eq!(f.seen.lock().unwrap().len(), 1, "a 4xx is not retried");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_free_sample_goes_to_the_processor_too_and_counts_into_the_free_budget() {
    let f = fake(vec![(200, None, GOOD, 0)]);
    let e = env(worker(&f, None, 5), |c| {
        c.trial = ClassLimit { secs: 20, period: Period::Total, active_jobs: 2 };
        c.free_secs_per_day = Some(1000);
    });
    let g = e.grant(GrantClass::Trial);
    for _ in 0..2 {
        let (status, _, body) = e.run(&g, &wav(1.0)).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    }
    assert_eq!(e.usage.used_ms(FREE_POOL_KEY, now_ms()), 20_000);
    // 2 x 10 s: the sample is used up, the job waits for a purchase
    let (status, _, body) = e.run(&g, &wav(1.0)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(error_of(&body)["param"], "trial_used");
    assert_eq!(f.seen.lock().unwrap().len(), 2, "nothing left for the processor");
    // the purchase
    let (status, _, _) = e.run(&e.grant(GrantClass::Subscription), &wav(1.0)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(f.seen.lock().unwrap().len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_media_grant_does_not_run_on_the_processor_node() {
    let f = fake(vec![(200, None, GOOD, 0)]);
    let e = env(worker(&f, None, 5), |_| {});
    let g = Grant {
        v: GRANT_VERSION,
        anchor: AnchorKind::Apple,
        bucket: "ab".repeat(32),
        class: GrantClass::Beta,
        processor: "media".into(),
        device_key: fingerprint_hex(&e.device.verifying_key().to_bytes()),
        issued_at: now_s() - 10,
        expires_at: now_s() + 3600,
        receipt_hash: None,
    }
    .sign(&gate())
    .to_token();
    let (status, _, _) = e.run(&g, &wav(1.0)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(f.seen.lock().unwrap().is_empty());
}

#[test]
fn the_server_config_reads_the_processor_section() {
    use nurvoice_server::config::{Config, Role};
    let text = |extra: &str| format!("roles = [\"worker\"]\n{extra}");
    let parse = |t: String| toml::from_str::<Config>(&t).and_then(|c| c.check().map(|_| c).map_err(serde::de::Error::custom));
    // groq by default; the key is a file
    assert!(parse(text("[processor]")).is_err(), "groq needs a key file");
    let c = parse(text("[processor]\napi_key_file = \"/run/secrets/groq\"")).unwrap();
    let p = c.processor.as_ref().unwrap();
    assert_eq!((p.provider.as_str(), p.model.as_str(), p.timeout_secs), ("groq", "whisper-large-v3-turbo", 120));
    assert_eq!(p.settings().url(), "https://api.groq.com/openai/v1/audio/transcriptions");
    assert!(c.has(Role::Worker) && c.worker.is_none());
    assert_eq!(p.max_request_mb, 24);
    assert!(parse(text("[processor]\napi_key_file = \"k\"\nmax_request_mb = 0")).is_err());
    // another service, same interface
    let m = parse(text("[processor]\nprovider = \"openai-compatible\"\nendpoint = \"https://api.stt.example\"\nmodel = \"stt-large\"\nname = \"mistral\"")).unwrap();
    assert_eq!(m.processor.as_ref().unwrap().name(), "mistral");
    // not next to a local model, not without the worker role, not over plain http
    assert!(parse(text("[worker]\nmodel = \"m.bin\"\n[processor]\napi_key_file = \"k\"")).is_err());
    assert!(parse("roles = [\"cache\"]\n[processor]\napi_key_file = \"k\"".into()).is_err());
    assert!(parse(text("[processor]\nprovider = \"openai-compatible\"\nendpoint = \"http://api.stt.example\"")).is_err());
    assert!(parse(text("[processor]\napi_key_file = \"k\"\napi_key = \"gsk_x\"")).is_err(), "no key in the config");
    // the cloud entrance takes the processor's name and its minimum billing
    let key = "09".repeat(32);
    let cloud = |extra: &str| text(&format!("[processor]\napi_key_file = \"k\"\n[cloud]\ngate_keys = [\"{key}\"]\n{extra}"));
    let c = parse(cloud("")).unwrap();
    let cc = c.cloud.as_ref().unwrap().to_config_for(c.processor.as_ref()).unwrap();
    assert_eq!((cc.processor.as_str(), cc.min_billed_secs), ("groq", 10));
    assert!(cc.external_processor, "an outside processor serves paid grants");
    assert_eq!((cc.trial.secs, cc.subscription.secs), (3600, 54_000));
    let c = parse(cloud("processor = \"x\"\nmin_billed_secs = 3\ntrial_minutes_total = 30\nsubscription_minutes_per_month = 100")).unwrap();
    let cc = c.cloud.as_ref().unwrap().to_config_for(c.processor.as_ref()).unwrap();
    assert_eq!((cc.processor.as_str(), cc.min_billed_secs, cc.trial.secs, cc.subscription.secs), ("x", 3, 1800, 6000));
}

#[tokio::test]
async fn health_reports_external_audio_without_breaking_v1_readers() {
    use nurvoice_proto::api::{Health, Host, JobClass, ModelStatus, Vram};
    use nurvoice_proto::placement::NodeSpeed;
    use nurvoice_server::{app, config::Config};

    // Freeze the pre-capability api::Health reader used by the iOS core.
    // In particular, keep the actual wire types for roles and closed enums.
    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct LegacyHealth {
        protocol: u32,
        version: String,
        roles: Roles,
        device: Option<DeviceId>,
        own: Option<bool>,
        #[serde(default)]
        former_devices: Vec<DeviceId>,
        name: Option<String>,
        model: Option<ModelStatus>,
        vram: Option<Vram>,
        #[serde(default)]
        queue_len: u32,
        running: Option<JobClass>,
        #[serde(default)]
        dictation_active: bool,
        #[serde(default)]
        hosts: Vec<Host>,
        #[serde(default)]
        speeds: Vec<NodeSpeed>,
    }

    for text in [
        "profile = 'gpu'\n[processor]\napi_key_file = 'unused'",
        include_str!("../../../deploy/server/server.cloud.example.toml"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg: Config = toml::from_str(text).unwrap();
        cfg.data_dir = dir.path().to_owned();
        cfg.check().unwrap();
        let server = app::build(&cfg, None).unwrap();
        for peer in [Peer::local(), Peer::network()] {
            let request = Request::get("/health")
                .extension(peer)
                .body(Body::empty())
                .unwrap();
            let response = server.app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let current: Health = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(current.external_processor, Some(true));
            assert_eq!(current.roles, Roles::COMPUTE);
            let old: LegacyHealth = serde_json::from_slice(&bytes).unwrap();
            let mut original: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                original
                    .as_object_mut()
                    .unwrap()
                    .remove("external_processor"),
                Some(true.into())
            );
            assert_eq!(old, serde_json::from_value(original.clone()).unwrap());
            original["gpu_wait_since_ms"] = 123.into();
            assert_eq!(old, serde_json::from_value(original.clone()).unwrap());
            assert_eq!(
                serde_json::from_value::<Health>(original)
                    .unwrap()
                    .external_processor,
                None
            );
        }
    }
}

#[tokio::test]
async fn cloud_requires_a_grant_even_on_the_owner_socket() {
    use nurvoice_server::{app, config::Config};
    let dir = tempfile::tempdir().unwrap();
    let text = include_str!("../../../deploy/server/server.cloud.example.toml")
        .replace("[listen]", "[listen]\nunix = true");
    let mut cfg: Config = toml::from_str(&text).unwrap();
    cfg.data_dir = dir.path().to_owned();
    cfg.check().unwrap();
    assert!(!cfg.local_without_token);
    let server = app::build(&cfg, None).unwrap();
    let (ct, body) = common::multipart(&[], &wav(1.0));
    let req = Request::post("/v1/audio/transcriptions")
        .extension(Peer::local())
        .header("content-type", ct)
        .body(Body::from(body))
        .unwrap();
    assert_eq!(server.app.oneshot(req).await.unwrap().status(), 401);
    let err = toml::from_str::<Config>(&format!("local_without_token = true\n{text}")).unwrap_err();
    assert!(err.to_string().contains("requires grants"));
}
