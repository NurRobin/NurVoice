//! The HTTP server around the API router: connections bounded in total and
//! per peer address, a deadline for request heads (also while a kept-alive
//! connection waits for its next request), one for whole requests, open
//! requests bounded per client address, and a drain on shutdown.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use nurvoice_proto::api::{ApiError, ErrorCode};
use nurvoice_proto::endpoints::MAX_WAIT_SECS;

use crate::Shared;
use crate::config::IpCidr;
use crate::http::{Failure, client_ip};
use crate::limit::IpKey;

/// Requests one client address has open at once; behind a trusted proxy
/// the forwarded address counts.
pub const REQUESTS_PER_CLIENT: usize = 32;
/// What a request other than a bridge upload may take in all, body
/// included; a long-poll waits up to `MAX_WAIT_SECS` of it. A bridge upload
/// is held to its minimum rate by the bridge instead.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(MAX_WAIT_SECS as u64 + 30);
/// How long open requests may still finish after the shutdown signal.
const DRAIN: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub struct Limits {
    /// Connections served at once; further clients wait in the backlog.
    pub max_connections: usize,
    /// Connections one peer address (IPv6 by its /64) may hold, before it
    /// takes one of `max_connections`. Trusted proxies count only against
    /// the total; their clients are bounded per request.
    pub per_peer: usize,
    /// For a request head, and for the next one on a kept-alive connection.
    pub header_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_connections: 4096,
            per_peer: 64,
            header_timeout: Duration::from_secs(20),
        }
    }
}

/// Counts what each address holds open, up to a limit.
pub struct Counter {
    open: Mutex<HashMap<IpKey, usize>>,
    limit: usize,
}

/// One counted place; given back on drop.
pub struct Ticket {
    counter: Arc<Counter>,
    key: IpKey,
}

impl Counter {
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            open: Mutex::default(),
            limit: limit.max(1),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<IpKey, usize>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A place for `key`, or `None` when it holds its limit.
    pub fn enter(self: &Arc<Self>, key: IpKey) -> Option<Ticket> {
        let mut open = self.lock();
        let n = open.entry(key).or_insert(0);
        if *n >= self.limit {
            return None;
        }
        *n += 1;
        Some(Ticket {
            counter: self.clone(),
            key,
        })
    }

    pub fn tracked(&self) -> usize {
        self.lock().len()
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut open = self.counter.lock();
        if let Some(n) = open.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.key);
            }
        }
    }
}

/// Middleware: open requests per client address, and the request deadline.
pub async fn bound_requests(State(s): State<Shared>, req: Request, next: Next) -> Response {
    if let Some(push) = &s.push {
        push.prune_activities();
    }
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
    let _ticket = match peer {
        Some(p) => {
            let client = IpKey::from(client_ip(p, req.headers(), &s.trusted_proxies));
            match s.in_flight.enter(client) {
                Some(t) => Some(t),
                None => {
                    return Failure(
                        ApiError::new(
                            ErrorCode::RateLimited,
                            "too many open requests from this address",
                        )
                        .with_retry(5),
                    )
                    .into_response();
                }
            }
        }
        None => None,
    };
    if req.method() == Method::PUT {
        return next.run(req).await;
    }
    match tokio::time::timeout(REQUEST_TIMEOUT, next.run(req)).await {
        Ok(r) => r,
        Err(_) => Failure::new(ErrorCode::BadRequest, "the request took too long").into_response(),
    }
}

/// Serves `app` until `shutdown` resolves, then lets open requests finish
/// (up to 30 s). Accept errors are logged and never end the loop.
pub async fn serve_with(
    listener: tokio::net::TcpListener,
    app: Router,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    limits: Limits,
    trusted: Vec<IpCidr>,
) -> std::io::Result<()> {
    use hyper_util::rt::{TokioIo, TokioTimer};
    use tower::ServiceExt;

    let slots = Arc::new(tokio::sync::Semaphore::new(limits.max_connections.max(1)));
    let peers = Counter::new(limits.per_peer);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    tokio::pin!(shutdown);
    loop {
        let (stream, peer) = tokio::select! {
            _ = &mut shutdown => break,
            a = listener.accept() => match a {
                Ok(a) => a,
                Err(e) => {
                    use std::io::ErrorKind::*;
                    if !matches!(e.kind(), ConnectionAborted | ConnectionReset | Interrupted) {
                        tracing::warn!("accept failed, pausing: {e}");
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                    continue;
                }
            },
        };
        let proxy = trusted.iter().any(|n| n.contains(peer.ip().to_canonical()));
        let ticket = if proxy {
            None
        } else {
            match peers.enter(IpKey::from(peer.ip())) {
                Some(t) => Some(t),
                None => {
                    tracing::debug!("{peer}: too many connections, closed");
                    continue;
                }
            }
        };
        let slot = tokio::select! {
            _ = &mut shutdown => break,
            s = slots.clone().acquire_owned() => s.expect("the semaphore is never closed"),
        };
        let _ = stream.set_nodelay(true);
        let (app, mut stop) = (app.clone(), stop_rx.clone());
        let header_timeout = limits.header_timeout;
        tokio::spawn(async move {
            let svc = hyper::service::service_fn(
                move |mut req: axum::http::Request<hyper::body::Incoming>| {
                    req.extensions_mut().insert(ConnectInfo(peer));
                    app.clone().oneshot(req)
                },
            );
            let mut b = hyper::server::conn::http1::Builder::new();
            b.timer(TokioTimer::new()).header_read_timeout(header_timeout);
            let conn = b.serve_connection(TokioIo::new(stream), svc);
            tokio::pin!(conn);
            tokio::select! {
                r = conn.as_mut() => {
                    if let Err(e) = r {
                        tracing::debug!("connection from {peer}: {e}");
                    }
                }
                // set once, to true; a dropped sender means the same
                _ = stop.changed() => {
                    conn.as_mut().graceful_shutdown();
                    let _ = conn.await;
                }
            }
            drop(slot);
            drop(ticket);
        });
    }
    let _ = stop_tx.send(true);
    let all = u32::try_from(limits.max_connections.max(1)).unwrap_or(u32::MAX);
    let _ = tokio::time::timeout(DRAIN, slots.acquire_many(all)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    async fn start(limits: Limits) -> (SocketAddr, tokio::sync::oneshot::Sender<()>) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let app = Router::new().route("/health", get(|| async { "ok" }));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(serve_with(
            l,
            app,
            async {
                let _ = rx.await;
            },
            limits,
            Vec::new(),
        ));
        (addr, tx)
    }

    /// Waits for the server to close `c`; true when it did within 5 s.
    async fn closed(c: &mut TcpStream) -> bool {
        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), c.read_to_end(&mut buf))
            .await
            .is_ok()
    }

    async fn health(c: &mut TcpStream, close: bool) -> String {
        let conn = if close { "close" } else { "keep-alive" };
        c.write_all(format!("GET /health HTTP/1.1\r\nhost: x\r\nconnection: {conn}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut answer = vec![0u8; 1024];
        let n = tokio::time::timeout(Duration::from_secs(5), c.read(&mut answer))
            .await
            .unwrap()
            .unwrap();
        String::from_utf8_lossy(&answer[..n]).into_owned()
    }

    #[tokio::test]
    async fn silent_and_idle_clients_are_dropped_and_others_are_served() {
        let (addr, stop) = start(Limits {
            max_connections: 1,
            per_peer: 4,
            header_timeout: Duration::from_millis(300),
        })
        .await;
        // holds the only slot and says nothing
        let mut silent = TcpStream::connect(addr).await.unwrap();
        assert!(closed(&mut silent).await, "a silent connection is closed");
        // one request, then idle on the kept-alive connection
        let mut idle = TcpStream::connect(addr).await.unwrap();
        assert!(health(&mut idle, false).await.starts_with("HTTP/1.1 200"));
        assert!(closed(&mut idle).await, "an idle kept-alive connection is closed");
        // the slot is free again
        let mut c = TcpStream::connect(addr).await.unwrap();
        assert!(health(&mut c, true).await.ends_with("ok"));
        stop.send(()).unwrap();
    }

    #[tokio::test]
    async fn one_peer_cannot_take_every_connection() {
        let (addr, stop) = start(Limits {
            max_connections: 8,
            per_peer: 2,
            header_timeout: Duration::from_secs(30),
        })
        .await;
        let _a = TcpStream::connect(addr).await.unwrap();
        let _b = TcpStream::connect(addr).await.unwrap();
        // the third from the same address is closed at once
        let mut third = TcpStream::connect(addr).await.unwrap();
        assert!(closed(&mut third).await);
        drop(_a);
        // a place came free (the server notices the close first)
        let mut again = None;
        for _ in 0..50 {
            let mut c = TcpStream::connect(addr).await.unwrap();
            let mut probe = [0u8; 1];
            c.write_all(b"GET /health HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
                .await
                .unwrap();
            if let Ok(Ok(n)) =
                tokio::time::timeout(Duration::from_millis(200), c.read(&mut probe)).await
                && n == 1
            {
                again = Some(c);
                break;
            }
        }
        assert!(again.is_some(), "served again after a connection closed");
        stop.send(()).unwrap();
    }

    #[test]
    fn tickets_count_and_give_back() {
        let c = Counter::new(2);
        let k = IpKey::from(std::net::IpAddr::from([192, 0, 2, 1]));
        let a = c.enter(k).unwrap();
        let _b = c.enter(k).unwrap();
        assert!(c.enter(k).is_none());
        drop(a);
        assert!(c.enter(k).is_some());
        drop(_b);
        assert_eq!(c.tracked(), 0);
    }
}
