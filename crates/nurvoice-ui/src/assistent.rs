//! The setup assistant: what NurVoice does and where things are,
//! then speech model, microphone, keyboard access (only when the service
//! may not read the keyboard), shortcuts, AI notes (opt-in), a first
//! probe and a summary with the one question whether to look for new
//! versions. Every step has ZURÜCK, WEITER and ÜBERSPRINGEN;
//! ABBRECHEN works on every step.
//!
//! It works on a copy of the config (`Ablauf::entwurf`) and writes it only
//! on FERTIG, together with the marker `setup_done`; ABBRECHEN leaves the
//! file as it was. One exception: the daemon transcribes with the model it
//! was started with, so a probe with a newly chosen model first writes the
//! draft and restarts the daemon. ABBRECHEN then writes the old file back,
//! byte for byte, and restarts it again.
//!
//! AI notes stay off unless the AI step is answered with JA; the form there
//! is the settings' `KiEinrichtung` (ki.rs), switched with `ki::vormerken`,
//! so nothing reaches a provider before JA.

use std::cell::RefCell;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use nurvoice_base::ai::AiConfig;
use nurvoice_base::chord::Target;
use nurvoice_base::i18n::{tr, trf};
use nurvoice_models as nm;
use slint::{ComponentHandle, ModelRc, Timer, VecModel};

use crate::dienst::DIENST;
use crate::settings::{self, Settings};
use crate::{AppWindow, Assistent, Ki, Posten, Rechte, UI_STATE, kuerzel, ki, modelle, update};

/// Top-level key in config.toml: set by FERTIG, the assistant then no longer
/// opens by itself. The daemon ignores it.
pub const MERKER: &str = "setup_done";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Schritt {
    Willkommen,
    Bereiche,
    Modell,
    Mikrofon,
    Tastatur,
    Kuerzel,
    Ki,
    Probe,
    Fertig,
}

impl Schritt {
    const ALLE: [Schritt; 9] = [
        Schritt::Willkommen,
        Schritt::Bereiche,
        Schritt::Modell,
        Schritt::Mikrofon,
        Schritt::Tastatur,
        Schritt::Kuerzel,
        Schritt::Ki,
        Schritt::Probe,
        Schritt::Fertig,
    ];

    /// The name ui/assistent.slint switches on.
    pub fn name(self) -> &'static str {
        match self {
            Schritt::Willkommen => "willkommen",
            Schritt::Bereiche => "bereiche",
            Schritt::Modell => "modell",
            Schritt::Mikrofon => "mikrofon",
            Schritt::Tastatur => "tastatur",
            Schritt::Kuerzel => "kuerzel",
            Schritt::Ki => "ki",
            Schritt::Probe => "probe",
            Schritt::Fertig => "fertig",
        }
    }

    pub fn aus_name(name: &str) -> Option<Self> {
        Self::ALLE.into_iter().find(|s| s.name() == name)
    }

    /// The config keys a step changes; ÜBERSPRINGEN puts them back.
    fn schluessel(self) -> &'static [&'static str] {
        match self {
            Schritt::Modell => &["model"],
            Schritt::Mikrofon => &["mic", "mic_gain_db", "mic_denoise"],
            Schritt::Kuerzel => &["hotkey_snippet", "hotkey_memo", "hotkey_meeting"],
            _ => &[],
        }
    }

    fn erklaerung(self) -> bool {
        matches!(self, Schritt::Willkommen | Schritt::Bereiche)
    }
}

/// Whether the assistant opens by itself on start: nobody finished it yet,
/// and the configured model is not on disk in a form the service can use.
/// An installation from before the assistant (a model that is there) counts
/// as set up.
pub fn noetig(cfg: &Settings, modell_passt: impl Fn(&Path) -> bool) -> bool {
    !cfg.bool(MERKER, false) && !modell_passt(Path::new(&cfg.model()))
}

/// A model file or directory the service can transcribe with today. A
/// catalog model counts only when every file of it is there, not after a
/// download stopped half way.
pub fn modell_passt(catalog: &nm::Catalog, dir: &Path, model: &Path) -> bool {
    if !model.exists() || !nm::engine_of(catalog, dir, model).is_some_and(|e| e.daemon_supports()) {
        return false;
    }
    match catalog.models.iter().find(|m| m.path_in(dir) == model) {
        Some(m) => nm::state(m, dir) == nm::State::Installed,
        None => true,
    }
}

/// Where the assistant stands and what it would write.
pub struct Ablauf {
    pub schritte: Vec<Schritt>,
    i: usize,
    /// The config as it was when the assistant opened.
    pub original: Settings,
    pub entwurf: Settings,
    /// The selected answer to the AI question; NEIN unless AI notes are
    /// already on (a second run keeps an earlier JA).
    pub ki_wahl: bool,
    /// The answer WEITER took on the AI step; None (not answered, or
    /// skipped) leaves `[ai]` as it is.
    pub ki: Option<bool>,
    pub uebersprungen: Vec<Schritt>,
    /// The last step asks whether to look for new versions; not for an
    /// installation from a package, which the system updates.
    pub update_frage: bool,
    /// The answer selected there; NEIN unless the check is on already.
    pub update_wahl: bool,
}

impl Ablauf {
    /// `modell_da`: the configured model is usable already, so the model
    /// step is left out. `tastatur`: the service may not read the keyboard,
    /// so the keyboard step comes in.
    pub fn neu(cfg: Settings, modell_da: bool, tastatur: bool) -> Self {
        let schritte = Schritt::ALLE
            .into_iter()
            .filter(|s| match s {
                Schritt::Modell => !modell_da,
                Schritt::Tastatur => tastatur,
                _ => true,
            })
            .collect();
        let ki_wahl = cfg.ai().active();
        let update_wahl = cfg.bool(update::SCHLUESSEL, false);
        let mut a = Self {
            schritte,
            i: 0,
            entwurf: cfg.clone(),
            original: cfg,
            ki_wahl,
            ki: None,
            uebersprungen: vec![],
            update_frage: !update::paketinstallation(),
            update_wahl,
        };
        a.erkennung_vorbelegen();
        a
    }

    pub fn schritt(&self) -> Schritt {
        self.schritte[self.i]
    }
    pub fn nr(&self) -> usize {
        self.i
    }
    pub fn letzter(&self) -> bool {
        self.i + 1 == self.schritte.len()
    }
    pub fn ueberspringbar(&self) -> bool {
        self.schritt() != Schritt::Fertig
    }

    /// Jumps to a step (screenshots); false if the run has no such step.
    pub fn springen(&mut self, s: Schritt) -> bool {
        match self.schritte.iter().position(|x| *x == s) {
            Some(i) => {
                self.i = i;
                true
            }
            None => false,
        }
    }

    /// WEITER: takes what the step shows. On the last step it stays; FERTIG
    /// itself is the caller's (it saves).
    pub fn weiter(&mut self) {
        let s = self.schritt();
        if s == Schritt::Ki {
            self.ki = Some(self.ki_wahl);
        }
        self.uebersprungen.retain(|x| *x != s);
        if !self.letzter() {
            self.i += 1;
        }
    }

    pub fn zurueck(&mut self) {
        self.i = self.i.saturating_sub(1);
    }

    /// ÜBERSPRINGEN: the explanation as a whole; any other step leaves its
    /// settings as they were before the assistant.
    pub fn ueberspringen(&mut self) {
        let s = self.schritt();
        if s == Schritt::Fertig {
            return;
        }
        if s.erklaerung() {
            while self.schritt().erklaerung() && !self.letzter() {
                self.i += 1;
            }
            return;
        }
        for k in s.schluessel() {
            self.entwurf.uebernehmen(&self.original, k);
        }
        if s == Schritt::Ki {
            self.ki = None;
            self.ki_wahl = self.original.ai().active();
        }
        if !self.uebersprungen.contains(&s) {
            self.uebersprungen.push(s);
        }
        if !self.letzter() {
            self.i += 1;
        }
    }

    /// The entry of the interface language row (`crate::OBERFLAECHE`) the
    /// draft has: system unless a language is set.
    pub fn oberflaeche(&self) -> usize {
        let ui = self.entwurf.ui_language().unwrap_or_else(|| nurvoice_base::i18n::SYSTEM.into());
        crate::OBERFLAECHE.iter().position(|k| *k == ui).unwrap_or(0)
    }

    /// The interface language row: `ui_language` into the draft, and the
    /// recognition language with it when the config has none of its own.
    pub fn oberflaeche_waehlen(&mut self, code: &str) {
        self.entwurf.set_str("ui_language", code);
        self.erkennung_vorbelegen();
    }

    /// A config without `language` recognizes the system language. When the
    /// interface is set to a language of its own, that is the better guess:
    /// whoever picks German in the app speaks German. A `language` the
    /// config had before the assistant is never changed.
    fn erkennung_vorbelegen(&mut self) {
        if self.original.doc_has("language") {
            return;
        }
        match self.entwurf.ui_language().filter(|c| !c.eq_ignore_ascii_case(nurvoice_base::i18n::SYSTEM)) {
            Some(c) => self.entwurf.set_str("language", &c),
            None => self.entwurf.remove("language"),
        }
    }

    /// The probe needs the draft in the config first when the running
    /// daemon has another model than the draft.
    pub fn probe_braucht_neustart(&self, dienst_modell: &str) -> bool {
        self.entwurf.model() != dienst_modell
    }

    /// The `[ai]` section FERTIG writes, None to leave it as it is. `form`
    /// is the config from the AI form, needed after JA. NEIN switches off
    /// AI notes that were on; it never writes a provider.
    pub fn ki_ergebnis(&self, form: Option<AiConfig>) -> Option<AiConfig> {
        match self.ki {
            Some(true) => form.map(|c| AiConfig { enabled: true, ..c }),
            Some(false) => {
                let c = self.original.ai();
                c.enabled.then_some(AiConfig { enabled: false, ..c })
            }
            None => None,
        }
    }

    /// The config FERTIG writes: the draft, the AI section, the update
    /// answer, the marker. Only JA writes `update_check`; NEIN removes an
    /// earlier JA and leaves a config without the key as it is.
    pub fn ergebnis(&self, ki: Option<&AiConfig>) -> Settings {
        let mut c = self.entwurf.clone();
        if let Some(ai) = ki {
            c.set_ai(ai);
        }
        if self.update_frage {
            if self.update_wahl {
                c.set_bool(update::SCHLUESSEL, true);
            } else if c.doc_has(update::SCHLUESSEL) {
                c.remove(update::SCHLUESSEL);
            }
        }
        c.set_bool(MERKER, true);
        c
    }
}

// ------------------------------------------------------------------ binding

/// The assistant while it is open.
struct Lauf {
    ablauf: Ablauf,
    /// config.toml as it was on opening; None when there was none
    datei: Option<String>,
    /// the model the daemon runs with (changes after a probe restart)
    dienst_modell: String,
    /// the draft was written for the probe and has to go back on ABBRECHEN
    vorlaeufig: bool,
    /// (node name, label); the first is the system default
    mics: Vec<(String, String)>,
    /// the service's microphones `mics` was made from
    dienst_mics: Vec<(String, String)>,
    gpu: Option<settings::Gpu>,
    empfohlen: Option<nm::Model>,
    /// downloads started here; ABBRECHEN stops them
    geladen: Vec<String>,
    fang: u32,
    /// set while FERTIG stores the key and the config
    speichert: bool,
}

thread_local! {
    static LAUF: RefCell<Option<Lauf>> = const { RefCell::new(None) };
}

fn mit_lauf<T>(f: impl FnOnce(&mut Lauf) -> T) -> Option<T> {
    LAUF.with(|l| l.borrow_mut().as_mut().map(f))
}

fn geteilt() -> Option<crate::Geteilt> {
    UI_STATE.with(|u| u.borrow().clone())
}

fn strings(v: Vec<String>) -> ModelRc<slint::SharedString> {
    crate::strings(v)
}

/// The usable models' catalog and directory, as the cards see them.
fn modell_lage() -> (nm::Catalog, std::path::PathBuf) {
    match geteilt() {
        Some((es, _)) => {
            let e = es.borrow();
            (e.modelle.catalog.clone(), e.modelle.dir.clone())
        }
        None => (nm::Catalog::load().0, nm::models_dir()),
    }
}

/// Whether the assistant should open when the app starts.
pub fn beim_start() -> bool {
    match std::env::var("NV_ASSISTENT").as_deref() {
        Ok("nie") => return false,
        Ok(_) => return true,
        Err(_) => {}
    }
    let (catalog, dir) = modell_lage();
    noetig(&Settings::load(), |p| modell_passt(&catalog, &dir, p))
}

fn modell_name(catalog: &nm::Catalog, dir: &Path, path: &str) -> String {
    let p = Path::new(path);
    catalog
        .models
        .iter()
        .find(|m| m.path_in(dir) == p)
        .map(|m| m.label.clone())
        .unwrap_or_else(|| p.file_stem().map(|s| s.to_string_lossy().trim_start_matches("ggml-").to_string()).unwrap_or_default())
}

fn mics_von(cfg: &Settings, dienst: &[(String, String)]) -> Vec<(String, String)> {
    let mic = cfg.mic();
    let mut v = vec![(String::new(), tr("SYSTEM DEFAULT").to_string())];
    v.extend(dienst.iter().map(|(n, d)| (n.clone(), d.to_uppercase())));
    if !mic.is_empty() && !v.iter().any(|(n, _)| *n == mic) {
        v.push((mic.clone(), trf("{mic} (NOT CONNECTED)", &[("mic", &mic.to_uppercase())])));
    }
    v
}

/// The window's model cards with the assistant's suggestion and choice.
fn karten(l: &Lauf) {
    let Some((es, _)) = geteilt() else { return };
    let mut e = es.borrow_mut();
    // the cards' hints compare with the graphics card, which the settings
    // only read when they open
    if e.gpu.is_none() {
        e.gpu = l.gpu.clone();
    }
    e.modelle.empfohlen = l.empfohlen.as_ref().map(|m| m.id.clone());
    e.modelle.entwurf = Some(l.ablauf.entwurf.model());
    crate::karten_neu(&mut e);
}

fn zusammenfassung(l: &Lauf) -> Vec<Posten> {
    let a = &l.ablauf;
    let (catalog, dir) = modell_lage();
    let c = &a.entwurf;
    let p = |titel: &str, wert: String| Posten { titel: titel.into(), wert: wert.into() };
    let modell = c.model();
    let mut modell_text = modell_name(&catalog, &dir, &modell);
    if !modell_passt(&catalog, &dir, Path::new(&modell)) {
        modell_text = trf("{model}, not downloaded yet", &[("model", &modell_text)]);
    } else if modell == a.original.model() {
        modell_text = trf("{model}, as before", &[("model", &modell_text)]);
    }
    let mic = l.mics.iter().find(|(n, _)| *n == c.mic()).map_or_else(|| c.mic(), |(_, d)| d.to_lowercase());
    let mut mic_text = mic;
    if c.mic_gain_db().round() != 0.0 {
        mic_text = format!("{mic_text}, {:+} db", c.mic_gain_db().round() as i32);
    }
    if c.mic_denoise() {
        mic_text = trf("{mic}, noise suppression", &[("mic", &mic_text)]);
    }
    let kuerzel_text = trf(
        "{default}snippet {snippet} · memo {memo} · conversation {conversation}",
        &[
            ("default", &if kuerzel::vorlage(c) == 0 { tr("default: ") } else { "" }),
            ("snippet", &kuerzel::text(c, Target::Snippet)),
            ("memo", &kuerzel::text(c, Target::Memo)),
            ("conversation", &kuerzel::text(c, Target::Meeting)),
        ],
    );
    let ki_text = match a.ki {
        Some(true) => {
            let anbieter = ki::anbieter_text();
            if anbieter.is_empty() { tr("on").to_string() } else { trf("on, via {provider}", &[("provider", &anbieter.to_lowercase())]) }
        }
        Some(false) => tr("off").into(),
        None if a.original.ai().active() => tr("on, as before").into(),
        None => tr("off").into(),
    };
    let system = nurvoice_platform::locale::system_language();
    let sprache_text = match nurvoice_base::lang::effective(c.language().as_deref(), system.as_deref(), None) {
        Some(code) => nurvoice_base::lang::name(&code).map_or(code.clone(), str::to_lowercase),
        None => tr("automatic").into(),
    };
    vec![
        p(tr("model"), modell_text),
        p(tr("recognition language"), sprache_text),
        p(tr("microphone"), mic_text),
        p(tr("shortcuts"), kuerzel_text),
        p(tr("ai for notes"), ki_text),
    ]
}

fn zeichnen(ui: &AppWindow, l: &Lauf) {
    let g = ui.global::<Assistent>();
    let a = &l.ablauf;
    let c = &a.entwurf;
    g.set_schritt(a.schritt().name().into());
    g.set_nr(a.nr() as i32);
    g.set_anzahl(a.schritte.len() as i32);
    g.set_letzter(a.letzter());
    g.set_ueberspringbar(a.ueberspringbar());
    g.set_snippet_kappen(strings(kuerzel::kappen(c, Target::Snippet)));
    g.set_memo_kappen(strings(kuerzel::kappen(c, Target::Memo)));
    g.set_gespraech_kappen(strings(kuerzel::kappen(c, Target::Meeting)));
    g.set_gesten(ModelRc::new(VecModel::from(kuerzel::gesten(c).to_vec())));
    g.set_standard(kuerzel::vorlage(c) == 0);
    let (catalog, dir) = modell_lage();
    g.set_gpu(
        match &l.gpu {
            Some(gpu) if gpu.nutzbar_mb(c.vulkan()).is_some() => {
                trf("graphics card: {name}, {memory}.", &[("name", &gpu.name), ("memory", &crate::zahl("gb", gpu.total_mb as f32 / 1024.0).to_lowercase())])
            }
            Some(gpu) => trf("graphics card: {name}. recognition runs on the processor.", &[("name", &gpu.name)]),
            None => tr("no graphics card found. recognition runs on the processor.").to_string(),
        }
        .into(),
    );
    let modell = c.model();
    // the cards show which one is chosen; only a missing model needs a word
    g.set_modell_hinweis(
        if modell_passt(&catalog, &dir, Path::new(&modell)) { "" } else { tr("no model downloaded yet.") }.into(),
    );
    g.set_mikros(strings(l.mics.iter().map(|(_, d)| d.clone()).collect()));
    g.set_mikro(l.mics.iter().position(|(n, _)| *n == c.mic()).unwrap_or(0) as i32);
    g.set_gain(c.mic_gain_db() as f32);
    g.set_entrauschen(c.mic_denoise());
    g.set_ki_wahl(i32::from(a.ki_wahl));
    g.set_update_frage(a.update_frage);
    g.set_update_wahl(i32::from(a.update_wahl));
    g.set_oberflaeche(a.oberflaeche() as i32);
    if a.schritt() == Schritt::Fertig {
        g.set_zusammenfassung(ModelRc::new(VecModel::from(zusammenfassung(l))));
    }
}

/// Opens the assistant on a fresh copy of the config.
pub fn oeffnen(ui: &AppWindow) {
    let cfg = Settings::load();
    let datei = std::fs::read_to_string(settings::config_path()).ok();
    let (catalog, dir) = modell_lage();
    let gpu = settings::gpu();
    let empfohlen = modelle::empfehlung(&catalog, gpu.as_ref().and_then(|g| g.nutzbar_mb(cfg.vulkan()))).cloned();
    let modell_da = modell_passt(&catalog, &dir, Path::new(&cfg.model()));
    let dienst_an = DIENST.erreichbar();
    let tastatur = dienst_an && crate::eigenes::rechte_fehlen(DIENST.status().ok().as_ref());
    let mut ablauf = Ablauf::neu(cfg, modell_da, tastatur);
    // a suggested model that is already there is the choice from the start
    if !modell_da
        && let Some(m) = &empfohlen
        && modell_passt(&catalog, &dir, &m.path_in(&dir))
    {
        ablauf.entwurf.set_str("model", &m.path_in(&dir).to_string_lossy());
    }
    let dienst_mics = if dienst_an { settings::microphones() } else { vec![] };
    let mics = mics_von(&ablauf.entwurf, &dienst_mics);
    let l = Lauf {
        dienst_modell: ablauf.original.model(),
        ablauf,
        datei,
        vorlaeufig: false,
        mics,
        dienst_mics,
        gpu,
        empfohlen,
        geladen: vec![],
        fang: 0,
        speichert: false,
    };
    // the AI form shows the saved state; only JA switches it on
    ki::laden(ui, l.ablauf.original.ai());
    if let Some((es, _)) = geteilt() {
        es.borrow().test_laeuft.store(false, Ordering::SeqCst);
    }
    ui.set_e_test("".into());
    let g = ui.global::<Assistent>();
    g.set_dienst_an(dienst_an);
    g.set_fehler("".into());
    g.set_faengt("".into());
    g.set_kuerzel_hinweis("".into());
    g.set_alle_modelle(false);
    g.set_probe_bereit(true);
    g.set_probe_hinweis("".into());
    karten(&l);
    zeichnen(ui, &l);
    LAUF.with(|x| *x.borrow_mut() = Some(l));
    ui.set_einstellungen_offen(false);
    g.set_offen(true);
}

/// Closes the assistant; `abgebrochen` puts the config file back as it was.
fn schliessen(ui: &AppWindow, abgebrochen: bool) {
    let Some(l) = LAUF.with(|x| x.borrow_mut().take()) else { return };
    if let Some((es, _)) = geteilt() {
        let mut e = es.borrow_mut();
        e.test_laeuft.store(false, Ordering::SeqCst);
        e.modelle.empfohlen = None;
        e.modelle.entwurf = None;
        if abgebrochen {
            for id in &l.geladen {
                if let Some(d) = e.modelle.laeuft.get(id) {
                    d.cancel.store(true, Ordering::SeqCst);
                }
            }
        }
    }
    ui.set_e_test("".into());
    if abgebrochen {
        if l.vorlaeufig {
            let p = settings::config_path();
            let r = match &l.datei {
                Some(t) => std::fs::write(&p, t),
                None => std::fs::remove_file(&p),
            };
            if let Err(e) = r {
                eprintln!("assistent: {} nicht zurückgeschrieben: {e}", p.display());
            }
            std::thread::spawn(settings::restart_service);
        }
        ki::laden(ui, Settings::load().ai());
    }
    if let Some((es, _)) = geteilt() {
        let mut e = es.borrow_mut();
        e.cfg = Settings::load();
        crate::karten_neu(&mut e);
        crate::kuerzel_zeigen(ui, &e.cfg);
    }
    // a language tried on the first step goes back with ABBRECHEN; FERTIG saved it
    let sprache = Settings::load().ui_language_code();
    if sprache != nurvoice_base::i18n::language() {
        crate::sprache_anwenden(&sprache);
        crate::texte_neu(ui);
    }
    ui.global::<Assistent>().set_offen(false);
    // the assistant had the keys; the list takes them back
    ui.invoke_liste_fokus();
}

/// Called when a download finished: a usable speech model becomes the
/// assistant's choice.
pub fn geladen(ui: &AppWindow, m: &nm::Model) {
    let (_, dir) = modell_lage();
    if m.role != nm::Role::Asr || !m.engine.daemon_supports() {
        return;
    }
    mit_lauf(|l| {
        l.ablauf.entwurf.set_str("model", &m.path_in(&dir).to_string_lossy());
        karten(l);
        zeichnen(ui, l);
    });
}

fn neu_zeichnen(ui: &AppWindow) {
    mit_lauf(|l| zeichnen(ui, l));
}

/// After the interface language changed: the texts made here and the cards.
pub fn texte_neu(ui: &AppWindow) {
    mit_lauf(|l| {
        l.mics = mics_von(&l.ablauf.original, &l.dienst_mics);
        karten(l);
        zeichnen(ui, l);
    });
}

/// The interface language row on the first step: switches the texts at once.
fn oberflaeche(ui: &AppWindow, i: usize) {
    let Some(code) = crate::OBERFLAECHE.get(i) else { return };
    let Some(sprache) = mit_lauf(|l| {
        l.ablauf.oberflaeche_waehlen(code);
        l.ablauf.entwurf.ui_language_code()
    }) else {
        return;
    };
    crate::sprache_anwenden(&sprache);
    crate::texte_neu(ui);
}

/// After a step change: no test result from the step before, no capture.
fn schritt_gewechselt(ui: &AppWindow) {
    crate::sound::spiel(nurvoice_base::sound::Sound::Step);
    if let Some((es, _)) = geteilt() {
        es.borrow().test_laeuft.store(false, Ordering::SeqCst);
    }
    ui.set_e_test("".into());
    let g = ui.global::<Assistent>();
    g.set_fehler("".into());
    g.set_faengt("".into());
    g.set_kuerzel_hinweis("".into());
    mit_lauf(|l| l.fang += 1);
}

fn weiter(ui: &AppWindow) {
    let Some((schritt, letzter, ki_ja)) = mit_lauf(|l| (l.ablauf.schritt(), l.ablauf.letzter(), l.ablauf.ki_wahl)) else { return };
    if letzter {
        return fertig(ui);
    }
    // JA needs a complete form before going on
    if schritt == Schritt::Ki && ki_ja && let Err(e) = ki::vorbereitet(ui) {
        ui.global::<Assistent>().set_fehler(trf("ai: {error}", &[("error", &e)]).into());
        return;
    }
    mit_lauf(|l| l.ablauf.weiter());
    schritt_gewechselt(ui);
    neu_zeichnen(ui);
}

/// FERTIG: the key into the keyring (in a thread, the keyring may ask to
/// be unlocked), then the config with the marker, then the daemon restarts.
fn fertig(ui: &AppWindow) {
    if mit_lauf(|l| std::mem::replace(&mut l.speichert, true)).unwrap_or(true) {
        return;
    }
    let ki_ja = mit_lauf(|l| l.ablauf.ki == Some(true)).unwrap_or(false);
    let (form, ablage) = if ki_ja {
        match ki::vorbereitet(ui) {
            Ok((c, k)) => (Some(c), k),
            Err(e) => {
                mit_lauf(|l| l.speichert = false);
                ui.global::<Assistent>().set_fehler(trf("ai: {error}", &[("error", &e)]).into());
                return;
            }
        }
    } else {
        (None, None)
    };
    let Some(cfg) = mit_lauf(|l| {
        let ai = l.ablauf.ki_ergebnis(form);
        l.ablauf.ergebnis(ai.as_ref())
    }) else {
        return;
    };
    let Some((name, key)) = ablage else { return speichern(ui, cfg) };
    ui.global::<Assistent>().set_fehler("".into());
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let r = nurvoice_ai::secret::set(&name, &key).map_err(|e| e.to_string());
        drop(key);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            match r {
                Ok(()) => speichern(&ui, cfg),
                Err(e) => {
                    mit_lauf(|l| l.speichert = false);
                    ui.global::<Assistent>().set_fehler(trf("could not save the key: {error}", &[("error", &e)]).into());
                }
            }
        });
    });
}

fn speichern(ui: &AppWindow, cfg: Settings) {
    let Some((es, st)) = geteilt() else { return };
    if let Err(e) = cfg.save() {
        mit_lauf(|l| l.speichert = false);
        ui.global::<Assistent>().set_fehler(trf("not saved: {error}", &[("error", &e)]).into());
        return;
    }
    ki::laden(ui, cfg.ai());
    es.borrow_mut().cfg = cfg;
    crate::sound::spiel(nurvoice_base::sound::Sound::Saved);
    schliessen(ui, false);
    crate::neustart_planen(ui, &es, &st, 700);
    crate::toast(ui, &st.borrow(), tr("set up."));
}

/// A change of a shortcut row of the draft; the reason under the rows if it
/// does not fit.
fn kuerzel_aendern(ui: &AppWindow, aendern: impl FnOnce(&mut Settings) -> Result<(), String>) {
    let r = mit_lauf(|l| aendern(&mut l.ablauf.entwurf));
    ui.global::<Assistent>().set_kuerzel_hinweis(match r {
        Some(Err(h)) => h.into(),
        _ => "".into(),
    });
    neu_zeichnen(ui);
}

fn kuerzel_fangen(ui: &AppWindow, welches: &str) {
    if welches == "meeting-aus" {
        return kuerzel_aendern(ui, |c| kuerzel::setzen(c, Target::Meeting, None));
    }
    let Some(t) = kuerzel::ziel(welches) else { return };
    let g = ui.global::<Assistent>();
    if !DIENST.erreichbar() {
        g.set_kuerzel_hinweis(tr("the service is not running.").into());
        return;
    }
    let Some(fang) = mit_lauf(|l| {
        l.fang += 1;
        l.fang
    }) else {
        return;
    };
    g.set_faengt(welches.into());
    g.set_kuerzel_hinweis(tr("esc cancels.").into());
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let got = DIENST.kuerzel_fangen(20).ok();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            let hinweis = mit_lauf(|l| {
                if l.fang != fang {
                    return None;
                }
                Some(match got.as_deref() {
                    None => tr("the service did not answer.").to_string(),
                    Some("") => String::new(),
                    Some(c) => kuerzel::fangen(&mut l.ablauf.entwurf, t, c).err().unwrap_or_default(),
                })
            })
            .flatten();
            let Some(hinweis) = hinweis else { return };
            let g = ui.global::<Assistent>();
            g.set_faengt("".into());
            g.set_kuerzel_hinweis(hinweis.into());
            neu_zeichnen(&ui);
        });
    });
}

fn test_starten(ui: &AppWindow) {
    let Some((es, st)) = geteilt() else { return };
    let Some((mic, gain, entrauscht)) = mit_lauf(|l| {
        let c = &l.ablauf.entwurf;
        (c.mic(), c.mic_gain_db(), c.mic_denoise())
    }) else {
        return;
    };
    crate::test_starten(ui, &es, &st, mic, gain, entrauscht);
}

/// The probe is a microphone test with the draft's values. With another
/// model than the daemon runs, the draft goes into the config first and
/// the daemon restarts; ABBRECHEN undoes that.
fn probe(ui: &AppWindow) {
    let Some(braucht) = mit_lauf(|l| l.ablauf.probe_braucht_neustart(&l.dienst_modell)) else { return };
    if !braucht {
        return test_starten(ui);
    }
    let gespeichert = mit_lauf(|l| {
        l.ablauf.entwurf.save().map(|_| {
            l.vorlaeufig = true;
            l.dienst_modell = l.ablauf.entwurf.model();
        })
    });
    let g = ui.global::<Assistent>();
    if let Some(Err(e)) = gespeichert {
        g.set_probe_hinweis(trf("could not set the new model: {error}", &[("error", &e)]).into());
        return;
    }
    g.set_probe_bereit(false);
    g.set_probe_hinweis(tr("the service restarts with the chosen model …").into());
    let w = ui.as_weak();
    std::thread::spawn(move || {
        settings::restart_service();
        let t0 = Instant::now();
        // the restarted daemon answers once its socket is up again
        std::thread::sleep(Duration::from_millis(300));
        while !DIENST.erreichbar() && t0.elapsed() < Duration::from_secs(15) {
            std::thread::sleep(Duration::from_millis(200));
        }
        let an = DIENST.erreichbar();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<Assistent>();
            g.set_probe_bereit(true);
            g.set_dienst_an(an);
            if an {
                g.set_probe_hinweis(tr("runs with the chosen model for now, until DONE.").into());
                test_starten(&ui);
            } else {
                g.set_probe_hinweis(tr("the service does not start. journalctl --user -u nurvoiced shows why.").into());
            }
        });
    });
}

/// Binds the callbacks of the global `Assistent` once.
pub fn verbinden(ui: &AppWindow) {
    let g = ui.global::<Assistent>();
    let w = ui.as_weak();
    g.on_oeffnen({
        let w = w.clone();
        move || oeffnen(&w.unwrap())
    });
    g.on_weiter({
        let w = w.clone();
        move || weiter(&w.unwrap())
    });
    g.on_oberflaeche_waehlen({
        let w = w.clone();
        move |i| oberflaeche(&w.unwrap(), i.max(0) as usize)
    });
    g.on_zurueck({
        let w = w.clone();
        move || {
            let ui = w.unwrap();
            mit_lauf(|l| l.ablauf.zurueck());
            schritt_gewechselt(&ui);
            neu_zeichnen(&ui);
        }
    });
    g.on_ueberspringen({
        let w = w.clone();
        move || {
            let ui = w.unwrap();
            // skipping the AI step goes back to what was saved, the form too
            let ki_wahl = mit_lauf(|l| {
                let s = l.ablauf.schritt();
                l.ablauf.ueberspringen();
                if s == Schritt::Modell {
                    karten(l);
                }
                (s == Schritt::Ki).then_some(l.ablauf.ki_wahl)
            })
            .flatten();
            if let Some(an) = ki_wahl {
                ki::vormerken(&ui, an);
            }
            schritt_gewechselt(&ui);
            neu_zeichnen(&ui);
        }
    });
    g.on_abbrechen({
        let w = w.clone();
        move || schliessen(&w.unwrap(), true)
    });
    g.on_modell({
        let w = w.clone();
        move |aktion, i| {
            let ui = w.unwrap();
            let Some((es, st)) = geteilt() else { return };
            let ziel = es.borrow().modelle.ziele.get(i.max(0) as usize).cloned();
            let Some(ziel) = ziel else { return };
            match aktion.as_str() {
                "verwenden" => {
                    let (catalog, dir) = modell_lage();
                    let path = match &ziel {
                        modelle::Ziel::Katalog(id) => catalog.get(id).filter(|m| m.role == nm::Role::Asr).map(|m| m.path_in(&dir)),
                        modelle::Ziel::Eigen(p) => Some(p.clone()),
                    };
                    let Some(path) = path.filter(|p| modell_passt(&catalog, &dir, p)) else { return };
                    mit_lauf(|l| {
                        l.ablauf.entwurf.set_str("model", &path.to_string_lossy());
                        karten(l);
                        zeichnen(&ui, l);
                    });
                }
                "laden" => {
                    if let modelle::Ziel::Katalog(id) = &ziel {
                        mit_lauf(|l| l.geladen.push(id.clone()));
                    }
                    crate::modell_aktion(&ui, &es, &st, "laden", i.max(0) as usize);
                    // the voice activity model belongs to every Whisper model; it is small
                    let vad = {
                        let e = es.borrow();
                        e.modelle.ziele.iter().position(|z| {
                            matches!(z, modelle::Ziel::Katalog(id) if e.modelle.catalog.get(id).is_some_and(|m| m.role == nm::Role::Vad))
                        })
                    };
                    if let Some(v) = vad {
                        let id = match &es.borrow().modelle.ziele[v] {
                            modelle::Ziel::Katalog(id) => id.clone(),
                            modelle::Ziel::Eigen(_) => unreachable!("matched a catalog entry above"),
                        };
                        mit_lauf(|l| l.geladen.push(id));
                        crate::modell_aktion(&ui, &es, &st, "laden", v);
                    }
                }
                "abbrechen" => crate::modell_aktion(&ui, &es, &st, "abbrechen", i.max(0) as usize),
                _ => {}
            }
        }
    });
    g.on_mikro_waehlen({
        let w = w.clone();
        move |i| {
            let ui = w.unwrap();
            mit_lauf(|l| {
                match l.mics.get(i.max(0) as usize).map(|(n, _)| n.clone()) {
                    Some(n) if n.is_empty() => l.ablauf.entwurf.remove("mic"),
                    Some(n) => l.ablauf.entwurf.set_str("mic", &n),
                    None => {}
                }
                zeichnen(&ui, l);
            });
        }
    });
    g.on_gain_gesetzt({
        let w = w.clone();
        move |v| {
            let ui = w.unwrap();
            mit_lauf(|l| {
                if v.round() == 0.0 {
                    l.ablauf.entwurf.remove("mic_gain_db");
                } else {
                    l.ablauf.entwurf.set_float("mic_gain_db", v.round() as f64);
                }
                zeichnen(&ui, l);
            });
        }
    });
    g.on_entrauschen_schalten({
        let w = w.clone();
        move || {
            let ui = w.unwrap();
            mit_lauf(|l| {
                let an = !l.ablauf.entwurf.mic_denoise();
                l.ablauf.entwurf.set_bool("mic_denoise", an);
                zeichnen(&ui, l);
            });
        }
    });
    g.on_test_start({
        let w = w.clone();
        move || test_starten(&w.unwrap())
    });
    g.on_test_stop(|| {
        if let Some((es, _)) = geteilt() {
            es.borrow().test_laeuft.store(false, Ordering::SeqCst);
        }
    });
    g.on_geste({
        let w = ui.as_weak();
        move |welches, i| {
            let Some(t) = kuerzel::ziel(&welches) else { return };
            kuerzel_aendern(&w.unwrap(), |c| kuerzel::geste(c, t, i));
        }
    });
    g.on_kuerzel({
        let w = w.clone();
        move |welches| kuerzel_fangen(&w.unwrap(), &welches)
    });
    g.on_kuerzel_standard({
        let w = w.clone();
        move || {
            let ui = w.unwrap();
            mit_lauf(|l| kuerzel::anwenden(&mut l.ablauf.entwurf, &kuerzel::VORLAGEN[0]));
            ui.global::<Assistent>().set_kuerzel_hinweis("".into());
            neu_zeichnen(&ui);
        }
    });
    g.on_ki_waehlen({
        let w = w.clone();
        move |i| {
            let ui = w.unwrap();
            let ja = i == 1;
            mit_lauf(|l| l.ablauf.ki_wahl = ja);
            ui.global::<Assistent>().set_fehler("".into());
            ki::vormerken(&ui, ja);
            neu_zeichnen(&ui);
        }
    });
    g.on_update_waehlen({
        let w = w.clone();
        move |i| {
            mit_lauf(|l| l.ablauf.update_wahl = i == 1);
            neu_zeichnen(&w.unwrap());
        }
    });
    g.on_probe_start({
        let w = w.clone();
        move || probe(&w.unwrap())
    });
    hilfen(ui);
}

/// Screenshot aids: NV_ASSISTENT=<schritt> opens the assistant on that step;
/// NV_ASSISTENT_TUN=a,b,… then clicks through it, one action every
/// 350 ms (weiter, zurueck, ueberspringen, abbrechen, ja, nein, laden,
/// alle, test, probe, einrichten, update-ja, update-nein, ki-testen, ki-modelle, vorlage=<n>, ki-art=<n>,
/// ki-url=<url>, fang=<zeile>, sprache=<n> (interface row), warte = one
/// second);
/// NV_ASSISTENT_STOPP=<ms> ends a running test after that long.
/// A release build only walks through the pages and answers the update
/// question (`in_release`); everything that does something is for the
/// tests of a debug build.
fn hilfen(ui: &AppWindow) {
    let Ok(start) = std::env::var("NV_ASSISTENT") else { return };
    if start == "nie" {
        return;
    }
    let schritte: Vec<String> = std::env::var("NV_ASSISTENT_TUN").unwrap_or_default().split(',').filter(|s| !s.is_empty()).map(String::from).collect();
    let stopp = std::env::var("NV_ASSISTENT_STOPP").ok().and_then(|s| s.parse::<u64>().ok());
    let w = ui.as_weak();
    Timer::single_shot(Duration::from_millis(400), move || {
        let Some(ui) = w.upgrade() else { return };
        if !ui.global::<Assistent>().get_offen() {
            oeffnen(&ui);
        }
        if let Some(s) = Schritt::aus_name(&start) {
            mit_lauf(|l| l.ablauf.springen(s));
            neu_zeichnen(&ui);
        }
        tun(ui.as_weak(), schritte, 0, stopp);
    });
}

/// The actions of `NV_ASSISTENT_TUN` a release build takes.
fn in_release(was: &str) -> bool {
    matches!(was, "weiter" | "zurueck" | "ueberspringen" | "abbrechen" | "update-ja" | "update-nein" | "warte")
}

fn tun(w: slint::Weak<AppWindow>, schritte: Vec<String>, i: usize, stopp: Option<u64>) {
    let Some(was) = schritte.get(i).cloned() else { return };
    let Some(ui) = w.upgrade() else { return };
    let g = ui.global::<Assistent>();
    match was.as_str() {
        // SET UP (asks for root), downloads, the AI address and its test,
        // the microphone, a captured shortcut: not from the environment of
        // a program people install
        _ if !cfg!(debug_assertions) && !in_release(&was) => eprintln!("NV_ASSISTENT_TUN: {was} only in a debug build"),
        "weiter" => g.invoke_weiter(),
        "zurueck" => g.invoke_zurueck(),
        "ueberspringen" => g.invoke_ueberspringen(),
        "abbrechen" => g.invoke_abbrechen(),
        "ja" => g.invoke_ki_waehlen(1),
        "nein" => g.invoke_ki_waehlen(0),
        "update-ja" => g.invoke_update_waehlen(1),
        "update-nein" => g.invoke_update_waehlen(0),
        "alle" => g.set_alle_modelle(true),
        "ki-testen" => ui.global::<Ki>().invoke_testen(),
        "einrichten" => ui.global::<Rechte>().invoke_einrichten(),
        "ki-modelle" => ui.global::<Ki>().invoke_modelle_laden(),
        "laden" => {
            let idx = geteilt().and_then(|(es, _)| {
                let e = es.borrow();
                let id = e.modelle.empfohlen.clone()?;
                e.modelle.ziele.iter().position(|z| *z == modelle::Ziel::Katalog(id.clone()))
            });
            if let Some(i) = idx {
                g.invoke_modell("laden".into(), i as i32);
            }
        }
        "test" | "probe" => {
            if was == "test" { g.invoke_test_start() } else { g.invoke_probe_start() }
            if let Some(ms) = stopp {
                Timer::single_shot(Duration::from_millis(ms), || {
                    if let Some((es, _)) = geteilt() {
                        es.borrow().test_laeuft.store(false, Ordering::SeqCst);
                    }
                });
            }
        }
        v if v.starts_with("vorlage=") => {
            if let Ok(n) = v["vorlage=".len()..].parse::<i32>() {
                ui.global::<Ki>().invoke_vorlage_waehlen(n);
            }
        }
        v if v.starts_with("ki-art=") => {
            if let Ok(n) = v["ki-art=".len()..].parse::<i32>() {
                ui.global::<Ki>().invoke_art_waehlen(n);
            }
        }
        v if v.starts_with("ki-url=") => {
            let k = ui.global::<Ki>();
            k.set_url(v["ki-url=".len()..].into());
            k.invoke_bearbeitet();
        }
        v if v.starts_with("fang=") => g.invoke_kuerzel(v["fang=".len()..].into()),
        v if v.starts_with("sprache=") => {
            if let Ok(n) = v["sprache=".len()..].parse::<i32>() {
                g.invoke_oberflaeche_waehlen(n);
            }
        }
        _ => {}
    }
    let pause = if was == "warte" { 1000 } else { 350 };
    Timer::single_shot(Duration::from_millis(pause), move || tun(w, schritte, i + 1, stopp));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_build_clicks_only_through_the_pages() {
        for was in ["weiter", "zurueck", "update-ja", "update-nein", "warte"] {
            assert!(in_release(was), "{was}");
        }
        for was in ["einrichten", "laden", "alle", "ja", "ki-testen", "ki-modelle", "test", "probe", "vorlage=1", "ki-art=2", "ki-url=http://x.example", "fang=1", "sprache=1"] {
            assert!(!in_release(was), "{was}");
        }
    }

    fn cfg(t: &str) -> Settings {
        Settings::from_str(t)
    }

    #[test]
    fn the_interface_language_brings_the_recognition_language_along() {
        // a fresh config: the choice sets both, SYSTEM leaves both to the system
        let mut a = Ablauf::neu(cfg(""), true, false);
        assert_eq!(a.oberflaeche(), 0);
        assert!(!a.entwurf.doc_has("language"));
        a.oberflaeche_waehlen("de");
        assert_eq!((a.oberflaeche(), a.entwurf.language().as_deref()), (2, Some("de")));
        a.oberflaeche_waehlen("en");
        assert_eq!(a.entwurf.language().as_deref(), Some("en"));
        a.oberflaeche_waehlen("system");
        assert_eq!((a.oberflaeche(), a.entwurf.language()), (0, None));
        // an interface language set before: the recognition follows it from the start
        let a = Ablauf::neu(cfg("ui_language = \"de\"\n"), true, false);
        assert_eq!(a.entwurf.language().as_deref(), Some("de"));
        // an own recognition language is never touched
        let mut a = Ablauf::neu(cfg("ui_language = \"de\"\nlanguage = \"auto\"\n"), true, false);
        a.oberflaeche_waehlen("en");
        assert_eq!((a.entwurf.ui_language().as_deref(), a.entwurf.language().as_deref()), (Some("en"), Some("auto")));
        assert_eq!(a.original.text(), "ui_language = \"de\"\nlanguage = \"auto\"\n");
    }

    #[test]
    fn it_comes_on_a_fresh_install_and_not_on_a_working_one() {
        let nie = |_: &Path| false;
        let immer = |_: &Path| true;
        assert!(noetig(&cfg(""), nie), "fresh: no marker, no model on disk");
        assert!(!noetig(&cfg(""), immer), "an installation from before the assistant whose model is there counts as set up");
        assert!(!noetig(&cfg("setup_done = true\n"), nie), "finished once: never again by itself, even if the model went away");
        assert!(noetig(&cfg("setup_done = false\n"), nie));
        // the configured model is what counts
        let eigenes = cfg("model = \"/m/ggml-large-v3-turbo-q8_0.bin\"\n");
        assert!(!noetig(&eigenes, |p: &Path| p == Path::new("/m/ggml-large-v3-turbo-q8_0.bin")));
        assert!(noetig(&eigenes, |p: &Path| p == Path::new("/m/anderes.bin")));
    }

    #[test]
    fn a_usable_model_is_a_whisper_file_that_exists() {
        let dir = std::env::temp_dir().join(format!("nv-assistent-modell-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let c = nm::Catalog::builtin();
        let datei = dir.join("ggml-large-v3-turbo-q8_0.bin");
        assert!(!modell_passt(&c, &dir, &datei), "not there yet");
        std::fs::write(&datei, b"x").unwrap();
        assert!(!modell_passt(&c, &dir, &datei), "a catalog file of the wrong size is a stopped download");
        let eigen = dir.join("ggml-eigen.bin");
        std::fs::write(&eigen, b"x").unwrap();
        assert!(modell_passt(&c, &dir, &eigen), "an own whisper file counts as it is");
        let parakeet = dir.join("parakeet-v3-int8");
        std::fs::create_dir_all(&parakeet).unwrap();
        assert!(!modell_passt(&c, &dir, &parakeet), "an empty Parakeet folder is no installed model");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn steps_go_forth_and_back_and_leave_out_the_model_when_it_is_there() {
        let mut a = Ablauf::neu(cfg(""), false, false);
        assert_eq!(a.schritte.len(), 8);
        assert_eq!(a.schritt(), Schritt::Willkommen);
        a.zurueck();
        assert_eq!(a.schritt(), Schritt::Willkommen, "nothing before the first step");
        a.weiter();
        assert_eq!(a.schritt(), Schritt::Bereiche);
        a.zurueck();
        a.ueberspringen();
        assert_eq!(a.schritt(), Schritt::Modell, "ÜBERSPRINGEN skips the whole explanation");
        let b = Ablauf::neu(cfg(""), true, false);
        assert!(!b.schritte.contains(&Schritt::Modell));
        let mut c = Ablauf::neu(cfg(""), false, false);
        while !c.letzter() {
            c.weiter();
        }
        assert_eq!(c.schritt(), Schritt::Fertig);
        assert!(!c.ueberspringbar());
        c.weiter();
        assert_eq!(c.schritt(), Schritt::Fertig, "FERTIG itself is the caller's");
        assert!(c.springen(Schritt::Probe));
        assert!(!b.schritte.contains(&Schritt::Modell) && !Ablauf::neu(cfg(""), true, false).springen(Schritt::Modell));
    }

    #[test]
    fn skipping_a_step_puts_its_settings_back() {
        let alt = "mic = \"usb\"\nhotkey_snippet = \"ctrl+alt+space\"\n";
        let mut a = Ablauf::neu(cfg(alt), false, false);
        a.springen(Schritt::Mikrofon);
        a.entwurf.set_str("mic", "headset");
        a.entwurf.set_float("mic_gain_db", 6.0);
        a.entwurf.set_bool("mic_denoise", true);
        a.ueberspringen();
        assert_eq!(a.schritt(), Schritt::Kuerzel);
        assert_eq!((a.entwurf.mic().as_str(), a.entwurf.mic_gain_db(), a.entwurf.mic_denoise()), ("usb", 0.0, false));
        assert!(!a.entwurf.doc_has("mic_gain_db"), "a key that was not there is gone again");
        kuerzel::anwenden(&mut a.entwurf, &kuerzel::VORLAGEN[0]);
        a.ueberspringen();
        assert_eq!(a.entwurf.hotkey_snippet(), "ctrl+alt+space");
        assert!(!a.entwurf.doc_has("hotkey_memo"));
        assert_eq!(a.uebersprungen, [Schritt::Mikrofon, Schritt::Kuerzel]);
        // WEITER on a step kept its changes
        let mut b = Ablauf::neu(cfg(alt), false, false);
        b.springen(Schritt::Mikrofon);
        b.entwurf.set_str("mic", "headset");
        b.weiter();
        assert_eq!(b.entwurf.mic(), "headset");
        assert!(b.uebersprungen.is_empty());
    }

    #[test]
    fn ai_stays_off_without_ja() {
        let fresh = || Ablauf::neu(cfg(""), false, false);
        // straight through with WEITER: the question shows NEIN
        let mut a = fresh();
        assert!(!a.ki_wahl, "NEIN is the default");
        while !a.letzter() {
            a.weiter();
        }
        assert_eq!(a.ki, Some(false));
        let form = AiConfig { enabled: true, ..nurvoice_base::ai::PRESETS[0].config() };
        assert_eq!(a.ki_ergebnis(Some(form.clone())), None, "NEIN writes nothing, even with a filled form");
        let out = a.ergebnis(None);
        assert!(!out.ai().enabled && out.ai().provider.is_none());
        assert!(!out.text().contains("[ai]"), "{}", out.text());
        // skipped: nothing either
        let mut b = fresh();
        b.springen(Schritt::Ki);
        b.ki_wahl = true;
        b.ueberspringen();
        assert_eq!((b.ki, b.ki_wahl), (None, false));
        assert_eq!(b.ki_ergebnis(Some(form.clone())), None);
        // JA, then back and NEIN: still off
        let mut c = fresh();
        c.springen(Schritt::Ki);
        c.ki_wahl = true;
        c.weiter();
        c.zurueck();
        c.ki_wahl = false;
        c.weiter();
        assert_eq!(c.ki_ergebnis(Some(form.clone())), None);
        // only JA writes the form, switched on
        let mut d = fresh();
        d.springen(Schritt::Ki);
        d.ki_wahl = true;
        d.weiter();
        let ai = d.ki_ergebnis(Some(AiConfig { enabled: false, ..form.clone() })).unwrap();
        assert!(ai.enabled);
        assert_eq!(d.ergebnis(Some(&ai)).ai(), ai);
        assert_eq!(d.ki_ergebnis(None), None, "JA without a form writes nothing");
    }

    #[test]
    fn a_second_run_keeps_or_switches_off_what_was_on() {
        let mut an = Settings::from_str("");
        an.set_ai(&AiConfig { enabled: true, ..nurvoice_base::ai::PRESETS[0].config() });
        let mut a = Ablauf::neu(an.clone(), true, false);
        assert!(a.ki_wahl, "JA stays selected when AI notes are on");
        a.springen(Schritt::Ki);
        a.ueberspringen();
        assert_eq!(a.ki_ergebnis(None), None, "skipped: left as it is");
        let mut b = Ablauf::neu(an, true, false);
        b.springen(Schritt::Ki);
        b.ki_wahl = false;
        b.weiter();
        let aus = b.ki_ergebnis(None).unwrap();
        assert!(!aus.enabled);
        assert_eq!(aus.provider, nurvoice_base::ai::PRESETS[0].config().provider, "NEIN only switches off, the provider stays");
    }

    #[test]
    fn fertig_sets_the_marker_and_keeps_the_rest() {
        let mut a = Ablauf::neu(cfg("# mine\nnotify = false\n"), false, false);
        a.entwurf.set_str("model", "/m/ggml-small.bin");
        let out = a.ergebnis(None);
        assert!(out.bool(MERKER, false));
        assert!(out.text().starts_with("# mine\nnotify = false\n"), "{}", out.text());
        assert_eq!(out.model(), "/m/ggml-small.bin");
        assert!(!a.original.doc_has(MERKER), "the original stays untouched until it is written");
        assert!(!noetig(&out, |_| false));
    }

    #[test]
    fn only_yes_writes_the_update_check() {
        let mut a = Ablauf::neu(cfg("# mine\n"), false, false);
        assert!(a.update_frage, "a program outside /usr asks");
        assert!(!a.update_wahl, "NEIN is the default");
        let out = a.ergebnis(None);
        assert!(!out.doc_has(update::SCHLUESSEL), "NEIN writes nothing: {}", out.text());
        a.update_wahl = true;
        assert!(a.ergebnis(None).bool(update::SCHLUESSEL, false));
        // a second run: JA stays selected, NEIN switches it off again
        let mut b = Ablauf::neu(cfg("update_check = true\n"), false, false);
        assert!(b.update_wahl);
        b.update_wahl = false;
        assert!(!b.ergebnis(None).bool(update::SCHLUESSEL, false));
        // a package: no question, the config keeps what it has
        let mut p = Ablauf::neu(cfg(""), false, false);
        p.update_frage = false;
        p.update_wahl = true;
        assert!(!p.ergebnis(None).doc_has(update::SCHLUESSEL));
    }

    #[test]
    fn the_probe_restarts_only_for_another_model() {
        let mut a = Ablauf::neu(cfg("model = \"/m/a.bin\"\n"), false, false);
        assert!(!a.probe_braucht_neustart("/m/a.bin"));
        a.entwurf.set_str("model", "/m/b.bin");
        assert!(a.probe_braucht_neustart("/m/a.bin"));
        assert!(!a.probe_braucht_neustart("/m/b.bin"), "after the restart the daemon has it");
    }

    #[test]
    fn the_keyboard_step_comes_only_without_access_and_never_blocks() {
        assert!(!Ablauf::neu(cfg(""), false, false).schritte.contains(&Schritt::Tastatur));
        let mut a = Ablauf::neu(cfg(""), true, true);
        assert_eq!(a.schritte.len(), 8);
        assert!(a.springen(Schritt::Tastatur));
        a.weiter();
        assert_eq!(a.schritt(), Schritt::Kuerzel, "WEITER goes on without access");
        a.zurueck();
        a.ueberspringen();
        assert_eq!(a.schritt(), Schritt::Kuerzel);
        assert!(a.uebersprungen.contains(&Schritt::Tastatur));
        while !a.letzter() {
            a.weiter();
        }
        assert!(a.ergebnis(None).bool(MERKER, false), "FERTIG works without keyboard access");
    }

    #[test]
    fn step_names_round_trip() {
        for s in Schritt::ALLE {
            assert_eq!(Schritt::aus_name(s.name()), Some(s));
        }
        assert_eq!(Schritt::aus_name("x"), None);
    }
}
