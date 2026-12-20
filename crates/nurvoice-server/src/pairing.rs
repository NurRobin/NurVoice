//! Gateway pairing: outbound credentials are private, inbound ones are hashes.
//! Neither direction enrolls a device in the archive's device list.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use axum::Json;
use axum::extract::{DefaultBodyLimit, FromRef, FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::routing::post;
use nurvoice_base::ipc::PairingInfo;
use nurvoice_net::client::{Client, Route};
use nurvoice_net::keys::write_private;
use nurvoice_net::route::{NodeTarget, Selector};
use nurvoice_node::{Caller, ClientInfo, Failure, redeem::RedeemGate};
use nurvoice_proto::api::{ErrorCode, Roles};
use nurvoice_proto::endpoints::PAIR_REDEEM;
use nurvoice_proto::pairing::{PairingTicket, REDEEM_REPEAT_SECS, RedeemAnswer, RedeemRequest};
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

pub(crate) fn entries(path: &Path) -> Result<Vec<NodeEntry>> {
    let joined: Joined = load(path)?;
    Ok(joined
        .nodes
        .into_iter()
        .map(|n| NodeEntry {
            name: n.name,
            link: Link::Remote {
                target: NodeTarget {
                    device: n.device,
                    token: n.token,
                    urls: n.urls,
                    tls_sha256: n.pin.map(|p| p.0),
                    iroh: None,
                },
                foreign_token: None,
            },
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
    // Check the existing table before spending the one-time code.
    load::<Joined>(path)?;
    ticket.iroh = None;
    let mut target = NodeTarget::from_ticket(&ticket, &[])?;
    let selector = Selector::new(Client::new(None));
    let lan = if ticket.tls_sha256.is_some() {
        nurvoice_net::discovery::browse_async(Duration::from_secs(3), Some(ticket.device))
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let result = selector.redeem(&target, code, &lan).await?;
    ensure!(
        result.own == Some(false),
        "expected a foreign pairing; use pair NAME foreign on the PC"
    );
    let Route::Tcp(route) = result.route else {
        anyhow::bail!("a gateway needs a direct route")
    };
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
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || save_destination(&path, dest)).await?
}

fn save_destination(path: &Path, dest: Destination) -> Result<()> {
    let _guard = lock(path)?;
    let mut joined: Joined = load(path)?;
    joined.nodes.retain(|n| n.device != dest.device);
    joined.nodes.push(dest);
    write_private(path, toml::to_string(&joined)?.as_bytes())?;
    Ok(())
}

struct Offer {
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
    path: PathBuf,
    book: Mutex<Book>,
}

impl Clients {
    pub fn new(dir: &Path) -> Self {
        Self {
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
        self.refresh(&mut book).ok()?;
        // A replacement must not inherit the previous client's jobs.
        book.tokens
            .values()
            .find(|h| proves(&h.0))
            .map(|h| ClientInfo::foreign(format!("paired-{}", &h.to_string()[..32])))
    }

    fn offer(&self, name: &str, until: u64) -> Result<String> {
        let code = new_token()?;
        let mut book = self.book.lock().unwrap_or_else(|p| p.into_inner());
        let now = unix_now();
        book.offers.retain(|_, o| o.until > now && o.name != name);
        book.offers.insert(
            BlobHash::of(code.as_bytes()),
            Offer {
                name: name.into(),
                until,
                redeemed: None,
            },
        );
        Ok(code)
    }

    fn redeem(&self, req: RedeemRequest, now: u64) -> Result<Option<RedeemAnswer>> {
        let hash = BlobHash::of(req.code.trim().as_bytes());
        let attempt = req
            .attempt
            .as_deref()
            .map(str::trim)
            .filter(|s| s.len() >= 32)
            .map(|s| BlobHash::of(s.as_bytes()));
        let mut book = self.book.lock().unwrap_or_else(|p| p.into_inner());
        if book.offers.get(&hash).is_none_or(|o| o.until <= now) {
            return Ok(None);
        }
        let _guard = lock(&self.path)?;
        self.refresh(&mut book)?;
        let Book {
            offers,
            tokens,
            seen,
        } = &mut *book;
        let offer = offers.get_mut(&hash).expect("checked under the same lock");
        if let Some((id, previous)) = offer.redeemed
            && (Some(id) != attempt || tokens.get(&offer.name) != Some(&previous))
        {
            return Ok(None);
        }
        let token = new_token()?;
        let next = BlobHash::of(token.as_bytes());
        let mut updated = tokens.clone();
        updated.insert(offer.name.clone(), next);
        write_private(&self.path, toml::to_string(&updated)?.as_bytes())?;
        *tokens = updated;
        *seen = None;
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
            own: Some(false),
        }))
    }
}

struct Pairing {
    gate: Gate,
    guard: RedeemGate,
    clients: Arc<Clients>,
    ticket: PairingTicket,
    https: Option<std::net::SocketAddr>,
    joined: PathBuf,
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
    joined: PathBuf,
) -> axum::Router {
    axum::Router::new()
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

#[derive(Deserialize)]
struct Join {
    ticket: String,
}

async fn join(
    State(s): State<Arc<Pairing>>,
    _: Local,
    Json(req): Json<Join>,
) -> Result<(), Failure> {
    join_node(&s.joined, s.ticket.device, &req.ticket)
        .await
        .map_err(|e| Failure::new(ErrorCode::BadRequest, e.to_string()))
}

#[derive(Deserialize)]
struct Pair {
    name: String,
    valid_for_secs: Option<u64>,
}

async fn pair(
    State(s): State<Arc<Pairing>>,
    _: Local,
    Json(req): Json<Pair>,
) -> Result<Json<PairingInfo>, Failure> {
    let name = req.name.trim();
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
    let expires_at = unix_now() + valid_for_secs;
    let code = s.clients.offer(name, expires_at).map_err(internal)?;
    let mut ticket = s.ticket.clone();
    ticket.pairing_code = Some(code);
    if ticket.addrs.is_empty()
        && let Some(addr) = s.https
    {
        ticket.addrs = nurvoice_net::discovery::InterfaceFilter::default()
            .lan_addrs(&[addr])
            .into_iter()
            .map(|a| format!("https://{a}"))
            .collect();
    }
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
        .ok_or_else(|| Failure::new(ErrorCode::Forbidden, "invalid or expired pairing code"))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let expired = clients.offer("test", now).unwrap();
        assert!(clients.redeem(request(expired), now).unwrap().is_none());
        let r = request(clients.offer("test", now + 60).unwrap());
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
