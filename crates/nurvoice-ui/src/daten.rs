//! The settings page "daten" (ui/daten.slint): the note folder (on or off,
//! its place through the system's folder dialog, audio or not), applied by
//! the running service without a restart (`SetVault`); where NurVoice keeps what and
//! how much room it takes, what leaves the computer, how long schnipsel keep
//! their audio, export, the diagnostics bundle, an unseen crash report and
//! deleting everything; plus the question every deletion goes through.
//! Sizes are counted on a thread when the settings open, never on a timer.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

use nurvoice_base::ai::ProviderKind;
use nurvoice_base::crash::{self, CrashInfo};
use nurvoice_base::ipc::VaultStatus;
use nurvoice_base::i18n::{tr, trf};
use nurvoice_base::paths;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::dienst::DIENST;
use crate::settings::Settings;
use crate::{AppWindow, Daten, Ort, UI_STATE};

/// The retention choices on the page, in days; 0 keeps the audio for good.
pub const FRISTEN: [i64; 4] = [0, 7, 30, 90];

/// What the open question is about.
enum Frage {
    /// one recording; the second choice deletes only its audio
    Eine(i64),
    Alles,
    Konfig,
    Absturz(CrashInfo),
}

thread_local! {
    static FRAGE: RefCell<Option<Frage>> = const { RefCell::new(None) };
    /// the days the daemon applies, from its last status
    static FRIST: RefCell<Option<u32>> = const { RefCell::new(None) };
    static EXPORT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    static DIAGNOSE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    static ORTE: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    /// the note folder as the daemon last reported it
    static NOTIZ: RefCell<Option<VaultStatus>> = const { RefCell::new(None) };
}

/// The user's home folder.
fn home() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).unwrap_or_default()
}

/// The note folder as the config names it (a leading `~` is the home folder).
fn notizordner(cfg: &Settings) -> PathBuf {
    let s = cfg.string("vault_dir", "");
    if s.is_empty() {
        return paths::vault_dir();
    }
    match s.strip_prefix('~') {
        Some(rest) => home().join(rest.trim_start_matches(['/', '\\'])),
        None => PathBuf::from(s),
    }
}

/// Where an export goes unless the field says otherwise.
pub fn export_vorgabe() -> PathBuf {
    let h = home();
    let d = h.join("Downloads");
    if d.is_dir() { d } else { h }
}

/// Opens a folder in the file manager, or the folder a file lies in.
pub fn zeigen(p: &Path) {
    let ziel = if p.is_file() && p.extension().is_none_or(|e| e != "txt") {
        p.parent().map(Path::to_path_buf).unwrap_or_else(|| p.to_path_buf())
    } else {
        p.to_path_buf()
    };
    let prog = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::thread::spawn(move || Command::new(prog).arg(ziel).stdout(Stdio::null()).stderr(Stdio::null()).status());
}

/// Opens a web address in the browser.
pub fn oeffnen(url: &str) {
    let mut c = if cfg!(windows) {
        let mut c = Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    } else if cfg!(target_os = "macos") {
        Command::new("open")
    } else {
        Command::new("xdg-open")
    };
    c.arg(url).stdout(Stdio::null()).stderr(Stdio::null());
    std::thread::spawn(move || c.status());
}

/// Bytes under `p` (a file or a folder, links not followed).
fn groesse(p: &Path) -> Option<u64> {
    let m = std::fs::symlink_metadata(p).ok()?;
    if !m.is_dir() {
        return Some(m.len());
    }
    let mut sum = 0;
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                stack.push(e.path());
            } else {
                sum += m.len();
            }
        }
    }
    Some(sum)
}

/// "312 MB", "1.4 GB" (German "1,4 GB"); "—" for a place that is not there.
pub fn groesse_text(b: Option<u64>) -> String {
    let Some(b) = b else { return "—".into() };
    let einheiten = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1000.0 && i + 1 < einheiten.len() {
        v /= 1000.0;
        i += 1;
    }
    let zahl = if i > 0 && v < 10.0 { format!("{v:.1}") } else { format!("{v:.0}") };
    format!("{} {}", crate::dezimal(zahl), einheiten[i])
}

/// The places of the page: name, path (as shown), whether OPEN makes sense.
fn orte(cfg: &Settings) -> Vec<(String, PathBuf, String, bool)> {
    let zeige = |p: &Path| p.display().to_string();
    let mut v = vec![
        (tr("recordings and transcripts").to_string(), paths::data_root()),
        (tr("note folder").to_string(), PathBuf::from(notiz_stand(cfg).dir)),
        (tr("speech models").to_string(), paths::models_dir()),
        (tr("settings").to_string(), paths::config_file()),
    ]
    .into_iter()
    .map(|(n, p)| {
        let da = p.exists();
        let text = zeige(&p);
        (n, p, text, da)
    })
    .collect::<Vec<_>>();
    match paths::log_dir() {
        Some(d) => {
            let da = d.exists();
            v.push((tr("log").into(), d.clone(), zeige(&d), da));
        }
        // Linux: the service manager keeps the log
        None => v.push((tr("log").into(), PathBuf::new(), "journalctl --user -u nurvoiced".into(), false)),
    }
    let c = paths::crash_dir();
    let da = c.exists();
    v.push((tr("crash reports").into(), c.clone(), zeige(&c), da));
    v
}

/// One sentence per thing that may leave the computer.
pub fn verlaesst(cfg: &Settings) -> Vec<String> {
    let mut v = vec![tr("speech models come from hugging face, and only when you download one.").to_string()];
    let ai = cfg.ai();
    v.push(match ai.check() {
        Ok(ProviderKind::Program) if ai.enabled => trf(
            "ai notes: the transcripts of memos and conversations go to the program {program} on this computer; what it does with them is up to it.",
            &[("program", &Path::new(ai.command.trim()).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default())],
        ),
        Ok(_) if ai.enabled => trf(
            "ai notes: the transcripts of memos and conversations go to {host}. snippets never do.",
            &[("host", &host(&ai.url))],
        ),
        _ => tr("ai notes are off: no transcript leaves this computer.").into(),
    });
    v.push(update_satz(cfg, crate::update::paketinstallation()));
    if let Some(k) = cfg.knoten() {
        v.extend(knoten_saetze(&k));
    }
    v.push(tr("nothing else: no telemetry, no usage figures. crash reports and the diagnostics bundle stay here until you pass them on.").into());
    v
}

/// What the node (`[node] enabled`) sends out, one sentence each.
fn knoten_saetze(k: &crate::settings::Knoten) -> Vec<String> {
    let mut v = vec![tr("pc as a node: recordings, transcripts and audio go to the devices you paired with it, in the home network or at the addresses you set.").to_string()];
    let no_relay = k.relays.iter().any(|r| r.trim() == "none");
    if k.iroh && !no_relay {
        let own: Vec<String> = k.relays.iter().map(|r| host(r)).collect();
        v.push(if own.is_empty() {
            tr("iroh: when no direct way works, the encrypted traffic to paired devices goes through iroh's public relays; they see ip addresses, not content.").into()
        } else if k.relay_fallback {
            trf("iroh: when no direct way works, the encrypted traffic to paired devices goes through {relays}, failing that through iroh's public relays; they see ip addresses, not content.", &[("relays", &own.join(", "))])
        } else {
            trf("iroh: when no direct way works, the encrypted traffic to paired devices goes through {relays}; it sees ip addresses, not content.", &[("relays", &own.join(", "))])
        });
    }
    if let Some(c) = &k.connect {
        v.push(if k.bridge {
            trf("nurvoice connect at {host}: wakes the phone when a job ends (no text), and passes on what the phone cannot send directly, end-to-end encrypted.", &[("host", &host(c))])
        } else {
            trf("nurvoice connect at {host}: wakes the phone when a job ends (no text).", &[("host", &host(c))])
        });
    }
    if k.peers > 0 {
        v.push(trf("peer sync: recordings, transcripts and audio also go to {count} other nodes.", &[("count", &k.peers)]));
    }
    if !k.hooks.is_empty() {
        let hosts: Vec<String> = k.hooks.iter().map(|u| host(u)).collect();
        v.push(trf("notifications: the end of each job (its state, no text) goes to {hosts}.", &[("hosts", &hosts.join(", "))]));
    }
    v
}

/// The update check as a network access, with its state.
fn update_satz(cfg: &Settings, paket: bool) -> String {
    if paket {
        tr("update check: never, your system's packages bring new versions.").into()
    } else if cfg.bool(crate::update::SCHLUESSEL, false) {
        trf(
            "update check is on: at most once a day, when the app starts, one request to {host} for the newest version number. nothing else is sent; the host sees your ip address.",
            &[("host", &host(&crate::update::adresse(cfg)))],
        )
    } else {
        tr("update check is off: the app does not ask for new versions.").into()
    }
}

/// The host of a URL, without user, password, port or path.
fn host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let rest = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let rest = rest.rsplit_once('@').map_or(rest, |(_, h)| h);
    rest.to_string()
}

/// The sentence on retention, for the page and the assistant.
pub fn frist_satz(tage: u32) -> String {
    if tage == 0 {
        tr("snippets keep their audio for good. their text always stays.").into()
    } else {
        trf("the audio of snippets is deleted after {days} days; their text stays. memos, conversations and snippets kept as notes keep theirs.", &[("days", &tage)])
    }
}

/// Days from the config, else what the daemon reported.
fn frist(cfg: &Settings) -> Option<u32> {
    if cfg.doc_has("snippet_audio_days") {
        return Some(cfg.int("snippet_audio_days", 0).max(0) as u32);
    }
    FRIST.with(|f| *f.borrow())
}

/// The daemon's status: what it applies for schnipsel audio, and the note folder.
pub fn status(ui: &AppWindow, status: Option<&nurvoice_base::ipc::StatusInfo>) {
    if let Some(v) = status.and_then(|s| s.vault.clone()) {
        let neu = NOTIZ.with(|n| n.borrow().as_ref() != Some(&v));
        if neu {
            NOTIZ.with(|n| *n.borrow_mut() = Some(v));
            zeichne_notiz(ui, &Settings::load());
        }
    }
    let Some(tage) = status.and_then(|s| s.snippet_audio_days) else { return };
    FRIST.with(|f| *f.borrow_mut() = Some(tage));
    let a = ui.global::<crate::Assistent>();
    a.set_schnipsel_hinweis(frist_satz(tage).into());
    let cfg = Settings::load();
    zeichne_frist(ui, &cfg);
}

pub(crate) fn zeichne_frist(ui: &AppWindow, cfg: &Settings) {
    let d = ui.global::<Daten>();
    match frist(cfg) {
        Some(t) => {
            d.set_aufbewahrung(FRISTEN.iter().position(|f| *f == t as i64).map_or(-1, |i| i as i32));
            d.set_aufbewahrung_hinweis(frist_satz(t).into());
        }
        None => {
            d.set_aufbewahrung(-1);
            d.set_aufbewahrung_hinweis(tr("the service does not say; it applies the choice once it runs.").into());
        }
    }
}

/// Whether the note folder runs, as far as the daemon said.
pub fn notizordner_an() -> bool {
    NOTIZ.with(|n| n.borrow().as_ref().is_some_and(|v| v.on))
}

/// A note's path inside the folder (`2026/11/x.md`) as a file, while the folder runs.
pub fn notiz_datei(rel: &str) -> Option<PathBuf> {
    let root = NOTIZ.with(|n| n.borrow().as_ref().filter(|v| v.on).map(|v| PathBuf::from(&v.dir)))?;
    Some(rel.split('/').fold(root, |p, part| p.join(part)))
}

/// The note folder as shown: what the daemon runs, else what the config says
/// (the daemon decides an unset `vault` by the archive's age; until it
/// answers the switch shows off).
fn notiz_stand(cfg: &Settings) -> VaultStatus {
    NOTIZ.with(|n| n.borrow().clone()).unwrap_or_else(|| VaultStatus {
        on: cfg.bool("vault", false),
        dir: notizordner(cfg).display().to_string(),
        audio: cfg.bool("vault_audio", true),
    })
}

fn zeichne_notiz(ui: &AppWindow, cfg: &Settings) {
    let d = ui.global::<Daten>();
    let v = notiz_stand(cfg);
    d.set_notiz_an(v.on);
    d.set_notiz_pfad(v.dir.into());
    d.set_notiz_audio(v.audio);
}

/// What the switches, CHANGE and the audio switch do: the config keeps the
/// choice, the running service applies it at once. `ordner`: a new place.
fn notiz_setzen(ui: &AppWindow, an: bool, ordner: Option<PathBuf>, audio: Option<bool>, schluessel: &'static str) {
    let Some((es, st)) = UI_STATE.with(|u| u.borrow().clone()) else { return };
    {
        let mut e = es.borrow_mut();
        e.cfg.set_bool("vault", an);
        if let Some(o) = &ordner {
            e.cfg.set_str("vault_dir", &o.display().to_string());
        }
        if let Some(a) = audio {
            e.cfg.set_bool("vault_audio", a);
        }
        if let Err(err) = e.cfg.save() {
            zeichne_notiz(ui, &e.cfg);
            return crate::fehler(ui, &st.borrow(), &trf("not saved: {error}", &[("error", &err)]));
        }
    }
    let d = ui.global::<Daten>();
    d.set_notiz_laeuft(true);
    d.set_notiz_hinweis("".into());
    let w = ui.as_weak();
    let dir = ordner.map(|o| o.display().to_string());
    std::thread::spawn(move || {
        let r = DIENST.notizordner(an, dir, audio);
        let status = DIENST.status().ok();
        let laeuft = r.is_ok() || DIENST.erreichbar();
        post(&w, move |ui, (es, st)| {
            let d = ui.global::<Daten>();
            d.set_notiz_laeuft(false);
            if status.is_some() {
                NOTIZ.with(|n| *n.borrow_mut() = None);
                crate::kopf_zeigen(ui, status.as_ref());
            }
            let cfg = es.borrow().cfg.clone();
            zeichne_notiz(ui, &cfg);
            let v = notiz_stand(&cfg);
            let (text, fehler) = match r {
                Ok(()) if v.on => (trf("notes are written into {path}.", &[("path", &v.dir)]), false),
                Ok(()) => (tr("note folder off. the notes already there stay.").to_string(), false),
                Err(_) if !laeuft => (tr("saved. the service applies it when it starts.").to_string(), false),
                Err(e) => (trf("the note folder did not switch: {error}", &[("error", &e)]), true),
            };
            d.set_notiz_hinweis(text.into());
            d.set_notiz_fehler(fehler);
            if !fehler {
                ui.invoke_quittiere(schluessel.into());
            }
            let n = st.borrow().recs.iter().filter(|r| r.quelle.is_some()).count();
            auffrischen(ui, &cfg, n);
            let s = st.borrow();
            if s.offen.is_some() {
                crate::zeichne_blatt(ui, &s);
            }
        });
    });
}

/// CHANGE: the system's folder dialog (the desktop portal on Linux), on a
/// thread; nothing happens when it is cancelled.
fn notiz_aendern(ui: &AppWindow) {
    let start = PathBuf::from(ui.global::<Daten>().get_notiz_pfad().as_str());
    let start = start.ancestors().find(|p| p.is_dir()).map(Path::to_path_buf).unwrap_or_else(home);
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let gewaehlt = rfd::FileDialog::new().set_title(tr("note folder")).set_directory(&start).pick_folder();
        let Some(ordner) = gewaehlt else { return };
        post(&w, move |ui, (es, _)| {
            let an = notiz_stand(&es.borrow().cfg).on;
            notiz_setzen(ui, an, Some(ordner), None, "vault");
        });
    });
}

/// Only the sentences on what leaves the computer (a switch changed one).
pub fn auffrischen_verlaesst(ui: &AppWindow, cfg: &Settings) {
    ui.global::<Daten>().set_verlaesst(ModelRc::new(VecModel::from(verlaesst(cfg).into_iter().map(SharedString::from).collect::<Vec<_>>())));
}

/// Fills the page; the sizes follow from a thread.
pub fn auffrischen(ui: &AppWindow, cfg: &Settings, anzahl: usize) {
    let d = ui.global::<Daten>();
    zeichne_notiz(ui, cfg);
    let liste = orte(cfg);
    ORTE.with(|o| *o.borrow_mut() = liste.iter().map(|(_, p, _, _)| p.clone()).collect());
    let zeilen = |groessen: &[String]| -> ModelRc<Ort> {
        let v: Vec<Ort> = liste
            .iter()
            .enumerate()
            .map(|(i, (name, _, text, da))| Ort {
                name: name.into(),
                pfad: text.into(),
                groesse: groessen.get(i).cloned().unwrap_or_default().into(),
                oeffnen: *da,
            })
            .collect();
        ModelRc::new(VecModel::from(v))
    };
    d.set_orte(zeilen(&[]));
    auffrischen_verlaesst(ui, cfg);
    d.set_anzahl(anzahl as i32);
    if d.get_export_ziel().is_empty() {
        d.set_export_ziel(export_vorgabe().display().to_string().into());
    }
    zeichne_frist(ui, cfg);
    absturz_zeigen(ui);
    let pfade: Vec<(PathBuf, bool)> = liste.iter().map(|(_, p, _, da)| (p.clone(), *da)).collect();
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let groessen: Vec<String> =
            pfade.iter().map(|(p, da)| if *da { groesse_text(groesse(p)) } else { String::new() }).collect();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            let d = ui.global::<Daten>();
            let alt = d.get_orte();
            let v: Vec<Ort> = (0..slint::Model::row_count(&alt))
                .filter_map(|i| slint::Model::row_data(&alt, i))
                .enumerate()
                .map(|(i, mut o)| {
                    o.groesse = groessen.get(i).cloned().unwrap_or_default().into();
                    o
                })
                .collect();
            d.set_orte(ModelRc::new(VecModel::from(v)));
        });
    });
}

/// The newest crash report of the last days the user has not seen.
pub fn angebot(dir: &Path) -> Option<CrashInfo> {
    crash::last_unseen(dir, SystemTime::now())
}

fn absturz_text(c: &CrashInfo) -> String {
    trf(
        "{program} {version} stopped on {time}: {message}",
        &[("program", &c.program), ("version", &c.version), ("time", &c.time.replace('T', " ")), ("message", &c.message)],
    )
}

fn absturz_zeigen(ui: &AppWindow) {
    let text = angebot(&paths::crash_dir()).map(|c| absturz_text(&c)).unwrap_or_default();
    ui.global::<Daten>().set_absturz(text.into());
}

/// A crash report nobody has seen yet is offered once, when the app starts.
pub fn absturz_anbieten(ui: &AppWindow) {
    let Some(c) = angebot(&paths::crash_dir()) else { return };
    let text = trf(
        "{report}\n\nthe report stays on this computer; nothing was sent. view it, or pass it on with the diagnostics bundle (settings, data).",
        &[("report", &absturz_text(&c))],
    );
    fragen(ui, Frage::Absturz(c), tr("NURVOICE CRASHED"), &text, "", tr("VIEW"), tr("DISMISS"));
}

/// Marks a report seen: it is not offered again.
pub fn verwerfen(dir: &Path, c: &CrashInfo) {
    if let Err(e) = crash::mark_seen(dir, &c.file) {
        eprintln!("crash report {}: {e}", c.file);
    }
}

fn fragen(ui: &AppWindow, f: Frage, titel: &str, text: &str, wort: &str, ja: &str, zwei: &str) {
    FRAGE.with(|q| *q.borrow_mut() = Some(f));
    ui.set_frage_titel(titel.into());
    ui.set_frage_text(text.into());
    ui.set_frage_wort(wort.into());
    ui.set_frage_ja(ja.into());
    ui.set_frage_zwei(zwei.into());
    // a fresh question: the dialog is built anew and takes the keyboard
    ui.set_frage("".into());
    ui.set_frage("offen".into());
}

/// The question before recording `id` is deleted; `nur_audio`: it has text
/// and audio, so deleting only the audio is offered too.
pub fn frage_eine(ui: &AppWindow, id: i64, was: &str, nur_audio: bool) {
    let text = trf(
        "{what}: goes to the trash, on your other devices too. its note in the note folder is removed; nurvoicectl restore brings it back until the trash is emptied.",
        &[("what", &was)],
    );
    let zwei = if nur_audio { tr("ONLY THE AUDIO") } else { "" };
    // tr("DELETE") is the name of the Delete key (ENTF in German)
    fragen(ui, Frage::Eine(id), tr("DELETE RECORDING"), &text, "", &tr("delete").to_uppercase(), zwei);
}

fn frage_alles(ui: &AppWindow, anzahl: i32) {
    let text = trf(
        "all {count} recordings go to the trash, on your other devices too; their notes in the note folder are removed. nurvoicectl empty-trash deletes them for good. settings and models stay.",
        &[("count", &anzahl)],
    );
    fragen(ui, Frage::Alles, tr("DELETE EVERYTHING"), &text, &tr("delete").to_uppercase(), tr("DELETE ALL"), "");
}

/// Runs `f` on the UI thread with the window and the app state.
fn post(w: &slint::Weak<AppWindow>, f: impl FnOnce(&AppWindow, &crate::Geteilt) + Send + 'static) {
    let w = w.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let (Some(ui), Some(g)) = (w.upgrade(), UI_STATE.with(|u| u.borrow().clone())) {
            f(&ui, &g)
        }
    });
}

fn antwort(ui: &AppWindow, wahl: &str) {
    let Some(f) = FRAGE.with(|q| q.borrow_mut().take()) else {
        ui.set_frage("".into());
        return;
    };
    ui.set_frage("".into());
    if ui.get_einstellungen_offen() {
        ui.invoke_einst_fokus();
    } else {
        ui.invoke_liste_fokus();
    }
    let w = ui.as_weak();
    match (f, wahl) {
        (Frage::Absturz(c), w) => {
            verwerfen(&paths::crash_dir(), &c);
            if w == "ja" {
                zeigen(&paths::crash_dir().join(&c.file));
            }
            absturz_zeigen(ui);
        }
        (Frage::Konfig, answer) => {
            if answer == "ja" && !ui.get_e_konfig_fehler().is_empty() {
                ui.invoke_e_konfig_bestaetigt();
            }
        }
        (_, "nein") => {}
        (Frage::Eine(id), wahl) => {
            let nur_audio = wahl == "zwei";
            std::thread::spawn(move || {
                let r = DIENST.loeschen(id, nur_audio);
                post(&w, move |ui, (_, st)| match r {
                    Ok(_) if nur_audio => crate::toast(ui, &st.borrow(), tr("audio deleted. the text stays.")),
                    Ok(_) => {
                        crate::entfernen(ui, st, id);
                        crate::toast(ui, &st.borrow(), tr("deleted."));
                    }
                    Err(e) => crate::fehler(ui, &st.borrow(), &trf("not deleted: {error}", &[("error", &e)])),
                });
            });
        }
        (Frage::Alles, _) => {
            std::thread::spawn(move || {
                let r = DIENST.alles_loeschen();
                post(&w, move |ui, (es, st)| {
                    match r {
                        Ok(n) => crate::toast(ui, &st.borrow(), &trf("{count} recordings deleted.", &[("count", &n)])),
                        Err(e) => crate::fehler(ui, &st.borrow(), &trf("not deleted: {error}", &[("error", &e)])),
                    }
                    let n = st.borrow().recs.iter().filter(|r| r.quelle.is_some()).count();
                    auffrischen(ui, &es.borrow().cfg, n);
                });
            });
        }
    }
}

/// Exports one recording (`id`) or all into the folder of the page.
pub fn exportieren(ui: &AppWindow, id: Option<i64>) {
    let d = ui.global::<Daten>();
    let ziel = d.get_export_ziel().trim().to_string();
    let ziel = if ziel.is_empty() { export_vorgabe().display().to_string() } else { ziel };
    d.set_export_laeuft(true);
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let _ = std::fs::create_dir_all(&ziel);
        let r = DIENST.exportieren(id, &ziel);
        post(&w, move |ui, (_, st)| {
            let d = ui.global::<Daten>();
            d.set_export_laeuft(false);
            match r {
                Ok(i) => {
                    let text = trf(
                        "{notes} notes and {audio} audio files in {path}",
                        &[("notes", &i.notes), ("audio", &i.audio), ("path", &i.path)],
                    );
                    EXPORT.with(|e| *e.borrow_mut() = Some(PathBuf::from(&i.path)));
                    d.set_export_text(text.into());
                    d.set_export_fertig(true);
                    crate::toast(ui, &st.borrow(), tr("exported."));
                }
                Err(e) => {
                    let text = trf("not exported: {error}", &[("error", &e)]);
                    d.set_export_text(text.clone().into());
                    d.set_export_fertig(false);
                    crate::fehler(ui, &st.borrow(), &text);
                }
            }
        });
    });
}

fn diagnose(ui: &AppWindow) {
    let d = ui.global::<Daten>();
    d.set_diagnose_laeuft(true);
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let r = DIENST.diagnose();
        post(&w, move |ui, (_, st)| {
            let d = ui.global::<Daten>();
            d.set_diagnose_laeuft(false);
            match r {
                Ok(i) => {
                    DIAGNOSE.with(|p| *p.borrow_mut() = Some(PathBuf::from(&i.path)));
                    d.set_diagnose_pfad(i.path.into());
                    crate::toast(ui, &st.borrow(), tr("diagnostics bundle saved."));
                }
                Err(e) => crate::fehler(ui, &st.borrow(), &trf("no diagnostics bundle: {error}", &[("error", &e)])),
            }
        });
    });
}

/// Binds the page's callbacks and the question's answer.
pub fn verbinden(ui: &AppWindow) {
    let d = ui.global::<Daten>();
    {
        let w = ui.as_weak();
        d.on_notiz_schalten(move || {
            let Some(ui) = w.upgrade() else { return };
            let Some((es, _)) = UI_STATE.with(|u| u.borrow().clone()) else { return };
            let an = !notiz_stand(&es.borrow().cfg).on;
            notiz_setzen(&ui, an, None, None, "vault");
        });
    }
    {
        let w = ui.as_weak();
        d.on_notiz_audio_schalten(move || {
            let Some(ui) = w.upgrade() else { return };
            let Some((es, _)) = UI_STATE.with(|u| u.borrow().clone()) else { return };
            let v = notiz_stand(&es.borrow().cfg);
            notiz_setzen(&ui, v.on, None, Some(!v.audio), "vault_audio");
        });
    }
    {
        let w = ui.as_weak();
        d.on_notiz_aendern(move || {
            if let Some(ui) = w.upgrade() {
                notiz_aendern(&ui);
            }
        });
    }
    {
        let w = ui.as_weak();
        d.on_notiz_oeffnen(move || {
            let Some(ui) = w.upgrade() else { return };
            let p = PathBuf::from(ui.global::<Daten>().get_notiz_pfad().as_str());
            if p.is_dir() {
                zeigen(&p);
            }
        });
    }
    d.on_ort_oeffnen(|i| {
        if let Some(p) = ORTE.with(|o| o.borrow().get(i.max(0) as usize).cloned()) {
            zeigen(&p);
        }
    });
    {
        let w = ui.as_weak();
        d.on_aufbewahrung_waehlen(move |i| {
            if let Some(ui) = w.upgrade() {
                ui.invoke_e_wahl("snippet_audio_days".into(), i);
            }
        });
    }
    {
        let w = ui.as_weak();
        d.on_exportieren(move || {
            if let Some(ui) = w.upgrade() {
                exportieren(&ui, None);
            }
        });
    }
    d.on_export_oeffnen(|| {
        if let Some(p) = EXPORT.with(|e| e.borrow().clone()) {
            zeigen(&p);
        }
    });
    {
        let w = ui.as_weak();
        d.on_diagnose(move || {
            if let Some(ui) = w.upgrade() {
                diagnose(&ui);
            }
        });
    }
    d.on_diagnose_oeffnen(|| {
        if let Some(dir) = DIAGNOSE.with(|p| p.borrow().clone()).and_then(|p| p.parent().map(Path::to_path_buf)) {
            zeigen(&dir);
        }
    });
    {
        let w = ui.as_weak();
        d.on_absturz_ansehen(move || {
            let Some(ui) = w.upgrade() else { return };
            if let Some(c) = angebot(&paths::crash_dir()) {
                verwerfen(&paths::crash_dir(), &c);
                zeigen(&paths::crash_dir().join(&c.file));
            }
            absturz_zeigen(&ui);
        });
    }
    {
        let w = ui.as_weak();
        d.on_absturz_verwerfen(move || {
            let Some(ui) = w.upgrade() else { return };
            if let Some(c) = angebot(&paths::crash_dir()) {
                verwerfen(&paths::crash_dir(), &c);
            }
            absturz_zeigen(&ui);
        });
    }
    {
        let w = ui.as_weak();
        d.on_alles_loeschen(move || {
            if let Some(ui) = w.upgrade() {
                let n = ui.global::<Daten>().get_anzahl();
                frage_alles(&ui, n);
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_e_konfig_reset(move || {
            if let Some(ui) = w.upgrade() && !ui.get_e_konfig_fehler().is_empty() {
                fragen(&ui, Frage::Konfig, tr("RESET SETTINGS?"),
                    tr("the default retention period may delete old snippet audio."), "", tr("RESET"), "");
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_frage_antwort(move |wahl| {
            if let Some(ui) = w.upgrade() {
                antwort(&ui, &wahl);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_base::crash::Report;
    use std::time::Duration;

    #[test]
    fn an_unseen_crash_report_is_offered_once() {
        let dir = std::env::temp_dir().join(format!("nurvoice-ui-crash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(angebot(&dir).is_none(), "nothing without a report");
        let report = Report {
            program: "nurvoiced".into(),
            version: "0.1.0".into(),
            time: SystemTime::now() - Duration::from_secs(60),
            platform: "test".into(),
            thread: "main".into(),
            location: "service.rs:1".into(),
            message: "gestellter absturz".into(),
            backtrace: String::new(),
        };
        crash::write(&dir, &report).unwrap();
        let c = angebot(&dir).expect("the staged report is offered");
        assert_eq!((c.program.as_str(), c.message.as_str()), ("nurvoiced", "gestellter absturz"));
        assert!(absturz_text(&c).contains("gestellter absturz"));
        verwerfen(&dir, &c);
        assert!(angebot(&dir).is_none(), "once answered, never again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sizes_and_hosts_read_well() {
        assert_eq!(groesse_text(None), "—");
        assert_eq!(groesse_text(Some(512)), "512 B");
        assert_eq!(groesse_text(Some(1_400_000_000)), crate::dezimal("1.4".into()) + " GB");
        assert_eq!(groesse_text(Some(312_000_000)), "312 MB");
        assert_eq!(host("https://user:pw@api.example.com:443/v1?x=1"), "api.example.com:443");
        assert_eq!(host("http://localhost:11434"), "localhost:11434");
    }

    #[test]
    fn what_leaves_the_computer_follows_the_ai_setting() {
        let off = Settings::from_str("");
        let v = verlaesst(&off);
        assert_eq!(v.len(), 4);
        assert!(v[1].contains("off"), "{v:?}");
        let on = Settings::from_str("[ai]\nenabled = true\nprovider = \"openai\"\nurl = \"https://api.example.com\"\ntitle_model = \"m\"\n");
        assert!(verlaesst(&on)[1].contains("api.example.com"), "{:?}", verlaesst(&on));
        let program = Settings::from_str("[ai]\nenabled = true\nprovider = \"program\"\ncommand = \"/usr/bin/claude\"\n");
        assert!(verlaesst(&program)[1].contains("claude"), "{:?}", verlaesst(&program));
    }

    #[test]
    fn what_the_node_sends_out_is_listed_while_it_is_on() {
        let n = |text: &str| verlaesst(&Settings::from_str(text)).len();
        let base = n("");
        assert_eq!(n("[node]\nenabled = false\niroh = true\n"), base, "an off node sends nothing");
        let on = Settings::from_str(
            "[node]\nenabled = true\niroh = true\nrelays = [\"https://relay.example\"]\n\
             [node.notify]\nconnect_url = \"https://connect.example/nv\"\n\
             [[node.notify.ntfy]]\nurl = \"https://ntfy.example/topic\"\n\
             [[node.peers]]\nurl = \"https://server.example:7473\"\ntoken = \"t\"\n",
        );
        let v = verlaesst(&on);
        assert_eq!(v.len(), base + 5, "{v:?}");
        let all = v.join("\n");
        for want in ["relay.example", "public relays", "connect.example", "end-to-end", "1 other", "ntfy.example"] {
            assert!(all.contains(want), "{want}: {v:?}");
        }
        assert!(v.last().unwrap().contains("nothing else"), "{v:?}");
        let plain = Settings::from_str("[node]\nenabled = true\nrelays = [\"none\"]\niroh = true\nbridge = false\n[node.notify]\nconnect_url = \"https://c.example\"\n");
        let plain = verlaesst(&plain).join("\n");
        assert!(!plain.contains("iroh:") && !plain.contains("end-to-end"), "{plain}");
    }

    #[test]
    fn the_update_check_is_named_with_its_state() {
        let off = Settings::from_str("");
        assert!(verlaesst(&off).iter().any(|z| z.contains("update check is off")), "{:?}", verlaesst(&off));
        let on = Settings::from_str("update_check = true\n");
        assert!(update_satz(&on, false).contains("api.github.com"), "{}", update_satz(&on, false));
        let mirror = Settings::from_str("update_check = true\nupdate_url = \"https://mirror.example/api/latest\"\n");
        assert!(update_satz(&mirror, false).contains("mirror.example"));
        assert!(update_satz(&on, true).contains("packages"), "a package never looks, even when on");
    }

    #[test]
    fn the_retention_sentence() {
        assert!(frist_satz(0).contains("for good"));
        assert!(frist_satz(30).contains("30"));
    }
}
