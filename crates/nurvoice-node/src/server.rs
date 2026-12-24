//! The node: routes, handlers and the serve loops for TCP, TLS, the Unix
//! socket and any other byte stream (an iroh stream, from nurvoice-net).

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::multipart::MultipartRejection;
use axum::extract::rejection::QueryRejection;
use axum::extract::{DefaultBodyLimit, FromRequestParts, Multipart, Path, Query, State};
use axum::http::header::{CONTENT_LENGTH, LOCATION};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use bytes::BytesMut;
use hyper::body::Incoming;
use hyper_util::rt::{TokioIo, TokioTimer};
use nurvoice_proto::PROTOCOL_VERSION;
use nurvoice_proto::api::{
    ApiError, AttemptId, ErrorCode, Health, Job, JobId, JobState, Roles, TranscriptionRequest,
    TranscriptionVerbose, form,
};
use nurvoice_proto::endpoints::{
    ATTEMPT_HEADER, BLOBS_PREFIX, DEVICES, HEALTH, IDEMPOTENCY_KEY, JOBS, JOBS_PREFIX, MAX_WAIT_SECS, PAIR_INTRODUCE, RETRY_AFTER, SYNC,
    TRANSCRIPTIONS, PUSH, job_path,
};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;
use tower::ServiceExt;

use crate::auth::{
    Caller, Credential, LocalAccess, Peer, RequestLine, StaticTokens, TokenStore, authenticate_request,
    authenticate_with, credential,
};
use crate::cloud::Cloud;
use crate::backend::{ArchiveHook, Audio, BoxFuture, CancelToken, TranscribeJob, Transcriber};
use crate::config::{FixedIdentity, Identity, NodeConfig};
use crate::error::{Failure, bad_request};
use crate::notify::Notifier;
use crate::queue::{Queue, Submission};
use crate::replica::{BlobStore, SyncStore};
use crate::{format, replica};

pub(crate) struct Shared {
    pub(crate) cfg: NodeConfig,
    pub(crate) tokens: Arc<dyn TokenStore>,
    pub(crate) queue: Arc<Queue>,
    pub(crate) sync: Option<Arc<dyn SyncStore>>,
    pub(crate) blobs: Option<Arc<dyn BlobStore>>,
    pub(crate) devices: Option<Arc<crate::devices::DeviceBook>>,
    pub(crate) push: Option<Arc<crate::push::PushBook>>,
    pub(crate) has_engine: bool,
    pub(crate) identity: Arc<dyn Identity>,
    /// The cloud entrance; without it a grant is refused.
    pub(crate) cloud: Option<Arc<Cloud>>,
    /// Uploads in flight per foreign or limited client.
    uploads: Mutex<HashMap<String, usize>>,
}

/// One upload of a foreign or limited client in flight; dropping it frees
/// the place.
struct UploadPlace {
    shared: Arc<Shared>,
    client: String,
}

impl Drop for UploadPlace {
    fn drop(&mut self) {
        let mut m = self.shared.uploads.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(n) = m.get_mut(&self.client) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.client);
            }
        }
    }
}

/// What [`Node::client_forgetter`] hands out: called with a client's name
/// and whether its pairing was removed (not only replaced).
pub type ClientForgetter = Arc<dyn Fn(&str, bool) + Send + Sync>;

/// The authenticated caller; rejects with `401 invalid_token`.
pub(crate) struct Auth(pub Caller);

impl Shared {
    /// Largest upload body `caller` may send, and the limit of its own
    /// token entry when that is what holds it.
    fn upload_limit(&self, caller: &Caller) -> (usize, Option<usize>) {
        let node = if caller.own() {
            self.cfg.max_upload_bytes
        } else {
            self.cfg.max_upload_bytes.min(self.cfg.max_foreign_upload_bytes)
        };
        match caller.client().and_then(|c| c.limits.max_upload_bytes) {
            Some(own) if own < node => (own, Some(own)),
            _ => (node, None),
        }
    }

    /// A place for one more upload of `caller`; the user's own devices
    /// without a limit of their own and the local user need none.
    fn upload_place(self: &Arc<Self>, caller: &Caller) -> Result<Option<UploadPlace>, Failure> {
        let Some(c) = caller.client() else {
            return Ok(None);
        };
        let at_once = match (c.own, c.limits.max_active_jobs) {
            (true, None) => return Ok(None),
            (true, Some(n)) => n,
            (false, None) => self.cfg.foreign_uploads_at_once,
            (false, Some(n)) => n.min(self.cfg.foreign_uploads_at_once),
        };
        let key = c.quota_key();
        let mut m = self.uploads.lock().unwrap_or_else(|p| p.into_inner());
        let n = m.entry(key.clone()).or_insert(0);
        if *n >= at_once.max(1) {
            return Err(Failure(
                ApiError::new(ErrorCode::Busy, "too many uploads of this client at once")
                    .with_retry(self.cfg.poll_hint_s.max(1)),
            ));
        }
        *n += 1;
        Ok(Some(UploadPlace {
            shared: Arc::clone(self),
            client: key,
        }))
    }

    /// Whether `caller` would still get in: a client's token is looked up
    /// again. For an answer that was held back (a long poll), since the
    /// pairing may have been removed meanwhile.
    pub(crate) fn still_paired(&self, caller: &Caller, headers: &HeaderMap) -> Result<(), Failure> {
        let Caller::Client(c) = caller else {
            return Ok(());
        };
        if c.cloud.is_some() {
            // a grant has no pairing to lose; this node's blocklist may
            // have changed (it is fixed while running, so this is cheap)
            return match (credential(headers).map_err(Failure)?, &self.cloud) {
                (Some(Credential::Grant(t)), Some(cloud)) => cloud
                    .check(t, crate::cloud::now_s())
                    .map(|_| ())
                    .map_err(Failure),
                _ => Err(Failure::new(ErrorCode::InvalidToken, "unknown token")),
            };
        }
        let now = match crate::auth::bearer(headers).map_err(Failure)? {
            Some(t) => self
                .tokens
                .lookup(t)
                .map_err(|e| Failure(crate::auth::store_failed(&e)))?,
            None => None,
        };
        match now {
            Some(n) if n.id == c.id && n.own == c.own => Ok(()),
            _ => Err(Failure::new(ErrorCode::InvalidToken, "unknown token")),
        }
    }

    /// Forgets what the node keeps under the name of a paired client: its
    /// jobs, and with `push` its push targets and the audio it used today.
    /// A pairing that is replaced keeps both: it is mostly the same phone
    /// pairing again, which announces its target only when that changes.
    pub(crate) fn forget_client(&self, client: &str, push: bool) {
        if push {
            if let Some(book) = &self.push
                && let Err(e) = book.set(client, Vec::new())
            {
                log::warn!("push targets of {client:?}: {e}");
            }
            self.queue.usage().forget(client);
        }
        self.queue.forget_owner(client);
    }

    fn local_access(&self) -> LocalAccess {
        LocalAccess {
            socket: self.cfg.local_without_token,
            loopback_tcp: self.cfg.loopback_without_token,
        }
    }

    fn health(&self) -> Health {
        let s = self;
        let stats = s.queue.stats();
        let backend = s.queue.status();
        let backend_model = backend.model.clone();
        let mut roles = s.cfg.roles;
        if !s.has_engine {
            roles = Roles(roles.0 & !Roles::COMPUTE.0);
        }
        Health {
            protocol: PROTOCOL_VERSION,
            version: s.cfg.version.clone(),
            roles,
            external_processor: s.cfg.external_processor.then_some(true),
            no_external: Some(true),
            device: Some(s.identity.device()),
            own: None,
            former_devices: s.identity.former(),
            name: Some(s.cfg.name.clone()),
            model: backend.model,
            vram: backend.vram,
            queue_len: stats.queued,
            running: stats.running,
            gpu_wait_since_ms: stats.gpu_wait_since_ms,
            gpu_waiting: None,
            dictation_active: stats.dictation_active,
            hosts: Vec::new(),
            speeds: if s.has_engine {
                s.queue.speeds().report(backend_model.as_ref(), stats.queued_audio_s)
            } else {
                Vec::new()
            },
        }
    }
}

impl FromRequestParts<Arc<Shared>> for Auth {
    type Rejection = Failure;

    async fn from_request_parts(parts: &mut Parts, s: &Arc<Shared>) -> Result<Self, Failure> {
        let caller = authenticate_request(
            &*s.tokens,
            s.cloud.as_deref(),
            s.local_access(),
            parts.extensions.get::<Peer>(),
            &RequestLine {
                method: parts.method.as_str(),
                target: parts
                    .uri
                    .path_and_query()
                    .map_or_else(|| parts.uri.path(), |p| p.as_str()),
            },
            &parts.headers,
        )
        .map_err(Failure)?;
        Ok(Auth(caller))
    }
}

/// Stand-in engine of a node without the compute role.
struct NoEngine;

impl Transcriber for NoEngine {
    fn transcribe<'a>(
        &'a self,
        _job: &'a TranscribeJob,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Box::pin(async {
            Err(ApiError::new(
                ErrorCode::ModelUnavailable,
                "this node does not transcribe",
            ))
        })
    }
}

/// Assembles a [`Node`].
pub struct NodeBuilder {
    cfg: NodeConfig,
    tokens: Option<Arc<dyn TokenStore>>,
    transcriber: Option<Arc<dyn Transcriber>>,
    archive: Option<Arc<dyn ArchiveHook>>,
    sync: Option<Arc<dyn SyncStore>>,
    blobs: Option<Arc<dyn BlobStore>>,
    devices: Option<Arc<crate::devices::DeviceBook>>,
    notifier: Option<Notifier>,
    push: Option<Arc<crate::push::PushBook>>,
    usage: Option<Arc<crate::usage::AudioUsage>>,
    runtime: Option<tokio::runtime::Handle>,
    identity: Option<Arc<dyn Identity>>,
    cloud: Option<Arc<Cloud>>,
    speeds: Option<Arc<crate::speed::SpeedBook>>,
    benchmark: bool,
    away: Arc<crate::queue::JobsAway>,
}

impl NodeBuilder {
    /// Token lookup; without one only local callers get in.
    pub fn tokens(mut self, t: Arc<dyn TokenStore>) -> Self {
        self.tokens = Some(t);
        self
    }
    /// The speech engine; without one uploads fail with `model_unavailable`.
    pub fn transcriber(mut self, t: Arc<dyn Transcriber>) -> Self {
        self.transcriber = Some(t);
        self
    }
    pub fn archive(mut self, a: Arc<dyn ArchiveHook>) -> Self {
        self.archive = Some(a);
        self
    }
    /// Serves `/v1/sync`; without it the path answers 404.
    pub fn sync(mut self, s: Arc<dyn SyncStore>) -> Self {
        self.sync = Some(s);
        self
    }
    /// Serves `/v1/blobs/{hash}`; without it the path answers 404.
    pub fn blobs(mut self, b: Arc<dyn BlobStore>) -> Self {
        self.blobs = Some(b);
        self
    }
    /// Serves `/v1/devices` and `/v1/pair/introduce`; without it both
    /// answer 404 (a compute-only node, or one before the device list).
    pub fn devices(mut self, d: Arc<crate::devices::DeviceBook>) -> Self {
        self.devices = Some(d);
        self
    }
    pub fn notifier(mut self, n: Notifier) -> Self {
        self.notifier = Some(n);
        self
    }
    /// Where the node reads its device id while it runs; default: a fixed
    /// [`NodeConfig::device`].
    pub fn identity(mut self, i: Arc<dyn Identity>) -> Self {
        self.identity = Some(i);
        self
    }
    /// Serves `PUT /v1/push` and gives each client's jobs its registered
    /// targets; without it the path answers 404.
    pub fn push_book(mut self, b: Arc<crate::push::PushBook>) -> Self {
        self.push = Some(b);
        self
    }
    /// Where the audio of clients with a daily limit is counted
    /// ([`crate::ClientLimits::max_audio_secs_per_day`]); default: in
    /// memory, so a restart starts every client's day anew.
    pub fn usage(mut self, u: Arc<crate::usage::AudioUsage>) -> Self {
        self.usage = Some(u);
        self
    }
    /// Takes cloud grants (`Authorization: Grant`, see [`crate::cloud`]);
    /// without it a grant is refused. Only for a node that is a worker and
    /// nothing else: a cloud client is a foreign client whose limits hold
    /// in this node's own queue.
    pub fn cloud(mut self, c: Arc<Cloud>) -> Self {
        self.cloud = Some(c);
        self
    }
    /// Where the measured speed per model is kept (`/health` reports it);
    /// default: in memory, so a restart measures anew.
    pub fn speeds(mut self, s: Arc<crate::speed::SpeedBook>) -> Self {
        self.speeds = Some(s);
        self
    }
    /// Rates a model that has no measured rate on a built-in clip, once,
    /// when it is warm and the queue idle (after a job ended). Default off.
    pub fn benchmark(mut self, on: bool) -> Self {
        self.benchmark = on;
        self
    }
    /// The own jobs that wait at other nodes; the node does not take them back.
    pub fn jobs_away(mut self, jobs: Arc<crate::queue::JobsAway>) -> Self {
        self.away = jobs;
        self
    }
    /// The runtime jobs run on; default: the one `build` is called in.
    pub fn runtime(mut self, h: tokio::runtime::Handle) -> Self {
        self.runtime = Some(h);
        self
    }

    /// # Panics
    /// Outside a Tokio runtime when no [`NodeBuilder::runtime`] was given.
    pub fn build(self) -> Node {
        let rt = self.runtime.unwrap_or_else(tokio::runtime::Handle::current);
        let has_engine = self.transcriber.is_some();
        let transcriber = self.transcriber.unwrap_or_else(|| Arc::new(NoEngine));
        let identity = self
            .identity
            .unwrap_or_else(|| Arc::new(FixedIdentity(self.cfg.device)));
        let notifier = self
            .notifier
            .map(|n| Arc::new(n.with_identity(identity.clone()).with_book(self.push.clone())));
        let speeds = self.speeds.unwrap_or_default();
        if let Some((model, gpu)) = transcriber.speed_backend() {
            speeds.select_backend(model, gpu);
        }
        let queue = Arc::new(Queue::new(
            &self.cfg,
            identity.clone(),
            transcriber,
            self.archive.clone(),
            notifier,
            self.usage.unwrap_or_default(),
            self.cloud.clone(),
            speeds,
            self.benchmark,
            rt,
            self.away,
        ));
        if let Some(archive) = self.archive {
            let weak = Arc::downgrade(&queue);
            archive.on_purge(Arc::new(move |uid| {
                if let Some(queue) = weak.upgrade() { queue.forget_recording(uid); }
            }));
        }
        let shared = Arc::new(Shared {
            identity,
            tokens: self.tokens.unwrap_or_else(|| Arc::new(StaticTokens::new())),
            cfg: self.cfg,
            queue,
            sync: self.sync,
            blobs: self.blobs,
            devices: self.devices,
            push: self.push,
            has_engine,
            cloud: self.cloud,
            uploads: Mutex::default(),
        });
        Node {
            router: router(Arc::clone(&shared)),
            shared,
        }
    }
}

/// A running node API. Cheap to clone.
#[derive(Clone)]
pub struct Node {
    shared: Arc<Shared>,
    router: Router,
}

impl std::fmt::Debug for Node {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Node")
            .field("device", &self.shared.identity.device())
            .finish_non_exhaustive()
    }
}

impl Node {
    pub fn builder(cfg: NodeConfig) -> NodeBuilder {
        NodeBuilder {
            cfg,
            tokens: None,
            transcriber: None,
            archive: None,
            sync: None,
            blobs: None,
            devices: None,
            notifier: None,
            push: None,
            usage: None,
            runtime: None,
            identity: None,
            cloud: None,
            speeds: None,
            benchmark: false,
            away: Arc::default(),
        }
    }

    pub fn config(&self) -> &NodeConfig {
        &self.shared.cfg
    }

    /// The axum router. Requests need a [`Peer`] extension to count as
    /// local; the serve functions add it.
    pub fn router(&self) -> Router {
        self.router.clone()
    }

    /// Queues a job from inside the process (e.g. a dictation with
    /// [`Submission::dictation`]). Returns the job and whether it is new.
    pub fn submit(&self, sub: Submission) -> Result<(Job, bool), ApiError> {
        self.shared.queue.submit(sub, None)
    }

    /// Waits until the job is final (as the local user).
    pub async fn wait(&self, id: &JobId) -> Result<Job, ApiError> {
        self.wait_for(id, &Caller::Local).await
    }

    pub(crate) async fn wait_for(&self, id: &JobId, caller: &Caller) -> Result<Job, ApiError> {
        self.shared.queue.wait(id, caller, None).await
    }

    /// Forgets the push targets and the jobs kept under the name of a
    /// paired client. Call it when a pairing is removed or replaced: jobs
    /// and targets belong to the name, and the next client paired under it
    /// must not find its predecessor's.
    pub fn forget_client(&self, client: &str) {
        self.shared.forget_client(client, true);
    }

    /// [`Node::forget_client`] as a callback that does not keep the node
    /// alive (for a token store, which the node itself holds).
    /// The flag says whether the pairing was removed (push targets go as
    /// well) or replaced by a new one of the same name (only the jobs go).
    pub fn client_forgetter(&self) -> ClientForgetter {
        let weak = Arc::downgrade(&self.shared);
        Arc::new(move |client: &str, removed: bool| {
            if let Some(s) = weak.upgrade() {
                s.forget_client(client, removed);
            }
        })
    }

    /// The cloud entrance, when the node has one.
    pub fn cloud_entrance(&self) -> Option<&Arc<Cloud>> {
        self.shared.cloud.as_ref()
    }

    /// The token store the node's requests are checked against.
    pub fn tokens(&self) -> &Arc<dyn TokenStore> {
        &self.shared.tokens
    }

    pub fn job(&self, id: &JobId) -> Result<Job, ApiError> {
        self.shared.queue.get(id, &Caller::Local)
    }

    pub fn cancel(&self, id: &JobId) -> Result<Job, ApiError> {
        self.shared.queue.cancel(id, &Caller::Local, None)
    }

    /// The same for a `caller` whose job a router in front does not know: it
    /// came through the bridge, or is still to come from there.
    pub fn cancel_unrouted(&self, id: &JobId, caller: &Caller) -> Result<Job, ApiError> {
        if !self.shared.has_engine {
            return Err(crate::error::not_found("job").0);
        }
        self.shared.queue.cancel_unrouted(id, caller)
    }

    /// Takes a job out as if it had never been queued.
    pub(crate) fn drop_job(&self, id: &JobId) {
        self.shared.queue.forget_job(id);
    }

    /// The daemon records or transcribes a hotkey dictation outside the
    /// queue: no job starts meanwhile, and jobs of the preemptible classes
    /// yield. Report `false` when it is done.
    pub fn set_dictation_active(&self, active: bool) {
        self.shared.queue.set_dictation_active(active);
    }

    /// The engine has its model in memory (a load that no job of this node
    /// caused, such as the daemon's own dictation or a download that was
    /// loaded): the speed benchmark runs now when the node has no rate for
    /// that model yet and the queue is empty, instead of after the next job.
    pub fn model_ready(&self) {
        self.shared.queue.model_ready();
    }

    /// For hosts which select the actual child outside the transcriber.
    pub fn select_speed_backend(&self, model: &str, gpu: bool) {
        self.shared.queue.speeds().select_backend(model, gpu);
    }

    /// The full health report (what an authorized caller gets).
    pub fn health(&self) -> Health {
        self.shared.health()
    }

    /// Serves HTTP/1.1 on one connection of any transport: an accepted TLS
    /// stream, a Unix socket, or one bidirectional iroh stream joined with
    /// `tokio::io::join`.
    pub async fn serve_connection<I>(&self, io: I, peer: Peer) -> Result<(), hyper::Error>
    where
        I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (_tx, rx) = watch::channel(false);
        serve_io(self.router.clone(), io, peer, rx).await
    }

    /// Accepts from `listener` until `shutdown` resolves; then open
    /// connections finish their current request and close.
    pub async fn serve<L: StreamListener>(
        &self,
        mut listener: L,
        shutdown: impl Future<Output = ()> + Send,
    ) -> std::io::Result<()> {
        let (stop_tx, stop_rx) = watch::channel(false);
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                accepted = listener.accept() => {
                    let (io, peer) = match accepted {
                        Ok(a) => a,
                        Err(e) => {
                            accept_failed(&e).await;
                            continue;
                        }
                    };
                    let router = self.router.clone();
                    let rx = stop_rx.clone();
                    tokio::spawn(async move {
                        if let Err(e) = serve_io(router, io, peer, rx).await {
                            log::debug!("connection from {:?}: {e}", peer.addr);
                        }
                    });
                }
            }
        }
        let _ = stop_tx.send(true);
        Ok(())
    }

    /// HTTPS on `listener`. The handshake runs per connection, so a slow
    /// client does not hold up others.
    #[cfg(feature = "tls")]
    pub async fn serve_tls(
        &self,
        listener: tokio::net::TcpListener,
        tls: Arc<rustls::ServerConfig>,
        shutdown: impl Future<Output = ()> + Send,
    ) -> std::io::Result<()> {
        let acceptor = tokio_rustls::TlsAcceptor::from(tls);
        let (stop_tx, stop_rx) = watch::channel(false);
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                accepted = listener.accept() => {
                    let (tcp, addr) = match accepted {
                        Ok(a) => a,
                        Err(e) => {
                            accept_failed(&e).await;
                            continue;
                        }
                    };
                    let acceptor = acceptor.clone();
                    let router = self.router.clone();
                    let rx = stop_rx.clone();
                    tokio::spawn(async move {
                        let hs = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await;
                        match hs {
                            Ok(Ok(stream)) => {
                                // TLS is the network listener: never local, even
                                // through a proxy or port forward on this host
                                let peer = Peer { local: false, addr: Some(addr), key: None };
                                if let Err(e) = serve_io(router, stream, peer, rx).await {
                                    log::debug!("connection from {addr}: {e}");
                                }
                            }
                            Ok(Err(e)) => log::debug!("TLS handshake with {addr}: {e}"),
                            Err(_) => log::debug!("TLS handshake with {addr} timed out"),
                        }
                    });
                }
            }
        }
        let _ = stop_tx.send(true);
        Ok(())
    }
}

#[cfg(feature = "tls")]
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// After an accept error: one peer's trouble is skipped at once; anything
/// else (out of file descriptors, say) pauses the loop instead of ending it
/// or letting it spin.
async fn accept_failed(e: &std::io::Error) {
    use std::io::ErrorKind::*;
    if matches!(
        e.kind(),
        ConnectionAborted | ConnectionReset | ConnectionRefused | Interrupted | WouldBlock
    ) {
        log::debug!("accept: {e}");
    } else {
        log::warn!("accept failed, pausing: {e}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// A source of connections for [`Node::serve`].
pub trait StreamListener: Send + 'static {
    type Io: AsyncRead + AsyncWrite + Unpin + Send + 'static;
    fn accept(&mut self) -> impl Future<Output = std::io::Result<(Self::Io, Peer)>> + Send;
}

/// Plain HTTP; a connection is local exactly when it comes from loopback,
/// and even then needs a token unless
/// [`NodeConfig::loopback_without_token`] is set. Bind it to 127.0.0.1; on
/// the network use [`Node::serve_tls`].
impl StreamListener for tokio::net::TcpListener {
    type Io = tokio::net::TcpStream;
    async fn accept(&mut self) -> std::io::Result<(Self::Io, Peer)> {
        let (s, addr) = tokio::net::TcpListener::accept(self).await?;
        Ok((s, Peer::tcp(addr)))
    }
}

/// The Unix socket is local by definition (its file mode decides who may
/// connect).
#[cfg(unix)]
impl StreamListener for tokio::net::UnixListener {
    type Io = tokio::net::UnixStream;
    async fn accept(&mut self) -> std::io::Result<(Self::Io, Peer)> {
        let (s, _) = tokio::net::UnixListener::accept(self).await?;
        Ok((s, Peer::local()))
    }
}

async fn serve_io<I>(
    router: Router,
    io: I,
    peer: Peer,
    mut stop: watch::Receiver<bool>,
) -> Result<(), hyper::Error>
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let svc = hyper::service::service_fn(move |mut req: hyper::Request<Incoming>| {
        req.extensions_mut().insert(peer);
        let router = router.clone();
        async move { router.oneshot(req.map(Body::new)).await }
    });
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(30));
    let conn = builder.serve_connection(TokioIo::new(io), svc);
    tokio::pin!(conn);
    tokio::select! {
        r = conn.as_mut() => r,
        _ = async { let _ = stop.wait_for(|s| *s).await; } => {
            conn.as_mut().graceful_shutdown();
            conn.await
        }
    }
}

fn router(shared: Arc<Shared>) -> Router {
    let upload_limit = DefaultBodyLimit::max(shared.cfg.max_upload_bytes);
    let sync_limit = DefaultBodyLimit::max(shared.cfg.max_sync_bytes);
    // a full device list, each entry with rules and confirmations
    let list_limit = DefaultBodyLimit::max(1 << 20);
    Router::new()
        .route(HEALTH, get(health))
        .route(TRANSCRIPTIONS, post(transcriptions).layer(upload_limit))
        .route(JOBS, get(list_jobs))
        .route(
            &format!("{JOBS_PREFIX}{{id}}"),
            get(get_job).delete(cancel_job),
        )
        .route(&format!("{JOBS_PREFIX}{{id}}/result"), get(get_job))
        .route(SYNC, post(replica::post_sync).layer(sync_limit))
        .route(
            &format!("{BLOBS_PREFIX}{{hash}}"),
            get(replica::get_blob)
                .head(replica::head_blob)
                .put(replica::put_blob),
        )
        .route(DEVICES, post(crate::devices::post_devices).layer(list_limit))
        .route(PAIR_INTRODUCE, post(crate::devices::post_introduce).layer(DefaultBodyLimit::max(4096)))
        .route(
            PUSH,
            put(crate::push::put_push).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .fallback(|| async { crate::error::not_found("path") })
        .method_not_allowed_fallback(|| async {
            let mut f = Failure::new(ErrorCode::BadRequest, "method not allowed");
            f.0.param = Some("method".into());
            (StatusCode::METHOD_NOT_ALLOWED, Json(f.0.into_body()))
        })
        .with_state(shared)
}

async fn health(State(s): State<Arc<Shared>>, parts: Parts) -> Result<Json<Health>, Failure> {
    let (full, own) = match authenticate_with(
        &*s.tokens,
        s.local_access(),
        parts.extensions.get::<Peer>(),
        &parts.headers,
    ) {
        Ok(caller) => (true, caller.client().map(|c| c.own)),
        // the public answer would read as "token not accepted"
        Err(e) if e.code == ErrorCode::Busy => return Err(Failure(e)),
        Err(_) => (false, None),
    };
    let h = Health { own, ..s.health() };
    Ok(Json(if own == Some(false) {
        h.for_shared_client()
    } else if full {
        h
    } else {
        // no build to look up known flaws for; the protocol number is what
        // a client needs before it has a token
        Health {
            version: String::new(),
            ..h.public()
        }
    }))
}

fn multipart_error(e: axum::extract::multipart::MultipartError) -> Failure {
    if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
        Failure::new(ErrorCode::PayloadTooLarge, "upload too large")
    } else {
        bad_request(format!("invalid multipart body: {}", e.body_text()))
    }
}

fn attempt_id(headers: &HeaderMap) -> Result<Option<AttemptId>, Failure> {
    headers.get(ATTEMPT_HEADER).map(|value| {
        value.to_str().ok().and_then(|v| AttemptId::parse(v).ok())
            .ok_or_else(|| bad_request("NurVoice-Attempt must be a UUID"))
    }).transpose()
}

async fn transcriptions(
    State(s): State<Arc<Shared>>,
    Auth(caller): Auth,
    headers: HeaderMap,
    multipart: Result<Multipart, MultipartRejection>,
) -> Result<Response, Failure> {
    crate::DeviceBook::while_authorized(s.devices.as_deref(), &caller,
        transcribe_authorized(&s, &caller, headers, multipart)).await
}

async fn transcribe_authorized(s: &Arc<Shared>, caller: &Caller, headers: HeaderMap,
    multipart: Result<Multipart, MultipartRejection>,
) -> Result<Response, Failure> {
    // everything that can turn the upload down without its body comes
    // first: the body is up to `max_upload_bytes` of memory
    if !s.has_engine {
        return Err(Failure::new(
            ErrorCode::ModelUnavailable,
            "this node does not transcribe",
        ));
    }
    let attempt = attempt_id(&headers)?;
    let (limit, own_limit) = s.upload_limit(caller);
    let too_large = || Failure(crate::queue::too_large(own_limit));
    let declared = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    if declared.is_some_and(|l| l > limit as u64) {
        return Err(too_large());
    }
    let known = headers
        .get(IDEMPOTENCY_KEY)
        .and_then(|k| k.to_str().ok())
        .and_then(|k| JobId::parse(k).ok());
    s.queue.check_room(caller, known.as_ref())?;
    let _place = s.upload_place(caller)?;
    let mut mp = multipart.map_err(|e| bad_request(e.body_text()))?;
    let mut req = TranscriptionRequest::default();
    let mut audio = None;
    while let Some(mut field) = mp.next_field().await.map_err(multipart_error)? {
        let name = field.name().unwrap_or_default().to_string();
        if name == form::FILE {
            let file_name = field.file_name().map(str::to_string);
            let content_type = field.content_type().map(str::to_string);
            // piece by piece: a body without a length is held to the
            // caller's limit as well
            let mut bytes = BytesMut::new();
            while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
                if bytes.len() + chunk.len() > limit {
                    return Err(too_large());
                }
                bytes.extend_from_slice(&chunk);
            }
            audio = Some(Audio::new(bytes.freeze(), file_name, content_type));
        } else {
            let value = field.text().await.map_err(multipart_error)?;
            req.set_form_field(&name, &value)?;
        }
    }
    let audio = audio.filter(|a| !a.bytes.is_empty()).ok_or_else(|| {
        Failure(ApiError::new(ErrorCode::BadRequest, "file is required").with_param(form::FILE))
    })?;
    if let Some(key) = headers.get(IDEMPOTENCY_KEY) {
        let key = key
            .to_str()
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
            })?;
        if req.job_id.is_some_and(|j| j != key) {
            return Err(Failure(
                ApiError::new(ErrorCode::BadRequest, "job_id and Idempotency-Key differ")
                    .with_param(form::JOB_ID),
            ));
        }
        req.job_id = Some(key);
    }
    caller.restrict(&mut req)?;
    let sub = Submission::from_caller(caller, req.clone(), audio);
    let (job, new) = s.queue.submit(sub, attempt)?;
    // The upload took its time; the pairing may have been removed since
    // the token was looked at. Looked up once more with the job in the
    // queue: a removal before this moment is found here, one after it
    // finds the job and ends it.
    if let Err(gone) = s.still_paired(caller, &headers) {
        if new {
            s.queue.forget_job(&job.id);
        }
        return Err(gone);
    }
    if req.r#async {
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
    let job = s.queue.wait(&job.id, caller, None).await?;
    final_response(job, &req)
}

/// The synchronous answer of a final job: the text in the asked format, or
/// the job's error.
fn final_response(job: Job, req: &TranscriptionRequest) -> Result<Response, Failure> {
    match (job.state, job.result, job.error) {
        (JobState::Done, Some(r), _) => Ok(format::render(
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

async fn list_jobs(State(s): State<Arc<Shared>>, Auth(caller): Auth) -> Json<Vec<Job>> {
    Json(s.queue.list(&caller))
}

#[derive(Deserialize)]
struct WaitQuery {
    wait: Option<u32>,
    gpu: Option<bool>,
}

fn parse_job_id(s: &str) -> Result<JobId, Failure> {
    JobId::parse(s).map_err(|_| bad_request("invalid job id"))
}

/// `GET /v1/jobs/{id}` and `/v1/jobs/{id}/result`, both with `?wait=<s>`.
async fn get_job(
    State(s): State<Arc<Shared>>,
    Auth(caller): Auth,
    Path(id): Path<String>,
    query: Result<Query<WaitQuery>, QueryRejection>,
) -> Result<Response, Failure> {
    let id = parse_job_id(&id)?;
    let query = query.map_err(|_| bad_request("invalid job query"))?;
    let wait = query.wait
        .unwrap_or(0)
        .min(MAX_WAIT_SECS);
    let mut job = crate::DeviceBook::while_authorized(s.devices.as_deref(), &caller, async {
        Ok(s.queue.wait_for_change(&id, &caller, Some(Duration::from_secs(wait.into())), query.gpu).await?)
    }).await?;
    if wait > 0 && !job.state.is_final() {
        // the client just waited; it may ask again right away
        job.retry_after_s = Some(0);
    }
    let retry = job.retry_after_s;
    let mut resp = Json(job).into_response();
    if let Some(r) = retry {
        resp.headers_mut().insert(RETRY_AFTER, HeaderValue::from(r));
    }
    Ok(resp)
}

async fn cancel_job(
    State(s): State<Arc<Shared>>,
    Auth(caller): Auth,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Job>, Failure> {
    let id = parse_job_id(&id)?;
    if !s.has_engine {
        return Err(crate::error::not_found("job"));
    }
    Ok(Json(s.queue.cancel(&id, &caller, attempt_id(&headers)?)?))
}
