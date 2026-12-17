//! NurVoice transport: how a client reaches a node and how a node answers.
//!
//! One HTTP/1.1 API ([`nurvoice_proto::endpoints`]) runs over every way in:
//!
//! - loopback TCP and the Unix socket (plain HTTP; without a token only
//!   over the Unix socket, see [`Peer::may_skip_token`]),
//! - TCP with TLS on the home network or a VPN address; the certificate is
//!   self-signed and the client pins its SHA-256 ([`tls`]),
//! - an iroh QUIC connection with the ALPN [`nurvoice_proto::endpoints::IROH_ALPN`],
//!   one bidirectional stream per request ([`p2p`]).
//!
//! The node side is one [`Handler`] for all of them ([`server`]); it learns
//! where a request came from through the [`Peer`] request extension. The
//! client side ([`client`]) sends the same `http::Request` over a TCP/TLS
//! route or an iroh route, and [`route`] picks the route in the order home
//! network (Bonjour, [`discovery`]) -> configured URLs -> iroh, explaining
//! why a node is unreachable when no route works.
//!
//! Idle cost: nothing here runs a timer while idle. The servers sleep in
//! `accept`, the Bonjour responder only wakes for mDNS packets (and is
//! restarted on address notifications, [`ifwatch`]), the relay fallback
//! arms a one-shot timeout only while no relay is connected. What iroh
//! itself needs while an endpoint is bound is listed in [`p2p`].

pub mod client;
pub mod discovery;
pub mod ifwatch;
pub mod introduce;
pub mod keys;
pub mod p2p;
pub mod relay;
pub mod route;
pub mod server;
pub mod tls;

use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Full, combinators::BoxBody};
use std::net::SocketAddr;

pub use iroh;

/// Error type inside response and request bodies.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The body type handlers answer with (and clients may send).
pub type Body = BoxBody<Bytes, BoxError>;

/// A complete body from bytes.
pub fn full(data: impl Into<Bytes>) -> Body {
    Full::new(data.into()).map_err(|e| match e {}).boxed()
}

/// An empty body.
pub fn empty() -> Body {
    Empty::new().map_err(|e| match e {}).boxed()
}

/// Where a request came from; the servers put it into the request's
/// extensions (`req.extensions().get::<Peer>()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Peer {
    /// Plain TCP, no TLS. Counts as local only from a loopback address.
    Tcp(SocketAddr),
    /// TCP with TLS (home network, VPN).
    Tls(SocketAddr),
    /// The Unix socket.
    Unix,
    /// An iroh connection; the remote's endpoint id is authenticated by QUIC.
    Iroh(iroh::EndpointId),
}

impl Peer {
    /// On this machine: loopback without TLS or the Unix socket. Not by
    /// itself a reason to skip the token, see [`Peer::may_skip_token`].
    pub fn is_local(&self) -> bool {
        match self {
            Peer::Tcp(a) => a.ip().is_loopback(),
            Peer::Unix => true,
            Peer::Tls(_) | Peer::Iroh(_) => false,
        }
    }

    /// May skip the token by default: only the Unix socket, whose file mode
    /// decides who connects. Every process and every browser page on the
    /// machine reaches a loopback port, and a reverse proxy on the same
    /// host makes network traffic look like loopback; a handler that
    /// allows tokenless loopback TCP does so by its own configuration.
    pub fn may_skip_token(&self) -> bool {
        matches!(self, Peer::Unix)
    }
}

/// Error of the transport layer (not of the API: an API error is a non-2xx
/// response with [`nurvoice_proto::api::ErrorBody`]).
#[derive(Debug)]
pub enum NetError {
    /// Bad address, URL or configuration.
    Config(String),
    /// TCP connect, socket or file error.
    Io(std::io::Error),
    /// The TLS certificate does not match the pinned fingerprint.
    PinMismatch { expected: [u8; 32], got: [u8; 32] },
    /// TLS handshake failed for another reason.
    Tls(std::io::Error),
    /// iroh bind, connect or stream error.
    Iroh(String),
    /// HTTP framing error.
    Http(hyper::Error),
    /// No answer in time.
    Timeout,
}

impl std::fmt::Display for NetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NetError::Config(m) => write!(f, "configuration: {m}"),
            NetError::Io(e) => write!(f, "network: {e}"),
            NetError::PinMismatch { expected, got } => write!(
                f,
                "TLS certificate {} does not match the paired fingerprint {}",
                nurvoice_proto::pairing::fingerprint_hex(got),
                nurvoice_proto::pairing::fingerprint_hex(expected)
            ),
            NetError::Tls(e) => write!(f, "TLS: {e}"),
            NetError::Iroh(m) => write!(f, "iroh: {m}"),
            NetError::Http(e) => write!(f, "HTTP: {e}"),
            NetError::Timeout => f.write_str("timed out"),
        }
    }
}

impl std::error::Error for NetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            NetError::Io(e) | NetError::Tls(e) => Some(e),
            NetError::Http(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for NetError {
    fn from(e: std::io::Error) -> Self {
        NetError::Io(e)
    }
}

impl From<hyper::Error> for NetError {
    fn from(e: hyper::Error) -> Self {
        NetError::Http(e)
    }
}

#[cfg(test)]
mod tests {
    use super::Peer;

    #[test]
    fn only_the_unix_socket_skips_the_token() {
        let lo: std::net::SocketAddr = "127.0.0.1:7473".parse().unwrap();
        assert!(Peer::Unix.may_skip_token());
        assert!(Peer::Tcp(lo).is_local());
        assert!(!Peer::Tcp(lo).may_skip_token());
        assert!(!Peer::Tcp("[::1]:7473".parse().unwrap()).may_skip_token());
        assert!(!Peer::Tls(lo).may_skip_token());
        assert!(!Peer::Tls(lo).is_local());
    }
}
