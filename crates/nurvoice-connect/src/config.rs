//! The TOML configuration. Every section has working defaults; only push
//! is on without configuration, and it stays in "disabled" mode (log only)
//! until an APNs key is configured.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use nurvoice_proto::grant::GrantClass;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// HTTP API (push and bridge). TLS is terminated by a reverse proxy in
    /// front of it.
    pub listen: SocketAddr,
    /// SQLite database and, unless configured otherwise, the bridge store.
    pub data_dir: PathBuf,
    /// Take the client address from `X-Forwarded-For`, but only on
    /// connections from `trusted_proxies`; otherwise every caller could pick
    /// its own rate-limit bucket.
    pub trust_forwarded_for: bool,
    /// Addresses of the reverse proxies (CIDR, e.g. `"10.212.41.0/28"`) as
    /// this service sees them. Required with `trust_forwarded_for`.
    pub trusted_proxies: Vec<IpCidr>,
    pub limits: LimitsConfig,
    pub push: PushConfig,
    pub attest: AttestConfig,
    /// The grant gate. Absent: the endpoint is off (404). Written into a
    /// configuration, the section makes an older binary refuse to start
    /// (unknown fields are denied), so take it out before a rollback.
    pub gate: Option<GateConfig>,
    pub relay: RelayConfig,
    pub bridge: BridgeConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 8080)),
            data_dir: PathBuf::from("/var/lib/nurvoice-connect"),
            trust_forwarded_for: false,
            trusted_proxies: Vec::new(),
            limits: LimitsConfig::default(),
            push: PushConfig::default(),
            attest: AttestConfig::default(),
            gate: None,
            relay: RelayConfig::default(),
            bridge: BridgeConfig::default(),
        }
    }
}

impl Config {
    pub fn from_toml(text: &str) -> anyhow::Result<Self> {
        let cfg: Config = toml::from_str(text)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
        Self::from_toml(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.trust_forwarded_for || !self.trusted_proxies.is_empty(),
            "trust_forwarded_for needs trusted_proxies: the reverse proxy's addresses as CIDR"
        );
        if let Some(apns) = &self.push.apns {
            anyhow::ensure!(
                apns.key_id.len() == 10 && apns.key_id.bytes().all(|b| b.is_ascii_alphanumeric()),
                "push.apns.key_id must be the 10-character key id"
            );
            anyhow::ensure!(
                apns.team_id.len() == 10 && apns.team_id.bytes().all(|b| b.is_ascii_alphanumeric()),
                "push.apns.team_id must be the 10-character team id"
            );
        }
        if self.attest.mode != AttestMode::Off {
            anyhow::ensure!(
                !self.attest.app_ids.is_empty(),
                "attest.app_ids must list TEAMID.bundle.id when attest.mode is not \"off\""
            );
        }
        if let Some(g) = &self.gate {
            g.validate(&self.attest)?;
        }
        for id in &self.relay.endpoints {
            anyhow::ensure!(
                nurvoice_proto::pairing::parse_hex32(id).is_some(),
                "relay.endpoints: {id:?} is not a 64-digit hex endpoint id"
            );
        }
        if self.relay.access != RelayAccess::Everyone {
            anyhow::ensure!(
                !self.relay.endpoints.is_empty(),
                "relay.endpoints must not be empty for an allowlist or denylist"
            );
        }
        anyhow::ensure!(self.bridge.ttl_hours > 0, "bridge.ttl_hours must be > 0");
        Ok(())
    }

    /// Settings that start fine but leave something unprotected; logged at
    /// startup.
    pub fn warnings(&self) -> Vec<&'static str> {
        let mut w = Vec::new();
        if self.gate.as_ref().is_some_and(|g| g.cloud_mailbox.is_none()) {
            w.push(
                "[gate] is set without gate.cloud_mailbox: uploads to the cloud node need no grant and the gate's limits do not apply to them",
            );
        }
        w
    }

    /// The proxies whose `X-Forwarded-For` counts; empty when it never does.
    pub fn forwarded_for_from(&self) -> Vec<IpCidr> {
        if self.trust_forwarded_for {
            self.trusted_proxies.clone()
        } else {
            Vec::new()
        }
    }

    /// The gate's signing key file: configured, else in the data directory.
    pub fn gate_key_path(&self, g: &GateConfig) -> PathBuf {
        g.signing_key_path
            .clone()
            .unwrap_or_else(|| self.data_dir.join("gate-signing.key"))
    }

    pub fn gate_secret_path(&self, g: &GateConfig) -> PathBuf {
        g.hmac_secret_path
            .clone()
            .unwrap_or_else(|| self.data_dir.join("gate-hmac.secret"))
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("connect.sqlite")
    }

    pub fn bridge_dir(&self) -> PathBuf {
        self.bridge
            .dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("bridge"))
    }
}

/// An address range, `addr/prefix` (a bare address is a single host).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpCidr {
    net: IpAddr,
    prefix: u8,
}

impl IpCidr {
    /// IPv4-mapped IPv6 addresses count as their IPv4 address.
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.net, ip.to_canonical()) {
            (IpAddr::V4(n), IpAddr::V4(a)) => {
                let mask = u32::MAX.checked_shl(32 - self.prefix as u32).unwrap_or(0);
                u32::from(n) & mask == u32::from(a) & mask
            }
            (IpAddr::V6(n), IpAddr::V6(a)) => {
                let mask = u128::MAX.checked_shl(128 - self.prefix as u32).unwrap_or(0);
                u128::from(n) & mask == u128::from(a) & mask
            }
            _ => false,
        }
    }
}

impl FromStr for IpCidr {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let (addr, prefix) = match s.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (s, None),
        };
        let net = addr
            .trim()
            .parse::<IpAddr>()
            .map_err(|_| format!("{s:?} is not an address or CIDR range"))?
            .to_canonical();
        let max = if net.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            None => max,
            Some(p) => p
                .trim()
                .parse::<u8>()
                .ok()
                .filter(|p| *p <= max)
                .ok_or_else(|| format!("{s:?}: prefix must be 0..={max}"))?,
        };
        Ok(Self { net, prefix })
    }
}

impl<'de> Deserialize<'de> for IpCidr {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// Per-client-address limits over every HTTP endpoint.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LimitsConfig {
    pub per_ip_per_minute: u32,
    pub per_ip_burst: u32,
    /// Most client addresses tracked at once; beyond that, new addresses are
    /// turned away until old buckets have refilled.
    pub max_tracked: usize,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            per_ip_per_minute: 120,
            per_ip_burst: 60,
            max_tracked: 100_000,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PushConfig {
    pub enabled: bool,
    /// Wakes per hour forwarded for one handle (answered as
    /// `limit_per_hour` on registration).
    pub limit_per_hour: u32,
    /// Wakes a handle may send in a row before the hourly rate applies.
    pub burst: u32,
    /// Registrations per client address and hour.
    pub register_per_ip_per_hour: u32,
    /// Allowed APNs topics (bundle ids). Empty: any topic.
    pub topics: Vec<String>,
    /// Without this section the gateway runs in "disabled" mode: it accepts
    /// registrations and wakes and only logs what it would send.
    pub apns: Option<ApnsConfig>,
}

impl Default for PushConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            limit_per_hour: 60,
            burst: 10,
            register_per_ip_per_hour: 30,
            topics: Vec::new(),
            apns: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApnsConfig {
    /// The `.p8` signing key (PKCS#8 PEM) from the Apple developer account.
    pub key_path: PathBuf,
    pub key_id: String,
    pub team_id: String,
    #[serde(default = "default_apns_production")]
    pub production_url: String,
    #[serde(default = "default_apns_sandbox")]
    pub sandbox_url: String,
}

fn default_apns_production() -> String {
    "https://api.push.apple.com".into()
}
fn default_apns_sandbox() -> String {
    "https://api.sandbox.push.apple.com".into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttestMode {
    /// The attestation field is ignored.
    #[default]
    Off,
    /// Checked and logged, never refused (to watch before requiring it).
    Log,
    /// Registrations without a valid attestation are refused.
    Require,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AttestConfig {
    pub mode: AttestMode,
    /// `TEAMID.bundle.id` of every app allowed to register.
    pub app_ids: Vec<String>,
    /// Also accept development attestations (`appattestdevelop`).
    pub allow_development: bool,
    /// Replaces the built-in Apple App Attestation Root CA (PEM).
    pub root_ca_path: Option<PathBuf>,
}

impl Default for AttestConfig {
    fn default() -> Self {
        Self {
            mode: AttestMode::Off,
            app_ids: Vec::new(),
            allow_development: false,
            root_ca_path: None,
        }
    }
}

/// The gate (`POST /connect/v1/grant`): checks App Attest and the signed
/// AppTransaction and signs grants. Every field has a default; the section
/// itself switches the gate on.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GateConfig {
    /// Ed25519 signing key (32 raw bytes), created on first start.
    /// Default: `<data_dir>/gate-signing.key`.
    pub signing_key_path: Option<PathBuf>,
    /// Secret (32 raw bytes, created on first start) of the HMAC that turns
    /// an anchor value into a bucket. Losing it moves every user into a new
    /// bucket. Default: `<data_dir>/gate-hmac.secret`.
    pub hmac_secret_path: Option<PathBuf>,
    /// What a Sandbox or Xcode AppTransaction (TestFlight, App Review) is
    /// worth. Never `subscription` or `pack`: a sandbox purchase is free.
    pub sandbox_class: GrantClass,
    /// What a Production AppTransaction is worth without a valid purchase:
    /// `trial` (the free sample), never `subscription` or `pack`. A
    /// subscription is only ever the result of a checked transaction.
    pub production_class: GrantClass,
    /// Product ids of the auto-renewable subscriptions
    /// (`GrantRequest::transactions`) that make a grant a subscription's.
    /// Empty: purchases are not read.
    pub subscription_products: Vec<String>,
    /// Who computes for every class but `beta` (trial, review,
    /// subscription): `"groq"` for the paid processor. Unset: `processor`
    /// for all. The paid class never runs on `media`.
    pub paid_processor: Option<String>,
    /// The app's bundle id; with `team_id` it is the App Attest app id.
    /// Unset: taken from the first `attest.app_ids` entry.
    pub bundle_id: Option<String>,
    pub team_id: Option<String>,
    /// Who computes the grant's work, written into every grant.
    pub processor: String,
    /// Buckets that get no grant: `anchor:bucket` in full or as the label
    /// the logs show (`anchor:` and at least the first 8 characters).
    pub blocked_buckets: Vec<String>,
    /// Emergency cut-off (Unix seconds) for nodes to apply; the gate only
    /// publishes it with its key.
    pub not_before: Option<i64>,
    pub grant_ttl_days: u32,
    /// Requests per client address and hour (on top of `limits`).
    pub per_ip_per_hour: u32,
    /// The bridge mailbox of the cloud node (the 32 hex digits of
    /// `bridge_mailbox` of its bridge key). Connect takes an upload into
    /// it only with a grant this gate signed, checked before the first
    /// byte of the body is read. Unset: the mailbox is open like any other
    /// (senders only know the public key).
    pub cloud_mailbox: Option<String>,
    /// What one bucket may hold in the cloud mailbox at once: bytes and
    /// objects (uploads the node has not taken yet). More is a 429.
    pub cloud_bucket_max_bytes: u64,
    pub cloud_bucket_max_objects: u32,
    /// What one client address may upload into the cloud mailbox within the
    /// bridge TTL; smaller than `bridge.max_bytes_per_ip`, which counts too.
    pub cloud_max_bytes_per_ip: u64,
    /// Buckets one client address may start (first attestation) per 24 h;
    /// more is a 429.
    pub new_buckets_per_ip_per_day: u32,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self {
            signing_key_path: None,
            hmac_secret_path: None,
            sandbox_class: GrantClass::Beta,
            production_class: GrantClass::Trial,
            subscription_products: Vec::new(),
            paid_processor: None,
            bundle_id: None,
            team_id: None,
            processor: "media".into(),
            blocked_buckets: Vec::new(),
            not_before: None,
            grant_ttl_days: 30,
            per_ip_per_hour: 30,
            cloud_mailbox: None,
            cloud_bucket_max_bytes: 200 * 1024 * 1024,
            cloud_bucket_max_objects: 20,
            cloud_max_bytes_per_ip: 512 * 1024 * 1024,
            new_buckets_per_ip_per_day: 5,
        }
    }
}

impl GateConfig {
    /// `TEAMID.bundle.id` of the app: the pair given here, or the first
    /// `attest.app_ids` entry.
    pub fn app_id(&self, attest: &AttestConfig) -> Option<String> {
        match (&self.team_id, &self.bundle_id) {
            (Some(t), Some(b)) => Some(format!("{t}.{b}")),
            _ => attest.app_ids.first().cloned(),
        }
    }

    /// The bundle id: configured, else the part after the team id.
    pub fn bundle(&self, attest: &AttestConfig) -> Option<String> {
        self.bundle_id.clone().or_else(|| {
            self.app_id(attest)
                .and_then(|a| a.split_once('.').map(|(_, b)| b.to_string()))
        })
    }

    fn validate(&self, attest: &AttestConfig) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.team_id.is_some() == self.bundle_id.is_some(),
            "gate.team_id and gate.bundle_id belong together"
        );
        anyhow::ensure!(
            self.app_id(attest).is_some() && self.bundle(attest).is_some_and(|b| !b.is_empty()),
            "gate needs gate.team_id and gate.bundle_id, or attest.app_ids"
        );
        anyhow::ensure!(
            !self.sandbox_class.is_paid(),
            "gate.sandbox_class must not be subscription or pack: a sandbox purchase proves nothing"
        );
        anyhow::ensure!(
            !self.production_class.is_paid(),
            "gate.production_class must not be subscription or pack: only a checked purchase makes a subscription"
        );
        anyhow::ensure!(
            self.subscription_products
                .iter()
                .all(|p| !p.is_empty() && p.len() <= 128 && !p.chars().any(char::is_whitespace)),
            "gate.subscription_products: product ids, not empty and without spaces"
        );
        anyhow::ensure!(
            self.paid_processor.as_deref().is_none_or(|p| !p.is_empty()),
            "gate.paid_processor must not be empty"
        );
        // a purchase never runs on the free (beta) machine: the paid grant
        // names another processor, which the nodes check against their own
        anyhow::ensure!(
            self.subscription_products.is_empty()
                || self.paid_processor.as_deref().is_some_and(|p| p != self.processor),
            "gate.subscription_products needs gate.paid_processor, different from gate.processor"
        );
        anyhow::ensure!(
            (1..=35).contains(&self.grant_ttl_days),
            "gate.grant_ttl_days must be 1..=35"
        );
        anyhow::ensure!(!self.processor.is_empty(), "gate.processor must not be empty");
        if let Some(m) = &self.cloud_mailbox {
            anyhow::ensure!(
                m.len() == 32 && m.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "gate.cloud_mailbox must be 32 lower-case hex digits"
            );
        }
        anyhow::ensure!(
            self.cloud_bucket_max_bytes > 0
                && self.cloud_bucket_max_objects > 0
                && self.cloud_max_bytes_per_ip > 0,
            "gate.cloud_bucket_max_bytes, cloud_bucket_max_objects and cloud_max_bytes_per_ip must be > 0"
        );
        for b in &self.blocked_buckets {
            anyhow::ensure!(
                parse_blocked(b).is_some(),
                "gate.blocked_buckets: {b:?} is not anchor:bucket with at least 8 hex digits"
            );
        }
        Ok(())
    }
}

/// A blocklist entry as (anchor, bucket prefix), lower-cased.
pub fn parse_blocked(s: &str) -> Option<(nurvoice_proto::grant::AnchorKind, String)> {
    let (anchor, rest) = s.trim().split_once(':')?;
    let anchor = nurvoice_proto::grant::AnchorKind::parse(anchor)?;
    let rest = rest.to_ascii_lowercase();
    (rest.len() >= 8 && rest.len() <= 64 && rest.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some((anchor, rest))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayAccess {
    #[default]
    Everyone,
    /// Only the endpoint ids in `endpoints`.
    Allowlist,
    /// Everyone except the endpoint ids in `endpoints`.
    Denylist,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RelayConfig {
    pub enabled: bool,
    /// Plain HTTP: the captive-portal probe, and the relay itself when no
    /// `tls` is configured (TLS then comes from the reverse proxy).
    pub http_bind: SocketAddr,
    pub tls: Option<RelayTls>,
    /// QUIC address discovery (UDP); needs `tls`.
    pub quic_bind: Option<SocketAddr>,
    pub access: RelayAccess,
    /// Endpoint ids (64 hex digits) for the allowlist or denylist.
    pub endpoints: Vec<String>,
    pub max_clients: usize,
    pub max_connections_per_endpoint: usize,
    /// Per-client receive rate; unset means unlimited.
    pub rx_bytes_per_second: Option<u32>,
    pub rx_burst_bytes: Option<u32>,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            http_bind: SocketAddr::from(([0u16; 8], 3340)),
            tls: None,
            quic_bind: None,
            access: RelayAccess::Everyone,
            endpoints: Vec::new(),
            max_clients: 10_000,
            max_connections_per_endpoint: 4,
            rx_bytes_per_second: Some(2 * 1024 * 1024),
            rx_burst_bytes: Some(8 * 1024 * 1024),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum RelayTls {
    Manual {
        https_bind: SocketAddr,
        cert_path: PathBuf,
        key_path: PathBuf,
    },
    #[serde(rename = "letsencrypt")]
    LetsEncrypt {
        https_bind: SocketAddr,
        hostnames: Vec<String>,
        contact: String,
        cache_dir: PathBuf,
        #[serde(default = "yes")]
        production: bool,
    },
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BridgeConfig {
    pub enabled: bool,
    /// Default: `<data_dir>/bridge`.
    pub dir: Option<PathBuf>,
    pub max_object_bytes: u64,
    pub max_mailbox_bytes: u64,
    pub max_total_bytes: u64,
    /// Objects older than this are deleted.
    pub ttl_hours: u64,
    /// Long-polls held open at once.
    pub max_waiters: usize,
    /// Uploads streaming in at once, in total and per client address.
    pub max_uploads: usize,
    pub max_uploads_per_ip: usize,
    /// Slowest average upload rate accepted once `upload_grace_secs` have
    /// passed; 0 leaves only the idle timeout. Keeps slow senders from
    /// holding upload slots and quota.
    pub min_upload_bytes_per_second: u64,
    pub upload_grace_secs: u64,
    /// What one client address may store within `ttl_hours`, deleted
    /// objects included; each object counts at least 256 KiB. Uploads carry
    /// no credentials, so this is what keeps a single source from filling
    /// the whole store.
    pub max_bytes_per_ip: u64,
    /// Lets anyone who knows a mailbox list, read and delete in it, as
    /// before 0.2. Only for the time it takes to update nodes and apps
    /// that do not send the owner's proof yet; off by default.
    pub open_mailboxes: bool,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dir: None,
            max_object_bytes: 512 * 1024 * 1024,
            max_mailbox_bytes: 2 * 1024 * 1024 * 1024,
            max_total_bytes: 20 * 1024 * 1024 * 1024,
            ttl_hours: 72,
            max_waiters: 1024,
            max_uploads: 64,
            max_uploads_per_ip: 4,
            min_upload_bytes_per_second: 8 * 1024,
            upload_grace_secs: 30,
            max_bytes_per_ip: 2 * 1024 * 1024 * 1024,
            open_mailboxes: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_config_is_valid_and_push_only() {
        let c = Config::from_toml("").unwrap();
        assert!(c.push.enabled && c.push.apns.is_none());
        assert!(!c.relay.enabled && !c.bridge.enabled);
        assert_eq!(c.attest.mode, AttestMode::Off);
    }

    #[test]
    fn a_gate_without_a_cloud_mailbox_is_warned_about() {
        let gate = "[gate]\nteam_id = \"TEAMID1234\"\nbundle_id = \"app.example.voice\"\n";
        assert!(Config::from_toml("").unwrap().warnings().is_empty());
        assert_eq!(Config::from_toml(gate).unwrap().warnings().len(), 1);
        let with = format!("{gate}cloud_mailbox = {:?}\n", "ab".repeat(16));
        assert!(Config::from_toml(&with).unwrap().warnings().is_empty());
    }

    #[test]
    fn example_config_parses() {
        let text = include_str!("../../../deploy/connect/connect.example.toml");
        let c = Config::from_toml(text).unwrap();
        assert_eq!(c.listen.port(), 8080);
        assert!(c.relay.enabled);
        assert!(!c.bridge.enabled);
        assert!(c.forwarded_for_from().is_empty());
    }

    #[test]
    fn the_vps_config_trusts_only_its_proxy_network() {
        let text = include_str!("../../../deploy/connect/vps/connect.toml");
        let c = Config::from_toml(text).unwrap();
        let from = c.forwarded_for_from();
        assert!(!from.is_empty());
        let gateway: IpAddr = "10.212.41.1".parse().unwrap();
        assert!(from.iter().any(|n| n.contains(gateway)));
        // not even the container's own neighbours in the subnet
        for outside in ["203.0.113.9", "127.0.0.1", "10.212.41.2", "::1"] {
            let ip: IpAddr = outside.parse().unwrap();
            assert!(!from.iter().any(|n| n.contains(ip)), "{outside}");
        }
    }

    #[test]
    fn forwarded_for_needs_trusted_proxies() {
        let err = Config::from_toml("trust_forwarded_for = true").unwrap_err();
        assert!(err.to_string().contains("trusted_proxies"), "{err}");
        let c = Config::from_toml(
            "trust_forwarded_for = true\ntrusted_proxies = [\"10.0.0.0/8\", \"::1\"]",
        )
        .unwrap();
        assert_eq!(c.forwarded_for_from().len(), 2);
        // listed proxies do nothing while trust is off
        let c = Config::from_toml("trusted_proxies = [\"10.0.0.0/8\"]").unwrap();
        assert!(c.forwarded_for_from().is_empty());
        for bad in ["10.0.0.0/33", "::/129", "nope", "10.0.0.0/x", ""] {
            let text = format!("trusted_proxies = [{bad:?}]");
            assert!(Config::from_toml(&text).is_err(), "{bad}");
        }
    }

    #[test]
    fn cidr_ranges() {
        let net: IpCidr = "10.212.41.0/28".parse().unwrap();
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(net.contains(ip("10.212.41.0")));
        assert!(net.contains(ip("10.212.41.15")));
        assert!(!net.contains(ip("10.212.41.16")));
        assert!(net.contains(ip("::ffff:10.212.41.1")), "v4-mapped");
        assert!(!net.contains(ip("2001:db8::1")));
        let host: IpCidr = "127.0.0.1".parse().unwrap();
        assert!(host.contains(ip("127.0.0.1")) && !host.contains(ip("127.0.0.2")));
        let all: IpCidr = "0.0.0.0/0".parse().unwrap();
        assert!(all.contains(ip("198.51.100.1")));
        let v6: IpCidr = "2001:db8:1::/48".parse().unwrap();
        assert!(v6.contains(ip("2001:db8:1:ffff::1")));
        assert!(!v6.contains(ip("2001:db8:2::1")));
    }

    #[test]
    fn gate_section_is_optional_and_checked() {
        assert!(Config::from_toml("").unwrap().gate.is_none());
        // needs an app id from somewhere
        assert!(Config::from_toml("[gate]").is_err());
        let ok = "[gate]\nteam_id = \"TEAMID1234\"\nbundle_id = \"app.example.voice\"";
        let c = Config::from_toml(ok).unwrap();
        let g = c.gate.as_ref().unwrap();
        assert_eq!(g.app_id(&c.attest).as_deref(), Some("TEAMID1234.app.example.voice"));
        assert_eq!(g.sandbox_class, GrantClass::Beta);
        assert_eq!(g.grant_ttl_days, 30);
        // or from the attest section
        let c = Config::from_toml(
            "[attest]\nmode = \"log\"\napp_ids = [\"TEAMID1234.app.example.voice\"]\n[gate]",
        )
        .unwrap();
        let g = c.gate.as_ref().unwrap();
        assert_eq!(g.bundle(&c.attest).as_deref(), Some("app.example.voice"));
        for bad in [
            "sandbox_class = \"subscription\"",
            "sandbox_class = \"pack\"",
            "production_class = \"subscription\"",
            "grant_ttl_days = 0",
            "grant_ttl_days = 90",
            "blocked_buckets = [\"apple:abc\"]",
            "blocked_buckets = [\"nope:abcdef012345\"]",
            "typo = 1",
        ] {
            let text = format!("{ok}\n{bad}");
            assert!(Config::from_toml(&text).is_err(), "{bad}");
        }
        let text = format!("{ok}\nblocked_buckets = [\"apple:ABCDEF01\"]\nsandbox_class = \"review\"");
        assert!(Config::from_toml(&text).is_ok());
    }

    #[test]
    fn rejects_typos_and_bad_values() {
        assert!(Config::from_toml("lisen = \"0.0.0.0:1\"").is_err());
        assert!(
            Config::from_toml("[attest]\nmode = \"require\"").is_err(),
            "require without app ids"
        );
        assert!(Config::from_toml("[relay]\naccess = \"allowlist\"").is_err());
        assert!(Config::from_toml("[relay]\nendpoints = [\"xyz\"]").is_err());
        let tls = r#"
[relay]
enabled = true
[relay.tls]
mode = "letsencrypt"
https_bind = "[::]:443"
hostnames = ["relay.example"]
contact = "ops@example.com"
cache_dir = "/var/lib/nurvoice-connect/acme"
"#;
        let c = Config::from_toml(tls).unwrap();
        assert!(matches!(
            c.relay.tls,
            Some(RelayTls::LetsEncrypt {
                production: true,
                ..
            })
        ));
    }
}
