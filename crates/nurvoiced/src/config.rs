use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use nurvoice_base::ai::{AiConfig, PromptContext};
use nurvoice_base::chord::PRESET_STANDARD;
use nurvoice_base::sound::Volume;

use crate::asr::AsrParams;
use crate::replace::Rule;

/// Catalog id of the speaker separation model (`speaker_model`'s default folder).
pub const SPEAKER_MODEL_ID: &str = "sortformer-v2";

/// Whether the speaker model is there: the ONNX file itself, or a folder
/// holding one (a download writes `.part` files until it is complete).
pub fn speaker_model_ready(path: &std::path::Path) -> bool {
    if path.is_file() {
        return true;
    }
    std::fs::read_dir(path).is_ok_and(|d| d.flatten().any(|e| e.path().extension().is_some_and(|x| x == "onnx")))
}

/// config.toml (nurvoice_base::paths); every field has a default, a missing file is fine.
/// An unknown field is an error, not something to skip: a typo must not
/// leave a setting silently unset (`Config::parse`, `Config::load_or_default`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub model: PathBuf,
    /// Engine for `model` ("whisper", "parakeet", "canary", "cohere"); unset:
    /// the transcription child takes it from the model catalog or the files.
    pub engine: Option<String>,
    /// Silero VAD model; transcription without VAD if the file is missing.
    pub vad_model: PathBuf,
    /// Speaker separation for the other side of a gespräch (Sortformer, the
    /// catalog's `sortformer-v2`): a folder with the ONNX file, or the file.
    /// While it is missing, the other side keeps one label.
    pub speaker_model: PathBuf,
    pub use_gpu: bool,
    /// Whisper through Vulkan. The settings turn it on only after the
    /// self-test (Request::AccelTest) passed; with the NVIDIA driver present
    /// the CUDA build still goes first when it is installed.
    pub vulkan: bool,
    /// The ONNX models (Parakeet, Canary, Cohere) on the graphics card. Off:
    /// they run on the processor, which is faster on most machines and needs
    /// no cuDNN. The settings turn it on only after the self-test
    /// (Request::AccelTest with an ONNX model) heard the sentence right and
    /// the card was faster than the processor.
    pub onnx_gpu: bool,
    /// Recognition language ("de", "en" ...) or "auto" to let the model
    /// detect it; unset: the system language. A language the model cannot
    /// transcribe falls back to detection.
    pub language: Option<String>,
    /// Language of the interface: the app and the daemon's notifications
    /// ("de", "en" …), "system" or unset for the system language
    /// (`nurvoice_base::i18n::resolve`). The AI writes titles and summaries in it.
    pub ui_language: Option<String>,
    pub beam_size: u32,
    /// Threads for Whisper; 0 (the default): one per physical core, at most
    /// 8, when it runs on the processor, 4 next to a GPU.
    pub threads: u32,
    /// Unload Whisper after this many seconds without a job (frees VRAM).
    pub unload_after_secs: u64,
    /// Skip the GPU check entirely with "never".
    pub gpu_wait: nurvoice_gpu::GpuWait,
    /// Queued recordings wait until GPU utilisation stayed below this percentage...
    pub gpu_idle_threshold_pct: u32,
    /// ...for this many minutes.
    pub gpu_idle_minutes: f64,
    /// Whisper turbo q8_0 peaks at about 1.3 GiB; the rest is headroom for the desktop.
    pub gpu_min_free_vram_mb: u64,
    /// How often utilisation is sampled while something is queued.
    pub gpu_poll_secs: u64,
    /// Memos up to this length are transcribed right away instead of waiting for an idle GPU.
    #[serde(alias = "note_now_max_secs")]
    pub memo_now_max_secs: u64,
    /// Snippets shorter than this are dropped (accidental taps).
    #[serde(alias = "min_short_ms")]
    pub min_snippet_ms: u64,
    pub notify: bool,
    /// Short feedback sounds: recording starts and stops, the schnipsel is
    /// in, errors; the app plays its own on switches and buttons.
    pub sounds: bool,
    /// "low" (default), "medium" or "high".
    pub sound_volume: Volume,
    /// Recording indicator at the bottom of the screen (overlay.rs).
    pub overlay: bool,
    /// NurVoice symbol in the notification area (Windows) or system tray
    /// (Linux StatusNotifierItem) while the service runs. Read when the
    /// service starts.
    pub tray: bool,
    /// Removed: the session-bus interface (`dbus = true`) is gone, scripts
    /// use `nurvoicectl`. An old config that still carries the key is read,
    /// not acted on (`Config::deprecated_keys`).
    #[serde(skip_serializing)]
    pub dbus: Option<toml::Value>,
    /// "weniger bewegung", the app's switch: the pill's LEDs stand still too.
    /// Read when the service starts.
    pub reduce_motion: bool,
    /// PipeWire node name of the microphone; default source if unset.
    pub mic: Option<String>,
    /// Fixed microphone gain in dB, applied before storing and transcribing.
    pub mic_gain_db: f32,
    /// RNNoise noise suppression on the microphone (dsp.rs).
    pub mic_denoise: bool,
    /// Push-to-talk chord for a schnipsel, held while speaking. Default: the
    /// standard family (nurvoice_base::chord::PRESET_STANDARD), "ctrl+super+space".
    /// A chord is ctrl, alt, shift or super plus one key; without a modifier only
    /// "f13".."f24", "pause", "scrolllock" and "compose" (the menu key) work.
    /// CapsLock is never a hotkey.
    pub hotkey_snippet: String,
    /// Memo: a chord tapped to start and again to stop; "double" (the default)
    /// for a double tap of hotkey_snippet, the next press then stops it; "" for none.
    pub hotkey_memo: String,
    /// Gespräch (microphone plus desktop sound): a chord tapped to start and
    /// again to stop, by default "ctrl+alt+super+space"; "" for none.
    pub hotkey_meeting: String,
    /// PipeWire sink whose sound a gespräch records; the default output if unset.
    pub meeting_sink: Option<String>,
    /// The user's name in gespräch transcripts (the microphone track). Unset:
    /// a default in the system language ("Ich", "Me"); the app shows it
    /// translated (`nurvoice_base::meeting::ME_KEY`).
    pub my_name: Option<String>,
    /// Run the microphone of a gespräch through the system's echo
    /// cancellation where there is one, so the other side coming out of a
    /// loudspeaker is not transcribed twice.
    pub meeting_echo_cancel: bool,
    /// After a schnipsel lands in the clipboard, also paste it into the focused window.
    pub snippet_paste: bool,
    /// A memo transcribed while someone waits for it (memo_now_max_secs)
    /// also lands in the clipboard; it is not pasted.
    pub memo_clipboard: bool,
    /// Keys sent for pasting: "ctrl+v", "ctrl+shift+v" (terminals) or "shift+insert".
    pub paste_keys: String,
    /// Keyboards to grab, by name substring (see `nurvoiced --list-keyboards`).
    /// Empty: every full keyboard that is not part of a mouse. A key remapper
    /// that grabs the physical keyboard itself (keyd, kmonad ...) leaves only
    /// its virtual keyboard to read; name that one, e.g. "keyd virtual keyboard".
    pub keyboards: Vec<String>,
    /// Keep the keyboards while the screen is locked or another user's
    /// session is in front (Linux). Off by default: the service lets go of
    /// them then, so it neither reads what is typed at a locked screen or in
    /// someone else's session nor starts a recording from there. Read when
    /// the service starts.
    pub keyboards_when_locked: bool,
    pub replacements: Vec<Rule>,
    /// AI titles and summaries, section `[ai]` (nurvoice_base::ai). Off unless
    /// `enabled = true` and a provider is set: without it the daemon contacts
    /// no provider and starts no program.
    pub ai: AiConfig,
    /// Note folder, readable as an Obsidian vault: one Markdown file per memo
    /// and gespräch with its audio (nurvoiced::vault). Unset: on for an archive
    /// created since the folder exists, off for an older one.
    pub vault: Option<bool>,
    /// Days a schnipsel keeps its audio; the text stays. 0: for good. Unset:
    /// 30 for an archive created since the rule exists, for good for an
    /// older one (`Archive::snippet_audio_days_default`). Memos and
    /// gespräche keep their audio regardless.
    pub snippet_audio_days: Option<u32>,
    /// Where the note folder lies; unset: `NurVoice` in the home folder.
    /// A leading `~` is the home folder.
    pub vault_dir: Option<PathBuf>,
    /// Copies the audio into the note folder and embeds it in the notes;
    /// false keeps the folder to text. Applies to notes written from then on.
    pub vault_audio: bool,
    /// The node API for the phone and other devices, section `[node]`
    /// (crate::node). Off unless `enabled = true`.
    pub node: NodeSettings,
    /// Keys only the app reads and writes (`nurvoice_base::config_keys::APP`).
    /// The strict reader has to accept them; the daemon does nothing with
    /// them and never writes them back.
    #[serde(skip_serializing)]
    pub setup_done: Option<toml::Value>,
    #[serde(skip_serializing)]
    pub update_check: Option<toml::Value>,
    #[serde(skip_serializing)]
    pub update_auto: Option<toml::Value>,
    #[serde(skip_serializing)]
    pub update_channel: Option<toml::Value>,
    #[serde(skip_serializing)]
    pub update_url: Option<toml::Value>,
    #[serde(skip_serializing)]
    pub meeting_consent_seen: Option<toml::Value>,
    #[serde(skip_serializing)]
    pub gesture_demo_seen: Option<toml::Value>,
    #[serde(skip_serializing)]
    pub vulkan_auto_tested: Option<toml::Value>,
    /// Set by the daemon, never read from the file: neither the file nor a
    /// last good copy could be taken, so these are the defaults, not what the
    /// user chose. Nothing that deletes or moves data may act on them
    /// (the retention rule, the note folder); see `Config::load_or_default`.
    #[serde(skip)]
    pub safe_mode: bool,
}

/// `[node]`: the same API as the headless server (protocol v1) with the
/// roles collection and compute. Off by default; while it is off the daemon
/// opens no port and binds no iroh endpoint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct NodeSettings {
    pub enabled: bool,
    /// Name shown in the app and in Bonjour; unset: the host name.
    pub name: Option<String>,
    /// Plain HTTP for this machine only (loopback), e.g. "127.0.0.1:7472".
    /// Every request needs a token there: any process, a web page in a
    /// browser (DNS rebinding) or a reverse proxy on this machine reaches
    /// loopback too. Empty (the default): none; this machine's own tools use
    /// the local socket.
    pub bind: Vec<String>,
    /// A request without a token counts as the local user where it cannot
    /// come from anyone else: from inside the daemon, or over a Unix
    /// socket. Never on `bind` (TCP), whatever this says.
    pub local_without_token: bool,
    /// HTTPS for the network with the node's self-signed certificate,
    /// which paired devices pin; every request needs a token. Empty: none.
    pub tls_bind: Vec<String>,
    /// Addresses a paired device tries in this order after the home
    /// network, e.g. a NetBird or Tailscale name ("https://pc.example:7473").
    pub urls: Vec<String>,
    /// Announce the HTTPS port in the home network (Bonjour `_nurvoice._tcp`).
    pub bonjour: bool,
    /// Announce only on these interfaces ("wlan0", "en*"). Empty: on every
    /// interface that looks like a home network, not on loopback,
    /// container and VM bridges, veth pairs or VPN tunnels.
    pub bonjour_interfaces: Vec<String>,
    /// Interfaces never to announce on, beside the built-in container, VM
    /// and VPN names (same patterns as `bonjour_interfaces`).
    pub bonjour_ignore: Vec<String>,
    /// Reachable by key over iroh (QUIC, through a relay when nothing else works).
    pub iroh: bool,
    /// Relays for iroh, in order; empty: iroh's public relays. "none": no
    /// relay, direct connections only.
    pub relays: Vec<String>,
    /// With own `relays`: iroh's public relays as a fallback when none of
    /// them connects (and named in pairing tickets). Off: only `relays`.
    pub relay_fallback: bool,
    /// iroh only through the relays: no UDP socket of its own, so the
    /// node's addresses are not handed out over iroh and every iroh peer
    /// goes through a relay (the home network and `urls` work as before).
    pub iroh_relay_only: bool,
    /// Other nodes this archive syncs with as a client (another PC, a
    /// server); each needs the token it was paired with.
    pub peers: Vec<PeerSettings>,
    /// Seconds after a local change before the peers hear of it (changes
    /// in a row go together). Nothing runs while nothing changes.
    pub sync_delay_secs: u64,
    /// Seconds after a failed peer sync before its one retry; after that
    /// nothing until the next change.
    pub peer_retry_secs: u64,
    /// Who hears that a job ended (beside the paired apps' own push
    /// targets, which they register themselves).
    pub notify: NotifySettings,
    /// The NurVoice Connect bridge at `notify.connect_url`: new pairing
    /// tickets carry the node's bridge key (kept in `<archive>/node/bridge.key`)
    /// and the node long-polls its mailbox there for uploads the phone
    /// could not send directly. Unset: on whenever `connect_url` is set.
    pub bridge: Option<bool>,
    /// What this PC is in the user's group of devices: `full` (the default,
    /// archive and sync) or `compute_only`: it computes jobs for others and
    /// takes neither archive nor sync, in both directions. Its tickets
    /// carry only the compute role, and clients pair as foreign ones.
    pub role: Option<nurvoice_proto::devices::DeviceRole>,
    /// What this PC gives to the user's other devices: `blacklist` (the
    /// default) offers every recording but those marked local, `whitelist`
    /// only those marked shared. Each recording can be marked at any time
    /// (`nurvoicectl share`); the mode decides for new ones.
    pub share: Option<ShareMode>,
    /// Own jobs (recordings, dictations) go to the fastest of this PC and
    /// its peers, by their measured speed. Unset: on whenever peers exist;
    /// `false` keeps every job here.
    pub place: Option<bool>,
    /// Whether a hotkey dictation may go to a faster peer too (when `place`
    /// is on and the share mode lets the audio leave). Unset: on. The text
    /// still lands in the window of this PC. A peer takes it only when it is
    /// clearly faster, and only for as long as this PC would take itself.
    pub place_dictation: Option<bool>,
    /// Removed: waking a PC by Wake-on-LAN (`[[node.wake_on_lan]]`). An old
    /// config that still has it is read, not acted on and not written back.
    #[serde(skip_serializing)]
    pub wake_on_lan: Option<toml::Value>,
}

/// See [`NodeSettings::share`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareMode {
    #[default]
    Blacklist,
    Whitelist,
}

/// Socket addresses of a `[node]` list.
pub(crate) fn parse_addrs(list: &[String]) -> Result<Vec<std::net::SocketAddr>> {
    list.iter().map(|a| a.trim().parse::<std::net::SocketAddr>().with_context(|| format!("node address {a:?}"))).collect()
}

impl NodeSettings {
    /// What can be known about `[node]` without starting it: the addresses
    /// parse and the plain-HTTP ones are loopback. Only a node that is on is
    /// held to it. The same check stops the node at its start.
    pub(crate) fn check_addrs(&self) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        for a in parse_addrs(&self.bind)? {
            anyhow::ensure!(a.ip().is_loopback(), "node: plain HTTP only on loopback, not {a}");
        }
        parse_addrs(&self.tls_bind)?;
        Ok(())
    }

    /// The NurVoice Connect server of `notify.connect_url`, if one is set.
    pub fn connect_url(&self) -> Option<&str> {
        self.notify.connect_url.as_deref().map(str::trim).filter(|u| !u.is_empty())
    }

    /// The Connect URL the bridge runs against, if it is on.
    pub fn bridge_url(&self) -> Option<&str> {
        let url = self.connect_url()?;
        self.bridge.unwrap_or(true).then_some(url)
    }
}

/// `[node.notify]`: notification stage 1. No transcript text goes out.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct NotifySettings {
    /// URLs that get every finished job as JSON (`POST`).
    pub webhooks: Vec<HookSettings>,
    /// ntfy topic URLs ("https://ntfy.sh/<topic>" or a self-hosted one).
    pub ntfy: Vec<HookSettings>,
    /// The NurVoice Connect gateway for apps that registered a handle
    /// without naming one.
    pub connect_url: Option<String>,
}

/// A webhook or ntfy topic; `token` goes as `Authorization: Bearer`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct HookSettings {
    pub url: String,
    pub token: Option<String>,
}

impl Default for NodeSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            name: None,
            // no loopback listener unless the config asks for one
            bind: Vec::new(),
            local_without_token: true,
            tls_bind: vec![format!("0.0.0.0:{}", nurvoice_proto::endpoints::DEFAULT_PORT)],
            urls: Vec::new(),
            bonjour: true,
            bonjour_interfaces: Vec::new(),
            bonjour_ignore: Vec::new(),
            iroh: false,
            relays: Vec::new(),
            relay_fallback: true,
            iroh_relay_only: false,
            peers: Vec::new(),
            sync_delay_secs: 3,
            peer_retry_secs: 300,
            notify: NotifySettings::default(),
            bridge: None,
            role: None,
            share: None,
            place: None,
            place_dictation: None,
            wake_on_lan: None,
        }
    }
}

/// A node to sync with; the token is the one its pairing gave this device.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct PeerSettings {
    /// "https://host:port" (needs `fingerprint`) or "http://127.0.0.1:port".
    /// Empty when the peer is reached over iroh.
    pub url: String,
    /// The peer's iroh endpoint id (from its pairing ticket), instead of
    /// `url`; needs `iroh` on for this node.
    pub iroh: Option<String>,
    /// Relays the peer is found on; empty: this node's `relays`.
    pub relays: Vec<String>,
    /// SHA-256 of its certificate, 64 hex digits.
    pub fingerprint: Option<String>,
    pub token: String,
    /// The device id of the peer on the device list. Its list answers are
    /// taken only from this device, and only while the list has it live
    /// with the full role; a peer without it (reached over iroh) is known
    /// by its endpoint id instead. Set for peers made by an introduction.
    pub device: Option<nurvoice_proto::sync::DeviceId>,
}

impl Default for Config {
    fn default() -> Self {
        let models = nurvoice_base::paths::models_dir();
        let gpu = nurvoice_gpu::Policy::default();
        Self {
            model: nurvoice_base::paths::default_model(),
            engine: None,
            vad_model: models.join("ggml-silero-v5.1.2.bin"),
            speaker_model: models.join(SPEAKER_MODEL_ID),
            use_gpu: true,
            vulkan: false,
            onnx_gpu: false,
            language: None,
            ui_language: None,
            beam_size: 5,
            threads: 0,
            unload_after_secs: 120,
            gpu_wait: Default::default(),
            gpu_idle_threshold_pct: gpu.threshold,
            gpu_idle_minutes: gpu.window.as_secs_f64() / 60.0,
            gpu_min_free_vram_mb: gpu.min_free_mb,
            gpu_poll_secs: gpu.poll.as_secs(),
            memo_now_max_secs: 180,
            min_snippet_ms: 300,
            notify: true,
            sounds: true,
            sound_volume: Volume::Low,
            overlay: true,
            tray: true,
            dbus: None,
            reduce_motion: false,
            mic: None,
            mic_gain_db: 0.0,
            mic_denoise: false,
            hotkey_snippet: PRESET_STANDARD.snippet.into(),
            hotkey_memo: PRESET_STANDARD.memo.into(),
            hotkey_meeting: PRESET_STANDARD.meeting.into(),
            meeting_sink: None,
            my_name: None,
            meeting_echo_cancel: true,
            snippet_paste: true,
            memo_clipboard: true,
            paste_keys: "ctrl+v".into(),
            keyboards: Vec::new(),
            keyboards_when_locked: false,
            replacements: Vec::new(),
            ai: AiConfig::default(),
            vault: None,
            snippet_audio_days: None,
            vault_dir: None,
            vault_audio: true,
            node: NodeSettings::default(),
            setup_done: None,
            update_check: None,
            update_auto: None,
            update_channel: None,
            update_url: None,
            meeting_consent_seen: None,
            gesture_demo_seen: None,
            vulkan_auto_tested: None,
            safe_mode: false,
        }
    }
}

/// What the daemon found in config.toml when it started.
pub struct Loaded {
    pub config: Config,
    /// Why the file was not taken as it is.
    pub error: Option<String>,
    /// What runs when it was not.
    pub fallback: Fallback,
}

/// What a start runs on when config.toml cannot be taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fallback {
    /// Nothing: the file is what runs (or there is none).
    None,
    /// The last copy of the file that was good.
    LastGood,
    /// The defaults, in `Config::safe_mode`.
    Defaults,
}

/// Where the last good copy of the config at `path` lives: next to it.
pub fn last_good_path(path: &std::path::Path) -> PathBuf {
    path.with_extension("last-good.toml")
}

/// Keeps `text`, which parsed, as the last good copy: written next to it and
/// renamed, readable by the user only (it can hold peer tokens). A failure
/// costs only the safety net.
fn remember_good(path: &std::path::Path, text: &str) {
    let good = last_good_path(path);
    if std::fs::read_to_string(&good).is_ok_and(|old| old == text) {
        return;
    }
    let write = || -> std::io::Result<()> {
        use std::io::Write;
        let tmp = good.with_extension("toml.tmp");
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, &good)
    };
    if let Err(e) = write() {
        log::warn!("last good copy {}: {e}", good.display());
    }
}

impl Config {
    pub fn path() -> PathBuf {
        nurvoice_base::paths::config_file()
    }

    pub fn load() -> Result<Self> {
        Self::read(&Self::path())
    }

    /// The file at `path`, read strictly; a missing file is the defaults.
    pub fn read(path: &std::path::Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(s) => Self::parse(&s).map_err(|e| anyhow::anyhow!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    }

    /// `text` as a config: every key must be known, every value of its type,
    /// and what is checked later at start (hotkeys, replacement rules) must
    /// hold, so a file that parses here is one the daemon can run on. The
    /// error names the line and is kept short.
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let cfg: Self = toml::from_str(text).map_err(|e| describe(text, &e))?;
        if let Err(e) = cfg.bindings_raw() {
            return Err(with_line(text, &["hotkey_snippet", "hotkey_memo", "hotkey_meeting"], &cfg.hotkey_values(), &format!("{e:#}")));
        }
        crate::replace::Replacer::new(&cfg.replacements).map_err(|e| format!("replacements: {e}"))?;
        if let Err(e) = cfg.node.check_addrs() {
            return Err(with_line(text, &["bind", "tls_bind"], &[&cfg.node.bind.join(","), &cfg.node.tls_bind.join(",")], &format!("{e:#}")));
        }
        Ok(cfg)
    }

    fn hotkey_values(&self) -> [&str; 3] {
        [&self.hotkey_snippet, &self.hotkey_memo, &self.hotkey_meeting]
    }

    /// The config at start. A file that parses is used, and kept next to it
    /// as the last good copy. A file that cannot be taken (a typo, a value of
    /// the wrong type, unreadable) is not the user's wish gone: the last good
    /// copy runs instead, and the reason goes to the status. Without a copy
    /// the defaults run in `safe_mode`, which keeps anything destructive from
    /// acting on settings the user never made. A missing file is a fresh
    /// install: the defaults, nothing wrong.
    pub fn load_or_default() -> Loaded {
        Self::load_or_default_at(&Self::path())
    }

    pub(crate) fn load_or_default_at(path: &std::path::Path) -> Loaded {
        let refused = |error: String| {
            let good = last_good_path(path);
            match std::fs::read_to_string(&good).map_err(|e| e.to_string()).and_then(|t| Self::parse(&t)) {
                Ok(config) => {
                    log::error!("{error}; running on the last good copy {}", good.display());
                    Loaded { config, error: Some(error), fallback: Fallback::LastGood }
                }
                Err(why) => {
                    log::error!("{error}; no good copy to fall back on ({why}), running on the defaults without deleting anything until it is fixed");
                    Loaded { config: Self { safe_mode: true, ..Self::default() }, error: Some(error), fallback: Fallback::Defaults }
                }
            }
        };
        match std::fs::read_to_string(path) {
            Ok(text) => match Self::parse(&text) {
                Ok(config) => {
                    remember_good(path, &text);
                    Loaded { config, error: None, fallback: Fallback::None }
                }
                Err(e) => refused(format!("{}: {e}", path.display())),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Loaded { config: Self::default(), error: None, fallback: Fallback::None },
            Err(e) => refused(format!("read {}: {e}", path.display())),
        }
    }

    /// Days a schnipsel keeps its audio under this config (0: for good); the
    /// archive's own rule when the config sets none. None when nothing may be
    /// deleted on it: the config is the defaults of a file that could not be
    /// read (`safe_mode`), not the user's rule.
    pub fn snippet_audio_days_in(&self, archive: &crate::archive::Archive) -> Result<Option<u32>> {
        if self.safe_mode {
            return Ok(None);
        }
        match self.snippet_audio_days {
            Some(d) => Ok(Some(d)),
            None => archive.snippet_audio_days_default().map(Some),
        }
    }

    /// Keys of a removed setting that this config still carries; the daemon
    /// ignores them and says so in its log.
    pub fn deprecated_keys(&self) -> Vec<&'static str> {
        [("dbus", self.dbus.is_some()), ("node.wake_on_lan", self.node.wake_on_lan.is_some())]
            .into_iter()
            .filter_map(|(k, set)| set.then_some(k))
            .collect()
    }

    /// The interface language as a code ("de", "fr" …).
    pub fn ui_language_code(&self) -> String {
        nurvoice_base::i18n::resolve(
            self.ui_language.as_deref(),
            self.language.as_deref(),
            nurvoice_platform::locale::system_language().as_deref(),
        )
    }

    /// What the AI prompts' `{language}` and `{glossary}` stand for: the
    /// interface language and the targets of the replacement table.
    pub fn prompt_context(&self) -> PromptContext {
        PromptContext::new(Some(&self.ui_language_code()), self.replacements.iter().map(|r| r.to.clone()))
    }

    pub fn asr_params(&self) -> AsrParams {
        self.asr_params_with(nurvoice_platform::locale::system_language().as_deref())
    }

    /// `asr_params` for a given system language; whether the model can do it
    /// is checked per job (`ChildSpec::fit_language`).
    fn asr_params_with(&self, system: Option<&str>) -> AsrParams {
        AsrParams {
            language: nurvoice_base::lang::effective(self.language.as_deref(), system, None),
            beam_size: self.beam_size,
            initial_prompt: None,
            vad_model: self.vad_model.exists().then(|| self.vad_model.to_string_lossy().into_owned()),
            threads: self.threads,
        }
    }

    /// The child that separates the speakers of a gespräch, when its model
    /// is there: always the processor build, so no GPU library is loaded.
    pub fn speaker_child(&self) -> Option<crate::asr_process::ChildSpec> {
        speaker_model_ready(&self.speaker_model).then(|| crate::asr_process::ChildSpec {
            model: self.speaker_model.clone(),
            engine: Some(nurvoice_models::Engine::Sortformer.name().into()),
            use_gpu: false,
            accel: crate::asr_process::Accel::Auto,
            onnx_gpu: false,
        })
    }

    pub fn gpu_policy(&self) -> nurvoice_gpu::Policy {
        use std::time::Duration;
        nurvoice_gpu::Policy {
            threshold: self.gpu_idle_threshold_pct,
            min_free_mb: self.gpu_min_free_vram_mb,
            window: Duration::try_from_secs_f64(self.gpu_idle_minutes.max(0.0) * 60.0).unwrap_or_default(),
            poll: Duration::from_secs(self.gpu_poll_secs.clamp(1, 30)),
        }
    }

    pub fn asr_child(&self) -> crate::asr_process::ChildSpec {
        use crate::asr_process::Accel;
        crate::asr_process::ChildSpec {
            model: self.model.clone(),
            engine: self.engine.clone(),
            use_gpu: self.use_gpu,
            accel: if self.vulkan { Accel::Vulkan } else { Accel::Auto },
            onnx_gpu: self.onnx_gpu,
        }
    }

    pub fn bindings(&self) -> Result<nurvoice_base::chord::Bindings> {
        self.bindings_raw().with_context(|| format!("hotkeys in {}", Self::path().display()))
    }

    fn bindings_raw(&self) -> Result<nurvoice_base::chord::Bindings> {
        nurvoice_base::chord::Bindings::parse(&self.hotkey_snippet, &self.hotkey_memo, &self.hotkey_meeting)
    }

    pub fn desktop_source(&self) -> nurvoice_base::audio::Source {
        nurvoice_base::audio::Source::Desktop { sink: self.meeting_sink.clone() }
    }

    pub fn mic_source(&self) -> nurvoice_base::audio::Source {
        nurvoice_base::audio::Source::Mic { target: self.mic.clone() }
    }

    /// The microphone of a gespräch: as configured, plus echo cancellation.
    pub fn meeting_mic_processing(&self) -> nurvoice_base::dsp::Processing {
        nurvoice_base::dsp::Processing { echo_cancel: self.meeting_echo_cancel, ..self.mic_processing() }
    }

    /// The `my_name` setting, None when unset or blank.
    pub fn my_name(&self) -> Option<String> {
        self.my_name.as_deref().map(str::trim).filter(|n| !n.is_empty()).map(str::to_string)
    }

    pub fn mic_processing(&self) -> nurvoice_base::dsp::Processing {
        nurvoice_base::dsp::Processing {
            gain_db: self.mic_gain_db.clamp(-12.0, 30.0),
            denoise: self.mic_denoise,
            echo_cancel: false,
        }
    }

    /// The note folder in use.
    pub fn vault_root(&self) -> PathBuf {
        match &self.vault_dir {
            Some(d) => expand_home(d),
            None => nurvoice_base::paths::vault_dir(),
        }
    }

    pub fn model_name(&self) -> String {
        self.asr_child().model_name()
    }
}

/// The line of the first `key = …` in `text`.
fn line_of_key(text: &str, key: &str) -> Option<usize> {
    text.lines().position(|l| l.trim_start().strip_prefix(key).is_some_and(|r| r.trim_start().starts_with('='))).map(|i| i + 1)
}

/// `message` with the line of the key it is about: the first of `keys` whose
/// name or value (`values`, same order) the message mentions, else the first
/// of them the file has.
fn with_line(text: &str, keys: &[&str], values: &[&str], message: &str) -> String {
    let named = keys.iter().zip(values).find(|(k, v)| message.contains(**k) || (!v.is_empty() && message.contains(**v)));
    let line = named.and_then(|(k, _)| line_of_key(text, k)).or_else(|| keys.iter().find_map(|k| line_of_key(text, k)));
    match line {
        Some(l) => format!("line {l}: {message}"),
        None => message.to_string(),
    }
}

/// A TOML error as one short line: the line number and what is wrong. For an
/// unknown key, the list of the keys that would have been fine is left out.
fn describe(text: &str, e: &toml::de::Error) -> String {
    let msg = e.message();
    let msg = msg.split(", expected").next().unwrap_or(msg);
    match e.span() {
        Some(span) => format!("line {}: {msg}", text[..span.start.min(text.len())].matches('\n').count() + 1),
        None => msg.to_string(),
    }
}

/// `p` with a leading `~` replaced by the user's home folder.
pub fn expand_home(p: &std::path::Path) -> PathBuf {
    expand_home_in(p, std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from))
}

fn expand_home_in(p: &std::path::Path, home: Option<PathBuf>) -> PathBuf {
    match (p.strip_prefix("~"), home) {
        (Ok(rest), Some(h)) => h.join(rest),
        _ => p.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_base::chord::{Binding, Bindings, Gesture, Hotkey};

    fn parse(toml: &str) -> Config {
        toml::from_str(toml).unwrap()
    }

    #[test]
    fn gpu_wait_defaults_to_idle_and_rejects_typos() {
        use nurvoice_gpu::GpuWait;
        assert_eq!(parse("").gpu_wait, GpuWait::Idle);
        assert_eq!(parse("gpu_wait = \"never\"").gpu_wait, GpuWait::Never);
        assert!(toml::from_str::<Config>("gpu_wait = \"sometimes\"").is_err());
    }

    fn error_of(text: &str) -> String {
        Config::parse(text).expect_err("an error")
    }

    #[test]
    fn a_typo_in_a_key_is_an_error_naming_the_line() {
        let e = error_of("notify = false\nsouunds = false\n");
        assert_eq!(e, "line 2: unknown field `souunds`");
        // in a section, too
        let e = error_of("[node]\nenabled = true\nirho = true\n");
        assert!(e.starts_with("line 3: unknown field `irho`"), "{e}");
        let e = error_of("[ai]\nenabled = true\nprovder = \"program\"\n");
        assert!(e.contains("unknown field `provder`"), "{e}");
        let e = error_of("[[replacements]]\nfrom = \"a\"\nto = \"b\"\nwhen = \"c\"\n");
        assert!(e.contains("unknown field `when`"), "{e}");
        let e = error_of("[[node.peers]]\nurl = \"http://127.0.0.1:1\"\ntokn = \"t\"\n");
        assert!(e.contains("unknown field `tokn`"), "{e}");
    }

    #[test]
    fn a_wrong_value_and_a_bad_chord_or_rule_are_errors_too() {
        assert!(error_of("beam_size = \"many\"\n").starts_with("line 1:"));
        assert!(error_of("hotkey_snippet = \"capslock\"\n").contains("capslock cannot be a hotkey"));
        assert!(error_of("this is not toml").contains("line 1"));
    }

    #[test]
    fn removed_and_app_keys_pass_the_strict_reader() {
        let c = Config::parse("dbus = true\nsetup_done = true\nupdate_check = true\nupdate_auto = true\nupdate_channel = \"dev\"\n").unwrap();
        assert_eq!(c.deprecated_keys(), ["dbus"]);
        for key in nurvoice_base::config_keys::APP {
            let accepted = ["true", "\"x\""].iter().any(|v| Config::parse(&format!("{key} = {v}\n")).is_ok());
            assert!(accepted, "{key}");
        }
        // none of them is written back by the daemon's own serializer
        let out = toml::to_string(&c).unwrap();
        for key in nurvoice_base::config_keys::APP.iter().chain(nurvoice_base::config_keys::REMOVED) {
            assert!(!out.contains(key), "{key}");
        }
    }

    /// The list the app checks its writes against is what the reader accepts.
    #[test]
    fn the_key_list_matches_what_the_reader_accepts() {
        use nurvoice_base::config_keys::{APP, DAEMON, REMOVED, known};
        let e = toml::from_str::<Config>("zz_no_such_key = 1\n").err().unwrap().to_string();
        let list = e.split("expected one of ").nth(1).expect("serde lists the fields").lines().next().unwrap();
        let mut accepted: Vec<&str> = list.split(", ").map(|k| k.trim().trim_matches('`')).collect();
        accepted.sort_unstable();
        let mut ours: Vec<&str> = DAEMON.iter().chain(APP).chain(REMOVED).copied().collect();
        // the old spellings the reader still takes
        ours.extend(["note_now_max_secs", "min_short_ms"]);
        ours.sort_unstable();
        assert_eq!(accepted, ours);
        assert!(known("mic") && known("setup_done") && known("dbus") && !known("zz_no_such_key"));
    }

    const MINE: &str = "snippet_audio_days = 0\nsnippet_paste = false\nmemo_clipboard = false\nhotkey_snippet = \"ctrl+alt+space\"\nkeyboards = [\"my board\"]\n";

    /// The data-loss case: a typo after a good start must not bring the
    /// defaults (30 days of audio, other shortcuts) back.
    #[test]
    fn a_typo_runs_the_last_good_copy_not_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // a fresh install: no file, the defaults, nothing wrong, nothing kept
        let l = Config::load_or_default_at(&path);
        assert!(l.error.is_none() && l.fallback == Fallback::None && !l.config.safe_mode && l.config.notify);
        assert!(!last_good_path(&path).exists());
        // a good file runs as it is and is kept as the last good copy
        std::fs::write(&path, MINE).unwrap();
        let l = Config::load_or_default_at(&path);
        assert!(l.error.is_none() && l.fallback == Fallback::None);
        assert_eq!(l.config.snippet_audio_days, Some(0));
        assert_eq!(std::fs::read_to_string(last_good_path(&path)).unwrap(), MINE);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(last_good_path(&path)).unwrap().permissions().mode() & 0o777, 0o600, "it can hold peer tokens");
        }
        // a typo and a restart: what the user chose still runs, and the reason is shown
        std::fs::write(&path, format!("{MINE}souunds = true\n")).unwrap();
        let l = Config::load_or_default_at(&path);
        let e = l.error.expect("the reason");
        assert!(e.contains("config.toml") && e.contains("unknown field `souunds`"), "{e}");
        assert_eq!(l.fallback, Fallback::LastGood);
        assert!(!l.config.safe_mode, "the last good copy is the user's rule");
        let c = l.config;
        assert_eq!((c.snippet_audio_days, c.snippet_paste, c.memo_clipboard), (Some(0), false, false));
        assert_eq!((c.hotkey_snippet.as_str(), c.keyboards.as_slice()), ("ctrl+alt+space", ["my board".to_string()].as_slice()));
        // the broken file did not replace the copy
        assert_eq!(std::fs::read_to_string(last_good_path(&path)).unwrap(), MINE);
        // an unreadable file is the same case
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let l = Config::load_or_default_at(&path);
        assert!(l.error.is_some() && l.fallback == Fallback::LastGood);
        std::fs::remove_dir(&path).unwrap();
        // fixed: the file is taken again
        std::fs::write(&path, "notify = false\n").unwrap();
        let l = Config::load_or_default_at(&path);
        assert!(l.error.is_none() && !l.config.notify && l.fallback == Fallback::None);
        assert_eq!(std::fs::read_to_string(last_good_path(&path)).unwrap(), "notify = false\n");
    }

    #[test]
    fn without_a_good_copy_the_defaults_run_in_safe_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "notify = false\nsounds = flase\n").unwrap();
        let l = Config::load_or_default_at(&path);
        let e = l.error.expect("an error");
        assert!(e.contains("config.toml") && e.contains("line 2"), "{e}");
        assert_eq!(l.fallback, Fallback::Defaults);
        assert!(l.config.notify && l.config.safe_mode, "none of the file is taken");
        // a copy that the strict reader no longer takes does not count
        std::fs::write(last_good_path(&path), "souunds = 1\n").unwrap();
        assert_eq!(Config::load_or_default_at(&path).fallback, Fallback::Defaults);
        // the file never says it itself
        assert!(Config::parse("safe_mode = false\n").is_err());
    }

    #[test]
    fn safe_mode_is_not_a_retention_rule() {
        let dir = tempfile::tempdir().unwrap();
        let archive = crate::archive::Archive::open(dir.path()).unwrap();
        let safe = Config { safe_mode: true, ..Config::default() };
        assert_eq!(safe.snippet_audio_days_in(&archive).unwrap(), None, "no deleting on defaults nobody chose");
        assert_eq!(Config::default().snippet_audio_days_in(&archive).unwrap(), Some(30), "the archive's rule of a new installation");
        assert_eq!(parse("snippet_audio_days = 0").snippet_audio_days_in(&archive).unwrap(), Some(0));
    }

    #[test]
    fn every_removed_field_is_read_ignored_and_not_written() {
        let old = "dbus = true\nnote_now_max_secs = 90\nmin_short_ms = 250\n\
            [node]\nenabled = true\n\
            [[node.wake_on_lan]]\ndevice = \"pc\"\nmac = \"00:11:22:33:44:55\"\nbroadcast = \"192.0.2.255\"\nexpect_after_s = 30\n";
        let c = Config::parse(old).expect("an old config still loads");
        assert_eq!(c.deprecated_keys(), ["dbus", "node.wake_on_lan"]);
        assert_eq!((c.memo_now_max_secs, c.min_snippet_ms), (90, 250), "renamed fields keep their value");
        assert!(c.node.enabled);
        let out = toml::to_string(&c).unwrap();
        assert!(!out.contains("dbus") && !out.contains("wake_on_lan"), "{out}");
        for key in nurvoice_base::config_keys::REMOVED_NODE {
            assert!(Config::parse(&format!("[node]\n{key} = []\n")).is_ok(), "{key}");
        }
    }

    #[test]
    fn node_addresses_are_checked_when_the_node_is_on() {
        let e = error_of("[node]\nenabled = true\nbind = [\"bad:port\"]\n");
        assert!(e.starts_with("line 3:") && e.contains("bad:port"), "{e}");
        let e = error_of("[node]\nenabled = true\nbind = [\"0.0.0.0:7472\"]\n");
        assert!(e.starts_with("line 3:") && e.contains("only on loopback"), "{e}");
        let e = error_of("[node]\nenabled = true\ntls_bind = [\"nowhere\"]\n");
        assert!(e.starts_with("line 3:"), "{e}");
        assert!(Config::parse("[node]\nenabled = true\nbind = [\"127.0.0.1:7472\", \"[::1]:7472\"]\n").is_ok());
        // a node that is off is not held to it
        assert!(Config::parse("[node]\nbind = [\"bad:port\"]\n").is_ok());
    }

    #[test]
    fn a_bad_shortcut_names_its_line_and_the_path_once() {
        let e = error_of("notify = false\nhotkey_snippet = \"capslock\"\n");
        assert!(e.starts_with("line 2:") && e.contains("capslock cannot be a hotkey"), "{e}");
        let e = error_of("hotkey_snippet = \"ctrl+alt+space\"\nhotkey_meeting = \"capslock+space\"\n");
        assert!(e.starts_with("line 2:"), "{e}");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "hotkey_snippet = \"capslock\"\n").unwrap();
        let shown = Config::read(&path).unwrap_err().to_string();
        assert_eq!(shown.matches("config.toml").count(), 1, "{shown}");
    }

    #[test]
    fn a_config_with_the_removed_dbus_key_still_loads() {
        let c = parse("dbus = true\nnotify = false\n");
        assert_eq!(c.deprecated_keys(), ["dbus"]);
        assert!(!c.notify, "the rest is read as usual");
        assert!(parse("").deprecated_keys().is_empty());
        assert!(!toml::to_string(&c).unwrap().contains("dbus"), "never written back");
    }

    #[test]
    fn without_hotkey_lines_the_standard_family_applies() {
        let c = parse("mic = \"x\"\n");
        assert_eq!(c.bindings().unwrap(), Bindings::default());
    }

    #[test]
    fn old_hotkeys_in_the_config_keep_working() {
        let c = parse("hotkey_snippet = \"ctrl+alt+space\"\nhotkey_memo = \"ctrl+alt+shift+space\"\n");
        let b = c.bindings().unwrap();
        assert_eq!(b.snippet.chord.to_string(), "ctrl+alt+space");
        assert_eq!(b.snippet.gesture, Gesture::Hold);
        let memo = Hotkey { chord: Binding::parse("ctrl+alt+shift+space").unwrap(), gesture: Gesture::Tap };
        assert_eq!(b.memo, Some(memo));
        // a config that only names the old snippet chord gets the standard memo and gespräch
        let b = parse("hotkey_snippet = \"ctrl+alt+space\"\n").bindings().unwrap();
        assert_eq!(b.memo, Some(Hotkey { chord: b.snippet.chord, gesture: Gesture::Double }));
        assert_eq!(b.meeting, Bindings::default().meeting);
        let b = parse("hotkey_snippet = \"ctrl+alt+space\"\nhotkey_memo = \"ctrl+alt+shift+space\"\nhotkey_meeting = \"\"\n")
            .bindings()
            .unwrap();
        assert_eq!(b.meeting, None);
    }

    #[test]
    fn the_language_comes_from_the_system_unless_the_config_sets_one() {
        let fresh = parse("");
        assert_eq!(fresh.language, None);
        assert_eq!(fresh.asr_params_with(Some("fr")).language.as_deref(), Some("fr"));
        assert_eq!(fresh.asr_params_with(None).language, None);
        // an existing config keeps its language whatever the system says
        assert_eq!(parse("language = \"de\"\n").asr_params_with(Some("en")).language.as_deref(), Some("de"));
        assert_eq!(parse("language = \"auto\"\n").asr_params_with(Some("en")).language, None);
    }

    #[test]
    fn the_replacement_table_starts_empty_and_keeps_what_the_config_lists() {
        assert!(parse("").replacements.is_empty());
        let c = parse("[[replacements]]\nfrom = \"Git Hub\"\nto = \"GitHub\"\n");
        assert_eq!((c.replacements[0].from.as_str(), c.replacements[0].to.as_str()), ("Git Hub", "GitHub"));
    }

    #[test]
    fn ai_is_off_without_an_ai_section() {
        // a fresh config, and one as written before AI notes existed
        for toml in ["", "mic = \"x\"\nnotify = false\nhotkey_snippet = \"ctrl+alt+space\"\n[[replacements]]\nfrom = \"a\"\nto = \"b\"\n"] {
            let c = parse(toml);
            assert!(!c.ai.enabled && c.ai.provider.is_none() && !c.ai.active(), "{toml:?}");
        }
        assert!(!Config::default().ai.active());
        let c = parse("[ai]\nenabled = true\nprovider = \"program\"\ncommand = \"claude\"\nargs = [\"-p\", \"--model\", \"{model}\"]\ntitle_model = \"haiku\"\n");
        assert!(c.ai.active());
        assert_eq!(c.ai.summary_prompt, nurvoice_base::ai::DEFAULT_SUMMARY_PROMPT, "unset prompts keep the defaults");
        assert_eq!(c.ai.summary_model(), "haiku");
    }

    #[test]
    fn sounds_are_on_and_quiet_unless_the_config_says_otherwise() {
        // an existing config written before sounds existed
        let c = parse("mic = \"x\"\nnotify = false\n");
        assert!(c.sounds);
        assert_eq!(c.sound_volume, Volume::Low);
        let c = parse("sounds = false\nsound_volume = \"high\"\n");
        assert!(!c.sounds);
        assert_eq!(c.sound_volume, Volume::High);
        assert_eq!(parse("sound_volume = \"laut\"\n").sound_volume, Volume::Low, "a typo starts the daemon quietly");
    }

    #[test]
    fn the_note_folder_follows_the_config() {
        let c = parse("");
        assert_eq!(c.vault, None, "unset: the archive decides");
        assert_eq!(c.vault_root(), nurvoice_base::paths::vault_dir());
        assert!(c.vault_audio, "audio is copied by default");
        let c = parse("vault = false\nvault_dir = \"/srv/notes\"\nvault_audio = false\n");
        assert_eq!((c.vault, c.vault_root(), c.vault_audio), (Some(false), PathBuf::from("/srv/notes"), false));
        let home = Some(PathBuf::from("/home/u"));
        assert_eq!(expand_home_in(std::path::Path::new("~/Vault/NurVoice"), home.clone()), PathBuf::from("/home/u/Vault/NurVoice"));
        assert_eq!(expand_home_in(std::path::Path::new("~"), home.clone()), PathBuf::from("/home/u"));
        assert_eq!(expand_home_in(std::path::Path::new("/x/~"), home), PathBuf::from("/x/~"));
    }

    #[test]
    fn the_node_opens_no_loopback_port_unless_the_config_names_one() {
        assert!(NodeSettings::default().bind.is_empty());
        assert!(parse("[node]\nenabled = true\n").node.bind.is_empty(), "switching the node on is not asking for loopback HTTP");
        // an existing config that names the port keeps it
        let c = parse("[node]\nenabled = true\nbind = [\"127.0.0.1:7472\"]\n");
        assert_eq!(c.node.bind, ["127.0.0.1:7472"]);
        assert_eq!(c.node.tls_bind, ["0.0.0.0:7473"], "the network port is not touched");
    }

    #[test]
    fn a_node_config_from_before_relay_only_keeps_its_relays_and_url_peers() {
        let c = parse("[node]\nenabled = true\niroh = true\nrelays = [\"https://relay.example.org\"]\n[[node.peers]]\nurl = \"http://127.0.0.1:1\"\ntoken = \"t\"\n");
        assert!(c.node.relay_fallback, "the public relays stay the fallback");
        assert!(!c.node.iroh_relay_only, "direct iroh paths stay on");
        let p = &c.node.peers[0];
        assert_eq!((p.url.as_str(), p.iroh.as_deref(), p.relays.len()), ("http://127.0.0.1:1", None, 0));

        let c = parse(
            "[node]\nrelay_fallback = false\niroh_relay_only = true\n[[node.peers]]\niroh = \"abc\"\nrelays = [\"https://relay.example.org\"]\ntoken = \"t\"\n",
        );
        assert!(!c.node.relay_fallback && c.node.iroh_relay_only);
        let p = &c.node.peers[0];
        assert_eq!((p.url.as_str(), p.iroh.as_deref()), ("", Some("abc")));
        assert_eq!(p.relays, ["https://relay.example.org"]);
    }

    #[test]
    fn a_lead_chord_from_an_old_config_is_an_error() {
        let c = parse("hotkey_snippet = \"capslock\"\nhotkey_memo = \"double\"\nhotkey_meeting = \"capslock+space\"\n");
        let e = format!("{:#}", c.bindings().unwrap_err());
        assert!(e.contains("hotkeys in") && e.contains("capslock cannot be a hotkey"), "{e}");
        let c = parse("hotkey_meeting = \"capslock+space\"\n");
        let e = format!("{:#}", c.bindings().unwrap_err());
        assert!(e.contains("hotkey_meeting") && e.contains("no longer supported"), "{e}");
    }
}
