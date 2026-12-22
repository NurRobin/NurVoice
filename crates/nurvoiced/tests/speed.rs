//! The desktop worker queue, with a controlled daemon and no hardware.

use nurvoice_node::{Audio, Node, NodeConfig, Owner, SpeedBook, Submission, speed::BENCH_WAV};
use nurvoice_proto::{
    api::{JobClass, JobState, Roles},
    sync::DeviceId,
    timeline::Reason,
};
use nurvoiced::{
    asr::Transcript,
    node::{Daemon, DaemonEngine, EngineState, NodeWork},
    sync::RemoteChange,
};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

struct Controlled {
    out: UnboundedSender<NodeWork>,
    loaded: Mutex<Option<String>>,
}
impl Daemon for Controlled {
    fn transcribe(&self, work: NodeWork) {
        self.out.send(work).unwrap();
    }
    fn cancel(&self, _: u64) {} // Preload is not interruptible.
    fn dictation(&self, _: Vec<f32>, _: Option<String>, _: mpsc::Sender<Result<String, String>>) {
        unreachable!()
    }
    fn synced(&self, _: Vec<RemoteChange>) {}
    fn engine_state(&self) -> EngineState {
        EngineState {
            loaded: self.loaded.lock().unwrap().clone(),
            vram: None,
        }
    }
}
fn setup(
    bench: bool,
) -> (
    Node,
    Arc<Controlled>,
    UnboundedReceiver<NodeWork>,
    Arc<SpeedBook>,
) {
    let (out, rx) = tokio::sync::mpsc::unbounded_channel();
    let daemon = Arc::new(Controlled {
        out,
        loaded: Mutex::default(),
    });
    let engine = DaemonEngine::new(
        daemon.clone(),
        Default::default(),
        "default".into(),
        Default::default(),
    );
    let book = Arc::new(SpeedBook::in_memory());
    let n = Node::builder(NodeConfig::new(
        DeviceId::from_bytes([1; 16]),
        "test",
        Roles::COMPUTE,
    ))
    .transcriber(Arc::new(engine))
    .speeds(book.clone())
    .benchmark(bench)
    .build();
    (n, daemon, rx, book)
}
fn finish(w: NodeWork) {
    let elapsed = Duration::from_millis(770);
    w.progress.computed(elapsed);
    w.reply
        .send(Ok(Transcript {
            text: "ok".into(),
            segments: vec![],
            elapsed,
        }))
        .unwrap();
}
#[tokio::test]
async fn preload_after_cancellation_must_not_reach_warm_retry() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (n, daemon, mut rx, book) = setup(false);
        book.record_benchmark("default", 30.0, 1.0, 1);
        let (job, _) = n
            .submit(Submission {
                request: Default::default(),
                class: JobClass::Foreign,
                owner: Owner::Local,
                client: None,
                audio: Audio::new(BENCH_WAV.into(), None, Some("audio/wav".into())),
            })
            .unwrap();
        let old = rx.recv().await.unwrap();
        old.progress.mark(Reason::Loading);
        n.set_dictation_active(true);
        while n.job(&job.id).unwrap().state != JobState::Queued {
            tokio::task::yield_now().await;
        }
        assert!(old.reply.is_closed());
        // The dictation ends without switching the local model.
        *daemon.loaded.lock().unwrap() = Some("default".into());
        old.progress.model_loaded(Duration::from_secs(12));
        drop(old);
        n.set_dictation_active(false);
        let next = rx.recv().await.unwrap();
        finish(next);
        assert_eq!(n.wait(&job.id).await.unwrap().state, JobState::Done);
        let s = book.get("default").unwrap();
        assert_eq!((s.cold_load_s, s.samples), (0.0, 2));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn desktop_benchmark_yields_at_admission_and_retries_once_when_idle() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (n, daemon, mut rx, book) = setup(true);
        *daemon.loaded.lock().unwrap() = Some("default".into());
        n.model_ready();
        let bench = rx.recv().await.unwrap();
        assert_eq!(bench.progress.benchmark_model(), Some("default"));
        let submit = || n.submit(Submission {
            request: Default::default(), class: JobClass::Foreign, owner: Owner::Local, client: None,
            audio: Audio::new(BENCH_WAV.into(), None, Some("audio/wav".into())),
        }).unwrap().0.id;
        // Demand can arrive while the first GPU probe is still running.
        let first = submit();
        bench.progress.set_gpu_wait(Some("busy".into()));
        let real = rx.recv().await.unwrap();
        assert!(bench.reply.is_closed());
        assert!(real.progress.benchmark_model().is_none());
        real.progress.set_gpu_wait(Some("busy".into()));
        assert!(n.health().waiting_for_gpu());
        assert!(n.job(&first).unwrap().gpu_wait_ms.is_some());
        real.progress.set_gpu_wait(None);
        real.progress.model_loaded(Duration::from_millis(500));
        finish(real);
        assert_eq!(n.wait(&first).await.unwrap().state, JobState::Done);

        let retry = rx.recv().await.unwrap();
        assert_eq!(retry.progress.benchmark_model(), Some("default"));
        retry.progress.mark(Reason::Transcribing);
        let second = submit();
        tokio::task::yield_now().await;
        assert!(!retry.reply.is_closed());
        assert!(rx.try_recv().is_err());
        finish(retry);
        let real = rx.recv().await.unwrap();
        assert_eq!(book.get("default").unwrap().samples, 1);
        assert!(real.progress.benchmark_model().is_none());
        finish(real);
        assert_eq!(n.wait(&second).await.unwrap().state, JobState::Done);
        n.model_ready();
        tokio::task::yield_now().await;
        assert!(rx.try_recv().is_err());
    }).await.unwrap();
}

#[tokio::test]
async fn benchmark_must_not_attribute_default_child_to_override() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (n, daemon, mut rx, book) = setup(true);
        *daemon.loaded.lock().unwrap() = Some("override".into());
        n.model_ready();
        tokio::task::yield_now().await;
        assert!(rx.try_recv().is_err(), "must not load the default over an override");
        let h = n.health();
        assert_eq!(h.speeds.len(), 1);
        assert_eq!(h.speeds[0].model, "default");
        assert!(!h.speeds[0].loaded);
        *daemon.loaded.lock().unwrap() = Some("default".into());
        n.model_ready();
        let w = rx.recv().await.unwrap();
        assert!(w.child.is_none());
        finish(w);
        while book.get("default").is_none() {
            tokio::task::yield_now().await;
        }
        assert!(book.get("override").is_none());
    })
    .await
    .unwrap();
}
