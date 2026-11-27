//! AI titles and summaries: the form behind the global `Ki` (ui/ki.slint).
//! The settings section "KI FÜR NOTIZEN" shows it, and the KI step of the
//! setup assistant (assistent.rs) shows the same `KiEinrichtung` component:
//! both read the one global, and `verbinden` binds its callbacks once. The
//! assistant switches the form with `vormerken` and saves it itself on FERTIG.
//!
//! Opt-in: the form starts off and with no provider chosen. While it is off
//! nothing is sent anywhere, neither a test nor a model list; the daemon only
//! reaches a provider after SPEICHERN with the switch on and a restart.
//!
//! The API key is typed into the form, stored in the system keyring
//! (`nurvoice_ai::secret`) and never written to config.toml, which only
//! names the entry (`api_key_ref`).

use std::cell::RefCell;
use std::rc::Rc;

use nurvoice_base::ai::{
    AiConfig, DEFAULT_SUMMARY_PROMPT, DEFAULT_TITLE_PROMPT, PRESETS, Preset, ProviderKind, Secret, suggest_models,
};
use nurvoice_base::i18n::{tr, trf};
use nurvoice_ipc::ClientError;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::dienst::DIENST;
use crate::{AppWindow, Ki};

/// The choice after the presets: every field filled in by hand.
pub const EIGENER: &str = "eigener";

fn vorlage(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.id == id)
}

/// What the form holds; becomes an `AiConfig` on SPEICHERN.
#[derive(Debug, Clone, PartialEq)]
pub struct Entwurf {
    pub an: bool,
    /// A preset id or `EIGENER`; None while nothing is chosen (no default provider).
    pub vorlage: Option<String>,
    pub art: Option<ProviderKind>,
    pub url: String,
    pub befehl: String,
    /// Program arguments as typed: split at spaces, "…" keeps spaces.
    pub argumente: String,
    /// Typed in, not stored yet; never part of the config.
    pub schluessel: String,
    pub titel_modell: String,
    pub zusammenfassung_modell: String,
    pub titel_prompt: String,
    pub zusammenfassung_prompt: String,
    pub mindestwoerter: u32,
}

/// Lower case, without a trailing slash or /v1, as the daemon compares URLs.
fn url_norm(u: &str) -> String {
    u.trim().trim_end_matches('/').trim_end_matches("/v1").to_ascii_lowercase()
}

/// The preset a saved config came from: same kind and address (or program);
/// a proxy preset without a fixed address is known by its keyring entry.
pub fn erkennen(c: &AiConfig) -> Option<String> {
    let kind = c.provider?;
    let p = PRESETS.iter().find(|p| {
        p.provider == kind
            && match kind {
                ProviderKind::Program => p.command == c.command.trim(),
                _ if p.url.is_empty() => c.api_key_ref.as_deref() == Some(p.id),
                _ => url_norm(p.url) == url_norm(&c.url),
            }
    });
    Some(p.map_or(EIGENER, |p| p.id).to_string())
}

impl Entwurf {
    pub fn aus(c: &AiConfig) -> Self {
        Entwurf {
            an: c.enabled,
            vorlage: erkennen(c),
            art: c.provider,
            url: c.url.clone(),
            befehl: c.command.clone(),
            argumente: verbinde(&c.args),
            schluessel: String::new(),
            titel_modell: c.title_model.clone(),
            zusammenfassung_modell: c.summary_model.clone(),
            titel_prompt: c.title_prompt.clone(),
            zusammenfassung_prompt: c.summary_prompt.clone(),
            mindestwoerter: c.summary_min_words,
        }
    }

    pub fn programm(&self) -> bool {
        self.art == Some(ProviderKind::Program)
    }

    /// Fills in a preset; prompts, minimum length and the switch stay. A key
    /// typed for the previous provider is dropped, so it never goes to this one.
    pub fn waehlen(&mut self, id: &str) {
        if id == EIGENER {
            self.vorlage = Some(EIGENER.into());
            self.art.get_or_insert(ProviderKind::OpenAi);
            return;
        }
        let Some(p) = vorlage(id) else { return };
        self.vorlage = Some(p.id.into());
        self.art = Some(p.provider);
        self.url = p.url.into();
        self.befehl = p.command.into();
        self.argumente = verbinde(&p.args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        self.titel_modell = p.title_model.into();
        self.zusammenfassung_modell = p.summary_model.into();
        self.schluessel.clear();
    }

    /// The protocol of an own provider; a preset of another kind becomes an own one.
    pub fn art_waehlen(&mut self, art: ProviderKind) {
        if self.art != Some(art) {
            self.vorlage = Some(EIGENER.into());
            self.art = Some(art);
            self.schluessel.clear();
        }
    }

    /// Name of the keyring entry: the preset id or "eigener". Set when the
    /// preset needs a key, a key is typed, or the saved config already
    /// names this entry; programs never get one.
    pub fn schluessel_name(&self, gespeichert: &AiConfig) -> Option<String> {
        match self.art {
            None | Some(ProviderKind::Program) => None,
            Some(_) => {
                let name = self.vorlage.clone().unwrap_or_else(|| EIGENER.into());
                let braucht = vorlage(&name).is_some_and(|p| p.needs_key);
                (braucht || !self.schluessel.trim().is_empty() || gespeichert.api_key_ref.as_deref() == Some(name.as_str()))
                    .then_some(name)
            }
        }
    }

    /// The config this form describes, on top of the saved one, so keys the
    /// form does not show (timeout, max_tokens, gpu_queue) stay.
    pub fn config(&self, gespeichert: &AiConfig) -> AiConfig {
        let programm = self.programm();
        let prompt = |p: &str, standard: &str| if p.trim().is_empty() { standard.to_string() } else { p.to_string() };
        AiConfig {
            enabled: self.an,
            provider: self.art,
            url: if programm { String::new() } else { self.url.trim().to_string() },
            command: if programm { self.befehl.trim().to_string() } else { String::new() },
            args: if programm { teile(&self.argumente) } else { Vec::new() },
            api_key_ref: self.schluessel_name(gespeichert),
            title_model: self.titel_modell.trim().to_string(),
            summary_model: self.zusammenfassung_modell.trim().to_string(),
            title_prompt: prompt(&self.titel_prompt, DEFAULT_TITLE_PROMPT),
            summary_prompt: prompt(&self.zusammenfassung_prompt, DEFAULT_SUMMARY_PROMPT),
            summary_min_words: self.mindestwoerter,
            ..gespeichert.clone()
        }
    }

    /// The key that goes along with TESTEN and MODELLE LADEN. The daemon only
    /// uses the stored key for the provider it was saved for; for any other
    /// one (kind, address or entry differ) the typed key has to come along,
    /// and without one the request is not sent. For the saved provider a
    /// typed key goes along too: it is the replacement about to be saved.
    pub fn anfrage_schluessel(&self, gespeichert: &AiConfig) -> Result<Option<Secret>, String> {
        let c = self.config(gespeichert);
        if c.api_key_ref.is_none() {
            return Ok(None);
        }
        let getippt = self.schluessel.trim();
        if !getippt.is_empty() {
            return Ok(Some(Secret(getippt.to_string())));
        }
        if gleicher_anbieter(&c, gespeichert) {
            Ok(None)
        } else {
            Err(tr("api key for this provider missing.").into())
        }
    }

    /// Config and key to store on SPEICHERN. Switched on, the config has to
    /// be complete; the key goes to the keyring under `api_key_ref`, the
    /// config only names it.
    pub fn vorbereiten(&self, gespeichert: &AiConfig) -> Result<(AiConfig, Option<(String, String)>), String> {
        let c = self.config(gespeichert);
        if c.enabled {
            c.check()?;
        }
        let key = self.schluessel.trim();
        let ablage = match (&c.api_key_ref, key.is_empty()) {
            (_, true) => None,
            (Some(name), false) => Some((name.clone(), key.to_string())),
            (None, false) => return Err(tr("a program gets no api key.").into()),
        };
        Ok((c, ablage))
    }
}

/// Same kind, address, program and keyring entry; mirrors the daemon's rule
/// for when the stored key may be used.
pub fn gleicher_anbieter(a: &AiConfig, b: &AiConfig) -> bool {
    a.provider == b.provider
        && url_norm(&a.url) == url_norm(&b.url)
        && a.command.trim() == b.command.trim()
        && a.api_key_ref.as_deref().map(str::trim) == b.api_key_ref.as_deref().map(str::trim)
}

/// Title and summary model after MODELLE LADEN. A model the provider offers
/// stays; otherwise the suggestion (for Claude the latest Haiku and Sonnet
/// on the list), a single offered model fills an empty field, and anything
/// else stays as typed.
pub fn vorbelegen(titel: &str, zusammenfassung: &str, modelle: &[String]) -> (String, String) {
    let (vt, vz) = suggest_models(modelle);
    let eins = |aktuell: &str, vorschlag: Option<String>| {
        let a = aktuell.trim();
        if !a.is_empty() && modelle.iter().any(|m| m == a) {
            return a.to_string();
        }
        match vorschlag {
            Some(v) => v,
            None if a.is_empty() && modelle.len() == 1 => modelle[0].clone(),
            None => a.to_string(),
        }
    };
    (eins(titel, vt), eins(zusammenfassung, vz))
}

/// Arguments as typed: split at whitespace, "…" keeps spaces inside.
pub fn teile(s: &str) -> Vec<String> {
    let (mut out, mut cur, mut quoted, mut any) = (Vec::new(), String::new(), false, false);
    for ch in s.chars() {
        match ch {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(cur);
    }
    out
}

/// The opposite of `teile`.
pub fn verbinde(args: &[String]) -> String {
    args.iter()
        .map(|a| if a.is_empty() || a.contains(char::is_whitespace) { format!("\"{a}\"") } else { a.clone() })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Daemon errors in the words of the form.
pub fn fehlertext(e: &ClientError) -> String {
    match e {
        ClientError::Unreachable(_) => tr("the service is not running.").into(),
        ClientError::Io(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {
            tr("timeout: no answer from the provider.").into()
        }
        ClientError::Io(e) => trf("connection to the service lost: {error}", &[("error", e)]),
        ClientError::Protocol(e) => trf("unexpected answer from the service: {error}", &[("error", e)]),
        ClientError::Daemon(e) => e.message.clone(),
    }
}

// ------------------------------------------------------------------ binding

/// What the form shows and what it was loaded from.
pub struct Stand {
    pub gespeichert: AiConfig,
    pub entwurf: Entwurf,
    /// From MODELLE LADEN; empty for programs.
    pub modelle: Vec<String>,
    /// Bumped per test and per model request, and both on every change of
    /// provider; a late answer of an older one is dropped.
    anfrage: [u32; 2],
    /// Writes the config and restarts the daemon (main.rs).
    speichern: Speichern,
}

/// Writes a config (never a key) and restarts the daemon.
type Speichern = Rc<dyn Fn(&AiConfig) -> Result<(), String>>;

thread_local! {
    static STAND: RefCell<Option<Rc<RefCell<Stand>>>> = const { RefCell::new(None) };
}

fn stand() -> Option<Rc<RefCell<Stand>>> {
    STAND.with(|s| s.borrow().clone())
}

fn strings(v: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(v.into_iter().map(SharedString::from).collect::<Vec<_>>()))
}

/// Labels of the provider choice: the presets, then the own one.
pub fn vorlagen_texte() -> Vec<String> {
    PRESETS.iter().map(|p| p.shown_label().to_uppercase()).chain([tr("OWN PROVIDER").to_string()]).collect()
}

fn vorlage_index(e: &Entwurf) -> i32 {
    match e.vorlage.as_deref() {
        None => -1,
        Some(EIGENER) => PRESETS.len() as i32,
        Some(id) => PRESETS.iter().position(|p| p.id == id).map_or(-1, |i| i as i32),
    }
}

fn art_index(a: Option<ProviderKind>) -> i32 {
    match a {
        Some(ProviderKind::OpenAi) => 0,
        Some(ProviderKind::Anthropic) => 1,
        Some(ProviderKind::Program) => 2,
        None => -1,
    }
}

/// Text fields are bound two-way in Slint; this copies them into the draft.
fn einlesen(ui: &AppWindow, e: &mut Entwurf) {
    let k = ui.global::<Ki>();
    e.url = k.get_url().into();
    e.befehl = k.get_befehl().into();
    e.argumente = k.get_argumente().into();
    e.schluessel = k.get_schluessel().into();
    e.titel_modell = k.get_titel_modell().into();
    e.zusammenfassung_modell = k.get_zusammenfassung_modell().into();
    e.titel_prompt = k.get_titel_prompt().into();
    e.zusammenfassung_prompt = k.get_zusammenfassung_prompt().into();
    e.mindestwoerter = (k.get_mindestwoerter().max(0.0).round() as u32 / 25) * 25;
}

/// Everything except the result lines of test and model list.
fn zeichnen(ui: &AppWindow, st: &Stand) {
    let k = ui.global::<Ki>();
    let e = &st.entwurf;
    k.set_an(e.an);
    k.set_vorlagen(strings(vorlagen_texte()));
    k.set_vorlage(vorlage_index(e));
    k.set_gewaehlt(e.art.is_some());
    k.set_eigener(e.vorlage.as_deref() == Some(EIGENER));
    k.set_art(art_index(e.art));
    k.set_programm(e.programm());
    k.set_url(e.url.clone().into());
    k.set_url_platzhalter(
        match e.vorlage.as_deref() {
            Some("anthropic-proxy") => tr("address of the proxy"),
            _ if e.art == Some(ProviderKind::Anthropic) => "https://api.anthropic.com",
            _ => tr("e.g. http://localhost:11434, without /v1"),
        }
        .into(),
    );
    k.set_befehl(e.befehl.clone().into());
    k.set_argumente(e.argumente.clone().into());
    k.set_schluessel(e.schluessel.clone().into());
    k.set_braucht_schluessel(matches!(e.art, Some(ProviderKind::OpenAi | ProviderKind::Anthropic)));
    let name = e.schluessel_name(&st.gespeichert);
    let liegt = name.is_some() && name == st.gespeichert.api_key_ref && gleicher_anbieter(&e.config(&st.gespeichert), &st.gespeichert);
    k.set_schluessel_hinweis(
        if e.config(&st.gespeichert).unencrypted() {
            tr("http:// sends the key and your recordings unencrypted. use https:// unless the server is in your own network.")
        } else if liegt {
            tr("saved. leave empty to keep it.")
        } else if e.vorlage.as_deref().and_then(vorlage).is_some_and(|p| p.needs_key) {
            tr("kept in the system keyring, never in the config file.")
        } else {
            tr("only if the server asks for one.")
        }
        .into(),
    );
    k.set_titel_modell(e.titel_modell.clone().into());
    k.set_zusammenfassung_modell(e.zusammenfassung_modell.clone().into());
    k.set_modelle(strings(st.modelle.clone()));
    k.set_titel_prompt(e.titel_prompt.clone().into());
    k.set_zusammenfassung_prompt(e.zusammenfassung_prompt.clone().into());
    k.set_mindestwoerter(e.mindestwoerter as f32);
    k.set_fehler("".into());
    geaendert(ui, st);
}

/// Draws the form again in the current language; typed text stays.
pub fn texte_neu(ui: &AppWindow) {
    let Some(s) = stand() else { return };
    let mut st = s.borrow_mut();
    einlesen(ui, &mut st.entwurf);
    zeichnen(ui, &st);
}

fn geaendert(ui: &AppWindow, st: &Stand) {
    let e = &st.entwurf;
    ui.global::<Ki>().set_geaendert(e.config(&st.gespeichert) != st.gespeichert || !e.schluessel.trim().is_empty());
}

fn ergebnis_leeren(ui: &AppWindow) {
    let k = ui.global::<Ki>();
    k.set_test("".into());
    k.set_test_text("".into());
    k.set_test_zeit("".into());
    k.set_modelle_hinweis("".into());
}

/// The form from a freshly read config, e.g. when the settings open. Drops
/// unsaved edits and the typed key.
pub fn laden(ui: &AppWindow, c: AiConfig) {
    let Some(s) = stand() else { return };
    let mut st = s.borrow_mut();
    st.entwurf = Entwurf::aus(&c);
    st.gespeichert = c;
    st.modelle.clear();
    st.anfrage = st.anfrage.map(|n| n + 1);
    ui.global::<Ki>().set_laedt(false);
    ergebnis_leeren(ui);
    zeichnen(ui, &st);
}

/// Binds the callbacks of `Ki`. `speichern` writes the config and restarts
/// the daemon; it gets a config without any key.
pub fn verbinden(ui: &AppWindow, c: AiConfig, speichern: impl Fn(&AiConfig) -> Result<(), String> + 'static) {
    let st = Rc::new(RefCell::new(Stand {
        entwurf: Entwurf::aus(&c),
        gespeichert: c,
        modelle: Vec::new(),
        anfrage: [0, 0],
        speichern: Rc::new(speichern),
    }));
    STAND.with(|s| *s.borrow_mut() = Some(st.clone()));
    zeichnen(ui, &st.borrow());
    let k = ui.global::<Ki>();
    {
        let (w, st) = (ui.as_weak(), st.clone());
        k.on_schalten(move |an| {
            let ui = w.unwrap();
            let aus_gespeichert = {
                let mut s = st.borrow_mut();
                einlesen(&ui, &mut s.entwurf);
                s.entwurf.an = an;
                s.anfrage = s.anfrage.map(|n| n + 1);
                (!an && s.gespeichert.enabled).then(|| AiConfig { enabled: false, ..s.gespeichert.clone() })
            };
            ui.global::<Ki>().set_laedt(false);
            ergebnis_leeren(&ui);
            // switching off takes effect at once; switching on waits for SPEICHERN
            if let Some(aus) = aus_gespeichert {
                let speichern = st.borrow().speichern.clone();
                match speichern(&aus) {
                    Ok(()) => st.borrow_mut().gespeichert = aus,
                    Err(e) => ui.global::<Ki>().set_fehler(e.into()),
                }
            }
            zeichnen(&ui, &st.borrow());
        });
    }
    {
        let (w, st) = (ui.as_weak(), st.clone());
        k.on_vorlage_waehlen(move |i| {
            let ui = w.unwrap();
            let mut s = st.borrow_mut();
            einlesen(&ui, &mut s.entwurf);
            let id = PRESETS.get(i.max(0) as usize).map_or(EIGENER, |p| p.id);
            s.entwurf.waehlen(id);
            s.modelle.clear();
            s.anfrage = s.anfrage.map(|n| n + 1);
            ui.global::<Ki>().set_laedt(false);
            ergebnis_leeren(&ui);
            zeichnen(&ui, &s);
        });
    }
    {
        let (w, st) = (ui.as_weak(), st.clone());
        k.on_art_waehlen(move |i| {
            let ui = w.unwrap();
            let mut s = st.borrow_mut();
            einlesen(&ui, &mut s.entwurf);
            let art = match i {
                0 => ProviderKind::OpenAi,
                1 => ProviderKind::Anthropic,
                _ => ProviderKind::Program,
            };
            s.entwurf.art_waehlen(art);
            s.modelle.clear();
            s.anfrage = s.anfrage.map(|n| n + 1);
            ergebnis_leeren(&ui);
            zeichnen(&ui, &s);
        });
    }
    {
        let (w, st) = (ui.as_weak(), st.clone());
        k.on_bearbeitet(move || {
            let ui = w.unwrap();
            let mut s = st.borrow_mut();
            einlesen(&ui, &mut s.entwurf);
            geaendert(&ui, &s);
        });
    }
    {
        let (w, st) = (ui.as_weak(), st.clone());
        k.on_standard_prompt(move |welcher| {
            let ui = w.unwrap();
            let mut s = st.borrow_mut();
            einlesen(&ui, &mut s.entwurf);
            if welcher == "titel" {
                s.entwurf.titel_prompt = DEFAULT_TITLE_PROMPT.into();
            } else {
                s.entwurf.zusammenfassung_prompt = DEFAULT_SUMMARY_PROMPT.into();
            }
            zeichnen(&ui, &s);
        });
    }
    {
        let (w, st) = (ui.as_weak(), st.clone());
        k.on_testen(move || anfragen(&w.unwrap(), &st, Anfrage::Test));
    }
    {
        let (w, st) = (ui.as_weak(), st.clone());
        k.on_modelle_laden(move || anfragen(&w.unwrap(), &st, Anfrage::Modelle));
    }
    {
        let (w, st) = (ui.as_weak(), st.clone());
        k.on_speichern(move || speichern_klick(&w.unwrap(), &st));
    }
    {
        let (w, st) = (ui.as_weak(), st.clone());
        k.on_verwerfen(move || {
            let c = st.borrow().gespeichert.clone();
            laden(&w.unwrap(), c);
        });
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Anfrage {
    Test = 0,
    Modelle = 1,
}

/// TESTEN or MODELLE LADEN: the unsaved config goes to the daemon, which asks
/// the provider. Never while the switch is off.
fn anfragen(ui: &AppWindow, st: &Rc<RefCell<Stand>>, was: Anfrage) {
    let k = ui.global::<Ki>();
    let (mut config, key, nr) = {
        let mut s = st.borrow_mut();
        einlesen(ui, &mut s.entwurf);
        if !s.entwurf.an || s.entwurf.art.is_none() {
            return;
        }
        if was == Anfrage::Modelle && s.entwurf.programm() {
            return;
        }
        let key = match s.entwurf.anfrage_schluessel(&s.gespeichert) {
            Ok(k) => k,
            Err(e) => {
                k.set_test("fehler".into());
                k.set_test_text(e.into());
                return;
            }
        };
        s.anfrage[was as usize] += 1;
        (s.entwurf.config(&s.gespeichert), key, s.anfrage[was as usize])
    };
    if was == Anfrage::Modelle && config.title_model.trim().is_empty() {
        // the daemon checks the whole config; listing models needs no model yet
        config.title_model = "-".into();
    }
    match was {
        Anfrage::Test => {
            k.set_test("laeuft".into());
            k.set_test_text("".into());
            k.set_test_zeit("".into());
        }
        Anfrage::Modelle => {
            k.set_laedt(true);
            k.set_modelle_hinweis("".into());
        }
    }
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let antwort = match was {
            Anfrage::Test => DIENST.ki_test(config, key).map(Ok),
            Anfrage::Modelle => DIENST.ki_modelle(config, key).map(Err),
        }
        .map_err(|e| fehlertext(&e));
        let _ = slint::invoke_from_event_loop(move || {
            let (Some(ui), Some(st)) = (w.upgrade(), stand()) else { return };
            let mut s = st.borrow_mut();
            if s.anfrage[was as usize] != nr {
                return;
            }
            let k = ui.global::<Ki>();
            match antwort {
                Ok(Ok(t)) => {
                    k.set_test("gut".into());
                    k.set_test_text(t.title.into());
                    let zeit = format!("{:.2} S", t.elapsed_ms as f64 / 1000.0);
                    // decimal comma where the interface language writes one
                    let zeit = nurvoice_base::i18n::decimal(zeit);
                    k.set_test_zeit(zeit.into());
                }
                Ok(Err(modelle)) => {
                    k.set_laedt(false);
                    let (t, z) = vorbelegen(&s.entwurf.titel_modell, &s.entwurf.zusammenfassung_modell, &modelle);
                    s.entwurf.titel_modell = t;
                    s.entwurf.zusammenfassung_modell = z;
                    k.set_modelle_hinweis(match modelle.len() {
                        0 => tr("no models found. enter one by hand.").to_string(),
                        1 => tr("1 model loaded.").to_string(),
                        n => trf("{n} models loaded.", &[("n", &n)]),
                    }
                    .into());
                    s.modelle = modelle;
                    zeichnen(&ui, &s);
                }
                Err(e) if was == Anfrage::Test => {
                    k.set_test("fehler".into());
                    k.set_test_text(e.into());
                }
                Err(e) => {
                    k.set_laedt(false);
                    k.set_modelle_hinweis(trf("models not loaded: {error}", &[("error", &e)]).into());
                }
            }
        });
    });
}

/// SPEICHERN: key into the keyring (off the UI thread, the keyring may ask
/// to be unlocked), then the config without it, then the daemon restarts.
fn speichern_klick(ui: &AppWindow, st: &Rc<RefCell<Stand>>) {
    let k = ui.global::<Ki>();
    let vorbereitet = {
        let mut s = st.borrow_mut();
        einlesen(ui, &mut s.entwurf);
        s.entwurf.vorbereiten(&s.gespeichert)
    };
    let (config, ablage) = match vorbereitet {
        Ok(v) => v,
        Err(e) => return k.set_fehler(trf("not saved: {error}", &[("error", &e)]).into()),
    };
    k.set_fehler("".into());
    let Some((name, key)) = ablage else { return abschliessen(ui, st, config) };
    k.set_speichert(true);
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let r = nurvoice_ai::secret::set(&name, &key).map_err(|e| e.to_string());
        drop(key);
        let _ = slint::invoke_from_event_loop(move || {
            let (Some(ui), Some(st)) = (w.upgrade(), stand()) else { return };
            ui.global::<Ki>().set_speichert(false);
            match r {
                Ok(()) => abschliessen(&ui, &st, config),
                Err(e) => ui.global::<Ki>().set_fehler(trf("the key could not be saved: {error}", &[("error", &e)]).into()),
            }
        });
    });
}

fn abschliessen(ui: &AppWindow, st: &Rc<RefCell<Stand>>, config: AiConfig) {
    let speichern = st.borrow().speichern.clone();
    if let Err(e) = speichern(&config) {
        return ui.global::<Ki>().set_fehler(trf("not saved: {error}", &[("error", &e)]).into());
    }
    crate::sound::spiel(nurvoice_base::sound::Sound::Saved);
    let mut s = st.borrow_mut();
    s.gespeichert = config;
    s.entwurf.schluessel.clear();
    zeichnen(ui, &s);
}

/// Whether the saved config has AI notes on (NEU ZUSAMMENFASSEN in the sheet).
pub fn aktiv() -> bool {
    stand().is_some_and(|s| s.borrow().gespeichert.active())
}

/// The setup assistant's JA/NEIN: switches the form on or off without
/// saving anything (the assistant saves on FERTIG). Only after JA do TESTEN
/// and MODELLE LADEN reach the daemon.
pub fn vormerken(ui: &AppWindow, an: bool) {
    let Some(st) = stand() else { return };
    let mut s = st.borrow_mut();
    einlesen(ui, &mut s.entwurf);
    s.entwurf.an = an;
    s.anfrage = s.anfrage.map(|n| n + 1);
    ui.global::<Ki>().set_laedt(false);
    ergebnis_leeren(ui);
    zeichnen(ui, &s);
}

/// What FERTIG in the assistant stores: the config from the form (checked
/// when switched on) and the typed key with its keyring name.
pub fn vorbereitet(ui: &AppWindow) -> Result<(AiConfig, Option<(String, String)>), String> {
    let st = stand().ok_or(tr("ai form missing."))?;
    let mut s = st.borrow_mut();
    einlesen(ui, &mut s.entwurf);
    s.entwurf.vorbereiten(&s.gespeichert)
}

/// The provider chosen in the form, for the assistant's summary.
pub fn anbieter_text() -> String {
    let Some(st) = stand() else { return String::new() };
    let s = st.borrow();
    match s.entwurf.vorlage.as_deref() {
        Some(EIGENER) | None => s.entwurf.url.trim().to_string(),
        Some(id) => vorlage(id).map_or(String::new(), |p| p.shown_label().to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preset(id: &str) -> AiConfig {
        vorlage(id).unwrap().config()
    }

    #[test]
    fn fresh_form_is_off_without_a_provider() {
        let e = Entwurf::aus(&AiConfig::default());
        assert!(!e.an);
        assert_eq!((e.vorlage.as_deref(), e.art), (None, None));
        let c = e.config(&AiConfig::default());
        assert_eq!(c, AiConfig::default(), "an untouched form saves the defaults: off, no provider");
    }

    #[test]
    fn presets_are_recognized_and_fill_the_form() {
        for p in PRESETS {
            let mut c = p.config();
            if c.url.is_empty() && c.provider != Some(ProviderKind::Program) {
                c.url = "http://ai-proxy.example:8080".into();
            }
            assert_eq!(erkennen(&c).as_deref(), Some(p.id), "{}", p.id);
        }
        let mut c = preset("ollama");
        c.url = "http://gpu-box:11434".into();
        assert_eq!(erkennen(&c).as_deref(), Some(EIGENER));
        let mut e = Entwurf::aus(&AiConfig::default());
        e.titel_prompt = "Kurz.".into();
        e.schluessel = "sk-alt".into();
        e.waehlen("claude-api");
        assert_eq!((e.url.as_str(), e.titel_modell.as_str(), e.zusammenfassung_modell.as_str()), ("https://api.anthropic.com", "claude-haiku-5-5", "claude-sonnet-5-5"));
        assert_eq!(e.titel_prompt, "Kurz.", "own prompts survive a preset");
        assert!(e.schluessel.is_empty(), "a key typed for another provider is dropped");
        e.waehlen("claude-cli");
        assert_eq!(e.argumente, "-p --output-format json --model {model} --tools= --strict-mcp-config --disable-slash-commands --no-session-persistence --setting-sources user");
        assert_eq!(e.config(&AiConfig::default()).args[..5], ["-p", "--output-format", "json", "--model", "{model}"]);
        // what the form shows of the arguments reads back as the same list
        assert_eq!(teile(&e.argumente), e.config(&AiConfig::default()).args);
        assert_eq!(e.config(&AiConfig::default()).api_key_ref, None, "programs have no key");
        e.art_waehlen(ProviderKind::OpenAi);
        assert_eq!(e.vorlage.as_deref(), Some(EIGENER));
    }

    #[test]
    fn the_key_goes_along_only_where_the_stored_one_may_not() {
        let mut gespeichert = preset("claude-api");
        gespeichert.enabled = true;
        let mut e = Entwurf::aus(&gespeichert);
        // same provider, nothing typed: the daemon takes the stored key
        assert_eq!(e.anfrage_schluessel(&gespeichert), Ok(None));
        // same provider, a new key typed: that one is tested
        e.schluessel = " sk-neu ".into();
        assert_eq!(e.anfrage_schluessel(&gespeichert), Ok(Some(Secret("sk-neu".into()))));
        // another URL: the typed key goes along, without one nothing is sent
        e.url = "http://ai-proxy.example:8080".into();
        assert_eq!(e.anfrage_schluessel(&gespeichert), Ok(Some(Secret("sk-neu".into()))));
        e.schluessel.clear();
        assert!(e.anfrage_schluessel(&gespeichert).unwrap_err().contains("api key"));
        // trailing slash or /v1 is the same address, as in the daemon
        e.url = "https://api.anthropic.com/v1/".into();
        assert_eq!(e.anfrage_schluessel(&gespeichert), Ok(None));
        // another provider kind
        e.waehlen("openai");
        assert!(e.anfrage_schluessel(&gespeichert).is_err());
        e.schluessel = "sk-oa".into();
        assert_eq!(e.anfrage_schluessel(&gespeichert), Ok(Some(Secret("sk-oa".into()))));
        // a provider without a key (local Ollama) never gets one
        e.waehlen("ollama");
        assert_eq!(e.anfrage_schluessel(&gespeichert), Ok(None));
        // a program neither
        e.waehlen("claude-cli");
        e.schluessel = "sk-x".into();
        assert_eq!(e.anfrage_schluessel(&gespeichert), Ok(None));
        // nothing saved yet: a key preset needs the typed key
        let mut e = Entwurf::aus(&AiConfig::default());
        e.an = true;
        e.waehlen("openrouter");
        assert!(e.anfrage_schluessel(&AiConfig::default()).is_err());
    }

    #[test]
    fn model_suggestions_after_loading_the_list() {
        let l = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // Claude API: the preset's models are on the list and stay
        let claude = l(&["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"]);
        assert_eq!(vorbelegen("claude-haiku-5-5", "claude-sonnet-5-5", &claude), ("claude-haiku-5-5".into(), "claude-sonnet-5-5".into()));
        // a proxy with older names: Haiku for titles, Sonnet for summaries
        let proxy = l(&["claude-haiku-4-5", "claude-sonnet-4-6", "gpt-5"]);
        assert_eq!(vorbelegen("claude-haiku-5-5", "claude-sonnet-5-5", &proxy), ("claude-haiku-4-5".into(), "claude-sonnet-4-6".into()));
        // a model picked by hand that the provider offers stays
        assert_eq!(vorbelegen("gpt-5", "", &proxy), ("gpt-5".into(), "claude-sonnet-4-6".into()));
        // Ollama: no suggestion, empty stays empty; one model fills it
        let ollama = l(&["qwen3:8b", "llama3.2"]);
        assert_eq!(vorbelegen("", "", &ollama), (String::new(), String::new()));
        assert_eq!(vorbelegen("", "", &l(&["qwen3:8b"])), ("qwen3:8b".into(), "qwen3:8b".into()));
        // typed freely and not on the list, nothing to suggest: stays as typed
        assert_eq!(vorbelegen("mein-modell", "", &ollama), ("mein-modell".into(), String::new()));
    }

    #[test]
    fn saving_puts_the_key_in_the_keyring_and_only_its_name_in_the_config() {
        nurvoice_ai::secret::use_mock_store();
        let mut s = crate::settings::Settings::from_str("mic = \"x\"\n");
        let mut e = Entwurf::aus(&s.ai());
        e.an = true;
        e.waehlen("openrouter");
        e.titel_modell = "anthropic/claude-haiku-5-5".into();
        e.schluessel = "sk-or-v1-geheim0123456789".into();
        let (c, ablage) = e.vorbereiten(&s.ai()).unwrap();
        let (name, key) = ablage.expect("a typed key is stored");
        assert_eq!(name, "openrouter");
        nurvoice_ai::secret::set(&name, &key).unwrap();
        s.set_ai(&c);
        let toml = s.text();
        assert!(!toml.contains("geheim") && !toml.contains("sk-or"), "{toml}");
        assert!(toml.contains("api_key_ref = \"openrouter\"") && toml.contains("enabled = true"), "{toml}");
        assert_eq!(nurvoice_ai::key_for(&s.ai()).unwrap().as_deref(), Some("sk-or-v1-geheim0123456789"));
        // the saved form knows a key is there and does not ask for it again
        let e = Entwurf::aus(&s.ai());
        assert_eq!(e.anfrage_schluessel(&s.ai()), Ok(None));
        assert!(e.schluessel.is_empty());
        // switched on but incomplete: nothing is saved
        let mut e = Entwurf::aus(&AiConfig::default());
        e.an = true;
        e.waehlen("anthropic-proxy");
        assert!(e.vorbereiten(&AiConfig::default()).unwrap_err().contains("http"));
        // off may be saved half done
        e.an = false;
        assert!(e.vorbereiten(&AiConfig::default()).is_ok());
    }

    #[test]
    fn arguments_split_and_join() {
        assert_eq!(teile(" -p  --model {model} "), ["-p", "--model", "{model}"]);
        assert_eq!(teile(r#"exec "mit leer" """#), ["exec", "mit leer", ""]);
        let a = vec!["exec".to_string(), "mit leer".into(), String::new()];
        assert_eq!(teile(&verbinde(&a)), a);
    }
}
