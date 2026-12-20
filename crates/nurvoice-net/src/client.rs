//! The client side: the same `http::Request` over a TCP/TLS route or an
//! iroh route.
//!
//! Requests carry an origin-form URI (`/v1/sync?x=y`); a full URI is cut
//! down to path and query, and the `Host` header is set from the route.
//! Every request opens its own TCP connection or iroh stream; nothing is
//! pooled that could keep a timer alive.
//!
//! Two limits keep a request from hanging forever: TCP keepalive (and on
//! Linux `TCP_USER_TIMEOUT`) notices a peer that vanished, also during a
//! long poll, and once the request body is sent the node has
//! [`ANSWER_TIMEOUT`] plus the long poll's wait to send the response head
//! ([`AnswerWithin`]).

use crate::p2p::P2p;
use crate::{BoxError, NetError};
use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::header::{HOST, HeaderValue};
use hyper::{Request, Response, Uri};
use hyper_util::rt::TokioIo;
use iroh::EndpointAddr;
use rustls::pki_types::ServerName;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::Notify;

/// Upper bound for TCP connect plus TLS handshake.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a node may take for the response head once the whole request
/// body is sent, on top of a long poll's wait. Generous: a vanished peer is
/// noticed by keepalive; this catches a node that is there but stuck.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(120);

/// TCP keepalive: first probe after this much silence ...
pub const KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
/// ... then one probe per interval ...
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
/// ... and the connection is dropped after this many unanswered probes.
pub const KEEPALIVE_PROBES: u32 = 3;

/// Request extension: the response head may take this long after the
/// request body is sent, instead of [`ANSWER_TIMEOUT`] plus the `wait`
/// query parameter. For long polls whose wait is not in the query (a sync
/// request's `wait` field): [`AnswerWithin::long_poll`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnswerWithin(pub Duration);

impl AnswerWithin {
    /// A request the node holds open for up to `wait` on purpose.
    pub fn long_poll(wait: Duration) -> Self {
        AnswerWithin(ANSWER_TIMEOUT + wait)
    }

    /// The limit for `req`: its extension, or [`ANSWER_TIMEOUT`] plus the
    /// seconds of a `wait` query parameter
    /// ([`nurvoice_proto::endpoints::WAIT_PARAM`]).
    pub fn of<B>(req: &Request<B>) -> Duration {
        if let Some(a) = req.extensions().get::<AnswerWithin>() {
            return a.0;
        }
        let wait = req
            .uri()
            .query()
            .into_iter()
            .flat_map(|q| q.split('&'))
            .filter_map(|kv| kv.split_once('='))
            .find(|(k, _)| *k == nurvoice_proto::endpoints::WAIT_PARAM)
            .and_then(|(_, v)| v.parse::<u64>().ok())
            .unwrap_or(0);
        ANSWER_TIMEOUT + Duration::from_secs(wait)
    }
}

/// Turns on TCP keepalive ([`KEEPALIVE_IDLE`], [`KEEPALIVE_INTERVAL`],
/// [`KEEPALIVE_PROBES`]) and, where the system has it, `TCP_USER_TIMEOUT`
/// of the same length, so unacknowledged data does not hold a dead
/// connection for the system's 15 minutes either. The probes are sent by
/// the kernel and only while a connection is open and silent; nothing
/// wakes the process.
pub fn keepalive(tcp: &TcpStream) -> std::io::Result<()> {
    let sock = socket2::SockRef::from(tcp);
    let ka = socket2::TcpKeepalive::new().with_time(KEEPALIVE_IDLE);
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "windows",
        target_os = "freebsd",
    ))]
    let ka = ka
        .with_interval(KEEPALIVE_INTERVAL)
        .with_retries(KEEPALIVE_PROBES);
    sock.set_tcp_keepalive(&ka)?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    sock.set_tcp_user_timeout(Some(KEEPALIVE_IDLE + KEEPALIVE_INTERVAL * KEEPALIVE_PROBES))?;
    Ok(())
}

/// A node reached by URL: `https://host:port` with a pinned certificate, or
/// `http://127.0.0.1:port` on the same machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TcpRoute {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    /// SHA-256 of the node's certificate; required for `https`.
    pub pin: Option<[u8; 32]>,
}

/// Parse an address for a node before storing it or choosing a route.
/// `Uri::port_u16()` alone cannot tell an omitted port from an invalid one.
pub fn parse_node_uri(base_url: &str) -> Result<Uri, NetError> {
    let uri: Uri = base_url.trim().parse()
        .map_err(|e| NetError::Config(format!("invalid node URL: {e}")))?;
    let authority = uri.authority().ok_or_else(|| NetError::Config("node URL has no host".into()))?;
    let host_port = authority.as_str().rsplit('@').next().expect("at least one part");
    // The host includes IPv6 brackets, so only the suffix can contain a port.
    let suffix = &host_port[authority.host().len()..];
    if !suffix.is_empty() && !suffix.strip_prefix(':').is_some_and(|s| {
        s.bytes().all(|b| b.is_ascii_digit()) && uri.port_u16().is_some_and(|port| port != 0)
    }) {
        return Err(NetError::Config("node URL port must be a number from 1 to 65535".into()));
    }
    Ok(uri)
}

impl TcpRoute {
    /// Parses a base URL. `https` needs `pin` (there is no CA trust);
    /// `http` is allowed only to a loopback address.
    pub fn parse(base_url: &str, pin: Option<[u8; 32]>) -> Result<Self, NetError> {
        let uri = parse_node_uri(base_url)?;
        let tls = match uri.scheme_str() {
            Some("https") => true,
            Some("http") => false,
            _ => {
                return Err(NetError::Config(format!(
                    "URL {base_url:?}: scheme must be https or http"
                )));
            }
        };
        let host = uri
            .host()
            .ok_or_else(|| NetError::Config(format!("URL {base_url:?}: no host")))?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let port = uri.port_u16().unwrap_or(if tls {
            nurvoice_proto::endpoints::DEFAULT_PORT
        } else {
            80
        });
        if tls && pin.is_none() {
            return Err(NetError::Config(format!(
                "{base_url}: https needs the paired certificate fingerprint"
            )));
        }
        if !tls {
            let loopback = host == "localhost"
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback());
            if !loopback {
                return Err(NetError::Config(format!(
                    "{base_url}: plain http only to this machine"
                )));
            }
        }
        Ok(TcpRoute {
            tls,
            host,
            port,
            pin,
        })
    }

    /// `host:port` for the Host header (IPv6 in brackets).
    pub fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// The base URL back as text.
    pub fn url(&self) -> String {
        format!(
            "{}://{}",
            if self.tls { "https" } else { "http" },
            self.authority()
        )
    }

    /// Connects, does the TLS handshake if needed and sends the request.
    pub async fn send<B>(&self, req: Request<B>) -> Result<Response<Incoming>, NetError>
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<BoxError>,
    {
        let authority = self.authority();
        let connect = async {
            let tcp = TcpStream::connect((self.host.as_str(), self.port)).await?;
            let _ = tcp.set_nodelay(true);
            if let Err(e) = keepalive(&tcp) {
                log::debug!("TCP keepalive: {e}");
            }
            Ok::<_, NetError>(tcp)
        };
        let tcp = tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| NetError::Timeout)??;
        if !self.tls {
            return send_on(tcp, &authority, req).await;
        }
        let pin = self
            .pin
            .ok_or_else(|| NetError::Config("https without a pinned fingerprint".into()))?;
        let connector = tokio_rustls::TlsConnector::from(crate::tls::pinned_client_config(pin)?);
        // The pin decides trust; the name only has to be syntactically valid.
        let name = ServerName::try_from(self.host.clone())
            .unwrap_or_else(|_| ServerName::try_from("nurvoice.invalid").expect("static name"));
        let tls = match tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(name, tcp)).await {
            Err(_) => return Err(NetError::Timeout),
            Ok(Err(e)) => {
                return Err(match crate::tls::pin_mismatch(&e) {
                    Some(m) => NetError::PinMismatch {
                        expected: m.expected,
                        got: m.got,
                    },
                    None => NetError::Tls(e),
                });
            }
            Ok(Ok(s)) => s,
        };
        send_on(tls, &authority, req).await
    }
}

/// One way to a node.
#[derive(Clone, Debug)]
pub enum Route {
    Tcp(TcpRoute),
    Iroh(EndpointAddr),
}

impl std::fmt::Display for Route {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Route::Tcp(t) => f.write_str(&t.url()),
            Route::Iroh(a) => write!(f, "iroh:{}", a.id),
        }
    }
}

/// Sends requests over any [`Route`]; iroh routes need an endpoint.
#[derive(Clone, Debug, Default)]
pub struct Client {
    pub p2p: Option<P2p>,
}

impl Client {
    pub fn new(p2p: Option<P2p>) -> Self {
        Client { p2p }
    }

    pub async fn send<B>(
        &self,
        route: &Route,
        req: Request<B>,
    ) -> Result<Response<Incoming>, NetError>
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<BoxError>,
    {
        match route {
            Route::Tcp(t) => t.send(req).await,
            Route::Iroh(addr) => {
                let p2p = self
                    .p2p
                    .as_ref()
                    .ok_or_else(|| NetError::Config("iroh is not enabled".into()))?;
                p2p.send(addr.clone(), req).await
            }
        }
    }
}

/// HTTP/1.1 over an established byte stream: one request, its response.
/// The connection task lives until the response body is read or dropped.
pub async fn send_on<IO, B>(
    io: IO,
    authority: &str,
    req: Request<B>,
) -> Result<Response<Incoming>, NetError>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    B: hyper::body::Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<BoxError>,
{
    send_on_with(io, authority, req, ()).await
}

/// [`send_on`], holding `guard` until the exchange is over (response body
/// read or dropped), so that its `Drop` marks the stream as free again.
///
/// Once the request body is sent, the response head has to arrive within
/// [`AnswerWithin::of`] the request, else [`NetError::Timeout`].
pub async fn send_on_with<IO, B, G>(
    io: IO,
    authority: &str,
    mut req: Request<B>,
    guard: G,
) -> Result<Response<Incoming>, NetError>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    B: hyper::body::Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<BoxError>,
    G: Send + 'static,
{
    let pq = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/")
        .to_string();
    *req.uri_mut() = pq
        .parse()
        .map_err(|e| NetError::Config(format!("request path: {e}")))?;
    if !req.headers().contains_key(HOST) {
        let v =
            HeaderValue::from_str(authority).map_err(|e| NetError::Config(format!("host: {e}")))?;
        req.headers_mut().insert(HOST, v);
    }
    let limit = AnswerWithin::of(&req);
    let sent = Arc::new(Notify::new());
    let req = req.map(|b| SentSignal::new(b, sent.clone()));
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io)).await?;
    tokio::spawn(async move {
        if let Err(e) = conn.await {
            log::debug!("http client connection: {e}");
        }
        drop(guard);
    });
    let answer = sender.send_request(req);
    tokio::pin!(answer);
    tokio::select! {
        biased;
        r = &mut answer => return Ok(r?),
        _ = sent.notified() => {}
    }
    match tokio::time::timeout(limit, answer).await {
        Ok(r) => Ok(r?),
        Err(_) => Err(NetError::Timeout),
    }
}

/// A request body that tells `sent` once its last frame is handed out.
struct SentSignal<B> {
    inner: Pin<Box<B>>,
    sent: Arc<Notify>,
    told: AtomicBool,
}

impl<B: hyper::body::Body> SentSignal<B> {
    fn new(inner: B, sent: Arc<Notify>) -> Self {
        SentSignal {
            inner: Box::pin(inner),
            sent,
            told: AtomicBool::new(false),
        }
    }

    fn tell(&self) {
        if !self.told.swap(true, Ordering::Relaxed) {
            // notify_one keeps the permit when nobody waits yet
            self.sent.notify_one();
        }
    }
}

impl<B: hyper::body::Body> hyper::body::Body for SentSignal<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let r = this.inner.as_mut().poll_frame(cx);
        match &r {
            Poll::Ready(None) => this.tell(),
            Poll::Ready(Some(Ok(_))) if this.inner.is_end_stream() => this.tell(),
            _ => {}
        }
        r
    }

    fn is_end_stream(&self) -> bool {
        let end = self.inner.is_end_stream();
        if end {
            self.tell();
        }
        end
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

/// Reads a whole response body, refusing more than `limit` bytes.
pub async fn read_body(resp: Response<Incoming>, limit: usize) -> Result<Bytes, NetError> {
    let limited = http_body_util::Limited::new(resp.into_body(), limit);
    match limited.collect().await {
        Ok(c) => Ok(c.to_bytes()),
        Err(e) => match e.downcast::<hyper::Error>() {
            Ok(h) => Err(NetError::Http(*h)),
            Err(other) => Err(NetError::Config(format!("response body: {other}"))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// A server that reads requests until `\r\n\r\n` plus `body_len`
    /// bytes, then answers 200 after `delay`, or never with `None`.
    async fn slow_server(body_len: usize, delay: Option<Duration>) -> TcpRoute {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let n = s.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                            && buf.len() >= p + 4 + body_len
                        {
                            break;
                        }
                    }
                    let Some(d) = delay else {
                        // hold the connection open, never answer
                        let _ = s.read(&mut chunk).await;
                        return;
                    };
                    tokio::time::sleep(d).await;
                    let _ = s
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                        .await;
                    let _ = s.read(&mut chunk).await;
                });
            }
        });
        TcpRoute::parse(&format!("http://127.0.0.1:{port}"), None).unwrap()
    }

    #[test]
    fn the_answer_limit_follows_the_long_poll() {
        let plain = Request::get("/v1/jobs/x/result").body(()).unwrap();
        assert_eq!(AnswerWithin::of(&plain), ANSWER_TIMEOUT);
        let poll = Request::get("/v1/jobs/x/result?a=1&wait=55")
            .body(())
            .unwrap();
        assert_eq!(
            AnswerWithin::of(&poll),
            ANSWER_TIMEOUT + Duration::from_secs(55)
        );
        let mut sync = Request::post("/v1/sync").body(()).unwrap();
        sync.extensions_mut()
            .insert(AnswerWithin::long_poll(Duration::from_secs(1500)));
        assert_eq!(
            AnswerWithin::of(&sync),
            ANSWER_TIMEOUT + Duration::from_secs(1500)
        );
    }

    #[tokio::test]
    async fn a_node_that_never_answers_times_out() {
        let route = slow_server(0, None).await;
        let mut req = Request::get("/health")
            .body(http_body_util::Empty::<Bytes>::new())
            .unwrap();
        req.extensions_mut()
            .insert(AnswerWithin(Duration::from_millis(300)));
        let started = std::time::Instant::now();
        let r = route.send(req).await;
        assert!(matches!(r, Err(NetError::Timeout)), "{r:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn the_answer_limit_starts_after_the_body_is_sent() {
        // the body takes longer than the limit; the answer comes right after
        let route = slow_server(6, Some(Duration::from_millis(50))).await;
        let frames = slow_body(vec![b"abc".to_vec(), b"def".to_vec()]);
        let mut req = Request::post("/up")
            .header(hyper::header::CONTENT_LENGTH, 6)
            .body(frames)
            .unwrap();
        req.extensions_mut()
            .insert(AnswerWithin(Duration::from_millis(300)));
        let resp = route.send(req).await.expect("answered after the body");
        assert_eq!(resp.status(), 200);
    }

    /// A body that hands out its pieces 400 ms apart.
    fn slow_body(pieces: Vec<Vec<u8>>) -> SlowBody {
        SlowBody {
            pieces: pieces.into_iter().map(Bytes::from).collect(),
            sleep: None,
        }
    }

    struct SlowBody {
        pieces: std::collections::VecDeque<Bytes>,
        sleep: Option<Pin<Box<tokio::time::Sleep>>>,
    }

    impl hyper::body::Body for SlowBody {
        type Data = Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
            if self.pieces.is_empty() {
                return Poll::Ready(None);
            }
            let sleep = self
                .sleep
                .get_or_insert_with(|| Box::pin(tokio::time::sleep(Duration::from_millis(400))));
            if sleep.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            self.sleep = None;
            let piece = self.pieces.pop_front().expect("not empty");
            Poll::Ready(Some(Ok(hyper::body::Frame::data(piece))))
        }
    }

    #[tokio::test]
    async fn sockets_get_keepalive() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        keepalive(&tcp).unwrap();
        let sock = socket2::SockRef::from(&tcp);
        assert!(sock.keepalive().unwrap());
        #[cfg(target_os = "linux")]
        {
            assert_eq!(sock.tcp_keepalive_time().unwrap(), KEEPALIVE_IDLE);
            assert_eq!(sock.tcp_keepalive_interval().unwrap(), KEEPALIVE_INTERVAL);
            assert_eq!(sock.tcp_keepalive_retries().unwrap(), KEEPALIVE_PROBES);
            assert_eq!(
                sock.tcp_user_timeout().unwrap(),
                Some(Duration::from_secs(60))
            );
        }
    }

    #[test]
    fn only_a_missing_port_gets_the_default() {
        let pin = Some([7; 32]);
        for host in ["http://127.0.0.1", "http://[::1]", "https://pc.example", "https://[2001:db8::1]"] {
            for port in ["", "0", "00000", "65536", "99999", "hello", "+80", "-1"] {
                let url = format!("{host}:{port}/");
                assert!(TcpRoute::parse(&url, pin).is_err(), "{url}");
            }
            for port in [1, 65535] {
                assert_eq!(TcpRoute::parse(&format!("{host}:{port}"), pin).unwrap().port, port);
            }
            let default = if host.starts_with("https:") { 7473 } else { 80 };
            assert_eq!(TcpRoute::parse(host, pin).unwrap().port, default);
        }
    }

    #[test]
    fn route_urls() {
        let pin = Some([7u8; 32]);
        let r = TcpRoute::parse("https://192.0.2.20:7473", pin).unwrap();
        assert!(r.tls);
        assert_eq!(r.authority(), "192.0.2.20:7473");
        let r = TcpRoute::parse("https://[fd00::5]", pin).unwrap();
        assert_eq!(r.host, "fd00::5");
        assert_eq!(r.port, 7473);
        assert_eq!(r.url(), "https://[fd00::5]:7473");
        assert!(
            TcpRoute::parse("https://pc.netbird.cloud:7473", None).is_err(),
            "https without pin"
        );
        assert!(
            TcpRoute::parse("http://192.0.2.20:7473", None).is_err(),
            "plain http over the network"
        );
        assert!(TcpRoute::parse("http://127.0.0.1:7473", None).is_ok());
        assert!(TcpRoute::parse("ftp://x", pin).is_err());
    }
}
