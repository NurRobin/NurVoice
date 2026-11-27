//! The iroh endpoint: QUIC connections dialed by public key, through the
//! home network, hole punching or a relay.
//!
//! Wire format: ALPN [`IROH_ALPN`]; every HTTP/1.1 request gets its own
//! bidirectional stream, carrying exactly the bytes TCP would carry, so the
//! node API and sync run over iroh unchanged. One connection per peer is
//! kept and reused for further requests.
//!
//! Idle cost while an endpoint is bound comes from iroh itself (iroh 1.5):
//! a network report every 20–26 s (re-STUN), a wall-clock jump check every
//! 15 s in netwatch (1 h on iOS/Android), a WebSocket ping every 15 s to
//! the home relay when relays are enabled, and QUIC path keep-alives every
//! 5 s only while a connection is open (it closes after 30 s without
//! traffic). Because iroh keeps an open connection alive, a reused
//! connection is closed [`CONNECTION_LINGER`] after its last request. This
//! module adds no timer of its own apart from that linger and the one-shot
//! relay fallback timeout while no relay is connected. A device that only needs iroh now
//! and then (the iOS app in the background) should bind on demand and
//! [`P2p::close`] afterwards.

use crate::relay::RelayPolicy;
use crate::server::{Framing, Handler, serve_connection};
use crate::{NetError, Peer};
use hyper::body::Incoming;
use hyper::{Request, Response};
use iroh::endpoint::{Connection, RecvStream, SendStream, presets};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl, SecretKey, TransportAddr, Watcher};
use nurvoice_proto::endpoints::IROH_ALPN;
use nurvoice_proto::pairing::IrohAddr;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Semaphore;

/// How an endpoint is set up.
#[derive(Clone, Debug)]
pub struct P2pConfig {
    /// The device key ([`crate::keys::load_or_create_secret_key`]).
    pub secret_key: SecretKey,
    pub relays: RelayPolicy,
    /// Local UDP sockets; empty means iroh's default (all interfaces, IPv4
    /// and IPv6, a free port).
    pub bind: Vec<SocketAddr>,
    /// Use direct UDP paths. Off: no IP socket at all, every connection
    /// goes through a relay and no own address is handed out (`bind` is
    /// ignored then). Needs a relay.
    pub direct: bool,
    /// Accept incoming connections (a node). A pure client leaves it off and
    /// refuses every incoming connection.
    pub accept: bool,
    /// How long an unused outgoing connection is kept ([`CONNECTION_LINGER`]).
    pub linger: Duration,
    /// Upper bound for setting up a connection ([`CONNECT_TIMEOUT`]).
    pub connect_timeout: Duration,
}

impl P2pConfig {
    pub fn new(secret_key: SecretKey) -> Self {
        P2pConfig {
            secret_key,
            relays: RelayPolicy::default(),
            bind: Vec::new(),
            direct: true,
            accept: false,
            linger: CONNECTION_LINGER,
            connect_timeout: CONNECT_TIMEOUT,
        }
    }
}

/// Relay state for the unreachable diagnosis.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayState {
    /// Any relay is configured at all.
    pub configured: bool,
    /// A home relay is connected right now.
    pub connected: bool,
    /// The last connection error of a home relay, for display.
    pub last_error: Option<String>,
}

/// How long a connection stays open after its last request. iroh sends
/// QUIC keep-alives every 5 s on an open connection, so a kept connection
/// is closed actively instead of being left to idle forever.
pub const CONNECTION_LINGER: Duration = Duration::from_secs(10);

/// Upper bound for setting up a connection: hole punching or the relay,
/// and the QUIC handshake. A peer whose endpoint takes no connections
/// drops the handshake without an answer, so without it the dial would
/// wait for QUIC's idle timeout.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Incoming connections a serving endpoint holds at once; further ones are
/// refused.
pub const MAX_INCOMING: usize = 256;

/// Incoming connections of one endpoint id at once. A client keeps one
/// connection and opens a stream per request; a few more cover reconnects
/// while an old connection still drains.
pub const MAX_INCOMING_PER_PEER: usize = 8;

/// Requests served at once on one incoming connection (a sync long-poll,
/// blob transfers and uploads next to each other).
pub const MAX_STREAMS_PER_CONNECTION: usize = 64;

type ConnMap = Arc<Mutex<HashMap<EndpointId, Kept>>>;

/// One counted incoming connection of a peer; dropping it frees the place.
struct PeerPlace {
    map: Arc<Mutex<HashMap<EndpointId, usize>>>,
    id: EndpointId,
}

impl PeerPlace {
    fn take(
        map: &Arc<Mutex<HashMap<EndpointId, usize>>>,
        id: EndpointId,
        limit: usize,
    ) -> Option<Self> {
        let mut m = map.lock().unwrap_or_else(|e| e.into_inner());
        let n = m.entry(id).or_insert(0);
        if *n >= limit {
            return None;
        }
        *n += 1;
        Some(PeerPlace {
            map: Arc::clone(map),
            id,
        })
    }
}

impl Drop for PeerPlace {
    fn drop(&mut self) {
        let mut m = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = m.get_mut(&self.id) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.id);
            }
        }
    }
}

/// A connection kept for reuse, with the number of requests using it and a
/// counter that tells a linger timer whether it was used again meanwhile.
struct Kept {
    conn: Connection,
    busy: usize,
    generation: u64,
}

/// A bound iroh endpoint plus the connections it keeps to peers.
#[derive(Clone)]
pub struct P2p {
    ep: Endpoint,
    relays: RelayPolicy,
    conns: ConnMap,
    linger: Duration,
    connect_timeout: Duration,
}

impl std::fmt::Debug for P2p {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("P2p")
            .field("id", &self.ep.id())
            .finish_non_exhaustive()
    }
}

fn iroh_err(e: impl std::fmt::Display) -> NetError {
    NetError::Iroh(e.to_string())
}

impl P2p {
    /// Binds the endpoint. With a primary relay and fallback relays, the
    /// fallback relays are added once no primary relay has been connected
    /// for [`RelayPolicy::fallback_after`]: at the start, or later when the
    /// primary relay goes away ([`fallback_when_needed`]).
    pub async fn bind(cfg: P2pConfig) -> Result<Self, NetError> {
        let mut b = Endpoint::builder(presets::Minimal)
            .secret_key(cfg.secret_key)
            .relay_mode(cfg.relays.initial_mode());
        if cfg.accept {
            b = b.alpns(vec![IROH_ALPN.to_vec()]);
        }
        if !cfg.direct {
            if cfg.relays.is_disabled() {
                return Err(NetError::Config(
                    "iroh without direct paths needs a relay".into(),
                ));
            }
            b = b.clear_ip_transports();
        } else if !cfg.bind.is_empty() {
            b = b.clear_ip_transports();
            for a in &cfg.bind {
                b = b.bind_addr(*a).map_err(iroh_err)?;
            }
        }
        let ep = b.bind().await.map_err(iroh_err)?;
        let deferred = cfg.relays.deferred().to_vec();
        if !deferred.is_empty() {
            tokio::spawn(fallback_when_needed(
                ep.clone(),
                deferred,
                cfg.relays.fallback_after,
            ));
        }
        Ok(P2p {
            ep,
            relays: cfg.relays,
            conns: Arc::default(),
            linger: cfg.linger,
            connect_timeout: cfg.connect_timeout,
        })
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.ep
    }

    pub fn id(&self) -> EndpointId {
        self.ep.id()
    }

    /// The current address (endpoint id, home relay, direct addresses).
    pub fn addr(&self) -> EndpointAddr {
        self.ep.addr()
    }

    /// The local UDP sockets (for tests and diagnostics).
    pub fn bound_sockets(&self) -> Vec<SocketAddr> {
        self.ep.bound_sockets()
    }

    /// What the pairing ticket carries: the endpoint id and the relays this
    /// endpoint may be found on (empty when relays are off).
    pub fn ticket_addr(&self) -> IrohAddr {
        let mut relays: Vec<String> = self.addr().relay_urls().map(|u| u.to_string()).collect();
        for u in self.relays.all() {
            let s = u.to_string();
            if !relays.contains(&s) {
                relays.push(s);
            }
        }
        IrohAddr {
            endpoint_id: *self.id().as_bytes(),
            relays,
        }
    }

    /// Relay state now.
    pub fn relay_state(&self) -> RelayState {
        let status = self.ep.home_relay_status().get();
        RelayState {
            configured: !self.relays.is_disabled(),
            connected: status.iter().any(|s| s.is_connected()),
            last_error: status
                .iter()
                .find_map(|s| s.last_error().map(|e| format!("{}: {e}", s.url()))),
        }
    }

    pub fn relay_policy(&self) -> &RelayPolicy {
        &self.relays
    }

    /// Accepts connections and serves `handler` on each stream until the
    /// endpoint is closed. Needs [`P2pConfig::accept`]. Anyone can connect
    /// to an endpoint id, so what one peer and all peers together may hold
    /// is bounded: [`MAX_INCOMING`] connections, [`MAX_INCOMING_PER_PEER`]
    /// of one endpoint id, [`MAX_STREAMS_PER_CONNECTION`] requests at once
    /// on each.
    pub async fn serve<H: Handler>(&self, handler: H) {
        let total = Arc::new(Semaphore::new(MAX_INCOMING));
        let per_peer: Arc<Mutex<HashMap<EndpointId, usize>>> = Arc::default();
        while let Some(incoming) = self.ep.accept().await {
            let Ok(slot) = Arc::clone(&total).try_acquire_owned() else {
                log::debug!("iroh: too many connections, one refused");
                incoming.refuse();
                continue;
            };
            let h = handler.clone();
            let per_peer = Arc::clone(&per_peer);
            tokio::spawn(async move {
                let _slot = slot;
                let accepting = match incoming.accept() {
                    Ok(a) => a,
                    Err(e) => return log::debug!("iroh: incoming connection failed: {e}"),
                };
                let conn = match tokio::time::timeout(crate::server::HANDSHAKE_TIMEOUT, accepting)
                    .await
                {
                    Ok(Ok(c)) => c,
                    Ok(Err(e)) => return log::debug!("iroh: handshake failed: {e}"),
                    Err(_) => return log::debug!("iroh: handshake timed out"),
                };
                if conn.alpn() != IROH_ALPN {
                    conn.close(0u32.into(), b"unsupported ALPN");
                    return;
                }
                let id = conn.remote_id();
                let Some(_place) = PeerPlace::take(&per_peer, id, MAX_INCOMING_PER_PEER) else {
                    log::debug!("iroh: too many connections from {}", id.fmt_short());
                    conn.close(0u32.into(), b"too many connections");
                    return;
                };
                let peer = Peer::Iroh(id);
                let streams = Arc::new(Semaphore::new(MAX_STREAMS_PER_CONNECTION));
                loop {
                    // taken before the stream is accepted: a peer that opens
                    // more waits in QUIC's flow control
                    let permit = Arc::clone(&streams)
                        .acquire_owned()
                        .await
                        .expect("the semaphore is never closed");
                    let Ok((send, recv)) = conn.accept_bi().await else {
                        break;
                    };
                    let stream = IrohStream { send, recv };
                    let (peer, h) = (peer.clone(), h.clone());
                    tokio::spawn(async move {
                        serve_connection(stream, peer, Framing::Single, h).await;
                        drop(permit);
                    });
                }
            });
        }
    }

    /// The kept connection to `addr.id`, or a new one. A connection taken
    /// this way is not tracked for lingering; prefer [`P2p::send`].
    pub async fn connection(&self, addr: EndpointAddr) -> Result<Connection, NetError> {
        let id = addr.id;
        if let Some(c) = self.cached(id) {
            return Ok(c);
        }
        let conn = tokio::time::timeout(self.connect_timeout, self.ep.connect(addr, IROH_ALPN))
            .await
            .map_err(|_| NetError::Timeout)?
            .map_err(iroh_err)?;
        let mut m = self.conns.lock().expect("conns");
        // Another request may have connected meanwhile; keep the first.
        if let Some(k) = m.get(&id).filter(|k| k.conn.close_reason().is_none()) {
            conn.close(0u32.into(), b"duplicate");
            return Ok(k.conn.clone());
        }
        m.insert(
            id,
            Kept {
                conn: conn.clone(),
                busy: 0,
                generation: 0,
            },
        );
        Ok(conn)
    }

    fn cached(&self, id: EndpointId) -> Option<Connection> {
        let mut m = self.conns.lock().expect("conns");
        match m.get(&id) {
            Some(k) if k.conn.close_reason().is_none() => Some(k.conn.clone()),
            Some(_) => {
                m.remove(&id);
                None
            }
            None => None,
        }
    }

    /// Drops the kept connection to a peer; it closes once the requests
    /// still running on it are done.
    pub fn forget(&self, id: EndpointId) {
        self.conns.lock().expect("conns").remove(&id);
    }

    /// The open paths of the kept connection to `id`, the selected one
    /// marked; `None` without a kept connection (none yet, or it lingered
    /// out [`CONNECTION_LINGER`] after the last request).
    pub fn paths_to(&self, id: EndpointId) -> Option<Vec<PathSeen>> {
        let conn = self.cached(id)?;
        let seen = conn
            .paths()
            .iter()
            .map(|p| PathSeen {
                addr: p.remote_addr().clone(),
                selected: p.is_selected(),
            })
            .collect();
        Some(seen)
    }

    /// Number of connections kept right now (for tests and diagnostics).
    pub fn kept_connections(&self) -> usize {
        self.conns.lock().expect("conns").len()
    }

    /// Opens a fresh stream to the peer, reconnecting once if the kept
    /// connection turned out to be dead. Keep the [`Lease`] as long as the
    /// stream is in use: the connection lingers out only after the last
    /// lease is dropped.
    pub async fn open_stream(&self, addr: EndpointAddr) -> Result<(IrohStream, Lease), NetError> {
        let conn = self.connection(addr.clone()).await?;
        let conn = match conn.open_bi().await {
            Ok((send, recv)) => {
                return Ok((IrohStream { send, recv }, self.lease(addr.id, &conn)));
            }
            Err(e) => {
                log::debug!("iroh: kept connection unusable ({e}), reconnecting");
                self.forget(addr.id);
                self.connection(addr.clone()).await?
            }
        };
        let (send, recv) = conn.open_bi().await.map_err(iroh_err)?;
        Ok((IrohStream { send, recv }, self.lease(addr.id, &conn)))
    }

    fn lease(&self, id: EndpointId, conn: &Connection) -> Lease {
        let mut m = self.conns.lock().expect("conns");
        if let Some(k) = m
            .get_mut(&id)
            .filter(|k| k.conn.stable_id() == conn.stable_id())
        {
            k.busy += 1;
            k.generation += 1;
        }
        Lease {
            conns: self.conns.clone(),
            linger: self.linger,
            id,
            stable_id: conn.stable_id(),
        }
    }

    /// Sends one HTTP request over a new stream.
    pub async fn send<B>(
        &self,
        addr: EndpointAddr,
        req: Request<B>,
    ) -> Result<Response<Incoming>, NetError>
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<crate::BoxError>,
    {
        let host = format!("{}.iroh", addr.id.fmt_short());
        let (stream, lease) = self.open_stream(addr).await?;
        crate::client::send_on_with(stream, &host, req, lease).await
    }

    /// Closes all connections and the endpoint.
    pub async fn close(&self) {
        self.conns.lock().expect("conns").clear();
        self.ep.close().await;
    }
}

/// Adds `fallback` relays to `ep` once no relay has been connected for
/// `wait`, at the start or at any later time. Sleeps on iroh's relay
/// status watcher in between, which changes only when a relay connects or
/// fails; the only timer is the one-shot `wait` after a relay went away.
/// Ends after adding them, or with the endpoint.
async fn fallback_when_needed(ep: Endpoint, fallback: Vec<RelayUrl>, wait: Duration) {
    let mut status = ep.home_relay_status();
    let connected = |v: &[iroh::endpoint::RelayStatus]| v.iter().any(|s| s.is_connected());
    loop {
        // while a relay is connected: wait for it to go
        let mut now = status.get();
        while connected(&now) {
            now = tokio::select! {
                r = status.updated() => match r {
                    Ok(v) => v,
                    Err(_) => return,
                },
                _ = ep.closed() => return,
            };
        }
        // none is: it gets `wait` to come (back)
        let back = async {
            loop {
                match status.updated().await {
                    Ok(v) if connected(&v) => return,
                    Ok(_) => {}
                    Err(_) => std::future::pending::<()>().await,
                }
            }
        };
        let came = tokio::select! {
            r = tokio::time::timeout(wait, back) => r.is_ok(),
            _ = ep.closed() => return,
        };
        if came {
            continue;
        }
        log::info!("no relay connected for {wait:?}; adding the fallback relays");
        for url in fallback {
            ep.insert_relay(url.clone(), Arc::new(iroh::RelayConfig::from(url)))
                .await;
        }
        return;
    }
}

/// One open path of a connection as iroh reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathSeen {
    /// A relay URL or a direct IP address.
    pub addr: TransportAddr,
    /// This path carries the data now.
    pub selected: bool,
}

impl PathSeen {
    pub fn is_relay(&self) -> bool {
        self.addr.is_relay()
    }
}

/// Marks one request on a kept connection; dropped when the exchange is
/// over. The last one to go starts the linger timer, a one-shot sleep of
/// [`CONNECTION_LINGER`] that closes the connection unless it was used again.
pub struct Lease {
    conns: ConnMap,
    linger: Duration,
    id: EndpointId,
    stable_id: usize,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut m = self.conns.lock().expect("conns");
        let Some(k) = m
            .get_mut(&self.id)
            .filter(|k| k.conn.stable_id() == self.stable_id)
        else {
            return;
        };
        k.busy = k.busy.saturating_sub(1);
        if k.busy > 0 {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            // No runtime to time the linger: close right away.
            k.conn.close(0u32.into(), b"idle");
            m.remove(&self.id);
            return;
        };
        let (generation, conns, id, linger) =
            (k.generation, self.conns.clone(), self.id, self.linger);
        rt.spawn(async move {
            tokio::time::sleep(linger).await;
            let mut m = conns.lock().expect("conns");
            if m.get(&id)
                .is_some_and(|k| k.busy == 0 && k.generation == generation)
                && let Some(k) = m.remove(&id)
            {
                k.conn.close(0u32.into(), b"idle");
            }
        });
    }
}

/// Builds the address to dial from a pairing ticket's iroh part, with
/// `default_relays` when the ticket names none, plus known direct addresses.
pub fn endpoint_addr(
    ticket: &IrohAddr,
    default_relays: &[RelayUrl],
    direct: &[SocketAddr],
) -> Result<EndpointAddr, NetError> {
    let id = EndpointId::from_bytes(&ticket.endpoint_id)
        .map_err(|e| NetError::Config(format!("iroh endpoint id: {e}")))?;
    let relays: Vec<RelayUrl> = if ticket.relays.is_empty() {
        default_relays.to_vec()
    } else {
        RelayPolicy::parse_urls(ticket.relays.iter().map(String::as_str))
            .map_err(NetError::Config)?
    };
    Ok(EndpointAddr::from_parts(
        id,
        relays
            .into_iter()
            .map(TransportAddr::Relay)
            .chain(direct.iter().map(|a| TransportAddr::Ip(*a))),
    ))
}

/// One bidirectional QUIC stream as a byte stream for hyper. Shutting down
/// the write half finishes the send stream (the peer reads EOF).
pub struct IrohStream {
    pub send: SendStream,
    pub recv: RecvStream,
}

impl AsyncRead for IrohStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        AsyncRead::poll_read(Pin::new(&mut self.recv), cx, buf)
    }
}

impl AsyncWrite for IrohStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.send), cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.send), cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.send), cx)
    }
}
