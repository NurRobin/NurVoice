//! Gateway pairing: outbound credentials are private, inbound ones are hashes.
//! Only a code issued with `own` takes a device into the list.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use axum::Json;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRef, FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::routing::{delete, get, patch, post};
use nurvoice_base::ipc::PairingInfo;
use nurvoice_net::client::{Client, Route, TcpRoute};
use nurvoice_net::keys::write_private;
use nurvoice_net::route::{NodeTarget, Selector};
use nurvoice_node::{Caller, ClientInfo, Failure, redeem::RedeemGate};
use nurvoice_proto::api::{ErrorCode, Roles};
use nurvoice_proto::endpoints::PAIR_REDEEM;
use nurvoice_proto::pairing::{PairingTicket, REDEEM_REPEAT_SECS, RedeemAnswer, RedeemRequest};
use nurvoice_proto::swarm::{DEVICES, DEVICES_REFRESH, Devices, Rules, RulesPatch, SyncState, rules_path};
use nurvoice_proto::sync::{BlobHash, DeviceId};
use serde::{Deserialize, Serialize};

use crate::router::{Gate, Link, NodeEntry, Who};
use crate::testers::{lock, new_token, unix_now};
use crate::tokens::{Stamp, stamp};

pub(crate) const JOINED: &str = "joined.toml";

fn load<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match std::fs::read_to_string(path) {
        // A TOML diagnostic can quote a line containing a bearer token.
        Ok(data) => {
            toml::from_str(&data).map_err(|_| anyhow::anyhow!("invalid {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Joined {
    nodes: Vec<Destination>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pending: BTreeMap<BlobHash, Attempt>,
}

impl Joined {
    fn preflight(&mut self, key: BlobHash, now: u64) -> Result<String> {
        use std::collections::btree_map::Entry;
        // The peer starts its window at redemption, not at the first dial.
        self.pending
            .retain(|k, a| *k == key || now.saturating_sub(a.started) <= REDEEM_REPEAT_SECS);
        let attempt = match self.pending.entry(key) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(Attempt {
                secret: BlobHash::of(new_token()?.as_bytes()).to_string(),
                started: now,
            }),
        };
        attempt.started = now;
        Ok(attempt.secret.clone())
    }
}

#[derive(Serialize, Deserialize)]
struct Attempt {
    secret: String,
    started: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Destination {
    name: String,
    device: DeviceId,
    urls: Vec<String>,
    pin: Option<BlobHash>,
    token: String,
}

fn retain_pinned(urls: &mut Vec<String>, pin: Option<[u8; 32]>) {
    urls.retain(|url| TcpRoute::parse(url, pin).is_ok_and(|r| r.tls && r.pin.is_some()));
}

pub(crate) fn entries(path: &Path) -> Result<Vec<NodeEntry>> {
    let joined: Joined = load(path)?;
    Ok(joined
        .nodes
        .into_iter()
        .filter_map(|mut n| {
            let pin = n.pin?.0;
            retain_pinned(&mut n.urls, Some(pin));
            if n.urls.is_empty() {
                return None;
            }
            Some(NodeEntry {
                name: n.name,
                link: Link::Remote {
                    target: NodeTarget {
                        device: n.device,
                        token: n.token,
                        urls: n.urls,
                        tls_sha256: Some(pin),
                        iroh: None,
                    },
                    foreign_token: None,
                },
                own: false,
            })
        })
        .collect())
}

async fn join_node(path: &Path, me: DeviceId, text: &str) -> Result<()> {
    let mut ticket: PairingTicket = text.trim().parse()?;
    ensure!(
        ticket.device != me && ticket.roles.contains(Roles::COMPUTE),
        "expected a ticket from another machine with the compute role"
    );
    let code = ticket
        .pairing_code
        .as_deref()
        .context("expected a one-time pairing code")?;
    ensure!(
        ticket.tls_sha256.is_some(),
        "join needs a pinned HTTPS ticket"
    );
    ticket.iroh = None;
    let mut target = NodeTarget::from_ticket(&ticket, &[])?;
    retain_pinned(&mut target.urls, target.tls_sha256);
    let selector = Selector::new(Client::new(None));
    let lan = nurvoice_net::discovery::browse_async(Duration::from_secs(3), Some(ticket.device))
        .await
        .unwrap_or_default();
    ensure!(
        !selector.candidates(&target, &lan).0.is_empty(),
        "no pinned HTTPS route to this PC"
    );
    let key = BlobHash::of(ticket.encode().as_bytes());
    let path = path.to_owned();
    let (guard, mut joined, attempt, path) = tokio::task::spawn_blocking(move || {
        let guard = lock(&path)?;
        let mut joined: Joined = load(&path)?;
        let attempt = joined.preflight(key, unix_now())?;
        // Preflight the actual atomic replacement and persist the retry secret
        // before spending the code. A successful save removes it atomically.
        write_private(&path, toml::to_string(&joined)?.as_bytes())
            .context("cannot write joined.toml; pairing code not sent")?;
        Ok::<_, anyhow::Error>((guard, joined, attempt, path))
    })
    .await??;
    let result = selector.redeem_as(&target, code, &attempt, &lan).await?;
    if result.own != Some(false) {
        let reason = if result.own == Some(true) {
            "The PC replaced the pairing for NAME with an own pairing. Any previous token for NAME is now invalid."
        } else {
            "The PC did not confirm a foreign pairing. Any previous token for NAME may now be invalid."
        };
        anyhow::bail!(
            "{reason} On the PC run `nurvoicectl unpair NAME`, then `nurvoicectl pair NAME foreign`. Replace NAME with the client name used to issue this ticket."
        );
    }
    let Route::Tcp(route) = result.route else {
        anyhow::bail!("a gateway needs a direct route")
    };
    ensure!(route.tls && route.pin.is_some(), "join needs pinned HTTPS");
    let url = route.url();
    target.urls.retain(|u| u != &url);
    target.urls.insert(0, url);
    let dest = Destination {
        name: ticket.name,
        device: target.device,
        urls: target.urls,
        pin: target.tls_sha256.map(BlobHash),
        token: result.token,
    };
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        joined.pending.remove(&key);
        joined.nodes.retain(|n| n.device != dest.device);
        joined.nodes.push(dest);
        write_private(&path, toml::to_string(&joined)?.as_bytes())?;
        Ok::<_, anyhow::Error>(())
    }).await?.context("could not save the pairing; retry the same ticket within 10 minutes, otherwise request a new code")
}

struct Offer {
    own: bool,
    name: String,
    until: u64,
    // Only the original attempt may recover a lost answer, by rotating its token.
    redeemed: Option<(BlobHash, BlobHash)>,
}

#[derive(Default)]
struct Book {
    offers: HashMap<BlobHash, Offer>,
    tokens: BTreeMap<String, BlobHash>,
    seen: Option<Stamp>,
}

pub(crate) struct Clients {
    pub swarm: std::sync::OnceLock<crate::swarm::Swarm>,
    path: PathBuf,
    book: Mutex<Book>,
}

impl Clients {
    pub fn new(dir: &Path) -> Self {
        Self {
            swarm: Default::default(),
            path: dir.join("clients.toml"),
            book: Mutex::default(),
        }
    }

    fn refresh(&self, book: &mut Book) -> Result<()> {
        let current = stamp(&self.path);
        if book.seen != Some(current) {
            book.tokens = load(&self.path)?;
            book.seen = Some(current);
        }
        Ok(())
    }

    pub fn find(&self, proves: &mut dyn FnMut(&[u8; 32]) -> bool) -> Option<ClientInfo> {
        let mut book = self.book.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(client) = self.swarm.get().and_then(|swarm| swarm.find(proves)) {
            return Some(client);
        }
        self.refresh(&mut book).ok()?;
        // A replacement must not inherit the previous client's jobs.
        book.tokens
            .values()
            .find(|h| proves(&h.0))
            .map(|h| ClientInfo::foreign(format!("paired-{}", &h.to_string()[..32])))
    }

    fn offer(&self, name: &str, until: u64, own: bool) -> Result<String> {
        let code = new_token()?;
        let mut book = self.book.lock().unwrap_or_else(|p| p.into_inner());
        let now = unix_now();
        book.offers.retain(|_, o| o.until > now && o.name != name);
        book.offers.insert(
            BlobHash::of(code.as_bytes()),
            Offer {
                own,
                name: name.into(),
                until,
                redeemed: None,
            },
        );
        Ok(code)
    }

    fn redeem(&self, req: RedeemRequest, now: u64) -> Result<Option<RedeemAnswer>> {
        if let (Some(swarm), Some(proof)) = (self.swarm.get(), req.proof.as_ref())
            && swarm.book.is_removed(&proof.device)
            && proof.verify(swarm.book.device(), &req.code)
        {
            return Ok(None);
        }
        let hash = BlobHash::of(req.code.trim().as_bytes());
        let attempt = req
            .attempt
            .as_deref()
            .map(str::trim)
            .filter(|s| s.len() >= 32)
            .map(|s| BlobHash::of(s.as_bytes()));
        let mut book = self.book.lock().unwrap_or_else(|p| p.into_inner());
        let token = new_token()?;
        let next = BlobHash::of(token.as_bytes());
        let Some(offer) = book.offers.get(&hash) else {
            if let (Some(swarm), Some(proof)) = (self.swarm.get(), req.proof.as_ref())
                && swarm.introduced(proof, &req.code)
                && swarm.bind("device", proof, &req.code, None, next)?
            {
                return Ok(Some(RedeemAnswer {
                    token,
                    own: Some(true),
                    issuer: swarm.book.issuer_proof(proof),
                }));
            }
            return Ok(None);
        };
        if offer.until <= now || offer.redeemed.is_some_and(|(id, _)| Some(id) != attempt) {
            return Ok(None);
        }
        let own = offer.own;
        let previous = offer.redeemed.map(|(_, h)| h);
        let name = offer.name.clone();
        if own {
            let (Some(swarm), Some(proof)) = (self.swarm.get(), req.proof.as_ref()) else {
                return Ok(None);
            };
            if !swarm.bind(&name, proof, &req.code, previous, next)? {
                return Ok(None);
            }
        } else {
            let _guard = lock(&self.path)?;
            self.refresh(&mut book)?;
            if previous.is_some_and(|h| book.tokens.get(&name) != Some(&h)) {
                return Ok(None);
            }
            let mut updated = book.tokens.clone();
            updated.insert(name, next);
            write_private(&self.path, toml::to_string(&updated)?.as_bytes())?;
            book.tokens = updated;
            book.seen = None;
        }
        let offers = &mut book.offers;
        let offer = offers.get_mut(&hash).expect("checked under the same lock");
        if let Some(id) = attempt {
            if offer.redeemed.is_none() {
                offer.until = now + REDEEM_REPEAT_SECS;
            }
            offer.redeemed = Some((id, next));
        } else {
            offers.remove(&hash);
        }
        Ok(Some(RedeemAnswer {
            token,
            own: Some(own),
            issuer: req
                .proof
                .as_ref()
                .filter(|_| own)
                .and_then(|p| self.swarm.get()?.book.issuer_proof(p)),
        }))
    }
}

struct Pairing {
    gate: Gate,
    guard: RedeemGate,
    clients: Arc<Clients>,
    ticket: PairingTicket,
    https: Option<std::net::SocketAddr>,
    joined: Option<PathBuf>,
    joining: tokio::sync::Mutex<()>,
}

impl FromRef<Arc<Pairing>> for Gate {
    fn from_ref(state: &Arc<Pairing>) -> Self {
        state.gate.clone()
    }
}

pub(crate) fn routes(
    gate: Gate,
    clients: Arc<Clients>,
    ticket: PairingTicket,
    https: Option<std::net::SocketAddr>,
    joined: Option<PathBuf>,
) -> axum::Router {
    axum::Router::new()
        .route(DEVICES, get(devices))
        .route(DEVICES_REFRESH, post(devices))
        .route(&rules_path("{device}"), patch(set_rules))
        .route("/local/v1/devices/renew", post(renew_device))
        .route("/local/v1/devices/{device}", delete(remove_device))
        .route("/local/v1/join", post(join))
        .route("/local/v1/pair", post(pair))
        .route(PAIR_REDEEM, post(redeem))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(Arc::new(Pairing {
            gate,
            clients,
            ticket,
            https,
            joined,
            guard: RedeemGate::default(),
            joining: tokio::sync::Mutex::new(()),
        }))
}

struct Local;

impl FromRequestParts<Arc<Pairing>> for Local {
    type Rejection = Failure;

    async fn from_request_parts(parts: &mut Parts, s: &Arc<Pairing>) -> Result<Self, Failure> {
        match Who::from_request_parts(parts, s).await? {
            Who(Caller::Local) => Ok(Self),
            _ => Err(Failure::new(
                ErrorCode::Forbidden,
                "requires the local socket",
            )),
        }
    }
}

fn device_book(s: &Pairing) -> Result<&nurvoice_node::DeviceBook, Failure> {
    s.clients
        .swarm
        .get()
        .map(|swarm| swarm.book.as_ref())
        .ok_or_else(|| Failure::new(ErrorCode::NotFound, "no device list"))
}

/// Also the answer to a refresh: a pairing gives a server no way back to the
/// device, so there is nobody it could ask.
async fn devices(State(s): State<Arc<Pairing>>, _: Local) -> Result<Json<Devices>, Failure> {
    Ok(Json(Devices {
        devices: device_book(&s)?.view(),
        sync: SyncState::default(),
    }))
}

async fn set_rules(
    State(s): State<Arc<Pairing>>,
    _: Local,
    axum::extract::Path(device): axum::extract::Path<String>,
    body: Bytes,
) -> Result<Json<Rules>, Failure> {
    let device = DeviceId::parse(&device)
        .map_err(|_| Failure::new(ErrorCode::BadRequest, "invalid device id"))?;
    let patch: RulesPatch = serde_json::from_slice(&body)
        .map_err(|e| Failure::new(ErrorCode::BadRequest, format!("invalid rules: {e}")))?;
    Ok(Json(device_book(&s)?.set_rules(device, patch)?))
}

async fn renew_device(
    State(s): State<Arc<Pairing>>,
    _: Local,
    Json(request): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, Failure> {
    if request != serde_json::json!({"confirm":true}) {
        return Err(Failure::new(
            ErrorCode::BadRequest,
            "renewal requires explicit local confirmation",
        ));
    }
    let swarm = s
        .clients
        .swarm
        .get()
        .ok_or_else(|| Failure::new(ErrorCode::NotFound, "no device list"))?;
    crate::blobs::blocking(|| swarm.request_renewal()).map_err(internal)?;
    Ok(Json(serde_json::json!({"restart_required":true})))
}

async fn remove_device(
    State(s): State<Arc<Pairing>>,
    _: Local,
    axum::extract::Path(device): axum::extract::Path<String>,
) -> Result<Json<serde_json::Value>, Failure> {
    let device = DeviceId::parse(&device)
        .map_err(|_| Failure::new(ErrorCode::BadRequest, "invalid device id"))?;
    let book = device_book(&s)?;
    crate::blobs::blocking(|| book.remove_other(device))?;
    Ok(Json(serde_json::json!({"listed":true, "told":0})))
}

#[derive(Deserialize)]
struct Join {
    ticket: String,
}

async fn join(
    State(s): State<Arc<Pairing>>,
    _: Local,
    Json(req): Json<Join>,
) -> Result<(), Failure> {
    let path = s.joined.as_deref().ok_or_else(|| {
        Failure::new(
            ErrorCode::Forbidden,
            "cannot join a PC on a non-router or while client limits require local routing; no ticket was redeemed",
        )
    })?;
    // Queue local commands without filling the blocking pool with file-lock waiters.
    let _joining = s.joining.lock().await;
    join_node(path, s.ticket.device, &req.ticket)
        .await
        .map_err(|e| Failure::new(ErrorCode::BadRequest, e.to_string()))
}

#[derive(Deserialize)]
struct Pair {
    #[serde(default)]
    own: bool,
    name: String,
    valid_for_secs: Option<u64>,
}

async fn pair(
    State(s): State<Arc<Pairing>>,
    _: Local,
    Json(req): Json<Pair>,
) -> Result<Json<PairingInfo>, Failure> {
    let name = req.name.trim();
    if req.own
        && (name.len() > nurvoice_proto::devices::MAX_NAME
            || s.clients
                .swarm
                .get()
                .is_none_or(|swarm| swarm.book.removed_self()))
    {
        return Err(Failure::new(
            ErrorCode::BadRequest,
            "cannot issue this device code",
        ));
    }
    let valid_for_secs = req.valid_for_secs.unwrap_or(600);
    if name.is_empty()
        || name.len() > 128
        || name.chars().any(char::is_control)
        || !(1..=86400).contains(&valid_for_secs)
    {
        return Err(Failure::new(
            ErrorCode::BadRequest,
            "invalid client name or ticket lifetime",
        ));
    }
    let mut ticket = s.ticket.clone();
    if ticket.addrs.is_empty()
        && let Some(addr) = s.https
    {
        ticket.addrs = nurvoice_net::discovery::InterfaceFilter::default()
            .lan_addrs(&[addr])
            .into_iter()
            .map(|a| format!("https://{a}"))
            .collect();
    }
    if req.own {
        retain_pinned(&mut ticket.addrs, ticket.tls_sha256);
    } else {
        ticket
            .addrs
            .retain(|url| TcpRoute::parse(url, ticket.tls_sha256).is_ok());
    }
    if ticket.addrs.is_empty() {
        return Err(Failure::new(
            ErrorCode::BadRequest,
            "no usable client route; configure [listen] https or public_urls",
        ));
    }
    let expires_at = unix_now() + valid_for_secs;
    if req.own {
        ticket.device_key = s.clients.swarm.get().and_then(|swarm| swarm.device_key());
    }
    ticket.pairing_code = Some(
        s.clients
            .offer(name, expires_at, req.own)
            .map_err(internal)?,
    );
    Ok(Json(PairingInfo {
        uri: ticket.to_uri(),
        code: ticket.encode(),
        node: ticket.name,
        client: name.into(),
        expires_at: expires_at as i64,
        valid_for_secs,
    }))
}

fn internal(e: impl std::fmt::Display) -> Failure {
    log::error!("pairing: {e}");
    Failure::new(ErrorCode::Internal, "could not update pairing")
}

async fn redeem(
    State(s): State<Arc<Pairing>>,
    req: Request,
) -> Result<Json<RedeemAnswer>, Failure> {
    let req = s.guard.read(req).await?;
    tokio::task::spawn_blocking(move || s.clients.redeem(req, unix_now()))
        .await
        .map_err(internal)?
        .map_err(internal)?
        .map(Json)
        .ok_or_else(|| Failure::new(ErrorCode::Forbidden, "invalid or expired pairing code, or device removed; a removed device needs a new identity before pairing again"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_redemption_keeps_its_attempt_for_the_full_retry_window() {
        let mut joined = Joined::default();
        let key = BlobHash::of(b"ticket");
        let other = BlobHash::of(b"other");
        let first = joined.preflight(key, 0).unwrap();
        assert_eq!(joined.preflight(key, 595).unwrap(), first);
        assert_eq!(joined.pending[&key].started, 595);
        // The last save failed. Another pairing triggers cleanup before retry.
        joined.preflight(other, 601).unwrap();
        let mut reloaded: Joined = toml::from_str(&toml::to_string(&joined).unwrap()).unwrap();
        assert_eq!(reloaded.preflight(key, 602).unwrap(), first);
    }

    #[tokio::test]
    async fn mixed_ticket_only_uses_tls_and_a_failed_save_can_be_retried() {
        use http_body_util::BodyExt;
        use nurvoice_net::server::{serve_tcp, serve_tls};
        use nurvoice_net::tls::NodeCert;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(JOINED);
        let temp = dir.path().join("joined.toml.tmp");
        let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tls = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cert = NodeCert::generate(&[]).unwrap();
        let url = format!("https://{}", tls.local_addr().unwrap());
        let plain = format!("http://{}", http.local_addr().unwrap());
        let ticket = PairingTicket {
            name: "PC".into(),
            device: DeviceId::new(),
            roles: Roles::COMPUTE,
            addrs: vec![plain.clone(), url.clone()],
            tls_sha256: Some(cert.fingerprint()),
            pairing_code: Some("one-time-code".into()),
            token: String::new(),
            device_key: None,
            bridge_key: None,
            connect_url: None,
            iroh: None,
        };
        let me = DeviceId::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let trap = tokio::spawn(serve_tcp(http, move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            async { hyper::Response::new(nurvoice_net::empty()) }
        }));
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let seen = attempts.clone();
        let lockfile = dir.path().join("joined.toml.lock");
        let block_save = temp.clone();
        let server = tokio::spawn(serve_tls(
            tls,
            cert.acceptor().unwrap(),
            move |r: hyper::Request<hyper::body::Incoming>| {
                let (seen, lockfile, block_save) =
                    (seen.clone(), lockfile.clone(), block_save.clone());
                async move {
                    let request: RedeemRequest =
                        serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes())
                            .unwrap();
                    let guard = std::fs::File::open(lockfile).unwrap();
                    assert!(matches!(
                        guard.try_lock(),
                        Err(std::fs::TryLockError::WouldBlock)
                    ));
                    let mut attempts = seen.lock().unwrap();
                    attempts.push(request.attempt.unwrap());
                    if attempts.len() == 1 {
                        std::fs::create_dir(block_save).unwrap();
                    }
                    hyper::Response::new(nurvoice_net::full(r#"{"own":false,"token":"paired"}"#))
                }
            },
        ));
        let mut unpinned = ticket.clone();
        unpinned.tls_sha256 = None;
        assert!(join_node(&path, me, &unpinned.encode()).await.is_err());
        std::fs::create_dir(&temp).unwrap();
        let err = join_node(&path, me, &ticket.encode()).await.unwrap_err();
        assert!(err.to_string().contains("not sent"), "{err:#}");
        assert!(attempts.lock().unwrap().is_empty());
        std::fs::remove_dir(&temp).unwrap();
        let err = join_node(&path, me, &ticket.encode()).await.unwrap_err();
        assert!(err.to_string().contains("retry the same ticket"), "{err:#}");
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("one-time-code")
        );
        std::fs::remove_dir(&temp).unwrap();
        join_node(&path, me, &ticket.encode()).await.unwrap();
        let attempts = attempts.lock().unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0], attempts[1]);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let mut table: Joined = load(&path).unwrap();
        assert!(table.pending.is_empty());
        assert_eq!(table.nodes[0].urls, std::slice::from_ref(&url));
        table.nodes[0].urls.insert(0, plain);
        write_private(&path, toml::to_string(&table).unwrap().as_bytes()).unwrap();
        let nodes = entries(&path).unwrap();
        let Link::Remote { target, .. } = &nodes[0].link else {
            panic!()
        };
        assert_eq!(target.urls, [url]);
        assert_eq!(target.tls_sha256, ticket.tls_sha256);
        trap.abort();
        server.abort();
    }

    #[test]
    fn expiry_and_retry_do_not_need_a_timer_or_extend_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let clients = Clients::new(dir.path());
        let now = unix_now();
        let request = |code| RedeemRequest {
            code,
            attempt: Some("a".repeat(32)),
            proof: None,
        };
        let expired = clients.offer("test", now, false).unwrap();
        assert!(clients.redeem(request(expired), now).unwrap().is_none());
        let r = request(clients.offer("test", now + 60, false).unwrap());
        assert!(clients.redeem(r.clone(), now).unwrap().is_some());
        assert!(clients.redeem(r.clone(), now + 10).unwrap().is_some());
        assert!(
            clients
                .redeem(r, now + REDEEM_REPEAT_SECS)
                .unwrap()
                .is_none()
        );
    }
}
