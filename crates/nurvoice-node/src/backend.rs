//! What the node calls out to: the speech engine ([`Transcriber`]) and the
//! archive ([`ArchiveHook`]). nurvoiced plugs in its ASR child and its
//! SQLite archive; the headless server its own engine and store.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use nurvoice_proto::api::{
    ApiError, JobClass, JobId, ModelStatus, TranscriptionRequest, TranscriptionVerbose, Vram,
};
use nurvoice_proto::sync::{BlobHash, Uid};
use tokio::sync::{Notify, watch};

use crate::auth::ClientInfo;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The uploaded audio of a job, held in memory until the job ends.
#[derive(Clone)]
pub struct Audio {
    pub bytes: Bytes,
    pub file_name: Option<String>,
    pub content_type: Option<String>,
    /// SHA-256 of `bytes`; also what idempotency compares.
    pub hash: BlobHash,
    /// The samples an engine decoded, kept for the archive hook.
    decoded: std::sync::OnceLock<Arc<[f32]>>,
}

impl std::fmt::Debug for Audio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Audio")
            .field("bytes", &self.bytes.len())
            .field("file_name", &self.file_name)
            .field("content_type", &self.content_type)
            .field("hash", &self.hash)
            .field("decoded", &self.decoded.get().map(|s| s.len()))
            .finish()
    }
}

impl Audio {
    pub fn new(bytes: Bytes, file_name: Option<String>, content_type: Option<String>) -> Self {
        let hash = BlobHash::of(&bytes);
        Self {
            bytes,
            file_name,
            content_type,
            hash,
            decoded: std::sync::OnceLock::new(),
        }
    }

    /// Leaves the decoded samples for the archive hook, which then need
    /// not decode the upload a second time. The first call counts.
    pub fn keep_decoded(&self, samples: Arc<[f32]>) {
        let _ = self.decoded.set(samples);
    }

    /// What [`Audio::keep_decoded`] left, if anything.
    pub fn decoded(&self) -> Option<Arc<[f32]>> {
        self.decoded.get().cloned()
    }
}

/// Cooperative cancellation of one job: the node cancels, the engine checks
/// [`CancelToken::is_cancelled`] between chunks or awaits
/// [`CancelToken::cancelled`] next to its work.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<CancelInner>);

#[derive(Debug, Default)]
struct CancelInner {
    flag: AtomicBool,
    notify: Notify,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.0.flag.store(true, Ordering::SeqCst);
        self.0.notify.notify_waiters();
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.flag.load(Ordering::SeqCst)
    }
    /// Resolves once [`CancelToken::cancel`] was called.
    pub async fn cancelled(&self) {
        loop {
            let notified = self.0.notify.notified();
            tokio::pin!(notified);
            // registered before the check, so a cancel in between is not lost
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct GpuWait {
    pub reason: String,
    pub since_ms: u64,
    pub start: std::time::Instant,
}

/// Local to one attempt. Wall-clock timeline entries can be truncated,
/// reordered by clock corrections or inherited from a previous attempt.
#[derive(Debug, Default)]
struct Timing {
    load: Option<Duration>,
    compute: Option<Duration>,
    waited: bool,
}

/// Where an engine reports how far it is (0.0..=1.0); shown as
/// [`nurvoice_proto::api::Job::progress`].
#[derive(Clone, Debug)]
pub struct Progress {
    timeline: Arc<std::sync::Mutex<nurvoice_proto::timeline::Timeline>>,
    job: Option<JobId>,
    fraction: Arc<AtomicU32>,
    gpu_wait: watch::Sender<Option<GpuWait>>,
    timing: Arc<Mutex<Timing>>,
    benchmark: Option<Arc<str>>,
}

impl Default for Progress {
    fn default() -> Self {
        Self::new()
    }
}

impl Progress {
    const UNSET: u32 = u32::MAX;

    pub fn new() -> Self {
        Self {
            fraction: Arc::new(AtomicU32::new(Self::UNSET)),
            gpu_wait: watch::channel(None).0,
            timeline: Arc::default(),
            job: None,
            timing: Arc::default(),
            benchmark: None,
        }
    }

    pub(crate) fn for_benchmark(id: JobId, model: &str) -> Self {
        Self { benchmark: Some(model.into()), ..Self::for_job(id) }
    }

    /// A benchmark may use this warm model, but must not switch models.
    pub fn benchmark_model(&self) -> Option<&str> {
        self.benchmark.as_deref()
    }

    /// Times reported by the child itself, not the time spent waiting for it.
    pub fn model_loaded(&self, load: Duration) {
        self.timing.lock().unwrap_or_else(|e| e.into_inner()).load = Some(load);
    }

    pub fn computed(&self, compute: Duration) {
        self.timing.lock().unwrap_or_else(|e| e.into_inner()).compute = Some(compute);
    }

    /// Only engines without separate phases can use the whole call as a sample.
    pub(crate) fn engine_times(&self, fallback: Option<Duration>) -> Option<(Duration, Option<Duration>)> {
        let t = self.timing.lock().unwrap_or_else(|e| e.into_inner());
        match t.compute {
            Some(compute) => Some((compute, t.load)),
            None if !t.waited && t.load.is_none() => Some((fallback?, None)),
            None => None,
        }
    }

    pub fn set_gpu_wait(&self, reason: Option<String>) {
        if reason.is_some() {
            self.timing.lock().unwrap_or_else(|e| e.into_inner()).waited = true;
        }
        // A fresh utilization reading changes the message, not the deadline.
        self.gpu_wait.send_modify(|wait| {
            match (wait.as_mut(), reason) {
                (Some(current), Some(reason)) => current.reason = reason,
                (None, Some(reason)) => {
                    *wait = Some(GpuWait {
                        reason,
                        since_ms: crate::queue::now_ms(),
                        start: std::time::Instant::now(),
                    });
                }
                (_, None) => *wait = None,
            }
        });
    }
    pub(crate) fn watch_gpu(&self) -> watch::Receiver<Option<GpuWait>> {
        self.gpu_wait.subscribe()
    }
    pub fn gpu_wait_reason(&self) -> Option<String> {
        self.gpu_wait().map(|w| w.reason)
    }
    pub(crate) fn gpu_wait(&self) -> Option<GpuWait> {
        self.gpu_wait.borrow().clone()
    }
    pub fn for_job(id: JobId) -> Self {
        let mut progress = Self::new();
        progress.job = Some(id);
        progress
    }
    pub fn timeline(&self) -> nurvoice_proto::timeline::Timeline {
        self.timeline.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    pub fn station(&self, station: nurvoice_proto::timeline::Station) {
        use nurvoice_proto::timeline::Reason;
        match station.reason {
            Reason::Retry => *self.timing.lock().unwrap_or_else(|e| e.into_inner()) = Timing {
                waited: true, ..Timing::default()
            },
            Reason::WaitingGpu | Reason::Loading => {
                self.timing.lock().unwrap_or_else(|e| e.into_inner()).waited = true;
            }
            _ => {}
        }
        let mut timeline = self.timeline.lock().unwrap_or_else(|e| e.into_inner());
        let refresh = station.reason == nurvoice_proto::timeline::Reason::WaitingGpu
            && timeline
                .events()
                .last()
                .is_some_and(|last| last.reason == station.reason);
        timeline.push(station);
        drop(timeline);
        if !refresh && let Some(id) = self.job {
            log::info!(
                "timeline job={id} station={station} at_ms={}",
                station.at_ms
            );
        }
    }
    pub fn mark(&self, reason: nurvoice_proto::timeline::Reason) {
        self.station(nurvoice_proto::timeline::Station::now(reason));
    }
    pub(crate) fn resume(&self, previous: nurvoice_proto::timeline::Timeline) {
        *self.timeline.lock().unwrap_or_else(|e| e.into_inner()) = previous;
    }
    pub fn set(&self, fraction: f32) {
        let f = fraction.clamp(0.0, 1.0);
        self.fraction.store(f.to_bits(), Ordering::Relaxed);
    }
    pub fn get(&self) -> Option<f32> {
        match self.fraction.load(Ordering::Relaxed) {
            Self::UNSET => None,
            bits => Some(f32::from_bits(bits)),
        }
    }
}

/// One job as the engine sees it.
#[derive(Debug)]
pub struct TranscribeJob {
    pub id: JobId,
    pub class: JobClass,
    /// A new sequence starts when a submission finds the queue empty.
    /// Internal only: clients cannot opt themselves into an admitted batch.
    pub batch: u64,
    pub request: TranscriptionRequest,
    pub audio: Audio,
    /// `request.source`, or the client id when the request named none; a
    /// foreign client's id in any case.
    pub source: Option<String>,
    pub progress: Progress,
    /// The submitting client; `None` for the local user. The node already
    /// refused what a foreign client may not ask for
    /// ([`crate::auth::restrict_request`]); an archive hook that stores more
    /// than the request says checks it again by this.
    pub client: Option<ClientInfo>,
    /// The job's share of its client's daily audio; `None` for a client
    /// without that limit. Engines use [`TranscribeJob::charge_audio`].
    pub meter: Option<crate::usage::AudioMeter>,
}

impl TranscribeJob {
    /// Counts `secs` of audio against the client's daily limit
    /// ([`crate::ClientLimits::max_audio_secs_per_day`]). An engine calls
    /// it once it knows how long the audio is and before it transcribes;
    /// on `Err` the job ends with that error and the audio is not counted.
    /// Counted audio stays counted however the job ends. Without the call
    /// a job is counted afterwards, by the duration of its result, which
    /// lets one job go beyond the limit.
    pub fn charge_audio(&self, secs: f64) -> Result<(), ApiError> {
        match &self.meter {
            Some(m) => m.charge(secs, crate::queue::now_ms()),
            None => Ok(()),
        }
    }

    /// The engine got no transcript for the audio it counted with
    /// [`Self::charge_audio`] (the processor was busy, failed or too slow):
    /// takes the count back, so that nothing is charged for a job that
    /// delivered nothing, and the job counts afresh when it runs again.
    pub fn refund_audio(&self) {
        if let Some(m) = &self.meter {
            m.refund(crate::queue::now_ms());
        }
    }

    /// [`Self::refund_audio`] for a failure that may have been billed by the
    /// processor all the same (a timeout, an answer that is no transcript):
    /// the count of one job id is given back at most twice
    /// ([`crate::usage::MAX_GIVEN_BACK`]). `false`: the count stays and the
    /// engine fails the job for good instead of letting it wait again.
    pub fn refund_audio_limited(&self) -> bool {
        match &self.meter {
            Some(m) => m.refund_limited(crate::queue::now_ms()),
            None => true,
        }
    }

    /// How much audio the client may still send today, in milliseconds;
    /// `None` for a client without a daily limit. An engine decodes no
    /// further than this: a small upload can hold hours of audio, and
    /// decoded they fill the memory long before [`Self::charge_audio`]
    /// would refuse them. When the audio turns out longer, the job ends
    /// with [`Self::audio_refused`].
    pub fn audio_left_ms(&self) -> Option<u64> {
        self.meter.as_ref()?.left_ms(crate::queue::now_ms())
    }

    /// The audio is longer than [`Self::audio_left_ms`]: counts the refused
    /// attempt and returns the error the job ends with. `None` for a
    /// client without a daily limit.
    pub fn audio_refused(&self) -> Option<ApiError> {
        Some(self.meter.as_ref()?.refuse(crate::queue::now_ms()))
    }

    /// The submitting client if it is not one of the user's own devices.
    pub fn foreign_client(&self) -> Option<&ClientInfo> {
        self.client.as_ref().filter(|c| !c.own)
    }

    /// Prefix of the labels an archive hook derives the job's synced uids
    /// from (`<scope>recording`, `<scope>track0`, `<scope>transcript`):
    /// empty for the user, `<client id>/` for a foreign client. A foreign
    /// client picks its job ids, so without it a chosen id would land on
    /// a recording of the user. Every kind of node files the same job under
    /// the same uids.
    pub fn uid_scope(&self) -> String {
        self.foreign_client()
            .map(|c| format!("{}/", c.id))
            .unwrap_or_default()
    }
}

/// The engine's state for `GET /health`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BackendStatus {
    pub model: Option<ModelStatus>,
    pub vram: Option<Vram>,
}

/// The speech engine. One call per job; the node runs at most
/// [`crate::NodeConfig::concurrency`] calls at a time, plus a dictation.
///
/// After `cancel` fires the call should return soon (any error; the node
/// records the job as cancelled or puts a preempted job back in the queue).
/// The node does not drop the future early, so an engine that shares a GPU
/// or a child process is never left half-way.
pub trait Transcriber: Send + Sync + 'static {
    fn transcribe<'a>(
        &'a self,
        job: &'a TranscribeJob,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>>;

    /// Configured model and whether its child uses a GPU, if known here.
    fn speed_backend(&self) -> Option<(&str, bool)> {
        None
    }

    /// Model and VRAM for `/health`; cheap, called per health request.
    fn status(&self) -> BackendStatus {
        BackendStatus::default()
    }
}

/// What the archive gets for `archive=true` or a `recording` reference.
#[derive(Debug)]
pub struct ArchiveItem<'a> {
    pub job: &'a TranscribeJob,
    pub result: &'a TranscriptionVerbose,
}

/// A weak subscription: the archive must not keep its node alive.
pub type RecordingForgetter = Arc<dyn Fn(Uid) + Send + Sync>;

/// Stores a finished job in the collection. Called only when the request
/// asked for it (`archive=true`: audio and transcript as a new recording,
/// tagged with the job's source; `recording=<uid>`: the transcript as a
/// `TranscriptAdded` on that recording). Returns the recording's uid,
/// which the result then carries.
///
/// A failing hook does not fail the job: the client still gets its text,
/// with `recording` unset, and the error is logged.
pub trait ArchiveHook: Send + Sync + 'static {
    fn on_purge(&self, _forget: RecordingForgetter) {}

    /// Deterministic destination of a new recording, before the worker starts.
    /// Called under the queue lock: no I/O or callbacks.
    fn destination(&self, _job: &TranscribeJob) -> Option<Uid> {
        None
    }

    fn store<'a>(&'a self, item: ArchiveItem<'a>) -> BoxFuture<'a, Result<Option<Uid>, ApiError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancel_wakes_a_waiter_and_is_sticky() {
        let t = CancelToken::new();
        let t2 = t.clone();
        let waiter = tokio::spawn(async move { t2.cancelled().await });
        tokio::task::yield_now().await;
        t.cancel();
        waiter.await.unwrap();
        // already cancelled: returns at once
        t.cancelled().await;
        assert!(t.is_cancelled());
    }

    #[test]
    fn gpu_wait_survives_updated_readings_until_admission() {
        let progress = Progress::new();
        progress.set_gpu_wait(Some("busy".into()));
        let first = progress.gpu_wait().unwrap();
        progress.set_gpu_wait(Some("still busy".into()));
        let current = progress.gpu_wait().unwrap();
        assert_eq!(current.start, first.start);
        assert_eq!(current.since_ms, first.since_ms);
        assert_eq!(current.reason, "still busy");
        progress.set_gpu_wait(None);
        assert!(progress.gpu_wait().is_none());
        assert_eq!(progress.engine_times(Some(Duration::from_secs(254))), None);
    }

    #[test]
    fn retry_discards_the_interrupted_attempt_even_if_it_reported_times() {
        let progress = Progress::new();
        progress.model_loaded(Duration::from_secs(5));
        progress.computed(Duration::from_secs(10));
        progress.mark(nurvoice_proto::timeline::Reason::Retry);
        assert_eq!(progress.engine_times(Some(Duration::from_secs(120))), None);
        let compute = Duration::from_millis(670);
        progress.computed(compute);
        assert_eq!(progress.engine_times(None), Some((compute, None)));
    }

    #[test]
    fn progress_unset_until_reported() {
        let p = Progress::new();
        assert_eq!(p.get(), None);
        p.set(1.7);
        assert_eq!(p.get(), Some(1.0));
    }
}
