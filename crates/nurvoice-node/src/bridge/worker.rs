//! The node's runtime for the NurVoice Connect bridge: it long-polls the
//! node's own mailbox, opens each upload object, runs it as a job in the
//! node's queue, puts the sealed result into the app's mailbox and then
//! deletes the upload.
//!
//! While the mailbox is empty the only thing running is the long poll
//! ([`POLL_WAIT_SECS`]); while jobs from the bridge run it looks for new uploads
//! every [`RELIST_WHILE_BUSY`]. An upload stays in the mailbox until its
//! result is stored, so a node that stops halfway takes it up again.
//!
//! Every upload must prove which paired client sent it
//! ([`super::client_of`], against the token store HTTP requests use); it
//! then runs as that client's job, with the same class, restrictions and
//! ownership as its HTTP upload. An upload of an unknown, removed or
//! mismatched client is deleted without running.

use std::io::{BufReader, Seek};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Limited};
use hyper::body::{Body, Incoming};
use hyper::{Method, Request, Response, StatusCode, Uri};
use nurvoice_proto::api::{ApiError, ErrorCode, Job, JobClass, JobState};
use nurvoice_proto::connect::bridge_mailbox;
use nurvoice_proto::endpoints::{
    BRIDGE_GATEWAY_KEY, BRIDGE_MAILBOX_KEY, CONNECT_BRIDGE_PREFIX, MAX_WAIT_SECS, bridge_path,
};
use nurvoice_proto::pairing::{fingerprint_hex, parse_hex32};
use rustls::pki_types::ServerName;
use serde::Deserialize;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::task::JoinSet;

use super::{
    BridgeUpload, KeyPair, Proven, cloud_refusal, open_upload_stream, proven_upload, seal_result, seal_wait,
};
use crate::auth::Caller;
use crate::backend::Audio;
use crate::queue::{Submission, now_ms};
use crate::server::Node;

/// How often the mailbox is listed while uploads from it are in the queue
/// (a listing then answers at once, so it cannot be a long poll).
pub const RELIST_WHILE_BUSY: Duration = Duration::from_secs(30);
/// Uploads taken from the mailbox at once; each holds its audio in memory.
const MAX_ACTIVE: usize = 4;
const BACKOFF_FIRST: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_secs(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// For a request beyond its long-poll wait, and for reading a body.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(20);
/// The long poll's wait: below the 60 s read timeout reverse proxies such
/// as nginx default to, with room for the way there and back.
pub const POLL_WAIT_SECS: u32 = if MAX_WAIT_SECS < 45 { MAX_WAIT_SECS } else { 45 };
/// Long polls in a row that may end without any answer before it counts as
/// a failure (logged, with backoff).
const QUIET_SILENT_POLLS: u32 = 2;
/// The error of a request that got no answer within its time.
const NO_ANSWER: &str = "no answer in time";
const BODY_TIMEOUT: Duration = Duration::from_secs(600);
/// What a listing may be long.
const MAX_LISTING: usize = 1 << 20;
/// An upload that could not be finished waits this long before it is taken
/// up again, doubling up to [`RETRY_MAX`]; meanwhile its place goes to
/// other uploads.
const RETRY_FIRST: Duration = Duration::from_secs(30);
const RETRY_MAX: Duration = Duration::from_secs(3600);
/// How often a result is put before the upload is set aside for a while.
const PUT_TRIES: u32 = 5;
/// Jobs whose result was stored are remembered this long, so an upload
/// object brought back later (by the gateway, by someone who kept a copy)
/// does not run again. Longer than any gateway keeps objects.
const REMEMBER_DONE: Duration = Duration::from_secs(30 * 24 * 3600);

/// Reads the node's bridge key from `path`, or creates one there
/// (owner-only, like the iroh key). A new key means paired apps no longer
/// reach the node over the bridge until they pair again.
pub fn load_or_create_key(path: &Path) -> std::io::Result<KeyPair> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let secret: [u8; 32] = bytes.as_slice().try_into().map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "{}: bridge key must be 32 bytes, found {}",
                        path.display(),
                        bytes.len()
                    ),
                )
            })?;
            Ok(KeyPair::from_secret(secret))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let key = KeyPair::generate();
            nurvoice_net::keys::write_private(path, &key.secret_bytes())?;
            Ok(key)
        }
        Err(e) => Err(e),
    }
}

#[derive(Deserialize)]
struct Listing {
    objects: Vec<ObjectInfo>,
}

#[derive(Deserialize)]
struct ObjectInfo {
    name: String,
    size: u64,
}

/// A NurVoice Connect server by its base URL: `https://...` with the
/// system's CA trust, or `http://` to this machine only.
#[derive(Clone)]
struct Connect {
    host: String,
    port: u16,
    /// Path before `/connect/v1/...`, without the trailing slash.
    prefix: String,
    tls: Option<tokio_rustls::TlsConnector>,
}

impl Connect {
    fn parse(url: &str) -> Result<Self, String> {
        let uri: Uri = url
            .trim()
            .parse()
            .map_err(|e| format!("Connect URL {url:?}: {e}"))?;
        let tls = match uri.scheme_str() {
            Some("https") => true,
            Some("http") => false,
            _ => return Err(format!("Connect URL {url:?}: scheme must be https")),
        };
        let host = uri
            .host()
            .ok_or_else(|| format!("Connect URL {url:?}: no host"))?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        if !tls
            && host != "localhost"
            && !host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
        {
            return Err(format!(
                "Connect URL {url:?}: plain http only to this machine"
            ));
        }
        let port = uri.port_u16().unwrap_or(if tls { 443 } else { 80 });
        let prefix = uri.path().trim_end_matches('/').to_string();
        let tls = if tls {
            use rustls_platform_verifier::BuilderVerifierExt;
            let mut cfg =
                rustls::ClientConfig::builder_with_provider(nurvoice_net::tls::provider())
                    .with_safe_default_protocol_versions()
                    .map_err(|e| e.to_string())?
                    .with_platform_verifier()
                    .map_err(|e| e.to_string())?
                    .with_no_client_auth();
            cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
            Some(tokio_rustls::TlsConnector::from(Arc::new(cfg)))
        } else {
            None
        };
        Ok(Self {
            host,
            port,
            prefix,
            tls,
        })
    }

    fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// One request on a connection of its own; `wait` is how long the
    /// server may hold it (long poll).
    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        wait: Duration,
        owner: Option<&OwnerProof>,
    ) -> Result<Response<Incoming>, String> {
        let mut req = Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.prefix))
            .header(
                hyper::header::USER_AGENT,
                concat!("nurvoice-node/", env!("CARGO_PKG_VERSION")),
            );
        if let Some(o) = owner {
            req = req
                .header(BRIDGE_MAILBOX_KEY, &o.key)
                .header(hyper::header::AUTHORIZATION, format!("Bearer {}", o.proof));
        }
        if body.is_some() {
            req = req.header(hyper::header::CONTENT_TYPE, "application/octet-stream");
        }
        let req = req
            .body(match body {
                Some(b) => nurvoice_net::full(b),
                None => nurvoice_net::empty(),
            })
            .map_err(|e| e.to_string())?;
        let authority = self.authority();
        let tcp = tokio::time::timeout(
            CONNECT_TIMEOUT,
            tokio::net::TcpStream::connect((self.host.as_str(), self.port)),
        )
        .await
        .map_err(|_| "connect: timed out".to_string())?
        .map_err(|e| format!("connect: {e}"))?;
        let _ = tcp.set_nodelay(true);
        let answer = async {
            match &self.tls {
                None => nurvoice_net::client::send_on(tcp, &authority, req).await,
                Some(c) => {
                    let name = ServerName::try_from(self.host.clone())
                        .map_err(|e| nurvoice_net::NetError::Config(e.to_string()))?;
                    let s = tokio::time::timeout(CONNECT_TIMEOUT, c.connect(name, tcp))
                        .await
                        .map_err(|_| nurvoice_net::NetError::Timeout)?
                        .map_err(nurvoice_net::NetError::Tls)?;
                    nurvoice_net::client::send_on(s, &authority, req).await
                }
            }
        };
        tokio::time::timeout(wait + ANSWER_TIMEOUT, answer)
            .await
            .map_err(|_| NO_ANSWER.to_string())?
            .map_err(|e| e.to_string())
    }

    async fn body(resp: Response<Incoming>, limit: usize) -> Result<Bytes, String> {
        tokio::time::timeout(BODY_TIMEOUT, nurvoice_net::client::read_body(resp, limit))
            .await
            .map_err(|_| "body: timed out".to_string())?
            .map_err(|e| e.to_string())
    }
}

/// Schreibt den Chiffretext mit Größen- und Zeitlimit, ohne den Body zu sammeln.
async fn copy_body<B>(body: B, limit: usize, out: &mut (impl AsyncWrite + Unpin)) -> Result<(), String>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    tokio::time::timeout(BODY_TIMEOUT, async {
        let mut body = Limited::new(body, limit);
        while let Some(frame) = body.frame().await {
            if let Ok(data) = frame.map_err(|e| e.to_string())?.into_data() {
                out.write_all(&data).await.map_err(|e| e.to_string())?;
            }
        }
        out.flush().await.map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "body: timed out".to_string())?
}

/// The headers that show the gateway the owner of a mailbox.
#[derive(Clone)]
struct OwnerProof {
    /// The mailbox's public key, hex.
    key: String,
    /// `nurvoice_bridge::mailbox_access` against the gateway's key, hex.
    proof: String,
}

/// The gateway's key as an answer names it.
fn gateway_key_of(resp: &Response<Incoming>) -> Option<[u8; 32]> {
    resp.headers()
        .get(BRIDGE_GATEWAY_KEY)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| parse_hex32(v.trim()))
}

/// The jobs whose result reached the app's mailbox, kept across restarts
/// in a small file (`<job id> <unix seconds>` per line).
#[derive(Default)]
struct Done {
    path: Option<std::path::PathBuf>,
    jobs: std::collections::HashMap<String, u64>,
}

impl Done {
    fn load(path: &Path) -> Self {
        let now = unix_now();
        let jobs = std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let (job, at) = l.split_once(' ')?;
                let at: u64 = at.trim().parse().ok()?;
                (now.saturating_sub(at) < REMEMBER_DONE.as_secs()).then(|| (job.to_string(), at))
            })
            .collect();
        Done {
            path: Some(path.to_path_buf()),
            jobs,
        }
    }

    fn has(&self, job: &str) -> bool {
        self.jobs.contains_key(job)
    }

    fn add(&mut self, job: &str) {
        let now = unix_now();
        self.jobs
            .retain(|_, at| now.saturating_sub(*at) < REMEMBER_DONE.as_secs());
        self.jobs.insert(job.to_string(), now);
        let Some(path) = &self.path else { return };
        let text: String = self.jobs.iter().map(|(j, at)| format!("{j} {at}\n")).collect();
        if let Err(e) = nurvoice_net::keys::write_private(path, text.as_bytes()) {
            log::warn!("bridge: {}: {e}", path.display());
        }
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// How the mailbox poll stands, for whoever shows it ([`BridgeWorker::on_state`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PollState {
    /// A listing went through; reported once after start and after each
    /// failure, not on every poll.
    Ok,
    /// A listing failed; the next try is after `retry_in`.
    Failing { error: String, retry_in: Duration },
}

type StateFn = dyn Fn(&PollState) + Send + Sync;

/// What the worker does with each upload; cheap to clone into its task.
#[derive(Clone)]
struct Shared {
    node: Node,
    key: Arc<KeyPair>,
    connect: Connect,
    mailbox: String,
    max_object: u64,
    spool_dir: Option<PathBuf>,
    /// The gateway's key once an answer named it; a gateway from before
    /// mailbox owners were checked names none and wants no proof.
    gateway: Arc<std::sync::Mutex<Option<[u8; 32]>>>,
    done: Arc<std::sync::Mutex<Done>>,
    /// Jobs whose waiting state was put into the app's mailbox already:
    /// once per upload, not on every look at it.
    announced: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

/// The bridge worker of one node. [`BridgeWorker::run`] runs until the
/// future is dropped (the node stops); nothing of it outlives that.
pub struct BridgeWorker {
    shared: Shared,
    on_state: Option<Arc<StateFn>>,
}

impl BridgeWorker {
    /// Checks the Connect URL; `key` is the node's bridge key, whose
    /// mailbox ([`bridge_mailbox`]) is polled.
    pub fn new(node: Node, key: KeyPair, connect_url: &str) -> Result<Self, String> {
        let connect = Connect::parse(connect_url)?;
        let max_upload = node.config().max_upload_bytes as u64;
        Ok(Self {
            shared: Shared {
                mailbox: bridge_mailbox(&key.public()),
                // the sealed audio: a 16-byte tag per 1 MiB chunk, header and request
                max_object: max_upload + max_upload / 1024 + (1 << 20),
                spool_dir: None,
                node,
                key: Arc::new(key),
                connect,
                gateway: Default::default(),
                done: Default::default(),
                announced: Default::default(),
            },
            on_state: None,
        })
    }

    /// Calls `f` when the mailbox poll changes between working and failing,
    /// and on each failed try; never on a working poll after a working one.
    /// Runs on the worker's task and must not block.
    pub fn on_state(mut self, f: impl Fn(&PollState) + Send + Sync + 'static) -> Self {
        self.on_state = Some(Arc::new(f));
        self
    }

    /// Keeps the finished jobs in `path` (next to the bridge key), so an
    /// upload object that comes back after a restart does not run again.
    /// Temporäre Downloads liegen im selben Verzeichnis, weil `/tmp` in
    /// Containern ein kleines tmpfs sein kann.
    pub fn remember_in(mut self, path: &Path) -> Self {
        *self.shared.done.lock().unwrap_or_else(|e| e.into_inner()) = Done::load(path);
        self.shared.spool_dir = Some(
            path.parent()
                .filter(|dir| !dir.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf(),
        );
        self
    }

    /// The node's mailbox on the bridge.
    pub fn mailbox(&self) -> &str {
        &self.shared.mailbox
    }

    pub async fn run(self) {
        let s = self.shared;
        let on_state = self.on_state;
        let report = |st: PollState| {
            if let Some(f) = &on_state {
                f(&st);
            }
        };
        // a working poll is reported once, then again only after a failure
        let mut reported_ok = false;
        log::info!("bridge: polling mailbox {} for uploads", tag(&s.mailbox));
        let mut active: JoinSet<(String, Handled)> = JoinSet::new();
        let mut taken: std::collections::HashSet<String> = Default::default();
        // uploads set aside after a failure: (not before, tries so far)
        let mut later: Later = Default::default();
        let mut backoff = Backoff::default();
        let mut silent = 0u32;
        let mut failing = false;
        loop {
            while let Some(done) = active.try_join_next() {
                forget(&mut taken, &mut later, done);
            }
            let wait = if taken.is_empty() { POLL_WAIT_SECS } else { 0 };
            let listing = match s.list(wait).await {
                Ok(l) => {
                    backoff.reset();
                    silent = 0;
                    if std::mem::take(&mut failing) {
                        log::info!("bridge: the mailbox answers again");
                    }
                    if !reported_ok {
                        reported_ok = true;
                        report(PollState::Ok);
                    }
                    l
                }
                Err(e) if e == NO_ANSWER && wait > 0 && silent < QUIET_SILENT_POLLS => {
                    // a long poll whose connection died on the way (Wi-Fi,
                    // NAT, a proxy reload) ends like an empty one
                    silent += 1;
                    log::debug!("bridge: the long poll got no answer; polling again");
                    continue;
                }
                Err(e) => {
                    let d = backoff.next();
                    // the first failure after a working poll is news, the retries are not
                    log::log!(
                        if failing { log::Level::Debug } else { log::Level::Warn },
                        "bridge: listing the mailbox: {e}; again in {} s",
                        d.as_secs()
                    );
                    failing = true;
                    reported_ok = false;
                    report(PollState::Failing {
                        error: e.to_string(),
                        retry_in: d,
                    });
                    tokio::time::sleep(d).await;
                    continue;
                }
            };
            let mut started = false;
            let mut stale = false;
            let now = tokio::time::Instant::now();
            let there: std::collections::HashSet<&str> =
                listing.objects.iter().map(|o| o.name.as_str()).collect();
            later.retain(|name, _| there.contains(name.as_str()));
            sweep_announced(&mut s.announced.lock().unwrap_or_else(|e| e.into_inner()), &there);
            let mut waiting = None::<tokio::time::Instant>;
            for o in &listing.objects {
                if taken.contains(&o.name) {
                    continue;
                }
                if let Some((at, _)) = later.get(&o.name)
                    && *at > now
                {
                    waiting = Some(waiting.map_or(*at, |w| w.min(*at)));
                    continue;
                }
                if !o.name.ends_with(".upload") || o.size > s.max_object {
                    // nothing the node can ever open: results belong in the
                    // apps' mailboxes, and the node takes no larger upload
                    log::warn!("bridge: dropping {} ({} bytes)", o.name, o.size);
                    if let Err(e) = s.delete(&o.name).await {
                        log::warn!("bridge: deleting {}: {e}", o.name);
                        stale = true;
                    }
                    continue;
                }
                if taken.len() >= MAX_ACTIVE {
                    continue;
                }
                taken.insert(o.name.clone());
                let (s2, name) = (s.clone(), o.name.clone());
                active.spawn(async move {
                    let finished = s2.handle(&name).await;
                    (name, finished)
                });
                started = true;
            }
            if started {
                continue;
            }
            if !taken.is_empty() {
                // everything there is in the works: until one of them ends,
                // or a while, for uploads that came meanwhile
                tokio::select! {
                    Some(done) = active.join_next() => forget(&mut taken, &mut later, done),
                    _ = tokio::time::sleep(RELIST_WHILE_BUSY) => {}
                }
            } else if stale {
                // a listing would answer at once again
                tokio::time::sleep(backoff.next()).await;
            } else if let Some(at) = waiting {
                // only uploads set aside are there, and a listing answers
                // at once while they are: until the first is due, or a
                // while, for uploads that come meanwhile
                tokio::time::sleep_until(at.min(now + RELIST_WHILE_BUSY)).await;
            }
        }
    }
}

type Later = std::collections::HashMap<String, (tokio::time::Instant, u32)>;

/// What became of one upload task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Handled {
    /// Its result is stored (or it was dropped): nothing is left to do.
    Finished,
    /// It is still in the mailbox. It is looked at again after the given
    /// time, else after the usual backoff.
    Later(Option<Duration>),
}

/// How long an upload waits after its `tries`-th failure in a row.
fn retry_in(tries: u32) -> Duration {
    RETRY_FIRST
        .saturating_mul(1u32.checked_shl(tries.saturating_sub(1)).unwrap_or(u32::MAX))
        .min(RETRY_MAX)
}

fn forget(
    taken: &mut std::collections::HashSet<String>,
    later: &mut Later,
    done: Result<(String, Handled), tokio::task::JoinError>,
) {
    match done {
        Ok((name, handled)) => {
            taken.remove(&name);
            match handled {
                Handled::Finished => {
                    later.remove(&name);
                }
                Handled::Later(after) => {
                    let tries = later.get(&name).map_or(0, |(_, n)| *n) + 1;
                    // an allowance that starts anew tomorrow is not looked
                    // at every half minute meanwhile
                    let wait = after.map_or_else(|| retry_in(tries), |d| d.max(RETRY_FIRST));
                    later.insert(name, (tokio::time::Instant::now() + wait, tries));
                }
            }
        }
        Err(e) => {
            // a panic in a handler: start over with what the mailbox says
            log::error!("bridge: an upload task failed: {e}");
            taken.clear();
        }
    }
}

/// The first characters of a mailbox, for logs.
fn tag(mailbox: &str) -> &str {
    mailbox.get(..8).unwrap_or(mailbox)
}

#[derive(Default)]
struct Backoff(Option<Duration>);

impl Backoff {
    fn next(&mut self) -> Duration {
        let d = match self.0 {
            None => BACKOFF_FIRST,
            Some(d) => (d * 2).min(BACKOFF_MAX),
        };
        self.0 = Some(d);
        d
    }
    fn reset(&mut self) {
        self.0 = None;
    }
}

/// What opening an upload came to.
enum Opened {
    Ready(BridgeUpload, Proven),
    /// A grant the node refuses now, proven by the device key: the app is
    /// told with a failed result (401, 403).
    Refused(BridgeUpload, ApiError),
    /// Format or crypto failure, or no real grant: nothing to answer.
    Drop(super::BridgeError),
}

/// What happened to the object's upload in the node.
enum Outcome {
    /// The sealed result, and whether the job ended as done.
    Sealed(super::ResultObject, bool),
    /// Leave the object; it is taken up again on the next listing, after
    /// the given time if there is one.
    Later(Option<Duration>),
    /// It cannot be opened, or no result can be sealed for it: delete it.
    Drop,
    /// It is no longer in the mailbox.
    Gone,
}

impl Shared {
    /// The proof for the node's own mailbox, once the gateway's key is known.
    fn owner(&self) -> Option<OwnerProof> {
        let gateway = (*self.gateway.lock().unwrap_or_else(|e| e.into_inner()))?;
        let proof = nurvoice_bridge::mailbox_access(&self.key, &gateway).ok()?;
        Some(OwnerProof {
            key: fingerprint_hex(&self.key.public()),
            proof: fingerprint_hex(&proof),
        })
    }

    /// A request to the node's own mailbox, as its owner. The gateway names
    /// its key in every answer; refused with a key this node did not have
    /// (the first request, a gateway with a new key), it is sent once more.
    async fn send_as_owner(
        &self,
        method: Method,
        path: &str,
        wait: Duration,
    ) -> Result<Response<Incoming>, String> {
        let mut resp = self
            .connect
            .send(method.clone(), path, None, wait, self.owner().as_ref())
            .await?;
        let named = gateway_key_of(&resp);
        let known = {
            let mut g = self.gateway.lock().unwrap_or_else(|e| e.into_inner());
            let known = *g == named;
            if named.is_some() {
                *g = named;
            }
            known
        };
        if resp.status() == StatusCode::UNAUTHORIZED && !known {
            resp = self
                .connect
                .send(method, path, None, wait, self.owner().as_ref())
                .await?;
        }
        Ok(resp)
    }

    async fn list(&self, wait: u32) -> Result<Listing, String> {
        let path = format!("{CONNECT_BRIDGE_PREFIX}{}?wait={wait}", self.mailbox);
        let resp = self
            .send_as_owner(Method::GET, &path, Duration::from_secs(wait as u64))
            .await?;
        let status = resp.status();
        let body = Connect::body(resp, MAX_LISTING).await?;
        if !status.is_success() {
            return Err(format!("{status}: {}", String::from_utf8_lossy(&body)));
        }
        serde_json::from_slice(&body).map_err(|e| format!("listing: {e}"))
    }

    async fn delete(&self, name: &str) -> Result<(), String> {
        let resp = self
            .send_as_owner(
                Method::DELETE,
                &bridge_path(&self.mailbox, name),
                Duration::ZERO,
            )
            .await?;
        match resp.status() {
            s if s.is_success() || s == StatusCode::NOT_FOUND => Ok(()),
            s => Err(s.to_string()),
        }
    }

    /// One upload object, from download to deletion; `false` when it is
    /// still in the mailbox and has to be taken up again later. A result is
    /// put a few times in a row; a gateway that keeps refusing it (the
    /// app's mailbox is full, the gateway is down) must not hold one of the
    /// few places for good.
    async fn handle(&self, name: &str) -> Handled {
        let outcome = match self.take(name).await {
            Ok(o) => o,
            Err(e) => {
                log::warn!("bridge: {name}: {e}");
                Outcome::Later(None)
            }
        };
        if !matches!(outcome, Outcome::Later(_)) {
            let job = name.strip_suffix(".upload").unwrap_or(name);
            self.announced.lock().unwrap_or_else(|e| e.into_inner()).remove(job);
        }
        match outcome {
            Outcome::Later(after) => return Handled::Later(after),
            Outcome::Gone => return Handled::Finished,
            Outcome::Drop => {}
            Outcome::Sealed(result, done) => {
                let mut backoff = Backoff::default();
                let mut tries = 0;
                loop {
                    tries += 1;
                    match self.put(&result).await {
                        Ok(()) => break,
                        Err(e) if tries >= PUT_TRIES => {
                            log::warn!("bridge: storing the result of {name}: {e}; set aside");
                            return Handled::Later(None);
                        }
                        Err(e) => {
                            let d = backoff.next();
                            log::warn!(
                                "bridge: storing the result of {name}: {e}; again in {} s",
                                d.as_secs()
                            );
                            tokio::time::sleep(d).await;
                        }
                    }
                }
                // Only a job that ended as done is remembered. A failed or
                // cancelled one must be able to run again under its id when
                // the app sends it again: a repeated upload of a
                // job that is done is the one to refuse.
                if done {
                    let job = name.strip_suffix(".upload").unwrap_or(name);
                    self.done.lock().unwrap_or_else(|e| e.into_inner()).add(job);
                }
            }
        }
        if let Err(e) = self.delete(name).await {
            // taken up once more: the result is stored, so it is only deleted
            log::warn!("bridge: deleting {name}: {e}");
            return Handled::Later(None);
        }
        Handled::Finished
    }

    async fn take(&self, name: &str) -> Result<Outcome, String> {
        let job = name.strip_suffix(".upload").unwrap_or(name);
        if self.done.lock().unwrap_or_else(|e| e.into_inner()).has(job) {
            log::info!("bridge: {name} ran before and its result was stored; not again");
            return Ok(Outcome::Drop);
        }
        let resp = self
            .send_as_owner(
                Method::GET,
                &bridge_path(&self.mailbox, name),
                Duration::ZERO,
            )
            .await?;
        match resp.status() {
            StatusCode::OK => {}
            // deleted meanwhile: nothing left to do
            StatusCode::NOT_FOUND => return Ok(Outcome::Gone),
            s => return Err(format!("download: {s}")),
        }
        let limit = usize::try_from(self.max_object).unwrap_or(usize::MAX);
        let spool_dir = self.spool_dir.clone();
        let file = tokio::task::spawn_blocking(move || match spool_dir {
            Some(dir) => tempfile::tempfile_in(dir),
            None => tempfile::tempfile(),
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("temporary bridge file: {e}"))?;
        let mut envelope = tokio::fs::File::from_std(file);
        copy_body(resp.into_body(), limit, &mut envelope).await?;
        let envelope = envelope.into_std().await;
        // decrypting and hashing 512 MiB takes a while, the token lookup
        // may hit SQLite: off the event loop
        let (key, n, tokens, cloud) = (
            self.key.clone(),
            name.to_string(),
            self.node.tokens().clone(),
            self.node.cloud_entrance().cloned(),
        );
        let opened = tokio::task::spawn_blocking(move || {
            let mut input = BufReader::new(envelope);
            input.rewind().map_err(|e| format!("temporary bridge file: {e}"))?;
            let now = crate::cloud::now_s();
            Ok::<_, String>(match open_upload_stream(&key, &n, &mut input) {
                Err(e) => Opened::Drop(e),
                Ok(upload) => match proven_upload(&*tokens, cloud.as_deref(), &upload, now) {
                    Ok(client) => Opened::Ready(upload, client),
                    // a real grant this node does not honour (expired, cut
                    // off, blocked): the app is told, so it can act
                    Err(e) => match cloud_refusal(cloud.as_deref(), &upload, now) {
                        Some(refusal) => Opened::Refused(upload, refusal),
                        None => Opened::Drop(e),
                    },
                },
            })
        })
        .await
        .map_err(|e| e.to_string())??;
        let (mut upload, client) = match opened {
            Opened::Ready(u, c) => (u, c),
            Opened::Refused(upload, e) => {
                log::info!("bridge: {name} refused ({}): {}", e.code.http_status(), e.message);
                let job = failed(&upload, JobClass::for_request(upload.header.request.priority, false), e);
                return self.seal(upload, job, false).await;
            }
            Opened::Drop(e @ super::BridgeError::Io(_)) => return Err(e.to_string()),
            Opened::Drop(e) => {
                log::warn!("bridge: {name} dropped, not run: {e}");
                return Ok(Outcome::Drop);
            }
        };
        let job = match self.run_job(&mut upload, client).await {
            Ran::Ended(job) => *job,
            Ran::Later(after) => return Ok(Outcome::Later(after)),
            Ran::Unpaired => {
                log::warn!("bridge: {name} dropped: its client was removed meanwhile");
                return Ok(Outcome::Drop);
            }
        };
        match (&job.state, &job.error) {
            (JobState::Failed, Some(e)) => {
                log::warn!(
                    "bridge: job {} ended as {:?}: {:?}: {}",
                    job.id,
                    job.state,
                    e.code,
                    e.message
                )
            }
            _ => log::info!("bridge: job {} ended as {:?}", job.id, job.state),
        }
        let done = job.state == JobState::Done;
        self.seal(upload, job, done).await
    }

    /// Seals the end of `job` for the app's mailbox.
    async fn seal(&self, upload: BridgeUpload, job: Job, done: bool) -> Result<Outcome, String> {
        let name = format!("{}.upload", upload.job);
        let key = self.key.clone();
        let sealed = tokio::task::spawn_blocking(move || seal_result(&key, &upload, &job))
            .await
            .map_err(|e| e.to_string())?;
        match sealed {
            Ok(sealed) => Ok(Outcome::Sealed(sealed, done)),
            Err(e) => {
                // it would fail the same way every time
                log::warn!("bridge: {name}: no result can be sealed: {e}; dropped");
                Ok(Outcome::Drop)
            }
        }
    }

    /// Queues the upload as a job and waits for its end.
    async fn run_job(&self, upload: &mut BridgeUpload, proven: Proven) -> Ran {
        let client = proven.client.clone();
        let mut request = upload.header.request.clone();
        request.job_id = Some(upload.job);
        let class = JobClass::for_request(request.priority, client.own);
        // a cloud client is named by its short bucket label, never whole
        log::info!("bridge: {} from client {:?}", upload.job, client.log_label());
        // its push targets are read from the node's PushBook when the job
        // ends, as for a job sent over HTTP
        let caller = Caller::Client(client);
        let audio = Audio::new(
            Bytes::from(std::mem::take(&mut upload.audio)),
            upload.header.file_name.clone(),
            Some(upload.header.mime.clone()),
        );
        // as an HTTP upload of this client: restrict_request runs in submit
        let sub = Submission::from_caller(&caller, request, audio);
        match self.node.submit(sub) {
            Ok((job, new)) => {
                // The pairing may have been removed since the proof was
                // checked. Asked once more with the job in the queue: a
                // removal before this moment is found here, one after it
                // finds the job and ends it. The lookup may hit SQLite.
                let (tokens, header) = (self.node.tokens().clone(), upload.header.clone());
                let paired =
                    tokio::task::spawn_blocking(move || proven.still_paired(&*tokens, &header))
                        .await
                        .unwrap_or(false);
                if !paired {
                    if new {
                        self.node.drop_job(&job.id);
                    }
                    return Ran::Unpaired;
                }
                match self.node.wait_for(&job.id, &caller).await {
                    Ok(job) => Ran::Ended(Box::new(job)),
                    // the audio is longer than what is left of the
                    // account's day: it waits in the mailbox like a used-up
                    // allowance
                    Err(e) if is_deferral(&e, &caller) => self.later(upload, class, &caller, &e).await,
                    Err(e) => Ran::Ended(Box::new(failed(upload, class, e))),
                }
            }
            Err(e) if e.code == ErrorCode::Busy => {
                log::info!("bridge: queue full, {} waits in the mailbox", upload.job);
                Ran::Later(None)
            }
            // a cloud allowance used up for today: the job waits in the
            // mailbox until it starts anew, it does not fail
            Err(e) if is_deferral(&e, &caller) => self.later(upload, class, &caller, &e).await,
            Err(e) => Ran::Ended(Box::new(failed(upload, class, e))),
        }
    }

    /// The upload stays in its mailbox for the time the error names, and
    /// the app is told once that it waits and why. A job that waits for a
    /// second day is not announced again: the one `.wait` object stays in
    /// the app's mailbox (a name is written once) and still says "waiting";
    /// `announced` keeps the job until its upload is gone.
    async fn later(&self, upload: &BridgeUpload, class: JobClass, caller: &Caller, e: &ApiError) -> Ran {
        let after = Duration::from_secs(u64::from(e.retry_after_s.unwrap_or(0)));
        log::info!(
            "bridge: {} from {} waits in the mailbox for {} s: {}",
            upload.job,
            caller.client().map_or_else(String::new, |c| c.log_label()),
            after.as_secs(),
            e.message
        );
        let job = upload.job.to_string();
        let first = self.announced.lock().unwrap_or_else(|e| e.into_inner()).insert(job.clone());
        if first {
            let sealed = seal_wait(&self.key, upload, &waiting(upload, class, e.clone()));
            let put = match &sealed {
                Ok(w) => self.put(w).await,
                Err(e) => Err(e.to_string()),
            };
            if let Err(err) = put {
                // tried again at the next look
                log::warn!("bridge: telling the app that {job} waits: {err}");
                self.announced.lock().unwrap_or_else(|e| e.into_inner()).remove(&job);
            }
        }
        Ran::Later(Some(after))
    }

    async fn put(&self, r: &super::ResultObject) -> Result<(), String> {
        let resp = self
            .connect
            .send(
                Method::PUT,
                &bridge_path(&r.mailbox, &r.name),
                Some(r.envelope.clone()),
                Duration::ZERO,
                None,
            )
            .await?;
        let status = resp.status();
        if put_is_accepted(status) {
            return Ok(());
        }
        let body = Connect::body(resp, 64 * 1024).await.unwrap_or_default();
        Err(format!("{status}: {}", String::from_utf8_lossy(&body)))
    }
}

/// A put into the app's mailbox is done when stored, or when the name is
/// there already: the gateway writes a name once, so a 409 means a result
/// (put before, the upload's deletion failed) or the waiting state (the
/// announcement is not repeated) exists. Neither is a failure to warn about.
fn put_is_accepted(status: StatusCode) -> bool {
    status.is_success() || status == StatusCode::CONFLICT
}

/// Forgets the announcements of uploads that left the mailbox (the app took
/// them back, they expired): the set holds only what is still there.
fn sweep_announced(announced: &mut std::collections::HashSet<String>, there: &std::collections::HashSet<&str>) {
    announced.retain(|job| there.contains(format!("{job}.upload").as_str()));
}

/// What became of an upload handed to the queue.
enum Ran {
    Ended(Box<Job>),
    /// The queue is full, or an allowance is used up: the upload waits in
    /// the mailbox meanwhile, for the given time if there is one.
    Later(Option<Duration>),
    /// Its client is no longer paired: no job, no result.
    Unpaired,
}

/// A cloud client's allowance for today is used up and the error names when
/// it starts anew: the job waits, it does not fail.
fn is_deferral(e: &ApiError, caller: &Caller) -> bool {
    e.code == ErrorCode::RateLimited
        && e.retry_after_s.is_some()
        && caller.client().is_some_and(|c| c.cloud.is_some())
}

/// The job as the app learns that its upload waits for a new day: queued,
/// with the time and the reason (`error.param`, see `cloud::WAIT_DAILY`).
fn waiting(upload: &BridgeUpload, class: JobClass, error: ApiError) -> Job {
    Job {
        state: JobState::Queued,
        finished_ms: None,
        retry_after_s: error.retry_after_s,
        ..failed(upload, class, error)
    }
}

/// The job as the app learns of an upload the queue refused.
fn failed(upload: &BridgeUpload, class: JobClass, error: ApiError) -> Job {
    let now = now_ms();
    Job {
        id: upload.job,
            timeline: Default::default(),
        state: JobState::Failed,
        class,
        position: None,
        progress: None,
        gpu_wait_reason: None,
        gpu_wait_ms: None,
        created_ms: now,
        started_ms: None,
        finished_ms: Some(now),
        source: upload.header.request.source.clone(),
        archive: upload.header.request.archive,
        recording: upload.header.request.recording,
        node: None,
        result: None,
        error: Some(error),
        retry_after_s: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bridge_download_checks_the_limit_before_writing_a_frame() {
        use http_body_util::StreamBody;
        use hyper::body::Frame;
        let body = || {
            StreamBody::new(futures_util::stream::iter([
                Ok::<_, std::io::Error>(Frame::data(Bytes::from_static(b"abcd"))),
                Ok(Frame::data(Bytes::from_static(b"efgh"))),
            ]))
        };
        let mut out = Vec::new();
        copy_body(body(), 8, &mut out).await.unwrap();
        assert_eq!(out, b"abcdefgh");
        out.clear();
        assert!(copy_body(body(), 7, &mut out).await.is_err());
        assert_eq!(out, b"abcd");
    }

    #[tokio::test(start_paused = true)]
    async fn bridge_download_stops_waiting_for_a_stalled_body() {
        let body = http_body_util::StreamBody::new(futures_util::stream::pending::<
            Result<hyper::body::Frame<Bytes>, std::io::Error>,
        >());
        assert_eq!(
            copy_body(body, 8, &mut Vec::new()).await.unwrap_err(),
            "body: timed out"
        );
    }

    #[test]
    fn connect_urls() {
        let c = Connect::parse("http://127.0.0.1:8080/").unwrap();
        assert_eq!(
            (c.authority(), c.prefix.as_str()),
            ("127.0.0.1:8080".into(), "")
        );
        assert!(c.tls.is_none());
        let c = Connect::parse("https://connect.example/base/").unwrap();
        assert_eq!((c.port, c.prefix.as_str()), (443, "/base"));
        assert!(c.tls.is_some());
        assert!(Connect::parse("http://connect.example").is_err());
        assert!(Connect::parse("ftp://connect.example").is_err());
    }

    #[test]
    fn the_key_is_kept() {
        let dir = std::env::temp_dir().join(format!("nurvoice-bridge-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("bridge.key");
        let a = load_or_create_key(&path).unwrap();
        let b = load_or_create_key(&path).unwrap();
        assert_eq!(a.public(), b.public());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0);
        }
        std::fs::write(&path, b"short").unwrap();
        assert!(load_or_create_key(&path).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn backoff_doubles_up_to_the_cap() {
        let mut b = Backoff::default();
        assert_eq!(b.next(), BACKOFF_FIRST);
        assert_eq!(b.next(), BACKOFF_FIRST * 2);
        for _ in 0..20 {
            b.next();
        }
        assert_eq!(b.next(), BACKOFF_MAX);
        b.reset();
        assert_eq!(b.next(), BACKOFF_FIRST);
    }

    #[test]
    fn failed_uploads_wait_longer_each_time() {
        assert_eq!(retry_in(1), RETRY_FIRST);
        assert_eq!(retry_in(2), RETRY_FIRST * 2);
        assert_eq!(retry_in(40), RETRY_MAX);
        let mut taken: std::collections::HashSet<String> = ["a".to_string()].into();
        let mut later = Later::default();
        forget(&mut taken, &mut later, Ok(("a".into(), Handled::Later(None))));
        assert!(taken.is_empty());
        assert_eq!(later["a"].1, 1);
        forget(&mut taken, &mut later, Ok(("a".into(), Handled::Later(None))));
        assert_eq!(later["a"].1, 2);
        forget(&mut taken, &mut later, Ok(("a".into(), Handled::Finished)));
        assert!(later.is_empty());
    }

    #[test]
    fn a_conflict_on_the_waiting_state_counts_as_announced() {
        assert!(put_is_accepted(StatusCode::CREATED));
        assert!(put_is_accepted(StatusCode::CONFLICT), "already announced: no warning, no new try");
        assert!(!put_is_accepted(StatusCode::TOO_MANY_REQUESTS));
        assert!(!put_is_accepted(StatusCode::INTERNAL_SERVER_ERROR));
    }

    #[test]
    fn announcements_of_vanished_uploads_are_swept() {
        let mut announced: std::collections::HashSet<String> = ["j1".to_string(), "j2".to_string()].into();
        let there: std::collections::HashSet<&str> = ["j2.upload", "j3.upload"].into();
        sweep_announced(&mut announced, &there);
        assert_eq!(announced, ["j2".to_string()].into());
    }

    #[test]
    fn finished_jobs_are_remembered_across_restarts() {
        let dir = std::env::temp_dir().join(format!("nurvoice-bridge-done-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bridge.done");
        let mut d = Done::load(&path);
        assert!(!d.has("j1"));
        d.add("j1");
        let again = Done::load(&path);
        assert!(again.has("j1") && !again.has("j2"));
        // an entry older than the memory is dropped on load
        std::fs::write(&path, "old 1\nj1 99999999999\n").unwrap();
        let pruned = Done::load(&path);
        assert!(pruned.has("j1") && !pruned.has("old"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
