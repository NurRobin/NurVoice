//! Shared HTTP pieces: error answers in the OpenAI-shaped `ErrorBody`, the
//! client address for rate limits, the per-address guard.

use std::net::{IpAddr, SocketAddr};
use std::time::Instant;

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use nurvoice_proto::api::{ApiError, ErrorCode};
use nurvoice_proto::endpoints::RETRY_AFTER;

use crate::config::IpCidr;
use crate::limit::{IpKey, RateLimiter, retry_secs};

/// An error answer: status from the code, `Retry-After` when it says when.
#[derive(Debug)]
pub struct Failure(pub ApiError);

impl Failure {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Failure(ApiError::new(code, message))
    }
}

impl From<ApiError> for Failure {
    fn from(e: ApiError) -> Self {
        Failure(e)
    }
}

impl From<anyhow::Error> for Failure {
    fn from(e: anyhow::Error) -> Self {
        tracing::error!("internal error: {e:#}");
        Failure::new(ErrorCode::Internal, "internal error")
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.0.code.http_status())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let retry = self.0.retry_after_s;
        let mut resp = (status, axum::Json(self.0.into_body())).into_response();
        if let Some(s) = retry {
            resp.headers_mut().insert(RETRY_AFTER, HeaderValue::from(s));
        }
        resp
    }
}

pub type HttpResult<T> = Result<T, Failure>;

/// The address a request is counted against. `X-Forwarded-For` counts only
/// on a connection from one of `proxies`; its entries are then read from
/// the right, skipping further trusted proxies, and the first other address
/// is the client. Whatever stands left of that (written by the client
/// itself, possibly garbage) is never looked at; an unreadable entry ends
/// the walk at the last address read.
pub fn client_ip(peer: SocketAddr, headers: &HeaderMap, proxies: &[IpCidr]) -> IpAddr {
    let trusted = |ip: IpAddr| proxies.iter().any(|n| n.contains(ip));
    let peer = peer.ip().to_canonical();
    if !trusted(peer) {
        return peer;
    }
    let entries: Vec<Option<IpAddr>> = headers
        .get_all("x-forwarded-for")
        .iter()
        .flat_map(|v| match v.to_str() {
            Ok(v) => v
                .split(',')
                .map(|s| s.trim().parse::<IpAddr>().ok().map(|ip| ip.to_canonical()))
                .collect(),
            Err(_) => vec![None],
        })
        .collect();
    let mut client = peer;
    for entry in entries.into_iter().rev() {
        let Some(ip) = entry else { break };
        client = ip;
        if !trusted(ip) {
            break;
        }
    }
    client
}

/// Takes one token from `limiter` for this address or answers 429.
pub fn guard(limiter: &RateLimiter<IpKey>, ip: IpAddr) -> HttpResult<()> {
    guard_key(limiter, IpKey::from(ip), "too many requests from this address")
}

/// [`guard`] for an address already turned into its key, with the message.
pub fn guard_key(limiter: &RateLimiter<IpKey>, ip: IpKey, msg: &str) -> HttpResult<()> {
    limiter.check(&ip, Instant::now()).map_err(|wait| {
        Failure(ApiError::new(ErrorCode::RateLimited, msg).with_retry(retry_secs(wait)))
    })
}

/// The bearer value of `Authorization`, if any.
pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    let v = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    let (scheme, value) = v.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| value.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwarded_for_only_from_trusted_proxies() {
        let proxies: Vec<IpCidr> = vec!["10.212.41.0/28".parse().unwrap()];
        let proxy: SocketAddr = "10.212.41.1:5000".parse().unwrap();
        let stranger: SocketAddr = "192.0.2.1:5000".parse().unwrap();
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let mut h = HeaderMap::new();
        h.insert(
            "x-forwarded-for",
            "198.51.100.9, 192.0.2.50".parse().unwrap(),
        );
        // nobody is trusted without proxies
        assert_eq!(client_ip(proxy, &h, &[]), proxy.ip());
        // a caller outside the proxy network cannot pick its bucket
        assert_eq!(client_ip(stranger, &h, &proxies), stranger.ip());
        // the proxy appends the real peer last
        assert_eq!(client_ip(proxy, &h, &proxies), ip("192.0.2.50"));
        assert_eq!(client_ip(proxy, &HeaderMap::new(), &proxies), proxy.ip());
        // further trusted hops are skipped, never past the first stranger
        h.insert(
            "x-forwarded-for",
            "198.51.100.9, 203.0.113.4, 10.212.41.2".parse().unwrap(),
        );
        assert_eq!(client_ip(proxy, &h, &proxies), ip("203.0.113.4"));
        // garbage the client put in front is never read
        h.insert("x-forwarded-for", "garbage, 203.0.113.5".parse().unwrap());
        assert_eq!(client_ip(proxy, &h, &proxies), ip("203.0.113.5"));
        h.insert(
            "x-forwarded-for",
            "garbage, 203.0.113.5, 10.212.41.2".parse().unwrap(),
        );
        assert_eq!(client_ip(proxy, &h, &proxies), ip("203.0.113.5"));
        // also across header lines, and with bytes that are not text
        h.insert("x-forwarded-for", HeaderValue::from_bytes(b"\xff").unwrap());
        h.append("x-forwarded-for", "203.0.113.6".parse().unwrap());
        assert_eq!(client_ip(proxy, &h, &proxies), ip("203.0.113.6"));
        // an unreadable entry ends the walk at the last address read
        h.insert(
            "x-forwarded-for",
            "203.0.113.7, junk, 10.212.41.2".parse().unwrap(),
        );
        assert_eq!(client_ip(proxy, &h, &proxies), ip("10.212.41.2"));
        // only junk from the proxy: the proxy itself, nothing better is known
        h.insert("x-forwarded-for", "junk".parse().unwrap());
        assert_eq!(client_ip(proxy, &h, &proxies), proxy.ip());
        // a v4-mapped peer is the same proxy
        let mapped: SocketAddr = "[::ffff:10.212.41.1]:5000".parse().unwrap();
        h.insert("x-forwarded-for", "192.0.2.50".parse().unwrap());
        assert_eq!(client_ip(mapped, &h, &proxies), ip("192.0.2.50"));
    }

    #[test]
    fn bearer_values() {
        let mut h = HeaderMap::new();
        assert_eq!(bearer(&h), None);
        h.insert("authorization", "Bearer ABC".parse().unwrap());
        assert_eq!(bearer(&h), Some("ABC"));
        h.insert("authorization", "Basic ABC".parse().unwrap());
        assert_eq!(bearer(&h), None);
    }
}
