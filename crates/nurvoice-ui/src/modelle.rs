//! Model cards in the settings: catalog entries from nurvoice-models with
//! their state on disk, own models found in the model directory, and the
//! downloads, which run in threads and outlive the settings sheet.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use nurvoice_base::i18n::{tr, trf};
use nurvoice_models as nm;
use slint::{Model as _, Timer, VecModel};

use crate::Karte;
use crate::settings;

/// What a card stands for.
#[derive(Clone, Debug, PartialEq)]
pub enum Ziel {
    Katalog(String),
    /// An own model, or the configured one when it is nowhere to be found.
    Eigen(PathBuf),
}

pub struct Laden {
    pub cancel: Arc<AtomicBool>,
    pub done: u64,
    pub total: u64,
    /// when and at how many bytes this run began: the rate is the mean since
    pub start: Instant,
    pub start_done: u64,
}

impl Laden {
    pub fn new(cancel: Arc<AtomicBool>, done: u64, total: u64) -> Self {
        Self { cancel, done, total, start: Instant::now(), start_done: done }
    }

    /// "12.4 MB/s · 0:42" (rate and time left), "" in the first second.
    pub fn tempo(&self) -> String {
        tempo(self.done.saturating_sub(self.start_done), self.start.elapsed(), self.total.saturating_sub(self.done))
    }
}

/// Rate and time left of a download that got `got` bytes in `lasted`, with
/// `left` bytes to go: "12.4 MB/s · 0:42", "" while there is too little to say.
pub fn tempo(got: u64, lasted: Duration, left: u64) -> String {
    let secs = lasted.as_secs_f64();
    if secs < 1.0 || got == 0 {
        return String::new();
    }
    let rate = got as f64 / secs;
    let rest = (left as f64 / rate).ceil() as u64;
    let mb = rate / (1u64 << 20) as f64;
    let r = if mb >= 10.0 { format!("{mb:.0} MB/s") } else { format!("{mb:.1} MB/s") };
    let t = if rest >= 3600 { format!("{}:{:02}:{:02}", rest / 3600, rest / 60 % 60, rest % 60) } else { format!("{}:{:02}", rest / 60, rest % 60) };
    nurvoice_base::i18n::decimal(trf("{rate} · {time} left", &[("rate", &r), ("time", &t)]))
}

pub struct Modelle {
    pub catalog: nm::Catalog,
    /// a broken ~/.config/nurvoice/models.toml
    pub katalog_fehler: Option<String>,
    pub dir: PathBuf,
    pub laeuft: HashMap<String, Laden>,
    pub fehler: HashMap<String, String>,
    pub frage: Option<String>,
    pub frage_timer: Timer,
    /// a model that just finished: its card says VERIFIED for a moment
    pub geprueft: Option<String>,
    pub geprueft_timer: Timer,
    pub karten: Rc<VecModel<Karte>>,
    pub ziele: Vec<Ziel>,
    /// NV_MODELLE=demo (or demo-frage): fixed states for screenshots, nothing is downloaded
    pub demo: bool,
    /// Set while the setup assistant is open: the catalog id it suggests,
    /// and the model it has chosen so far, which the cards then show as
    /// chosen instead of the saved one.
    pub empfohlen: Option<String>,
    pub entwurf: Option<String>,
}

/// "0.8 GB", "870 MB", "0.9 MB" (comma in German)
pub fn groesse(b: u64) -> String {
    let mb = b as f64 / (1u64 << 20) as f64;
    let t = if mb >= 1000.0 {
        format!("{:.1} GB", mb / 1024.0)
    } else if mb >= 10.0 {
        format!("{:.0} MB", mb)
    } else {
        format!("{:.1} MB", mb)
    };
    nurvoice_base::i18n::decimal(t)
}

fn prozent(done: u64, total: u64) -> (f32, String) {
    let a = if total == 0 { 0.0 } else { (done as f64 / total as f64).clamp(0.0, 1.0) as f32 };
    (a, format!("{} %", (a * 100.0).floor() as i32))
}

/// Peak graphics memory: measured if the catalog has it, else the rough
/// Whisper estimate the VRAM slider uses (shown with ≈), else unknown.
fn grafik_mb(m: &nm::Model) -> Option<(i64, bool)> {
    m.vram_mb
        .map(|v| (v as i64, true))
        .or_else(|| (m.engine == nm::Engine::Whisper).then(|| (m.disk_bytes() as i64 / (1 << 20) + settings::WHISPER_EXTRA_MB, false)))
}

/// Everything a card needs besides the model itself.
pub struct Lage<'a> {
    pub dir: &'a Path,
    pub active: &'a Path,
    /// total VRAM of the card, None without a graphics card
    pub gpu_mb: Option<i64>,
    /// running downloads: bytes done, bytes in all, rate and time left
    pub laeuft: &'a HashMap<String, (u64, u64, String)>,
    pub geprueft: Option<&'a str>,
    pub fehler: &'a HashMap<String, String>,
    pub frage: Option<&'a str>,
}

fn passt_hinweis(need_mb: i64, gpu_mb: Option<i64>) -> String {
    match gpu_mb {
        Some(g) if need_mb > g => tr("too big for the graphics card: runs only slowly on the cpu.").into(),
        None if need_mb > 1024 => tr("no graphics card: runs only slowly on the cpu.").into(),
        _ => String::new(),
    }
}

/// What a model family can do, as the card shows it: "language choice ·
/// timestamps · translates"; empty for families the service cannot run.
pub fn kann(engine: &nm::Engine) -> String {
    let Some(c) = engine.caps() else { return String::new() };
    let mut t = vec![if c.language_select { tr("language choice") } else { tr("detects the language itself") }];
    if c.prompt {
        t.push(tr("context prompt"));
    }
    if c.timestamps {
        t.push(tr("timestamps"));
    }
    if c.translate {
        t.push(tr("translates"));
    }
    t.join(" · ")
}

/// The catalog's English note, label or language count in the interface
/// language; text from an own models.toml stays as it is.
pub fn katalog_text(s: &str) -> String {
    match s {
        "accurate, needs little graphics memory." => tr("accurate, needs little graphics memory."),
        "like turbo q8, twice the size." => tr("like turbo q8, twice the size."),
        "small and fast, also without a graphics card. less accurate." => {
            tr("small and fast, also without a graphics card. less accurate.")
        }
        "needed for whisper." => tr("needed for whisper."),
        "needed for parakeet, canary and cohere." => tr("needed for parakeet, canary and cohere."),
        "very fast, also without a graphics card. european languages." => {
            tr("very fast, also without a graphics card. european languages.")
        }
        "european languages, writes numbers as digits." => tr("european languages, writes numbers as digits."),
        "large and accurate, needs a lot of memory." => tr("large and accurate, needs a lot of memory."),
        "speech pause detection" => tr("speech pause detection"),
        "speech pause detection (onnx)" => tr("speech pause detection (onnx)"),
        "speaker separation" => tr("speaker separation"),
        "tells up to four voices of a gespräch apart, also when only the phone records it. model by NVIDIA (streaming sortformer 4spk v2)." => {
            tr("tells up to four voices of a gespräch apart, also when only the phone records it. model by NVIDIA (streaming sortformer 4spk v2).")
        }
        "all" => tr("all"),
        other => other,
    }
    .to_string()
}

/// The configured `engine` for a model the user picks: `None` (no `engine`
/// line) when the catalog or the files already say it, else the family name.
pub fn engine_eintrag(catalog: &nm::Catalog, dir: &Path, path: &Path, engine: &nm::Engine) -> Option<&'static str> {
    (nm::engine_of(catalog, dir, path).as_ref() != Some(engine)).then(|| engine.name())
}

/// How a fassung names its model: the catalog label for the stored name (file
/// stem of a Whisper file, directory name of an ONNX model), else the name
/// itself; with the family when it is known.
pub fn modell_anzeige(catalog: &nm::Catalog, dir: &Path, name: &str) -> (String, Option<nm::Engine>) {
    let stem = |p: &Path| p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    match catalog.models.iter().find(|m| m.role == nm::Role::Asr && stem(&m.path_in(dir)) == name) {
        Some(m) => (katalog_text(&m.label), Some(m.engine.clone())),
        None => {
            let engine = name.starts_with("ggml-").then_some(nm::Engine::Whisper);
            (name.trim_start_matches("ggml-").to_string(), engine)
        }
    }
}

/// Installed speech models the service can run, for "neue fassung mit …":
/// (label, what Retranscribe takes as `model`: catalog id or path).
pub fn waehlbar(catalog: &nm::Catalog, dir: &Path) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = catalog
        .models
        .iter()
        .filter(|m| m.role == nm::Role::Asr && m.engine.daemon_supports() && nm::state(m, dir) == nm::State::Installed)
        .map(|m| (katalog_text(&m.label), m.id.clone()))
        .collect();
    for lm in nm::unknown_models(catalog, dir) {
        if lm.engine.daemon_supports() {
            let name = lm.name.trim_start_matches("ggml-").trim_end_matches(".bin").replace(['-', '_'], " ");
            out.push((name, lm.path.to_string_lossy().into_owned()));
        }
    }
    out
}

/// Who made a catalog model and where the original is: "NVIDIA ·
/// huggingface.co/nvidia/parakeet-tdt-0.6b-v3"; the download repository
/// when the catalog names no original.
/// Where the original lives: the maker's page, else the repository the files come from.
pub fn quelle(m: &nm::Model) -> String {
    if m.origin.is_empty() { format!("huggingface.co/{}", m.repo) } else { m.origin.clone() }
}

fn katalog_karte(m: &nm::Model, state: nm::State, l: &Lage) -> Karte {
    let path = m.path_in(l.dir);
    let aktiv = m.role == nm::Role::Asr && path == l.active;
    let grafik = grafik_mb(m);
    // without a figure the weights at least have to fit
    let need = grafik.map(|(v, _)| v).unwrap_or(m.disk_bytes() as i64 / (1 << 20));
    let mut k = Karte {
        name: katalog_text(&m.label).into(),
        notiz: katalog_text(&m.note).into(),
        groesse: groesse(m.disk_bytes()).into(),
        grafik: grafik.map(|(v, gemessen)| format!("{}{}", if gemessen { "" } else { "≈" }, groesse(v as u64 * (1 << 20)))).unwrap_or_default().into(),
        sprachen: katalog_text(&m.languages).into(),
        kann: if m.role == nm::Role::Asr { kann(&m.engine).into() } else { "".into() },
        lizenz: m.license.clone().into(),
        von: m.author.clone().into(),
        quelle: quelle(m).into(),
        bald: !m.engine.daemon_supports() && m.role == nm::Role::Asr,
        loeschbar: (!aktiv && m.role == nm::Role::Asr) || m.role == nm::Role::Diar,
        frage: l.frage == Some(m.id.as_str()),
        hinweis: match m.role {
            nm::Role::Asr => passt_hinweis(need, l.gpu_mb).into(),
            // without it a gespräch keeps one name per side
            nm::Role::Diar if state != nm::State::Installed => {
                tr("not loaded: a gespräch stays at “me” and “other side”, the voices of the other side share one name.").into()
            }
            _ => "".into(),
        },
        fehler: l.fehler.get(&m.id).cloned().unwrap_or_default().into(),
        ..Default::default()
    };
    if k.bald && state != nm::State::Installed {
        k.notiz = trf("{note} not usable yet.", &[("note", &katalog_text(&m.note))]).trim().to_string().into();
    }
    let (zustand, done) = match (l.laeuft.get(&m.id), state) {
        (Some((done, total, tempo)), _) => {
            let (a, p) = prozent(*done, *total);
            k.anteil = a;
            k.prozent = p.into();
            k.tempo = tempo.into();
            ("laedt", None)
        }
        (None, nm::State::Installed) if l.geprueft == Some(m.id.as_str()) => ("geprueft", None),
        (None, nm::State::Installed) if aktiv => ("aktiv", None),
        (None, nm::State::Installed) => ("da", None),
        (None, nm::State::Partial { have }) => ("teil", Some(have)),
        (None, nm::State::Missing) => ("fehlt", None),
    };
    if let Some(have) = done {
        let (a, p) = prozent(have, m.disk_bytes());
        k.anteil = a;
        k.prozent = p.into();
    }
    k.zustand = zustand.into();
    k
}

fn eigene_karte(lm: &nm::LocalModel, l: &Lage) -> Karte {
    let whisper = lm.engine == nm::Engine::Whisper;
    let mb = lm.bytes as i64 / (1 << 20);
    let need = if whisper { mb + settings::WHISPER_EXTRA_MB } else { mb };
    let name = lm.name.trim_start_matches("ggml-").trim_end_matches(".bin").replace(['-', '_'], " ");
    Karte {
        name: name.into(),
        notiz: tr("own file in the model folder.").into(),
        groesse: groesse(lm.bytes).into(),
        grafik: if whisper { format!("≈{}", groesse(need as u64 * (1 << 20))).into() } else { "".into() },
        sprachen: "—".into(),
        kann: kann(&lm.engine).into(),
        zustand: if lm.path == l.active { "aktiv" } else { "da" }.into(),
        bald: !lm.engine.daemon_supports(),
        hinweis: passt_hinweis(need, l.gpu_mb).into(),
        ..Default::default()
    }
}

/// All cards in display order: choosable catalog models, the VAD while it
/// is missing, own models, and the configured model if it is gone.
pub fn baue(catalog: &nm::Catalog, states: &[nm::State], eigene: &[nm::LocalModel], l: &Lage) -> Vec<(Ziel, Karte)> {
    let mut out = vec![];
    for (m, s) in catalog.models.iter().zip(states) {
        if m.role == nm::Role::Vad && *s == nm::State::Installed && !l.laeuft.contains_key(&m.id) {
            continue;
        }
        out.push((Ziel::Katalog(m.id.clone()), katalog_karte(m, *s, l)));
    }
    for lm in eigene {
        out.push((Ziel::Eigen(lm.path.clone()), eigene_karte(lm, l)));
    }
    if !out.iter().any(|(_, k)| k.zustand == "aktiv") && !l.active.as_os_str().is_empty() {
        let name = l.active.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        out.push((
            Ziel::Eigen(l.active.to_path_buf()),
            Karte {
                name: name.into(),
                notiz: l.active.display().to_string().into(),
                groesse: "—".into(),
                sprachen: "—".into(),
                zustand: "aktiv".into(),
                fehler: tr("file missing.").into(),
                ..Default::default()
            },
        ));
    }
    out
}

impl Modelle {
    pub fn new() -> Self {
        let (catalog, katalog_fehler) = nm::Catalog::load();
        Self {
            catalog,
            katalog_fehler,
            dir: nm::models_dir(),
            laeuft: HashMap::new(),
            fehler: HashMap::new(),
            // NV_MODELLE=demo-frage: the demo with DELETE asked once on parakeet
            frage: (std::env::var("NV_MODELLE").as_deref() == Ok("demo-frage")).then(|| "parakeet-v3-int8".to_string()),
            frage_timer: Timer::default(),
            geprueft: None,
            geprueft_timer: Timer::default(),
            karten: Rc::new(VecModel::default()),
            ziele: vec![],
            demo: std::env::var("NV_MODELLE").is_ok_and(|v| v.starts_with("demo")),
            empfohlen: None,
            entwurf: None,
        }
    }

    pub fn hinweis(&self) -> String {
        self.katalog_fehler.as_ref().map(|e| trf("models.toml ignored: {error}", &[("error", e)])).unwrap_or_default()
    }

    /// Rescans the model directory and redraws every card. `gpu_mb`: memory
    /// of a card the transcription can use ([`settings::Gpu::nutzbar_mb`]).
    pub fn zeichne(&mut self, active: &str, gpu_mb: Option<i64>) {
        let active = self.entwurf.clone().unwrap_or_else(|| active.to_string());
        let active = active.as_str();
        let laeuft: HashMap<String, (u64, u64, String)> = self.laeuft.iter().map(|(k, v)| (k.clone(), (v.done, v.total, v.tempo()))).collect();
        let (states, eigene, gpu_mb, active) = if self.demo {
            demo_lage(&self.catalog, &self.dir)
        } else {
            let states = nm::scan(&self.catalog, &self.dir).into_iter().map(|i| i.state).collect();
            (states, nm::unknown_models(&self.catalog, &self.dir), gpu_mb, PathBuf::from(active))
        };
        let mut laeuft = laeuft;
        if self.demo {
            laeuft.insert("whisper-turbo".into(), (4, 10, tempo(31 << 20, Duration::from_secs(4), 1 << 30)));
        }
        let lage = Lage {
            dir: &self.dir,
            active: &active,
            gpu_mb,
            laeuft: &laeuft,
            geprueft: self.geprueft.as_deref(),
            fehler: &self.fehler,
            frage: self.frage.as_deref(),
        };
        let (ziele, mut karten): (Vec<_>, Vec<_>) = baue(&self.catalog, &states, &eigene, &lage).into_iter().unzip();
        for (z, k) in ziele.iter().zip(karten.iter_mut()) {
            k.empfohlen = matches!(z, Ziel::Katalog(id) if Some(id) == self.empfohlen.as_ref());
        }
        // the same cards in the same order: change rows in place, so a button
        // keeps the keyboard focus (DELETE, then REALLY DELETE? with Return)
        if self.ziele == ziele && self.karten.row_count() == karten.len() {
            for (i, k) in karten.into_iter().enumerate() {
                if self.karten.row_data(i).as_ref() != Some(&k) {
                    self.karten.set_row_data(i, k);
                }
            }
        } else {
            self.karten.set_vec(karten);
        }
        self.ziele = ziele;
    }

    /// Updates the bar of one running download in place (no rescan).
    pub fn fortschritt(&mut self, id: &str, done: u64, total: u64) {
        if let Some(l) = self.laeuft.get_mut(id) {
            (l.done, l.total) = (done, total);
        }
        let Some(row) = self.ziele.iter().position(|z| *z == Ziel::Katalog(id.to_string())) else { return };
        let Some(mut k) = self.karten.row_data(row) else { return };
        let (a, p) = prozent(done, total);
        k.zustand = "laedt".into();
        k.anteil = a;
        k.prozent = p.into();
        k.tempo = self.laeuft.get(id).map(Laden::tempo).unwrap_or_default().into();
        self.karten.set_row_data(row, k);
    }
}

/// Headroom the desktop and other programs keep on the graphics card.
const DESKTOP_MB: i64 = 1024;

/// The suggestion without a usable graphics card: Parakeet v3 is about as
/// fast on the processor as on CUDA and needs no graphics driver.
const CPU_MODELL: &str = "parakeet-v3-int8";

/// The speech model the setup assistant suggests. `gpu_mb` is the memory of
/// a card the transcription can use ([`settings::Gpu::nutzbar_mb`]): the
/// first model the service can run, in catalog order (the catalog lists its
/// standard first), that fits the card next to the desktop. Without such a
/// card, or when nothing fits, Parakeet on the processor; the smallest model
/// if a catalog lacks it.
pub fn empfehlung(catalog: &nm::Catalog, gpu_mb: Option<i64>) -> Option<&nm::Model> {
    let wahl: Vec<(&nm::Model, i64)> = catalog
        .models
        .iter()
        .filter(|m| m.role == nm::Role::Asr && m.engine.daemon_supports())
        .map(|m| (m, grafik_mb(m).map_or(m.disk_bytes() as i64 >> 20, |(v, _)| v)))
        .collect();
    let passt = gpu_mb.and_then(|g| wahl.iter().find(|(_, need)| need + DESKTOP_MB <= g).map(|(m, _)| *m));
    passt
        .or_else(|| wahl.iter().find(|(m, _)| m.id == CPU_MODELL).map(|(m, _)| *m))
        .or_else(|| wahl.iter().min_by_key(|(_, need)| *need).map(|(m, _)| *m))
}

/// Screenshot states: turbo q8 active, turbo loading at 40 %, small not
/// there, parakeet installed, canary half
/// loaded; a 1,5 GB card so the hints show.
fn demo_lage(c: &nm::Catalog, dir: &Path) -> (Vec<nm::State>, Vec<nm::LocalModel>, Option<i64>, PathBuf) {
    let states = c
        .models
        .iter()
        .map(|m| match m.id.as_str() {
            "whisper-turbo-q8" | "parakeet-v3-int8" | "silero-vad" => nm::State::Installed,
            "canary-1b-v2-int8" => nm::State::Partial { have: m.disk_bytes() / 4 },
            _ => nm::State::Missing,
        })
        .collect();
    let active = c.get("whisper-turbo-q8").map(|m| m.path_in(dir)).unwrap_or_default();
    (states, vec![], Some(1536), active)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_cards() {
        let c = nm::Catalog::builtin();
        let dir = Path::new("/m");
        let (states, eigene, gpu, active) = demo_lage(&c, dir);
        let laeuft = HashMap::from([("whisper-turbo".to_string(), (40, 100, "3 MB/s · 0:20 left".to_string()))]);
        let fehler = HashMap::new();
        let l = Lage { dir, active: &active, gpu_mb: gpu, laeuft: &laeuft, geprueft: Some("parakeet-v3-int8"), fehler: &fehler, frage: None };
        let karten = baue(&c, &states, &eigene, &l);
        let by = |id: &str| karten.iter().find(|(z, _)| *z == Ziel::Katalog(id.into())).map(|(_, k)| k.clone()).unwrap();
        assert_eq!(by("whisper-turbo-q8").zustand, "aktiv");
        assert!(!by("whisper-turbo-q8").loeschbar, "the active model cannot be deleted");
        assert_eq!(by("whisper-turbo").zustand, "laedt");
        assert_eq!(by("whisper-turbo").prozent, "40 %");
        assert_eq!(by("whisper-turbo").tempo, "3 MB/s · 0:20 left");
        assert_eq!(by("whisper-small").zustand, "fehlt");
        let p = by("parakeet-v3-int8");
        assert!(!p.bald && p.zustand == "geprueft", "parakeet was just verified");
        assert_eq!(p.kann, "detects the language itself · timestamps");
        assert_eq!(by("canary-1b-v2-int8").kann, "language choice · translates");
        // the speaker separation: a card of its own; missing, it says what a gespräch then gets
        let d = by("sortformer-v2");
        assert_eq!((d.zustand.as_str(), d.bald, d.kann.as_str()), ("fehlt", false, ""));
        assert!(d.hinweis.contains("other side") && d.loeschbar, "{}", d.hinweis);
        let mut da = states.clone();
        da[c.models.iter().position(|m| m.id == "sortformer-v2").unwrap()] = nm::State::Installed;
        let d = baue(&c, &da, &eigene, &l).into_iter().find(|(z, _)| *z == Ziel::Katalog("sortformer-v2".into())).unwrap().1;
        assert_eq!((d.zustand.as_str(), d.hinweis.as_str()), ("da", ""), "loaded: no hint, but deletable");
        assert!(d.loeschbar);
        assert_eq!(by("whisper-turbo-q8").kann, "language choice · context prompt · timestamps · translates");
        assert_eq!(by("canary-1b-v2-int8").zustand, "teil");
        // f16 turbo needs about 2 GB, more than the 1,5 GB demo card
        assert!(by("whisper-turbo").hinweis.contains("on the cpu"));
        assert!(by("whisper-turbo-q8").hinweis.is_empty());
        assert_eq!(by("whisper-turbo-q8").grafik, "1.3 GB", "measured, so without ≈");
        assert_eq!(by("parakeet-v3-int8").grafik, "1.0 GB");
        assert!(by("cohere-transcribe-int8").hinweis.contains("too big"), "2,5 GB on a 1,5 GB card");
        assert_eq!(by("whisper-turbo-q8").groesse, "834 MB");
        assert!(!karten.iter().any(|(z, _)| *z == Ziel::Katalog("silero-vad".into())), "an installed VAD is no card");
    }

    #[test]
    fn missing_configured_model_gets_a_card() {
        let c = nm::Catalog::builtin();
        let states = vec![nm::State::Missing; c.models.len()];
        let (laeuft, fehler) = (HashMap::new(), HashMap::new());
        let active = PathBuf::from("/anderswo/ggml-eigen.bin");
        let l = Lage { dir: Path::new("/m"), active: &active, gpu_mb: None, laeuft: &laeuft, geprueft: None, fehler: &fehler, frage: None };
        let karten = baue(&c, &states, &[], &l);
        let (z, k) = karten.last().unwrap();
        assert_eq!(*z, Ziel::Eigen(active.clone()));
        assert_eq!(k.zustand, "aktiv");
        assert!(!k.fehler.is_empty());
        // the missing VAD is offered
        assert!(karten.iter().any(|(z, _)| *z == Ziel::Katalog("silero-vad".into())));
    }

    #[test]
    fn the_suggestion_follows_the_graphics_card() {
        let c = nm::Catalog::builtin();
        let id = |gpu| empfehlung(&c, gpu).map(|m| m.id.as_str());
        assert_eq!(id(Some(8192)), Some("whisper-turbo-q8"), "the catalog's standard fits an 8 GB card");
        assert_eq!(id(Some(2048)), Some("whisper-small"), "turbo q8 (≈1,3 GB) plus the desktop does not fit 2 GB");
        assert_eq!(id(None), Some("parakeet-v3-int8"), "no usable card: Parakeet on the processor");
        assert_eq!(id(Some(512)), Some("parakeet-v3-int8"), "nothing fits: the processor too");
        let mut ohne = c.clone();
        ohne.models.retain(|m| m.id != "parakeet-v3-int8");
        assert_eq!(empfehlung(&ohne, None).map(|m| m.id.as_str()), Some("whisper-small"), "without Parakeet: the smallest");
        let leer = nm::Catalog::default();
        assert!(empfehlung(&leer, Some(8192)).is_none());
    }

    #[test]
    fn engine_line_only_when_needed() {
        let c = nm::Catalog::builtin();
        let dir = Path::new("/m");
        let parakeet = c.get("parakeet-v3-int8").unwrap();
        // the catalog knows the engine of its own paths: no engine line
        assert_eq!(engine_eintrag(&c, dir, &parakeet.path_in(dir), &nm::Engine::Parakeet), None);
        // a path nothing can tell apart needs it
        assert_eq!(engine_eintrag(&c, dir, Path::new("/m/fremd"), &nm::Engine::Canary), Some("canary"));
    }

    #[test]
    fn fassung_names_its_model() {
        let c = nm::Catalog::builtin();
        let dir = Path::new("/m");
        assert_eq!(modell_anzeige(&c, dir, "parakeet-v3-int8"), ("parakeet v3".into(), Some(nm::Engine::Parakeet)));
        let (name, e) = modell_anzeige(&c, dir, "ggml-large-v3-turbo-q8_0");
        assert_eq!((e, name.is_empty()), (Some(nm::Engine::Whisper), false));
        assert_eq!(modell_anzeige(&c, dir, "ggml-eigen"), ("eigen".into(), Some(nm::Engine::Whisper)));
        assert_eq!(modell_anzeige(&c, dir, "irgendwas"), ("irgendwas".into(), None));
    }

    #[test]
    fn choosable_models_are_installed_speech_models() {
        let d = std::env::temp_dir().join(format!("nv-ui-waehlbar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("eigen-parakeet")).unwrap();
        let mut c = nm::Catalog::builtin();
        for m in &mut c.models {
            for f in &mut m.files {
                f.size = 1;
            }
        }
        for f in &c.get("parakeet-v3-int8").unwrap().files {
            let p = c.get("parakeet-v3-int8").unwrap().file_path(&d, f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"x").unwrap();
        }
        // the VAD is installed too but is no speech model
        let vad = c.get("silero-vad").unwrap();
        std::fs::write(vad.file_path(&d, &vad.files[0]), b"x").unwrap();
        for f in ["encoder-model.onnx", "decoder_joint-model.onnx", "vocab.txt"] {
            std::fs::write(d.join("eigen-parakeet").join(f), b"x").unwrap();
        }
        let w = waehlbar(&c, &d);
        assert_eq!(w[0], ("parakeet v3".to_string(), "parakeet-v3-int8".to_string()));
        assert_eq!(w.len(), 2, "{w:?}");
        assert_eq!(w[1].1, d.join("eigen-parakeet").to_string_lossy());
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn rate_and_time_left() {
        assert_eq!(tempo(10 << 20, Duration::from_millis(500), 1 << 30), "", "too early to say");
        assert_eq!(tempo(25 << 20, Duration::from_secs(2), 100 << 20), "12 MB/s · 0:08 left");
        assert_eq!(tempo(4 << 20, Duration::from_secs(1), 3 << 30), "4.0 MB/s · 12:48 left");
        assert_eq!(tempo(1 << 20, Duration::from_secs(1), 4 << 30), "1.0 MB/s · 1:08:16 left");
    }

    #[test]
    fn sizes() {
        assert_eq!(groesse(885_098), "0.8 MB");
        assert_eq!(groesse(1_624_555_275), "1.5 GB");
        assert_eq!(groesse(2_889_280_010), "2.7 GB");
    }
}
