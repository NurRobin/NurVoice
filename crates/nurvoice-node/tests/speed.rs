//! Measured speed: `/health` reports it, a restart keeps it, the benchmark
//! runs once on a warm model.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use common::{From, call, config, heard, tokens};
use nurvoice_node::{
    BackendStatus, BoxFuture, CancelToken, Node, Owner, SpeedBook, Submission, TranscribeJob,
    Transcriber,
};
use nurvoice_proto::api::{ApiError, Health, JobClass, JobState, ModelStatus, TranscriptionRequest};

/// Hears 32000 bytes as one audio second and computes 100 times faster than
/// that. Reports its model as warm.
#[derive(Default)]
struct Timed {
    calls: AtomicU32,
}

impl Transcriber for Timed {
    fn transcribe<'a>(
        &'a self,
        job: &'a TranscribeJob,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Result<nurvoice_proto::api::TranscriptionVerbose, ApiError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let audio_s = job.audio.bytes.len() as f64 / 32_000.0;
            tokio::time::sleep(Duration::from_secs_f64(audio_s / 100.0)).await;
            let mut r = heard("x");
            r.model = Some("whisper-turbo-q8".into());
            r.duration = audio_s;
            Ok(r)
        })
    }

    fn status(&self) -> BackendStatus {
        BackendStatus {
            model: Some(ModelStatus {
                name: "whisper-turbo-q8".into(),
                loaded: true,
                backend: None,
                speakers: false,
            }),
            vram: None,
        }
    }
}

fn node(engine: Arc<Timed>, book: Arc<SpeedBook>, bench: bool) -> Node {
    Node::builder(config())
        .tokens(tokens())
        .transcriber(engine)
        .speeds(book)
        .benchmark(bench)
        .build()
}

async fn run_job(node: &Node, audio_s: usize) {
    let (job, _) = node
        .submit(Submission {
            request: TranscriptionRequest::default(),
            audio: nurvoice_node::Audio::new(vec![0u8; audio_s * 32_000].into(), None, None),
            class: JobClass::Own,
            owner: Owner::Local,
            client: None,
        })
        .unwrap();
    for _ in 0..200 {
        if node.job(&job.id).unwrap().state == JobState::Done {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("job did not finish");
}

async fn health(node: &Node, from: From) -> serde_json::Value {
    let req = Request::get("/health").body(Body::empty()).unwrap();
    call(node, from, req).await.json()
}

#[tokio::test]
async fn health_reports_the_measured_speed_and_a_restart_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("speeds.json");
    let n = node(Arc::default(), Arc::new(SpeedBook::open(&path)), false);

    // nothing measured yet: the model is listed, with no rate
    let h = health(&n, From::Local).await;
    assert_eq!(h["speeds"][0]["model"], "whisper-turbo-q8");
    assert_eq!(h["speeds"][0]["loaded"], true);
    assert_eq!(h["speeds"][0]["rate"], 0.0);

    run_job(&n, 40).await;
    let h = health(&n, From::Local).await;
    let s = &h["speeds"][0];
    assert_eq!(s["model_class"], "whisper_large");
    assert_eq!(s["samples"], 1);
    let rate = s["rate"].as_f64().unwrap();
    assert!((60.0..=110.0).contains(&rate), "rate {rate}");
    assert_eq!(s["queued_audio_s"], 0.0);

    // the numbers do not reach a caller without a token
    let public = health(&n, From::Net(None)).await;
    assert!(public.get("speeds").is_none());
    let typed: Health = serde_json::from_value(h).unwrap();
    assert_eq!(typed.speeds.len(), 1);

    // a restart keeps them
    tokio::time::sleep(Duration::from_millis(200)).await;
    let again = SpeedBook::open(&path);
    let kept = again.get("whisper-turbo-q8").unwrap();
    assert_eq!(kept.samples, 1);
    assert!((kept.rate - rate).abs() < 1e-6);
}

#[tokio::test]
async fn the_benchmark_runs_once_after_the_first_job_and_gives_a_start_value() {
    let engine = Arc::new(Timed::default());
    let book = Arc::new(SpeedBook::in_memory());
    let n = node(engine.clone(), book.clone(), true);

    // short jobs teach no rate, so the benchmark has to
    run_job(&n, 2).await;
    for _ in 0..200 {
        if book.get("whisper-turbo-q8").is_some_and(|s| s.rate > 0.0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let s = book.get("whisper-turbo-q8").unwrap();
    assert!(s.rate > 40.0 && s.rate < 110.0, "rate {}", s.rate);
    assert_eq!(s.samples, 1);
    assert_eq!(engine.calls.load(Ordering::SeqCst), 2, "the job and the benchmark");

    // not again
    run_job(&n, 2).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(engine.calls.load(Ordering::SeqCst), 3);
}

/// A long admission wait, even for the benchmark. The first job and the
/// benchmark both reload (e.g. the child changed priority while waiting).
#[derive(Default)]
struct WaitingGpu(AtomicU32);

impl Transcriber for WaitingGpu {
    fn status(&self) -> BackendStatus {
        let mut status = Timed::default().status();
        let model = status.model.as_mut().unwrap();
        model.loaded = self.0.load(Ordering::SeqCst) != 0;
        model.backend = Some("cuda".into());
        status
    }

    fn transcribe<'a>(
        &'a self, job: &'a TranscribeJob, _: CancelToken,
    ) -> BoxFuture<'a, Result<nurvoice_proto::api::TranscriptionVerbose, ApiError>> {
        use nurvoice_proto::timeline::Reason;
        Box::pin(async move {
            let call = self.0.fetch_add(1, Ordering::SeqCst);
            let p = &job.progress;
            p.set_gpu_wait(Some("busy".into()));
            p.mark(Reason::WaitingGpu);
            tokio::time::sleep(Duration::from_secs(254)).await;
            p.set_gpu_wait(None);
            if call <= 1 {
                p.mark(Reason::Loading);
                p.model_loaded(Duration::from_millis(500 + 100 * call as u64));
            }
            if call == 2 {
                // A failed attempt yielded to dictation. Its load must not
                // turn the successful warm retry into a cold sample.
                p.mark(Reason::Loading);
                p.model_loaded(Duration::from_secs(12));
                p.mark(Reason::Transcribing);
                p.mark(Reason::Retry);
                p.mark(Reason::Queued);
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
            p.mark(Reason::Transcribing);
            let mut r = heard("x");
            r.model = Some("whisper-turbo-q8".into());
            r.duration = job.audio.bytes.len() as f64 / 32_000.0;
            let millis = match call { 1 => 772, 3 => 1000, _ => 670 };
            p.computed(Duration::from_millis(millis));
            Ok(r)
        })
    }
}

#[tokio::test(start_paused = true)]
async fn admission_and_dictation_never_teach_the_benchmark_rate_fixed_or_load_times() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("speeds.json");
    std::fs::write(&path, serde_json::json!({"whisper-turbo-q8": {
        "model": "whisper-turbo-q8", "rate": 37.9, "fixed_s": 58.45,
        "cold_load_s": 256.59, "samples": 6
    }}).to_string()).unwrap();
    let n = Node::builder(config()).transcriber(Arc::new(WaitingGpu::default()))
        .speeds(Arc::new(SpeedBook::open(&path))).benchmark(true).build();
    n.select_speed_backend("whisper-turbo-q8", true);
    assert_eq!(n.health().speeds[0].samples, 0);
    async fn run(n: &Node, seconds: usize) {
        let (job, _) = n.submit(Submission {
            request: TranscriptionRequest::default(),
            audio: nurvoice_node::Audio::new(vec![0; seconds * 32_000].into(), None, None),
            class: JobClass::Own, owner: Owner::Local, client: None,
        }).unwrap();
        assert_eq!(n.wait(&job.id).await.unwrap().state, JobState::Done);
    }
    run(&n, 16).await;
    assert_eq!(n.health().speeds[0].cold_load_s, 0.5);
    tokio::time::sleep(Duration::from_secs(255)).await;
    let benchmark = n.health().speeds.remove(0);
    let rate = nurvoice_node::speed::BENCH_SECONDS / 0.772;
    assert_eq!(benchmark.rate, rate);
    assert_eq!(benchmark.cold_load_s, 0.6);
    run(&n, 16).await;
    let short = n.health().speeds.remove(0);
    let fixed = 0.670 - 16.0 / rate;
    assert_eq!(short.fixed_s, fixed);
    assert_eq!(short.cold_load_s, 0.6);
    run(&n, 30).await;
    let long = n.health().speeds.remove(0);
    assert_eq!(long.samples, 3);
    assert!((long.rate - (0.7 * rate + 0.3 * 30.0 / (1.0 - fixed))).abs() < 1e-9);
}

#[tokio::test]
async fn the_benchmark_is_off_unless_asked_for() {
    let engine = Arc::new(Timed::default());
    let book = Arc::new(SpeedBook::in_memory());
    let n = node(engine.clone(), book.clone(), false);
    run_job(&n, 2).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(engine.calls.load(Ordering::SeqCst), 1);
    assert!(book.get("whisper-turbo-q8").is_none_or(|s| s.rate == 0.0));
}

/// The model gets loaded by something that is not a job of this node (the
/// daemon's own dictation, a download that was loaded): the benchmark runs
/// then, once, with no job and no timer.
#[tokio::test(flavor = "multi_thread")]
async fn the_benchmark_runs_when_the_model_is_loaded_not_only_after_a_job() {
    let engine = Arc::new(Timed::default());
    let book = Arc::new(SpeedBook::in_memory());
    let n = node(engine.clone(), book.clone(), true);
    // nothing was told: nothing runs, however long it waits
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(engine.calls.load(Ordering::SeqCst), 0);
    assert!(book.get("whisper-turbo-q8").is_none());

    n.model_ready();
    for _ in 0..200 {
        if book.get("whisper-turbo-q8").is_some_and(|s| s.rate > 0.0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let s = book.get("whisper-turbo-q8").expect("the benchmark ran");
    assert!(s.rate > 10.0, "{s:?}");
    assert_eq!(engine.calls.load(Ordering::SeqCst), 1);

    // measured: a further load changes nothing
    n.model_ready();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(engine.calls.load(Ordering::SeqCst), 1);
}

struct UnusableBenchmark {
    calls: AtomicU32,
    elapsed: Option<Duration>,
    model: &'static str,
}

impl Transcriber for UnusableBenchmark {
    fn status(&self) -> BackendStatus {
        BackendStatus {
            model: Some(ModelStatus {
                name: "gpu".into(),
                loaded: true,
                backend: None,
                speakers: false,
            }),
            vram: None,
        }
    }
    fn speed_backend(&self) -> Option<(&str, bool)> {
        Some(("gpu", true))
    }
    fn transcribe<'a>(
        &'a self,
        work: &'a TranscribeJob,
        _: CancelToken,
    ) -> BoxFuture<'a, Result<nurvoice_proto::api::TranscriptionVerbose, ApiError>> {
        Box::pin(async move {
            use nurvoice_proto::timeline::Reason;
            work.progress.mark(Reason::WaitingGpu);
            work.progress.mark(Reason::Transcribing);
            let mut r = heard("ok");
            if work.progress.benchmark_model().is_some() {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if let Some(duration) = self.elapsed {
                    work.progress.computed(duration);
                }
                r.model = Some(self.model.into());
            }
            r.duration = 60.0;
            Ok(r)
        })
    }
}

#[tokio::test]
async fn success_without_time_does_not_repeat_benchmark_after_each_job() {
    assert_one_attempt(None, "gpu").await;
    assert_one_attempt(Some(Duration::ZERO), "gpu").await;
}

#[tokio::test]
async fn benchmark_of_another_model_does_not_teach_the_requested_one() {
    assert_one_attempt(Some(Duration::from_secs(1)), "another").await;
}

async fn assert_one_attempt(elapsed: Option<Duration>, model: &'static str) {
    let t = Arc::new(UnusableBenchmark { calls: AtomicU32::new(0), elapsed, model });
    let n = Node::builder(config())
        .transcriber(t.clone())
        .benchmark(true)
        .build();
    for _ in 0..3 {
        let (j, _) = n
            .submit(Submission {
                request: Default::default(),
                class: JobClass::Own,
                owner: Owner::Local,
                client: None,
                audio: nurvoice_node::Audio::new("abc".into(), None, None),
            })
            .unwrap();
        assert_eq!(n.wait(&j.id).await.unwrap().state, JobState::Done);
        tokio::task::yield_now().await;
    }
    assert_eq!(n.health().speeds[0].samples, 0);
    assert_eq!(t.calls.load(Ordering::SeqCst), 1);
}

struct HoldAttempt(tokio::sync::mpsc::UnboundedSender<nurvoice_node::Progress>);
impl Transcriber for HoldAttempt {
    fn transcribe<'a>(&'a self, work: &'a TranscribeJob, cancel: CancelToken)
        -> BoxFuture<'a, Result<nurvoice_proto::api::TranscriptionVerbose, ApiError>> {
        Box::pin(async move {
            self.0.send(work.progress.clone()).unwrap();
            cancel.cancelled().await;
            Err(ApiError::new(nurvoice_proto::api::ErrorCode::Cancelled, "cancelled"))
        })
    }
}

#[tokio::test(start_paused = true)]
async fn poll_must_follow_retried_job_into_gpu_wait() {
    use nurvoice_proto::endpoints::job_result_path;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let n = Node::builder(config()).transcriber(Arc::new(HoldAttempt(tx))).build();
    let (j, _) = n.submit(Submission {
        request: Default::default(), class: JobClass::Foreign, owner: Owner::Local, client: None,
        audio: nurvoice_node::Audio::new("abc".into(), None, None),
    }).unwrap();
    let old = rx.recv().await.unwrap();
    let path = format!("{}&gpu=false", job_result_path(&j.id, 55));
    let mut poll = std::pin::pin!(call(&n, From::Local, common::get(&path)));
    // Register the poll before interrupting the first attempt.
    tokio::select! { biased; _ = &mut poll => panic!("early reply"), _ = std::future::ready(()) => {} }
    n.set_dictation_active(true);
    while n.job(&j.id).unwrap().state != JobState::Queued { tokio::task::yield_now().await; }
    n.set_dictation_active(false);
    let new = rx.recv().await.unwrap();
    new.set_gpu_wait(Some("busy".into()));
    assert!(n.health().waiting_for_gpu());
    assert!(n.job(&j.id).unwrap().gpu_wait_ms.is_some());
    let reply = tokio::time::timeout(Duration::from_secs(2), &mut poll).await.unwrap();
    assert!(reply.json()["gpu_wait_ms"].is_number(), "{}", reply.text());
    drop(old);
    n.cancel(&j.id).unwrap();
}
