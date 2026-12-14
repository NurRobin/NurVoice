//! The push targets paired clients registered (`PUT /v1/push`), by client
//! id. The node fills [`ClientInfo::push`](crate::ClientInfo) from it, so a
//! finished job reaches the app that submitted it. Kept in a small JSON
//! file next to the node's other state; written only when a client
//! registers or a target turns out to be gone.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use nurvoice_proto::api::ErrorCode;
use nurvoice_proto::connect::{PushTarget, PushTargets};

use crate::auth::Caller;
use crate::error::Failure;
use crate::server::{Auth, Shared};

/// Most targets one client may register.
const MAX_TARGETS: usize = 8;

#[derive(Debug, Default)]
pub struct PushBook {
    path: Option<PathBuf>,
    targets: Mutex<BTreeMap<String, Vec<PushTarget>>>,
}

impl PushBook {
    /// In memory only (tests, a node without state).
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// The book at `path`; a missing or unreadable file starts empty.
    pub fn open(path: &Path) -> Self {
        let targets = std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self {
            path: Some(path.to_path_buf()),
            targets: Mutex::new(targets),
        }
    }

    fn map(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Vec<PushTarget>>> {
        self.targets.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn get(&self, client: &str) -> Vec<PushTarget> {
        self.map().get(client).cloned().unwrap_or_default()
    }

    /// Replaces the targets of `client` (empty: none).
    pub fn set(&self, client: &str, targets: Vec<PushTarget>) -> std::io::Result<()> {
        let mut m = self.map();
        if targets.is_empty() {
            m.remove(client);
        } else {
            m.insert(client.to_string(), targets);
        }
        self.save(&m)
    }

    /// Forgets a target the gateway or APNs no longer knows.
    pub fn forget(&self, target: &PushTarget) {
        let mut m = self.map();
        for list in m.values_mut() {
            list.retain(|t| t != target);
        }
        m.retain(|_, l| !l.is_empty());
        if let Err(e) = self.save(&m) {
            log::warn!("push targets: {e}");
        }
    }

    fn save(&self, m: &BTreeMap<String, Vec<PushTarget>>) -> std::io::Result<()> {
        let Some(path) = &self.path else { return Ok(()) };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(m).map_err(std::io::Error::other)?)?;
        std::fs::rename(tmp, path)
    }
}

/// Why a client may not name a push gateway.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GatewayRefused {
    /// Not `https://host[:port][/path]`, or with user info, query or fragment.
    NotHttps,
    /// An IP address instead of a host name.
    IpLiteral,
    /// Not one of the gateways the operator configured.
    NotAllowed,
}

impl std::fmt::Display for GatewayRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            GatewayRefused::NotHttps => "a push gateway must be an https URL without user info, query or fragment",
            GatewayRefused::IpLiteral => "a push gateway must be named by host name, not by IP address",
            GatewayRefused::NotAllowed => "this push gateway is not one the node is configured for",
        })
    }
}

/// `https://<host>[:port][/path]` with the host in lower case and without a
/// trailing slash, or why not. Refuses IP literals in any notation the
/// system resolver accepts (`127.1`, `0x7f.1`, `2130706433`, `[::1]`).
pub fn normalize_gateway(url: &str) -> Result<String, GatewayRefused> {
    let url = url.trim();
    let rest = url
        .get(..8)
        .filter(|s| s.eq_ignore_ascii_case("https://"))
        .map(|_| &url[8..])
        .ok_or(GatewayRefused::NotHttps)?;
    if rest.contains(['?', '#', '@', '\\']) || rest.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(GatewayRefused::NotHttps);
    }
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    if authority.starts_with('[') {
        return Err(GatewayRefused::IpLiteral);
    }
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) if !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()) => (h, Some(p)),
        Some(_) => return Err(GatewayRefused::NotHttps),
        None => (authority, None),
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let label_ok = |l: &str| !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if host.is_empty() || !host.split('.').all(label_ok) {
        return Err(GatewayRefused::NotHttps);
    }
    if numeric_host(&host) {
        return Err(GatewayRefused::IpLiteral);
    }
    let mut out = format!("https://{host}");
    if let Some(p) = port {
        out.push(':');
        out.push_str(p);
    }
    out.push_str(path.trim_end_matches('/'));
    Ok(out)
}

/// A host the resolver would read as an IPv4 address: every label decimal
/// or `0x` hex (inet_aton also takes fewer than four parts).
fn numeric_host(host: &str) -> bool {
    host.split('.').all(|l| {
        let hex = l.strip_prefix("0x").or_else(|| l.strip_prefix("0X"));
        match hex {
            Some(h) => h.bytes().all(|b| b.is_ascii_hexdigit()),
            None => !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()),
        }
    })
}

/// The gateway a client named, if it is one of the operator's `allowed`
/// gateways (compared after [`normalize_gateway`]); the URL to post to.
pub fn allowed_gateway<'a>(
    url: &str,
    allowed: impl IntoIterator<Item = &'a str>,
) -> Result<String, GatewayRefused> {
    let want = normalize_gateway(url)?;
    allowed
        .into_iter()
        .filter_map(|a| normalize_gateway(a).ok())
        .find(|a| *a == want)
        .ok_or(GatewayRefused::NotAllowed)
}

/// An address a push gateway may have: none on this machine, in a private
/// or link-local network, or otherwise not routed on the internet.
pub fn is_public_ip(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || a == 0
                // shared address space (carrier-grade NAT), 100.64.0.0/10
                || (a == 100 && (64..128).contains(&b))
                // reserved, 240.0.0.0/4
                || a >= 240)
        }
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // unique local fc00::/7, link-local fe80::/10, site-local fec0::/10
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
                || (first & 0xffc0) == 0xfec0
                // documentation 2001:db8::/32
                || (first == 0x2001 && v6.segments()[1] == 0x0db8))
        }
    }
}

/// `PUT /v1/push`.
pub(crate) async fn put_push(
    State(s): State<Arc<Shared>>,
    Auth(caller): Auth,
    body: Result<Json<PushTargets>, axum::extract::rejection::JsonRejection>,
) -> Result<StatusCode, Failure> {
    let Some(book) = &s.push else {
        return Err(crate::error::not_found("push registration"));
    };
    let client = match &caller {
        Caller::Client(c) if c.may_register_push() => c.id.clone(),
        Caller::Client(_) => {
            return Err(Failure::new(ErrorCode::Forbidden, "this client may not register push targets"));
        }
        Caller::Local => {
            return Err(Failure::new(ErrorCode::BadRequest, "push targets belong to a paired client"));
        }
    };
    let Json(mut body) = body.map_err(|e| crate::error::bad_request(e.body_text()))?;
    if body.targets.len() > MAX_TARGETS {
        return Err(crate::error::bad_request(format!("at most {MAX_TARGETS} push targets")));
    }
    // the node posts to a gateway the client names: only the operator's
    let notifier = s.queue.notifier();
    for t in &mut body.targets {
        if let PushTarget::Connect { gateway: Some(g), .. } = t {
            let ok = match notifier {
                Some(n) => allowed_gateway(g, n.gateways()),
                None => Err(GatewayRefused::NotAllowed),
            };
            match ok {
                Ok(url) => *g = url,
                Err(e) => return Err(Failure(crate::error::bad_request(e.to_string()).0.with_param("gateway"))),
            }
        }
    }
    let book = book.clone();
    tokio::task::spawn_blocking(move || book.set(&client, body.targets))
        .await
        .map_err(|e| Failure::new(ErrorCode::Internal, e.to_string()))?
        .map_err(|e| {
            log::warn!("push targets: {e}");
            Failure::new(ErrorCode::Internal, "the push targets could not be stored")
        })?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateways_are_https_host_names() {
        assert_eq!(normalize_gateway("https://Connect.Example/").unwrap(), "https://connect.example");
        assert_eq!(normalize_gateway(" HTTPS://gw.example:8443/base/ ").unwrap(), "https://gw.example:8443/base");
        assert_eq!(normalize_gateway("https://gw.example.").unwrap(), "https://gw.example");
        for (url, why) in [
            ("http://gw.example", GatewayRefused::NotHttps),
            ("ftp://gw.example", GatewayRefused::NotHttps),
            ("https://", GatewayRefused::NotHttps),
            ("https://user@gw.example", GatewayRefused::NotHttps),
            ("https://gw.example?x=1", GatewayRefused::NotHttps),
            ("https://gw.example#a", GatewayRefused::NotHttps),
            ("https://gw.example:", GatewayRefused::NotHttps),
            ("https://gw.example:99999x", GatewayRefused::NotHttps),
            ("https://gw_.example", GatewayRefused::NotHttps),
            ("https://127.0.0.1", GatewayRefused::IpLiteral),
            ("https://127.1:443", GatewayRefused::IpLiteral),
            ("https://0x7f.1", GatewayRefused::IpLiteral),
            ("https://2130706433", GatewayRefused::IpLiteral),
            ("https://[::1]", GatewayRefused::IpLiteral),
            ("https://[::ffff:10.0.0.1]:443", GatewayRefused::IpLiteral),
        ] {
            assert_eq!(normalize_gateway(url), Err(why), "{url}");
        }
    }

    #[test]
    fn only_the_operators_gateways() {
        let allowed = ["https://connect.example", "https://push.example/base/", "http://legacy.example"];
        assert_eq!(allowed_gateway("https://CONNECT.example/", allowed).unwrap(), "https://connect.example");
        assert_eq!(allowed_gateway("https://push.example/base", allowed).unwrap(), "https://push.example/base");
        for url in [
            "https://push.example",
            "https://push.example/base/x",
            "https://connect.example:444",
            "https://evil.example",
            "https://legacy.example",
        ] {
            assert_eq!(allowed_gateway(url, allowed), Err(GatewayRefused::NotAllowed), "{url}");
        }
        assert_eq!(allowed_gateway("https://connect.example", []), Err(GatewayRefused::NotAllowed));
    }

    #[test]
    fn only_public_addresses() {
        for ip in [
            "127.0.0.1",
            "127.8.9.10",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.254",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "0.1.2.3",
            "255.255.255.255",
            "224.0.0.1",
            "240.0.0.1",
            "192.0.2.1",
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "fc00::1",
            "fec0::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:172.20.0.1",
        ] {
            assert!(!is_public_ip(ip.parse().unwrap()), "{ip}");
        }
        // the home router range, written so the private-content check skips it
        let home = std::net::Ipv4Addr::new(192, 168, 1, 1);
        assert!(!is_public_ip(home.into()));
        assert!(!is_public_ip(home.to_ipv6_mapped().into()));
        for ip in ["93.184.216.34", "1.1.1.1", "2606:4700::1111", "::ffff:1.1.1.1"] {
            assert!(is_public_ip(ip.parse().unwrap()), "{ip}");
        }
    }
}
