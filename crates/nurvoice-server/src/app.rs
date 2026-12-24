//! Putting the roles together: one node (nurvoice-node) with the worker,
//! the collection or the cache behind it, the router's paths in front of
//! it, and the swarm paths of the cache. The result is one axum router
//! that every listener serves (TCP, TLS, Unix socket, iroh).

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use axum::Json;
use axum::body::Body;
use axum::extract::{FromRef, Path as UrlPath, Request, State};
use axum::http::Method;
use axum::http::header::{CONTENT_LENGTH, RANGE};
use axum::http::request::Parts;
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use axum::routing::get;
use hyper::body::{Body as HttpBody, Bytes, Frame, SizeHint};
use nurvoice_net::client::Client;
use nurvoice_net::p2p::{P2p, endpoint_addr};
use nurvoice_net::route::{NodeTarget, Selector};
use nurvoice_node::{Caller, ClientInfo, Failure, Node, NodeConfig, Peer, authenticate};
use nurvoice_proto::api::{ErrorCode, Health, Roles};
use nurvoice_proto::endpoints::{BLOBS_PREFIX, DEVICE_HEADER, HEALTH, SWARM, SWARM_PREFIX};
use nurvoice_proto::pairing::{IrohAddr, PairingTicket, parse_hex32};
use nurvoice_proto::sync::{BlobHash, DeviceId, SwarmStatus};

use crate::blobs::{FileBlobs, blocking};
use crate::cache::{Cache, CacheConfig, CacheSync};
use crate::collection::Collection;
use crate::config::{Config, NodeConfigEntry, Profile, Role};
use crate::router::{Gate, Link, NodeEntry, Router, RouterConfig, Who};
use crate::tokens::ConfigTokens;

/// Everything a running server consists of.
pub struct Server {
    pub device: DeviceId,
    pub name: String,
    pub roles: Roles,
    pub node: Node,
    pub router: Option<Router>,
    pub cache: Option<Arc<Cache>>,
    pub collection: Option<Arc<Collection>>,
    pub tokens: Arc<ConfigTokens>,
    /// What the listeners serve.
    pub app: axum::Router,
}

/// The proto roles a set of server roles announces.
pub fn proto_roles(roles: &[Role]) -> Roles {
    let mut r = Roles::NONE;
    for role in roles {
        r.insert(match role {
            Role::Worker => Roles::COMPUTE,
            Role::Router | Role::Cache => Roles::ROUTER,
            Role::Collection => Roles::COLLECTION,
        });
    }
    r
}

/// The device id from the configuration, or the one kept in the data
/// directory (created on first start).
pub fn device_id(cfg: &Config) -> Result<DeviceId> {
    if let Some(d) = &cfg.device {
        let configured = DeviceId::parse(d).map_err(|e| anyhow::anyhow!("device: {e}"))?;
        let path = cfg.data_dir.join(format!("renewed-{configured}"));
        return match std::fs::read_to_string(path) {
            Ok(value) => Ok(DeviceId::parse(value.trim())?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(configured),
            Err(e) => Err(e.into()),
        };
    }
    let path = cfg.data_dir.join("device-id");
    match std::fs::read_to_string(&path) {
        Ok(s) => DeviceId::parse(s.trim()).map_err(|e| anyhow::anyhow!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let d = DeviceId::new();
            nurvoice_net::keys::write_private(&path, format!("{d}\n").as_bytes())?;
            Ok(d)
        }
        Err(e) => Err(e).with_context(|| path.display().to_string()),
    }
}

fn host_name() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "nurvoice-server".into())
}

/// A server takes testers only when the worker role is its one role. A
/// tester is a foreign client, but a router would hand its jobs to other
/// nodes without the limits of this server's queue, and next to a
/// collection or a cache a guest has no business at all.
pub fn takes_testers(cfg: &Config) -> bool {
    cfg.profile != Some(Profile::Cloud) && takes_cloud(cfg)
}

/// Like testers, cloud grants require a dedicated worker:
/// a cloud client is foreign, and its limits hold in this server's own
/// queue.
pub fn takes_cloud(cfg: &Config) -> bool {
    cfg.has(Role::Worker) && cfg.roles.iter().all(|r| *r == Role::Worker)
}

/// The clients of `[[tokens]]`, and the testers table where the server
/// takes testers ([`takes_testers`]).
pub fn tokens_from(cfg: &Config) -> Result<ConfigTokens> {
    let mut t = ConfigTokens::new();
    if matches!(cfg.profile, None | Some(Profile::Cloud)) {
        t.revoked = Arc::new(crate::swarm::revoked(&cfg.data_dir)?);
    }
    for c in &cfg.tokens {
        let device = c
            .device
            .as_deref()
            .map(DeviceId::parse)
            .transpose()
            .map_err(|e| anyhow::anyhow!("device of client {:?}: {e}", c.client))?;
        let info = ClientInfo {
            device,
            own: c.own,
            register_push: c.register_push,
            limits: c.limits(),
            ..ClientInfo::own(&c.client)
        };
        match (&c.token, &c.token_sha256) {
            (Some(tok), _) => t.insert(tok, info),
            (None, Some(h)) => t.insert_hash(
                BlobHash::parse(h.trim()).map_err(|_| {
                    anyhow::anyhow!("token_sha256 of {:?}: 64 hex digits", c.client)
                })?,
                info,
            ),
            (None, None) => bail!("client {:?} has no token", c.client),
        }
        if c.admin {
            t.set_admin(&c.client);
        }
    }
    if takes_testers(cfg) {
        t = t.with_testers(&cfg.testers_file(), cfg.testers.limits());
    }
    if cfg.has(Role::Router) || matches!(cfg.profile, Some(Profile::Gpu | Profile::Home)) {
        t.paired = Some(Arc::new(crate::pairing::Clients::new(&cfg.data_dir)));
    }
    Ok(t)
}

fn router_config(cfg: &Config) -> RouterConfig {
    let s = &cfg.router;
    let d = RouterConfig::default();
    RouterConfig {
        health_timeout: s
            .health_timeout_ms
            .map_or(d.health_timeout, Duration::from_millis),
        iroh_health_timeout: s
            .iroh_health_timeout_ms
            .map_or(d.iroh_health_timeout, Duration::from_millis),
        health_ttl: s.health_ttl_ms.map_or(d.health_ttl, Duration::from_millis),
        down_for: s.down_for_secs.map_or(d.down_for, Duration::from_secs),
        gpu_wait_max: s.gpu_wait_max_secs.map_or(d.gpu_wait_max, Duration::from_secs),
        max_queue: s.max_queue.unwrap_or(d.max_queue),
        max_upload_bytes: s.max_upload_mb.map_or(d.max_upload_bytes, |m| m << 20),
        upload_timeout: s
            .upload_timeout_secs
            .map_or(d.upload_timeout, Duration::from_secs),
        answer_timeout: s
            .answer_timeout_secs
            .map_or(d.answer_timeout, Duration::from_secs),
        allow_fallback: s.allow_fallback.unwrap_or(d.allow_fallback),
        ..d
    }
}

/// Resolve static routes identically at --check and startup, without dialing.
pub(crate) fn remote_target(n: &NodeConfigEntry) -> Result<NodeTarget> {
    let target = match &n.ticket {
        Some(t) => {
            let ticket: PairingTicket = t
                .parse()
                .map_err(|e| anyhow::anyhow!("ticket of node {:?}: {e}", n.name))?;
            anyhow::ensure!(
                !ticket.token.is_empty(),
                "ticket of node {:?} carries a one-time pairing code, not a token; \
                     use nurvoicectl join instead",
                n.name
            );
            NodeTarget::from_ticket(&ticket, &[])
                .map_err(|e| anyhow::anyhow!("node {:?}: {e}", n.name))?
        }
        None => {
            let device = n
                .device
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("node {:?}: device or ticket needed", n.name))?;
            let iroh = match &n.iroh {
                Some(hex) => {
                    let id = parse_hex32(hex).ok_or_else(|| {
                        anyhow::anyhow!("node {:?}: iroh is 64 hex digits", n.name)
                    })?;
                    let addr = IrohAddr {
                        endpoint_id: id,
                        relays: n.iroh_relays.clone(),
                    };
                    Some(endpoint_addr(&addr, &[], &[])?)
                }
                None => None,
            };
            NodeTarget {
                device: DeviceId::parse(device)
                    .map_err(|e| anyhow::anyhow!("node {:?}: {e}", n.name))?,
                token: n
                    .token
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("node {:?}: token needed", n.name))?,
                urls: n.urls.clone(),
                tls_sha256: n
                    .pin
                    .as_deref()
                    .map(|p| {
                        parse_hex32(p).ok_or_else(|| {
                            anyhow::anyhow!("node {:?}: pin is 64 hex digits", n.name)
                        })
                    })
                    .transpose()?,
                iroh,
            }
        }
    };
    for url in &target.urls {
        nurvoice_net::client::parse_node_uri(url)
            .with_context(|| format!("URL of router node {:?}", n.name))?;
    }
    if target.iroh.is_none()
        && !target
            .urls
            .iter()
            .any(|url| nurvoice_net::client::TcpRoute::parse(url, target.tls_sha256).is_ok())
    {
        bail!(
            "router node {:?} needs a usable transport: pinned HTTPS, loopback HTTP or iroh",
            n.name
        );
    }
    Ok(target)
}

/// The router's nodes from the configuration.
pub fn node_entries(cfg: &Config, local: &Node) -> Result<Vec<NodeEntry>> {
    let mut out = Vec::new();
    for n in &cfg.router.nodes {
        if n.local {
            out.push(NodeEntry {
                name: n.name.clone(),
                link: Link::Local(local.clone()),
                own: true,
            });
            continue;
        }
        let target = remote_target(n)?;
        out.push(NodeEntry {
            name: n.name.clone(),
            link: Link::Remote {
                target,
                foreign_token: n.foreign_token.clone(),
            },
            own: n.own,
        });
    }
    Ok(out)
}

fn notify_config(n: &crate::config::NotifySection) -> Result<nurvoice_node::NotifyConfig> {
    let hooks = |l: &[crate::config::HookEntry]| -> Vec<(String, Option<String>)> {
        l.iter()
            .filter(|h| !h.url.trim().is_empty())
            .map(|h| (h.url.trim().to_string(), h.token.clone()))
            .collect()
    };
    #[cfg(not(feature = "apns"))]
    if n.apns.is_some() {
        anyhow::bail!("notify.apns: this build has no APNs (feature apns)");
    }
    Ok(nurvoice_node::NotifyConfig {
        webhooks: hooks(&n.webhooks)
            .into_iter()
            .map(|(url, bearer)| nurvoice_node::Webhook { url, bearer })
            .collect(),
        ntfy: hooks(&n.ntfy)
            .into_iter()
            .map(|(url, token)| nurvoice_node::Ntfy { token, ..nurvoice_node::Ntfy::new(url) })
            .collect(),
        connect_url: n.connect_url.clone().filter(|u| !u.trim().is_empty()),
        #[cfg(feature = "apns")]
        apns: n.apns.as_ref().map(|a| nurvoice_node::apns::ApnsConfig {
            key_path: a.key_path.clone(),
            key_id: a.key_id.clone(),
            team_id: a.team_id.clone(),
            topic: a.topic.clone(),
        }),
        ..Default::default()
    })
}

/// One server per data directory. The lock belongs to the open file, not to
/// its existence, so a leftover `server.lock` blocks nothing.
pub struct DataLock {
    root: std::path::PathBuf,
    _file: std::fs::File,
}

pub fn lock_data_dir(cfg: &Config) -> Result<DataLock> {
    let root = cfg.data_dir.clone();
    std::fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(root.join("server.lock"))
        .with_context(|| format!("opening server lock in {}", root.display()))?;
    match file.try_lock() {
        Ok(()) => {
            crate::swarm::finish_renewal(cfg)?;
            Ok(DataLock { root, _file: file })
        }
        Err(std::fs::TryLockError::WouldBlock) => bail!("another nurvoice-server is already using {}", root.display()),
        Err(std::fs::TryLockError::Error(e)) => Err(e).with_context(|| format!("locking {}", root.display())),
    }
}

/// Builds the server from its configuration. `p2p` is the bound iroh
/// endpoint, when there is one (routes to nodes over iroh need it).
pub fn build(cfg: &Config, p2p: Option<P2p>) -> Result<Server> {
    build_locked(cfg, p2p, lock_data_dir(cfg)?)
}

pub fn build_locked(cfg: &Config, p2p: Option<P2p>, lock: DataLock) -> Result<Server> {
    anyhow::ensure!(cfg.data_dir == lock.root, "wrong data directory lock");
    cfg.check_roles()?;
    let device = device_id(cfg)?;
    let name = cfg.name.clone().unwrap_or_else(host_name);
    let roles = proto_roles(&cfg.roles);
    let mut tokens = tokens_from(cfg)?;
    tokens.data_lock = Some(lock);
    let tokens = Arc::new(tokens);

    let mut nc = NodeConfig::new(device, name.clone(), roles);
    nc.version = nurvoice_base::VERSION.into();
    nc.local_without_token = cfg.local_without_token;
    nc.external_processor = cfg.processor.is_some();
    nc.concurrency = 1;
    if let Some(w) = &cfg.worker {
        nc.max_queued = w.max_queued;
        nc.max_upload_bytes = w.max_upload_mb << 20;
    }
    if let Some(p) = &cfg.processor {
        nc.max_queued = p.max_queued;
        nc.max_upload_bytes = p.max_upload_mb << 20;
        nc.concurrency = p.concurrency;
    }
    let push = Arc::new(nurvoice_node::PushBook::open(&cfg.data_dir.join("push.json")));
    let notifier = {
        let book = push.clone();
        nurvoice_node::Notifier::new(notify_config(&cfg.notify)?, device)?
            .on_target_gone(move |t| book.forget(t))
    };
    // seconds per client and day, nothing of the audio
    // With [cloud] a ledger that cannot be read must not start empty: that
    // would give every client a new allowance, the used-up free samples too.
    let usage_path = cfg.data_dir.join("usage.json");
    let usage = if cfg.cloud.as_ref().is_some_and(|_| takes_cloud(cfg)) {
        nurvoice_node::AudioUsage::open_checked(&usage_path)
            .map_err(|e| anyhow::anyhow!("{e}. Not starting: put a backup of usage.json back, or start again to begin with an empty ledger"))?
    } else {
        nurvoice_node::AudioUsage::open(&usage_path)
    };
    let usage = Arc::new(usage);
    let mut b = Node::builder(nc)
        .tokens(tokens.clone())
        .notifier(notifier)
        .push_book(push)
        .usage(usage)
        .speeds(Arc::new(nurvoice_node::SpeedBook::open(&cfg.data_dir.join("speeds.json"))))
        .benchmark(true);

    if let Some(c) = cfg.cloud.as_ref().filter(|_| takes_cloud(cfg)) {
        let mut cc = c.to_config_for(cfg.processor.as_ref())?;
        cc.quota_secret =
            nurvoice_node::cloud::load_or_create_quota_secret(&cfg.data_dir.join("cloud-quota.secret"))
                .context("cloud-quota.secret")?;
        log::warn!(
            "[cloud] is set: the NurVoice Connect that serves this node must set gate.cloud_mailbox to this node's bridge mailbox, otherwise uploads reach it without a grant check at Connect"
        );
        b = b.cloud(Arc::new(nurvoice_node::Cloud::new(cc)));
    }
    if cfg.has(Role::Worker) {
        b = b.transcriber(worker(cfg)?);
    }
    let needs_blobs = cfg.has(Role::Cache) || cfg.has(Role::Collection);
    let blobs = if needs_blobs {
        Some(Arc::new(FileBlobs::open(&cfg.data_dir.join("blobs"))?))
    } else {
        None
    };
    let mut collection = None;
    let mut cache = None;
    if cfg.has(Role::Collection) {
        let blobs = blobs.clone().expect("blobs");
        let c = Arc::new(Collection::open(&cfg.data_dir, device, blobs)?);
        b = b
            .sync(c.clone())
            .blobs(c.clone())
            .archive(c.clone());
        collection = Some(c);
    } else if cfg.has(Role::Cache) {
        let blobs = blobs.clone().expect("blobs");
        let d = CacheConfig::default();
        let cc = CacheConfig {
            max_bytes: cfg.cache.max_mb.map_or(d.max_bytes, |m| m << 20),
            max_age_ms: cfg
                .cache
                .max_age_days
                .map_or(d.max_age_ms, |days| days * 24 * 3600 * 1000),
            ..d
        };
        let c = Arc::new(
            Cache::open(
                Some(&cfg.data_dir.join("cache.db")),
                device,
                blobs.clone(),
                cc,
            )
            .context("opening the cache")?,
        );
        for (d, n) in tokens.own_devices() {
            c.add_member(d, &n)
                .map_err(|e| anyhow::anyhow!(e.message))?;
        }
        for s in &cfg.cache.swarm {
            let d = DeviceId::parse(s).map_err(|e| anyhow::anyhow!("cache.swarm: {e}"))?;
            c.add_member(d, "")
                .map_err(|e| anyhow::anyhow!(e.message))?;
        }
        for id in tokens.revoked.iter() {
            c.remove_member(id, nurvoice_sync::now_ms()).map_err(|e| anyhow::anyhow!(e.message))?;
        }
        b = b.sync(Arc::new(CacheSync(c.clone()))).blobs(blobs);
        cache = Some(c);
    }
    if let Some(clients) = &tokens.paired
        && let Some(swarm) = crate::swarm::Swarm::open(cfg, device, &name, cache.clone())?
    {
        b = b.devices(swarm.book.clone());
        clients.swarm.set(swarm).map_err(|_| anyhow::anyhow!("duplicate device book"))?;
    }
    let node = b.build();
    // a tester taken out of the table leaves nothing behind: its jobs end,
    // its results, push targets and the day's count go
    let forget = node.client_forgetter();
    tokens.on_tester_gone(move |id| forget(id, true));
    tokens.refresh();
    let gate = Gate {
        tokens: tokens.clone(),
        local_without_token: cfg.local_without_token,
    };
    // Disable both join and dynamic reload when only the local queue can
    // enforce the configured limits. A later file edit must not bypass them.
    let joined = cfg
        .limited_client()
        .is_none()
        .then(|| cfg.data_dir.join(crate::pairing::JOINED));
    let router = if cfg.has(Role::Router) {
        let entries = node_entries(cfg, &node)?;
        let selector = Selector::new(Client::new(p2p));
        let mut router = Router::new(router_config(cfg), entries, selector, gate.clone()).with_revoked(tokens.revoked.clone());
        if let Some(swarm) = tokens.paired.as_ref().and_then(|clients| clients.swarm.get()) {
            router = router.with_devices(swarm.book.clone());
        }
        Some(match &joined {
            Some(path) => router.with_joined(path.clone()),
            None => router,
        })
    } else {
        None
    };
    let mut app = compose(&node, router.as_ref(), cache.as_ref(), gate.clone(), tokens.clone());
    if let Some(clients) = &tokens.paired {
        if let Some(swarm) = clients.swarm.get() {
            let forget = node.client_forgetter();
            let bound: Vec<_> = cfg.tokens.iter().filter_map(|t| {
                Some((DeviceId::parse(t.device.as_deref()?).ok()?, t.client.clone()))
            }).collect();
            swarm.on_revoke(forget.clone(), move |id| {
                for (_, client) in bound.iter().filter(|(d, _)| *d == id) { forget(client, true); }
            });
        }
        let mut ticket = ticket_for_token(cfg, String::new(), None)?;
        ticket.bridge_key = None;
        app = app.merge(crate::pairing::routes(
            gate, clients.clone(), ticket, cfg.listen.https, joined.filter(|_| cfg.has(Role::Router)),
        ));
    }
    Ok(Server {
        device,
        name,
        roles,
        node,
        router,
        cache,
        collection,
        tokens,
        app,
    })
}

#[cfg(feature = "worker")]
fn worker(cfg: &Config) -> Result<Arc<dyn nurvoice_node::Transcriber>> {
    use crate::worker::{AsrWorker, WorkerConfig};
    if let Some(p) = &cfg.processor {
        use crate::processor::{ProcessorConfig, ProcessorWorker};
        let worker = ProcessorWorker::new(ProcessorConfig {
            settings: p.settings(),
            ffmpeg: Some(p.ffmpeg.trim()).filter(|s| !s.is_empty()).map(Into::into),
            language: p.language.clone(),
            max_request_bytes: p.max_request_mb.saturating_mul(1024 * 1024),
        })
        .map_err(|e| anyhow::anyhow!("[processor]: {e}"))?;
        log::info!("transcribing through the processor {:?} ({})", p.name(), p.model);
        return Ok(Arc::new(worker));
    }
    let w = cfg.worker.as_ref().expect("checked");
    let asr = match &w.asr {
        Some(p) => p.clone(),
        None => find_asr()?,
    };
    let model_name = w.model_name.clone().unwrap_or_else(|| {
        w.model
            .file_stem()
            .map_or_else(|| "model".into(), |s| s.to_string_lossy().into_owned())
    });
    Ok(Arc::new(AsrWorker::new(WorkerConfig {
        asr_exe: asr,
        model: w.model.clone(),
        engine: w.engine.clone(),
        gpu: w.gpu,
        gpu_wait: w.gpu_wait,
        gpu_min_free_vram_mb: w.gpu_min_free_vram_mb,
        model_name,
        unload_after: Duration::from_secs(w.unload_after_secs),
        ffmpeg: Some(w.ffmpeg.trim())
            .filter(|s| !s.is_empty())
            .map(Into::into),
        beam_size: w.beam_size,
        threads: w.threads,
        vad_model: w.vad_model.clone(),
        language: w.language.clone(),
    })))
}

#[cfg(not(feature = "worker"))]
fn worker(_cfg: &Config) -> Result<Arc<dyn nurvoice_node::Transcriber>> {
    bail!("this build has no worker role (feature \"worker\")")
}

/// `nurvoice-asr-<variant>` next to this program, best variant first.
#[cfg(feature = "worker")]
fn find_asr() -> Result<std::path::PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().unwrap_or(std::path::Path::new("."));
    for name in [
        "nurvoice-asr-cuda",
        "nurvoice-asr-vulkan",
        "nurvoice-asr-cpu",
        "nurvoice-asr",
    ] {
        let p = dir.join(name);
        if p.is_file() {
            return Ok(p);
        }
    }
    bail!("no nurvoice-asr next to {}; set worker.asr", exe.display())
}

#[derive(Clone)]
struct HealthState {
    node: Node,
    router: Option<Router>,
    gate: Gate,
}

#[derive(Clone)]
struct CacheState {
    cache: Arc<Cache>,
    gate: Gate,
    tokens: Arc<ConfigTokens>,
}

impl FromRef<CacheState> for Gate {
    fn from_ref(s: &CacheState) -> Gate {
        s.gate.clone()
    }
}

/// The routes of all roles in one router (see the module comment).
pub fn compose(
    node: &Node,
    router: Option<&Router>,
    cache: Option<&Arc<Cache>>,
    gate: Gate,
    tokens: Arc<ConfigTokens>,
) -> axum::Router {
    let mut app = axum::Router::new().route(
        HEALTH,
        get(health).with_state(HealthState {
            node: node.clone(),
            router: router.cloned(),
            gate: gate.clone(),
        }),
    );
    if let Some(r) = router {
        app = app.merge(r.routes(node));
    }
    let gate_for_blobs = gate.clone();
    if let Some(c) = cache {
        let st = CacheState {
            cache: c.clone(),
            gate,
            tokens,
        };
        app = app.merge(
            axum::Router::new()
                .route(SWARM, get(swarm_status))
                .route(
                    &format!("{SWARM_PREFIX}{{device}}"),
                    axum::routing::delete(swarm_remove),
                )
                .with_state(st),
        );
    }
    let app = app.fallback_service(node.router());
    match cache {
        Some(c) => app.layer(from_fn_with_state(
            BlobWatch {
                cache: c.clone(),
                gate: gate_for_blobs,
            },
            watch_blobs,
        )),
        None => app,
    }
}

async fn health(State(s): State<HealthState>, parts: Parts) -> Json<Health> {
    let caller = authenticate(
        &*s.gate.tokens,
        s.gate.local_without_token,
        parts.extensions.get::<Peer>(),
        &parts.headers,
    );
    let full = caller.is_ok();
    // The PCs behind the router are the owner's business: a shared
    // device sees the router's own health, not its hosts.
    let own = caller.as_ref().is_ok_and(|c| c.own());
    let mut h = s.node.health();
    h.own = caller.ok().and_then(|c| c.client().map(|client| client.own));
    if let Some(r) = &s.router {
        h.queue_len += r.active();
        if own {
            h.hosts = r.hosts().await;
            h.no_external = Some(r.has_place_inside());
        }
    }
    Json(if !full {
        h.public()
    } else if own {
        h
    } else {
        h.for_shared_client()
    })
}

async fn swarm_status(
    State(s): State<CacheState>,
    Who(caller): Who,
) -> Result<Json<SwarmStatus>, Failure> {
    if !caller.own() {
        return Err(Failure::new(
            ErrorCode::Forbidden,
            "only own devices see the swarm",
        ));
    }
    let c = s.cache.clone();
    Ok(Json(blocking(|| c.status())))
}

async fn swarm_remove(
    State(s): State<CacheState>,
    Who(caller): Who,
    UrlPath(device): UrlPath<String>,
) -> Result<Json<SwarmStatus>, Failure> {
    let admin = match &caller {
        Caller::Local => true,
        Caller::Client(c) => c.own && s.tokens.is_admin(&c.id),
    };
    if !admin {
        return Err(Failure::new(
            ErrorCode::Forbidden,
            "only an admin may change the swarm",
        ));
    }
    let device = DeviceId::parse(&device)
        .map_err(|_| Failure::new(ErrorCode::BadRequest, "invalid device id"))?;
    let c = s.cache.clone();
    let removed = if let Some(swarm) = s.tokens.paired.as_ref().and_then(|clients| clients.swarm.get())
        && swarm.book.live_record(&device).is_some()
    {
        // A cache admin may not remove a device from the whole list, and
        // dropping only the cache member must not look like it did.
        if !matches!(caller, Caller::Local) {
            return Err(Failure::new(ErrorCode::Forbidden, "paired devices require the local socket"));
        }
        blocking(|| swarm.book.remove_other(device))?;
        true
    } else {
        blocking(|| c.remove_member(&device, nurvoice_sync::now_ms()))?
    };
    if !removed {
        return Err(Failure::new(ErrorCode::NotFound, "device not in the swarm"));
    }
    log::info!("cache: device {device} removed from the swarm");
    Ok(Json(blocking(|| c.status())))
}

#[derive(Clone)]
struct BlobWatch {
    cache: Arc<Cache>,
    gate: Gate,
}

/// The device a blob request counts for: the one paired with the token.
/// A token without a paired device counts for none, whatever the header
/// says; only a local caller may name one. A header that names another
/// device than the token's is refused.
fn blob_device(gate: &Gate, parts: &Request) -> Result<Option<DeviceId>, Failure> {
    let named = parts
        .headers()
        .get(DEVICE_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| DeviceId::parse(v.trim()).ok());
    let caller = authenticate(
        &*gate.tokens,
        gate.local_without_token,
        parts.extensions().get::<Peer>(),
        parts.headers(),
    );
    match caller {
        // the node answers the request itself with 401
        Err(_) => Ok(None),
        Ok(Caller::Local) => Ok(named),
        Ok(Caller::Client(c)) => match (c.device, named) {
            (Some(paired), Some(n)) if n != paired => Err(Failure::new(
                ErrorCode::Forbidden,
                "this token belongs to another device",
            )),
            (paired, _) => Ok(paired),
        },
    }
}

/// Learns which device holds which blob: a complete upload, and a download
/// that went to the end of the blob.
async fn watch_blobs(State(w): State<BlobWatch>, req: Request, next: Next) -> Response {
    let hash = req
        .uri()
        .path()
        .strip_prefix(BLOBS_PREFIX)
        .and_then(|h| BlobHash::parse(h).ok());
    let Some(hash) = hash else {
        return next.run(req).await;
    };
    let device = match blob_device(&w.gate, &req) {
        Ok(d) => d,
        Err(f) => return axum::response::IntoResponse::into_response(f),
    };
    let cache = w.cache;
    let method = req.method().clone();
    let to_end = req
        .headers()
        .get(RANGE)
        .is_none_or(|r| r.to_str().is_ok_and(|s| s.trim_end().ends_with('-')));
    let resp = next.run(req).await;
    if !resp.status().is_success() {
        return resp;
    }
    let now = nurvoice_sync::now_ms();
    if method == Method::PUT {
        let c = cache.clone();
        let r = blocking(move || {
            c.blob_written(now)?;
            match device {
                Some(d) if c.blobs().is_complete(&hash) => c.blob_held(&hash, d, now),
                _ => Ok(()),
            }
        });
        if let Err(e) = r {
            log::warn!("cache after upload of {hash}: {}", e.message);
        }
        return resp;
    }
    match (method, device) {
        (Method::GET, Some(d)) if to_end => {
            let left = resp
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok());
            resp.map(|b| {
                Body::new(OnEnd {
                    inner: b,
                    left,
                    done: Some(Box::new(move || {
                        let r = blocking(|| cache.blob_held(&hash, d, nurvoice_sync::now_ms()));
                        if let Err(e) = r {
                            log::warn!("cache after download of {hash}: {}", e.message);
                        }
                    })),
                })
            })
        }
        _ => resp,
    }
}

/// A response body that calls `done` once it was sent to the end.
struct OnEnd {
    inner: Body,
    /// Bytes still to send when the length is known: hyper stops polling
    /// a body of known length after its last byte.
    left: Option<u64>,
    done: Option<Box<dyn FnOnce() + Send>>,
}

impl HttpBody for OnEnd {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.inner).poll_frame(cx);
        let ended = match &r {
            Poll::Ready(None) => true,
            Poll::Ready(Some(Ok(frame))) => {
                if let (Some(left), Some(data)) = (&mut this.left, frame.data_ref()) {
                    *left = left.saturating_sub(data.len() as u64);
                }
                this.left == Some(0) || this.inner.is_end_stream()
            }
            _ => false,
        };
        if ended && let Some(f) = this.done.take() {
            f();
        }
        r
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// A pairing ticket for `client` (its token must be in the configuration
/// as plain text), see [`ticket_for_token`].
pub fn ticket(cfg: &Config, client: &str, iroh: Option<IrohAddr>) -> Result<PairingTicket> {
    let t = cfg
        .tokens
        .iter()
        .find(|t| t.client == client)
        .ok_or_else(|| anyhow::anyhow!("no client {client:?} in [[tokens]]"))?;
    let token = t.token.clone().ok_or_else(|| {
        anyhow::anyhow!("client {client:?} has only token_sha256; the ticket needs the token")
    })?;
    ticket_for_token(cfg, token, iroh)
}

/// A pairing ticket of this server that carries `token`. Addresses:
/// `listen.public_urls`; TLS pin, iroh id and bridge key from the files in
/// the data directory.
pub fn ticket_for_token(
    cfg: &Config,
    token: String,
    iroh: Option<IrohAddr>,
) -> Result<PairingTicket> {
    let tls_sha256 = match cfg.listen.https {
        Some(_) => Some(
            nurvoice_net::tls::NodeCert::load_or_create(&cfg.data_dir, &cfg.listen.tls_names)?
                .fingerprint(),
        ),
        None => None,
    };
    Ok(PairingTicket {
        device: device_id(cfg)?,
        name: cfg.name.clone().unwrap_or_else(host_name),
        roles: proto_roles(&cfg.roles),
        addrs: cfg.listen.public_urls.clone(),
        token,
        pairing_code: None,
        tls_sha256,
        iroh,
        device_key: None,
        bridge_key: match cfg.bridge_url() {
            Some(_) => Some(
                nurvoice_node::bridge::worker::load_or_create_key(&cfg.bridge_key_path())?.public(),
            ),
            None => None,
        },
        connect_url: cfg
            .notify
            .connect_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(str::to_string),
    })
}

/// Binds the Unix socket at `path` for its owner only (`0600`): whoever
/// connects there counts as the local user without a token. The socket is
/// bound inside a private directory, gets its mode, and is then moved into
/// place, so it is at no moment open to others, whatever the umask. Only a
/// socket an earlier run left behind is replaced, never another file.
#[cfg(unix)]
fn bind_unix(path: &std::path::Path) -> Result<tokio::net::UnixListener> {
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_socket() => {}
        Ok(_) => bail!("the path exists and is not a socket"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => std::path::Path::new("."),
    };
    let Some(name) = path.file_name() else {
        bail!("the path names no file");
    };
    let private = dir.join(format!(
        ".{}.{}.bind",
        name.to_string_lossy(),
        std::process::id()
    ));
    // left by a run that died in between; a link there is removed, not followed
    let _ = std::fs::remove_dir_all(&private);
    std::fs::DirBuilder::new().mode(0o700).create(&private)?;
    let sock = private.join("s");
    let bound = tokio::net::UnixListener::bind(&sock).and_then(|l| {
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(&sock, path)?;
        Ok(l)
    });
    let _ = std::fs::remove_dir_all(&private);
    Ok(bound?)
}

/// The socket listeners of `[listen]`, bound (iroh is bound elsewhere).
pub struct Listeners {
    pub http: Option<tokio::net::TcpListener>,
    pub https: Option<(tokio::net::TcpListener, nurvoice_net::tls::NodeCert)>,
    #[cfg(unix)]
    pub unix: Option<tokio::net::UnixListener>,
}

/// Binds what `[listen]` names; an address in use fails here, at start.
pub async fn listen(cfg: &Config) -> Result<Listeners> {
    let mut out = Listeners {
        http: None,
        https: None,
        #[cfg(unix)]
        unix: None,
    };
    if let Some(addr) = cfg.listen.http {
        if !addr.ip().is_loopback() {
            // allowed by listen.http_on_network (Config::check)
            log::warn!("listen.http {addr} is not loopback: tokens and audio travel unencrypted there");
        }
        let l = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("listen.http {addr}"))?;
        log::info!("HTTP on {}", l.local_addr()?);
        out.http = Some(l);
    }
    if let Some(addr) = cfg.listen.https {
        let cert =
            nurvoice_net::tls::NodeCert::load_or_create(&cfg.data_dir, &cfg.listen.tls_names)?;
        let l = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("listen.https {addr}"))?;
        log::info!(
            "HTTPS on {}, certificate {}",
            l.local_addr()?,
            nurvoice_proto::pairing::fingerprint_hex(&cert.fingerprint())
        );
        out.https = Some((l, cert));
    }
    #[cfg(unix)]
    if let Some(path) = cfg.listen.unix_path() {
        let l = bind_unix(path).with_context(|| format!("listen.unix {}", path.display()))?;
        log::info!("Unix socket {}", path.display());
        out.unix = Some(l);
    }
    Ok(out)
}
