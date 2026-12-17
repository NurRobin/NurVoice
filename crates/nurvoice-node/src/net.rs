//! The node behind nurvoice-net: one [`nurvoice_net::server::Handler`] for
//! loopback TCP, the Unix socket, TLS on the network and iroh streams.
//!
//! nurvoice-net tags each request with its own [`nurvoice_net::Peer`]; the
//! handler turns it into the node's [`Peer`] so the token rules see the same
//! "local or network" answer on every transport.

use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll};

use axum::Router;
use http_body_util::BodyExt;
use hyper::body::{Body as HttpBody, Bytes, Frame, Incoming, SizeHint};
use hyper::{Request, Response};
use nurvoice_net::server::Handler;
use nurvoice_net::{BoxError, Peer as NetPeer};
use tower::ServiceExt;

use crate::auth::Peer;
use crate::server::Node;

impl From<&NetPeer> for Peer {
    fn from(p: &NetPeer) -> Self {
        match p {
            // plain TCP is local only from a loopback address
            NetPeer::Tcp(addr) => Peer::tcp(*addr),
            // TLS is the network listener, also when dialed via loopback
            NetPeer::Tls(addr) => Peer {
                local: false,
                addr: Some(*addr),
                key: None,
            },
            NetPeer::Unix => Peer::local(),
            // QUIC authenticated the remote's key: a grant binds to it
            NetPeer::Iroh(id) => Peer::iroh(*id.as_bytes()),
        }
    }
}

/// The node's router as a nurvoice-net handler ([`Node::net_handler`]).
#[derive(Clone)]
pub struct NetHandler {
    router: Router,
}

impl Node {
    /// The handler to pass to `nurvoice_net::server::serve_*` and
    /// `nurvoice_net::p2p::P2p::serve`.
    pub fn net_handler(&self) -> NetHandler {
        NetHandler::for_router(self.router())
    }
}

impl NetHandler {
    /// Any axum router behind nurvoice-net with the same peer mapping, for
    /// a server that wraps the node's router in routes of its own.
    pub fn for_router(router: Router) -> Self {
        NetHandler { router }
    }
}

impl Handler for NetHandler {
    fn call(
        &self,
        mut req: Request<Incoming>,
    ) -> impl Future<Output = Response<nurvoice_net::Body>> + Send {
        // A request without a transport tag counts as network.
        let peer = req
            .extensions()
            .get::<NetPeer>()
            .map(Peer::from)
            .unwrap_or(Peer::network());
        req.extensions_mut().insert(peer);
        let router = self.router.clone();
        async move {
            let resp = match router.oneshot(req.map(axum::body::Body::new)).await {
                Ok(r) => r,
                Err(never) => match never {},
            };
            resp.map(|b| SyncBody(Mutex::new(b)).map_err(BoxError::from).boxed())
        }
    }
}

/// nurvoice-net's body type must be `Sync`, axum's is only `Send`. The
/// mutex is never contended: polling goes through `&mut`.
struct SyncBody(Mutex<axum::body::Body>);

impl HttpBody for SyncBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let body = self
            .get_mut()
            .0
            .get_mut()
            .unwrap_or_else(|p| p.into_inner());
        Pin::new(body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.0.lock().is_ok_and(|b| b.is_end_stream())
    }

    fn size_hint(&self) -> SizeHint {
        self.0.lock().map(|b| b.size_hint()).unwrap_or_default()
    }
}
