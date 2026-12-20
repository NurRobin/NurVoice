//! Settings for the language, the own words and the service line: what the
//! active model can transcribe, the replacement table, and whether the
//! daemon's hotkeys work.

use std::path::{Path, PathBuf};

use nurvoice_base::ipc::{HotkeyState, StatusInfo};
use nurvoice_base::i18n::{tr, trf};
use nurvoice_base::lang;
use nurvoice_models::{Catalog, Engine};

use crate::settings::{Gpu, Settings};

/// The engine of the configured model: `engine` from the config, otherwise
/// what the catalog or the files say.
pub fn engine(catalog: &Catalog, dir: &Path, c: &Settings) -> Option<Engine> {
    match c.string("engine", "").trim() {
        "" => nurvoice_models::engine_of(catalog, dir, &PathBuf::from(c.model())),
        name => Some(Engine::from_name(name)),
    }
}

/// Whether the settings offer the Vulkan switch: a Whisper model (the only
/// engine with a Vulkan build), a card that may use the Vulkan build
/// ([`Gpu::vulkan_moeglich`]), or Vulkan already on so it can be turned off.
pub fn vulkan_zeigen(catalog: &Catalog, dir: &Path, c: &Settings, gpu: Option<&Gpu>) -> bool {
    c.vulkan() || (engine(catalog, dir, c) == Some(Engine::Whisper) && gpu.is_some_and(Gpu::vulkan_moeglich))
}

/// Whether the settings offer the ONNX models the graphics card: an ONNX
/// model is active and the CUDA build of the child is installed, or the
/// switch is on so it can be turned off.
pub fn onnx_gpu_zeigen(catalog: &Catalog, dir: &Path, c: &Settings, gpu: Option<&Gpu>) -> bool {
    let onnx = engine(catalog, dir, c).is_some_and(|e| e != Engine::Whisper && e.daemon_supports());
    c.onnx_gpu() || (onnx && gpu.is_some_and(Gpu::cuda_moeglich))
}

/// The language choice: codes with "auto" first, their labels, and which one
/// the daemon uses now.
pub struct Sprachen {
    pub codes: Vec<String>,
    pub namen: Vec<String>,
    pub gewaehlt: usize,
}

/// Languages of the active model (every Whisper language when the model is
/// unknown), sorted by their own names, plus "automatic". The chosen one is
/// the language the daemon takes for `configured` and `system`.
pub fn sprachen(engine: Option<Engine>, configured: Option<&str>, system: Option<&str>) -> Sprachen {
    let liste = engine.and_then(|e| e.languages()).unwrap_or_else(|| lang::NAMES.iter().map(|(c, _)| *c).collect());
    let mut paare: Vec<(&str, &str)> = liste.iter().filter_map(|c| Some((*c, lang::name(c)?))).collect();
    paare.sort_by_key(|(_, n)| lang::sort_key(n));
    let mut codes = vec![lang::AUTO.to_string()];
    let mut namen = vec![tr("AUTOMATIC").to_string()];
    for (c, n) in &paare {
        codes.push(c.to_string());
        namen.push(n.to_uppercase());
    }
    let jetzt = lang::effective(configured, system, Some(&liste));
    let gewaehlt = jetzt.and_then(|j| codes.iter().position(|c| *c == j)).unwrap_or(0);
    Sprachen { codes, namen, gewaehlt }
}

/// Adds a pair, or replaces the target of one with the same wrong word.
/// Returns false when there is nothing to add.
pub fn wort_dazu(woerter: &mut Vec<(String, String)>, falsch: &str, richtig: &str) -> bool {
    let (falsch, richtig) = (falsch.trim(), richtig.trim());
    if falsch.is_empty() {
        return false;
    }
    match woerter.iter_mut().find(|(f, _)| f.eq_ignore_ascii_case(falsch)) {
        Some(w) => w.1 = richtig.to_string(),
        None => woerter.push((falsch.to_string(), richtig.to_string())),
    }
    true
}

/// The service line at the top of the settings and in the "dienst" row.
#[derive(Debug, PartialEq)]
pub struct Zeile {
    pub oben: String,
    pub hinweis: String,
    /// the hotkeys work (green LED)
    pub ok: bool,
    /// no permission for the input devices
    pub rechte: bool,
}

/// `status` is `None` when the daemon does not answer.
pub fn zeile(laeuft: bool, status: Option<&HotkeyState>) -> Zeile {
    let z = |oben: &str, hinweis: &str, ok: bool, rechte: bool| Zeile { oben: oben.into(), hinweis: hinweis.into(), ok, rechte };
    if !laeuft {
        return z(tr("SERVICE OFF"), tr("not running. the shortcuts do nothing."), false, false);
    }
    match status {
        Some(HotkeyState::Keyboards { count: 1 }) => z(tr("HOLDS 1 KEYBOARD"), "", true, false),
        Some(HotkeyState::Keyboards { count: 0 }) => {
            z(tr("NO KEYBOARD"), tr("no keyboard found. the shortcuts do nothing."), false, false)
        }
        Some(HotkeyState::Keyboards { count }) => Zeile {
            oben: trf("HOLDS {count} KEYBOARDS", &[("count", count)]),
            hinweis: String::new(),
            ok: true,
            rechte: false,
        },
        Some(HotkeyState::Hook) => z(tr("SHORTCUTS ACTIVE"), "", true, false),
        Some(HotkeyState::NoAccess { .. }) => {
            z(tr("NO KEYBOARD ACCESS"), tr("no access to the keyboard. the shortcuts do nothing."), false, true)
        }
        Some(HotkeyState::Unknown) | None => z(tr("SERVICE RUNNING"), "", true, false),
    }
}

/// The service in the list's top bar: (state for the LED, text). `status`
/// is `None` when the daemon does not answer. States: "bereit", "nimmt-auf",
/// "erkennt", "aus", "modell" (no speech model on disk), "konfig" (config.toml
/// is not taken), "neustart" (changed config or restricted start),
/// "tasten" (runs, but the shortcuts do not work).
pub fn kopf(status: Option<&StatusInfo>) -> (&'static str, String) {
    let Some(s) = status else { return ("aus", tr("SERVICE OFF").into()) };
    if s.short_recording || s.long_recording || s.meeting_recording {
        return ("nimmt-auf", tr("RECORDING").into());
    }
    if s.queued_job_running.is_some() {
        return ("erkennt", tr("TRANSCRIBING …").into());
    }
    if s.config_error.is_some() {
        return ("konfig", tr("CONFIG ERROR").into());
    }
    if s.config_restart {
        return ("neustart", tr("RESTART NEEDED").into());
    }
    if s.config_restricted {
        return ("neustart", tr("RESTRICTED").into());
    }
    if s.model_missing {
        return ("modell", tr("NO SPEECH MODEL").into());
    }
    let z = zeile(true, Some(&s.hotkeys));
    if !z.ok {
        return ("tasten", z.oben);
    }
    ("bereit", tr("READY").into())
}

/// Whether the daemon runs but may not read the keyboards or write
/// /dev/uinput, so the shortcuts do nothing.
pub fn rechte_fehlen(status: Option<&StatusInfo>) -> bool {
    status.is_some_and(|s| matches!(s.hotkeys, HotkeyState::NoAccess { .. }))
}

/// The udev rule of the packages (packaging/linux/70-nurvoice.rules), which
/// gives the group "nurvoice" access to keyboards and /dev/uinput.
const PAKET_REGEL: [&str; 2] = ["/usr/lib/udev/rules.d/70-nurvoice.rules", "/etc/udev/rules.d/70-nurvoice.rules"];

/// Shell commands that give the user read access to the keyboards and
/// write access to /dev/uinput (Linux): the helper SET UP runs, through
/// sudo; without it, with the packages' rule installed, joining its group;
/// otherwise the group "input" and a rule for uinput.
pub fn anleitung() -> String {
    crate::rechte::befehl().unwrap_or_else(|| anleitung_fuer(PAKET_REGEL.iter().any(|p| Path::new(p).exists())).into())
}

fn anleitung_fuer(paket: bool) -> &'static str {
    if paket {
        "sudo usermod -aG nurvoice \"$USER\""
    } else {
        "sudo usermod -aG input \"$USER\"\n\
echo 'KERNEL==\"uinput\", GROUP=\"input\", MODE=\"0660\", OPTIONS+=\"static_node=uinput\"' | sudo tee /etc/udev/rules.d/60-nurvoice-uinput.rules\n\
sudo udevadm control --reload-rules && sudo udevadm trigger"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_vulkan_switch_follows_model_path_and_card() {
        let catalog = Catalog::builtin();
        // the models directory the default model lies in: a config without a
        // model line must be recognised from the catalog, not from the files
        // that happen to be installed on the machine running the test
        let models = nurvoice_base::paths::models_dir();
        let dir = models.as_path();
        let amd = Gpu { name: "Radeon".into(), total_mb: 512, free_mb: None, vendor: nurvoice_base::ports::GpuVendor::Amd, asr_variants: vec!["cpu".into(), "vulkan".into()] };
        let cfg = |t: &str| Settings::from_str(t);
        // the model setting holds a full path, as the settings and install.sh write it
        let model = |name: &str| format!("model = {:?}", dir.join(name).to_string_lossy());
        let parakeet = model("parakeet-v3-int8");
        assert!(vulkan_zeigen(&catalog, dir, &cfg(&model("ggml-large-v3-turbo-q8_0.bin")), Some(&amd)));
        assert!(vulkan_zeigen(&catalog, dir, &cfg(""), Some(&amd)), "the default model is Whisper");
        assert!(!vulkan_zeigen(&catalog, dir, &cfg(&parakeet), Some(&amd)), "Parakeet has no Vulkan build");
        assert!(!vulkan_zeigen(&catalog, dir, &cfg(""), Some(&Gpu { asr_variants: vec!["cpu".into()], ..amd.clone() })));
        assert!(!vulkan_zeigen(&catalog, dir, &cfg(""), None));
        assert!(vulkan_zeigen(&catalog, dir, &cfg(&format!("vulkan = true\n{parakeet}")), None), "on: shown to turn it off");
    }

    #[test]
    fn the_onnx_switch_needs_an_onnx_model_and_the_cuda_build() {
        let cfg = |t: &str| Settings::from_str(t);
        let catalog = Catalog::builtin();
        let dir = Path::new("/m");
        let rtx = Gpu { name: "RTX".into(), total_mb: 8192, free_mb: None, vendor: nurvoice_base::ports::GpuVendor::Nvidia, asr_variants: vec!["cpu".into(), "cuda".into()] };
        assert!(onnx_gpu_zeigen(&catalog, dir, &cfg("model = \"/m/parakeet-v3-int8\""), Some(&rtx)));
        assert!(!onnx_gpu_zeigen(&catalog, dir, &cfg(""), Some(&rtx)), "Whisper runs on CUDA anyway");
        assert!(!onnx_gpu_zeigen(&catalog, dir, &cfg("model = \"/m/parakeet-v3-int8\""), Some(&Gpu { asr_variants: vec!["cpu".into()], ..rtx.clone() })));
        assert!(!onnx_gpu_zeigen(&catalog, dir, &cfg("model = \"/m/parakeet-v3-int8\""), None));
        assert!(onnx_gpu_zeigen(&catalog, dir, &cfg("onnx_gpu = true"), None), "on: shown to turn it off");
    }

    #[test]
    fn the_guide_joins_the_packages_group_when_their_rule_is_there() {
        assert_eq!(anleitung_fuer(true), "sudo usermod -aG nurvoice \"$USER\"");
        let ohne = anleitung_fuer(false);
        assert!(ohne.starts_with("sudo usermod -aG input \"$USER\"\n"), "{ohne}");
        assert!(ohne.contains("KERNEL==\"uinput\"") && ohne.ends_with("sudo udevadm trigger"), "{ohne}");
        let keine = StatusInfo { hotkeys: HotkeyState::NoAccess { device: "/dev/input".into() }, ..Default::default() };
        assert!(rechte_fehlen(Some(&keine)));
        let ok = StatusInfo { hotkeys: HotkeyState::Keyboards { count: 1 }, ..Default::default() };
        assert!(!rechte_fehlen(Some(&ok)) && !rechte_fehlen(None));
        assert!(!rechte_fehlen(Some(&StatusInfo { hotkeys: HotkeyState::Keyboards { count: 0 }, ..Default::default() })));
    }

    #[test]
    fn the_top_bar_says_what_the_service_does() {
        assert_eq!(kopf(None), ("aus", "SERVICE OFF".into()));
        let ok = StatusInfo { hotkeys: HotkeyState::Keyboards { count: 1 }, ..Default::default() };
        assert_eq!(kopf(Some(&ok)).0, "bereit");
        assert_eq!(kopf(Some(&StatusInfo { long_recording: true, ..ok.clone() })).0, "nimmt-auf");
        assert_eq!(kopf(Some(&StatusInfo { queued_job_running: Some(3), ..ok.clone() })).0, "erkennt");
        let keine = StatusInfo { hotkeys: HotkeyState::Keyboards { count: 0 }, ..Default::default() };
        assert_eq!(kopf(Some(&keine)), ("tasten", "NO KEYBOARD".into()));
        // without a model nothing can be transcribed, whatever the keys do
        assert_eq!(kopf(Some(&StatusInfo { model_missing: true, ..keine.clone() })), ("modell", "NO SPEECH MODEL".into()));
        assert_eq!(kopf(Some(&StatusInfo { model_missing: true, short_recording: true, ..ok.clone() })).0, "nimmt-auf");
        // a config the service refused: it runs on the defaults, the bar says so
        let kaputt = StatusInfo { config_error: Some("line 2: unknown field `x`".into()), ..ok.clone() };
        assert_eq!(kopf(Some(&kaputt)), ("konfig", "CONFIG ERROR".into()));
        assert_eq!(kopf(Some(&StatusInfo { short_recording: true, ..kaputt })).0, "nimmt-auf");
        // fixed, but the service still runs on a fallback: not "ready"
        let neu = StatusInfo { config_restart: true, ..ok.clone() };
        assert_eq!(kopf(Some(&neu)), ("neustart", "RESTART NEEDED".into()));
        let restricted = StatusInfo { config_restricted: true, ..ok.clone() };
        assert_eq!(kopf(Some(&restricted)), ("neustart", "RESTRICTED".into()));
        let broken = StatusInfo { config_error: Some("line 1".into()), ..restricted.clone() };
        assert_eq!(kopf(Some(&broken)).0, "konfig");
        let changed = StatusInfo { config_restart: true, ..restricted };
        assert_eq!(kopf(Some(&changed)).1, "RESTART NEEDED");
        // a daemon from before the hotkey field: assume it works
        assert_eq!(kopf(Some(&StatusInfo::default())).0, "bereit");
    }

    #[test]
    fn languages_of_the_model_with_the_effective_one_chosen() {
        let s = sprachen(Some(Engine::Cohere), None, Some("fr"));
        assert_eq!(s.codes.len(), 15);
        assert_eq!((s.codes[0].as_str(), s.namen[0].as_str()), ("auto", "AUTOMATIC"));
        assert_eq!(s.codes[s.gewaehlt], "fr");
        assert!(s.namen.contains(&"FRANÇAIS".to_string()) && s.namen.contains(&"DEUTSCH".to_string()));
        // sorted by their own names
        let de = s.namen.iter().position(|n| n == "DEUTSCH").unwrap();
        let en = s.namen.iter().position(|n| n == "ENGLISH").unwrap();
        assert!(de < en);
        // the system language is not in the list: automatic
        assert_eq!(sprachen(Some(Engine::Cohere), None, Some("sv")).gewaehlt, 0);
        // a config value wins, "auto" picks automatic
        let s = sprachen(Some(Engine::Whisper), Some("de"), Some("en"));
        assert_eq!((s.codes.len(), s.codes[s.gewaehlt].as_str()), (100, "de"));
        assert_eq!(sprachen(Some(Engine::Whisper), Some("auto"), Some("en")).gewaehlt, 0);
        // an unknown model offers every Whisper language
        assert_eq!(sprachen(None, None, None).codes.len(), 100);
    }

    #[test]
    fn own_words() {
        let mut w = vec![];
        assert!(!wort_dazu(&mut w, "  ", "x"));
        assert!(wort_dazu(&mut w, " Git Hub ", " GitHub "));
        assert!(wort_dazu(&mut w, "git hub", "Github"));
        assert!(wort_dazu(&mut w, "äh", ""));
        assert_eq!(w, vec![("Git Hub".to_string(), "Github".to_string()), ("äh".to_string(), String::new())]);

        let mut c = Settings::from_str("mic = \"x\"\n");
        assert!(c.replacements().is_empty());
        c.set_replacements(&w);
        let text = c.text();
        assert!(text.contains("[[replacements]]\nfrom = \"Git Hub\"\nto = \"Github\""), "{text}");
        assert_eq!(Settings::from_str(&text).replacements(), w);
        c.set_replacements(&[]);
        assert!(!c.text().contains("replacements"), "{}", c.text());
    }

    #[test]
    fn service_line() {
        assert_eq!(zeile(false, None).oben, "SERVICE OFF");
        assert!(zeile(true, Some(&HotkeyState::Keyboards { count: 1 })).ok);
        assert_eq!(zeile(true, Some(&HotkeyState::Keyboards { count: 2 })).oben, "HOLDS 2 KEYBOARDS");
        let keine = zeile(true, Some(&HotkeyState::Keyboards { count: 0 }));
        assert!(!keine.ok && !keine.rechte);
        let rechte = zeile(true, Some(&HotkeyState::NoAccess { device: "/dev/uinput".into() }));
        assert!(!rechte.ok && rechte.rechte);
        assert!(zeile(true, Some(&HotkeyState::Hook)).ok);
        // an older daemon without the field
        assert_eq!(zeile(true, Some(&HotkeyState::Unknown)).oben, "SERVICE RUNNING");
    }
}
