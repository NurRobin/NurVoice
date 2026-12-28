use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use nurvoice_base::ai::PromptContext;
use nurvoice_base::ipc::Request;
use nurvoice_proto::sync::BlobHash;
pub use nurvoice_config::*;

use crate::asr::AsrParams;

/// Whether the speaker model is there: the ONNX file itself, or a folder
/// holding one (a download writes `.part` files until it is complete).
pub fn speaker_model_ready(path: &std::path::Path) -> bool {
    if path.is_file() {
        return true;
    }
    std::fs::read_dir(path).is_ok_and(|d| d.flatten().any(|e| e.path().extension().is_some_and(|x| x == "onnx")))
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
    /// No intact copy: use defaults for manual recording only.
    Defaults,
}

/// Capabilities of this start. A fallback is useful for local work, but
/// neither defaults nor a possibly stale snapshot grant permission to
/// discard data, send it elsewhere, or write into another application.
#[derive(Clone, Copy, Debug)]
pub struct Access {
    pub hotkeys: bool,
    pub clipboard: bool,
    pub maintenance: bool,
    pub share: Option<ShareMode>,
}

impl Access {
    pub(crate) fn apply(fallback: Fallback, cfg: &mut Config) -> Self {
        let normal = fallback == Fallback::None;
        if !normal {
            cfg.node.enabled = false;
            cfg.ai.enabled = false;
            cfg.vault = Some(false);
            cfg.snippet_paste = false;
            cfg.memo_clipboard = false;
            cfg.notify = false;
        }
        Self {
            hotkeys: fallback != Fallback::Defaults,
            clipboard: normal,
            maintenance: normal,
            share: normal.then(|| cfg.node.share.unwrap_or_default()),
        }
    }

    /// Only local reads, recording and transcription while restricted. New
    /// operations must opt in rather than bypassing the startup policy.
    pub fn allows(self, request: &Request) -> bool {
        self.maintenance || matches!(request,
            Request::Ping | Request::Status | Request::List { .. } | Request::Timeline { .. }
            | Request::Transcripts { .. } | Request::Subscribe { .. } | Request::Shutdown
            | Request::Recording { .. } | Request::Shown { .. }
            | Request::GpuInfo | Request::ListMicrophones | Request::ListAudioApps
            | Request::TranscribeNow { .. } | Request::TranscribeFile { .. } | Request::Retranscribe { .. }
            | Request::MicTestStart { .. } | Request::MicTestLevel | Request::MicTestStop
            | Request::MeetingStart { .. } | Request::MeetingStop | Request::MeetingUpdate { .. }
            | Request::MeetingLevels | Request::MeetingDefaults { .. }
        )
    }

    pub fn retention(self, cfg: &Config, archive: &crate::archive::Archive) -> Result<Option<u32>> {
        if !self.maintenance {
            return Ok(None);
        }
        match cfg.snippet_audio_days {
            Some(days) => Ok(Some(days)),
            None => archive.snippet_audio_days_default().map(Some),
        }
    }
}

fn header(text: &str) -> String {
    format!("# sha256:{}", BlobHash::of(text.as_bytes()))
}

fn write_copy(good: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut tmp = tempfile::NamedTempFile::new_in(good.parent().unwrap_or(Path::new(".")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file().set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    writeln!(tmp, "{}", header(text))?;
    tmp.write_all(text.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(good)?;
    Ok(())
}

fn read_copy(good: &Path) -> Result<String> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, 0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    let mut file = options.open(good)?;
    let meta = file.metadata()?;
    anyhow::ensure!(meta.is_file(), "not a regular file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        anyhow::ensure!(meta.nlink() == 1, "unexpected hard link");
        if meta.mode() & 0o7777 != 0o600 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
    }
    let mut copy = String::new();
    file.read_to_string(&mut copy)?;
    let (sum, text) = copy.split_once('\n').context("missing checksum")?;
    anyhow::ensure!(sum == header(text), "checksum mismatch");
    Ok(text.to_owned())
}

/// An empty file is already a complete config. Exclusive creation publishes
/// it atomically, before opening the archive, without replacing a racing edit.
fn initial_text(path: &Path, root: &Path) -> std::io::Result<String> {
    if let Some(text) = nurvoice_config::startup_text(path, root)? {
        return Ok(text);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    match options.open(path) {
        Ok(file) => file.sync_all()?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    std::fs::read_to_string(path)
}

impl Loaded {
    /// Keep the validated source for the watcher and restrict only the
    /// effective settings that are handed to the platform and workers.
    pub fn runtime(&self) -> (Config, Access) {
        let mut cfg = self.config.clone();
        let access = Access::apply(self.fallback, &mut cfg);
        (cfg, access)
    }

    pub fn load() -> Self {
        Self::from_paths(&Config::path(), &crate::archive::Archive::default_root())
    }

    #[cfg(test)]
    pub(crate) fn at(path: &Path) -> Self {
        Self::from_paths(path, path.parent().unwrap())
    }

    fn from_paths(path: &Path, root: &Path) -> Self {
        let good = last_good_path(path);
        let error = match initial_text(path, root) {
            Ok(text) => match Config::parse(&text) {
                Ok(config) => {
                    if !read_copy(&good).is_ok_and(|s| s == text) && let Err(e) = write_copy(&good, &text) {
                        log::warn!("last good copy {}: {e}", good.display());
                    }
                    return Self { config, error: None, fallback: Fallback::None };
                }
                Err(e) => format!("{}: {e}", path.display()),
            },
            Err(e) => format!("read {}: {e}", path.display()),
        };
        match read_copy(&good).and_then(|s| Config::parse(&s).map_err(anyhow::Error::msg)) {
            Ok(config) => {
                log::error!("{error}; running on the last good copy {} in restricted mode", good.display());
                Self { config, error: Some(error), fallback: Fallback::LastGood }
            }
            Err(why) => {
                log::error!("{error}; no good copy ({why}), running on the defaults in restricted mode");
                Self { config: Config::default(), error: Some(error), fallback: Fallback::Defaults }
            }
        }
    }
}

/// Daemon operations on a validated desktop configuration.
pub trait ConfigExt {
    fn ui_language_code(&self) -> String;
    fn prompt_context(&self) -> PromptContext;
    fn asr_params(&self) -> AsrParams;
    fn asr_params_with(&self, system: Option<&str>) -> AsrParams;
    fn speaker_child(&self) -> Option<crate::asr_process::ChildSpec>;
    fn gpu_policy(&self) -> nurvoice_gpu::Policy;
    fn asr_child(&self) -> crate::asr_process::ChildSpec;
    fn desktop_source(&self) -> nurvoice_base::audio::Source;
    fn mic_source(&self) -> nurvoice_base::audio::Source;
    fn meeting_mic_processing(&self) -> nurvoice_base::dsp::Processing;
    fn my_name(&self) -> Option<String>;
    fn mic_processing(&self) -> nurvoice_base::dsp::Processing;
    fn vault_root(&self) -> PathBuf;
    fn model_name(&self) -> String;
}

impl ConfigExt for Config {
    /// The interface language as a code ("de", "fr" …).
    fn ui_language_code(&self) -> String {
        nurvoice_base::i18n::resolve(
            self.ui_language.as_deref(),
            self.language.as_deref(),
            nurvoice_platform::locale::system_language().as_deref(),
        )
    }

    /// What the AI prompts' `{language}` and `{glossary}` stand for: the
    /// interface language and the targets of the replacement table.
    fn prompt_context(&self) -> PromptContext {
        PromptContext::new(Some(&self.ui_language_code()), self.replacements.iter().map(|r| r.to.clone()))
    }

    fn asr_params(&self) -> AsrParams {
        self.asr_params_with(nurvoice_platform::locale::system_language().as_deref())
    }

    /// `asr_params` for a given system language; whether the model can do it
    /// is checked per job (`ChildSpec::fit_language`).
    fn asr_params_with(&self, system: Option<&str>) -> AsrParams {
        AsrParams {
            language: nurvoice_base::lang::effective(self.language.as_deref(), system, None),
            beam_size: self.beam_size,
            initial_prompt: vocabulary_prompt(&self.vocabulary),
            vad_model: self.vad_model.exists().then(|| self.vad_model.to_string_lossy().into_owned()),
            threads: self.threads,
        }
    }

    /// The child that separates the speakers of a gespräch, when its model
    /// is there: always the processor build, so no GPU library is loaded.
    fn speaker_child(&self) -> Option<crate::asr_process::ChildSpec> {
        speaker_model_ready(&self.speaker_model).then(|| crate::asr_process::ChildSpec {
            model: self.speaker_model.clone(),
            engine: Some(nurvoice_models::Engine::Sortformer.name().into()),
            use_gpu: false,
            accel: crate::asr_process::Accel::Auto,
            onnx_gpu: false,
        })
    }

    fn gpu_policy(&self) -> nurvoice_gpu::Policy {
        use std::time::Duration;
        nurvoice_gpu::Policy {
            threshold: self.gpu_idle_threshold_pct,
            min_free_mb: self.gpu_min_free_vram_mb,
            window: Duration::try_from_secs_f64(self.gpu_idle_minutes.max(0.0) * 60.0).unwrap_or_default(),
            poll: Duration::from_secs(self.gpu_poll_secs.clamp(1, 30)),
        }
    }

    fn asr_child(&self) -> crate::asr_process::ChildSpec {
        use crate::asr_process::Accel;
        crate::asr_process::ChildSpec {
            model: self.model.clone(),
            engine: self.engine.clone(),
            use_gpu: self.use_gpu,
            accel: if self.vulkan { Accel::Vulkan } else { Accel::Auto },
            onnx_gpu: self.onnx_gpu,
        }
    }

    fn desktop_source(&self) -> nurvoice_base::audio::Source {
        nurvoice_base::audio::Source::Desktop { sink: self.meeting_sink.clone() }
    }

    fn mic_source(&self) -> nurvoice_base::audio::Source {
        nurvoice_base::audio::Source::Mic { target: self.mic.clone() }
    }

    /// The microphone of a gespräch: as configured, plus echo cancellation.
    fn meeting_mic_processing(&self) -> nurvoice_base::dsp::Processing {
        nurvoice_base::dsp::Processing { echo_cancel: self.meeting_echo_cancel, ..self.mic_processing() }
    }

    /// The `my_name` setting, None when unset or blank.
    fn my_name(&self) -> Option<String> {
        self.my_name.as_deref().map(str::trim).filter(|n| !n.is_empty()).map(str::to_string)
    }

    fn mic_processing(&self) -> nurvoice_base::dsp::Processing {
        nurvoice_base::dsp::Processing {
            gain_db: self.mic_gain_db.clamp(-12.0, 30.0),
            denoise: self.mic_denoise,
            echo_cancel: false,
        }
    }

    /// The note folder in use.
    fn vault_root(&self) -> PathBuf {
        match &self.vault_dir {
            Some(d) => expand_home(d),
            None => nurvoice_base::paths::vault_dir(),
        }
    }

    fn model_name(&self) -> String {
        self.asr_child().model_name()
    }
}

/// The own names as the text Whisper reads before it listens: a plain list,
/// so it fits every language. None when there are none.
fn vocabulary_prompt(words: &[String]) -> Option<String> {
    // a NUL would make whisper-rs panic, a line break reads as a new passage
    let clean = |w: &String| w.split(|c: char| c.is_whitespace() || c.is_control()).filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" ");
    let words: Vec<String> = words.iter().map(clean).filter(|w| !w.is_empty()).collect();
    (!words.is_empty()).then(|| format!("{}.", words.join(", ")))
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
    use nurvoice_base::{chord::{Binding, Bindings, Gesture, Hotkey}, sound::Volume};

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
        // The daemon creates the first config and keeps its snapshot.
        let l = Loaded::at(&path);
        assert!(l.error.is_none() && l.fallback == Fallback::None && l.config.notify);
        assert_eq!(read_copy(&last_good_path(&path)).unwrap(), "");
        // a good file runs as it is and is kept as the last good copy
        std::fs::write(&path, MINE).unwrap();
        let l = Loaded::at(&path);
        assert!(l.error.is_none() && l.fallback == Fallback::None);
        assert_eq!(l.config.snippet_audio_days, Some(0));
        assert_eq!(read_copy(&last_good_path(&path)).unwrap(), MINE);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(last_good_path(&path)).unwrap().permissions().mode() & 0o777, 0o600, "it can hold peer tokens");
        }
        // a typo and a restart: what the user chose still runs, and the reason is shown
        std::fs::write(&path, format!("{MINE}souunds = true\n")).unwrap();
        let l = Loaded::at(&path);
        let e = l.error.expect("the reason");
        assert!(e.contains("config.toml") && e.contains("unknown field `souunds`"), "{e}");
        assert_eq!(l.fallback, Fallback::LastGood);
        let c = l.config;
        assert_eq!((c.snippet_audio_days, c.snippet_paste, c.memo_clipboard), (Some(0), false, false));
        assert_eq!((c.hotkey_snippet.as_str(), c.keyboards.as_slice()), ("ctrl+alt+space", ["my board".to_string()].as_slice()));
        // the broken file did not replace the copy
        assert_eq!(read_copy(&last_good_path(&path)).unwrap(), MINE);
        // an unreadable file is the same case
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let l = Loaded::at(&path);
        assert!(l.error.is_some() && l.fallback == Fallback::LastGood);
        std::fs::remove_dir(&path).unwrap();
        // fixed: the file is taken again
        std::fs::write(&path, "notify = false\n").unwrap();
        let l = Loaded::at(&path);
        assert!(l.error.is_none() && !l.config.notify && l.fallback == Fallback::None);
        assert_eq!(read_copy(&last_good_path(&path)).unwrap(), "notify = false\n");
    }

    #[test]
    fn without_a_good_copy_the_defaults_run_in_safe_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "notify = false\nsounds = flase\n").unwrap();
        let l = Loaded::at(&path);
        let e = l.error.expect("an error");
        assert!(e.contains("config.toml") && e.contains("line 2"), "{e}");
        assert_eq!(l.fallback, Fallback::Defaults);
        assert!(l.config.notify, "none of the file is taken");
        // a copy that the strict reader no longer takes does not count
        std::fs::write(last_good_path(&path), "souunds = 1\n").unwrap();
        assert_eq!(Loaded::at(&path).fallback, Fallback::Defaults);
        // the file never says it itself
        assert!(Config::parse("safe_mode = false\n").is_err());
    }

    #[test]
    fn restrictions_cover_both_fallbacks_but_keep_the_users_hotkeys() {
        let dir = tempfile::tempdir().unwrap();
        let archive = crate::archive::Archive::open(dir.path()).unwrap();
        for fallback in [Fallback::Defaults, Fallback::LastGood, Fallback::None] {
            let mut cfg = parse("vault = true\n[ai]\nenabled = true\n[node]\nenabled = true");
            let access = Access::apply(fallback, &mut cfg);
            let normal = fallback == Fallback::None;
            assert_eq!(access.retention(&cfg, &archive).unwrap(), normal.then_some(30));
            assert_eq!(access.share, normal.then_some(ShareMode::Blacklist));
            assert_eq!(access.hotkeys, fallback != Fallback::Defaults);
            assert!(access.allows(&Request::MeetingStop) && access.allows(&Request::Status));
            for req in [Request::DeleteAll, Request::DeleteAudio { id: 1 }, Request::EmptyTrash,
                        Request::SetShare { id: 1, mark: None }, Request::SetVault { on: true, dir: None, audio: None }] {
                assert_eq!(access.allows(&req), normal);
            }
            for allowed in [cfg.node.enabled, cfg.ai.enabled, cfg.vault.unwrap(), cfg.snippet_paste,
                            cfg.memo_clipboard, access.clipboard, access.maintenance] {
                assert_eq!(allowed, normal);
            }
        }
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
    fn the_vocabulary_becomes_the_prompt_of_every_transcription() {
        assert_eq!(parse("").asr_params_with(None).initial_prompt, None);
        assert_eq!(parse("vocabulary = [\"\", \" \"]\n").asr_params_with(None).initial_prompt, None);
        let c = parse("vocabulary = [\"Kranich\", \" Git\\nHub \", \"a\\u0000b\"]\n");
        assert_eq!(c.asr_params_with(None).initial_prompt.as_deref(), Some("Kranich, Git Hub, a b."));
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

#[cfg(test)]
mod regression {
    use super::*;

    #[test]
    fn a_fresh_start_creates_the_file_before_the_archive() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("new/config.toml");
        let root = d.path().join("data");
        assert_eq!(Loaded::from_paths(&p, &root).fallback, Fallback::None);
        assert_eq!(std::fs::read(&p).unwrap(), b"");
        assert!(!root.exists());
        let _archive = crate::archive::Archive::open(&root).unwrap();
        assert_eq!(Loaded::from_paths(&p, &root).fallback, Fallback::None);
    }

    #[test]
    fn an_existing_archive_never_gets_a_fresh_installs_defaults() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        let archive = crate::archive::Archive::open(d.path()).unwrap();
        let l = Loaded::at(&p);
        assert_eq!(l.fallback, Fallback::Defaults);
        assert!(!p.exists());
        let (cfg, access) = l.runtime();
        assert_eq!(access.retention(&cfg, &archive).unwrap(), None);
        assert!(!access.hotkeys);
        std::fs::write(&p, "snippet_audio_days = 0").unwrap();
        assert_eq!(Loaded::at(&p).fallback, Fallback::None);
    }

    #[test]
    fn a_missing_config_with_a_snapshot_is_not_a_fresh_install() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        std::fs::write(&p, "snippet_audio_days = 0").unwrap();
        Loaded::at(&p);
        std::fs::remove_file(&p).unwrap();
        assert_eq!(Loaded::at(&p).fallback, Fallback::LastGood);
        std::fs::write(last_good_path(&p), "").unwrap();
        assert_eq!(Loaded::at(&p).fallback, Fallback::Defaults);
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_is_not_a_fresh_install() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        std::os::unix::fs::symlink("missing", &p).unwrap();
        assert_eq!(Loaded::at(&p).fallback, Fallback::Defaults);
        assert!(Config::read(&p).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn even_a_truncated_snapshot_is_private_in_a_read_only_directory() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        let good = last_good_path(&p);
        std::fs::write(&p, "broken = [").unwrap();
        for valid in [false, true] {
            write_copy(&good, "sounds = false").unwrap();
            if !valid { std::fs::write(&good, "truncated").unwrap(); }
            let set = |p: &Path, mode| std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
            set(&good, 0o644);
            let ino = good.metadata().unwrap().ino();
            set(d.path(), 0o500);
            let loaded = Loaded::at(&p);
            set(d.path(), 0o700);
            assert_eq!(good.metadata().unwrap().mode() & 0o7777, 0o600);
            assert_eq!(good.metadata().unwrap().ino(), ino);
            assert_eq!(loaded.fallback, if valid { Fallback::LastGood } else { Fallback::Defaults });
        }
        let other = d.path().join("other");
        std::fs::rename(&good, &other).unwrap();
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&other, &good).unwrap();
        assert_eq!(Loaded::at(&p).fallback, Fallback::Defaults);
        assert_eq!(other.metadata().unwrap().mode() & 0o777, 0o644);
    }

    #[test]
    fn the_bad_address_names_its_own_list() {
        let err = Config::parse("[node]\nenabled = true\nbind = ['127.0.0.1:0']\ntls_bind = ['[::1]:0', 'bad']").unwrap_err();
        assert!(err.starts_with("line 4:"), "{err}");
        let err = Config::parse("node.enabled = true\nnode.bind = [\n '127.0.0.1:0',\n '0.0.0.0:0',\n]").unwrap_err();
        assert!(err.starts_with("line 4:"), "{err}");
    }

    #[test]
    fn different_extensions_do_not_share_a_backup() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        let q = d.path().join("config.conf");
        std::fs::write(&p, "mic = 'mine'").unwrap();
        Loaded::at(&p);
        std::fs::write(&q, "broken = [").unwrap();
        assert_eq!(Loaded::at(&q).fallback, Fallback::Defaults);
    }

    #[test]
    fn even_a_valid_toml_prefix_is_not_a_good_copy() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        std::fs::write(&p, "notify = false\nsnippet_audio_days = 0\n").unwrap();
        Loaded::at(&p);
        std::fs::write(&p, "notify = [").unwrap();
        let good = last_good_path(&p);
        let original = std::fs::read_to_string(&good).unwrap();
        for prefix in [original.split_once("snippet_audio_days").unwrap().0, ""] {
            std::fs::write(&good, prefix).unwrap();
            assert_eq!(Loaded::at(&p).fallback, Fallback::Defaults);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_preexisting_temp_file_and_a_permissive_copy_never_leak_tokens() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        let good = last_good_path(&p);
        let tmp = good.with_extension("toml.tmp");
        std::fs::write(&tmp, "unrelated").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&p, "[[node.peers]]\ntoken = 'private'").unwrap();
        Loaded::at(&p);
        let mode = || std::fs::metadata(&good).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(), 0o600);
        assert_eq!(std::fs::read_to_string(&tmp).unwrap(), "unrelated");
        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o644)).unwrap();
        Loaded::at(&p);
        assert_eq!(mode(), 0o600);
    }
}
