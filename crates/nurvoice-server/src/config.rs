//! `server.toml`: profiles, listeners, clients and the settings of each role.
//! See `deploy/server/server.example.toml` for a commented example.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use nurvoice_node::ClientLimits;
use serde::Deserialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Transcribes (the proto role `compute`).
    #[serde(alias = "compute")]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Profile {
    Gateway,
    Gpu,
    Home,
    Cloud,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Storage {
    Cache,
    Collection,
}

/// Keep absent sections distinct from empty ones until the profile is resolved.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    profile: Option<Profile>,
    storage: Option<Storage>,
    roles: Option<Vec<Role>>,
    name: Option<String>,
    device: Option<String>,
    #[serde(default = "default_data_dir")]
    data_dir: PathBuf,
    local_without_token: Option<bool>,
    listen: Option<Listen>,
    #[serde(default)]
    tokens: Vec<TokenConfig>,
    testers: Option<TestersSection>,
    cloud: Option<CloudSection>,
    worker: Option<WorkerSection>,
    processor: Option<ProcessorSection>,
    router: Option<RouterSection>,
    cache: Option<CacheSection>,
    #[serde(default)]
    notify: NotifySection,
}

/// The effective configuration shared by the CLI and the server.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "ConfigFile")]
pub struct Config {
    pub profile: Option<Profile>,
    /// Shown name; default: the host name.
    pub name: Option<String>,
    /// Device id (UUID); default: created once and kept in `data_dir/device-id`.
    pub device: Option<String>,
    pub data_dir: PathBuf,
    pub roles: Vec<Role>,
    /// Allow the local socket owner without a token. Never enabled on the cloud profile.
    pub local_without_token: bool,
    pub listen: Listen,
    pub tokens: Vec<TokenConfig>,
    pub testers: TestersSection,
    pub cloud: Option<CloudSection>,
    pub worker: Option<WorkerSection>,
    /// Instead of `[worker]`, never next to it.
    pub processor: Option<ProcessorSection>,
    pub router: RouterSection,
    pub cache: CacheSection,
    pub notify: NotifySection,
}

impl TryFrom<ConfigFile> for Config {
    type Error = anyhow::Error;

    fn try_from(file: ConfigFile) -> Result<Self> {
        use Profile::*;
        use Role::*;

        let profile = file.profile;
        if profile.is_some() && file.roles.is_some() {
            bail!("choose profile or legacy roles, not both (including --roles)");
        }
        if file.storage.is_some() && profile != Some(Home) {
            bail!("storage is only for profile = \"home\"");
        }
        let roles = match profile {
            Some(Gateway) => vec![Router],
            Some(Gpu) if file.router.is_some() => vec![Worker, Router],
            Some(Gpu | Cloud) => vec![Worker],
            Some(Home) => vec![
                Worker,
                Router,
                match file.storage {
                    Some(Storage::Collection) => Collection,
                    Some(Storage::Cache) | None => Cache,
                },
            ],
            None => {
                if file.roles.is_some() {
                    log::warn!(
                        "roles is deprecated; use profile = \"gateway\", \"gpu\", \"home\" or \"cloud\" instead"
                    );
                }
                file.roles.unwrap_or_else(|| vec![Worker])
            }
        };
        let local_without_token = file.local_without_token.unwrap_or(profile != Some(Cloud));
        if let Some(profile) = profile {
            if profile == Cloud && local_without_token {
                bail!("profile cloud requires grants even on the Unix socket; remove local_without_token = true");
            }
            if file.cloud.is_some() != (profile == Cloud) {
                bail!("profile = \"cloud\" requires [cloud]; no other profile accepts it");
            }
            if profile == Cloud && file.processor.is_none() {
                bail!(
                    "profile cloud requires [processor]; keep legacy roles for a local [worker] with [cloud]"
                );
            }
            if profile == Cloud && !file.tokens.is_empty() {
                bail!(
                    "profile cloud accepts grants, not [[tokens]]; for token clients use profile gpu without [cloud]"
                );
            }
            if file.router.is_some() && !roles.contains(&Router) {
                bail!("profile cloud cannot forward jobs; remove [router]");
            }
            if !roles.contains(&Worker) && (file.worker.is_some() || file.processor.is_some()) {
                bail!(
                    "profile gateway cannot transcribe; remove [worker] or [processor], or use profile gpu"
                );
            }
            if file.cache.is_some() && !roles.contains(&Cache) {
                bail!(
                    "[cache] needs profile home with storage = \"cache\"; remove it for collection"
                );
            }
            if file.testers.is_some() && (profile != Gpu || roles.contains(&Router)) {
                bail!("[testers] needs profile gpu without [router] so guest limits apply");
            }
        }
        let mut listen = file.listen.unwrap_or_else(|| {
            let mut defaults = Listen::default();
            // Keep the legacy loopback address, but never default a profile
            // to plaintext. A gateway needs only the owner socket.
            match profile {
                Some(Gateway) => defaults.http = None,
                Some(_) => defaults.https = defaults.http.take(),
                None => {}
            }
            defaults
        });
        if profile == Some(Gateway) {
            listen.unix.get_or_insert(UnixSocket::Enabled(true));
        }
        let mut router = file.router.unwrap_or_default();
        // Profile routers that compute always have a local candidate, even
        // before the first join. Legacy lists keep their exact membership.
        if profile.is_some()
            && roles.contains(&Worker)
            && roles.contains(&Router)
            && !router.nodes.iter().any(|n| n.local)
        {
            router.nodes.push(NodeConfigEntry {
                name: file.name.clone().unwrap_or_else(|| "this server".into()),
                local: true,
                ..Default::default()
            });
        }
        Ok(Self {
            profile,
            roles,
            listen,
            router,
            name: file.name,
            device: file.device,
            data_dir: file.data_dir,
            local_without_token,
            tokens: file.tokens,
            testers: file.testers.unwrap_or_default(),
            cloud: file.cloud,
            worker: file.worker,
            processor: file.processor,
            cache: file.cache.unwrap_or_default(),
            notify: file.notify,
        })
    }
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
    /// Path, true for the default socket, or false to disable it even on a gateway.
    pub unix: Option<UnixSocket>,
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

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum UnixSocket {
    Path(PathBuf),
    Enabled(bool),
}

impl Listen {
    pub fn unix_path(&self) -> Option<&Path> {
        match &self.unix {
            Some(UnixSocket::Path(path)) => Some(path),
            Some(UnixSocket::Enabled(true)) => Some(Path::new("/run/nurvoice-server/server.sock")),
            Some(UnixSocket::Enabled(false)) | None => None,
        }
    }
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
    /// A client that is not own may register its push targets, so the app
    /// hears that a job ended (an app reviewer, a guest). Own clients
    /// always may.
    #[serde(default)]
    pub register_push: bool,
    /// The paired replica's device id; makes it a swarm member of the cache.
    pub device: Option<String>,
    /// May remove devices from the swarm.
    #[serde(default)]
    pub admin: bool,
    /// Limits of this client in the worker's queue; unset: none of its
    /// own. Jobs queued or running at once (and uploads in flight).
    pub max_active_jobs: Option<usize>,
    /// Largest upload.
    pub max_upload_mb: Option<usize>,
    /// Audio per day (UTC).
    pub max_audio_minutes_per_day: Option<u64>,
    /// Its finished jobs are forgotten this long after their end.
    pub keep_finished_secs: Option<u64>,
}

impl TokenConfig {
    pub fn limits(&self) -> ClientLimits {
        ClientLimits {
            max_active_jobs: self.max_active_jobs,
            max_upload_bytes: self.max_upload_mb.map(|m| m << 20),
            max_audio_secs_per_day: self.max_audio_minutes_per_day.map(|m| m * 60),
            audio_period: Default::default(),
            keep_finished: self.keep_finished_secs.map(Duration::from_secs),
            no_urgent: false,
        }
    }
}

/// `[testers]`: guests of this node. Each has a token of its own, added and
/// revoked with `nurvoice-server tester add|revoke <name>`; the table those
/// commands write (names and token hashes) is `file`. All testers share
/// the limits set here. A tester is a foreign client that may register
/// push targets: no sync, no recordings, its jobs in the lowest class,
/// tagged with its client id. A server takes testers only when the worker
/// role is its one role, see [`crate::app::takes_testers`].
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestersSection {
    /// Default: `testers.toml` in `data_dir`. The running server reads it
    /// again whenever it changed.
    pub file: Option<PathBuf>,
    /// Jobs queued or running at once (and uploads in flight) per tester.
    #[serde(default = "default_tester_jobs")]
    pub max_active_jobs: usize,
    #[serde(default = "default_tester_upload_mb")]
    pub max_upload_mb: usize,
    /// Audio per tester and day (UTC).
    #[serde(default = "default_tester_minutes")]
    pub max_audio_minutes_per_day: u64,
    /// A tester's finished job, with its text, is forgotten this long
    /// after its end.
    #[serde(default = "default_tester_keep")]
    pub keep_finished_secs: u64,
}

fn default_tester_jobs() -> usize {
    2
}
fn default_tester_upload_mb() -> usize {
    50
}
fn default_tester_minutes() -> u64 {
    60
}
fn default_tester_keep() -> u64 {
    900
}

impl Default for TestersSection {
    fn default() -> Self {
        TestersSection {
            file: None,
            max_active_jobs: default_tester_jobs(),
            max_upload_mb: default_tester_upload_mb(),
            max_audio_minutes_per_day: default_tester_minutes(),
            keep_finished_secs: default_tester_keep(),
        }
    }
}

impl TestersSection {
    pub fn limits(&self) -> ClientLimits {
        ClientLimits {
            max_active_jobs: Some(self.max_active_jobs),
            max_upload_bytes: Some(self.max_upload_mb << 20),
            max_audio_secs_per_day: Some(self.max_audio_minutes_per_day * 60),
            audio_period: Default::default(),
            keep_finished: Some(Duration::from_secs(self.keep_finished_secs)),
            // a tester's "urgent" does not get ahead of the other clients
            no_urgent: true,
        }
    }
}

/// `[cloud]`: this node takes grants signed by NurVoice Connect's gate
/// (`Authorization: Grant <token>`), see `nurvoice_node::cloud`. A grant
/// makes a foreign client like a tester, counted per bucket (Apple account).
/// Only for a server whose one role is worker ([`crate::app::takes_cloud`]).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloudSection {
    /// The gate's public keys (Ed25519, 64 hex), from
    /// `GET /connect/v1/grant/key`. Pinned here: a key the node did not
    /// get from its operator is not trusted.
    pub gate_keys: Vec<String>,
    /// Grants issued before this (Unix seconds) are void: the emergency
    /// cut-off. 0: none.
    #[serde(default)]
    pub not_before: i64,
    /// Buckets that get nothing: `anchor:` and at least 8 hex digits of the
    /// bucket, as the logs show it (`apple:1a2b3c4d`).
    #[serde(default)]
    pub blocked_buckets: Vec<String>,
    /// Audio per bucket and day (UTC) of the classes beta and review.
    #[serde(default = "default_tester_minutes")]
    pub beta_minutes_per_day: u64,
    #[serde(default = "default_review_minutes")]
    pub review_minutes_per_day: u64,
    /// The free sample (class trial): this many minutes once for a bucket,
    /// not per day. Counts into `free_minutes_per_day` as well.
    #[serde(default = "default_trial_minutes")]
    pub trial_minutes_total: u64,
    /// No longer read: the sample is not per day any more. Setting it is
    /// accepted (a file from before still starts) and logged.
    pub trial_minutes_per_day: Option<u64>,
    /// A subscription (class subscription): minutes per calendar month
    /// (UTC) and bucket. Never counts into `free_minutes_per_day`.
    #[serde(default = "default_subscription_minutes")]
    pub subscription_minutes_per_month: u64,
    /// What the processor bills at least per request, in seconds (Groq:
    /// 10); a shorter job counts as this long against an allowance.
    /// Unset: 10 with a `[processor]`, else 0.
    pub min_billed_secs: Option<u64>,
    /// Who this node is, matched against the `processor` of a grant (a
    /// grant for another processor is refused with 403). Unset: the name of
    /// `[processor]` (`groq`), else `media`.
    pub processor: Option<String>,
    /// Jobs queued or running at once per bucket.
    #[serde(default = "default_tester_jobs")]
    pub max_active_jobs: usize,
    /// All free classes together per day (UTC). Unset: no global budget.
    /// Beyond it jobs wait for the next day, they do not fail.
    pub free_minutes_per_day: Option<u64>,
    #[serde(default = "default_tester_upload_mb")]
    pub max_upload_mb: usize,
    #[serde(default = "default_tester_keep")]
    pub keep_finished_secs: u64,
}

fn default_review_minutes() -> u64 {
    10
}
fn default_trial_minutes() -> u64 {
    60
}
fn default_subscription_minutes() -> u64 {
    15 * 60
}

impl CloudSection {
    /// [`Self::to_config`] for the server this section belongs to: the
    /// processor name and the minimum billing default from `[processor]`.
    pub fn to_config_for(&self, processor: Option<&ProcessorSection>) -> Result<nurvoice_node::CloudConfig> {
        let mut c = self.to_config()?;
        c.processor = match (&self.processor, processor) {
            (Some(n), _) => n.clone(),
            (None, Some(p)) => p.name(),
            (None, None) => c.processor,
        };
        if c.processor.trim().is_empty() {
            bail!("[cloud] processor must not be empty");
        }
        c.external_processor = processor.is_some();
        c.min_billed_secs = self.min_billed_secs.unwrap_or(if processor.is_some() { 10 } else { 0 });
        Ok(c)
    }

    pub fn to_config(&self) -> Result<nurvoice_node::CloudConfig> {
        use nurvoice_node::cloud::{parse_blocked, parse_gate_key};
        if self.gate_keys.is_empty() {
            bail!("[cloud] gate_keys: at least one gate public key (64 hex digits)");
        }
        let keys = self
            .gate_keys
            .iter()
            .map(|k| parse_gate_key(k).with_context(|| format!("[cloud] gate_keys: {k:?} is no Ed25519 public key (64 hex digits)")))
            .collect::<Result<Vec<_>>>()?;
        let blocked = self
            .blocked_buckets
            .iter()
            .map(|b| parse_blocked(b).with_context(|| format!("[cloud] blocked_buckets: {b:?} is not anchor:bucket with at least 8 hex digits")))
            .collect::<Result<Vec<_>>>()?;
        for (what, v) in [
            ("beta_minutes_per_day", self.beta_minutes_per_day),
            ("review_minutes_per_day", self.review_minutes_per_day),
            ("trial_minutes_total", self.trial_minutes_total),
            ("subscription_minutes_per_month", self.subscription_minutes_per_month),
            ("max_active_jobs", self.max_active_jobs as u64),
            ("max_upload_mb", self.max_upload_mb as u64),
        ] {
            if v == 0 {
                bail!("[cloud] {what} must be at least 1");
            }
        }
        if self.keep_finished_secs < MIN_KEEP_FINISHED_SECS {
            bail!("[cloud] keep_finished_secs must be at least {MIN_KEEP_FINISHED_SECS}");
        }
        if self.trial_minutes_per_day.is_some() {
            log::warn!("[cloud] trial_minutes_per_day is not read any more: the free sample is trial_minutes_total, once");
        }
        let limit = |minutes: u64, period| nurvoice_node::ClassLimit {
            secs: minutes * 60,
            period,
            active_jobs: self.max_active_jobs,
        };
        use nurvoice_node::Period;
        Ok(nurvoice_node::CloudConfig {
            gate_keys: keys,
            not_before: self.not_before,
            blocked,
            beta: limit(self.beta_minutes_per_day, Period::Day),
            review: limit(self.review_minutes_per_day, Period::Day),
            trial: limit(self.trial_minutes_total, Period::Total),
            subscription: limit(self.subscription_minutes_per_month, Period::Month),
            processor: "media".into(),
            external_processor: false,
            min_billed_secs: 0,
            free_secs_per_day: self.free_minutes_per_day.map(|m| m * 60),
            quota_secret: [0; 32],
            max_upload_bytes: self.max_upload_mb << 20,
            keep_finished: Duration::from_secs(self.keep_finished_secs),
        })
    }
}

/// A job is fetched after it ended (long poll, bridge): a retention below
/// this would drop results before the app has them.
const MIN_KEEP_FINISHED_SECS: u64 = 60;

fn check_limits(who: &str, l: &ClientLimits) -> Result<()> {
    if l.max_active_jobs == Some(0) {
        bail!("{who}: max_active_jobs must be at least 1");
    }
    if l.max_upload_bytes == Some(0) {
        bail!("{who}: max_upload_mb must be at least 1");
    }
    if l.max_audio_secs_per_day == Some(0) {
        bail!("{who}: max_audio_minutes_per_day must be at least 1");
    }
    if l
        .keep_finished
        .is_some_and(|k| k.as_secs() < MIN_KEEP_FINISHED_SECS)
    {
        bail!("{who}: keep_finished_secs must be at least {MIN_KEEP_FINISHED_SECS}");
    }
    Ok(())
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
    /// Optional fallback for WebM and other formats the built-in decoder cannot read; `""` turns it off.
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

/// `[processor]`: the audio goes to a service behind an OpenAI-compatible
/// `{endpoint}/v1/audio/transcriptions` instead of a local model. The
/// operator names the service, its model and the file that holds the key;
/// the key itself never stands in this file.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessorSection {
    /// `"groq"` (default) or `"openai-compatible"`.
    #[serde(default)]
    pub provider: nurvoice_processor::Provider,
    #[serde(default = "default_processor_endpoint")]
    pub endpoint: String,
    #[serde(default = "default_processor_model")]
    pub model: String,
    /// A file with the API key (one line), read for every call. Needed for
    /// groq.
    pub api_key_file: Option<PathBuf>,
    #[serde(default = "default_processor_timeout")]
    pub timeout_secs: u64,
    /// The name grants carry for this processor; default: the provider.
    pub name: Option<String>,
    /// Language when the request names none; unset: the processor detects.
    pub language: Option<String>,
    /// Optional fallback for WebM and other formats the built-in decoder cannot read; `""` turns it off.
    #[serde(default = "default_ffmpeg")]
    pub ffmpeg: String,
    /// Calls to the processor at once.
    #[serde(default = "default_processor_concurrency")]
    pub concurrency: usize,
    #[serde(default = "default_max_queued")]
    pub max_queued: usize,
    #[serde(default = "default_max_upload_mb")]
    pub max_upload_mb: usize,
    /// Largest WAV (16 kHz mono 16 bit, about 1.9 MB a minute) sent to the
    /// processor; longer jobs are refused with 413 and not counted. Groq
    /// takes 25 MB (free) or 100 MB (dev tier) per request.
    #[serde(default = "default_max_request_mb")]
    pub max_request_mb: usize,
}

fn default_max_request_mb() -> usize {
    24
}
fn default_processor_endpoint() -> String {
    nurvoice_processor::DEFAULT_ENDPOINT.into()
}
fn default_processor_model() -> String {
    nurvoice_processor::DEFAULT_MODEL.into()
}
fn default_processor_timeout() -> u64 {
    nurvoice_processor::DEFAULT_TIMEOUT_SECS
}
fn default_processor_concurrency() -> usize {
    2
}

impl ProcessorSection {
    pub fn settings(&self) -> nurvoice_processor::Settings {
        nurvoice_processor::Settings {
            provider: self.provider,
            endpoint: self.endpoint.clone(),
            model: self.model.clone(),
            api_key_file: self.api_key_file.clone(),
            timeout_secs: self.timeout_secs,
        }
    }

    /// What a grant calls this processor.
    pub fn name(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.provider.as_str().to_string())
    }

    fn check(&self) -> Result<()> {
        self.settings().check().map_err(|e| anyhow::anyhow!("[processor] {e}"))?;
        if self.name().trim().is_empty() {
            bail!("[processor] name must not be empty");
        }
        if self.concurrency == 0 || self.max_queued == 0 || self.max_upload_mb == 0 || self.max_request_mb == 0 {
            bail!("[processor] concurrency, max_queued, max_upload_mb and max_request_mb must be at least 1");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouterSection {
    pub health_timeout_ms: Option<u64>,
    pub iroh_health_timeout_ms: Option<u64>,
    pub health_ttl_ms: Option<u64>,
    pub down_for_secs: Option<u64>,
    pub gpu_wait_max_secs: Option<u64>,
    pub max_queue: Option<u32>,
    pub max_upload_mb: Option<usize>,
    pub upload_timeout_secs: Option<u64>,
    pub answer_timeout_secs: Option<u64>,
    pub allow_fallback: Option<bool>,
    #[serde(default)]
    pub nodes: Vec<NodeConfigEntry>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeConfigEntry {
    pub name: String,
    /// The worker in this process (roles worker and router together).
    #[serde(default)]
    pub local: bool,
    /// A machine of the user's own: it also takes recordings that must not
    /// leave the user's machines. Neither a joined machine nor an id on the
    /// device list counts as one.
    #[serde(default)]
    pub own: bool,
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
        Self::load_with_roles(path, None)
    }

    pub fn load_with_roles(path: &Path, roles: Option<Vec<Role>>) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut file: ConfigFile =
            toml::from_str(&text).with_context(|| format!("{}", path.display()))?;
        if roles.is_some() {
            file.roles = roles;
        }
        let cfg = Self::try_from(file)?;
        cfg.check()?;
        Ok(cfg)
    }

    /// A configuration with defaults only (worker role needs `[worker]`).
    pub fn minimal(roles: Vec<Role>) -> Self {
        Config {
            profile: None,
            name: None,
            device: None,
            data_dir: default_data_dir(),
            roles,
            local_without_token: true,
            listen: Listen::default(),
            tokens: Vec::new(),
            testers: TestersSection::default(),
            cloud: None,
            worker: None,
            processor: None,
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

    /// The table of `nurvoice-server tester`.
    pub fn testers_file(&self) -> PathBuf {
        self.testers
            .file
            .clone()
            .unwrap_or_else(|| self.data_dir.join("testers.toml"))
    }

    pub(crate) fn limited_client(&self) -> Option<&TokenConfig> {
        self.tokens.iter().find(|t| !t.limits().is_unlimited())
    }

    pub(crate) fn check_roles(&self) -> Result<()> {
        if self.roles.is_empty() {
            bail!("roles: at least one of worker, router, cache, collection");
        }
        if self.has(Role::Collection) && self.has(Role::Cache) {
            bail!(
                "collection and cache are mutually exclusive; remove cache to keep the full archive"
            );
        }
        if self.has(Role::Router) {
            let fallback = self.router.allow_fallback.unwrap_or(false);
            let remote = self.router.nodes.iter().any(|n| !n.local);
            let has_joined = || -> Result<bool> {
                let nodes = crate::pairing::entries(&self.data_dir.join(crate::pairing::JOINED))
                    .context("reading joined.toml for router targets")?;
                Ok(!nodes.is_empty())
            };
            if let Some(t) = self.limited_client() {
                // Only Link::Local forwards the original Authorization header.
                // Do not allow a limited router to acquire a remote path later.
                if remote || fallback || self.router.nodes.is_empty() || has_joined()? {
                    bail!(
                        "client {:?}: client limits require a local-only router; use a local worker \
                         without remote nodes, joined PCs or allow_fallback, or enforce limits at every destination instead",
                        t.client
                    );
                }
            } else if self.router.nodes.is_empty()
                && !fallback
                && !(cfg!(unix) && self.local_without_token && self.listen.unix_path().is_some())
                && !has_joined()?
            {
                bail!(
                    "router has no [[router.nodes]], usable PC in joined.toml or allow_fallback; \
                     enable listen.unix and local_without_token for `nurvoicectl join`, or add a static node"
                );
            }
        }
        Ok(())
    }

    pub fn check(&self) -> Result<()> {
        self.check_roles()?;
        if self
            .listen
            .unix_path()
            .is_some_and(|p| p.as_os_str().is_empty())
        {
            bail!("listen.unix needs a socket path or false");
        }
        if self.listen.http.is_none()
            && self.listen.https.is_none()
            && !(cfg!(unix) && self.listen.unix_path().is_some())
            && !self.listen.iroh
        {
            bail!("no listener configured ([listen] http, https, unix or iroh)");
        }
        if self.notify.bridge == Some(true) && self.bridge_url().is_none() {
            bail!(
                "notify.bridge needs a worker and notify.connect_url; remove bridge on a gateway"
            );
        }
        if self.has(Role::Worker) && self.worker.is_none() && self.processor.is_none() {
            bail!("role worker needs a [worker] section with the model, or a [processor] section");
        }
        if self.worker.is_some() && self.processor.is_some() {
            bail!("[worker] and [processor] together: a server transcribes with a local model or through a processor, not both");
        }
        if let Some(p) = &self.processor {
            if !self.has(Role::Worker) {
                bail!("[processor] needs the worker role");
            }
            p.check()?;
        }
        if self.router.nodes.iter().any(|n| n.local) && !self.has(Role::Worker) {
            bail!("router node with local = true needs the worker role");
        }
        for url in &self.listen.public_urls {
            nurvoice_net::client::parse_node_uri(url).context("listen.public_urls")?;
        }
        for n in self.router.nodes.iter().filter(|n| !n.local) {
            crate::app::remote_target(n)?;
        }
        for t in &self.tokens {
            if t.token.is_none() == t.token_sha256.is_none() {
                bail!(
                    "token of client {:?}: give exactly one of token, token_sha256",
                    t.client
                );
            }
            check_limits(&format!("client {:?}", t.client), &t.limits())?;
        }
        check_limits("[testers]", &self.testers.limits())?;
        if let Some(c) = &self.cloud {
            c.to_config_for(self.processor.as_ref())?;
            if !crate::app::takes_cloud(self) {
                bail!(
                    "[cloud] needs the worker role as the server's one role: a router would hand \
                     cloud jobs to other nodes without their limits"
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
    fn static_routes_and_public_urls_reject_invalid_ports() {
        let mut cfg = Config::minimal(vec![Role::Router]);
        let mut node: NodeConfigEntry = toml::from_str("name = 'desk'").unwrap();
        node.device = Some("00000000-0000-4000-8000-000000000001".into());
        node.token = Some("test".into());
        node.urls.push("http://[::1]:7473".into());
        cfg.router.nodes.push(node);
        cfg.check().unwrap();
        cfg.router.nodes[0].urls.push("http://127.0.0.1:hello".into());
        assert!(cfg.check().is_err());
        cfg.router.nodes[0].urls.pop();
        cfg.listen.public_urls.push("https://pc.example:99999".into());
        assert!(cfg.check().is_err());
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
    fn client_limits_are_read_and_checked() {
        let with = |extra: &str| {
            let text = format!(
                "roles = [\"cache\"]\n[[tokens]]\nclient = \"guest\"\ntoken_sha256 = \"{}\"\n{extra}\n",
                "0".repeat(64)
            );
            let cfg: Config = toml::from_str(&text)?;
            cfg.check()?;
            anyhow::Ok(cfg)
        };
        let plain = with("").unwrap();
        assert!(plain.tokens[0].limits().is_unlimited());
        let l = with("max_active_jobs = 2\nmax_upload_mb = 30\nmax_audio_minutes_per_day = 45\nkeep_finished_secs = 600")
            .unwrap()
            .tokens[0]
            .limits();
        assert_eq!(l.max_active_jobs, Some(2));
        assert_eq!(l.max_upload_bytes, Some(30 << 20));
        assert_eq!(l.max_audio_secs_per_day, Some(45 * 60));
        assert_eq!(l.keep_finished, Some(Duration::from_secs(600)));
        assert!(with("max_active_jobs = 0").is_err());
        assert!(with("max_upload_mb = 0").is_err());
        assert!(with("keep_finished_secs = 5").is_err(), "gone before the app fetched it");
        assert!(with("max_jobs = 2").is_err(), "a typo is no limit");

        // testers are limited even when the section is left out
        let t = plain.testers.limits();
        assert_eq!(t.max_active_jobs, Some(2));
        assert_eq!(t.max_upload_bytes, Some(50 << 20));
        assert_eq!(t.max_audio_secs_per_day, Some(3600));
        assert_eq!(t.keep_finished, Some(Duration::from_secs(900)));
        assert!(t.no_urgent && !l.no_urgent);
        assert_eq!(plain.testers_file(), plain.data_dir.join("testers.toml"));
        let cfg = with("[testers]\nfile = \"/etc/nurvoice-server/guests.toml\"\nmax_audio_minutes_per_day = 20").unwrap();
        assert_eq!(cfg.testers.limits().max_audio_secs_per_day, Some(1200));
        assert_eq!(cfg.testers_file(), PathBuf::from("/etc/nurvoice-server/guests.toml"));
        assert!(with("[testers]\nkeep_finished_secs = 0").is_err());
    }

    #[test]
    fn the_cloud_section_is_off_by_default_and_checked() {
        let key = "09".repeat(32);
        let parse = |roles: &str, cloud: &str| {
            let text = format!(
                "roles = [{roles}]\n[worker]\nmodel = \"m.bin\"\n{cloud}\n\
                 [router]\n[[router.nodes]]\nname = \"n\"\nlocal = true\n"
            );
            toml::from_str::<Config>(&text).unwrap()
        };
        let plain = parse("\"worker\"", "");
        assert!(plain.cloud.is_none(), "no [cloud]: the entrance is off");
        plain.check().unwrap();

        let ok = parse(
            "\"worker\"",
            &format!("[cloud]\ngate_keys = [\"{key}\"]\nblocked_buckets = [\"apple:0123abcd\"]\nfree_minutes_per_day = 600"),
        );
        ok.check().unwrap();
        let c = ok.cloud.as_ref().unwrap().to_config().unwrap();
        assert_eq!((c.beta.secs, c.review.secs), (3600, 600));
        assert_eq!((c.trial.secs, c.trial.period), (3600, nurvoice_node::Period::Total));
        assert_eq!((c.subscription.secs, c.subscription.period), (900 * 60, nurvoice_node::Period::Month));
        assert_eq!((c.processor.as_str(), c.min_billed_secs), ("media", 0));
        assert_eq!((c.beta.active_jobs, c.free_secs_per_day), (2, Some(36_000)));
        assert_eq!(c.gate_keys.len(), 1);
        assert_eq!(c.blocked.len(), 1);

        let bad = |cloud: &str| parse("\"worker\"", cloud).check().is_err();
        assert!(bad("[cloud]\ngate_keys = []"), "a gate key is needed");
        assert!(bad("[cloud]\ngate_keys = [\"nothex\"]"));
        assert!(bad(&format!("[cloud]\ngate_keys = [\"{key}\"]\nblocked_buckets = [\"0123abcd\"]")));
        assert!(bad(&format!("[cloud]\ngate_keys = [\"{key}\"]\nbeta_minutes_per_day = 0")));
        assert!(bad(&format!("[cloud]\ngate_keys = [\"{key}\"]\nkeep_finished_secs = 5")));
        // not next to a router: its jobs would skip this server's limits
        assert!(parse("\"worker\", \"router\"", &format!("[cloud]\ngate_keys = [\"{key}\"]")).check().is_err());
        // a typo is no setting
        assert!(toml::from_str::<Config>(&format!("[cloud]\ngate_keys = [\"{key}\"]\nfree_minutes = 1")).is_err());
    }

    #[test]
    fn only_routing_profiles_add_a_local_candidate() {
        let parse = |settings: &str, router: &str| {
            let text = format!("{settings}\n[worker]\nmodel = 'm.bin'\n{router}");
            let cfg: Config = toml::from_str(&text).unwrap();
            cfg.check().unwrap();
            cfg
        };
        let gpu = parse("profile = 'gpu'", "");
        assert_eq!(gpu.roles, [Role::Worker]);
        assert!(gpu.router.nodes.is_empty());
        let gpu = parse("profile = 'gpu'", "[router]");
        assert_eq!(gpu.roles, [Role::Worker, Role::Router]);
        assert_eq!(gpu.router.nodes.len(), 1);
        assert!(gpu.router.nodes[0].local);
        let home = parse("profile = 'home'", "");
        assert!(home.has(Role::Cache) && !home.has(Role::Collection));
        let archive = parse(
            "profile = 'home'\nstorage = 'collection'",
            "[[router.nodes]]\nname = 'me'\nlocal = true",
        );
        assert!(archive.has(Role::Collection) && !archive.has(Role::Cache));
        assert_eq!(archive.router.nodes.len(), 1);
        assert_eq!(archive.router.nodes[0].name, "me");
    }

    #[test]
    fn profiles_reject_ineffective_or_unsafe_settings() {
        let cloud = include_str!("../../../deploy/server/server.cloud.example.toml");
        for (text, expected) in [
            ("profile = 'gpu'\nroles = ['worker']", "not both"),
            (
                "profile = 'gateway'\n[worker]\nmodel = 'm'",
                "cannot transcribe",
            ),
            (
                "profile = 'gateway'\n[processor]\napi_key_file = 'k'",
                "cannot transcribe",
            ),
            ("profile = 'gpu'\n[cloud]\ngate_keys = []", "[cloud]"),
            (
                "profile = 'cloud'\n[processor]\napi_key_file = 'k'",
                "[cloud]",
            ),
            ("profile = 'cloud'\n[cloud]\ngate_keys = []", "[processor]"),
            (&format!("{cloud}\n[router]"), "cannot forward"),
            (
                &format!("{cloud}\n[[tokens]]\nclient = 'x'\ntoken = 't'"),
                "grants",
            ),
            ("profile = 'gpu'\n[router]\n[testers]", "[testers]"),
            (
                "profile = 'home'\nstorage = 'collection'\n[cache]",
                "[cache]",
            ),
            ("roles = ['collection', 'cache']", "mutually exclusive"),
            (
                "roles = ['router']\n[[tokens]]\nclient = 'x'\ntoken = 't'\nmax_active_jobs = 1",
                "client limits",
            ),
            (
                "profile = 'home'\n[worker]\nmodel = 'm'\n[router]\nallow_fallback = true\n[[tokens]]\nclient = 'x'\ntoken = 't'\nkeep_finished_secs = 900",
                "client limits",
            ),
        ] {
            let err = toml::from_str::<Config>(text)
                .map_err(anyhow::Error::from)
                .and_then(|cfg| cfg.check())
                .unwrap_err();
            assert!(err.to_string().contains(expected), "{text}: {err}");
        }
    }

    #[test]
    fn router_without_owner_access_needs_an_actual_route() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::minimal(vec![Role::Router]);
        cfg.data_dir = dir.path().to_owned();
        let path = dir.path().join("joined.toml");
        assert!(cfg.check().unwrap_err().to_string().contains("joined.toml"));
        cfg.listen.unix = Some(UnixSocket::Path(dir.path().join("s")));
        cfg.local_without_token = false;
        std::fs::write(&path, "nodes = []").unwrap();
        assert!(cfg.check().is_err());
        let node = "[[nodes]]\nname = 'pc'\ndevice = '00000000-0000-4000-8000-000000000001'\n\
                    urls = ['https://192.0.2.1:7473']\ntoken = 'test'";
        std::fs::write(&path, node).unwrap();
        assert!(cfg.check().is_err(), "unpinned entries are not usable");
        std::fs::write(&path, format!("{node}\npin = '{}'", "33".repeat(32))).unwrap();
        cfg.check().unwrap();
    }

    #[test]
    fn typos_are_errors() {
        assert!(toml::from_str::<Config>("rolse = [\"router\"]").is_err());
        assert!(toml::from_str::<Config>("roles = [\"routr\"]").is_err());
    }
}
