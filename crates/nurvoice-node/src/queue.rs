//! The job queue: priority classes, idempotent job ids, preemption for a
//! dictation, waiting for a result.
//!
//! Nothing here runs while the queue is idle: a job starts when it arrives
//! or when another one ends, and waiting clients park on a watch channel.
//!
//! Order: smaller [`JobClass`] first, first come first served within a
//! class. At most `concurrency` jobs run; a dictation never waits for that
//! limit, and while one runs (or while the daemon reports a hotkey
//! dictation) no other job starts. Running jobs of the configured class and
//! lower ones are preempted for a dictation: cancelled and put back at
//! their old place, to start over later.
//!
//! A client may carry limits of its own ([`crate::ClientLimits`]): jobs at
//! once, upload size, audio per day, and how long its finished jobs are
//! kept. They are checked here, the one way in for HTTP and bridge uploads.

use nurvoice_proto::timeline::Reason;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::FutureExt;
use nurvoice_proto::api::{
    ApiError, AttemptId, ErrorCode, Job, JobClass, JobId, JobState, TranscriptionRequest, TranscriptionVerbose,
};
use nurvoice_proto::sync::{BlobHash, Uid};
use tokio::sync::{Notify, watch};

use crate::auth::{Caller, ClientInfo, Owner, restrict_request};
use crate::backend::{
    ArchiveHook, ArchiveItem, Audio, CancelToken, Progress, TranscribeJob, Transcriber,
};
use crate::config::{Identity, NodeConfig};
use crate::notify::Notifier;
use crate::speed::{BENCH_SECONDS, BENCH_WAV, SpeedBook};
use crate::usage::{AudioMeter, AudioUsage};

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A job to put in the queue.
#[derive(Debug)]
pub struct Submission {
    pub request: TranscriptionRequest,
    pub audio: Audio,
    pub class: JobClass,
    pub owner: Owner,
    /// The submitting client (for push targets); `None` for local jobs.
    pub client: Option<ClientInfo>,
}

impl Submission {
    /// A job of `caller`, classed by its token's standing and the requested
    /// priority.
    pub fn from_caller(caller: &Caller, request: TranscriptionRequest, audio: Audio) -> Self {
        Self {
            class: JobClass::for_request(request.priority, caller.own()),
            owner: caller.owner(),
            client: caller.client().cloned(),
            request,
            audio,
        }
    }

    /// A hotkey dictation of the local daemon: the highest class.
    pub fn dictation(request: TranscriptionRequest, audio: Audio) -> Self {
        Self {
            class: JobClass::Dictation,
            owner: Owner::Local,
            client: None,
            request,
            audio,
        }
    }
}

struct Entry {
    /// Stored state; `position`, `progress` and `retry_after_s` are filled
    /// in when read.
    job: Job,
    attempt: Option<AttemptId>,
    seq: u64,
    owner: Owner,
    fingerprint: BlobHash,
    destination: Option<Uid>,
    /// The work while the job is not final; dropped at the end so the
    /// audio does not stay in memory.
    work: Option<Arc<TranscribeJob>>,
    cancel: CancelToken,
    preempted: bool,
    user_cancelled: bool,
    tx: watch::Sender<JobState>,
    client: Option<ClientInfo>,
    /// Ended as failed when it arrived (the client's day was used up).
    /// Such a job never takes one of the places of [`State::finished`].
    refused: bool,
}

/// A job refused on arrival is kept this long, for a client that asks for
/// it once more; the answer to its upload already said how it ended.
const REFUSED_KEEP: Duration = Duration::from_secs(60);
/// Refused jobs kept per client: uploads that keep coming after the day
/// is used up leave no pile behind.
const REFUSED_KEPT: usize = 4;
/// Finished jobs kept per client that has limits of its own. They are
/// kept apart from [`State::finished`], which the other clients share: no
/// number of small jobs pushes anyone else's result out before it was
/// fetched.
const LIMITED_KEPT: usize = 16;

// A DELETE can overtake a multipart upload, even when a previous attempt
// still occupies the job ID. Untagged cancellations cover the whole ID.
const EARLY_CANCEL_TTL: Duration = Duration::from_secs(600);
const MAX_EARLY_CANCELS: usize = 1024;
const MAX_EARLY_CANCELS_PER_OWNER: usize = 128;

struct EarlyCancel {
    at: tokio::time::Instant,
    owner: Owner,
    id: JobId,
    attempt: Option<AttemptId>,
}

#[derive(Default)]
struct EarlyCancels(VecDeque<EarlyCancel>);

impl EarlyCancels {
    fn prune(&mut self) {
        while self.0.front().is_some_and(|c| c.at.elapsed() >= EARLY_CANCEL_TTL) {
            self.0.pop_front();
        }
    }

    fn remember(&mut self, owner: Owner, id: JobId, attempt: Option<AttemptId>) -> Result<(), ApiError> {
        self.prune();
        self.0.retain(|c| c.owner != owner || c.id != id || c.attempt != attempt);
        // Neither limit lets one client evict another client's cancellation.
        let count = self.0.iter().filter(|c| c.owner == owner).count();
        if count >= MAX_EARLY_CANCELS_PER_OWNER || self.0.len() >= MAX_EARLY_CANCELS {
            let Some(oldest) = self.0.iter().position(|c| c.owner == owner) else {
                return Err(ApiError::new(ErrorCode::Busy, "too many pending cancellations"));
            };
            self.0.remove(oldest);
        }
        self.0.push_back(EarlyCancel { at: tokio::time::Instant::now(), owner, id, attempt });
        Ok(())
    }

    fn contains(&mut self, owner: &Owner, id: JobId, attempt: Option<AttemptId>) -> bool {
        self.prune();
        self.0.iter().any(|c| {
            &c.owner == owner && c.id == id && (c.attempt.is_none() || c.attempt == attempt)
        })
    }
}

#[derive(Default)]
struct Benchmark {
    cancel: CancelToken,
    demand: Notify,
}

#[derive(Default)]
struct State {
    early_cancels: EarlyCancels,
    /// Those of [`Queue::cancel_unrouted`].
    bridge_cancels: EarlyCancels,
    jobs: HashMap<JobId, Entry>,
    pending: BTreeSet<(JobClass, u64, JobId)>,
    /// Running jobs other than dictations.
    running: usize,
    dictations: usize,
    /// The daemon reports a hotkey dictation outside the queue.
    dictation_hold: bool,
    /// Always yields to dictation; yields to other jobs during GPU admission.
    bench: Option<Arc<Benchmark>>,
    seq: u64,
    batch: u64,
    /// Final jobs in the order they ended, for pruning. Without the jobs
    /// of limited clients and the refused ones, which have places of
    /// their own.
    finished: VecDeque<JobId>,
}

/// Numbers for `/health`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QueueStats {
    pub queued: u32,
    /// Audio seconds waiting or running, estimated from upload sizes
    /// (a running job counts for what is left of it).
    pub queued_audio_s: f64,
    pub running: Option<JobClass>,
    pub gpu_wait_since_ms: Option<u64>,
    pub dictation_active: bool,
}

pub(crate) struct Queue {
    identity: Arc<dyn Identity>,
    concurrency: usize,
    max_queued: usize,
    preempt_from: Option<JobClass>,
    keep_finished: usize,
    keep_finished_ms: u64,
    poll_hint_s: u32,
    foreign_active_jobs: usize,
    /// The engine hands audio to an external service.
    external_processor: bool,
    state: Mutex<State>,
    /// Network requests use the configured model even when a local
    /// retranscription has temporarily loaded a different child.
    configured_model: Option<String>,
    transcriber: Arc<dyn Transcriber>,
    archive: Option<Arc<dyn ArchiveHook>>,
    notifier: Option<Arc<Notifier>>,
    usage: Arc<AudioUsage>,
    cloud: Option<Arc<crate::cloud::Cloud>>,
    speeds: Arc<SpeedBook>,
    /// Run the benchmark once per model that has no rate yet.
    bench: bool,
    bench_tried: Mutex<HashSet<String>>,
    rt: tokio::runtime::Handle,
    away: Arc<JobsAway>,
}

/// The jobs of this node's own user that wait at another node right now. One
/// that is handed back from there is turned down: the engine here may be
/// waiting for that very job.
#[derive(Default)]
pub struct JobsAway(Mutex<HashSet<JobId>>);

/// Counts a job as away until it is dropped.
pub struct Away(Arc<JobsAway>, JobId);

impl JobsAway {
    pub fn send(self: &Arc<Self>, id: JobId) -> Away {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).insert(id);
        Away(self.clone(), id)
    }

    fn contains(&self, id: &JobId) -> bool {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).contains(id)
    }
}

impl Drop for Away {
    fn drop(&mut self) {
        self.0.0.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.1);
    }
}

impl Entry {
    /// The job of a client with limits of its own.
    fn limited(&self) -> bool {
        self.client.as_ref().is_some_and(|c| !c.limits.is_unlimited())
    }

    fn mark(&mut self, reason: Reason) {
        let event = nurvoice_proto::timeline::Station::now(reason);
        self.job.timeline.push(event);
        log::info!(
            "timeline job={} station={event} at_ms={}",
            self.job.id,
            event.at_ms
        );
    }
}

impl Queue {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        cfg: &NodeConfig,
        identity: Arc<dyn Identity>,
        transcriber: Arc<dyn Transcriber>,
        archive: Option<Arc<dyn ArchiveHook>>,
        notifier: Option<Arc<Notifier>>,
        usage: Arc<AudioUsage>,
        cloud: Option<Arc<crate::cloud::Cloud>>,
        speeds: Arc<SpeedBook>,
        bench: bool,
        rt: tokio::runtime::Handle,
        away: Arc<JobsAway>,
    ) -> Self {
        Self {
            external_processor: cfg.external_processor,
            identity,
            concurrency: cfg.concurrency.max(1),
            max_queued: cfg.max_queued,
            preempt_from: cfg.preempt_for_dictation,
            keep_finished: cfg.keep_finished,
            keep_finished_ms: cfg.keep_finished_ms,
            poll_hint_s: cfg.poll_hint_s,
            foreign_active_jobs: cfg.foreign_active_jobs.max(1),
            state: Mutex::new(State::default()),
            configured_model: transcriber.status().model.map(|m| m.name),
            transcriber,
            archive,
            notifier,
            usage,
            cloud,
            speeds,
            bench,
            bench_tried: Mutex::default(),
            rt,
            away,
        }
    }

    pub(crate) fn speeds(&self) -> &SpeedBook {
        &self.speeds
    }

    pub(crate) fn usage(&self) -> &AudioUsage {
        &self.usage
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // a panic while holding the lock leaves consistent data behind
        // (every update is a few field writes), so keep going
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn status(&self) -> crate::BackendStatus {
        let mut status = self.transcriber.status();
        if let (Some(model), Some(name)) = (&mut status.model, &self.configured_model)
            && model.name != *name
        {
            model.name.clone_from(name);
            model.loaded = false;
        }
        status
    }

    pub(crate) fn notifier(&self) -> Option<&Notifier> {
        self.notifier.as_deref()
    }

    /// Queues a job, or returns the existing one with the same id
    /// (`false` in the second field). Same id with other audio or from
    /// another client is a conflict. A failed or cancelled job can run
    /// again under its ID, unless this particular upload was revoked.
    pub(crate) fn submit(
        self: &Arc<Self>, mut sub: Submission, attempt: Option<AttemptId>,
    ) -> Result<(Job, bool), ApiError> {
        // also for submissions that did not come through the HTTP handler
        restrict_request(sub.client.as_ref(), &mut sub.request)?;
        if sub.request.no_external && self.external_processor {
            // busy, not wrong: another node of the user can take it
            return Err(ApiError::new(ErrorCode::Busy, "this node uses an external service")
                .with_param(nurvoice_proto::api::form::NO_EXTERNAL));
        }
        let own = sub.client.as_ref().is_none_or(|c| c.own);
        if sub.class == JobClass::Urgent && sub.client.as_ref().is_some_and(|c| c.limits.no_urgent) {
            sub.class = JobClass::Own;
        }
        // an HTTP upload was held to this while it arrived; a bridge
        // upload is known by its client only now
        if let Some(max) = sub.client.as_ref().and_then(|c| c.limits.max_upload_bytes)
            && sub.audio.bytes.len() > max
        {
            return Err(too_large(Some(max)));
        }
        if sub.request.phone_recording.is_some()
            && (sub.request.archive || sub.request.recording.is_some())
        {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                "phone_recording cannot request archiving",
            ));
        }
        // not unwrap_or_default: JobId::default() is the nil UUID
        let id = match sub.request.job_id {
            Some(id) => id,
            None => JobId::new(),
        };
        if self.away.contains(&id) {
            // a router passes such a node over for this job only
            return Err(ApiError::new(ErrorCode::Cancelled, "the job came from this node"));
        }
        let job = {
            let mut st = self.lock();
            self.prune(&mut st);
            if st.early_cancels.contains(&sub.owner, id, attempt)
                || (attempt.is_none() && st.bridge_cancels.contains(&sub.owner, id, None))
            {
                return Err(cancelled_error());
            }
            let progress = Progress::for_job(id);
            if let Some(e) = st.jobs.get(&id) {
                if e.owner != sub.owner
                    || e.fingerprint != sub.audio.hash
                    || sub
                        .request
                        .phone_recording
                        .is_some_and(|uid| e.destination != Some(uid))
                {
                    return Err(ApiError::new(
                        ErrorCode::Conflict,
                        "job_id is already used for other content",
                    )
                    .with_param("job_id"));
                }
                if !matches!(e.job.state, JobState::Failed | JobState::Cancelled) {
                    return Ok((self.view(&st, e, own), false));
                }
                progress.resume(e.job.timeline.clone());
                progress.mark(Reason::Retry);
                st.jobs.remove(&id);
                st.finished.retain(|f| *f != id);
            }
            if sub.class != JobClass::Dictation {
                self.room(&st, sub.client.as_ref())?;
            }
            st.seq += 1;
            let seq = st.seq;
            if st.running == 0 && st.pending.is_empty() {
                st.batch = seq;
            }
            let source = sub
                .request
                .source
                .clone()
                .or_else(|| sub.client.as_ref().map(|c| c.id.clone()));
            let meter = sub.client.as_ref().and_then(|c| {
                let limit = c.limits.max_audio_secs_per_day?;
                let mut m = AudioMeter::new(self.usage.clone(), &c.quota_key(), limit)
                    .with_period(c.limits.audio_period);
                if let Some(t) = &c.cloud {
                    m = m
                        .with_cloud()
                        .with_min_billed(u64::from(t.min_billed_secs))
                        .with_repeat(&id.to_string(), sub.audio.hash.0);
                }
                // free cloud audio also counts against the global budget
                Some(match (&c.cloud, &self.cloud) {
                    (Some(t), Some(cloud))
                        if crate::cloud::Cloud::is_free(t.class)
                            && cloud.config().free_secs_per_day.is_some() =>
                    {
                        m.with_pool(crate::cloud::FREE_POOL_KEY)
                    }
                    _ => m,
                })
            });
            // The day's audio is used up: the job ends as failed at once.
            // Not an HTTP error: the app shows a failed job with its
            // message, while "429" only reads as "the node is busy". Such
            // a job costs the others nothing: it is not among the finished
            // jobs they share, starts no notification, and only a few are
            // kept per client, for a short time.
            let used_up = meter.as_ref().and_then(|m| m.used_up(now_ms()));
            progress.mark(Reason::Arrived);
            if used_up.is_none() {
                progress.mark(Reason::Queued);
            }
            let job = Job {
                timeline: progress.timeline(),
                id,
                state: JobState::Queued,
                class: sub.class,
                position: None,
                progress: None,
                gpu_wait_reason: None,
                gpu_wait_ms: None,
                created_ms: now_ms(),
                started_ms: None,
                finished_ms: None,
                source: source.clone(),
                archive: sub.request.archive,
                recording: sub.request.recording,
                node: Some(self.identity.device()),
                result: None,
                error: None,
                retry_after_s: None,
            };
            let work = TranscribeJob {
                id,
                batch: st.batch,
                class: sub.class,
                request: TranscriptionRequest {
                    job_id: Some(id),
                    source: source.clone(),
                    ..sub.request
                },
                audio: sub.audio,
                source,
                progress,
                client: sub.client.clone(),
                meter,
            };
            let (tx, _) = watch::channel(JobState::Queued);
            let destination = work.request.phone_recording.or(job.recording).or_else(|| {
                if !job.archive {
                    return None;
                }
                self.archive.as_ref()?.destination(&work)
            });
            let mut entry = Entry {
                destination,
                job,
                attempt,
                seq,
                owner: sub.owner,
                fingerprint: work.audio.hash,
                work: Some(Arc::new(work)),
                cancel: CancelToken::new(),
                preempted: false,
                user_cancelled: false,
                tx,
                client: sub.client,
                refused: used_up.is_some(),
            };
            match used_up {
                Some(error) => {
                    entry.job.state = JobState::Failed;
                    entry.job.finished_ms = Some(now_ms());
                    entry.job.error = Some(error);
                    entry.mark(Reason::Failed);
                    entry.work = None;
                    entry.tx.send_replace(JobState::Failed);
                    let mut earlier: Vec<(u64, JobId)> = st
                        .jobs
                        .iter()
                        .filter(|(_, e)| e.refused && e.owner == entry.owner)
                        .map(|(id, e)| (e.seq, *id))
                        .collect();
                    earlier.sort_unstable();
                    let drop = (earlier.len() + 1).saturating_sub(REFUSED_KEPT);
                    for (_, old) in earlier.into_iter().take(drop) {
                        st.jobs.remove(&old);
                    }
                    st.jobs.insert(id, entry);
                    self.expire_after(id, seq, REFUSED_KEEP);
                }
                None => {
                    st.pending.insert((sub.class, seq, id));
                    st.jobs.insert(id, entry);
                    if sub.class == JobClass::Dictation {
                        self.preempt(&mut st);
                    } else if let Some(bench) = &st.bench {
                        bench.demand.notify_one();
                    }
                }
            }
            self.view(&st, &st.jobs[&id], own)
        };
        self.pump();
        Ok((job, true))
    }

    /// Whether one more job of `client` (not a dictation) would be taken:
    /// the queue has room, and a foreign or limited client is below its
    /// share.
    fn room(&self, st: &State, client: Option<&ClientInfo>) -> Result<(), ApiError> {
        let busy =
            |msg: &str| ApiError::new(ErrorCode::Busy, msg).with_retry(self.poll_hint_s.max(1));
        let waiting = st
            .pending
            .iter()
            .filter(|(c, _, _)| *c != JobClass::Dictation)
            .count();
        if waiting >= self.max_queued {
            return Err(busy("the queue is full"));
        }
        let share = client.and_then(|c| match (c.own, c.limits.max_active_jobs) {
            (true, own_limit) => own_limit,
            (false, None) => Some(self.foreign_active_jobs),
            (false, Some(n)) => Some(n.min(self.foreign_active_jobs)),
        });
        if let (Some(c), Some(share)) = (client, share) {
            // counted per bucket for a cloud client (any of its devices),
            // else per client
            let key = c.quota_key();
            let active = st
                .jobs
                .values()
                .filter(|e| {
                    !e.job.state.is_final()
                        && e.client.as_ref().is_some_and(|ec| ec.quota_key() == key)
                })
                .count();
            if active >= share.max(1) {
                return Err(busy("too many jobs of this client at once"));
            }
        }
        if let Some(c) = client {
            self.cloud_deferred(c)?;
        }
        Ok(())
    }

    /// A cloud client whose bucket has used up its day, or whose free class
    /// meets a used-up global budget, does not fail: its job waits (`429`
    /// with `Retry-After` until the next UTC day; a bridge upload waits in
    /// its mailbox).
    fn cloud_deferred(&self, c: &ClientInfo) -> Result<(), ApiError> {
        let (Some(tag), Some(cloud)) = (&c.cloud, &self.cloud) else {
            return Ok(());
        };
        let now = now_ms();
        if let Some(limit) = c.limits.max_audio_secs_per_day
            && self.usage.used_in(&c.quota_key(), c.limits.audio_period, now) >= limit.saturating_mul(1000)
        {
            return Err(c.limits.audio_period.waits(now));
        }
        if crate::cloud::Cloud::is_free(tag.class)
            && let Some(budget) = cloud.config().free_secs_per_day
            && self.usage.used_ms(crate::cloud::FREE_POOL_KEY, now) >= budget.saturating_mul(1000)
        {
            return Err(crate::usage::waits_for_tomorrow("the free capacity of the cloud", crate::cloud::WAIT_BUDGET, now));
        }
        Ok(())
    }

    /// [`Self::room`] before an upload's body is read, so a full queue
    /// costs the node no memory. A job the caller already has under `known`
    /// is answered from the queue and needs no room.
    pub(crate) fn check_room(
        &self,
        caller: &Caller,
        known: Option<&JobId>,
    ) -> Result<(), ApiError> {
        let st = self.lock();
        if let Some(e) = known.and_then(|id| st.jobs.get(id))
            && e.owner == caller.owner()
        {
            return Ok(());
        }
        self.room(&st, caller.client())
    }

    /// Drops every job of the paired client `client`: queued ones are
    /// taken out, running ones cancelled, finished ones forgotten. For a
    /// pairing that was removed or replaced, so that whoever is paired
    /// under the name next finds nothing of its predecessor.
    pub(crate) fn forget_owner(&self, client: &str) {
        let owner = Owner::Client(client.to_string());
        {
            let mut st = self.lock();
            st.early_cancels.0.retain(|c| c.owner != owner);
            st.bridge_cancels.0.retain(|c| c.owner != owner);
        }
        self.forget(|e| e.owner == owner);
    }

    /// Takes one job out, whatever its state: a running one is cancelled.
    pub(crate) fn forget_job(&self, id: &JobId) {
        self.forget(|e| e.job.id == *id);
    }

    pub(crate) fn forget_recording(&self, uid: Uid) {
        self.forget(|e| e.job.recording == Some(uid) || e.destination == Some(uid));
    }

    fn forget(&self, matches: impl Fn(&Entry) -> bool) {
        let mut st = self.lock();
        let ids: Vec<JobId> = st
            .jobs
            .iter()
            .filter(|(_, e)| matches(e))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            let Some(e) = st.jobs.remove(&id) else {
                continue;
            };
            match e.job.state {
                JobState::Queued => {
                    st.pending.remove(&(e.job.class, e.seq, id));
                }
                // `finish` finds no entry and only frees the slot
                JobState::Running => e.cancel.cancel(),
                _ => st.finished.retain(|f| *f != id),
            }
            if !e.job.state.is_final() {
                e.tx.send_replace(JobState::Cancelled);
            }
        }
    }

    /// The daemon records or transcribes a hotkey dictation outside the
    /// queue: hold new jobs back (and preempt) until it reports the end.
    pub(crate) fn set_dictation_active(self: &Arc<Self>, active: bool) {
        {
            let mut st = self.lock();
            st.dictation_hold = active;
            if active {
                self.preempt(&mut st);
            }
        }
        if !active {
            self.pump();
        }
    }

    pub(crate) fn stats(&self) -> QueueStats {
        let st = self.lock();
        let queued_audio_s = st
            .jobs
            .values()
            .filter(|e| e.job.class != JobClass::Dictation)
            .filter_map(|e| {
                let work = e.work.as_ref()?;
                let left = match e.job.state {
                    JobState::Queued => 1.0,
                    JobState::Running => 1.0 - f64::from(work.progress.get().unwrap_or(0.0)),
                    _ => return None,
                };
                Some(left * self.speeds.estimate_audio_s(work.audio.bytes.len()))
            })
            .sum();
        QueueStats {
            queued: st.pending.len() as u32,
            queued_audio_s,
            running: st
                .jobs
                .values()
                .filter(|e| e.job.state == JobState::Running)
                .map(|e| e.job.class)
                .min(),
            gpu_wait_since_ms: st.jobs.values()
                .filter(|e| e.job.state == JobState::Running)
                .filter_map(|e| e.work.as_ref()?.progress.gpu_wait().map(|w| w.since_ms))
                .min(),
            dictation_active: st.dictation_hold || st.dictations > 0,
        }
    }

    /// The job as `caller` may see it.
    pub(crate) fn get(&self, id: &JobId, caller: &Caller) -> Result<Job, ApiError> {
        let st = self.lock();
        match st.jobs.get(id) {
            Some(e) if caller.may_access(&e.owner) => Ok(self.view(&st, e, caller.own())),
            _ => Err(job_not_found()),
        }
    }

    /// The caller's jobs, oldest first.
    pub(crate) fn list(&self, caller: &Caller) -> Vec<Job> {
        let st = self.lock();
        let mut jobs: Vec<Job> = st
            .jobs
            .values()
            .filter(|e| caller.may_access(&e.owner))
            .map(|e| self.view(&st, e, caller.own()))
            .collect();
        jobs.sort_by_key(|j| (j.created_ms, j.id));
        jobs
    }

    /// Waits up to `wait` for the job to become final, then returns it.
    /// `None` waits as long as it takes.
    pub(crate) async fn wait(
        &self,
        id: &JobId,
        caller: &Caller,
        wait: Option<Duration>,
    ) -> Result<Job, ApiError> {
        self.wait_for_change(id, caller, wait, None).await
    }

    /// A router can also wait for admission to change. Ordinary clients
    /// still get a final result or a timeout, never a progress update.
    pub(crate) async fn wait_for_change(
        &self,
        id: &JobId,
        caller: &Caller,
        wait: Option<Duration>,
        gpu: Option<bool>,
    ) -> Result<Job, ApiError> {
        let (mut rx, admission) = {
            let st = self.lock();
            let e = st.jobs.get(id).filter(|e| caller.may_access(&e.owner)).ok_or_else(job_not_found)?;
            let admission = gpu.zip(e.work.as_ref()).map(|(waiting, work)| (waiting, work.progress.watch_gpu()));
            (e.tx.subscribe(), admission)
        };
        let changed = async {
            if let Some((waiting, mut admission)) = admission {
                // A retry replaces the admission channel. Wake the router
                // even if the previous worker still owns its sender.
                tokio::select! {
                    _ = rx.changed() => (),
                    _ = admission.wait_for(|w| w.is_some() != waiting) => (),
                }
            } else {
                let _ = rx.wait_for(|s| s.is_final()).await;
            }
        };
        match wait {
            None => changed.await,
            Some(d) if !d.is_zero() => { let _ = tokio::time::timeout(d, changed).await; }
            Some(_) => {}
        }
        // The first successful result handoff (HTTP or the sealed reply).
        // Receipt on the phone is a separate, local observation.
        let mut st = self.lock();
        let e = st
            .jobs
            .get_mut(id)
            .filter(|e| caller.may_access(&e.owner))
            .ok_or_else(job_not_found)?;
        // A cloud job that met the end of its account's day does not end as
        // failed: it is forgotten and the caller is told to wait (429 with
        // `Retry-After`; the bridge leaves the upload in its mailbox).
        if e.job.state == JobState::Failed
            && e.client.as_ref().is_some_and(|c| c.cloud.is_some())
            && let Some(wait) = e
                .job
                .error
                .as_ref()
                .filter(|er| er.code == ErrorCode::RateLimited && er.retry_after_s.is_some())
        {
            let wait = wait.clone();
            drop(st);
            self.forget_job(id);
            return Err(wait);
        }
        if e.job.state == JobState::Done
            && !e
                .job
                .timeline
                .events()
                .iter()
                .any(|s| s.reason == Reason::Delivered)
        {
            e.mark(Reason::Delivered);
        }
        Ok(self.view(&st, &st.jobs[id], caller.own()))
    }

    /// A terminal failure or cancellation can belong to a previous upload.
    /// Guard the incoming attempt before releasing the registration lock.
    pub(crate) fn cancel(
        self: &Arc<Self>, id: &JobId, caller: &Caller, attempt: Option<AttemptId>,
    ) -> Result<Job, ApiError> {
        let mut st = self.lock();
        let Some(e) = st.jobs.get_mut(id) else {
            st.early_cancels.remember(caller.owner(), *id, attempt)?;
            return Err(job_not_found());
        };
        if !caller.may_access(&e.owner) {
            return Err(job_not_found());
        }
        let state = e.job.state;
        if attempt.is_some() && e.attempt != attempt && !state.is_final() {
            // A late DELETE must never stop a newer attempt.
            st.early_cancels.remember(caller.owner(), *id, attempt)?;
            return Err(job_not_found());
        }
        match e.job.state {
            JobState::Queued => {
                let key = (e.job.class, e.seq, *id);
                e.job.state = JobState::Cancelled;
                e.job.finished_ms = Some(now_ms());
                e.job.error = Some(cancelled_error());
                e.mark(Reason::Cancelled);
                e.work = None;
                e.tx.send_replace(JobState::Cancelled);
                st.pending.remove(&key);
                self.keep_final(&mut st, *id);
            }
            JobState::Running => {
                e.user_cancelled = true;
                e.cancel.cancel();
            }
            JobState::Failed | JobState::Cancelled | JobState::Done => {}
        }
        // A tagged DELETE also protects against a replay of this upload.
        // Ordinary active jobs retain their existing immediate retry semantics.
        if matches!(state, JobState::Failed | JobState::Cancelled)
            || (attempt.is_some() && !state.is_final())
        {
            st.early_cancels.remember(caller.owner(), *id, attempt)?;
        }
        let e = &st.jobs[id];
        Ok(self.view(&st, e, caller.own()))
    }

    /// [`Self::cancel`] for a job the router in this process does not know. An
    /// upload that comes later is turned down only without an attempt, as from
    /// the bridge: the router tags its own, and a client whose upload it was
    /// still reading may send the same job again.
    pub(crate) fn cancel_unrouted(self: &Arc<Self>, id: &JobId, caller: &Caller) -> Result<Job, ApiError> {
        {
            let mut st = self.lock();
            if !st.jobs.contains_key(id) {
                st.bridge_cancels.remember(caller.owner(), *id, None)?;
                return Err(job_not_found());
            }
        }
        self.cancel(id, caller, None)
    }

    fn view(&self, st: &State, e: &Entry, own: bool) -> Job {
        let mut j = e.job.clone();
        // Bridge workers wait locally on behalf of the authenticated submitter.
        if !own || e.client.as_ref().is_some_and(|c| !c.own) {
            j.timeline = Default::default();
        } else if let Some(w) = &e.work {
            j.timeline = w.progress.timeline();
        }
        match j.state {
            JobState::Queued => {
                let pos = st.pending.range(..(j.class, e.seq, j.id)).count();
                j.position = Some(pos as u32);
                j.retry_after_s = Some(self.poll_hint_s);
            }
            JobState::Running => {
                if let Some(w) = &e.work {
                    j.progress = w.progress.get();
                    if let Some(wait) = w.progress.gpu_wait() {
                        j.gpu_wait_ms = Some(wait.start.elapsed().as_millis() as u64);
                        if own && e.client.as_ref().is_none_or(|c| c.own) {
                            j.gpu_wait_reason = Some(wait.reason);
                        }
                    }
                }
                j.retry_after_s = Some(self.poll_hint_s);
            }
            _ => {}
        }
        j
    }

    fn preempt(&self, st: &mut State) {
        // the benchmark always gives way
        if let Some(b) = &st.bench {
            b.cancel.cancel();
        }
        let Some(from) = self.preempt_from else {
            return;
        };
        for e in st.jobs.values_mut() {
            if e.job.state == JobState::Running
                && e.job.class != JobClass::Dictation
                && e.job.class >= from
                && !e.preempted
            {
                log::info!("job {} ({:?}) yields to a dictation", e.job.id, e.job.class);
                e.preempted = true;
                e.cancel.cancel();
            }
        }
    }

    /// Files the job `id`, which just became final. A client without
    /// limits shares the node's `keep_finished` places; a limited client
    /// has [`LIMITED_KEPT`] of its own and its oldest job goes first.
    fn keep_final(self: &Arc<Self>, st: &mut State, id: JobId) {
        let e = &st.jobs[&id];
        if e.limited() {
            let mut mine: Vec<(u64, u64, JobId)> = st
                .jobs
                .iter()
                .filter(|(_, o)| o.job.state.is_final() && !o.refused && o.owner == e.owner)
                .map(|(id, o)| (o.job.finished_ms.unwrap_or(0), o.seq, *id))
                .collect();
            mine.sort_unstable();
            let drop = mine.len().saturating_sub(LIMITED_KEPT);
            for (_, _, old) in mine.into_iter().take(drop) {
                st.jobs.remove(&old);
            }
        } else {
            st.finished.push_back(id);
        }
        if let Some(e) = st.jobs.get(&id) {
            self.expire_later(e);
        }
    }

    fn prune(&self, st: &mut State) {
        let cutoff = now_ms().saturating_sub(self.keep_finished_ms);
        // a limited client's jobs are not in `finished`; they age the same
        st.jobs.retain(|_, e| {
            !(e.limited() && e.job.state.is_final() && e.job.finished_ms.unwrap_or(0) < cutoff)
        });
        while let Some(id) = st.finished.front().copied() {
            let old = st
                .jobs
                .get(&id)
                .is_none_or(|e| e.job.finished_ms.unwrap_or(0) < cutoff);
            if st.finished.len() > self.keep_finished || old {
                st.finished.pop_front();
                st.jobs.remove(&id);
            } else {
                break;
            }
        }
    }

    /// Arms the one-shot timer that forgets the final job `e` when its
    /// client has a retention of its own
    /// ([`crate::ClientLimits::keep_finished`]). No timer runs otherwise.
    fn expire_later(self: &Arc<Self>, e: &Entry) {
        if let Some(after) = e.client.as_ref().and_then(|c| c.limits.keep_finished) {
            self.expire_after(e.job.id, e.seq, after);
        }
    }

    /// Forgets the final job `id` after `after`, unless the id belongs to
    /// another submission (`seq`) by then.
    fn expire_after(self: &Arc<Self>, id: JobId, seq: u64, after: Duration) {
        let weak = Arc::downgrade(self);
        self.rt.spawn(async move {
            tokio::time::sleep(after).await;
            let Some(q) = weak.upgrade() else { return };
            let mut st = q.lock();
            // a retry under the same id is another entry and stays
            if st
                .jobs
                .get(&id)
                .is_some_and(|e| e.seq == seq && e.job.state.is_final())
            {
                st.jobs.remove(&id);
                st.finished.retain(|f| *f != id);
            }
        });
    }

    /// Starts whatever may start now.
    fn pump(self: &Arc<Self>) {
        let mut start = Vec::new();
        {
            let mut st = self.lock();
            while let Some(&(class, seq, id)) = st.pending.first() {
                let dictation = class == JobClass::Dictation;
                if !dictation
                    && (st.dictations > 0
                        || st.dictation_hold
                        || st.bench.is_some()
                        || st.running >= self.concurrency)
                {
                    break;
                }
                st.pending.remove(&(class, seq, id));
                if dictation {
                    st.dictations += 1;
                } else {
                    st.running += 1;
                }
                let e = st.jobs.get_mut(&id).expect("pending job has an entry");
                e.job.state = JobState::Running;
                e.job.started_ms = Some(now_ms());
                e.tx.send_replace(JobState::Running);
                let work = e.work.clone().expect("pending job has its work");
                start.push((id, work, e.cancel.clone()));
            }
        }
        for (id, work, cancel) in start {
            let q = Arc::clone(self);
            self.rt.spawn(async move { q.run(id, work, cancel).await });
        }
    }

    async fn run(self: Arc<Self>, id: JobId, work: Arc<TranscribeJob>, cancel: CancelToken) {
        let res = AssertUnwindSafe(self.transcribe(&work, cancel.clone()))
            .catch_unwind()
            .await
            .unwrap_or_else(|_| {
                Err(ApiError::new(
                    ErrorCode::Internal,
                    "the transcription engine panicked",
                ))
            });
        self.finish(id, work, &cancel, res);
        self.pump();
        self.bench_if_due();
    }

    /// The model is in memory now (it was loaded, or downloaded and loaded),
    /// whether a job of this queue did it or not: the benchmark is due when
    /// the node has no rate for it and nothing runs. One call per such event,
    /// no timer.
    pub(crate) fn model_ready(self: &Arc<Self>) {
        self.bench_if_due();
    }

    /// Once the model of a node without a measured rate is warm and the
    /// queue is idle, rates it on the built-in clip. At most once per model
    /// and process; never on a timer: after a job ended, or when the model
    /// was loaded ([`Self::model_ready`]).
    fn bench_if_due(self: &Arc<Self>) {
        if !self.bench {
            return;
        }
        let Some(model) = self.status().model else { return };
        if !model.loaded || !self.speeds.needs_benchmark(&model.name) {
            return;
        }
        if !self
            .bench_tried
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(model.name.clone())
        {
            return;
        }
        let bench = Arc::new(Benchmark::default());
        {
            let mut st = self.lock();
            let idle = st.running == 0
                && st.pending.is_empty()
                && st.dictations == 0
                && !st.dictation_hold
                && st.bench.is_none();
            if !idle {
                // the next job that ends tries again
                self.bench_tried.lock().unwrap_or_else(|p| p.into_inner()).remove(&model.name);
                return;
            }
            st.bench = Some(bench.clone());
        }
        let q = Arc::clone(self);
        self.rt.spawn(async move {
            let done = q.benchmark(&model.name, &bench).await;
            if !done {
                // Retry only on a later model load or job completion.
                q.bench_tried.lock().unwrap_or_else(|p| p.into_inner()).remove(&model.name);
            }
            q.lock().bench = None;
            q.pump();
        });
    }

    /// `true` when it ran through.
    async fn benchmark(&self, model: &str, bench: &Benchmark) -> bool {
        let id = JobId::new();
        let job = TranscribeJob {
            id,
            class: JobClass::Foreign,
            batch: 0,
            request: TranscriptionRequest { language: Some("en".into()), ..Default::default() },
            audio: Audio::new(bytes::Bytes::from_static(BENCH_WAV), None, Some("audio/wav".into())),
            source: None,
            progress: Progress::for_benchmark(id, model),
            client: None,
            meter: None,
        };
        let t0 = Instant::now();
        let run = AssertUnwindSafe(self.transcriber.transcribe(&job, bench.cancel.clone())).catch_unwind();
        tokio::pin!(run);
        // Demand may arrive before the first admission check. Notify keeps
        // that permit, and watch also sees a wait that has already started.
        let yield_to_job = async {
            bench.demand.notified().await;
            let mut admission = job.progress.watch_gpu();
            let _ = admission.wait_for(Option::is_some).await;
        };
        let res = tokio::select! {
            res = &mut run => res,
            _ = yield_to_job => {
                bench.cancel.cancel();
                // The worker must release admission before the real job starts.
                let _ = run.await;
                return false;
            }
        };
        match res {
            Ok(Ok(result)) => {
                // A successful but unusable run still consumes the one try.
                // Only a failure or interruption may schedule another clip.
                if result.model.as_deref().is_some_and(|actual| actual != model) {
                    return true;
                }
                let Some((compute, load)) = job.progress.engine_times(Some(t0.elapsed())) else { return true };
                if compute.is_zero() { return true; }
                let compute_s = compute.as_secs_f64();
                log::info!("speed benchmark {model}: {BENCH_SECONDS:.0} s of audio in {compute_s:.2} s");
                self.speeds.benchmark(model, BENCH_SECONDS, compute_s, load, now_ms());
                true
            }
            Ok(Err(e)) => {
                log::info!("speed benchmark {model}: {e}");
                false
            }
            Err(_) => {
                log::warn!("speed benchmark {model}: the engine panicked");
                false
            }
        }
    }

    async fn transcribe(
        &self,
        work: &TranscribeJob,
        cancel: CancelToken,
    ) -> Result<TranscriptionVerbose, ApiError> {
        let loaded_before = self.status().model.map(|m| m.loaded);
        let started = Instant::now();
        let mut r = self.transcriber.transcribe(work, cancel).await?;
        self.learn(work, r.duration, started.elapsed(), loaded_before);
        r.job_id = Some(work.id);
        if work.request.archive || work.request.recording.is_some() {
            match &self.archive {
                Some(hook) => match hook
                    .store(ArchiveItem {
                        job: work,
                        result: &r,
                    })
                    .await
                {
                    Ok(uid) => r.recording = uid,
                    Err(e) => log::warn!("job {}: archiving failed: {e}", work.id),
                },
                None => log::warn!(
                    "job {}: archive requested, but this node has no archive",
                    work.id
                ),
            }
        }
        Ok(r)
    }

    /// Counts the engine's time of one finished job (not the wait, not the
    /// archive) into the measured speed of the model that did it.
    fn learn(&self, work: &TranscribeJob, audio_s: f64, elapsed: Duration, loaded_before: Option<bool>) {
        let Some(model) = self.status().model else { return };
        self.speeds.note_size(work.audio.bytes.len(), audio_s);
        // A cold model may have been loaded by another job while we waited.
        // Its status before dispatch only matters for untimed backends.
        let fallback = (loaded_before != Some(false)).then_some(elapsed);
        let Some((compute, load)) = work.progress.engine_times(fallback) else { return };
        self.speeds.record_own(&model.name, audio_s, compute, load, now_ms());
    }

    fn finish(
        self: &Arc<Self>,
        id: JobId,
        work: Arc<TranscribeJob>,
        cancel: &CancelToken,
        res: Result<TranscriptionVerbose, ApiError>,
    ) {
        // a job whose engine never said how long its audio is counts now
        if let (Some(m), Ok(r)) = (&work.meter, &res) {
            m.done(r.duration, now_ms());
        }
        let ended = {
            let mut st = self.lock();
            if work.class == JobClass::Dictation {
                st.dictations -= 1;
            } else {
                st.running -= 1;
            }
            let Some(e) = st.jobs.get_mut(&id) else {
                return;
            };
            // A purge may have freed this ID for an unrelated submission.
            let Some(active) = &mut e.work else { return };
            if !Arc::ptr_eq(&work, active) {
                return;
            }
            if e.preempted && !e.user_cancelled && res.is_err() {
                // back to its old place; starts over when the dictation is done
                e.preempted = false;
                e.cancel = CancelToken::new();
                e.job.state = JobState::Queued;
                e.job.started_ms = None;
                // Only the queue and this task own the job. The cancelled
                // worker can still hold a Progress clone during preload.
                let timeline = work.progress.timeline();
                drop(work);
                let retry = Arc::get_mut(active).expect("queue owns the pending job");
                retry.progress = Progress::for_job(id);
                retry.progress.resume(timeline);
                retry.progress.set(0.0);
                retry.progress.mark(Reason::Retry);
                retry.progress.mark(Reason::Queued);
                e.job.timeline = retry.progress.timeline();
                e.tx.send_replace(JobState::Queued);
                let key = (e.job.class, e.seq, id);
                st.pending.insert(key);
                return;
            }
            e.job.finished_ms = Some(now_ms());
            match res {
                Ok(r) => {
                    e.job.state = JobState::Done;
                    e.job.recording = r.recording.or(e.job.recording);
                    e.job.result = Some(r);
                }
                Err(_) if e.user_cancelled && cancel.is_cancelled() => {
                    e.job.state = JobState::Cancelled;
                    e.job.error = Some(cancelled_error());
                }
                Err(err) => {
                    e.job.state = JobState::Failed;
                    e.job.error = Some(err);
                }
            }
            e.job.timeline = work.progress.timeline();
            e.mark(match e.job.state {
                JobState::Done => Reason::Done,
                JobState::Cancelled => Reason::Cancelled,
                _ => Reason::Failed,
            });
            e.work = None;
            e.tx.send_replace(e.job.state);
            let ended =
                (e.job.class != JobClass::Dictation).then(|| (e.job.clone(), e.client.clone()));
            self.keep_final(&mut st, id);
            ended
        };
        if let (Some((job, client)), Some(n)) = (ended, &self.notifier) {
            n.job_finished(&job, client.as_ref());
        }
    }
}

fn job_not_found() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "job not found")
}

fn cancelled_error() -> ApiError {
    ApiError::new(ErrorCode::Cancelled, "the job was cancelled")
}

/// An upload beyond the node's limit, or beyond `client_limit` bytes of the
/// client's own.
pub(crate) fn too_large(client_limit: Option<usize>) -> ApiError {
    let message = match client_limit {
        Some(max) => format!(
            "upload too large: this client may send up to {} MB",
            (max >> 20).max(1)
        ),
        None => "upload too large".into(),
    };
    ApiError::new(ErrorCode::PayloadTooLarge, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_cancellations_only_evict_the_same_owners_oldest_entry() {
        let mut cancels = EarlyCancels::default();
        let protected = JobId::new();
        cancels.remember(Owner::Local, protected, None).unwrap();
        let other = Owner::Client("other".into());
        let first = JobId::new();
        cancels.remember(other.clone(), first, None).unwrap();
        for _ in 1..MAX_EARLY_CANCELS_PER_OWNER {
            cancels.remember(other.clone(), JobId::new(), None).unwrap();
        }
        let last = JobId::new();
        cancels.remember(other.clone(), last, None).unwrap();
        cancels.remember(other.clone(), last, None).unwrap();
        assert_eq!(cancels.0.len(), MAX_EARLY_CANCELS_PER_OWNER + 1);
        assert!(!cancels.contains(&other, first, None));
        assert!(cancels.contains(&other, last, None));
        assert!(cancels.contains(&Owner::Local, protected, None));
    }

    #[test]
    fn full_early_cancel_table_never_displaces_another_owner() {
        let mut cancels = EarlyCancels::default();
        let protected = JobId::new();
        cancels.remember(Owner::Local, protected, None).unwrap();
        for i in 1..MAX_EARLY_CANCELS {
            cancels.remember(Owner::Client(i.to_string()), JobId::new(), None).unwrap();
        }
        let new = Owner::Client("new".into());
        assert_eq!(cancels.remember(new, JobId::new(), None).unwrap_err().code, ErrorCode::Busy);
        let existing = Owner::Client("1".into());
        let next = JobId::new();
        cancels.remember(existing.clone(), next, None).unwrap();
        assert_eq!(cancels.0.len(), MAX_EARLY_CANCELS);
        assert!(cancels.contains(&existing, next, None));
        assert!(cancels.contains(&Owner::Local, protected, None));
    }
}
