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
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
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
}

/// `[node]`: the same API as the headless server (protocol v1) with the
/// roles collection and compute. Off by default; while it is off the daemon
/// opens no port and binds no iroh endpoint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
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
}

/// See [`NodeSettings::share`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareMode {
    #[default]
    Blacklist,
    Whitelist,
}

impl NodeSettings {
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
#[serde(default)]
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
#[serde(default)]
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
        }
    }
}

/// A node to sync with; the token is the one its pairing gave this device.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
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
        }
    }
}

impl Config {
    pub fn path() -> PathBuf {
        nurvoice_base::paths::config_file()
    }

    pub fn load() -> Result<Self> {
        let p = Self::path();
        match std::fs::read_to_string(&p) {
            Ok(s) => toml::from_str(&s).with_context(|| format!("parse {}", p.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
        }
    }

    /// Keys of a removed setting that this config still carries; the daemon
    /// ignores them and says so in its log.
    pub fn deprecated_keys(&self) -> Vec<&'static str> {
        [("dbus", self.dbus.is_some())].into_iter().filter_map(|(k, set)| set.then_some(k)).collect()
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
        nurvoice_base::chord::Bindings::parse(&self.hotkey_snippet, &self.hotkey_memo, &self.hotkey_meeting)
            .with_context(|| format!("hotkeys in {}", Self::path().display()))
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
