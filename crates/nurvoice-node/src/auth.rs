//! Who is calling: the transport says whether the connection is local
//! ([`Peer`]), the bearer token says which client it is ([`TokenStore`]).
//!
//! Rules (protocol v1): over the Unix socket (or in-process) a request
//! without a token is allowed when [`crate::NodeConfig::local_without_token`]
//! is set; over loopback TCP only when
//! [`crate::NodeConfig::loopback_without_token`] is set as well, and then
//! only for a program, not a browser page ([`LocalAccess`]). Everywhere
//! else every request but `GET /health` needs a valid token. A token that
//! is present but unknown is always rejected, also locally, so a client
//! learns that its token went stale.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;

use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use nurvoice_proto::api::{ApiError, ErrorCode, TranscriptionRequest, form};
use nurvoice_proto::sync::{BlobHash, DeviceId};

use crate::notify::PushTarget;

/// Where a connection comes from; the serve functions put it into every
/// request's extensions. A request without one counts as network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peer {
    /// Loopback TCP or the Unix socket: the user's own machine.
    pub local: bool,
    pub addr: Option<SocketAddr>,
    /// The remote's authenticated public key, for a transport that proves
    /// one (an iroh connection): what a grant is bound to.
    pub key: Option<[u8; 32]>,
}

impl Peer {
    /// A local transport without an address (Unix socket, in-process).
    pub const fn local() -> Self {
        Self {
            local: true,
            addr: None,
            key: None,
        }
    }
    /// A remote transport without an IP address and without a proven key.
    pub const fn network() -> Self {
        Self {
            local: false,
            addr: None,
            key: None,
        }
    }
    /// An iroh stream whose remote endpoint id (its Ed25519 public key) the
    /// transport has authenticated.
    pub const fn iroh(key: [u8; 32]) -> Self {
        Self {
            local: false,
            addr: None,
            key: Some(key),
        }
    }
    /// A TCP peer; local exactly when the address is a loopback address.
    pub fn tcp(addr: SocketAddr) -> Self {
        Self {
            local: addr.ip().is_loopback(),
            addr: Some(addr),
            key: None,
        }
    }
    /// The Unix socket or in-process: local without an address.
    pub fn is_socket(&self) -> bool {
        self.local && self.addr.is_none()
    }
}

/// Which local transports may skip the token.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalAccess {
    /// The Unix socket and in-process requests.
    pub socket: bool,
    /// Plain TCP from a loopback address, with the browser checks.
    pub loopback_tcp: bool,
}

impl LocalAccess {
    /// Only the Unix socket (and in-process) when `socket` is set.
    pub const fn socket_only(socket: bool) -> Self {
        Self {
            socket,
            loopback_tcp: false,
        }
    }
    fn allows(&self, peer: &Peer) -> bool {
        if peer.is_socket() {
            self.socket
        } else {
            peer.local && self.socket && self.loopback_tcp
        }
    }
}

/// What kind of client a pairing is. It decides what a token without a
/// device id may do once a device list exists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PairKind {
    /// An app paired by QR code (a phone): it has no device key, so it never
    /// binds to a device id, and it may sync.
    #[default]
    App,
    /// A desktop node: it must be bound to its entry on the device list.
    Desktop,
}

impl PairKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Desktop => "desktop",
        }
    }
    /// Anything but `desktop` is an app (the default of older rows).
    pub fn parse(s: &str) -> Self {
        if s == "desktop" { Self::Desktop } else { Self::App }
    }
}

/// What the node knows about a token's client.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientInfo {
    /// Stable id of the client (e.g. the pairing's name); jobs belong to it.
    pub id: String,
    /// One of the user's own devices: own priority classes, sync and blobs.
    /// A foreign service (n8n, a friend's script) only gets
    /// transcription in the lowest class.
    pub own: bool,
    /// The paired device, if the client is a NurVoice replica.
    pub device: Option<DeviceId>,
    /// App or desktop, see [`PairKind`].
    pub kind: PairKind,
    /// Where to send a push when one of its jobs ends, when the token
    /// entry names it. Empty: what the client registered with
    /// `PUT /v1/push`, looked up when the job ends.
    pub push: Vec<PushTarget>,
    /// A foreign client may store what it transcribes in the collection
    /// (`archive=true`). The user sets it per client; off by default. Own
    /// devices always may.
    pub archive: bool,
    /// A foreign client may register where its pushes go (`PUT /v1/push`).
    /// The push carries no content, only that one of its jobs ended. For a
    /// guest that uses the app (a tester, an app reviewer) without getting
    /// the rights of the user's own devices. Own devices always may.
    pub register_push: bool,
    /// What this client may use of the node; default: no limit of its own.
    pub limits: ClientLimits,
    /// A cloud client (it presented a grant): the bucket its allowances are
    /// counted under, see [`crate::cloud`].
    pub cloud: Option<crate::cloud::CloudTag>,
}

/// What one client may use of the node, from its token entry. A field left
/// unset means the node's own limit alone. The limits hold for own and
/// foreign clients alike.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClientLimits {
    /// Jobs queued or running at once, and uploads in flight at once. One
    /// more gets `503 busy` before its body is read.
    pub max_active_jobs: Option<usize>,
    /// Largest upload; a larger one gets `413 payload_too_large`.
    pub max_upload_bytes: Option<usize>,
    /// Audio per [`Self::audio_period`] (a UTC day unless said otherwise),
    /// in seconds. A job that would go beyond it ends as failed with
    /// `rate_limited`, see [`crate::usage::AudioUsage`].
    pub max_audio_secs_per_day: Option<u64>,
    /// What [`Self::max_audio_secs_per_day`] counts over; only a cloud
    /// grant's class sets anything but the day.
    pub audio_period: crate::usage::Period,
    /// A finished job (and its text) is forgotten this long after its end,
    /// by a one-shot timer, instead of with the next pruning
    /// ([`crate::NodeConfig::keep_finished_ms`]).
    pub keep_finished: Option<Duration>,
    /// The client's jobs never run in the urgent class, whatever a request
    /// asks for: an own client held to limits does not get ahead of the
    /// owner's work and of the other clients. A foreign client's jobs run
    /// in the lowest class anyway.
    pub no_urgent: bool,
}

impl ClientLimits {
    pub fn is_unlimited(&self) -> bool {
        *self == Self::default()
    }
}

impl ClientInfo {
    /// May register its push targets with `PUT /v1/push`, see
    /// [`Self::register_push`].
    pub fn may_register_push(&self) -> bool {
        self.own || self.register_push
    }
    pub fn own(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            own: true,
            device: None,
            kind: PairKind::App,
            push: Vec::new(),
            archive: false,
            register_push: false,
            limits: ClientLimits::default(),
            cloud: None,
        }
    }
    /// What the client's allowances (audio per day, jobs at once) are
    /// counted under: its bucket for a cloud client, else its id.
    pub fn quota_key(&self) -> String {
        match &self.cloud {
            Some(c) => c.quota.to_string(),
            None => self.id.clone(),
        }
    }
    /// A tag for logs: the short bucket label of a cloud client (never the
    /// whole bucket, never the device key), else the id.
    pub fn log_label(&self) -> String {
        match &self.cloud {
            Some(c) => c.bucket.label(),
            None => self.id.clone(),
        }
    }
    pub fn foreign(id: impl Into<String>) -> Self {
        Self {
            own: false,
            ..Self::own(id)
        }
    }
}

/// Looks up bearer tokens. nurvoiced backs it with its pairing table; the
/// lookup runs on every request, so revoking a token takes effect at once.
pub trait TokenStore: Send + Sync + 'static {
    fn authenticate(&self, token: &str) -> Option<ClientInfo>;

    /// [`Self::authenticate`] that tells a failed lookup (the database is
    /// busy or broken) from an unknown token. The node answers the first
    /// with 503 busy: "unknown token" makes a client offer pairing again.
    /// Default: a store that cannot fail.
    fn lookup(&self, token: &str) -> Result<Option<ClientInfo>, String> {
        Ok(self.authenticate(token))
    }

    /// The client whose token's SHA-256 makes `proves` true. A bridge
    /// upload proves its token this way, with a MAC keyed by that hash
    /// (`nurvoice_bridge::ClientProof`). Default: no client, so a store
    /// that cannot list its hashes takes no bridge uploads.
    fn find_by_token_hash(&self, proves: &mut dyn FnMut(&[u8; 32]) -> bool) -> Option<ClientInfo> {
        let _ = proves;
        None
    }
}

/// An in-memory [`TokenStore`]. Tokens are kept as SHA-256, so the table
/// never holds a usable secret and the lookup does not compare secret bytes.
#[derive(Default, Debug, Clone)]
pub struct StaticTokens {
    by_hash: HashMap<BlobHash, ClientInfo>,
}

impl StaticTokens {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn insert(&mut self, token: &str, client: ClientInfo) {
        self.by_hash.insert(BlobHash::of(token.as_bytes()), client);
    }
    pub fn with(mut self, token: &str, client: ClientInfo) -> Self {
        self.insert(token, client);
        self
    }
}

impl TokenStore for StaticTokens {
    fn authenticate(&self, token: &str) -> Option<ClientInfo> {
        self.by_hash.get(&BlobHash::of(token.as_bytes())).cloned()
    }

    fn find_by_token_hash(&self, proves: &mut dyn FnMut(&[u8; 32]) -> bool) -> Option<ClientInfo> {
        self.by_hash
            .iter()
            .find(|(h, _)| proves(&h.0))
            .map(|(_, c)| c.clone())
    }
}

/// The authenticated caller of one request.
#[derive(Clone, Debug, PartialEq)]
pub enum Caller {
    /// Loopback or Unix socket without a token: the user on this machine.
    Local,
    Client(ClientInfo),
}

/// The owner of a job; a caller sees and cancels only its own jobs, the
/// local user sees all.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Owner {
    Local,
    Client(String),
}

impl Caller {
    pub fn own(&self) -> bool {
        match self {
            Caller::Local => true,
            Caller::Client(c) => c.own,
        }
    }
    pub fn owner(&self) -> Owner {
        match self {
            Caller::Local => Owner::Local,
            Caller::Client(c) => Owner::Client(c.id.clone()),
        }
    }
    pub fn client(&self) -> Option<&ClientInfo> {
        match self {
            Caller::Local => None,
            Caller::Client(c) => Some(c),
        }
    }
    /// May see or cancel a job of `owner`.
    pub fn may_access(&self, owner: &Owner) -> bool {
        matches!(self, Caller::Local) || self.owner() == *owner
    }
    /// The `source` tag a job gets when the request names none.
    pub fn default_source(&self) -> Option<String> {
        self.client().map(|c| c.id.clone())
    }

    /// What a foreign client may ask of the collection, see
    /// [`restrict_request`].
    pub fn restrict(&self, req: &mut TranscriptionRequest) -> Result<(), ApiError> {
        restrict_request(self.client(), req)
    }
}

/// What a foreign client (`client` not own) may ask of the collection: no
/// transcript on a recording of the user (`recording`), archiving only when
/// its token entry allows it ([`ClientInfo::archive`]), and its jobs carry
/// its own client id as the source tag, not one it names. The local user
/// (`None`) and own devices are not restricted.
pub fn restrict_request(client: Option<&ClientInfo>, req: &mut TranscriptionRequest) -> Result<(), ApiError> {
    let Some(c) = client.filter(|c| !c.own) else {
        return Ok(());
    };
    // A foreign token can submit audio but cannot bind a cache entry to
    // a recording in the owner's collection.
    req.phone_recording = None;
    if req.recording.is_some() {
        return Err(ApiError::new(ErrorCode::Forbidden, "only the user's own devices may add to a recording")
            .with_param(form::RECORDING));
    }
    if req.archive && !c.archive {
        return Err(ApiError::new(ErrorCode::Forbidden, "this client may not archive into the collection")
            .with_param(form::ARCHIVE));
    }
    req.source = Some(c.id.clone());
    Ok(())
}

/// What a request presents: a pairing token or a cloud grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Credential<'a> {
    Bearer(&'a str),
    Grant(&'a str),
}

/// The credential of a request: `None` without the header, `Err` for a
/// header that is neither `Bearer <token>` nor `Grant <token>`.
pub(crate) fn credential(headers: &HeaderMap) -> Result<Option<Credential<'_>>, ApiError> {
    let Some(v) = headers.get(AUTHORIZATION) else {
        return Ok(None);
    };
    let v = v
        .to_str()
        .map_err(|_| invalid("malformed Authorization header"))?;
    let (scheme, token) = v
        .split_once(' ')
        .ok_or_else(|| invalid("expected Authorization: Bearer <token>"))?;
    let token = token.trim();
    if token.is_empty() {
        return Err(invalid("expected Authorization: Bearer <token>"));
    }
    if scheme.eq_ignore_ascii_case("bearer") {
        Ok(Some(Credential::Bearer(token)))
    } else if scheme.eq_ignore_ascii_case(nurvoice_proto::grant::AUTH_SCHEME) {
        Ok(Some(Credential::Grant(token)))
    } else {
        Err(invalid("expected Authorization: Bearer <token>"))
    }
}

/// The bearer token of a request: `None` without the header (or with a
/// grant), `Err` for a header that is not `Bearer <token>` or `Grant <token>`.
pub(crate) fn bearer(headers: &HeaderMap) -> Result<Option<&str>, ApiError> {
    Ok(match credential(headers)? {
        Some(Credential::Bearer(t)) => Some(t),
        _ => None,
    })
}

fn invalid(msg: &str) -> ApiError {
    ApiError::new(ErrorCode::InvalidToken, msg)
}

/// The token store could not answer: busy, try again soon.
pub(crate) fn store_failed(e: &str) -> ApiError {
    log::warn!("token lookup failed: {e}");
    ApiError::new(ErrorCode::Busy, "the node cannot check tokens right now").with_retry(5)
}

/// Decides who is calling, or why not, with tokenless access only over the
/// Unix socket (and in-process) when `local_without_token` is set; loopback
/// TCP always needs a token here. Public so that a server composing its own
/// routes around the node applies the same rules.
pub fn authenticate(
    store: &dyn TokenStore,
    local_without_token: bool,
    peer: Option<&Peer>,
    headers: &HeaderMap,
) -> Result<Caller, ApiError> {
    authenticate_with(store, LocalAccess::socket_only(local_without_token), peer, headers)
}

/// [`authenticate`] with tokenless loopback TCP as configured in `access`.
pub fn authenticate_with(
    store: &dyn TokenStore,
    access: LocalAccess,
    peer: Option<&Peer>,
    headers: &HeaderMap,
) -> Result<Caller, ApiError> {
    authenticate_request(store, None, access, peer, &RequestLine::default(), headers)
}

/// The parts of a request a grant's device signature covers.
#[derive(Clone, Copy, Debug, Default)]
pub struct RequestLine<'a> {
    pub method: &'a str,
    /// Path and query as received.
    pub target: &'a str,
}

/// [`authenticate_with`] for a node that also takes grants (`cloud`).
pub fn authenticate_request(
    store: &dyn TokenStore,
    cloud: Option<&crate::cloud::Cloud>,
    access: LocalAccess,
    peer: Option<&Peer>,
    line: &RequestLine<'_>,
    headers: &HeaderMap,
) -> Result<Caller, ApiError> {
    match credential(headers)? {
        Some(Credential::Bearer(token)) => match store.lookup(token) {
            Ok(Some(c)) => Ok(Caller::Client(c)),
            Ok(None) => Err(invalid("unknown token")),
            Err(e) => Err(store_failed(&e)),
        },
        Some(Credential::Grant(token)) => {
            let cloud = cloud.ok_or_else(|| invalid("this node takes no grants"))?;
            let how = crate::cloud::Presented {
                transport_key: peer.and_then(|p| p.key),
                method: line.method,
                target: line.target,
                content_length: headers
                    .get(axum::http::header::CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0),
                time: headers
                    .get(nurvoice_proto::grant::HEADER_DEVICE_TIME)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse().ok()),
                sig: headers
                    .get(nurvoice_proto::grant::HEADER_DEVICE_SIG)
                    .and_then(|v| v.to_str().ok())
                    .and_then(nurvoice_proto::grant::parse_sig_hex),
            };
            cloud
                .admit(token, &how, crate::cloud::now_s())
                .map(Caller::Client)
        }
        None if let Some(p) = peer.filter(|p| access.allows(p)) => {
            not_from_a_browser(p, headers)?;
            Ok(Caller::Local)
        }
        None => Err(invalid("a token is required")),
    }
}

/// Without a token, local counts as the user only for programs on this
/// machine, not for a web page in its browser: such a request carries an
/// `Origin` or `Sec-Fetch-*` header, and one through DNS rebinding names
/// a host other than loopback.
fn not_from_a_browser(peer: &Peer, headers: &HeaderMap) -> Result<(), ApiError> {
    let browser = headers.contains_key(axum::http::header::ORIGIN)
        || headers.contains_key("sec-fetch-site")
        || headers.contains_key("sec-fetch-mode")
        || headers.contains_key("sec-fetch-dest");
    if browser {
        return Err(ApiError::new(ErrorCode::Forbidden, "a web page needs a token"));
    }
    // a Unix socket has no host name to rebind; over TCP the host must be
    // present and name loopback exactly
    if !peer.is_socket() {
        let host = headers.get(axum::http::header::HOST).and_then(|h| h.to_str().ok());
        if !host.is_some_and(is_loopback_host) {
            return Err(ApiError::new(ErrorCode::Forbidden, "without a token only loopback host names"));
        }
    }
    Ok(())
}

/// Exactly `127.0.0.1`, `[::1]` or `localhost`, with or without a port.
fn is_loopback_host(host: &str) -> bool {
    let (name_ok, port) = match host.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((name, tail)) => (name == "::1", tail),
            None => return false,
        },
        None => {
            let (name, tail) = host.split_at(host.find(':').unwrap_or(host.len()));
            (name == "127.0.0.1" || name.eq_ignore_ascii_case("localhost"), tail)
        }
    };
    let port_ok = port.is_empty()
        || port
            .strip_prefix(':')
            .is_some_and(|p| (1..=5).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()));
    name_ok && port_ok
}

/// A body of a tokenless local request must say it is JSON: a web page
/// cannot send that without a preflight.
pub(crate) fn local_json(caller: &Caller, headers: &HeaderMap) -> Result<(), ApiError> {
    if !matches!(caller, Caller::Local) {
        return Ok(());
    }
    let json = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(';').next().is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json")));
    if json {
        Ok(())
    } else {
        Err(ApiError::new(ErrorCode::UnsupportedMedia, "the body must be application/json"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(auth: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(a) = auth {
            h.insert(AUTHORIZATION, HeaderValue::from_str(a).unwrap());
        }
        h
    }

    #[test]
    fn local_needs_no_token_only_when_allowed() {
        let store = StaticTokens::new().with("s3cret", ClientInfo::own("phone"));
        let local = Peer::local();
        let net = Peer::tcp("192.0.2.5:5000".parse().unwrap());
        assert_eq!(
            authenticate(&store, true, Some(&local), &headers(None)),
            Ok(Caller::Local)
        );
        assert!(authenticate(&store, false, Some(&local), &headers(None)).is_err());
        assert!(authenticate(&store, true, Some(&net), &headers(None)).is_err());
        assert!(authenticate(&store, true, None, &headers(None)).is_err());
        let c = authenticate(&store, true, Some(&net), &headers(Some("Bearer s3cret"))).unwrap();
        assert_eq!(c.owner(), Owner::Client("phone".into()));
        // a stale token is rejected even locally
        let e = authenticate(&store, true, Some(&local), &headers(Some("Bearer old"))).unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidToken);
        assert!(authenticate(&store, true, Some(&local), &headers(Some("Basic eA=="))).is_err());
    }

    const LOOPBACK: LocalAccess = LocalAccess {
        socket: true,
        loopback_tcp: true,
    };

    fn with(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn loopback_tcp_needs_a_token_unless_configured() {
        let store = StaticTokens::new().with("s3cret", ClientInfo::own("phone"));
        let tcp = Peer::tcp("127.0.0.1:7472".parse().unwrap());
        let host = with(&[("host", "127.0.0.1:7472")]);
        // the default: tokenless only over the socket
        let e = authenticate(&store, true, Some(&tcp), &host).unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidToken);
        assert_eq!(authenticate(&store, true, Some(&Peer::local()), &host), Ok(Caller::Local));
        let e = authenticate_with(&store, LocalAccess::default(), Some(&tcp), &host).unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidToken);
        // loopback TCP is no way around the socket rule's off switch
        let only_tcp = LocalAccess {
            socket: false,
            loopback_tcp: true,
        };
        assert!(authenticate_with(&store, only_tcp, Some(&tcp), &host).is_err());
        assert_eq!(authenticate_with(&store, LOOPBACK, Some(&tcp), &host), Ok(Caller::Local));
        // a token always works
        let mut h = host.clone();
        h.insert(AUTHORIZATION, HeaderValue::from_static("Bearer s3cret"));
        assert!(matches!(authenticate(&store, true, Some(&tcp), &h), Ok(Caller::Client(_))));
        // a non-loopback TCP peer never counts as local
        let lan = Peer::tcp("192.0.2.5:5000".parse().unwrap());
        assert!(authenticate_with(&store, LOOPBACK, Some(&lan), &host).is_err());
    }

    #[test]
    fn a_web_page_is_no_local_caller() {
        let store = StaticTokens::new();
        let tcp = Peer::tcp("127.0.0.1:7472".parse().unwrap());
        for host in ["127.0.0.1:7472", "127.0.0.1", "localhost", "[::1]:7472", "[::1]", "LOCALHOST:1"] {
            assert_eq!(
                authenticate_with(&store, LOOPBACK, Some(&tcp), &with(&[("host", host)])),
                Ok(Caller::Local),
                "{host}"
            );
        }
        for host in [
            "evil.example",
            "evil.example:7472",
            "127.0.0.2:7472",
            "127.1",
            "localhost.evil.example",
            "localhost:",
            "localhost:x",
            "[::1]x",
            "[::ffff:127.0.0.1]:7472",
            "0.0.0.0",
        ] {
            let e = authenticate_with(&store, LOOPBACK, Some(&tcp), &with(&[("host", host)])).unwrap_err();
            assert_eq!(e.code, ErrorCode::Forbidden, "{host}");
        }
        // over TCP the host name must be there
        let e = authenticate_with(&store, LOOPBACK, Some(&tcp), &HeaderMap::new()).unwrap_err();
        assert_eq!(e.code, ErrorCode::Forbidden);
        for (k, v) in [
            ("origin", "https://evil.example"),
            ("origin", "null"),
            ("sec-fetch-site", "cross-site"),
            ("sec-fetch-site", "same-origin"),
            ("sec-fetch-mode", "no-cors"),
            ("sec-fetch-dest", "empty"),
        ] {
            let h = with(&[("host", "localhost"), (k, v)]);
            let e = authenticate_with(&store, LOOPBACK, Some(&tcp), &h).unwrap_err();
            assert_eq!(e.code, ErrorCode::Forbidden, "{k}: {v}");
            // the socket gets the browser check too
            let e = authenticate(&store, true, Some(&Peer::local()), &with(&[(k, v)])).unwrap_err();
            assert_eq!(e.code, ErrorCode::Forbidden, "socket {k}: {v}");
        }
        // the Unix socket has no host name to check
        assert_eq!(
            authenticate(&store, true, Some(&Peer::local()), &with(&[("host", "node")])),
            Ok(Caller::Local)
        );
        assert!(local_json(&Caller::Local, &with(&[("content-type", "text/plain")])).is_err());
        assert!(local_json(&Caller::Local, &with(&[("content-type", "application/json; charset=utf-8")])).is_ok());
    }

    #[test]
    fn loopback_addresses_are_local() {
        assert!(Peer::tcp("127.0.0.1:1".parse().unwrap()).local);
        assert!(Peer::tcp("[::1]:1".parse().unwrap()).local);
        assert!(!Peer::tcp("10.0.0.1:1".parse().unwrap()).local);
        assert!(!Peer::tcp("127.0.0.1:1".parse().unwrap()).is_socket());
        assert!(Peer::local().is_socket());
        assert!(!Peer::network().is_socket());
    }
}
