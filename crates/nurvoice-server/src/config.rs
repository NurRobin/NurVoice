//! `server.toml`: roles, listeners, clients and the settings of each role.
//! See `deploy/server/server.example.toml` for a commented example.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Transcribes (the proto role `compute`).
    Worker,
    /// Hands jobs to the configured nodes.
    Router,
    /// Keeps ops and blobs until every device of the swarm has them.
    Cache,
    /// A full replica of the archive (the proto role `collection`).
    Collection,
}

impl Role {
    pub fn parse(s: &str) -> Option<Role> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "worker" | "compute" => Role::Worker,
            "router" => Role::Router,
            "cache" => Role::Cache,
            "collection" => Role::Collection,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Shown name; default: the host name.
    pub name: Option<String>,
    /// Device id (UUID); default: created once and kept in `data_dir/device-id`.
    pub device: Option<String>,
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    #[serde(default = "default_roles")]
    pub roles: Vec<Role>,
    /// Callers on the Unix socket need no token; loopback TCP always does
    /// (any process, a browser page or a proxy on this host reaches it).
    #[serde(default = "yes")]
    pub local_without_token: bool,
    #[serde(default)]
    pub listen: Listen,
    #[serde(default)]
    pub tokens: Vec<TokenConfig>,
    pub worker: Option<WorkerSection>,
    #[serde(default)]
    pub router: RouterSection,
    #[serde(default)]
    pub cache: CacheSection,
    #[serde(default)]
    pub notify: NotifySection,
}

/// `[notify]`: who hears that a job ended, besides the push targets the
/// paired apps register (`PUT /v1/push`). No transcript text goes out.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotifySection {
    #[serde(default)]
    pub webhooks: Vec<HookEntry>,
    #[serde(default)]
    pub ntfy: Vec<HookEntry>,
    /// NurVoice Connect gateway for handles registered without one.
    pub connect_url: Option<String>,
    /// The bridge at `connect_url` (role worker only): tickets carry the
    /// bridge key (`data_dir/bridge.key`) and the server long-polls its
    /// mailbox there. Unset: on whenever `connect_url` is set.
    pub bridge: Option<bool>,
    /// Stage 2 (needs the `apns` feature): the own app build's key.
    pub apns: Option<ApnsEntry>,
}

/// A webhook or ntfy topic; `token` goes as `Authorization: Bearer`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookEntry {
    pub url: String,
    pub token: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApnsEntry {
    /// The `.p8` file (never its content in this file).
    pub key_path: PathBuf,
    pub key_id: String,
    pub team_id: String,
    /// The app's bundle id.
    pub topic: String,
}

fn default_data_dir() -> PathBuf {
    PathBuf::from("/var/lib/nurvoice-server")
}

fn default_roles() -> Vec<Role> {
    vec![Role::Worker]
}

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Listen {
    /// Plain HTTP; meant for 127.0.0.1 (a reverse proxy, the local admin).
    /// An address that is not loopback needs `http_on_network`.
    pub http: Option<SocketAddr>,
    /// Allows `http` on an address that is not loopback, where tokens and
    /// audio cross that network unencrypted: for a server behind a TLS
    /// proxy in a container network. Off by default.
    #[serde(default)]
    pub http_on_network: bool,
    /// HTTPS with the self-signed certificate in `data_dir`.
    pub https: Option<SocketAddr>,
    pub unix: Option<PathBuf>,
    /// The iroh endpoint (key in `data_dir/iroh.key`).
    #[serde(default)]
    pub iroh: bool,
    /// `"default"` (n0 relays), `"none"`, or a list of relay URLs (an own
    /// relay or NurVoice Connect first, n0 as fallback with `relay_fallback`).
    #[serde(default)]
    pub relays: Relays,
    #[serde(default = "yes")]
    pub relay_fallback: bool,
    /// Extra names for the certificate (it is pinned, so they are cosmetic).
    #[serde(default)]
    pub tls_names: Vec<String>,
    /// URLs a client should try, for the pairing ticket (`--ticket`).
    #[serde(default)]
    pub public_urls: Vec<String>,
}

impl Default for Listen {
    fn default() -> Self {
        Listen {
            http: Some(SocketAddr::from((
                [127, 0, 0, 1],
                nurvoice_proto::endpoints::DEFAULT_PORT,
            ))),
            http_on_network: false,
            https: None,
            unix: None,
            iroh: false,
            relays: Relays::default(),
            relay_fallback: true,
            tls_names: Vec::new(),
            public_urls: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(untagged)]
pub enum Relays {
    #[default]
    #[serde(skip)]
    Default,
    Word(String),
    List(Vec<String>),
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenConfig {
    /// The client's id; its jobs carry it as their source.
    pub client: String,
    /// The token itself, or (better) only its SHA-256 as 64 hex digits.
    pub token: Option<String>,
    pub token_sha256: Option<String>,
    /// One of the user's own devices (sync, own priority classes).
    #[serde(default = "yes")]
    pub own: bool,
    /// The paired replica's device id; makes it a swarm member of the cache.
    pub device: Option<String>,
    /// May remove devices from the swarm.
    #[serde(default)]
    pub admin: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerSection {
    /// `nurvoice-asr-<variant>`; default: next to this program.
    pub asr: Option<PathBuf>,
    pub model: PathBuf,
    pub model_name: Option<String>,
    pub engine: Option<String>,
    #[serde(default)]
    pub gpu: bool,
    #[serde(default = "default_gpu_wait")]
    pub gpu_wait: nurvoice_gpu::GpuWait,
    #[serde(default = "default_min_free")]
    pub gpu_min_free_vram_mb: u64,
    #[serde(default = "default_unload")]
    pub unload_after_secs: u64,
    /// For uploads that are neither WAV nor Ogg/Opus; `""` turns it off.
    #[serde(default = "default_ffmpeg")]
    pub ffmpeg: String,
    #[serde(default = "one")]
    pub beam_size: u32,
    #[serde(default)]
    pub threads: u32,
    pub vad_model: Option<String>,
    pub language: Option<String>,
    #[serde(default = "default_max_queued")]
    pub max_queued: usize,
    #[serde(default = "default_max_upload_mb")]
    pub max_upload_mb: usize,
}

fn default_gpu_wait() -> nurvoice_gpu::GpuWait {
    // Existing servers have always started jobs immediately.
    nurvoice_gpu::GpuWait::Never
}
fn default_min_free() -> u64 {
    nurvoice_gpu::Policy::default().min_free_mb
}
fn default_unload() -> u64 {
    120
}
fn default_ffmpeg() -> String {
    "ffmpeg".into()
}
fn one() -> u32 {
    1
}
fn default_max_queued() -> usize {
    16
}
fn default_max_upload_mb() -> usize {
    256
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouterSection {
    pub health_timeout_ms: Option<u64>,
    pub iroh_health_timeout_ms: Option<u64>,
    pub health_ttl_ms: Option<u64>,
    pub down_for_secs: Option<u64>,
    pub max_queue: Option<u32>,
    pub max_upload_mb: Option<usize>,
    pub upload_timeout_secs: Option<u64>,
    pub answer_timeout_secs: Option<u64>,
    pub allow_fallback: Option<bool>,
    #[serde(default)]
    pub nodes: Vec<NodeConfigEntry>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeConfigEntry {
    pub name: String,
    /// The worker in this process (roles worker and router together).
    #[serde(default)]
    pub local: bool,
    /// A pairing ticket of the node (`NV1...`) that carries a token (a
    /// headless server's `--ticket`); or the fields below. A ticket with a
    /// one-time code is refused: it would be used up by the first start.
    pub ticket: Option<String>,
    pub device: Option<String>,
    #[serde(default)]
    pub urls: Vec<String>,
    /// SHA-256 of the node's certificate, 64 hex digits.
    pub pin: Option<String>,
    /// The node's iroh endpoint id, 64 hex digits.
    pub iroh: Option<String>,
    #[serde(default)]
    pub iroh_relays: Vec<String>,
    pub token: Option<String>,
    /// Token used for jobs of foreign clients (a foreign client there).
    pub foreign_token: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheSection {
    pub max_mb: Option<u64>,
    pub max_age_days: Option<u64>,
    /// Devices of the swarm besides the paired ones in `[[tokens]]`.
    #[serde(default)]
    pub swarm: Vec<String>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let cfg: Config = toml::from_str(&text).with_context(|| format!("{}", path.display()))?;
        cfg.check()?;
        Ok(cfg)
    }

    /// A configuration with defaults only (worker role needs `[worker]`).
    pub fn minimal(roles: Vec<Role>) -> Self {
        Config {
            name: None,
            device: None,
            data_dir: default_data_dir(),
            roles,
            local_without_token: true,
            listen: Listen::default(),
            tokens: Vec::new(),
            worker: None,
            router: RouterSection::default(),
            cache: CacheSection::default(),
            notify: NotifySection::default(),
        }
    }

    pub fn has(&self, r: Role) -> bool {
        self.roles.contains(&r)
    }

    /// The Connect URL the bridge runs against, if it is on: only a worker
    /// takes bridge uploads (a router's jobs would need forwarding).
    pub fn bridge_url(&self) -> Option<&str> {
        let url = self
            .notify
            .connect_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())?;
        (self.has(Role::Worker) && self.notify.bridge.unwrap_or(true)).then_some(url)
    }

    pub fn bridge_key_path(&self) -> PathBuf {
        self.data_dir.join("bridge.key")
    }

    pub fn check(&self) -> Result<()> {
        if self.roles.is_empty() {
            bail!("roles: at least one of worker, router, cache, collection");
        }
        if self.has(Role::Worker) && self.worker.is_none() {
            bail!("role worker needs a [worker] section with the model");
        }
        if self.has(Role::Router) && self.router.nodes.is_empty() {
            log::warn!("role router without [[router.nodes]]: only client fallbacks are tried");
        }
        if self.router.nodes.iter().any(|n| n.local) && !self.has(Role::Worker) {
            bail!("router node with local = true needs the worker role");
        }
        for t in &self.tokens {
            if t.token.is_none() == t.token_sha256.is_none() {
                bail!(
                    "token of client {:?}: give exactly one of token, token_sha256",
                    t.client
                );
            }
        }
        if let Relays::Word(w) = &self.listen.relays
            && w != "default"
            && w != "none"
        {
            bail!("listen.relays: \"default\", \"none\" or a list of URLs");
        }
        if let Some(h) = self.listen.http
            && !h.ip().is_loopback()
            && !self.listen.http_on_network
        {
            bail!(
                "listen.http {h} is not loopback: tokens and audio would cross that network unencrypted; \
                 use listen.https, or set listen.http_on_network = true behind a TLS proxy"
            );
        }
        if let (Some(h), Some(s)) = (self.listen.http, self.listen.https)
            && h.port() != 0
            && h.port() == s.port()
            && (h.ip() == s.ip() || h.ip().is_unspecified() || s.ip().is_unspecified())
        {
            bail!("listen.http {h} and listen.https {s} take the same port; give one another port");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_wait_preserves_existing_servers_and_rejects_typos() {
        use nurvoice_gpu::GpuWait;
        let parse = |extra: &str| toml::from_str::<WorkerSection>(&format!("model = \"test.bin\"\n{extra}"));
        assert_eq!(parse("gpu = true").unwrap().gpu_wait, GpuWait::Never);
        let idle = parse("gpu_wait = \"idle\"\ngpu_min_free_vram_mb = 512").unwrap();
        assert_eq!(idle.gpu_wait, GpuWait::Idle);
        assert_eq!(idle.gpu_min_free_vram_mb, 512);
        assert_eq!(parse("gpu_wait = \"never\"").unwrap().gpu_wait, GpuWait::Never);
        assert!(parse("gpu_wait = \"sometimes\"").is_err());
    }

    #[test]
    fn example_parses() {
        let text = include_str!("../../../deploy/server/server.example.toml");
        let cfg: Config = toml::from_str(text).unwrap();
        cfg.check().unwrap();
        assert!(cfg.has(Role::Worker) && cfg.has(Role::Router) && cfg.has(Role::Cache));
        assert!(!cfg.has(Role::Collection));
    }

    #[test]
    fn plain_http_on_the_network_needs_its_own_setting() {
        let with = |listen: &str| {
            let text = format!("roles = [\"cache\"]\n[listen]\n{listen}\n");
            toml::from_str::<Config>(&text).unwrap().check()
        };
        assert!(with("http = \"127.0.0.1:7472\"").is_ok());
        assert!(with("http = \"[::1]:7472\"").is_ok());
        assert!(with("http = \"0.0.0.0:7472\"").is_err(), "unencrypted on every address");
        assert!(with("http = \"192.0.2.5:7472\"").is_err());
        assert!(with("http = \"0.0.0.0:7472\"\nhttp_on_network = true").is_ok());
    }

    #[test]
    fn http_and_https_on_one_port_are_refused() {
        let with = |http: &str, https: &str| {
            let text = format!(
                "roles = [\"cache\"]\n[listen]\nhttp = \"{http}\"\nhttp_on_network = true\nhttps = \"{https}\"\n"
            );
            toml::from_str::<Config>(&text).unwrap().check()
        };
        assert!(with("127.0.0.1:7473", "0.0.0.0:7473").is_err());
        assert!(with("127.0.0.1:7473", "127.0.0.1:7473").is_err());
        assert!(with("[::]:7473", "192.0.2.1:7473").is_err());
        assert!(with("127.0.0.1:7472", "0.0.0.0:7473").is_ok());
        assert!(with("127.0.0.1:7473", "192.0.2.1:7473").is_ok());
        assert!(with("127.0.0.1:0", "0.0.0.0:0").is_ok());
    }

    #[test]
    fn typos_are_errors() {
        assert!(toml::from_str::<Config>("rolse = [\"router\"]").is_err());
        assert!(toml::from_str::<Config>("roles = [\"routr\"]").is_err());
    }
}
