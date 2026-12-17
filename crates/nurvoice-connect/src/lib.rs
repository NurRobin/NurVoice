//! NurVoice Connect: the small optional service for what a phone cannot do
//! alone, without accounts and without content.
//!
//! - Push gateway (`/connect/v1/push/...`): APNs token -> anonymous handle,
//!   content-free pushes on a node's request.
//! - Gate (`/connect/v1/grant`, off unless `[gate]` is configured): signs
//!   short-lived grants for devices that prove a genuine app (App Attest,
//!   AppTransaction).
//! - iroh relay (feature `relay`): the stock relay on its own ports.
//! - Bridge (feature `bridge`, off in the config by default): mailboxes for
//!   end-to-end encrypted objects with long-poll.
//!
//! Wire types come from `nurvoice_proto::connect`; errors are
//! `nurvoice_proto::api::ErrorBody`.

mod activity;
pub mod apns;
pub mod apptxn;
pub mod attest;
#[cfg(feature = "bridge")]
pub mod bridge;
pub mod config;
pub mod gate;
pub mod http;
pub mod limit;
pub mod push;
#[cfg(feature = "relay")]
pub mod relay;
pub mod server;
pub mod store;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use nurvoice_proto::endpoints::{
    CONNECT_GRANT, CONNECT_GRANT_FORGET, CONNECT_GRANT_KEY, CONNECT_PUSH_ACTIVITY, CONNECT_PUSH_REGISTER,
    CONNECT_PUSH_WAKE,
};

use crate::config::{AttestMode, Config};
use crate::http::{HttpResult, client_ip, guard};
use crate::limit::{IpKey, RateLimiter};
use crate::push::PushService;

/// Largest JSON body on the push endpoints.
const PUSH_BODY_LIMIT: usize = 16 * 1024;
/// Largest grant request: an attestation object is about 6 KB in base64,
/// an AppTransaction about 4 KB.
const GRANT_BODY_LIMIT: usize = 64 * 1024;

/// Makes ring the process-wide rustls provider (iroh-relay and reqwest
/// look it up).
// rustls deprecates the ring provider for lacking post-quantum key exchange; that
// needs aws-lc-rs, which pulls in a C toolchain, so ring stays on purpose.
#[allow(deprecated)]
pub fn install_crypto() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

pub struct AppState {
    /// Proxies whose `X-Forwarded-For` counts; empty: none.
    pub trusted_proxies: Vec<config::IpCidr>,
    pub per_ip: RateLimiter<IpKey>,
    /// Open requests per client address.
    pub in_flight: Arc<server::Counter>,
    pub push: Option<Arc<PushService>>,
    pub gate: Option<Arc<gate::Gate>>,
    #[cfg(feature = "bridge")]
    pub bridge: Option<Arc<bridge::Bridge>>,
}

pub type Shared = Arc<AppState>;

impl AppState {
    /// Builds the state from the configuration: opens the database, loads the
    /// APNs key (or chooses "disabled"), the attestation verifier and the
    /// bridge store.
    pub fn from_config(cfg: &Config) -> anyhow::Result<Self> {
        for w in cfg.warnings() {
            tracing::warn!("{w}");
        }
        let push = if cfg.push.enabled {
            let store = store::Store::open(&cfg.db_path())?;
            let sender: Box<dyn apns::PushSender> = match &cfg.push.apns {
                Some(a) => {
                    if cfg.push.topics.is_empty() {
                        tracing::warn!(
                            "push.topics is empty: this gateway signs pushes for any app of the APNs key's team; name the bundle ids it serves"
                        );
                    }
                    Box::new(apns::ApnsSender::new(a)?)
                }
                None => {
                    tracing::warn!("no [push.apns] key configured: push runs in disabled mode");
                    Box::new(apns::DisabledSender)
                }
            };
            Some(Arc::new(PushService::new(
                &cfg.push,
                store,
                sender,
                cfg.attest.mode,
                attest_verifier(cfg)?,
                cfg.limits.max_tracked,
            )))
        } else {
            None
        };
        #[cfg(feature = "bridge")]
        let bridge = if cfg.bridge.enabled {
            Some(Arc::new(bridge::Bridge::open(
                cfg.bridge_dir(),
                cfg.bridge.clone(),
            )?))
        } else {
            None
        };
        #[cfg(not(feature = "bridge"))]
        if cfg.bridge.enabled {
            anyhow::bail!("bridge.enabled, but this build has no bridge feature");
        }
        Ok(Self {
            trusted_proxies: cfg.forwarded_for_from(),
            per_ip: RateLimiter::new(
                cfg.limits.per_ip_per_minute,
                Duration::from_secs(60),
                cfg.limits.per_ip_burst,
                cfg.limits.max_tracked,
            ),
            in_flight: server::Counter::new(server::REQUESTS_PER_CLIENT),
            push,
            gate: match &cfg.gate {
                Some(g) => Some(Arc::new(gate::Gate::open(cfg, g)?)),
                None => None,
            },
            #[cfg(feature = "bridge")]
            bridge,
        })
    }
}

fn attest_verifier(cfg: &Config) -> anyhow::Result<Option<Box<dyn attest::AttestationVerifier>>> {
    if cfg.attest.mode == AttestMode::Off {
        return Ok(None);
    }
    let v = match &cfg.attest.root_ca_path {
        Some(p) => attest::AppAttest::new(
            &std::fs::read(p)?,
            &cfg.attest.app_ids,
            cfg.attest.allow_development,
        )?,
        None => attest::AppAttest::apple(&cfg.attest.app_ids, cfg.attest.allow_development)?,
    };
    Ok(Some(Box::new(v)))
}

/// The HTTP API of push and bridge.
pub fn router(state: Shared) -> Router {
    let mut r = Router::new().route("/health", get(health));
    if state.push.is_some() {
        let push = Router::new()
            .route(
                CONNECT_PUSH_REGISTER,
                post(push_register).delete(push_unregister),
            )
            .route(CONNECT_PUSH_ACTIVITY, post(push_activity))
            .route(CONNECT_PUSH_WAKE, post(push_wake))
            .layer(DefaultBodyLimit::max(PUSH_BODY_LIMIT));
        r = r.merge(push);
    }
    if state.gate.is_some() {
        let gate = Router::new()
            .route(CONNECT_GRANT, post(grant_issue))
            .route(CONNECT_GRANT_FORGET, post(grant_forget))
            .route(CONNECT_GRANT_KEY, get(grant_key))
            .layer(DefaultBodyLimit::max(GRANT_BODY_LIMIT));
        r = r.merge(gate);
    }
    #[cfg(feature = "bridge")]
    if state.bridge.is_some() {
        r = r.merge(bridge_routes::routes(&state));
    }
    r.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        server::bound_requests,
    ))
    .with_state(state)
}

/// Serves the HTTP API on `listener` until `shutdown` resolves, with the
/// limits of [`server::Limits::default`].
pub async fn serve(
    listener: tokio::net::TcpListener,
    state: Shared,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let trusted = state.trusted_proxies.clone();
    server::serve_with(
        listener,
        router(state),
        shutdown,
        server::Limits::default(),
        trusted,
    )
    .await
}

async fn health(State(s): State<Shared>) -> impl IntoResponse {
    #[cfg(feature = "bridge")]
    let bridge = s.bridge.is_some();
    #[cfg(not(feature = "bridge"))]
    let bridge = false;
    let push = match &s.push {
        None => "off",
        Some(p) if p.sender.enabled() => "enabled",
        Some(_) => "disabled",
    };
    axum::Json(serde_json::json!({
        "service": "nurvoice-connect",
        "version": env!("CARGO_PKG_VERSION"),
        "protocol": nurvoice_proto::PROTOCOL_VERSION,
        "push": push,
        "bridge": bridge,
        "gate": s.gate.is_some(),
    }))
}

fn push_of(s: &AppState) -> &Arc<PushService> {
    s.push.as_ref().expect("push routes exist only with push")
}

fn gate_of(s: &AppState) -> &Arc<gate::Gate> {
    s.gate.as_ref().expect("gate routes exist only with the gate")
}

async fn grant_issue(
    State(s): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> HttpResult<Response> {
    let ip = client_ip(peer, &headers, &s.trusted_proxies);
    guard(&s.per_ip, ip)?;
    gate_of(&s).check_rate(ip)?;
    let req: nurvoice_proto::grant::GrantRequest = serde_json::from_slice(&body).map_err(|_| {
        http::Failure::new(
            nurvoice_proto::api::ErrorCode::BadRequest,
            "not a grant request",
        )
    })?;
    let r = gate_of(&s).issue_from(Some(IpKey::from(ip)), &req, gate::now_s())?;
    Ok(axum::Json(r).into_response())
}

async fn grant_forget(
    State(s): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> HttpResult<Response> {
    let ip = client_ip(peer, &headers, &s.trusted_proxies);
    guard(&s.per_ip, ip)?;
    gate_of(&s).check_rate(ip)?;
    let req: nurvoice_proto::grant::GrantRequest = serde_json::from_slice(&body).map_err(|_| {
        http::Failure::new(
            nurvoice_proto::api::ErrorCode::BadRequest,
            "not a grant request",
        )
    })?;
    let r = gate_of(&s).forget(&req, gate::now_s())?;
    Ok(axum::Json(r).into_response())
}

async fn grant_key(
    State(s): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> HttpResult<Response> {
    guard(&s.per_ip, client_ip(peer, &headers, &s.trusted_proxies))?;
    Ok(axum::Json(gate_of(&s).key_info()).into_response())
}

async fn push_register(
    State(s): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> HttpResult<Response> {
    let ip = client_ip(peer, &headers, &s.trusted_proxies);
    guard(&s.per_ip, ip)?;
    let r = push_of(&s).register(IpKey::from(ip), &body)?;
    Ok((StatusCode::OK, axum::Json(r)).into_response())
}

async fn push_unregister(
    State(s): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> HttpResult<Response> {
    guard(&s.per_ip, client_ip(peer, &headers, &s.trusted_proxies))?;
    if let Some(sealed) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("LegacyPushV1 "))
    {
        return Ok(push_of(&s).unregister_legacy(sealed)?.into_response());
    }
    Ok(push_of(&s).unregister(&headers)?.into_response())
}

async fn push_activity(
    State(s): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> HttpResult<StatusCode> {
    guard(&s.per_ip, client_ip(peer, &headers, &s.trusted_proxies))?;
    push_of(&s).bind_activity(&body)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn push_wake(
    State(s): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> HttpResult<Response> {
    guard(&s.per_ip, client_ip(peer, &headers, &s.trusted_proxies))?;
    let r = push_of(&s).wake(&body).await?;
    Ok(axum::Json(r).into_response())
}

#[cfg(feature = "bridge")]
mod bridge_routes {
    use super::*;
    use axum::body::Body;
    use axum::extract::{Path, Query};
    use axum::http::header::CONTENT_LENGTH;
    use nurvoice_proto::endpoints::{BRIDGE_GATEWAY_KEY, CONNECT_BRIDGE_PREFIX};
    use serde::Deserialize;

    #[derive(Deserialize)]
    pub struct Wait {
        wait: Option<u32>,
    }

    /// Every bridge answer, refusals included, names the gateway's key: a
    /// mailbox owner computes its access proof against it.
    async fn with_gateway_key(
        State(s): State<Shared>,
        req: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> Response {
        let mut resp = next.run(req).await;
        let hex: String = bridge_of(&s).gateway_key().iter().map(|b| format!("{b:02x}")).collect();
        if let Ok(v) = axum::http::HeaderValue::from_str(&hex) {
            resp.headers_mut().insert(BRIDGE_GATEWAY_KEY, v);
        }
        resp
    }

    pub fn routes(state: &Shared) -> Router<Shared> {
        let object = format!("{CONNECT_BRIDGE_PREFIX}{{mailbox}}/{{object}}");
        let mailbox = format!("{CONNECT_BRIDGE_PREFIX}{{mailbox}}");
        Router::new()
            .route(
                &object,
                get(get_object).put(put_object).delete(delete_object),
            )
            .route(&mailbox, get(list))
            .route(&format!("{mailbox}/"), get(list))
            .layer(DefaultBodyLimit::disable())
            .layer(axum::middleware::from_fn_with_state(state.clone(), with_gateway_key))
    }

    fn bridge_of(s: &AppState) -> &Arc<bridge::Bridge> {
        s.bridge
            .as_ref()
            .expect("bridge routes exist only with the bridge")
    }

    async fn put_object(
        State(s): State<Shared>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
        Path((mailbox, object)): Path<(String, String)>,
        headers: HeaderMap,
        body: Body,
    ) -> HttpResult<StatusCode> {
        let ip = client_ip(peer, &headers, &s.trusted_proxies);
        guard(&s.per_ip, ip)?;
        // the cloud mailbox takes no byte without a grant: refused here, on
        // the headers, before the body is touched
        let len = headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
        let gated = s.gate.as_ref().filter(|g| g.guards_mailbox(&mailbox));
        let ticket = match gated {
            Some(gate) => Some(gate.check_cloud_put(
                &mailbox,
                &object,
                &headers,
                IpKey::from(ip),
                len,
                gate::now_s(),
            )?),
            None => None,
        };
        let r = bridge_of(&s)
            .put(IpKey::from(ip), &mailbox, &object, len, body)
            .await;
        if let (Some(gate), Some(ticket)) = (gated, ticket) {
            if r.is_ok() {
                gate.cloud_put_stored(ticket);
            } else {
                bridge_of(&s).while_holding(&mailbox, &object, |holds| {
                    gate.cloud_put_failed(ticket, holds);
                });
            }
        }
        r
    }

    async fn get_object(
        State(s): State<Shared>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
        Path((mailbox, object)): Path<(String, String)>,
        Query(q): Query<Wait>,
        headers: HeaderMap,
    ) -> HttpResult<Response> {
        guard(&s.per_ip, client_ip(peer, &headers, &s.trusted_proxies))?;
        bridge_of(&s).authorize(&mailbox, &headers)?;
        bridge_of(&s).get(&mailbox, &object, q.wait).await
    }

    async fn delete_object(
        State(s): State<Shared>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
        Path((mailbox, object)): Path<(String, String)>,
        headers: HeaderMap,
    ) -> HttpResult<StatusCode> {
        guard(&s.per_ip, client_ip(peer, &headers, &s.trusted_proxies))?;
        bridge_of(&s).authorize(&mailbox, &headers)?;
        let r = bridge_of(&s).delete(&mailbox, &object).await;
        if r.is_ok()
            && let Some(gate) = s.gate.as_ref().filter(|g| g.guards_mailbox(&mailbox))
        {
            gate.cloud_object_deleted(&object);
        }
        r
    }

    async fn list(
        State(s): State<Shared>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
        Path(mailbox): Path<String>,
        Query(q): Query<Wait>,
        headers: HeaderMap,
    ) -> HttpResult<Response> {
        guard(&s.per_ip, client_ip(peer, &headers, &s.trusted_proxies))?;
        bridge_of(&s).authorize(&mailbox, &headers)?;
        let l = bridge_of(&s).list(&mailbox, q.wait).await?;
        Ok(axum::Json(l).into_response())
    }
}

