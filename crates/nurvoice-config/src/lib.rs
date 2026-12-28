//! The desktop file format, defaults and start-up checks. The editor must
//! accept exactly the configurations the daemon can use.

pub mod replace;

use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use nurvoice_base::ai::AiConfig;
use nurvoice_base::chord::PRESET_STANDARD;
use nurvoice_base::sound::Volume;
use nurvoice_proto::sync::BlobHash;

use crate::replace::Rule;

/// Catalog id of the speaker separation model (`speaker_model`'s default folder).
pub const SPEAKER_MODEL_ID: &str = "sortformer-v2";

/// config.toml (nurvoice_base::paths); missing fields have defaults.
/// An unknown field is an error, not something to skip: a typo must not
/// leave a setting silently unset (`Config::parse`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// Names and terms Whisper should know when it listens, spelled as they
    /// are to be written. Unlike `replacements` they take effect before the
    /// text exists. Models without a prompt ignore them.
    pub vocabulary: Vec<String>,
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
    /// (nurvoiced::node). Off unless `enabled = true`.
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
    /// (`nurvoicectl share`); the mode decides for new ones. It starts the
    /// rule of this device in the device list, which decides from then on and
    /// which the app and, to be stricter, the other devices change; a new
    /// value here is taken over at the next start.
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

fn parse_addr(a: &str) -> Result<std::net::SocketAddr> {
    a.trim().parse().with_context(|| format!("node address {a:?}"))
}

/// Socket addresses of a `[node]` list.
pub fn parse_addrs(list: &[String]) -> Result<Vec<std::net::SocketAddr>> {
    list.iter().map(|a| parse_addr(a)).collect()
}

/// Get the offending element's span only on error, including for multiline
/// arrays, quoted keys and dotted paths.
fn address_error(text: &str, key: &str, index: usize, message: String) -> String {
    #[derive(Deserialize)]
    struct File { node: Addresses }
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Addresses {
        bind: Vec<toml::Spanned<String>>,
        tls_bind: Vec<toml::Spanned<String>>,
    }
    if let Ok(file) = toml::from_str::<File>(text) {
        let list = if key == "bind" { file.node.bind } else { file.node.tls_bind };
        if let Some(value) = list.get(index) {
            let line = text[..value.span().start].matches('\n').count() + 1;
            return format!("line {line}: {message}");
        }
    }
    message
}

impl NodeSettings {
    /// A disabled node needs no usable addresses.
    fn check_addrs(&self, text: &str) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        for (key, list) in [("bind", &self.bind), ("tls_bind", &self.tls_bind)] {
            for (i, raw) in list.iter().enumerate() {
                let a = parse_addr(raw).map_err(|e| address_error(text, key, i, format!("{e:#}")))?;
                if key == "bind" && !a.ip().is_loopback() {
                    return Err(address_error(text, key, i, format!("node: plain HTTP only on loopback, not {a}")));
                }
            }
        }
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
            vocabulary: Vec::new(),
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
        }
    }
}

/// The whole path, including the extension, identifies the snapshot. Keep
/// it beside the original, also for a custom NURVOICE_CONFIG directory.
pub fn last_good_path(path: &Path) -> PathBuf {
    let full = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    let key = BlobHash::of(full.as_os_str().as_encoded_bytes());
    path.with_file_name(format!(".nurvoice-{key}.last-good"))
}

/// A missing link target is a read error, not permission to replace a link.
pub fn read_text(path: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound && absent(path) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Replace an existing config atomically, never recreate one lost after the
/// last read. The caller must drop its temporary path after the exchange.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn replace_existing(tmp: &Path, path: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, tmp, CWD, path, RenameFlags::EXCHANGE)?;
    Ok(())
}

#[cfg(windows)]
pub fn replace_existing(tmp: &Path, path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null;
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let (to, from) = (wide(path), wide(tmp));
    // SAFETY: both UTF-16 paths are terminated and live through the call.
    let result = unsafe {
        windows_sys::Win32::Storage::FileSystem::ReplaceFileW(to.as_ptr(), from.as_ptr(), null(), 0, null(), null())
    };
    if result == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn replace_existing(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

fn absent(path: &Path) -> bool {
    matches!(path.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

/// Only an installation with neither a snapshot nor an archive may use
/// unrestricted defaults. An unreadable path does not prove absence.
pub fn startup_text(path: &Path, root: &Path) -> io::Result<Option<String>> {
    let text = read_text(path)?;
    if text.is_none() && (!absent(&last_good_path(path))
        || ["nurvoice.db", "nurvoice.db-wal", "spool", "audio"].iter().any(|name| !absent(&root.join(name))))
    {
        return Err(io::Error::new(io::ErrorKind::NotFound, "configuration missing"));
    }
    Ok(text)
}

impl Config {
    pub fn path() -> PathBuf {
        nurvoice_base::paths::config_file()
    }

    pub fn load() -> Result<Self> {
        Self::read(&Self::path())
    }

    /// The file at `path`, read strictly against the active archive.
    pub fn read(path: &Path) -> Result<Self> {
        match startup_text(path, &nurvoice_base::paths::data_root()).with_context(|| format!("read {}", path.display()))? {
            Some(s) => Self::parse(&s).map_err(|e| anyhow::anyhow!("{}: {e}", path.display())),
            None => Ok(Self::default()),
        }
    }

    /// The serializer deliberately omits UI markers and retired settings.
    pub fn same_service_settings(&self, other: &Self) -> bool {
        self == other || matches!((toml::to_string(self), toml::to_string(other)), (Ok(a), Ok(b)) if a == b)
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
        cfg.node.check_addrs(text)?;
        Ok(cfg)
    }

    fn hotkey_values(&self) -> [&str; 3] {
        [&self.hotkey_snippet, &self.hotkey_memo, &self.hotkey_meeting]
    }

    /// Keys of a removed setting that this config still carries; the daemon
    /// ignores them and says so in its log.
    pub fn deprecated_keys(&self) -> Vec<&'static str> {
        [("dbus", self.dbus.is_some()), ("node.wake_on_lan", self.node.wake_on_lan.is_some())]
            .into_iter()
            .filter_map(|(k, set)| set.then_some(k))
            .collect()
    }

    pub fn bindings(&self) -> Result<nurvoice_base::chord::Bindings> {
        self.bindings_raw().with_context(|| format!("hotkeys in {}", Self::path().display()))
    }

    fn bindings_raw(&self) -> Result<nurvoice_base::chord::Bindings> {
        nurvoice_base::chord::Bindings::parse(&self.hotkey_snippet, &self.hotkey_memo, &self.hotkey_meeting)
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
