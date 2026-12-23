//! Picking the way to a paired node, and saying why there is none.
//!
//! Order: home network (Bonjour, [`crate::discovery`]) -> the URLs from the
//! pairing ticket (LAN address, NetBird/Tailscale name) -> iroh. Each
//! candidate is probed with `GET /health` and the device token. The
//! candidates race (happy eyeballs): each starts a little after the one
//! before it ([`LAN_STAGGER`], [`URL_STAGGER`], [`IROH_DELAY`]), or at once
//! when everything started so far failed. The first answer as the paired
//! node with the token accepted wins, unless a candidate of a better kind
//! is still running: that one gets [`PREFER_GRACE`] to answer too.
//!
//! iroh can be bound on demand ([`Selector::iroh_bind`]): a device that
//! needs it rarely binds it only when the iroh candidate's turn comes.
//!
//! Pairing goes the same ways, one after the other: [`Selector::redeem`]
//! trades a ticket's one-time code for the device token over the first
//! candidate that answers. A code is good once, so it is never sent over
//! two ways at the same time.
//!
//! When none does, [`diagnose`] condenses the attempts into one [`Cause`]
//! the app can show ("VPN off / PC asleep", "token invalid", ...), and the
//! attempts stay available for a details view.

use crate::client::{Client, Route, TcpRoute, read_body};
use crate::discovery::{Found, local_nets, rank_addr};
use crate::p2p::{P2p, RelayState, endpoint_addr};
use crate::{NetError, empty};
use http_body_util::BodyExt;
use hyper::StatusCode;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER};
use iroh::{EndpointAddr, RelayUrl};
use nurvoice_proto::api::{ErrorBody, Health};
use nurvoice_proto::endpoints::{HEALTH, PAIR_REDEEM};
use nurvoice_proto::pairing::{PairingTicket, RedeemAnswer, RedeemRequest};
use nurvoice_proto::sync::DeviceId;
use std::collections::VecDeque;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// Head start of each home network address over the next one in the race.
pub const LAN_STAGGER: Duration = Duration::from_millis(150);

/// Head start of the candidate before a URL (a home network address or
/// another URL) over it.
pub const URL_STAGGER: Duration = Duration::from_millis(250);

/// Head start of the direct candidates over iroh. A phone at home or on
/// the VPN gets its answer before then and never binds iroh.
pub const IROH_DELAY: Duration = Duration::from_secs(2);

/// How long a better kind of way still running may take after a worse one
/// answered: the home network over a VPN URL, both over iroh.
pub const PREFER_GRACE: Duration = Duration::from_millis(500);

/// Binds an iroh endpoint when the selector first needs one.
pub type IrohBind =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<P2p, NetError>> + Send>> + Send + Sync>;

/// Largest `/health` body a probe reads.
const HEALTH_LIMIT: usize = 64 * 1024;

/// Largest answer to a redeemed pairing code.
const REDEEM_LIMIT: usize = 16 * 1024;

/// Everything needed to reach and trust one node.
#[derive(Clone, Debug)]
pub struct NodeTarget {
    pub device: DeviceId,
    pub token: String,
    /// Base URLs in the order to try.
    pub urls: Vec<String>,
    pub tls_sha256: Option<[u8; 32]>,
    pub iroh: Option<EndpointAddr>,
}

impl NodeTarget {
    /// From a scanned ticket; `default_relays` stand in when the ticket
    /// names no relay.
    pub fn from_ticket(t: &PairingTicket, default_relays: &[RelayUrl]) -> Result<Self, NetError> {
        let iroh = match &t.iroh {
            Some(i) => Some(endpoint_addr(i, default_relays, &[])?),
            None => None,
        };
        Ok(NodeTarget {
            device: t.device,
            token: t.token.clone(),
            urls: t.addrs.clone(),
            tls_sha256: t.tls_sha256,
            iroh,
        })
    }
}

/// Which of the three ways a candidate is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PathKind {
    Lan,
    Url,
    Iroh,
}

/// Why one attempt failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The candidate itself is unusable (bad URL, iroh off).
    Config(String),
    /// No route to the address (network or host unreachable): typically a
    /// VPN address while the VPN is off.
    NoRoute(String),
    /// Connection refused or reset, or iroh could not connect.
    Unreachable(String),
    Timeout,
    /// Answered with a different TLS certificate than the paired one.
    PinMismatch,
    /// Reached the node, the token was not accepted.
    TokenInvalid,
    /// Reached a NurVoice node, but not the paired device.
    WrongNode(Option<DeviceId>),
    /// The node answered "busy" (503/429).
    Busy {
        retry_after_s: Option<u32>,
    },
    /// Something answered that does not speak this API.
    Protocol(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attempt {
    pub kind: PathKind,
    /// The route as text (`https://192.0.2.20:7473`, `iroh:<id>`).
    pub route: String,
    pub failure: Failure,
}

/// The one reason shown to the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    /// No address, URL or iroh id is known for the node.
    NotConfigured,
    /// This device has no network at all.
    NoNetwork,
    /// The node presented a different certificate: not the paired node, or
    /// someone in between. Never retried silently.
    FingerprintMismatch,
    /// The node rejected the device token (revoked, or node reset).
    TokenInvalid,
    /// Another NurVoice node answers at the paired address.
    WrongNode,
    /// The node is reachable but busy right now.
    NodeBusy { retry_after_s: Option<u32> },
    /// Neither direct way works and no relay is reachable.
    RelayUnreachable,
    /// Network and relay are fine, the node does not answer: PC asleep or
    /// off, VPN down on its side, program not running.
    NodeOffline,
}

impl Cause {
    /// Stable machine-readable code.
    pub fn code(self) -> &'static str {
        match self {
            Cause::NotConfigured => "not_configured",
            Cause::NoNetwork => "no_network",
            Cause::FingerprintMismatch => "fingerprint_mismatch",
            Cause::TokenInvalid => "token_invalid",
            Cause::WrongNode => "wrong_node",
            Cause::NodeBusy { .. } => "node_busy",
            Cause::RelayUnreachable => "relay_unreachable",
            Cause::NodeOffline => "node_offline",
        }
    }
}

impl std::fmt::Display for Cause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Cause::NotConfigured => "no way to reach the node is configured",
            Cause::NoNetwork => "no network",
            Cause::FingerprintMismatch => "the node's certificate does not match the pairing",
            Cause::TokenInvalid => "the node did not accept this device's token",
            Cause::WrongNode => "a different NurVoice node answered",
            Cause::NodeBusy { .. } => "the node is busy",
            Cause::RelayUnreachable => "no direct way and the relay is unreachable",
            Cause::NodeOffline => "the node does not answer (asleep, off, or VPN down)",
        })
    }
}

/// No route works.
#[derive(Clone, Debug)]
pub struct Unreachable {
    pub cause: Cause,
    pub attempts: Vec<Attempt>,
}

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "node unreachable: {}", self.cause)?;
        for a in &self.attempts {
            write!(f, "; {}: {:?}", a.route, a.failure)?;
        }
        Ok(())
    }
}
impl std::error::Error for Unreachable {}

/// Why a pairing code brought no token.
#[derive(Clone, Debug)]
pub enum RedeemError {
    /// The node turned the code down: unknown, used already or expired.
    Rejected(String),
    /// No candidate reached the node.
    Unreachable(Unreachable),
}

impl std::fmt::Display for RedeemError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RedeemError::Rejected(m) => write!(f, "the node turned the pairing code down: {m}"),
            RedeemError::Unreachable(u) => u.fmt(f),
        }
    }
}
impl std::error::Error for RedeemError {}

/// A redeemed pairing code: the device token and the way that took it.
#[derive(Clone, Debug)]
pub struct Redeemed {
    pub issuer: Option<Box<nurvoice_proto::devices::IssuerProof>>,
    pub token: String,
    /// What the node said of the client: one of the user's own devices or
    /// not; `None` from a node that does not say.
    pub own: Option<bool>,
    pub kind: PathKind,
    pub route: Route,
}

/// One redeem attempt that did not bring a token.
enum NotRedeemed {
    Rejected(String),
    Failed(Failure),
}

/// The route that worked.
#[derive(Clone, Debug)]
pub struct Selected {
    pub kind: PathKind,
    pub route: Route,
    /// The client that reached it; carries the iroh endpoint when the
    /// selector bound one on demand.
    pub client: Client,
    /// The node's `/health` as seen by this device.
    pub health: Health,
    /// Candidates tried before, with their failures.
    pub attempts: Vec<Attempt>,
}

impl Selected {
    /// The node is working on something now (a new job would wait).
    pub fn busy(&self) -> bool {
        self.health.dictation_active || self.health.running.is_some()
    }
}

/// Probes candidates in order.
#[derive(Clone)]
pub struct Selector {
    pub client: Client,
    pub lan_timeout: Duration,
    pub url_timeout: Duration,
    /// How long a node that took the pairing code may take to answer. It
    /// stores the pairing first, which a busy disk holds up far longer than
    /// the limits above, meant for finding out who is there.
    pub redeem_timeout: Duration,
    pub iroh_timeout: Duration,
    /// Without an endpoint in `client`: binds one when the iroh candidate's
    /// turn comes. The bind counts toward [`Self::iroh_timeout`]. Called
    /// again later it should hand out the same endpoint.
    pub iroh_bind: Option<IrohBind>,
}

impl std::fmt::Debug for Selector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Selector")
            .field("client", &self.client)
            .field("lan_timeout", &self.lan_timeout)
            .field("url_timeout", &self.url_timeout)
            .field("iroh_timeout", &self.iroh_timeout)
            .field("iroh_bind", &self.iroh_bind.is_some())
            .finish()
    }
}

/// How one raced candidate ended.
type Probed = (usize, PathKind, Route, Result<(Health, Client), Failure>);

impl Selector {
    pub fn new(client: Client) -> Self {
        Selector {
            client,
            lan_timeout: Duration::from_secs(2),
            url_timeout: Duration::from_secs(5),
            redeem_timeout: Duration::from_secs(20),
            iroh_timeout: Duration::from_secs(12),
            iroh_bind: None,
        }
    }

    /// Binds iroh on demand ([`Self::iroh_bind`]).
    pub fn with_iroh_bind(mut self, bind: IrohBind) -> Self {
        self.iroh_bind = Some(bind);
        self
    }

    /// iroh is usable: an endpoint is there or can be bound.
    fn iroh_possible(&self) -> bool {
        self.client.p2p.is_some() || self.iroh_bind.is_some()
    }

    /// The client for `kind`: for iroh without an endpoint, one with an
    /// endpoint bound now.
    async fn client_for(&self, kind: PathKind) -> Result<Client, Failure> {
        if kind != PathKind::Iroh || self.client.p2p.is_some() {
            return Ok(self.client.clone());
        }
        let bind = self
            .iroh_bind
            .as_ref()
            .ok_or_else(|| Failure::Config("iroh is not enabled on this device".into()))?;
        let p2p = bind()
            .await
            .map_err(|e| Failure::Unreachable(e.to_string()))?;
        Ok(Client::new(Some(p2p)))
    }

    /// The relay state of the endpoint, for the diagnosis once iroh failed.
    async fn relay_state(&self) -> Option<RelayState> {
        match (&self.client.p2p, &self.iroh_bind) {
            (Some(p), _) => Some(p.relay_state()),
            (None, Some(bind)) => bind().await.ok().map(|p| p.relay_state()),
            (None, None) => None,
        }
    }

    /// Head start of the candidate before one of kind `next` over it.
    fn stagger(next: PathKind) -> Duration {
        match next {
            PathKind::Lan => LAN_STAGGER,
            PathKind::Url => URL_STAGGER,
            PathKind::Iroh => IROH_DELAY,
        }
    }

    /// The candidates in order; unusable ones come back as attempts. Home
    /// network addresses come first, best first by [`rank_addr`]; only
    /// records of the paired device with a fitting fingerprint count, and
    /// the pinned certificate decides in the end.
    pub fn candidates(
        &self,
        target: &NodeTarget,
        lan: &[Found],
    ) -> (Vec<(PathKind, Route)>, Vec<Attempt>) {
        let mut out: Vec<(PathKind, Route)> = Vec::new();
        let mut bad = Vec::new();
        if let Some(pin) = &target.tls_sha256 {
            let nets = local_nets();
            let mut addrs: Vec<SocketAddr> = Vec::new();
            for f in lan
                .iter()
                .filter(|f| f.device == target.device && f.matches_pin(pin))
            {
                for a in &f.addrs {
                    if !addrs.contains(a) {
                        addrs.push(*a);
                    }
                }
            }
            addrs.sort_by_key(|a| rank_addr(a.ip(), &nets));
            for a in addrs {
                if let Ok(r) = TcpRoute::parse(&format!("https://{a}"), Some(*pin)) {
                    out.push((PathKind::Lan, Route::Tcp(r)));
                }
            }
        }
        for url in &target.urls {
            match TcpRoute::parse(url, target.tls_sha256) {
                Ok(r) => {
                    let dup = out
                        .iter()
                        .any(|(_, x)| matches!(x, Route::Tcp(t) if *t == r));
                    if !dup {
                        out.push((PathKind::Url, Route::Tcp(r)));
                    }
                }
                Err(e) => bad.push(Attempt {
                    kind: PathKind::Url,
                    route: url.clone(),
                    failure: Failure::Config(e.to_string()),
                }),
            }
        }
        if let Some(addr) = &target.iroh {
            let route = Route::Iroh(addr.clone());
            if self.iroh_possible() {
                out.push((PathKind::Iroh, route));
            } else {
                bad.push(Attempt {
                    kind: PathKind::Iroh,
                    route: route.to_string(),
                    failure: Failure::Config("iroh is not enabled on this device".into()),
                });
            }
        }
        (out, bad)
    }

    fn timeout(&self, kind: PathKind) -> Duration {
        match kind {
            PathKind::Lan => self.lan_timeout,
            PathKind::Url => self.url_timeout,
            PathKind::Iroh => self.iroh_timeout,
        }
    }

    /// `GET /health` with the token over one route.
    pub async fn probe(
        &self,
        kind: PathKind,
        route: &Route,
        target: &NodeTarget,
    ) -> Result<Health, Failure> {
        self.probe_with(kind, route, target).await.map(|(h, _)| h)
    }

    /// [`Self::probe`], also returning the client that reached the node.
    async fn probe_with(
        &self,
        kind: PathKind,
        route: &Route,
        target: &NodeTarget,
    ) -> Result<(Health, Client), Failure> {
        let timeout = self.timeout(kind);
        let req = hyper::Request::get(HEALTH)
            .header(AUTHORIZATION, format!("Bearer {}", target.token))
            .body(empty())
            .map_err(|e| Failure::Config(e.to_string()))?;
        let work = async {
            let client = self.client_for(kind).await?;
            let resp = client.send(route, req).await.map_err(transport_failure)?;
            let status = resp.status();
            let retry_header = resp
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u32>().ok());
            let body = read_body(resp, HEALTH_LIMIT)
                .await
                .map_err(transport_failure)?;
            classify(status, retry_header, &body, target.device).map(|h| (h, client))
        };
        match tokio::time::timeout(timeout, work).await {
            Ok(r) => r,
            Err(_) => Err(Failure::Timeout),
        }
    }

    /// Races the candidates (see the module docs). `lan` is what a Bonjour
    /// browse found ([`crate::discovery::browse_async`]); pass `&[]` to skip
    /// it. Candidates still running when one wins are dropped and not
    /// listed among the attempts.
    pub async fn select(
        &self,
        target: &NodeTarget,
        lan: &[Found],
    ) -> Result<Selected, Unreachable> {
        let (cands, mut attempts) = self.candidates(target, lan);
        let mut waiting: VecDeque<(usize, PathKind, Route)> = cands
            .into_iter()
            .enumerate()
            .map(|(i, (k, r))| (i, k, r))
            .collect();
        let mut running: tokio::task::JoinSet<Probed> = tokio::task::JoinSet::new();
        let mut running_kinds: Vec<(usize, PathKind)> = Vec::new();
        let mut next_at = Instant::now();
        let mut best: Option<(PathKind, Route, Health, Client)> = None;
        let mut grace_until: Option<Instant> = None;
        let mut tried_iroh = false;
        loop {
            if best.is_none() {
                while waiting.front().is_some() && Instant::now() >= next_at {
                    let (i, kind, route) = waiting.pop_front().expect("checked");
                    tried_iroh |= kind == PathKind::Iroh;
                    running_kinds.push((i, kind));
                    let (this, target) = (self.clone(), target.clone());
                    running.spawn(async move {
                        let r = this.probe_with(kind, &route, &target).await;
                        (i, kind, route, r)
                    });
                    if let Some((_, next, _)) = waiting.front() {
                        next_at = Instant::now() + Self::stagger(*next);
                    }
                }
            }
            if running.is_empty() {
                if best.is_some() || waiting.is_empty() {
                    break;
                }
                // everything started so far failed: the next one at once
                next_at = Instant::now();
                continue;
            }
            let start_next = best.is_none() && !waiting.is_empty();
            tokio::select! {
                done = running.join_next() => {
                    let Some(Ok((i, kind, route, r))) = done else { continue };
                    running_kinds.retain(|(j, _)| *j != i);
                    match r {
                        Ok((health, client)) => {
                            if best.as_ref().is_none_or(|b| kind < b.0) {
                                best = Some((kind, route, health, client));
                            }
                            let bk = best.as_ref().expect("set").0;
                            if !running_kinds.iter().any(|(_, k)| *k < bk) {
                                break;
                            }
                            grace_until.get_or_insert(Instant::now() + PREFER_GRACE);
                        }
                        Err(failure) => {
                            log::debug!("route {route} failed: {failure:?}");
                            attempts.push(Attempt { kind, route: route.to_string(), failure });
                            next_at = Instant::now();
                        }
                    }
                }
                _ = tokio::time::sleep_until(next_at), if start_next => {}
                _ = tokio::time::sleep_until(grace_until.unwrap_or(next_at)), if grace_until.is_some() => break,
            }
        }
        if let Some((kind, route, health, client)) = best {
            return Ok(Selected {
                kind,
                route,
                client,
                health,
                attempts,
            });
        }
        let relay = if tried_iroh {
            self.relay_state().await
        } else {
            None
        };
        let cause = diagnose(&attempts, has_network(), relay.as_ref());
        Err(Unreachable { cause, attempts })
    }

    /// Trades the ticket's one-time `code` for a device token over the
    /// candidates in [`Self::select`]'s order (`target.token` is not used).
    /// The first node that answers decides: a code it turns down is not
    /// tried elsewhere. Routes are trusted as for any request: the pinned
    /// certificate, or the iroh endpoint id. A fresh attempt id
    /// ([`RedeemRequest::attempt`]) goes along, so an answer lost on one
    /// way is recovered on the next.
    pub async fn redeem(
        &self,
        target: &NodeTarget,
        code: &str,
        lan: &[Found],
    ) -> Result<Redeemed, RedeemError> {
        let attempt = format!(
            "{}{}",
            DeviceId::new().to_string().replace('-', ""),
            DeviceId::new().to_string().replace('-', "")
        );
        self.redeem_as(target, code, &attempt, lan).await
    }

    /// [`Self::redeem`] with the caller's own attempt id (32 hex digits or
    /// more, secret, the same each time this client redeems this code), so
    /// that a later call recovers an answer lost in an earlier one too.
    pub async fn redeem_as(
        &self,
        target: &NodeTarget,
        code: &str,
        attempt: &str,
        lan: &[Found],
    ) -> Result<Redeemed, RedeemError> {
        self.redeem_with(target, code, Some(attempt), None, lan).await
    }

    /// [`Self::redeem_as`] with the proof of the caller's device key: the
    /// node binds the token to the device and lists it (an ordinary code of
    /// an own device). A lost answer is recovered by the same attempt.
    pub async fn redeem_as_proved(
        &self,
        target: &NodeTarget,
        code: &str,
        attempt: &str,
        proof: nurvoice_proto::devices::RedeemProof,
        lan: &[Found],
    ) -> Result<Redeemed, RedeemError> {
        self.redeem_with(target, code, Some(attempt), Some(proof), lan).await
    }

    /// Redeems an introduction code: the device key signs `proof`
    /// ([`nurvoice_proto::devices::RedeemProof::sign`]), which is what binds
    /// the code to this device. No repeat after a lost answer: the issuer
    /// is asked for a new code.
    pub async fn redeem_proved(
        &self,
        target: &NodeTarget,
        code: &str,
        proof: nurvoice_proto::devices::RedeemProof,
        lan: &[Found],
    ) -> Result<Redeemed, RedeemError> {
        self.redeem_with(target, code, None, Some(proof), lan).await
    }

    async fn redeem_with(
        &self,
        target: &NodeTarget,
        code: &str,
        attempt: Option<&str>,
        proof: Option<nurvoice_proto::devices::RedeemProof>,
        lan: &[Found],
    ) -> Result<Redeemed, RedeemError> {
        let (cands, mut attempts) = self.candidates(target, lan);
        let body = serde_json::to_vec(&RedeemRequest {
            code: code.trim().to_string(),
            attempt: attempt.map(str::to_string),
            proof,
        })
        .map_err(|e| RedeemError::Rejected(e.to_string()))?;
        let mut tried_iroh = false;
        for (kind, route) in cands {
            tried_iroh |= kind == PathKind::Iroh;
            match self.redeem_on(kind, &route, &body).await {
                Ok(a) => return Ok(Redeemed { token: a.token, own: a.own, issuer: a.issuer, kind, route }),
                Err(NotRedeemed::Rejected(m)) => return Err(RedeemError::Rejected(m)),
                Err(NotRedeemed::Failed(failure)) => {
                    log::debug!("redeem over {route} failed: {failure:?}");
                    attempts.push(Attempt {
                        kind,
                        route: route.to_string(),
                        failure,
                    });
                }
            }
        }
        let relay = if tried_iroh {
            self.relay_state().await
        } else {
            None
        };
        let cause = diagnose(&attempts, has_network(), relay.as_ref());
        Err(RedeemError::Unreachable(Unreachable { cause, attempts }))
    }

    async fn redeem_on(
        &self,
        kind: PathKind,
        route: &Route,
        body: &[u8],
    ) -> Result<RedeemAnswer, NotRedeemed> {
        let reached = Arc::new(tokio::sync::Notify::new());
        let taken = reached.clone();
        // the body is asked for only once the connection stands
        let body = crate::full(body.to_vec()).map_frame(move |f| {
            taken.notify_one();
            f
        });
        let req = hyper::Request::post(PAIR_REDEEM)
            .header(CONTENT_TYPE, "application/json")
            .body(body)
            .map_err(|e| NotRedeemed::Failed(Failure::Config(e.to_string())))?;
        let work = async {
            let client = self.client_for(kind).await.map_err(NotRedeemed::Failed)?;
            let resp = client
                .send(route, req)
                .await
                .map_err(|e| NotRedeemed::Failed(transport_failure(e)))?;
            let status = resp.status();
            let body = read_body(resp, REDEEM_LIMIT)
                .await
                .map_err(|e| NotRedeemed::Failed(transport_failure(e)))?;
            classify_redeem(status, &body)
        };
        tokio::pin!(work);
        tokio::select! {
            r = &mut work => return r,
            _ = reached.notified() => {}
            _ = tokio::time::sleep(self.timeout(kind)) => return Err(NotRedeemed::Failed(Failure::Timeout)),
        }
        match tokio::time::timeout(self.redeem_timeout, work).await {
            Ok(r) => r,
            Err(_) => Err(NotRedeemed::Failed(Failure::Timeout)),
        }
    }
}

/// What the answer to `POST /v1/pair/redeem` means.
fn classify_redeem(status: StatusCode, body: &[u8]) -> Result<RedeemAnswer, NotRedeemed> {
    let message = || {
        serde_json::from_slice::<ErrorBody>(body)
            .map(|b| b.error.message)
            .unwrap_or_else(|_| String::from_utf8_lossy(body).chars().take(200).collect())
    };
    match status {
        StatusCode::OK => match serde_json::from_slice::<RedeemAnswer>(body) {
            Ok(a) if !a.token.is_empty() => Ok(a),
            _ => Err(NotRedeemed::Failed(Failure::Protocol(
                "not a pairing answer".into(),
            ))),
        },
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(NotRedeemed::Rejected(message())),
        StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS => {
            Err(NotRedeemed::Failed(Failure::Busy {
                retry_after_s: serde_json::from_slice::<ErrorBody>(body)
                    .ok()
                    .and_then(|b| b.error.retry_after_s),
            }))
        }
        StatusCode::NOT_FOUND => Err(NotRedeemed::Failed(Failure::Protocol(
            "the node does not take pairing codes (an older version?)".into(),
        ))),
        s => Err(NotRedeemed::Failed(Failure::Protocol(format!(
            "unexpected status {s}: {}",
            message()
        )))),
    }
}

fn transport_failure(e: NetError) -> Failure {
    match e {
        NetError::PinMismatch { .. } => Failure::PinMismatch,
        NetError::Timeout => Failure::Timeout,
        NetError::Io(io) => match io.kind() {
            std::io::ErrorKind::NetworkUnreachable | std::io::ErrorKind::HostUnreachable => {
                Failure::NoRoute(io.to_string())
            }
            _ => Failure::Unreachable(io.to_string()),
        },
        NetError::Config(m) => Failure::Config(m),
        NetError::Tls(e) => Failure::Protocol(format!("TLS: {e}")),
        NetError::Iroh(m) => Failure::Unreachable(m),
        NetError::Http(e) => Failure::Protocol(e.to_string()),
    }
}

/// What a `/health` answer means for the paired `device`.
pub fn classify(
    status: StatusCode,
    retry_header: Option<u32>,
    body: &[u8],
    device: DeviceId,
) -> Result<Health, Failure> {
    match status {
        StatusCode::OK => {
            let h: Health = serde_json::from_slice(body)
                .map_err(|e| Failure::Protocol(format!("not a NurVoice /health answer: {e}")))?;
            match h.device {
                // A valid token unlocks the full answer; the public one hides the device.
                None => Err(Failure::TokenInvalid),
                Some(d) if d != device && !h.former_devices.contains(&device) => {
                    Err(Failure::WrongNode(Some(d)))
                }
                Some(_) => Ok(h),
            }
        }
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(Failure::TokenInvalid),
        StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS => {
            let from_body = serde_json::from_slice::<ErrorBody>(body)
                .ok()
                .and_then(|b| b.error.retry_after_s);
            Err(Failure::Busy {
                retry_after_s: from_body.or(retry_header),
            })
        }
        s => Err(Failure::Protocol(format!("unexpected status {s}"))),
    }
}

/// Condenses failed attempts into one cause. `network`: this device has a
/// non-loopback address; `relay`: the iroh relay state if iroh was tried.
pub fn diagnose(attempts: &[Attempt], network: bool, relay: Option<&RelayState>) -> Cause {
    let any = |p: &dyn Fn(&Failure) -> bool| attempts.iter().any(|a| p(&a.failure));
    if attempts
        .iter()
        .all(|a| matches!(a.failure, Failure::Config(_)))
    {
        return Cause::NotConfigured;
    }
    if any(&|f| matches!(f, Failure::PinMismatch)) {
        return Cause::FingerprintMismatch;
    }
    if any(&|f| matches!(f, Failure::TokenInvalid)) {
        return Cause::TokenInvalid;
    }
    if any(&|f| matches!(f, Failure::WrongNode(_))) {
        return Cause::WrongNode;
    }
    if let Some(Failure::Busy { retry_after_s }) = attempts
        .iter()
        .map(|a| &a.failure)
        .find(|f| matches!(f, Failure::Busy { .. }))
    {
        return Cause::NodeBusy {
            retry_after_s: *retry_after_s,
        };
    }
    if !network {
        return Cause::NoNetwork;
    }
    if let Some(r) = relay
        && r.configured
        && !r.connected
    {
        return Cause::RelayUnreachable;
    }
    Cause::NodeOffline
}

/// Whether this device has any address besides loopback and link-local.
pub fn has_network() -> bool {
    match if_addrs::get_if_addrs() {
        Ok(list) => list.iter().any(|i| !i.is_loopback() && !i.is_link_local()),
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_proto::api::{ApiError, ErrorCode, Roles};

    #[tokio::test]
    async fn a_node_that_took_the_code_may_be_slow_to_answer() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut io, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let _ = io.read(&mut [0; 4096]).await;
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    let _ = io.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 13\r\n\r\n{\"token\":\"t\"}").await;
                });
            }
        });
        let target = NodeTarget {
            device: DeviceId::new(),
            token: String::new(),
            urls: vec![format!("http://{addr}")],
            tls_sha256: None,
            iroh: None,
        };
        let mut selector = Selector::new(Client::new(None));
        selector.url_timeout = Duration::from_millis(100);
        assert_eq!(selector.redeem(&target, "code", &[]).await.unwrap().token, "t");
        selector.redeem_timeout = Duration::from_millis(100);
        let e = selector.redeem(&target, "code", &[]).await.unwrap_err();
        assert!(e.to_string().contains("Timeout"), "the reason is named: {e}");
    }

    fn health(device: Option<DeviceId>) -> Vec<u8> {
        let h = Health {
            protocol: 1,
            version: "0.1.0".into(),
            external_processor: None,
            no_external: None,
            roles: Roles::COMPUTE,
            device,
            own: None,
            former_devices: Vec::new(),
            name: None,
            model: None,
            vram: None,
            queue_len: 0,
            running: None,
            gpu_wait_since_ms: None,
            gpu_waiting: None,
            dictation_active: false,
            hosts: Vec::new(),
            speeds: Vec::new(),
        };
        serde_json::to_vec(&h).unwrap()
    }

    fn att(kind: PathKind, failure: Failure) -> Attempt {
        Attempt {
            kind,
            route: "x".into(),
            failure,
        }
    }

    #[test]
    fn health_answers_are_classified() {
        let me = DeviceId::new();
        assert!(classify(StatusCode::OK, None, &health(Some(me)), me).is_ok());
        assert_eq!(
            classify(StatusCode::OK, None, &health(None), me).unwrap_err(),
            Failure::TokenInvalid
        );
        let other = DeviceId::new();
        assert_eq!(
            classify(StatusCode::OK, None, &health(Some(other)), me).unwrap_err(),
            Failure::WrongNode(Some(other))
        );
        // the node took a new id after a restore; it still names the old one
        let mut h: Health = serde_json::from_slice(&health(Some(other))).unwrap();
        h.former_devices = vec![me];
        let renamed = serde_json::to_vec(&h).unwrap();
        assert!(classify(StatusCode::OK, None, &renamed, me).is_ok());
        assert_eq!(
            classify(StatusCode::UNAUTHORIZED, None, b"", me).unwrap_err(),
            Failure::TokenInvalid
        );
        let busy = serde_json::to_vec(
            &ApiError::new(ErrorCode::Busy, "dictation")
                .with_retry(7)
                .into_body(),
        )
        .unwrap();
        assert_eq!(
            classify(StatusCode::SERVICE_UNAVAILABLE, Some(3), &busy, me).unwrap_err(),
            Failure::Busy {
                retry_after_s: Some(7)
            }
        );
        assert_eq!(
            classify(StatusCode::TOO_MANY_REQUESTS, Some(3), b"{}", me).unwrap_err(),
            Failure::Busy {
                retry_after_s: Some(3)
            }
        );
        assert!(matches!(
            classify(StatusCode::OK, None, b"<html>", me),
            Err(Failure::Protocol(_))
        ));
    }

    #[test]
    fn diagnosis_order() {
        let off = att(PathKind::Url, Failure::NoRoute("x".into()));
        let relay_down = RelayState {
            configured: true,
            connected: false,
            last_error: None,
        };
        let relay_up = RelayState {
            configured: true,
            connected: true,
            last_error: None,
        };

        assert_eq!(diagnose(&[], true, None), Cause::NotConfigured);
        assert_eq!(
            diagnose(
                &[att(PathKind::Iroh, Failure::Config("off".into()))],
                true,
                None
            ),
            Cause::NotConfigured
        );
        assert_eq!(
            diagnose(std::slice::from_ref(&off), false, None),
            Cause::NoNetwork
        );
        assert_eq!(
            diagnose(std::slice::from_ref(&off), true, None),
            Cause::NodeOffline
        );
        let with_iroh = [off.clone(), att(PathKind::Iroh, Failure::Timeout)];
        assert_eq!(
            diagnose(&with_iroh, true, Some(&relay_down)),
            Cause::RelayUnreachable
        );
        assert_eq!(
            diagnose(&with_iroh, true, Some(&relay_up)),
            Cause::NodeOffline
        );
        assert_eq!(
            diagnose(
                &[
                    off.clone(),
                    att(
                        PathKind::Url,
                        Failure::Busy {
                            retry_after_s: Some(5)
                        }
                    )
                ],
                false,
                None
            ),
            Cause::NodeBusy {
                retry_after_s: Some(5)
            }
        );
        assert_eq!(
            diagnose(
                &[off.clone(), att(PathKind::Lan, Failure::TokenInvalid)],
                true,
                None
            ),
            Cause::TokenInvalid
        );
        // A wrong certificate outranks everything: it may be an attack.
        assert_eq!(
            diagnose(
                &[
                    att(PathKind::Lan, Failure::TokenInvalid),
                    att(PathKind::Url, Failure::PinMismatch)
                ],
                true,
                None
            ),
            Cause::FingerprintMismatch
        );
        assert_eq!(Cause::RelayUnreachable.code(), "relay_unreachable");
    }

    #[test]
    fn redeem_answers_are_classified() {
        let ok = serde_json::to_vec(&RedeemAnswer {
            token: "tok".into(),
            own: Some(false),
            issuer: None,
        })
        .unwrap();
        assert_eq!(
            classify_redeem(StatusCode::OK, &ok).ok().map(|a| (a.token, a.own)),
            Some(("tok".to_string(), Some(false)))
        );
        let empty = serde_json::to_vec(&RedeemAnswer {
            token: String::new(),
            own: None,
            issuer: None,
        })
        .unwrap();
        assert!(matches!(
            classify_redeem(StatusCode::OK, &empty),
            Err(NotRedeemed::Failed(Failure::Protocol(_)))
        ));
        let no = serde_json::to_vec(&nurvoice_proto::api::ErrorBody {
            error: ApiError::new(ErrorCode::Forbidden, "invalid or expired pairing code"),
        })
        .unwrap();
        match classify_redeem(StatusCode::FORBIDDEN, &no) {
            Err(NotRedeemed::Rejected(m)) => assert_eq!(m, "invalid or expired pairing code"),
            _ => panic!("a 403 is a rejection"),
        }
        assert!(matches!(
            classify_redeem(StatusCode::NOT_FOUND, b""),
            Err(NotRedeemed::Failed(Failure::Protocol(_)))
        ));
        assert!(matches!(
            classify_redeem(StatusCode::SERVICE_UNAVAILABLE, b""),
            Err(NotRedeemed::Failed(Failure::Busy { .. }))
        ));
    }

    #[test]
    fn target_from_ticket() {
        use nurvoice_proto::pairing::IrohAddr;
        let key = iroh::SecretKey::generate();
        let t = PairingTicket {
            device: DeviceId::new(),
            name: "desk".into(),
            roles: Roles::COMPUTE,
            addrs: vec!["https://192.0.2.20:7473".into()],
            token: "tok".into(),
            pairing_code: None,
            tls_sha256: Some([1; 32]),
            iroh: Some(IrohAddr {
                endpoint_id: *key.public().as_bytes(),
                relays: vec![],
            }),
            device_key: None,
            bridge_key: None,
            connect_url: None,
        };
        let defaults =
            crate::relay::RelayPolicy::parse_urls(["https://relay.example.org"]).unwrap();
        let target = NodeTarget::from_ticket(&t, &defaults).unwrap();
        let addr = target.iroh.unwrap();
        assert_eq!(addr.id, key.public());
        assert_eq!(addr.relay_urls().cloned().collect::<Vec<_>>(), defaults);
    }
}
