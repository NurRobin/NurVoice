//! The node side: one [`Handler`] served on every transport.
//!
//! Each `serve_*` function runs until its task is aborted (an accept error
//! is logged, never fatal); connections are served on spawned tasks, at
//! most [`MAX_CONNECTIONS`] per listener and, from the network,
//! [`MAX_CONNECTIONS_PER_SOURCE`] per address. While nothing arrives
//! they sleep in `accept` and arm no timer (the header read timeout only
//! runs while a request head is being received on the network listeners).

use crate::{Body, Peer};
use hyper::body::Incoming;
use hyper::{Request, Response};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

/// How long a network peer may take for the TLS handshake and for a request
/// head; protects the listener from connections that never speak.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);

/// Connections one listener serves at once; further peers wait in the
/// kernel's backlog until one ends.
pub const MAX_CONNECTIONS: usize = 512;

/// Connections one network address (IPv4) or /64 (IPv6) holds on a TCP
/// listener at once; a further one is closed at once. Without it a single
/// peer that needs no token for it could take every slot of the listener.
/// Loopback is not counted.
pub const MAX_CONNECTIONS_PER_SOURCE: usize = 32;

/// Pause after an accept error that is not about a single peer (out of file
/// descriptors, out of memory): retrying at once would spin.
const ACCEPT_PAUSE: Duration = Duration::from_millis(250);

/// The node API: takes any request, always produces a response (errors are
/// responses with [`nurvoice_proto::api::ErrorBody`]). The request carries
/// its [`Peer`] in the extensions.
pub trait Handler: Clone + Send + Sync + 'static {
    fn call(&self, req: Request<Incoming>) -> impl Future<Output = Response<Body>> + Send;
}

impl<F, Fut> Handler for F
where
    F: Fn(Request<Incoming>) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Response<Body>> + Send,
{
    fn call(&self, req: Request<Incoming>) -> impl Future<Output = Response<Body>> + Send {
        self(req)
    }
}

/// How one connection is framed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Framing {
    /// Keep-alive HTTP/1.1 (TCP, TLS, Unix socket).
    KeepAlive,
    /// Exactly one request, then the stream ends (an iroh stream).
    Single,
}

/// Serves HTTP/1.1 on one already accepted byte stream.
pub async fn serve_connection<IO, H>(io: IO, peer: Peer, framing: Framing, handler: H)
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    H: Handler,
{
    let network = !peer.is_local();
    let svc = hyper::service::service_fn(move |mut req: Request<Incoming>| {
        let handler = handler.clone();
        req.extensions_mut().insert(peer.clone());
        async move { Ok::<_, std::convert::Infallible>(handler.call(req).await) }
    });
    let mut b = hyper::server::conn::http1::Builder::new();
    b.keep_alive(framing == Framing::KeepAlive);
    if network {
        b.timer(TokioTimer::new())
            .header_read_timeout(HANDSHAKE_TIMEOUT);
    }
    if let Err(e) = b.serve_connection(TokioIo::new(io), svc).await {
        log::debug!("http connection ended: {e}");
    }
}

/// Accepts until the task is aborted. An accept error never ends the loop:
/// it is logged, and unless it concerns just one peer the loop pauses.
/// Each connection holds one of `limit` slots while it is served.
async fn accept_loop<A, F, Fut, C, CF>(mut accept: F, limit: usize, mut serve: C)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = std::io::Result<A>>,
    C: FnMut(A) -> CF,
    CF: Future<Output = ()> + Send + 'static,
{
    let slots = Arc::new(Semaphore::new(limit.max(1)));
    loop {
        let slot = Arc::clone(&slots)
            .acquire_owned()
            .await
            .expect("the semaphore is never closed");
        match accept().await {
            Ok(a) => {
                let conn = serve(a);
                tokio::spawn(async move {
                    conn.await;
                    drop(slot);
                });
            }
            Err(e) if peer_error(&e) => log::debug!("accept: {e}"),
            Err(e) => {
                log::warn!("accept failed, pausing: {e}");
                tokio::time::sleep(ACCEPT_PAUSE).await;
            }
        }
    }
}

/// What connections are counted by: an IPv4 address or an IPv6 /64.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SourceKey {
    V4(Ipv4Addr),
    V6([u8; 8]),
}

impl SourceKey {
    /// `None` for loopback, which is not counted.
    fn of(ip: IpAddr) -> Option<Self> {
        let ip = ip.to_canonical();
        if ip.is_loopback() {
            return None;
        }
        Some(match ip {
            IpAddr::V4(a) => SourceKey::V4(a),
            IpAddr::V6(a) => {
                let mut net = [0u8; 8];
                net.copy_from_slice(&a.octets()[..8]);
                SourceKey::V6(net)
            }
        })
    }
}

/// Open connections per source of one listener.
#[derive(Clone, Default)]
struct Sources(Arc<Mutex<HashMap<SourceKey, usize>>>);

impl Sources {
    /// A place for one more connection from `ip`: `Ok(None)` for loopback,
    /// `Err` when the source already holds `limit`.
    fn take(&self, ip: IpAddr, limit: usize) -> Result<Option<SourceSlot>, ()> {
        let Some(key) = SourceKey::of(ip) else {
            return Ok(None);
        };
        let mut m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let n = m.entry(key).or_insert(0);
        if *n >= limit {
            return Err(());
        }
        *n += 1;
        Ok(Some(SourceSlot {
            sources: self.clone(),
            key,
        }))
    }
}

/// One counted connection; dropping it frees the place.
struct SourceSlot {
    sources: Sources,
    key: SourceKey,
}

impl Drop for SourceSlot {
    fn drop(&mut self) {
        let mut m = self.sources.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = m.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.key);
            }
        }
    }
}

/// An accept error that ends one incoming connection, not the listener.
fn peer_error(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::*;
    matches!(
        e.kind(),
        ConnectionAborted | ConnectionReset | ConnectionRefused | Interrupted | WouldBlock
    )
}

/// Plain HTTP on a TCP listener (meant for 127.0.0.1; a non-loopback peer
/// is reported as [`Peer::Tcp`] and is not local). Runs until the task is
/// aborted; the result is never an error.
pub async fn serve_tcp<H: Handler>(listener: TcpListener, handler: H) -> std::io::Result<()> {
    let sources = Sources::default();
    accept_loop(
        || listener.accept(),
        MAX_CONNECTIONS,
        |(stream, addr): (tokio::net::TcpStream, std::net::SocketAddr)| {
            let _ = stream.set_nodelay(true);
            // a long poll of a client that vanished ends instead of
            // holding its slot until the wait runs out
            let _ = crate::client::keepalive(&stream);
            let place = sources.take(addr.ip(), MAX_CONNECTIONS_PER_SOURCE);
            let h = handler.clone();
            async move {
                match place {
                    Ok(_place) => {
                        serve_connection(stream, Peer::Tcp(addr), Framing::KeepAlive, h).await
                    }
                    Err(()) => log::debug!("{addr}: too many connections from this address"),
                }
            }
        },
    )
    .await;
    Ok(())
}

/// HTTPS on a TCP listener with the node's self-signed certificate
/// ([`crate::tls::NodeCert::acceptor`]). Runs until the task is aborted.
pub async fn serve_tls<H: Handler>(
    listener: TcpListener,
    acceptor: tokio_rustls::TlsAcceptor,
    handler: H,
) -> std::io::Result<()> {
    let sources = Sources::default();
    accept_loop(
        || listener.accept(),
        MAX_CONNECTIONS,
        |(stream, addr): (tokio::net::TcpStream, std::net::SocketAddr)| {
            let _ = stream.set_nodelay(true);
            // a long poll of a client that vanished ends instead of
            // holding its slot until the wait runs out
            let _ = crate::client::keepalive(&stream);
            let acceptor = acceptor.clone();
            let h = handler.clone();
            let place = sources.take(addr.ip(), MAX_CONNECTIONS_PER_SOURCE);
            async move {
                // held until the connection ends
                let Ok(_place) = place else {
                    return log::debug!("{addr}: too many connections from this address");
                };
                match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                    Ok(Ok(tls)) => {
                        serve_connection(tls, Peer::Tls(addr), Framing::KeepAlive, h).await
                    }
                    Ok(Err(e)) => log::debug!("TLS handshake from {addr} failed: {e}"),
                    Err(_) => log::debug!("TLS handshake from {addr} timed out"),
                }
            }
        },
    )
    .await;
    Ok(())
}

/// Plain HTTP on a Unix socket. Runs until the task is aborted.
#[cfg(unix)]
pub async fn serve_unix<H: Handler>(
    listener: tokio::net::UnixListener,
    handler: H,
) -> std::io::Result<()> {
    accept_loop(
        || listener.accept(),
        MAX_CONNECTIONS,
        |(stream, _): (tokio::net::UnixStream, tokio::net::unix::SocketAddr)| {
            serve_connection(stream, Peer::Unix, Framing::KeepAlive, handler.clone())
        },
    )
    .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn one_source_holds_only_its_share() {
        let s = Sources::default();
        let a: IpAddr = "192.0.2.7".parse().unwrap();
        let held: Vec<_> = (0..3).map(|_| s.take(a, 3).unwrap()).collect();
        assert!(s.take(a, 3).is_err(), "the fourth from one address");
        // another address, and loopback, are not held up by it
        assert!(s.take("192.0.2.8".parse().unwrap(), 3).is_ok());
        assert!(s.take("127.0.0.1".parse().unwrap(), 0).unwrap().is_none());
        assert!(
            s.take("::ffff:127.0.0.1".parse().unwrap(), 0)
                .unwrap()
                .is_none()
        );
        // IPv6 counts by /64
        let v6: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let _one = s.take(v6, 1).unwrap();
        assert!(s.take("2001:db8:1:2:ffff::9".parse().unwrap(), 1).is_err());
        assert!(s.take("2001:db8:1:3::1".parse().unwrap(), 1).is_ok());
        // a closed connection frees its place
        drop(held);
        assert!(s.take(a, 3).is_ok());
        assert!(s.0.lock().unwrap().len() <= 2);
    }

    #[tokio::test]
    async fn accept_errors_do_not_end_the_listener() {
        // popped from the back
        let script = Mutex::new(vec![
            Ok(3),
            Err(std::io::Error::other("anything else")),
            Ok(2),
            Err(std::io::ErrorKind::ConnectionAborted.into()),
            Err(std::io::Error::from_raw_os_error(24)), // EMFILE
            Ok(1),
        ]);
        let served = Arc::new(Mutex::new(Vec::new()));
        let s2 = served.clone();
        let run = accept_loop(
            || {
                let next = script.lock().unwrap().pop();
                async move {
                    match next {
                        Some(r) => r,
                        None => std::future::pending().await,
                    }
                }
            },
            4,
            move |n: u32| {
                let s = s2.clone();
                async move { s.lock().unwrap().push(n) }
            },
        );
        let _ = tokio::time::timeout(Duration::from_secs(2), run).await;
        assert_eq!(*served.lock().unwrap(), vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn connections_beyond_the_limit_wait_for_a_slot() {
        let accepted = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let (a2, r2) = (accepted.clone(), release.clone());
        let task = tokio::spawn(accept_loop(
            move || {
                a2.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok(()))
            },
            2,
            move |()| {
                let r = r2.clone();
                async move { r.notified().await }
            },
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            2,
            "two slots, two connections"
        );
        release.notify_one();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 3, "a slot came free");
        task.abort();
    }
}
