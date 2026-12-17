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
