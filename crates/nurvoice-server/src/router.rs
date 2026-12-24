//! The router role: one address for the client, the work on whichever
//! node can take it.
//!
//! The router answers the same transcription and job paths as a node. An
//! upload is streamed to the chosen node while it still arrives (see
//! [`crate::upload`]); the router asks the node for an async job under the
//! client's job id and follows it with the long poll, so the router's own
//! job table is what the client sees.
//!
//! Choosing a node: the configured nodes in their order, each judged by
//! its `/health`, asked only when a job comes in and reused for
//! [`RouterConfig::health_ttl`]. Free nodes come first, then nodes with a
//! short queue. Prefer a node not dictating or waiting for GPU admission.
//! Skip non-compute nodes, full queues and the device that sent the job. When no node can take the job, a
//! fallback the client named in the [`FALLBACK_HEADER`] header is tried.
//!
//! Failover: when a node fails (unreachable, `503`, `500`, lost the job,
//! failed with `model_unavailable`) the same upload goes to the next node
//! under the same job id. The router's job turns final exactly once, so a
//! client gets one result even if a written-off node finishes later. A job
//! waiting for GPU admission can also move, but only to a willing replacement.
//!
//! Idle cost: nothing runs without a job. A job has one task that waits on
//! the node's long poll; `/health` answers are not refreshed in the
//! background.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use axum::{Extension, Json};
use axum::extract::multipart::{MultipartError, MultipartRejection};
use axum::extract::rejection::QueryRejection;
use axum::extract::{DefaultBodyLimit, FromRef, FromRequestParts, Multipart, Path, Query, State};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, LOCATION};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Request, Response, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use bytes::Bytes;
use futures_util::future::join_all;
use http_body_util::BodyExt;
use nurvoice_net::client::{Route, TcpRoute};
use nurvoice_net::route::{NodeTarget, Selector};
use nurvoice_node::{Caller, CancelToken, Failure, Node, Owner, Peer, TokenStore, authenticate};
use nurvoice_proto::api::{
    ApiError, AttemptId, ErrorBody, ErrorCode, Health, Host, Job, JobClass, JobId, JobState, RequestedPriority,
    Roles, TranscriptionRequest, TranscriptionVerbose, form,
};
use nurvoice_proto::endpoints::{
    ATTEMPT_HEADER, HEALTH, IDEMPOTENCY_KEY, JOBS, JOBS_PREFIX, MAX_WAIT_SECS, RETRY_AFTER, TRANSCRIPTIONS, WANTS_HEADER,
    WANTS_NO_EXTERNAL, WANTS_SPEAKERS, job_path, job_result_path,
};
use nurvoice_proto::pairing::parse_hex32;
use nurvoice_proto::placement::{self, Candidate, CandidateKind, NodeSpeed};
use nurvoice_proto::sync::DeviceId;
use serde::Deserialize;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tower::ServiceExt;

use crate::upload::{BodyError, ReqBody, Upload, empty_body};

/// A node's answer, whatever transport it came over.
type RespBody = ReqBody;

/// A client may name its own node as the last resort:
/// `NurVoice-Fallback: https://host:port; pin=<64 hex>`. Only own clients
/// may use it, only when [`RouterConfig::allow_fallback`] is on, and only
/// to a public address (see [`internal_address`]).
pub const FALLBACK_HEADER: &str = "NurVoice-Fallback";
/// The bearer token for the fallback node, when it needs one.
pub const FALLBACK_TOKEN_HEADER: &str = "NurVoice-Fallback-Token";

/// Largest node answer the router reads (a long verbose result).
const ANSWER_LIMIT: usize = 64 << 20;

#[derive(Clone, Debug)]
pub struct RouterConfig {
    /// `/health` of a node over its URL; a node that does not answer in
    /// time is passed over.
    pub health_timeout: Duration,
    /// The same over iroh (hole punching or a relay takes longer).
    pub iroh_health_timeout: Duration,
    /// A `/health` answer is reused this long (a burst of uploads asks once).
    pub health_ttl: Duration,
    /// Try another node after this much continuous GPU admission wait.
    pub gpu_wait_max: Duration,
    /// A node that failed is not asked again for this long.
    pub down_for: Duration,
    /// A node with this many waiting jobs takes no more.
    pub max_queue: u32,
    /// Largest upload; it is held in memory until the job is final.
    pub max_upload_bytes: usize,
    /// How long the client's upload may take; a longer one is abandoned
    /// (the client's fault, the node stays in service).
    pub upload_timeout: Duration,
    /// How long a node may take to answer once the upload is complete; a
    /// node that takes longer is failed over.
    pub answer_timeout: Duration,
    /// Clients may name a fallback node ([`FALLBACK_HEADER`]). Off by default.
    pub allow_fallback: bool,
    /// Any client's fallback may be on an internal address (loopback,
    /// private, link-local, this machine's own). Off: only a local caller's
    /// may; anyone else could otherwise make the router send uploads to
    /// services of its host or its networks. Not in the configuration
    /// file; for tests and embedding.
    pub fallback_loopback: bool,
    /// Finished jobs kept for `GET /v1/jobs/{id}`, by count and age.
    pub keep_finished: usize,
    pub keep_finished_ms: u64,
    pub poll_hint_s: u32,
    /// Jobs that are not final (their uploads are held in memory), all
    /// callers together; a further upload gets `503 busy` before its body
    /// is read.
    pub max_active_jobs: usize,
    /// The same for one client (a token); the local user is only held to
    /// `max_active_jobs`.
    pub max_active_per_client: usize,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            health_timeout: Duration::from_secs(2),
            iroh_health_timeout: Duration::from_secs(8),
            health_ttl: Duration::from_secs(3),
            gpu_wait_max: Duration::from_secs(60),
            down_for: Duration::from_secs(15),
            max_queue: 4,
            max_upload_bytes: 256 << 20,
            upload_timeout: Duration::from_secs(600),
            answer_timeout: Duration::from_secs(60),
            allow_fallback: false,
            fallback_loopback: false,
            keep_finished: 256,
            keep_finished_ms: 24 * 3600 * 1000,
            poll_hint_s: 5,
            max_active_jobs: 64,
            max_active_per_client: 16,
        }
    }
}

/// How the router reaches a node.
#[derive(Clone, Debug)]
pub enum Link {
    /// Over nurvoice-net: TLS URL or iroh, with the router's token there.
    /// `foreign_token`, when set, is used for jobs of foreign clients;
    /// otherwise they go with the own token and `priority=background`,
    /// which the node also puts in its lowest class.
    Remote {
        target: NodeTarget,
        foreign_token: Option<String>,
    },
    /// The worker in this process.
    Local(Node),
}

#[derive(Clone, Debug)]
pub struct NodeEntry {
    pub name: String,
    pub link: Link,
    /// The configuration calls it a machine of the user's own. Nothing else
    /// does: a joined machine names its device id itself.
    pub own: bool,
}

#[derive(Default)]
struct Seen {
    checked: Option<Instant>,
    /// When it last answered, Unix ms (for the router's `hosts`).
    answered_ms: Option<u64>,
    health: Option<Health>,
    route: Option<Route>,
    down_until: Option<Instant>,
    /// Jobs placed here since the last `/health` (remote nodes only).
    sent: u32,
}

struct Slot {
    entry: NodeEntry,
    seen: Mutex<Seen>,
}

/// The client's own node from [`FALLBACK_HEADER`].
#[derive(Clone, Debug)]
pub struct Fallback {
    route: Route,
    token: Option<String>,
}

/// For whom the router sends a job on.
#[derive(Clone, Debug)]
struct Sender {
    device: Option<DeviceId>,
    foreign: bool,
    /// The client's own `Authorization`, for the node in this process: it
    /// shares the token table, so the job runs as that client there and
    /// not as the local user. `None` only for a local caller.
    auth: Option<HeaderValue>,
    /// A gespräch ([`WANTS_HEADER`]): a node with speaker separation first.
    speakers: bool,
    /// Only to the user's own machines, away from external services
    /// ([`WANTS_NO_EXTERNAL`]).
    no_external: bool,
    /// Audio seconds the upload probably holds, from its size: the router
    /// places the job while the body still arrives.
    audio_s: f64,
}

impl Sender {
    fn of(caller: &Caller, headers: &HeaderMap) -> Self {
        let auth = match caller {
            Caller::Local => None,
            Caller::Client(_) => headers.get(AUTHORIZATION).cloned().map(|mut v| {
                v.set_sensitive(true);
                v
            }),
        };
        let wants = |what: &str| {
            headers
                .get_all(WANTS_HEADER)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .flat_map(|v| v.split(','))
                .any(|w| w.trim().eq_ignore_ascii_case(what))
        };
        let audio_s = headers
            .get(axum::http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<f64>().ok())
            .map_or(placement::UNKNOWN_AUDIO_S, |n| (n / placement::BYTES_PER_AUDIO_S).max(1.0));
        Sender {
            device: caller.client().and_then(|c| c.device),
            foreign: !caller.own(),
            auth,
            speakers: wants(WANTS_SPEAKERS),
            no_external: wants(WANTS_NO_EXTERNAL),
            audio_s,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Pick {
    Slot(usize),
    Fallback,
}

#[derive(Clone, Debug)]
struct Placement {
    attempt: AttemptId,
    pick: Pick,
    route: Option<Route>,
    node: Option<DeviceId>,
    speakers: bool,
}

#[derive(Default)]
struct Attempts {
    failed: HashSet<Pick>,
    /// A voluntary departure is not a failure. Only hard failover can
    /// return here; the recovered worker cannot initiate a second move.
    left: HashSet<Pick>,
}

impl Attempts {
    fn allows(&self, pick: Pick, replacing: Option<(&Placement, Duration)>) -> bool {
        !self.failed.contains(&pick)
            && replacing.is_none_or(|(old, _)| old.pick != pick && !self.left.contains(&pick))
    }
}

type Rank = (bool, bool, bool);

enum Fail {
    NoNode,
    Final(ApiError),
    Aborted,
}

enum PostErr {
    /// The node failed: try another one, pass this one over for a while.
    Retry(String),
    /// Skip only for this job (early disconnect or cancelled attempt).
    Skip(String),
    Final(ApiError),
    Aborted,
}

enum Follow {
    Moved(Placement),
    Done(TranscriptionVerbose),
    Final(ApiError),
    Cancelled,
    Retry(String),
}

struct RJob {
    owner: Owner,
    retention: Option<(Duration, Weak<Inner>)>,
    job: Mutex<Job>,
    version: watch::Sender<u64>,
    cancel: CancelToken,
    upload: Mutex<Option<Arc<Upload>>>,
    fallback: Option<Fallback>,
    sender: Sender,
}

impl RJob {
    fn view(&self) -> Job {
        let mut job = self.job.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if self.sender.foreign { job.timeline = Default::default(); job.gpu_wait_reason = None; }
        job
    }

    fn for_caller(&self, caller: &Caller) -> Job {
        let mut job = self.view();
        if !caller.own() { job.timeline = Default::default(); job.gpu_wait_reason = None; }
        job
    }

    /// Failed or cancelled: an upload with its id is a retry and replaces it.
    fn retired(&self) -> bool {
        let state = self.job.lock().unwrap_or_else(|p| p.into_inner()).state;
        matches!(state, JobState::Failed | JobState::Cancelled)
    }

    fn update(&self, f: impl FnOnce(&mut Job)) {
        {
            let mut j = self.job.lock().unwrap_or_else(|p| p.into_inner());
            if j.state.is_final() {
                return;
            }
            f(&mut j);
        }
        self.version.send_modify(|v| *v += 1);
    }

    /// Makes the job final; only the first call counts.
    fn finish(
        self: &Arc<Self>,
        state: JobState,
        result: Option<TranscriptionVerbose>,
        error: Option<ApiError>,
    ) {
        let id = {
            let mut j = self.job.lock().unwrap_or_else(|p| p.into_inner());
            if j.state.is_final() {
                return;
            }
            j.state = state;
            j.finished_ms = Some(nurvoice_sync::now_ms());
            j.gpu_wait_reason = None;
            j.gpu_wait_ms = None;
            j.position = None;
            j.retry_after_s = None;
            if state == JobState::Done {
                j.progress = Some(1.0);
            }
            j.result = result.map(|mut r| {
                r.job_id = Some(j.id);
                r
            });
            j.error = error;
            j.id
        };
        self.upload.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some((after, table)) = &self.retention {
            // Start the one-shot at completion. Neither the router nor a pruned
            // transcript should be kept alive by the timer.
            let delay = tokio::time::sleep(*after);
            let table = table.clone();
            let submission = Arc::downgrade(self);
            tokio::spawn(async move {
                delay.await;
                let (Some(inner), Some(job)) = (table.upgrade(), submission.upgrade()) else {
                    return;
                };
                let mut jobs = inner.jobs.lock().unwrap_or_else(|p| p.into_inner());
                // A failed or cancelled job can have been replaced under the same id.
                if jobs
                    .get(&id)
                    .is_some_and(|current| Arc::ptr_eq(current, &job))
                {
                    jobs.remove(&id);
                }
            });
        }
        log::info!("job {id}: {state:?}");
        self.version.send_modify(|v| *v += 1);
    }
}

/// Who may call: shared by the router's and the cache's routes.
#[derive(Clone)]
pub struct Gate {
    pub tokens: Arc<dyn TokenStore>,
    pub local_without_token: bool,
}

/// The authenticated caller; rejects with `401 invalid_token`.
pub struct Who(pub Caller);

impl<S> FromRequestParts<S> for Who
where
    S: Send + Sync,
    Gate: FromRef<S>,
{
    type Rejection = Failure;

    async fn from_request_parts(parts: &mut Parts, s: &S) -> Result<Self, Failure> {
        let gate = Gate::from_ref(s);
        authenticate(
            &*gate.tokens,
            gate.local_without_token,
            parts.extensions.get::<Peer>(),
            &parts.headers,
        )
        .map(Who)
        .map_err(Failure)
    }
}

struct Inner {
    cfg: RouterConfig,
    selector: Selector,
    gate: Gate,
    jobs: Mutex<HashMap<JobId, Arc<RJob>>>,
    /// Uploads being received that are not a job yet, per owner.
    arriving: Mutex<HashMap<Owner, Vec<Arc<Incoming>>>>,
}

/// Cancellations kept for an upload that did not name its job in the header.
const MAX_CANCELS_PER_UPLOAD: usize = 128;

/// An upload whose body is still being read. A cancellation of its job
/// overtakes it and finds no job yet, so it is noted here.
struct Incoming {
    /// The job, when the header names it.
    id: Option<JobId>,
    /// Which try of a router in front this is.
    attempt: Option<HeaderValue>,
    cancelled: Mutex<Vec<JobId>>,
    /// What a node is getting meanwhile.
    body: Arc<Upload>,
}

impl Incoming {
    /// `running`: the job is there already and ends by itself.
    fn cancel(&self, id: JobId, attempt: Option<&HeaderValue>, running: bool) {
        // a late cancellation of an earlier try is not meant for this one
        let other_try = attempt.is_some() && self.attempt.is_some() && attempt != self.attempt.as_ref();
        if other_try || self.id.is_some_and(|own| own != id) {
            return;
        }
        if self.id.is_some() && !running {
            // what still arrives goes to no node any more
            self.body.fail("the job was cancelled");
        }
        let mut ids = self.cancelled.lock().unwrap_or_else(|p| p.into_inner());
        if ids.contains(&id) {
            return;
        }
        if ids.len() >= MAX_CANCELS_PER_UPLOAD {
            ids.remove(0);
        }
        ids.push(id);
    }

    fn is_cancelled(&self, id: &JobId) -> bool {
        self.cancelled.lock().unwrap_or_else(|p| p.into_inner()).contains(id)
    }
}

/// One upload being received; dropping it frees the place.
struct Arriving {
    router: Router,
    owner: Owner,
    upload: Arc<Incoming>,
}

impl Drop for Arriving {
    fn drop(&mut self) {
        let mut m = self.router.inner.arriving.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(uploads) = m.get_mut(&self.owner) {
            uploads.retain(|u| !Arc::ptr_eq(u, &self.upload));
            if uploads.is_empty() {
                m.remove(&self.owner);
            }
        }
    }
}

/// The router role. Cheap to clone.
#[derive(Clone)]
pub struct Router {
    /// The removals on disk, for a server without a device list of its own.
    revoked_ids: Arc<HashSet<DeviceId>>,
    devices: Option<Arc<nurvoice_node::DeviceBook>>,
    inner: Arc<Inner>,
    slots: Slots,
    joined: Option<Arc<Joined>>,
}

type Slots = Arc<[Arc<Slot>]>;

struct Joined {
    path: std::path::PathBuf,
    cached: Mutex<Option<(crate::tokens::Stamp, Slots)>>,
}

fn slot(entry: NodeEntry) -> Arc<Slot> {
    Arc::new(Slot {
        entry,
        seen: Mutex::default(),
    })
}

impl FromRef<Router> for Gate {
    fn from_ref(r: &Router) -> Gate {
        r.inner.gate.clone()
    }
}

fn bad_request(msg: impl Into<String>) -> Failure {
    Failure::new(ErrorCode::BadRequest, msg)
}

fn retryable(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::Busy
            | ErrorCode::ModelUnavailable
            | ErrorCode::NoNode
            | ErrorCode::Internal
            | ErrorCode::RateLimited
            | ErrorCode::InvalidToken
            | ErrorCode::Forbidden
            | ErrorCode::NotFound
    )
}

impl Router {
    /// `selector` carries the client (with the iroh endpoint, if any) and
    /// is given the configured timeouts.
    pub fn new(
        cfg: RouterConfig,
        nodes: Vec<NodeEntry>,
        mut selector: Selector,
        gate: Gate,
    ) -> Self {
        selector.lan_timeout = cfg.health_timeout;
        selector.url_timeout = cfg.health_timeout;
        selector.iroh_timeout = cfg.iroh_health_timeout;
        Router {
            revoked_ids: Default::default(),
            devices: None,
            slots: nodes.into_iter().map(slot).collect(),
            joined: None,
            inner: Arc::new(Inner {
                cfg,
                selector,
                gate,
                jobs: Mutex::default(),
                arriving: Mutex::default(),
            }),
        }
    }

    pub(crate) fn with_devices(mut self, book: Arc<nurvoice_node::DeviceBook>) -> Self {
        self.devices = Some(book);
        self
    }

    pub(crate) fn with_revoked(mut self, ids: Arc<HashSet<DeviceId>>) -> Self {
        self.revoked_ids = ids;
        self
    }

    fn restricted(&self) -> bool {
        !self.revoked_ids.is_empty() || self.devices.as_ref().is_some_and(|b| b.has_removals())
    }

    /// Not removed. This server's own id always is: after its own removal it
    /// still serves the clients of its configuration.
    fn permitted(&self, id: DeviceId) -> bool {
        !self.revoked_ids.contains(&id) && self.devices.as_ref().is_none_or(|book| id == book.device() || !book.is_removed(&id))
    }

    /// Whether slot `i` is the device that sent the job. It gave the job away,
    /// and its worker may be waiting for this very answer.
    fn is_sender(&self, i: usize, sender: &Sender) -> bool {
        matches!(&self.slots[i].entry.link, Link::Remote { target, .. } if Some(target.device) == sender.device)
    }

    fn permitted_slot(&self, i: usize) -> bool {
        match &self.slots[i].entry.link {
            Link::Local(_) => true,
            Link::Remote { target, .. } => self.permitted(target.device),
        }
    }

    pub(crate) fn with_joined(mut self, path: std::path::PathBuf) -> Self {
        self.joined = Some(Arc::new(Joined {
            path,
            cached: Mutex::default(),
        }));
        self
    }

    /// Keep slot indices, credentials and routes together for the entire
    /// job, including long polls, cancellation and failover across a reload.
    fn snapshot(&self) -> Self {
        let Some(joined) = &self.joined else {
            return self.clone();
        };
        let mut cache = joined.cached.lock().unwrap_or_else(|p| p.into_inner());
        let stamp = crate::tokens::stamp(&joined.path);
        let slots = match &*cache {
            Some((seen, slots)) if *seen == stamp => slots.clone(),
            _ => match crate::pairing::entries(&joined.path) {
                Ok(entries) => {
                    let slots: Slots = self.slots.iter().cloned()
                        .chain(entries.into_iter().map(slot))
                        .collect();
                    *cache = Some((stamp, slots.clone()));
                    slots
                }
                Err(e) => {
                    log::error!("cannot load joined nodes: {e}");
                    self.slots.clone()
                }
            },
        };
        Self {
            inner: self.inner.clone(),
            devices: self.devices.clone(),
            revoked_ids: self.revoked_ids.clone(),
            slots,
            joined: None,
        }
    }

    pub fn config(&self) -> &RouterConfig {
        &self.inner.cfg
    }

    /// Jobs not final yet (the router's `queue_len`).
    pub fn active(&self) -> u32 {
        self.jobs()
            .values()
            .filter(|j| !j.view().state.is_final())
            .count() as u32
    }

    /// A place for one more upload of `caller`, before its body is read:
    /// every job that is not final holds its upload in memory, so their
    /// number is bounded in all and per client.
    fn admit(&self, caller: &Caller, id: Option<JobId>, headers: &HeaderMap, body: &Arc<Upload>) -> Result<Arriving, Failure> {
        let owner = caller.owner();
        let busy = |msg: &str| {
            Failure(ApiError::new(ErrorCode::Busy, msg).with_retry(self.inner.cfg.poll_hint_s.max(1)))
        };
        let (mut all, mut own) = (0usize, 0usize);
        for j in self.jobs().values() {
            let state = j.job.lock().unwrap_or_else(|p| p.into_inner()).state;
            if !state.is_final() {
                all += 1;
                own += usize::from(j.owner == owner);
            }
        }
        let mut arriving = self.inner.arriving.lock().unwrap_or_else(|p| p.into_inner());
        all += arriving.values().map(Vec::len).sum::<usize>();
        own += arriving.get(&owner).map_or(0, Vec::len);
        if all >= self.inner.cfg.max_active_jobs.max(1) {
            return Err(busy("too many jobs at once"));
        }
        if !matches!(caller, Caller::Local) && own >= self.inner.cfg.max_active_per_client.max(1) {
            return Err(busy("too many jobs of this client at once"));
        }
        let upload = Arc::new(Incoming { id, attempt: headers.get(ATTEMPT_HEADER).cloned(), cancelled: Mutex::default(), body: body.clone() });
        arriving.entry(owner.clone()).or_default().push(upload.clone());
        Ok(Arriving {
            router: self.clone(),
            owner,
            upload,
        })
    }

    fn jobs(&self) -> std::sync::MutexGuard<'_, HashMap<JobId, Arc<RJob>>> {
        self.inner.jobs.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The paths the router takes over from `node`, the one in this process.
    pub fn routes(&self, node: &Node) -> axum::Router {
        let limit = DefaultBodyLimit::max(self.inner.cfg.max_upload_bytes.saturating_add(1 << 20));
        axum::Router::new()
            .route(TRANSCRIPTIONS, post(post_transcriptions).layer(limit))
            .route(JOBS, get(list_jobs))
            .route(
                &format!("{JOBS_PREFIX}{{id}}"),
                get(get_job).delete(cancel_job).layer(Extension(node.clone())),
            )
            .route(&format!("{JOBS_PREFIX}{{id}}/result"), get(get_job))
            .with_state(self.clone())
    }

    // --- nodes ---------------------------------------------------------------

    fn seen(&self, i: usize) -> std::sync::MutexGuard<'_, Seen> {
        self.slots[i]
            .seen
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    fn mark_down(&self, i: usize) {
        let mut s = self.seen(i);
        s.down_until = Some(Instant::now() + self.inner.cfg.down_for);
        s.checked = None;
        s.health = None;
    }

    /// The node's `/health` and the route that answered; `None` when it
    /// cannot be reached. `fresh` skips the reuse window.
    async fn health_of(&self, i: usize, fresh: bool) -> Option<(Health, Option<Route>)> {
        if !self.permitted_slot(i) { return None; }
        let slot = &self.slots[i];
        let target = match &slot.entry.link {
            Link::Local(node) => return Some((node.health(), None)),
            Link::Remote { target, .. } => target,
        };
        let now = Instant::now();
        {
            let s = self.seen(i);
            if !fresh && s.down_until.is_some_and(|t| t > now) {
                return None;
            }
            if !fresh
                && let (Some(at), Some(h)) = (s.checked, &s.health)
                && now.duration_since(at) < self.inner.cfg.health_ttl
            {
                return Some((h.clone(), s.route.clone()));
            }
        }
        match self.inner.selector.select(target, &[]).await {
            Ok(sel) => {
                let mut s = self.seen(i);
                if s.down_until.is_some() {
                    log::info!("node {}: reachable again", slot.entry.name);
                }
                s.checked = Some(Instant::now());
                s.answered_ms = Some(nurvoice_sync::now_ms());
                s.health = Some(sel.health.clone());
                s.route = Some(sel.route.clone());
                s.down_until = None;
                s.sent = 0;
                drop(s);
                if let (Some(book), Some(id)) = (&self.devices, sel.health.device) {
                    book.contacts().reached(id);
                }
                Some((sel.health, Some(sel.route)))
            }
            Err(u) => {
                // an unreachable node is an expected state: say so once, not at every probe
                if self.seen(i).down_until.is_none() {
                    log::warn!("node {}: {u}", slot.entry.name);
                } else {
                    log::debug!("node {}: {u}", slot.entry.name);
                }
                self.mark_down(i);
                if let Some(book) = &self.devices {
                    book.contacts().missed(target.device);
                }
                None
            }
        }
    }

    /// The nodes as the router saw them last, for its `/health`. Nodes not
    /// asked within the reuse window are asked now, in the background; the
    /// answer waits for them at most `health_timeout`, then gives what it has.
    pub async fn hosts(&self) -> Vec<Host> {
        self.snapshot().probe_hosts().await
    }

    /// Whether a machine of the user behind this router can take audio that
    /// is to stay on their own machines, as [`Self::hosts`] saw them last.
    pub fn has_place_inside(&self) -> bool {
        let r = self.snapshot();
        (0..r.slots.len()).any(|i| {
            r.permitted_slot(i)
                && r.last_health(i).0.is_some_and(|h| h.roles.contains(Roles::COMPUTE) && r.keeps_inside(Pick::Slot(i), &h))
        })
    }

    /// The node's `/health` as it was last answered, and when.
    fn last_health(&self, i: usize) -> (Option<Health>, Option<u64>) {
        match &self.slots[i].entry.link {
            Link::Local(node) => (Some(node.health()), Some(nurvoice_sync::now_ms())),
            Link::Remote { .. } => {
                let s = self.seen(i);
                (s.health.clone(), s.answered_ms)
            }
        }
    }

    /// Whether audio that is to stay on the user's own machines may go
    /// there: the node says that it keeps to that, and it is the user's.
    /// That is known of this process and of a node the configuration says it
    /// of ([`NodeEntry::own`]). A device id on the signed list shows nothing:
    /// it comes with the ticket or from the node, without the device's key.
    fn keeps_inside(&self, pick: Pick, h: &Health) -> bool {
        let Pick::Slot(i) = pick else { return false };
        let entry = &self.slots[i].entry;
        (entry.own || matches!(entry.link, Link::Local(_))) && h.takes_no_external()
    }

    async fn probe_hosts(&self) -> Vec<Host> {
        let probes: Vec<_> = (0..self.slots.len())
            .map(|i| {
                let r = self.clone();
                tokio::spawn(async move {
                    r.health_of(i, false).await;
                })
            })
            .collect();
        let _ = tokio::time::timeout(self.inner.cfg.health_timeout, join_all(probes)).await;
        self.slots
            .iter()
            .enumerate()
            .filter(|(i, _)| self.permitted_slot(*i))
            .map(|(i, slot)| {
                let (health, seen_ms) = self.last_health(i);
                Host {
                    name: slot.entry.name.clone(),
                    health,
                    seen_ms,
                }
            })
            .collect()
    }

    /// Prefer a node that can start now, even to a faster GPU. On a
    /// voluntary move, another blocked GPU is not an alternative.
    fn rank(
        h: &Health,
        speakers: bool,
        replacing: Option<&Placement>,
    ) -> Option<Rank> {
        if !h.roles.contains(Roles::COMPUTE) {
            return None;
        }
        let waiting = h.waiting_for_gpu();
        if let Some(old) = replacing
            && (waiting || (h.device.is_some() && h.device == old.node)
                || (speakers && old.speakers && !h.speakers()))
        {
            return None;
        }
        let dictating = h.dictation_active || h.running == Some(JobClass::Dictation);
        Some((speakers && !h.speakers(), waiting, dictating))
    }

    /// How the node looks to [`placement::choose`]: what it measured, or a
    /// slow guess for a model it has not measured yet or a node that
    /// reports nothing. Jobs placed since its `/health` count as waiting.
    fn candidate(pick: Pick, h: &Health, sent: u32, audio_s: f64) -> Candidate {
        let mut speeds: Vec<NodeSpeed> = h
            .speeds
            .iter()
            .map(NodeSpeed::from_report)
            .collect();
        if speeds.is_empty() {
            // an older node: its waiting jobs have no length, count them as this one
            let model = h.model.as_ref();
            speeds.push(NodeSpeed {
                queued_audio_s: f64::from(h.queue_len) * audio_s,
                ..NodeSpeed::assumed(model.map_or("unknown", |m| m.name.as_str()), model.is_none_or(|m| m.loaded))
            });
        }
        for s in &mut speeds {
            // In older CPU numbers the first short cold run may have booked
            // the cost of the first Whisper window as load time. With few
            // measurements, count only the larger of the two.
            if !s.loaded && s.samples < placement::MIN_SAMPLES
                && h.model.as_ref().is_some_and(|m| m.name == s.model && m.backend.as_deref() == Some("cpu"))
                && matches!(s.model_class, placement::ModelClass::WhisperSmall
                    | placement::ModelClass::WhisperMedium | placement::ModelClass::WhisperLarge)
            {
                s.cold_load_s = (s.cold_load_s - s.fixed_s).max(0.0);
            }
            s.queued_audio_s += f64::from(sent) * audio_s;
        }
        Candidate {
            id: format!("{pick:?}"),
            kind: CandidateKind::Own,
            reachable: true,
            path_s: 0.0,
            speeds,
        }
    }

    /// Do not trade a known wait for a longer predicted finish. The
    /// assumed speed used to rank unmeasured nodes is not a measurement.
    fn worth_moving(candidate: &Candidate, audio_s: f64, elapsed: Duration) -> bool {
        let mut measured = candidate.clone();
        measured.speeds.retain(|s| s.samples > 0);
        placement::expected_finish(&measured, audio_s, None)
            .is_none_or(|seconds| seconds < elapsed.as_secs_f64())
    }

    fn assess(
        &self,
        pick: Pick,
        h: &Health,
        sender: &Sender,
        attempts: &Attempts,
        replacing: Option<(&Placement, Duration)>,
    ) -> Option<(Rank, Candidate)> {
        if sender.no_external && !self.keeps_inside(pick, h) {
            return None;
        }
        let sent = match pick {
            Pick::Slot(i) => self.seen(i).sent,
            Pick::Fallback => 0,
        };
        let rank = Self::rank(h, sender.speakers, replacing.map(|r| r.0))?;
        let queue = h.queue_len.saturating_add(sent);
        if queue >= self.inner.cfg.max_queue || (attempts.left.contains(&pick)
            && (h.waiting_for_gpu() || h.dictation_active || h.running.is_some() || queue != 0))
        {
            return None;
        }
        let candidate = Self::candidate(pick, h, sent, sender.audio_s);
        if let Some((_, elapsed)) = replacing
            && !Self::worth_moving(&candidate, sender.audio_s, elapsed)
        {
            log::info!("GPU wait {elapsed:?}: {} would take longer", self.name(pick));
            return None;
        }
        Some((rank, candidate))
    }

    /// Speaker separation first for meetings, then admission and dictation.
    /// Within the best rank, prefer model class and then earliest finish.
    async fn choose(
        &self,
        attempts: &Attempts,
        sender: &Sender,
        replacing: Option<(&Placement, Duration)>,
    ) -> Option<Placement> {
        let probes = (0..self.slots.len())
            .filter(|&i| attempts.allows(Pick::Slot(i), replacing) && !self.is_sender(i, sender))
            .map(|i| async move {
                let returning = attempts.left.contains(&Pick::Slot(i));
                (i, self.health_of(i, returning).await)
            });
        let mut seen = Vec::new();
        for (i, got) in join_all(probes).await {
            let Some((h, route)) = got else { continue };
            if !self.permitted_slot(i) || h.device.is_some_and(|id| !self.permitted(id) || Some(id) == sender.device) { continue; }
            let pick = Pick::Slot(i);
            if let Some((rank, candidate)) = self.assess(pick, &h, sender, attempts, replacing) {
                let node = match &self.slots[i].entry.link {
                    Link::Local(n) => n.config().device,
                    Link::Remote { target, .. } => target.device,
                };
                seen.push((rank, candidate, Placement {
                    attempt: AttemptId::new(), pick, route, node: Some(h.device.unwrap_or(node)), speakers: h.speakers(),
                }));
            }
        }
        let best = seen.iter().map(|s| s.0).min()?;
        let field: Vec<Candidate> =
            seen.iter().filter(|s| s.0 == best).map(|s| s.1.clone()).collect();
        let (id, _) = placement::choose(&field, sender.audio_s, None, true)?;
        let selected = seen.into_iter().find(|s| s.1.id == id)?.2;
        // Remote health is cached; local health already includes these jobs.
        if let Pick::Slot(i) = selected.pick
            && matches!(self.slots[i].entry.link, Link::Remote { .. })
        {
            self.seen(i).sent += 1;
        }
        Some(selected)
    }

    async fn send(
        &self,
        pick: Pick,
        route: Option<&Route>,
        fallback: Option<&Fallback>,
        sender: &Sender,
        mut req: Request<ReqBody>,
        timeout: Option<Duration>,
    ) -> Result<Response<RespBody>, String> {
        let foreign = sender.foreign;
        let (route, token) = match pick {
            Pick::Slot(i) => match &self.slots[i].entry.link {
                Link::Local(node) => {
                    // a forwarded request is local only if its caller was
                    match &sender.auth {
                        Some(auth) => {
                            req.headers_mut().insert(AUTHORIZATION, auth.clone());
                            req.extensions_mut().insert(Peer::network());
                        }
                        None => {
                            req.extensions_mut().insert(Peer::local());
                        }
                    }
                    let resp = match node.router().oneshot(req.map(axum::body::Body::new)).await {
                        Ok(r) => r,
                        Err(never) => match never {},
                    };
                    return Ok(resp.map(|b| b.map_err(|e| BodyError(e.to_string())).boxed_unsync()));
                }
                Link::Remote {
                    target,
                    foreign_token,
                } => {
                    let token = match foreign_token {
                        Some(t) if foreign => t.clone(),
                        _ => target.token.clone(),
                    };
                    (route.ok_or("no route")?.clone(), Some(token))
                }
            },
            Pick::Fallback => {
                let fb = fallback.ok_or("no fallback")?;
                (fb.route.clone(), fb.token.clone())
            }
        };
        if let Some(t) = token {
            let v = HeaderValue::from_str(&format!("Bearer {t}")).map_err(|e| e.to_string())?;
            req.headers_mut().insert(AUTHORIZATION, v);
        }
        let sent = self.inner.selector.client.send(&route, req);
        let sent = match timeout {
            Some(t) => tokio::time::timeout(t, sent)
                .await
                .map_err(|_| "timed out".to_string())?,
            None => sent.await,
        };
        sent.map(|resp| resp.map(|b| b.map_err(|e| BodyError(e.to_string())).boxed_unsync()))
            .map_err(|e| e.to_string())
    }

    fn still_permitted(&self, pl: &Placement) -> bool {
        !matches!(pl.pick, Pick::Slot(i) if !self.permitted_slot(i))
            && pl.node.map_or_else(|| !self.restricted(), |id| self.permitted(id))
    }

    /// Ends when the node of `pl` is removed.
    async fn revoked(&self, pl: &Placement) {
        let Some(book) = &self.devices else { return std::future::pending().await };
        let mut changes = book.changes();
        while self.still_permitted(pl) && changes.changed().await.is_ok() {}
    }

    /// [`Self::post_active`] until the sender or the node is removed.
    async fn post(
        &self, target: &mut Placement, upload: &Arc<Upload>, fallback: Option<&Fallback>,
        sender: &Sender, speculative: bool,
    ) -> Result<Job, PostErr> {
        let initial = target.clone();
        tokio::select! {
            biased;
            _ = nurvoice_node::DeviceBook::wait_removed(self.devices.as_deref(), sender.device) => {
                upload.fail("sender removed");
                if let Some(id) = upload.job_id() { self.delete_on(&initial, id, fallback, sender).await; }
                Err(PostErr::Aborted)
            }
            _ = self.revoked(&initial) => Err(PostErr::Skip("destination removed".into())),
            result = self.post_active(target, upload, fallback, sender, speculative) => result,
        }
    }

    /// Sends the upload as an async job to one node.
    async fn post_active(
        &self,
        target: &mut Placement,
        upload: &Arc<Upload>,
        fallback: Option<&Fallback>,
        sender: &Sender,
        speculative: bool,
    ) -> Result<Job, PostErr> {
        let body_sent = Arc::new(tokio::sync::Notify::new());
        let live = Arc::new(());
        let body = if speculative || self.devices.is_some() {
            upload.replay(body_sent.clone(), &live)
        } else {
            upload.body_telling(body_sent.clone())
        };
        let mut req = Request::post(TRANSCRIPTIONS)
            .header(CONTENT_TYPE, upload.content_type())
            .header(ATTEMPT_HEADER, target.attempt.to_string());
        // the node may be a router itself and picks before it reads the form
        for (wanted, what) in [(sender.speakers, WANTS_SPEAKERS), (sender.no_external, WANTS_NO_EXTERNAL)] {
            if wanted {
                req = req.header(WANTS_HEADER, what);
            }
        }
        let req = req.body(body).expect("static request");
        // the client's upload and the node's answer have separate limits:
        // a slow client is no reason to give up on the node. The node's
        // limit starts once it has the whole body, not when the client is
        // done: after a failover the router sends the upload anew.
        // The list of this moment counts, not that of the choice.
        if sender.device.is_some_and(|id| !self.permitted(id)) { return Err(PostErr::Aborted); }
        if !self.still_permitted(target) {
            return Err(PostErr::Skip("destination removed or not identified".to_owned()));
        }
        let sending = async {
            let response = self.send(target.pick, target.route.as_ref(), fallback, sender, req, None).await?;
            // Early headers also start the answer deadline, even when the
            // peer declined to read the upload. Never reset it for the body.
            body_sent.notify_one();
            let status = response.status();
            let body = read_all(response.into_body()).await?;
            Ok::<_, String>((status, body))
        };
        tokio::pin!(sending);
        let sent = tokio::select! {
            r = &mut sending => r,
            _ = body_sent.notified() => {
                match tokio::time::timeout(self.inner.cfg.answer_timeout, &mut sending).await {
                    Ok(r) => r,
                    Err(_) => Err("no answer in time".into()),
                }
            }
            _ = tokio::time::sleep(self.inner.cfg.upload_timeout) => {
                if upload.complete() {
                    // the client was done in time; the node takes too long
                    // to take the body
                    Err("the node took too long to take the upload".into())
                } else {
                    upload.fail("the client's upload took too long");
                    return Err(PostErr::Aborted);
                }
            }
        };
        if upload.failed() {
            return Err(PostErr::Aborted);
        }
        let uncertain = match sent {
            Ok((status, body)) if status.is_success() => match serde_json::from_slice::<Job>(&body) {
                Ok(job) => {
                    target.node = job.node.or(target.node);
                    return Ok(job);
                }
                Err(e) => format!("node answered no job: {e}"),
            },
            Ok((status, body)) => {
                let error = api_error(status, &body);
                if status == StatusCode::CONFLICT && error.code == ErrorCode::Cancelled {
                    return Err(PostErr::Skip(error.message));
                }
                if !retryable(error.code) {
                    return Err(PostErr::Final(error));
                }
                let why = format!("{}: {}", status.as_u16(), error.message);
                // A gateway error can hide a successful submission. A
                // structured refusal from the worker is unambiguous.
                if !status.is_server_error() || serde_json::from_slice::<ErrorBody>(&body).is_ok() {
                    return Err(PostErr::Retry(why));
                }
                why
            }
            Err(why) => why,
        };
        // Until the job ID and final boundary are available, this reader
        // cannot have submitted anything. Otherwise DELETE may even race
        // ahead of registration on the worker's other connection.
        let Some(id) = upload.job_id() else { return Err(PostErr::Skip(uncertain)) };
        self.delete_on(target, id, fallback, sender).await;
        Err(PostErr::Retry(uncertain))
    }

    async fn target(
        &self,
        sender: &Sender,
        fallback: Option<&Fallback>,
        attempts: &Attempts,
        replacing: Option<(&Placement, Duration)>,
    ) -> Option<Placement> {
        if let Some(pl) = self.choose(attempts, sender, replacing).await {
            return Some(pl);
        }
        // nothing says what the fallback does with the audio
        let fallback = fallback.filter(|_| !sender.no_external)?;
        let pick = Pick::Fallback;
        if !attempts.allows(pick, replacing) {
            return None;
        }
        let mut pl = Placement { attempt: AttemptId::new(), pick, route: None, node: None, speakers: false };
        if replacing.is_some() || attempts.left.contains(&pick) || self.restricted() {
            // Use the already vetted, pinned route and only the fallback's token.
            let probe = async {
                let req = Request::get(HEALTH).body(empty_body()).ok()?;
                let resp = self.send(pick, None, Some(fallback), sender, req, None).await.ok()?;
                if !resp.status().is_success() {
                    return None;
                }
                let bytes = http_body_util::Limited::new(resp.into_body(), 1 << 20)
                    .collect().await.ok()?.to_bytes();
                serde_json::from_slice::<Health>(&bytes).ok()
            };
            let h = tokio::time::timeout(self.inner.cfg.health_timeout, probe).await.ok()??;
            if h.device.is_some_and(|id| !self.permitted(id)) { return None; }
            self.assess(pick, &h, sender, attempts, replacing)?;
            pl.node = h.device;
            pl.speakers = h.speakers();
        }
        Some(pl)
    }

    /// Picks a node and hands the upload over, moving on while nodes fail.
    async fn place(
        &self,
        upload: &Arc<Upload>,
        fallback: Option<&Fallback>,
        sender: &Sender,
        attempts: &mut Attempts,
    ) -> Result<Placement, Fail> {
        loop {
            let mut target = tokio::select! {
                biased;
                _ = nurvoice_node::DeviceBook::wait_removed(self.devices.as_deref(), sender.device) => return Err(Fail::Aborted),
                target = self.target(sender, fallback, attempts, None) => match target {
                    Some(t) => t,
                    None => return Err(Fail::NoNode),
                },
            };
            match self.post(&mut target, upload, fallback, sender, false).await {
                Ok(_) => return Ok(target),
                Err(PostErr::Aborted) => return Err(Fail::Aborted),
                Err(PostErr::Final(e)) => return Err(Fail::Final(e)),
                Err(PostErr::Retry(why)) => {
                    log::warn!("node {} refused the upload: {why}", self.name(target.pick));
                    if let Pick::Slot(i) = target.pick {
                        self.mark_down(i);
                    }
                }
                Err(PostErr::Skip(why)) => {
                    log::info!("upload to {} broke off: {why}", self.name(target.pick));
                }
            }
            attempts.failed.insert(target.pick);
        }
    }

    fn name(&self, pick: Pick) -> &str {
        match pick {
            Pick::Slot(i) => &self.slots[i].entry.name,
            Pick::Fallback => "fallback",
        }
    }

    /// [`Self::follow_active`] until the sender or the node is removed.
    async fn follow(
        &self, job: &Arc<RJob>, id: JobId, pl: &Placement, upload: &Arc<Upload>, attempts: &mut Attempts,
    ) -> Follow {
        // The cancelled job itself takes back what was handed over, also a
        // transfer to another node that is still under way.
        let sender_removed = async {
            nurvoice_node::DeviceBook::wait_removed(self.devices.as_deref(), job.sender.device).await;
            job.cancel.cancel();
            job.finish(JobState::Cancelled, None, None);
            std::future::pending::<()>().await
        };
        tokio::select! {
            biased;
            _ = sender_removed => unreachable!("never ends"),
            _ = self.revoked(pl) => Follow::Retry("destination removed".into()),
            result = self.follow_active(job, id, pl, upload, attempts) => result,
        }
    }

    /// Follows the job on its node with the long poll until it is final.
    async fn follow_active(
        &self,
        job: &RJob,
        id: JobId,
        pl: &Placement,
        upload: &Arc<Upload>,
        attempts: &mut Attempts,
    ) -> Follow {
        let mut errors = 0;
        let limit = self.inner.cfg.gpu_wait_max;
        let mut remaining: Option<Duration> = None;
        let mut observed = None;
        loop {
            if !self.still_permitted(pl) { return Follow::Retry("destination removed".into()); }
            // The worker wakes this poll on admission changes. Keep the
            // full wait for queued and transcribing jobs, even at limit=1.
            let wait = remaining.map_or(MAX_WAIT_SECS, |d| {
                d.as_millis().div_ceil(1000).clamp(1, MAX_WAIT_SECS.into()) as u32
            });
            let path = format!("{}&gpu={}", job_result_path(&id, wait), remaining.is_some());
            let req = Request::get(path)
                .body(empty_body())
                .expect("static request");
            let timeout = Some(Duration::from_secs(u64::from(wait) + 15));
            let sent = tokio::select! {
                r = self.send(pl.pick, pl.route.as_ref(), job.fallback.as_ref(), &job.sender, req, timeout) => r,
                _ = job.cancel.cancelled() => {
                    self.cancel_on(pl, id, job).await;
                    return Follow::Cancelled;
                }
            };
            let answer = match sent {
                Ok(resp) => {
                    let status = resp.status();
                    read_all(resp.into_body()).await.map(|b| (status, b))
                }
                Err(e) => Err(e),
            };
            let (status, body) = match answer {
                Ok(a) => a,
                Err(e) => {
                    errors += 1;
                    let reachable = match pl.pick {
                        Pick::Slot(i) => self.health_of(i, true).await.is_some(),
                        Pick::Fallback => errors < 2,
                    };
                    if !reachable || errors >= 3 {
                        return Follow::Retry(format!("lost the node: {e}"));
                    }
                    continue;
                }
            };
            if status == StatusCode::NOT_FOUND {
                return Follow::Retry("the node no longer knows the job".into());
            }
            if !status.is_success() {
                let e = api_error(status, &body);
                errors += 1;
                if errors >= 3 || !retryable(e.code) {
                    return Follow::Retry(format!("{}: {}", status.as_u16(), e.message));
                }
                continue;
            }
            errors = 0;
            let nj: Job = match serde_json::from_slice(&body) {
                Ok(j) => j,
                Err(e) => return Follow::Retry(format!("node answered no job: {e}")),
            };
            if !self.still_permitted(pl) { return Follow::Retry("destination removed".into()); }
            if !job.sender.foreign && !nj.timeline.is_empty() { job.update(|j| j.timeline.merge(&nj.timeline)); }
            match nj.state {
                JobState::Done => {
                    return match nj.result {
                        Some(r) => Follow::Done(r),
                        None => Follow::Retry("done without a result".into()),
                    };
                }
                JobState::Failed => {
                    let e = nj
                        .error
                        .unwrap_or_else(|| ApiError::new(ErrorCode::Internal, "failed"));
                    return if retryable(e.code) {
                        Follow::Retry(format!("failed there: {}", e.message))
                    } else {
                        Follow::Final(e)
                    };
                }
                JobState::Cancelled => return Follow::Retry("the node cancelled it".into()),
                JobState::Queued | JobState::Running => {
                    // Older workers may report only the reason. Count from
                    // first observation, never from upload or job start.
                    let elapsed = if let Some(ms) = nj.gpu_wait_ms {
                        Some(Duration::from_millis(ms))
                    } else if nj.gpu_wait_reason.is_some() {
                        Some(observed.get_or_insert_with(Instant::now).elapsed())
                    } else {
                        observed = None;
                        None
                    };
                    job.update(|j| {
                        j.state = nj.state;
                        j.position = nj.position;
                        j.progress = nj.progress;
                        j.gpu_wait_reason = nj.gpu_wait_reason;
                        j.gpu_wait_ms = nj.gpu_wait_ms;
                        if nj.state == JobState::Running && j.started_ms.is_none() {
                            j.started_ms = nj.started_ms.or(Some(nurvoice_sync::now_ms()));
                        }
                    });
                    remaining = None;
                    if let Some(elapsed) = elapsed {
                        if let Pick::Slot(i) = pl.pick {
                            // A cached idle report may predate this wait.
                            self.seen(i).checked = None;
                        }
                        remaining = Some(limit.saturating_sub(elapsed));
                        if elapsed < limit {
                            continue;
                        }
                        if let Some(outcome) = self.replace_waiting(job, id, pl, upload, attempts, elapsed).await {
                            return outcome;
                        }
                        remaining = Some(limit);
                    }
                }
            }
        }
    }

    /// Recheck the source after probing candidates. During a transfer keep
    /// a long poll open as well: a finished source beats even an accepted
    /// replacement, up to and including the reply to DELETE.
    async fn source_job(&self, pl: &Placement, id: JobId, job: &RJob, wait: u32) -> Option<Job> {
        let req = Request::get(job_result_path(&id, wait)).body(empty_body()).ok()?;
        self.worker_job(pl, id, job.fallback.as_ref(), &job.sender, req, Duration::from_secs(u64::from(wait) + 5)).await
    }

    async fn worker_job(
        &self, pl: &Placement, id: JobId, fallback: Option<&Fallback>, sender: &Sender,
        req: Request<ReqBody>, timeout: Duration,
    ) -> Option<Job> {
        tokio::time::timeout(timeout, async {
            let resp = self.send(pl.pick, pl.route.as_ref(), fallback, sender, req, None).await.ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let answer: Job = serde_json::from_slice(&read_all(resp.into_body()).await.ok()?).ok()?;
            (answer.id == id && self.still_permitted(pl)).then_some(answer)
        }).await.ok().flatten()
    }

    fn finished_source(job: &RJob, source: Job) -> Option<Follow> {
        if source.state != JobState::Done {
            return None;
        }
        if !job.sender.foreign {
            job.update(|j| j.timeline.merge(&source.timeline));
        }
        source.result.map(Follow::Done)
    }

    async fn replace_waiting(
        &self,
        job: &RJob,
        id: JobId,
        pl: &Placement,
        upload: &Arc<Upload>,
        attempts: &mut Attempts,
        elapsed: Duration,
    ) -> Option<Follow> {
        let replacing = Some((pl, elapsed));
        if attempts.left.contains(&pl.pick)
            || (!(0..self.slots.len()).any(|i| attempts.allows(Pick::Slot(i), replacing))
                && (job.fallback.is_none() || !attempts.allows(Pick::Fallback, replacing)))
        {
            return None;
        }
        let monitor = async {
            while let Some(source) = self.source_job(pl, id, job, MAX_WAIT_SECS).await {
                if source.state.is_final() {
                    return Self::finished_source(job, source);
                }
            }
            None
        };
        let mut pending = None;
        let transfer = async {
            while let Some(mut target) = self.target(
                &job.sender, job.fallback.as_ref(), attempts, replacing,
            ).await {
                let name = self.name(target.pick);
                let Some(current) = self.source_job(pl, id, job, 0).await else {
                    log::info!("job {id}: GPU wait {elapsed:?}, {name}: source check failed");
                    return None;
                };
                if current.state.is_final() {
                    return Self::finished_source(job, current);
                }
                let still_waiting = match current.gpu_wait_ms {
                    Some(ms) => Duration::from_millis(ms) >= self.inner.cfg.gpu_wait_max,
                    None => current.gpu_wait_reason.is_some(),
                };
                if !still_waiting {
                    log::info!("job {id}: GPU wait {elapsed:?}, {name}: source wait ended or restarted");
                    return None;
                }
                if job.cancel.is_cancelled() {
                    return Some(Follow::Cancelled);
                }
                pending = Some(target.clone());
                let posted = self.post(&mut target, upload, job.fallback.as_ref(), &job.sender, true).await;
                let why = match posted {
                    Ok(answer) if answer.node.is_some() && answer.node == pl.node => "same worker".into(),
                    Ok(answer) if matches!(answer.state, JobState::Failed | JobState::Cancelled) => {
                        answer.error.map_or_else(|| "cancelled".into(), |e| e.message)
                    }
                    Ok(_) => {
                        let mut source = self.cancel_on(pl, id, job).await;
                        // Running means DELETE signalled the engine but the
                        // cancellation and its final result can still race.
                        if source.as_ref().is_some_and(|j| !j.state.is_final()) {
                            source = self.source_job(pl, id, job, 1).await;
                        }
                        if let Some(source) = source
                            && let Some(done) = Self::finished_source(job, source)
                        {
                            return Some(done);
                        }
                        pending = None;
                        return Some(Follow::Moved(target));
                    }
                    Err(PostErr::Final(e)) => e.message,
                    Err(PostErr::Skip(why) | PostErr::Retry(why)) => why,
                    Err(PostErr::Aborted) => "upload aborted".into(),
                };
                // A refusal (including 413) only excludes this target for this job.
                attempts.failed.insert(target.pick);
                pending = None;
                log::info!("job {id}: GPU wait {elapsed:?}, {name} refused transfer: {why}");
            }
            log::debug!("job {id}: GPU wait {elapsed:?} on {}, no replacement", self.name(pl.pick));
            None
        };
        // Drop the placement future on cancellation. In particular, never
        // resume a pending health probe just to find out whom to cancel.
        let outcome = tokio::select! {
            biased;
            _ = job.cancel.cancelled() => Some(Follow::Cancelled),
            Some(done) = monitor => Some(done),
            moved = transfer => moved,
        };
        if let Some(target) = pending {
            self.cancel_on(&target, id, job).await;
        }
        if matches!(outcome, Some(Follow::Cancelled)) {
            self.cancel_on(pl, id, job).await;
        }
        outcome
    }

    async fn cancel_on(&self, pl: &Placement, id: JobId, job: &RJob) -> Option<Job> {
        self.delete_on(pl, id, job.fallback.as_ref(), &job.sender).await
    }

    async fn delete_on(
        &self, pl: &Placement, id: JobId, fallback: Option<&Fallback>, sender: &Sender,
    ) -> Option<Job> {
        let req = Request::delete(job_path(&id))
            .header(ATTEMPT_HEADER, pl.attempt.to_string())
            .body(empty_body()).expect("static request");
        let answer = self.worker_job(pl, id, fallback, sender, req, Duration::from_secs(5)).await;
        if answer.is_none() {
            log::debug!("cancel of {id} on {} not confirmed", self.name(pl.pick));
        }
        answer
    }

    async fn drive(
        self,
        job: Arc<RJob>,
        first: JoinHandle<(Result<Placement, Fail>, Attempts)>,
    ) {
        let id = job.view().id;
        let (mut res, mut attempts) = match first.await {
            Ok(x) => x,
            Err(e) => {
                log::warn!("job {id}: placing it failed: {e}");
                (Err(Fail::NoNode), Attempts::default())
            }
        };
        let upload = job.upload.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let Some(upload) = upload else {
            // cancelled while the first node got the upload: it runs there
            if let Ok(pl) = &res {
                self.cancel_on(pl, id, &job).await;
            }
            return;
        };
        let mut moves = 0;
        loop {
            if job.sender.device.is_some_and(|device| !self.permitted(device)) {
                job.cancel.cancel();
                job.finish(JobState::Cancelled, None, None);
                if let Ok(pl) = &res { self.cancel_on(pl, id, &job).await; }
                return;
            }
            match res {
                Err(Fail::NoNode) => {
                    job.finish(
                        JobState::Failed,
                        None,
                        Some(
                            ApiError::new(ErrorCode::NoNode, "no node can take the job now")
                                .with_retry(self.inner.cfg.down_for.as_secs() as u32),
                        ),
                    );
                    return;
                }
                Err(Fail::Final(e)) => {
                    job.finish(JobState::Failed, None, Some(e));
                    return;
                }
                Err(Fail::Aborted) => {
                    job.finish(
                        JobState::Failed,
                        None,
                        Some(ApiError::new(ErrorCode::BadRequest, "the upload broke off")),
                    );
                    return;
                }
                Ok(pl) => {
                    log::info!("job {id} on {}", self.name(pl.pick));
                    job.update(|j| {
                        j.node = pl.node;
                        j.gpu_wait_reason = None;
                        j.gpu_wait_ms = None;
                        j.state = JobState::Queued;
                    });
                    match self.follow(&job, id, &pl, &upload, &mut attempts).await {
                        Follow::Moved(next) => {
                            log::info!(
                                "job {id}: GPU wait on {}, moving to {}",
                                self.name(pl.pick), self.name(next.pick)
                            );
                            attempts.left.insert(pl.pick);
                            res = Ok(next);
                            continue;
                        }
                        Follow::Done(r) => {
                            job.finish(JobState::Done, Some(r), None);
                            return;
                        }
                        Follow::Final(e) => {
                            job.finish(JobState::Failed, None, Some(e));
                            return;
                        }
                        Follow::Cancelled => return,
                        Follow::Retry(why) => {
                            log::warn!("job {id}: failing over from {}: {why}", self.name(pl.pick));
                            attempts.failed.insert(pl.pick);
                            if let Pick::Slot(i) = pl.pick {
                                self.mark_down(i);
                            }
                            let (r, j, pl2) = (self.clone(), job.clone(), pl.clone());
                            tokio::spawn(async move { r.cancel_on(&pl2, id, &j).await });
                            moves += 1;
                            if moves > self.slots.len() + 1 {
                                res = Err(Fail::NoNode);
                                continue;
                            }
                        }
                    }
                }
            }
            if job.cancel.is_cancelled() {
                return;
            }
            res = self
                .place(
                    &upload,
                    job.fallback.as_ref(),
                    &job.sender,
                    &mut attempts,
                )
                .await;
        }
    }

    // --- the job table -------------------------------------------------------

    fn find(&self, id: &JobId) -> Option<Arc<RJob>> {
        self.jobs().get(id).cloned()
    }

    fn visible(&self, id: &JobId, caller: &Caller) -> Result<Arc<RJob>, Failure> {
        self.find(id)
            .filter(|j| caller.may_access(&j.owner))
            .ok_or_else(|| Failure::new(ErrorCode::NotFound, "job not found"))
    }

    /// Adds the job, or returns the one that already has this id. A failed
    /// or cancelled job of the same caller is replaced (a retry), unless this
    /// very upload was cancelled while it arrived.
    #[allow(clippy::too_many_arguments)]
    fn register(
        &self,
        id: JobId,
        arriving: &Incoming,
        caller: &Caller,
        req: &TranscriptionRequest,
        upload: &Arc<Upload>,
        fallback: Option<Fallback>,
        sender: Sender,
    ) -> Result<(Arc<RJob>, bool), Failure> {
        // held against `take_to_cancel`: it finds the job or the upload
        let mut jobs = self.jobs();
        if arriving.is_cancelled(&id) {
            return Err(Failure::new(ErrorCode::Cancelled, "the job was cancelled"));
        }
        if let Some(j) = jobs.get(&id)
            && !(j.retired() && j.owner == caller.owner())
        {
            return Ok((j.clone(), false));
        }
        self.prune(&mut jobs);
        let job = Job {
            timeline: Default::default(),
            id,
            state: JobState::Queued,
            class: JobClass::for_request(req.priority, caller.own()),
            position: None,
            progress: None,
            gpu_wait_reason: None,
            gpu_wait_ms: None,
            created_ms: nurvoice_sync::now_ms(),
            started_ms: None,
            finished_ms: None,
            source: req.source.clone().or_else(|| caller.default_source()),
            archive: req.archive,
            recording: req.recording,
            node: None,
            result: None,
            error: None,
            retry_after_s: None,
        };
        let j = Arc::new(RJob {
            owner: caller.owner(),
            retention: caller
                .client()
                .and_then(|c| c.limits.keep_finished)
                .map(|after| (after, Arc::downgrade(&self.inner))),
            job: Mutex::new(job),
            version: watch::channel(0).0,
            cancel: CancelToken::new(),
            upload: Mutex::new(Some(upload.clone())),
            fallback,
            sender,
        });
        jobs.insert(id, j.clone());
        Ok((j, true))
    }

    /// The job `caller` cancels, if it is one already. Uploads of it that are
    /// still arriving will not become one; an upload that begins later will.
    fn take_to_cancel(&self, id: &JobId, caller: &Caller, attempt: Option<&HeaderValue>) -> Option<Arc<RJob>> {
        let jobs = self.jobs();
        let job = jobs.get(id).filter(|j| caller.may_access(&j.owner)).cloned();
        let running = job.as_ref().is_some_and(|j| !j.retired());
        let arriving = self.inner.arriving.lock().unwrap_or_else(|p| p.into_inner());
        for u in arriving.iter().filter(|(owner, _)| caller.may_access(owner)).flat_map(|(_, u)| u) {
            u.cancel(*id, attempt, running);
        }
        job
    }

    fn prune(&self, jobs: &mut HashMap<JobId, Arc<RJob>>) {
        let now = nurvoice_sync::now_ms();
        let mut done: Vec<(u64, JobId)> = jobs
            .iter()
            .filter_map(|(id, j)| j.view().finished_ms.map(|t| (t, *id)))
            .collect();
        done.sort();
        let over = done.len().saturating_sub(self.inner.cfg.keep_finished);
        for (i, (t, id)) in done.into_iter().enumerate() {
            if i < over || now.saturating_sub(t) > self.inner.cfg.keep_finished_ms {
                jobs.remove(&id);
            }
        }
    }

    /// Waits until the job is final or `timeout` passed (`None`: until final).
    async fn wait(&self, j: &RJob, timeout: Option<Duration>) -> Job {
        let mut rx = j.version.subscribe();
        let deadline = timeout.map(|t| tokio::time::Instant::now() + t);
        loop {
            let mut job = j.view();
            if job.state.is_final() {
                return job;
            }
            let changed = rx.changed();
            match deadline {
                Some(d) => {
                    if tokio::time::timeout_at(d, changed).await.is_err() {
                        job = j.view();
                        if !job.state.is_final() {
                            job.retry_after_s = Some(if timeout.is_some_and(|t| !t.is_zero()) {
                                0
                            } else {
                                self.inner.cfg.poll_hint_s
                            });
                        }
                        return job;
                    }
                }
                None => {
                    let _ = changed.await;
                }
            }
        }
    }

    /// Answer to an upload: 202 with the job, or the result once final.
    async fn answer(
        &self,
        j: Arc<RJob>,
        req: &TranscriptionRequest,
        caller: &Caller,
    ) -> Result<axum::response::Response, Failure> {
        if req.r#async {
            let mut job = j.for_caller(caller);
            if !job.state.is_final() {
                job.retry_after_s = Some(self.inner.cfg.poll_hint_s);
            }
            let mut resp = (StatusCode::ACCEPTED, Json(&job)).into_response();
            let h = resp.headers_mut();
            h.insert(
                LOCATION,
                HeaderValue::from_str(&job_path(&job.id)).expect("ascii"),
            );
            if let Some(r) = job.retry_after_s {
                h.insert(RETRY_AFTER, HeaderValue::from(r));
            }
            return Ok(resp);
        }
        let job = self.wait(&j, None).await;
        match (job.state, job.result, job.error) {
            (JobState::Done, Some(r), _) => Ok(nurvoice_node::format::render(
                &r,
                req.response_format,
                &req.timestamp_granularities,
            )),
            (_, _, Some(e)) => Err(Failure(e)),
            (state, _, None) => Err(Failure::new(
                ErrorCode::Internal,
                format!("job ended as {state:?} without a result"),
            )),
        }
    }
}

async fn read_all(body: RespBody) -> Result<Bytes, String> {
    http_body_util::Limited::new(body, ANSWER_LIMIT)
        .collect()
        .await
        .map(|c| c.to_bytes())
        .map_err(|e| e.to_string())
}

fn api_error(status: StatusCode, body: &[u8]) -> ApiError {
    serde_json::from_slice::<ErrorBody>(body)
        .map(|b| b.error)
        .unwrap_or_else(|_| {
            let code = match status.as_u16() {
                401 => ErrorCode::InvalidToken,
                403 => ErrorCode::Forbidden,
                404 => ErrorCode::NotFound,
                409 => ErrorCode::Conflict,
                413 => ErrorCode::PayloadTooLarge,
                415 => ErrorCode::UnsupportedMedia,
                429 => ErrorCode::RateLimited,
                400..=499 => ErrorCode::BadRequest,
                503 => ErrorCode::Busy,
                _ => ErrorCode::Internal,
            };
            ApiError::new(code, format!("node answered {status}"))
        })
}

/// Most time a fallback's name may take to resolve.
const FALLBACK_LOOKUP: Duration = Duration::from_secs(5);

/// True for an address a client's fallback may not lead to: this machine,
/// the networks around the router, or anything not routed on the internet.
/// IPv4 inside IPv6 (mapped, compatible, NAT64, 6to4) counts as the IPv4
/// address.
pub fn internal_address(ip: std::net::IpAddr) -> bool {
    use std::net::{IpAddr, Ipv4Addr};
    let v4 = |a: Ipv4Addr| {
        let o = a.octets();
        a.is_loopback()
            || a.is_private()
            || a.is_link_local()
            || a.is_unspecified()
            || a.is_broadcast()
            || a.is_multicast()
            || a.is_documentation()
            || o[0] == 0
            || o[0] >= 240
            || (o[0] == 100 && (o[1] & 0xc0) == 64) // shared address space (CGNAT)
            || (o[0] == 192 && o[1] == 0 && o[2] == 0)
            || (o[0] == 198 && (o[1] & 0xfe) == 18) // benchmarking
    };
    let special = match ip.to_canonical() {
        IpAddr::V4(a) => v4(a),
        IpAddr::V6(a) => {
            let s = a.segments();
            let embedded = |hi: u16, lo: u16| v4(Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo)));
            // only global unicast (2000::/3) leaves the router; that also
            // shuts out NAT64 (64:ff9b::/32, 64:ff9b:1::/48), IPv4-compatible
            // and every local range
            (s[0] & 0xe000) != 0x2000
                || (s[0] == 0x2001 && s[1] == 0x0000) // Teredo
                || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
                || (s[0] == 0x2001 && (s[1] & 0xfff0) == 0x0010) // ORCHID
                || (s[0] == 0x2001 && (s[1] & 0xfff0) == 0x0020) // ORCHIDv2
                || (s[0] == 0x2001 && s[1] == 0x0002 && s[2] == 0) // benchmarking
                || (s[0] == 0x2002 && embedded(s[1], s[2])) // 6to4
                || (s[0] == 0x3fff && (s[1] & 0xf000) == 0) // documentation (RFC 9637)
        }
    };
    // an address of one of this machine's interfaces can be bound
    special || std::net::UdpSocket::bind((ip.to_canonical(), 0)).is_ok()
}

/// The one address a fallback is reached at: the host's addresses, each
/// checked, unless `internal_ok`. The route then connects to exactly that
/// address, so a second lookup cannot answer differently.
async fn pin_address(route: &mut TcpRoute, internal_ok: bool) -> Result<(), Failure> {
    let refuse = |code, msg: &str| Failure(ApiError::new(code, msg).with_param(FALLBACK_HEADER));
    let addrs: Vec<std::net::SocketAddr> =
        tokio::time::timeout(FALLBACK_LOOKUP, tokio::net::lookup_host((route.host.as_str(), route.port)))
            .await
            .map_err(|_| refuse(ErrorCode::BadRequest, "the fallback's name did not resolve in time"))?
            .map_err(|_| refuse(ErrorCode::BadRequest, "the fallback's name does not resolve"))?
            .collect();
    let Some(first) = addrs.first() else {
        return Err(refuse(ErrorCode::BadRequest, "the fallback's name does not resolve"));
    };
    if !internal_ok {
        if !route.tls {
            return Err(refuse(ErrorCode::Forbidden, "a fallback needs https with a pin"));
        }
        if addrs.iter().any(|a| internal_address(a.ip())) {
            return Err(refuse(
                ErrorCode::Forbidden,
                "a fallback on the router's own machine or networks is not allowed",
            ));
        }
    }
    route.host = first.ip().to_canonical().to_string();
    Ok(())
}

async fn parse_fallback(h: &HeaderMap, internal_ok: bool) -> Result<Option<Fallback>, Failure> {
    let Some(v) = h.get(FALLBACK_HEADER) else {
        return Ok(None);
    };
    let bad = || {
        Failure(
            ApiError::new(
                ErrorCode::BadRequest,
                format!("{FALLBACK_HEADER}: expected <url>[; pin=<sha256 hex>]"),
            )
            .with_param(FALLBACK_HEADER),
        )
    };
    let v = v.to_str().map_err(|_| bad())?;
    let mut parts = v.split(';').map(str::trim);
    let url = parts.next().filter(|u| !u.is_empty()).ok_or_else(bad)?;
    let mut pin = None;
    for p in parts {
        match p.split_once('=') {
            Some(("pin", hex)) => pin = Some(parse_hex32(hex.trim()).ok_or_else(bad)?),
            _ => return Err(bad()),
        }
    }
    let mut route = TcpRoute::parse(url, pin).map_err(|e| {
        Failure(ApiError::new(ErrorCode::BadRequest, e.to_string()).with_param(FALLBACK_HEADER))
    })?;
    pin_address(&mut route, internal_ok).await?;
    let token = h
        .get(FALLBACK_TOKEN_HEADER)
        .and_then(|t| t.to_str().ok())
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    Ok(Some(Fallback {
        route: Route::Tcp(route),
        token,
    }))
}

fn multipart_error(e: MultipartError) -> Failure {
    if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
        Failure::new(ErrorCode::PayloadTooLarge, "upload too large")
    } else {
        bad_request(format!("invalid multipart body: {}", e.body_text()))
    }
}

fn idempotency_key(h: &HeaderMap) -> Result<Option<JobId>, Failure> {
    h.get(IDEMPOTENCY_KEY)
        .map(|k| {
            k.to_str()
                .ok()
                .and_then(|k| JobId::parse(k).ok())
                .ok_or_else(|| {
                    Failure(
                        ApiError::new(
                            ErrorCode::BadRequest,
                            "Idempotency-Key must be a job id (UUID)",
                        )
                        .with_param(IDEMPOTENCY_KEY),
                    )
                })
        })
        .transpose()
}

/// Reads the header only. Missing, cut off or contradicting numbers leave
/// the estimate from the upload's size as it is.
fn wav_seconds(prefix: &[u8], file_bytes: usize) -> Option<f64> {
    let wav = hound::WavReader::new(std::io::Cursor::new(prefix)).ok()?;
    let spec = wav.spec();
    let frames = wav.duration();
    let bytes = u64::from(wav.len()) * u64::from(spec.bits_per_sample.div_ceil(8));
    if frames == 0 || spec.sample_rate == 0 || bytes + wav.into_inner().position() > file_bytes as u64 {
        return None;
    }
    Some(f64::from(frames) / f64::from(spec.sample_rate))
}

/// Reads the client's multipart body: the file goes into `upload` as it
/// arrives, the fields into the returned request (with its final job id).
async fn ingest(
    mp: &mut Multipart,
    upload: Option<&Upload>,
    max: usize,
    header_key: Option<JobId>,
) -> Result<(TranscriptionRequest, Option<f64>), Failure> {
    let mut req = TranscriptionRequest::default();
    let mut file_bytes: Option<usize> = None;
    let mut prefix = Vec::new();
    while let Some(mut field) = mp.next_field().await.map_err(multipart_error)? {
        let name = field.name().unwrap_or_default().to_string();
        if name == form::FILE {
            if file_bytes.is_some() {
                return Err(bad_request("only one file per request").into_param(form::FILE));
            }
            if let Some(up) = upload {
                up.begin_file(form::FILE, field.file_name(), field.content_type());
            }
            let mut n = 0usize;
            while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
                n += chunk.len();
                if n > max {
                    return Err(Failure::new(ErrorCode::PayloadTooLarge, "upload too large"));
                }
                if let Some(up) = upload {
                    const HEADER_LIMIT: usize = 4096;
                    prefix.extend_from_slice(&chunk[..chunk.len().min(HEADER_LIMIT - prefix.len())]);
                    up.push(chunk);
                }
            }
            if let Some(up) = upload {
                up.end_file();
            }
            file_bytes = Some(n);
        } else {
            let value = field.text().await.map_err(multipart_error)?;
            req.set_form_field(&name, &value)?;
        }
    }
    let Some(n) = file_bytes.filter(|&n| n > 0) else {
        return Err(bad_request("file is required").into_param(form::FILE));
    };
    if let Some(k) = header_key {
        if req.job_id.is_some_and(|j| j != k) {
            return Err(bad_request("job_id and Idempotency-Key differ").into_param(form::JOB_ID));
        }
        req.job_id = Some(k);
    }
    req.job_id.get_or_insert_with(JobId::new);
    Ok((req, wav_seconds(&prefix, n)))
}

trait IntoParam {
    fn into_param(self, p: &str) -> Self;
}

impl IntoParam for Failure {
    fn into_param(self, p: &str) -> Self {
        Failure(self.0.with_param(p))
    }
}

/// The fields the node gets after the file: the client's, with the job id,
/// `async`, the source tag and (for a foreign client) the lowest class.
fn forward_fields(req: &TranscriptionRequest, caller: &Caller) -> TranscriptionRequest {
    let mut f = req.clone();
    f.r#async = true;
    f.source = f.source.or_else(|| caller.default_source());
    if !caller.own() {
        f.priority = RequestedPriority::Background;
    }
    f
}

/// Fails the upload when the handler is dropped half-way (the client went
/// away), so no node ever gets a complete body from it.
struct FailOnDrop(Option<Arc<Upload>>);

impl Drop for FailOnDrop {
    fn drop(&mut self) {
        if let Some(up) = self.0.take() {
            up.fail("the client went away");
        }
    }
}

async fn post_transcriptions(
    State(r): State<Router>,
    Who(caller): Who,
    headers: HeaderMap,
    mp: Result<Multipart, MultipartRejection>,
) -> Result<axum::response::Response, Failure> {
    let devices = r.devices.clone();
    nurvoice_node::DeviceBook::while_authorized(devices.as_deref(), &caller,
        post_authorized(r, &caller, headers, mp)).await
}

async fn post_authorized(r: Router, caller: &Caller, headers: HeaderMap,
    mp: Result<Multipart, MultipartRejection>,
) -> Result<axum::response::Response, Failure> {
    let mut mp = mp.map_err(|e| bad_request(e.body_text()))?;
    let max = r.inner.cfg.max_upload_bytes;
    let header_key = idempotency_key(&headers)?;
    let mut sender = Sender::of(caller, &headers);
    // a repeated upload: answer from the job there is, send nothing on;
    // after a failure or a cancel it is a retry and goes out again
    if let Some(j) = header_key
        .and_then(|k| r.find(&k))
        .filter(|j| !(j.retired() && j.owner == caller.owner()))
    {
        if !caller.may_access(&j.owner) {
            return Err(Failure::new(ErrorCode::Conflict, "job id taken"));
        }
        let (req, _) = ingest(&mut mp, None, max, header_key).await?;
        return r.answer(j, &req, caller).await;
    }
    // before anything is awaited: from here on a cancellation finds the upload
    let upload = Upload::new(format!("nurvoice-router-{}", JobId::new()));
    let arriving = r.admit(caller, header_key, &headers, &upload)?;
    let fallback = if r.inner.cfg.allow_fallback && caller.own() {
        let internal_ok = r.inner.cfg.fallback_loopback || matches!(caller, Caller::Local);
        parse_fallback(&headers, internal_ok).await?
    } else {
        None
    };
    let r = r.snapshot();
    let mut guard = FailOnDrop(Some(upload.clone()));
    let first = tokio::spawn({
        let (r, up, fb, sender) = (r.clone(), upload.clone(), fallback.clone(), sender.clone());
        async move {
            let mut attempts = Attempts::default();
            let res = r
                .place(&up, fb.as_ref(), &sender, &mut attempts)
                .await;
            (res, attempts)
        }
    });
    let (mut req, duration) = ingest(&mut mp, Some(&upload), max, header_key).await?;
    if let Some(seconds) = duration {
        sender.audio_s = seconds;
    }
    if sender.device.is_some_and(|id| !r.permitted(id)) {
        return Err(Failure::new(ErrorCode::InvalidToken, "device removed"));
    }
    caller.restrict(&mut req)?;
    let id = req.job_id.expect("ingest sets the job id");
    let (job, new) = r.register(id, &arriving.upload, caller, &req, &upload, fallback, sender)?;
    // from here on the job itself counts
    drop(arriving);
    if !new {
        // same id in the form of a second upload: the first one counts
        first.abort();
        if !caller.may_access(&job.owner) {
            return Err(Failure::new(ErrorCode::Conflict, "job id taken"));
        }
        return r.answer(job, &req, caller).await;
    }
    for (k, v) in forward_fields(&req, caller).to_form_fields() {
        upload.push_field(k, &v);
    }
    upload.finish_job(id);
    guard.0 = None;
    tokio::spawn(r.clone().drive(job.clone(), first));
    r.answer(job, &req, caller).await
}

async fn list_jobs(State(r): State<Router>, Who(caller): Who) -> Json<Vec<Job>> {
    let mut v: Vec<Job> = r
        .jobs()
        .values()
        .filter(|j| caller.may_access(&j.owner))
        .map(|j| j.for_caller(&caller))
        .collect();
    v.sort_by_key(|j| j.created_ms);
    Json(v)
}

#[derive(Deserialize)]
struct WaitQuery {
    wait: Option<u32>,
}

async fn get_job(
    State(r): State<Router>,
    Who(caller): Who,
    Path(id): Path<String>,
    q: Result<Query<WaitQuery>, QueryRejection>,
) -> Result<axum::response::Response, Failure> {
    let id = JobId::parse(&id).map_err(|_| bad_request("invalid job id"))?;
    let wait = q
        .map_err(|_| bad_request("wait must be a number of seconds"))?
        .wait
        .unwrap_or(0)
        .min(MAX_WAIT_SECS);
    let j = r.visible(&id, &caller)?;
    let mut job = nurvoice_node::DeviceBook::while_authorized(r.devices.as_deref(), &caller, async {
        Ok(r.wait(&j, Some(Duration::from_secs(wait.into()))).await)
    }).await?;
    if !caller.own() { job.timeline = Default::default(); job.gpu_wait_reason = None; }
    let retry = job.retry_after_s;
    let mut resp = Json(job).into_response();
    if let Some(s) = retry {
        resp.headers_mut().insert(RETRY_AFTER, HeaderValue::from(s));
    }
    Ok(resp)
}

async fn cancel_job(
    State(r): State<Router>,
    Extension(node): Extension<Node>,
    Who(caller): Who,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Job>, Failure> {
    let id = JobId::parse(&id).map_err(|_| bad_request("invalid job id"))?;
    let Some(j) = r.take_to_cancel(&id, &caller, headers.get(ATTEMPT_HEADER)) else {
        // a job from the bridge runs on the node here, past the router
        return node.cancel_unrouted(&id, &caller).map(Json).map_err(Failure);
    };
    j.cancel.cancel();
    j.finish(JobState::Cancelled, None, None);
    Ok(Json(j.for_caller(&caller)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_waiting_gpu_is_a_last_resort_but_not_a_replacement() {
        let free: Health = serde_json::from_value(serde_json::json!({
            "protocol": 1, "version": "1", "roles": ["compute"]
        })).unwrap();
        let mut busy = free.clone();
        busy.gpu_wait_since_ms = Some(42);
        let current = Placement { attempt: AttemptId::new(), pick: Pick::Slot(0), route: None, node: None, speakers: false };
        assert!(Router::rank(&free, false, None).unwrap() < Router::rank(&busy, false, None).unwrap());
        assert!(Router::rank(&busy, false, Some(&current)).is_none());
        assert!(Router::rank(&free, false, Some(&current)).is_some());
    }

    #[test]
    fn a_meeting_keeps_speaker_separation_ahead_of_gpu_availability() {
        let plain: Health = serde_json::from_value(serde_json::json!({
            "protocol": 1, "version": "1", "roles": ["compute"]
        })).unwrap();
        let mut speakers = plain.clone();
        speakers.gpu_waiting = Some(true);
        speakers.model = Some(nurvoice_proto::api::ModelStatus {
            name: "meeting".into(), loaded: true, backend: None, speakers: true,
        });
        assert!(Router::rank(&speakers, true, None).unwrap() < Router::rank(&plain, true, None).unwrap());
        assert!(Router::rank(&speakers, false, None).unwrap() > Router::rank(&plain, false, None).unwrap());
    }

    #[test]
    fn a_measured_replacement_must_finish_sooner_than_the_time_already_waited() {
        let mut candidate = Candidate {
            id: "local".into(), kind: CandidateKind::Own, reachable: true, path_s: 0.0,
            speeds: vec![NodeSpeed::assumed("cpu", false)],
        };
        let minute = Duration::from_secs(60);
        assert!(Router::worth_moving(&candidate, 600.0, minute));
        candidate.speeds[0] = NodeSpeed {
            rate: 10.0, samples: 1, queued_audio_s: 100.0, cold_load_s: 5.0, fixed_s: 1.0,
            ..NodeSpeed::new("cpu")
        };
        // 44 s compute + 10 s queued + 5 s cold load + 1 s fixed.
        assert!(!Router::worth_moving(&candidate, 440.0, minute));
        assert!(Router::worth_moving(&candidate, 440.0, Duration::from_secs(61)));
    }

    #[test]
    fn wav_estimate_needs_a_complete_header_and_enough_audio() {
        let wav = nurvoice_node::speed::BENCH_WAV;
        assert_eq!(wav_seconds(&wav[..44], wav.len()), Some(nurvoice_node::speed::BENCH_SECONDS));
        assert_eq!(wav_seconds(&wav[..43], wav.len()), None);
        assert_eq!(wav_seconds(&wav[..44], wav.len() - 1), None);
        assert_eq!(wav_seconds(b"OggS", wav.len()), None);
    }

    #[test]
    fn cold_cpu_estimate_for_short_and_long_recordings() {
        let mut h: Health = serde_json::from_value(serde_json::json!({
            "protocol": 1, "version": "1", "roles": ["compute"],
            "model": {"name": "ggml-large-v3-turbo-q8_0", "backend": "cpu", "loaded": false},
            "speeds": [{"model": "ggml-large-v3-turbo-q8_0", "rate": 0.16677181696994195,
                "fixed_s": 58.28829188075565, "cold_load_s": 82.42018111615066, "samples": 2}]
        })).unwrap();
        let short = 15.8345625;
        let long = 60.045;
        let cpu = Router::candidate(Pick::Slot(1), &h, 0, short);
        let estimate = |audio| placement::expected_finish(&cpu, audio, None).unwrap();
        assert!((estimate(short) - 182.486).abs() < 10.0);
        assert!((estimate(long) / 354.526 - 1.0).abs() < 0.25);
        for ms in [60_176, 115_236, 170_295] {
            assert!(!Router::worth_moving(&cpu, short, Duration::from_millis(ms)));
        }
        let waited = Duration::from_millis(225_360);
        assert!(Router::worth_moving(&cpu, short, waited));
        assert!(!Router::worth_moving(&cpu, long, waited));
        h.speeds[0].queued_audio_s = 15.0;
        let queued = Router::candidate(Pick::Slot(1), &h, 0, short);
        assert!(!Router::worth_moving(&queued, short, waited));
        h.speeds[0].queued_audio_s = 0.0;
        h.speeds[0].samples = placement::MIN_SAMPLES;
        let established = Router::candidate(Pick::Slot(1), &h, 0, short);
        assert!(!Router::worth_moving(&established, short, waited));
        h.speeds[0].samples = 2;
        h.model.as_mut().unwrap().backend = Some("cuda".into());
        let gpu = Router::candidate(Pick::Slot(1), &h, 0, short);
        assert!(!Router::worth_moving(&gpu, short, waited));
    }

    #[test]
    fn internal_addresses_in_every_spelling() {
        for a in [
            "127.0.0.1",
            "127.1.2.3",
            "0.0.0.0",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.254",
            "169.254.169.254",
            "100.64.0.1",
            "255.255.255.255",
            "224.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "::127.0.0.1",
            "64:ff9b::7f00:1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b:1::a00:1",
            "64:ff9b:0:1::8.8.8.8",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
            "2001:db8::1",
            "2002:7f00:1::",
            "2002:c0a8:101::1",
        ] {
            let ip: std::net::IpAddr = a.parse().unwrap();
            assert!(internal_address(ip), "{a} counts as public");
        }
        // the home router range, written so the private-content check skips it
        let home = std::net::Ipv4Addr::new(192, 168, 1, 1);
        assert!(internal_address(home.into()));
        assert!(internal_address(home.to_ipv6_mapped().into()));
        for a in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111", "::ffff:1.1.1.1", "2002:101:101::1"] {
            let ip: std::net::IpAddr = a.parse().unwrap();
            assert!(!internal_address(ip), "{a} counts as internal");
        }
    }

    fn route(url: &str) -> TcpRoute {
        TcpRoute::parse(url, Some([7; 32])).unwrap()
    }

    #[tokio::test]
    async fn a_name_is_checked_by_what_it_resolves_to() {
        // "localhost" is no literal: the check has to resolve it
        let mut r = route("https://localhost:4443");
        let e = pin_address(&mut r, false).await.unwrap_err();
        assert_eq!(e.0.code, ErrorCode::Forbidden);
        // a local caller may; the route then holds the address, not the name
        let mut r = route("https://localhost:4443");
        pin_address(&mut r, true).await.unwrap();
        let ip: std::net::IpAddr = r.host.parse().expect("an address");
        assert!(ip.is_loopback());
        assert_eq!(r.port, 4443);
    }

    #[tokio::test]
    async fn a_public_address_stays_as_it_is() {
        let mut r = route("https://[2606:4700:4700::1111]:4443");
        pin_address(&mut r, false).await.unwrap();
        assert_eq!(r.host, "2606:4700:4700::1111");
        let mut r = route("https://[::ffff:1.1.1.1]:4443");
        pin_address(&mut r, false).await.unwrap();
        assert_eq!(r.host, "1.1.1.1", "connects to the canonical address");
        let mut r = route("https://[::ffff:127.0.0.1]:4443");
        assert!(pin_address(&mut r, false).await.is_err());
    }

    #[tokio::test]
    async fn fallbacks_are_off_by_default_and_parse_to_an_address() {
        assert!(!RouterConfig::default().allow_fallback);
        let mut h = HeaderMap::new();
        h.insert(FALLBACK_HEADER, HeaderValue::from_static("https://1.1.1.1:4443; pin=0707070707070707070707070707070707070707070707070707070707070707"));
        let fb = parse_fallback(&h, false).await.unwrap().unwrap();
        assert_eq!(fb.route.to_string(), "https://1.1.1.1:4443");
    }
}
