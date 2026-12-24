//! The worker role against the protocol stub of nurvoice-asr: decoding,
//! the child conversation, cancelling, unloading after idle time.
#![cfg(feature = "worker")]

mod common;

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use common::*;
use http_body_util::Full;
use nurvoice_net::client::TcpRoute;
use nurvoice_node::{Node, NodeConfig, Transcriber};
use nurvoice_proto::api::{Job, JobState, Roles};
use nurvoice_proto::sync::DeviceId;
use nurvoice_server::worker::{AsrWorker, WorkerConfig};
use tokio::net::TcpListener;

fn wav(seconds: f64) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 16_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::new(&mut out, spec).unwrap();
    for i in 0..(seconds * 16_000.0) as usize {
        w.write_sample(((i as f32 * 0.03).sin() * 3000.0) as i16)
            .unwrap();
    }
    w.finalize().unwrap();
    out.into_inner()
}

fn stub_worker(unload_after: Duration) -> Arc<AsrWorker> {
    named_stub("stub", unload_after, false)
}

fn named_stub(model: &str, unload_after: Duration, gpu: bool) -> Arc<AsrWorker> {
    Arc::new(AsrWorker::new(WorkerConfig {
        asr_exe: env!("CARGO_BIN_EXE_server-asr-stub").into(),
        model: "/nowhere/model.bin".into(),
        engine: None,
        gpu,
        gpu_wait: nurvoice_gpu::GpuWait::Never,
        gpu_min_free_vram_mb: 2560,
        model_name: model.into(),
        unload_after,
        ffmpeg: None,
        beam_size: 1,
        threads: 0,
        vad_model: None,
        language: None,
    }))
}

async fn worker_node(
    unload_after: Duration,
) -> (
    Node,
    Arc<AsrWorker>,
    TcpRoute,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let w = stub_worker(unload_after);
    let mut cfg = NodeConfig::new(DeviceId::from_bytes([4; 16]), "worker", Roles::COMPUTE);
    cfg.concurrency = 1;
    // the tests talk to the worker over loopback TCP without a token
    cfg.loopback_without_token = true;
    let node = Node::builder(cfg).transcriber(w.clone()).build();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let server = tokio::spawn(nurvoice_net::server::serve_tcp(l, node.net_handler()));
    (
        node,
        w,
        TcpRoute::parse(&format!("http://{addr}"), None).unwrap(),
        server,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gpu_wait_moves_a_foreign_job_once_to_the_local_asr_stub() {
    use nurvoice_proto::endpoints::job_result_path;
    use nurvoice_server::router::{Link, NodeEntry, RouterConfig};

    let (engine, _blocked) = Fake::gated("fast");
    engine.gpu_wait.store(true, std::sync::atomic::Ordering::SeqCst);
    let gpu = FakeNode::start_measured(engine, 10, Some(70.0)).await;
    // A gateway paired as foreign sees no timeline or GPU diagnostics.
    let mut target = gpu.target();
    target.token = FOREIGN.into();
    let remote = NodeEntry {
        name: "fast".into(),
        link: Link::Remote { target, foreign_token: None },
        own: false,
    };
    let local = Node::builder(NodeConfig::new(DeviceId::from_bytes([6; 16]), "cpu", Roles::COMPUTE))
        .tokens(Arc::new(client_tokens()))
        .transcriber(stub_worker(Duration::from_secs(60)))
        .build();
    let cpu = NodeEntry { name: "cpu".into(), link: Link::Local(local.clone()), own: true };
    let limit = Duration::from_secs(1);
    let cfg = RouterConfig { gpu_wait_max: limit, ..quick() };
    let rs = router_server(vec![remote, cpu], cfg).await;
    let audio = wav(0.5);
    let start = std::time::Instant::now();
    let r = upload(&rs.route, Some(FOREIGN), &[("async", "true")], &audio).await;
    assert_eq!(r.status, 202, "{}", r.text());
    let submitted: Job = serde_json::from_slice(&r.body).unwrap();
    let id = submitted.id;
    until("waiting for admission", || gpu.node.health().gpu_wait_since_ms.is_some()).await;
    assert!(gpu.node.job(&id).unwrap().gpu_wait_ms.is_some());
    assert!(local.job(&id).is_err());

    let path = job_result_path(&id, 8);
    let reply = get(&rs.route, &path, Some(FOREIGN)).await;
    let done: Job = serde_json::from_slice(&reply.body).unwrap();
    assert!(start.elapsed() >= limit);
    assert_eq!(done.state, JobState::Done, "{}", reply.text());
    assert_eq!(done.node, Some(local.config().device));
    assert_eq!(done.id, id);
    assert_eq!(done.gpu_wait_ms, None);
    let result = done.result.as_ref().unwrap();
    assert_eq!(result.job_id, Some(id));
    assert_eq!(result.text, "stub: 8000 samples");
    assert_eq!(local.job(&id).unwrap().state, JobState::Done);
    until("old job cancelled", || gpu.node.job(&id).unwrap().state == JobState::Cancelled).await;
    assert!(gpu.node.health().gpu_wait_since_ms.is_none());
    let replay = upload_with(
        &rs.route, Some(FOREIGN), &[("response_format", "text")], &audio,
        &[("Idempotency-Key", id.to_string())],
    ).await;
    assert_eq!(replay.text(), "stub: 8000 samples\n");
    let list = get(&rs.route, "/v1/jobs", Some(FOREIGN)).await;
    assert_eq!(serde_json::from_slice::<Vec<Job>>(&list.body).unwrap(), [done]);
    assert_eq!(gpu.engine.started().len(), 1);
}

#[tokio::test]
async fn a_free_gpu_beats_the_slow_cpu_on_the_first_upload_after_upgrade() {
    use nurvoice_node::SpeedBook;

    const MODEL: &str = "ggml-large-v3-turbo-q8_0";
    let dir = tempfile::tempdir().unwrap();
    let worker = |name: &str, device: u8, gpu, rate: f64, fixed: f64, load: f64, samples: u32| {
        let path = dir.path().join(format!("{name}.json"));
        let old = serde_json::json!({(MODEL): {"model": MODEL, "rate": rate,
            "fixed_s": fixed, "cold_load_s": load, "samples": samples}});
        std::fs::write(&path, old.to_string()).unwrap();
        Node::builder(NodeConfig::new(DeviceId::from_bytes([device; 16]), name, Roles::COMPUTE))
            .tokens(Arc::new(client_tokens()))
            .transcriber(named_stub(MODEL, Duration::from_secs(60), gpu))
            .speeds(Arc::new(SpeedBook::open(&path)))
            .build()
    };
    let cpu = worker("cpu", 6, false, 0.167, 58.29, 0.835, 2);
    let gpu = worker("gpu", 7, true, 37.9, 58.45, 256.59, 6);
    let slow = &cpu.health().speeds[0];
    assert_eq!((slow.rate, slow.fixed_s, slow.samples), (0.167, 58.29, 2));
    assert_eq!(gpu.health().speeds[0].samples, 0);
    assert_gpu_wins(cpu, gpu).await;
}

async fn assert_gpu_wins(cpu: Node, gpu: Node) {
    use nurvoice_proto::endpoints::job_result_path;
    use nurvoice_server::router::{Link, NodeEntry};
    // Put the CPU first so that a tie would fail this test.
    let rs = router_server(vec![
        NodeEntry { name: "cpu".into(), link: Link::Local(cpu.clone()), own: true },
        NodeEntry { name: "gpu".into(), link: Link::Local(gpu.clone()), own: true },
    ], quick()).await;
    let reply = upload(&rs.route, Some(FOREIGN), &[("async", "true")], &wav(15.8)).await;
    let id = serde_json::from_slice::<Job>(&reply.body).unwrap().id;
    let reply = get(&rs.route, &job_result_path(&id, 5), Some(FOREIGN)).await;
    let done: Job = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(done.state, JobState::Done);
    assert_eq!(done.node, Some(gpu.config().device));
    assert!(cpu.job(&id).is_err());
}

const TURBO: &str = "ggml-large-v3-turbo-q8_0";
fn timed_worker(name: &str, device: u8, gpu: bool, book: Arc<nurvoice_node::SpeedBook>) -> Node {
    Node::builder(NodeConfig::new(DeviceId::from_bytes([device; 16]), name, Roles::COMPUTE))
        .tokens(Arc::new(client_tokens()))
        .transcriber(named_stub(TURBO, Duration::from_secs(60), gpu))
        .speeds(book)
        .build()
}

#[test]
fn cpu_to_gpu_after_clean_cpu_benchmark() {
    use nurvoice_node::SpeedBook;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("speeds.json");
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let old = Arc::new(SpeedBook::open(&path));
    let previous = rt.block_on(async { timed_worker("formerly-cpu", 7, false, old.clone()) });
    old.record_benchmark(TURBO, 30.0, 180.0, 1);
    old.record_own(TURBO, 15.8, Duration::from_secs(153), None, 2);
    assert!(previous.health().speeds[0].fixed_s > 58.0);
    drop(previous);
    drop(old);
    rt.block_on(async {
        let gpu = timed_worker("now-gpu", 7, true, Arc::new(SpeedBook::open(&path)));
        let cpu_book = Arc::new(SpeedBook::in_memory());
        cpu_book.record_benchmark(TURBO, 30.0, 175.5, 1);
        cpu_book.record_own(TURBO, 15.8, Duration::from_secs(150), None, 2);
        let cpu = timed_worker("cpu", 6, false, cpu_book);
        assert_gpu_wins(cpu, gpu).await;
    });
}

#[test]
fn gpu_to_cpu_must_not_announce_gpu_rate() {
    use nurvoice_node::SpeedBook;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("speeds.json");
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let old = Arc::new(SpeedBook::open(&path));
    let previous = rt.block_on(async { timed_worker("gpu", 7, true, old.clone()) });
    old.record_benchmark(TURBO, 37.9, 1.0, 1);
    assert_eq!(previous.health().speeds[0].rate, 37.9);
    drop(previous);
    drop(old);
    let cpu = rt.block_on(async { timed_worker("cpu", 7, false, Arc::new(SpeedBook::open(&path))) });
    assert_ne!(cpu.health().speeds[0].rate, 37.9);
}

#[tokio::test]
async fn inactive_legacy_model_must_not_decide_a_new_models_route() {
    use nurvoice_node::SpeedBook;
    const CURRENT: &str = "whisper-medium";
    let dir = tempfile::tempdir().unwrap();
    let worker = |name: &str, device: u8, gpu: bool, rate: f64, fixed: f64, load: f64| {
        let path = dir.path().join(format!("{name}.json"));
        let old = serde_json::json!({
            (TURBO): {"model": TURBO, "rate": rate, "fixed_s": fixed,
                             "cold_load_s": load, "samples": 2},
            (CURRENT): {"model": CURRENT, "rate": rate, "fixed_s": fixed,
                        "cold_load_s": load, "samples": 2}
        });
        std::fs::write(&path, old.to_string()).unwrap();
        Node::builder(NodeConfig::new(DeviceId::from_bytes([device; 16]), name, Roles::COMPUTE))
            .tokens(Arc::new(client_tokens()))
            .transcriber(named_stub(CURRENT, Duration::from_secs(60), gpu))
            .speeds(Arc::new(SpeedBook::open(&path)))
            .build()
    };
    let cpu = worker("cpu", 6, false, 0.167, 58.29, 0.835);
    let gpu = worker("gpu", 7, true, 37.9, 58.45, 256.59);
    let snapshot = gpu.health().speeds;
    assert_eq!(snapshot.iter().find(|s| s.model == CURRENT).unwrap().samples, 0);
    assert_gpu_wins(cpu, gpu).await;
    assert_eq!(snapshot.len(), 1);
}

#[tokio::test]
async fn a_short_wav_moves_to_the_measured_cpu_after_a_long_gpu_wait() {
    use axum::{Json, body::to_bytes, http::Uri, middleware::map_response, response::{IntoResponse, Response}};
    use nurvoice_node::{NetHandler, SpeedBook};
    use nurvoice_proto::{api::Health, endpoints::job_result_path};
    use nurvoice_server::router::{Link, NodeEntry};

    const MODEL: &str = "ggml-large-v3-turbo-q8_0";
    // The real job endpoint stays. Only the reported wait is moved ahead,
    // and both nodes name the same model class.
    async fn replay(uri: Uri, response: Response) -> Response {
        if uri.path() == "/health" {
            let body = to_bytes(response.into_body(), 65536).await.unwrap();
            let mut health: Health = serde_json::from_slice(&body).unwrap();
            health.speeds[0].model = MODEL.into();
            return Json(health).into_response();
        }
        if uri.path().ends_with("/result") && response.status().is_success() {
            let body = to_bytes(response.into_body(), 65536).await.unwrap();
            let mut job: Job = serde_json::from_slice(&body).unwrap();
            if job.gpu_wait_ms.is_some() {
                job.gpu_wait_ms = Some(225_360);
            }
            return Json(job).into_response();
        }
        response
    }
    let (engine, _blocked) = Fake::gated("gpu");
    engine.gpu_wait.store(true, std::sync::atomic::Ordering::SeqCst);
    let gpu = FakeNode::start_measured(engine, 10, Some(70.0)).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut target = gpu.target();
    target.urls = vec![format!("http://{}", listener.local_addr().unwrap())];
    target.token = FOREIGN.into();
    let app = gpu.node.router().layer(map_response(replay));
    tokio::spawn(nurvoice_net::server::serve_tcp(listener, NetHandler::for_router(app)));
    let remote = NodeEntry { name: "gpu".into(), link: Link::Remote { target, foreign_token: None }, own: true };

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("speeds.json");
    let old = serde_json::json!({(MODEL): {"model": MODEL, "rate": 0.16677181696994195,
        "fixed_s": 58.28829188075565, "cold_load_s": 82.42018111615066, "samples": 2}});
    std::fs::write(&path, old.to_string()).unwrap();
    let speeds = Arc::new(SpeedBook::open(&path));
    let local = Node::builder(NodeConfig::new(DeviceId::from_bytes([6; 16]), "cpu", Roles::COMPUTE))
        .tokens(Arc::new(client_tokens()))
        .transcriber(named_stub(MODEL, Duration::from_secs(60), false))
        .speeds(speeds.clone())
        .build();
    let cpu = NodeEntry { name: "cpu".into(), link: Link::Local(local.clone()), own: true };
    let rs = router_server(vec![remote, cpu], quick()).await;
    let audio = wav(15.8345625);
    let r = upload(&rs.route, Some(FOREIGN), &[("async", "true")], &audio).await;
    let id = serde_json::from_slice::<Job>(&r.body).unwrap().id;
    let reply = get(&rs.route, &job_result_path(&id, 5), Some(FOREIGN)).await;
    let done: Job = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(done.state, JobState::Done);
    assert_eq!(done.node, Some(local.config().device));
    assert_eq!(done.result.unwrap().job_id, Some(id));
    let learned = speeds.get(MODEL).unwrap();
    assert!(learned.cold_load_s < 5.0, "{learned:?}");
    assert_eq!(learned.samples, 2);
    until("GPU job cancelled", || gpu.node.job(&id).unwrap().state == JobState::Cancelled).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transcribes_through_the_child_and_unloads_when_idle() {
    let (_node, w, route, server) = worker_node(Duration::from_millis(300)).await;
    assert!(!w.status().model.unwrap().loaded);
    let r = upload(&route, None, &[("response_format", "text")], &wav(1.0)).await;
    assert_eq!(
        (r.status.as_u16(), r.text().as_str()),
        (200, "stub: 16000 samples\n")
    );
    let r = upload(
        &route,
        None,
        &[("response_format", "verbose_json")],
        &wav(0.5),
    )
    .await;
    let v = r.json();
    assert_eq!(v["text"], "stub: 8000 samples");
    assert_eq!(v["duration"], 0.5);
    assert_eq!(v["model"], "stub");
    assert_eq!(v["segments"][0]["end"], 0.5);
    let m = w.status().model.unwrap();
    assert!(m.loaded);
    assert_eq!(m.backend.as_deref(), Some("cpu"));
    until("the model is unloaded", || {
        !w.status().model.unwrap().loaded
    })
    .await;
    // and comes back for the next job
    let r = upload(&route, None, &[("response_format", "text")], &wav(0.25)).await;
    assert_eq!(r.text(), "stub: 4000 samples\n");
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_job_aborts_the_child_and_the_next_one_runs() {
    let (node, _w, route, server) = worker_node(Duration::from_secs(60)).await;
    let r = upload(
        &route,
        None,
        &[("async", "true"), ("prompt", "hold")],
        &wav(0.2),
    )
    .await;
    assert_eq!(r.status, 202, "{}", r.text());
    let job: Job = serde_json::from_slice(&r.body).unwrap();
    until("the job runs", || {
        node.job(&job.id)
            .is_ok_and(|j| j.state == JobState::Running)
    })
    .await;
    let r = send(
        &route,
        request("DELETE", &format!("/v1/jobs/{}", job.id), None)
            .body(Full::new(Bytes::new()))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text());
    until("the job is cancelled", || {
        node.job(&job.id)
            .is_ok_and(|j| j.state == JobState::Cancelled)
    })
    .await;
    let r = upload(&route, None, &[("response_format", "text")], &wav(0.1)).await;
    assert_eq!(r.text(), "stub: 1600 samples\n");
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_formats_without_ffmpeg_are_refused() {
    let (_node, _w, route, server) = worker_node(Duration::from_secs(60)).await;
    let r = upload(&route, None, &[], b"\x00\x00\x00\x20ftypM4A not really").await;
    assert_eq!(r.status, 415, "{}", r.text());
    assert_eq!(r.json()["error"]["code"], "unsupported_media");
    server.abort();
}

/// A few megabytes can hold hours of audio, and hours decoded are more
/// memory than the server may take. For a client with a daily limit the
/// decoder stops at what is left of its day. The stand-in for ffmpeg here
/// never stops writing samples: without that stop the upload would be
/// read up to the six hours any upload may hold (1.4 GB) and refused as
/// too large, not as beyond the day.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_with_a_daily_limit_is_decoded_no_further_than_its_rest() {
    use nurvoice_node::{ClientInfo, ClientLimits, StaticTokens};
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let endless = dir.path().join("ffmpeg");
    std::fs::write(&endless, "#!/bin/sh\nexec cat /dev/zero\n").unwrap();
    std::fs::set_permissions(&endless, std::fs::Permissions::from_mode(0o755)).unwrap();
    let w = Arc::new(AsrWorker::new(WorkerConfig {
        asr_exe: env!("CARGO_BIN_EXE_server-asr-stub").into(),
        model: "/nowhere/model.bin".into(),
        engine: None,
        gpu: false,
        gpu_wait: Default::default(),
        gpu_min_free_vram_mb: 2560,
        model_name: "stub".into(),
        unload_after: Duration::from_secs(60),
        ffmpeg: Some(endless),
        beam_size: 1,
        threads: 0,
        vad_model: None,
        language: None,
    }));
    let guest = ClientInfo {
        limits: ClientLimits {
            // two minutes a day
            max_audio_secs_per_day: Some(120),
            ..Default::default()
        },
        ..ClientInfo::own("guest")
    };
    let cfg = NodeConfig::new(DeviceId::from_bytes([4; 16]), "worker", Roles::COMPUTE);
    let node = Node::builder(cfg)
        .tokens(Arc::new(StaticTokens::new().with("guest-token", guest)))
        .transcriber(w.clone())
        .build();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let route = TcpRoute::parse(&format!("http://{}", l.local_addr().unwrap()), None).unwrap();
    let server = tokio::spawn(nurvoice_net::server::serve_tcp(l, node.net_handler()));

    // neither WAV nor Ogg: it goes to "ffmpeg"
    let claims_hours = b"\x00\x00\x00\x20ftypM4A stand-in";
    let r = upload(&route, Some("guest-token"), &[], claims_hours).await;
    assert_eq!(r.status, 429, "{}", r.text());
    assert_eq!(r.json()["error"]["code"], "rate_limited");
    assert!(
        r.json()["error"]["message"].as_str().unwrap().contains("2 min per day"),
        "{}",
        r.text()
    );
    assert!(!w.status().model.unwrap().loaded, "the model never saw it");
    // the attempt counted as a minute, so a second one uses the day up,
    // and from then on uploads end on arrival, without any decoding
    let r = upload(&route, Some("guest-token"), &[], claims_hours).await;
    assert_eq!(r.status, 429, "{}", r.text());
    let r = upload(&route, Some("guest-token"), &[("async", "true")], &wav(0.1)).await;
    assert_eq!(r.status, 202, "{}", r.text());
    let refused: Job = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(refused.state, JobState::Failed);
    server.abort();
}

// Start from a legacy file without any backend information.
fn upgrade_on_gpu(path: &std::path::Path, old_rate: f64, fixed: f64, cpu_first: bool) {
    use nurvoice_node::SpeedBook;
    std::fs::write(path, serde_json::json!({ (TURBO): {
        "model": TURBO, "rate": old_rate, "fixed_s": fixed, "cold_load_s": 0.6, "samples": 6
    }}).to_string()).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    if cpu_first {
        rt.block_on(async { timed_worker("cpu", 6, false, Arc::new(SpeedBook::open(path))) });
    }
    let book = Arc::new(SpeedBook::open(path));
    let n = rt.block_on(async { timed_worker("gpu", 6, true, book.clone()) });
    let first = n.health().speeds.remove(0);
    assert_eq!((first.rate, first.samples, first.fixed_s, first.cold_load_s), (0., 0, 0., 0.));
    assert_eq!(first.from_report().rate, 3.);
    book.record_own(TURBO, 15.8, Duration::from_millis(670), Some(Duration::from_millis(500)), 1);
    book.record_benchmark(TURBO, 30., 1., 2);
    let again = rt.block_on(async { timed_worker("gpu", 6, true, Arc::new(SpeedBook::open(path))) });
    assert_eq!(again.health().speeds[0].rate, 30.);
}

#[test]
fn legacy_cpu_survives_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("speeds.json");
    upgrade_on_gpu(&path, 0.167, 58.29, true);
    let cpu = nurvoice_node::SpeedBook::open(&path).get(TURBO).unwrap();
    assert_eq!((cpu.rate, cpu.fixed_s), (0.167, 58.29));
}

#[test]
fn legacy_gpu_never_teaches_a_cpu_rate() {
    use nurvoice_node::SpeedBook;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("speeds.json");
    upgrade_on_gpu(&path, 37.9, 0.3, false);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let cpu = timed_worker("now-cpu", 6, false, Arc::new(SpeedBook::open(&path)));
        let speeds = Arc::new(SpeedBook::in_memory());
        let gpu = timed_worker("gpu", 7, true, speeds.clone());
        // Faster than an unmeasured CPU, slower than the legacy GPU rate.
        speeds.record_benchmark(TURBO, 30.0, 5.0, 1);
        assert_eq!(cpu.health().speeds[0].samples, 0);
        assert_gpu_wins(cpu, gpu).await;
    });
}

#[tokio::test]
async fn waiting_benchmark_must_not_hide_the_gpu_from_router() {
    use nurvoice_node::SpeedBook;
    use nurvoice_proto::endpoints::job_result_path;
    use nurvoice_server::router::{Link, NodeEntry, RouterConfig};
    let (engine, _gate) = Fake::gated("gpu");
    engine.gpu_wait.store(true, std::sync::atomic::Ordering::SeqCst);
    let speeds = Arc::new(SpeedBook::in_memory());
    speeds.record_benchmark("fake", 37.9, 1., 1);
    let gpu = Node::builder(NodeConfig::new(DeviceId::from_bytes([7; 16]), "gpu", Roles::COMPUTE))
        .tokens(Arc::new(client_tokens())).transcriber(engine.clone()).speeds(speeds).benchmark(true).build();
    gpu.select_speed_backend("fake", true);
    gpu.model_ready();
    until("benchmark started", || engine.classes().len() == 1).await;
    let cpu = Node::builder(NodeConfig::new(DeviceId::from_bytes([6; 16]), "cpu", Roles::COMPUTE))
        .tokens(Arc::new(client_tokens())).transcriber(Fake::new("cpu")).build();
    let rs = router_server(vec![
        NodeEntry { name: "gpu".into(), link: Link::Local(gpu.clone()), own: true },
        NodeEntry { name: "cpu".into(), link: Link::Local(cpu.clone()), own: true },
    ], RouterConfig { gpu_wait_max: Duration::from_secs(1), ..quick() }).await;
    let r = upload(&rs.route, Some(FOREIGN), &[("async", "true")], b"second").await;
    let id = serde_json::from_slice::<Job>(&r.body).unwrap().id;
    let r = get(&rs.route, &job_result_path(&id, 3), Some(FOREIGN)).await;
    let j = serde_json::from_slice::<Job>(&r.body).unwrap();
    assert_eq!((j.state, j.node), (JobState::Done, Some(cpu.config().device)));
}
