//! New versions: the notice above the list, the settings page "updates" and
//! the self-update.
//!
//! Off unless `update_check = true` (the assistant asks once; only YES
//! writes it). Then the app, never the service, asks the release endpoint
//! when it starts, at most once in 24 hours; CHECK NOW asks once by hand.
//! `update_auto = true` installs what it finds once the service is idle (no
//! recording, gespräch, microphone test or transcription). `update_channel`
//! picks stable, beta or dev; without it a build follows the channel of its
//! own version.
//!
//! Installing: Windows downloads the setup and runs it silently (it stops
//! service and app and starts both again), an AppImage replaces itself;
//! both only after the signature check of nurvoice_models::update. A package
//! or source installation shows the command that updates it.
//!
//! What the last lookup found and the dismissed versions live in
//! `update.toml` in the data folder, not in config.toml, which the service
//! reads. Requests carry no credentials.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nurvoice_base::i18n::{tr, trf};
use nurvoice_base::ipc::StatusInfo;
use nurvoice_models::release;
use nurvoice_models::update::{self as upd, Channel, Kind, Published};
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};

use crate::settings::Settings;
use crate::{AppWindow, Neuheit, UpdVersion};

/// The config key that switches the lookup on.
pub const SCHLUESSEL: &str = "update_check";
/// Installs what the lookup finds, when the service is idle.
pub const AUTO: &str = "update_auto";
/// stable, beta or dev.
pub const KANAL: &str = "update_channel";
/// Config key for another endpoint (a mirror, a test server).
pub const URL_SCHLUESSEL: &str = "update_url";
/// The endpoint the lookup asks unless `update_url` names another: the list
/// of releases.
pub const RELEASES: &str = "https://api.github.com/repos/NurRobin/NurVoice/releases?per_page=30";
const ABSTAND: u64 = 24 * 3600;
const ZEIT: Duration = Duration::from_secs(5);
/// How often automatic mode looks whether the service has become idle.
const RUHE_PRUEFEN: Duration = Duration::from_secs(60);

/// The version this program is.
pub fn eigene() -> &'static str {
    nurvoice_base::VERSION
}

/// Installed through the system's packages (pacman, apt): the program lies
/// under /usr, not /usr/local. Those never look for new versions by
/// themselves.
pub fn paket(programm: &Path) -> bool {
    cfg!(unix) && programm.starts_with("/usr") && !programm.starts_with("/usr/local")
}

/// Where this program runs from; `NV_PROGRAMM` stands in for it in tests.
fn programm() -> PathBuf {
    if let Some(p) = std::env::var_os("NV_PROGRAMM") {
        return PathBuf::from(p);
    }
    std::env::current_exe().map(|p| p.canonicalize().unwrap_or(p)).unwrap_or_default()
}

pub fn paketinstallation() -> bool {
    paket(&programm())
}

/// How this installation gets a new version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Art {
    /// Windows: the setup, silently
    Setup,
    /// the AppImage file at this path replaces itself
    AppImage(PathBuf),
    /// a Debian package
    Deb,
    /// an Arch package
    Arch,
    /// built from the repository (scripts/install.sh)
    Quelle,
}

impl Art {
    /// The file a release offers for it; none for the package managers.
    pub fn kind(&self) -> Option<Kind> {
        match self {
            Art::Setup => Some(Kind::WindowsSetup),
            Art::AppImage(_) => Some(Kind::AppImage),
            _ => None,
        }
    }

    /// The command that updates a package or source installation to `v`.
    pub fn befehl(&self, v: &str) -> Option<String> {
        let v = release::plain(v);
        match self {
            Art::Deb => Some(format!("sudo apt install ./nurvoice_{v}_amd64.deb")),
            Art::Arch => Some(format!("sudo pacman -U nurvoice-{v}-1-x86_64.pkg.tar.zst")),
            Art::Quelle => Some("git pull && scripts/install.sh && scripts/install-ui.sh".into()),
            _ => None,
        }
    }

    fn name(&self) -> String {
        match self {
            Art::Setup => tr("windows, installed by the setup: updates install themselves.").into(),
            Art::AppImage(p) => trf("appimage {path}: updates replace the file.", &[("path", &p.display())]),
            Art::Deb => tr("debian package: download the .deb from the release page, then:").into(),
            Art::Arch => tr("arch package: download the package from the release page, then:").into(),
            Art::Quelle => tr("built from source: in the NurVoice folder:").into(),
        }
    }
}

/// The AppImage this program runs from. The runtime names its file in
/// `APPIMAGE` and its mount point in `APPDIR`, and every program started
/// from an AppImage inherits both: a NurVoice from a package, opened in a
/// terminal that is itself an AppImage, would otherwise take that file for
/// its own and replace it with an update. So the program has to lie in the
/// mount point. A test build has no mount point and takes `APPIMAGE` alone.
pub fn appimage() -> Option<PathBuf> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    appimage_of(var("APPIMAGE"), var("APPDIR"), std::env::current_exe().ok(), cfg!(debug_assertions))
}

fn appimage_of(appimage: Option<PathBuf>, appdir: Option<PathBuf>, exe: Option<PathBuf>, test_build: bool) -> Option<PathBuf> {
    let file = appimage?;
    if test_build {
        return Some(file);
    }
    let real = |p: PathBuf| p.canonicalize().unwrap_or(p);
    (real(exe?).starts_with(real(appdir?)) && file.is_file()).then_some(file)
}

/// The kind of this installation.
pub fn art() -> Art {
    if cfg!(windows) {
        return Art::Setup;
    }
    if let Some(a) = appimage() {
        return Art::AppImage(a);
    }
    if paketinstallation() {
        if Path::new("/var/lib/dpkg/info/nurvoice.list").exists() {
            return Art::Deb;
        }
        return Art::Arch;
    }
    Art::Quelle
}

/// Seconds since 1970; `NV_UHR` sets the clock in tests.
fn jetzt() -> u64 {
    if let Some(t) = std::env::var("NV_UHR").ok().and_then(|v| v.parse().ok()) {
        return t;
    }
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// What the last lookup found.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stand {
    /// when the endpoint was last asked (also after a failure), 0 = never
    #[serde(default)]
    pub geprueft: u64,
    /// the newest version of the channel
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub neueste: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seite: Option<String>,
    /// the channel `neueste` belongs to
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kanal: Option<String>,
    /// versions whose line was closed
    #[serde(default)]
    pub weggeklickt: Vec<String>,
}

fn datei() -> PathBuf {
    nurvoice_base::paths::data_root().join("update.toml")
}

impl Stand {
    pub fn laden() -> Self {
        std::fs::read_to_string(datei()).ok().and_then(|t| toml::from_str(&t).ok()).unwrap_or_default()
    }

    fn speichern(&self) {
        let p = datei();
        let r = p.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| {
            let tmp = p.with_extension("toml.tmp");
            std::fs::write(&tmp, toml::to_string(self).unwrap_or_default())?;
            std::fs::rename(tmp, &p)
        });
        if let Err(e) = r {
            eprintln!("update check: {} not written: {e}", p.display());
        }
    }

    /// The line to show: a version newer than this program that nobody closed.
    pub fn hinweis(&self, eigene: &str) -> Option<(String, String)> {
        let v = self.neueste.as_ref()?;
        if !release::newer(v, eigene) || self.weggeklickt.contains(v) {
            return None;
        }
        Some((v.clone(), self.seite.clone().unwrap_or_default()))
    }

    /// Takes a lookup's result for channel `c`. A failure keeps what an
    /// earlier one found.
    fn eintragen(&mut self, wann: u64, c: Channel, r: &Result<Vec<Published>, release::ReleaseError>) {
        self.geprueft = wann;
        match r {
            Ok(l) => {
                let n = upd::in_channel(l, c).into_iter().next();
                self.neueste = n.as_ref().map(|r| r.version.clone());
                self.seite = n.map(|r| r.page);
                self.kanal = Some(c.key().into());
            }
            // nothing published: nothing new
            Err(release::ReleaseError::NotFound) => {
                self.neueste = None;
                self.seite = None;
            }
            Err(_) => {}
        }
    }
}

/// Whether the start of the app asks the endpoint now.
pub fn faellig(cfg: &Settings, paket: bool, stand: &Stand, jetzt: u64) -> bool {
    if paket || !cfg.bool(SCHLUESSEL, false) {
        return false;
    }
    // a clock set back counts as due, or it would never ask again
    stand.geprueft == 0 || jetzt < stand.geprueft || jetzt - stand.geprueft >= ABSTAND
}

pub fn adresse(cfg: &Settings) -> String {
    let u = cfg.string(URL_SCHLUESSEL, "");
    if u.trim().is_empty() { RELEASES.into() } else { u.trim().into() }
}

/// The channel: the config's, else the one of this build's version.
pub fn kanal(cfg: &Settings) -> Channel {
    Channel::from_key(&cfg.string(KANAL, "")).unwrap_or_else(|| Channel::of_version(eigene()))
}

/// 0 off, 1 notify, 2 install automatically.
pub fn modus(cfg: &Settings) -> i32 {
    match (cfg.bool(SCHLUESSEL, false), cfg.bool(AUTO, false)) {
        (false, _) => 0,
        (true, false) => 1,
        (true, true) => 2,
    }
}

/// Writes the mode: off removes both keys and forgets what was found.
pub fn modus_setzen(cfg: &mut Settings, m: i32) {
    schalten(cfg, m > 0);
    if m == 2 {
        cfg.set_bool(AUTO, true);
    } else {
        cfg.remove(AUTO);
    }
}

/// The keys a release may be signed with (release key for stable and beta,
/// dev key for the release dev only). A debug build takes one throwaway key
/// for both from `NV_UPDATE_SCHLUESSEL` (tests); a release build knows only
/// the built-in ones.
fn schluessel() -> upd::Keys {
    if cfg!(debug_assertions)
        && let Ok(k) = std::env::var("NV_UPDATE_SCHLUESSEL")
    {
        return upd::Keys { release: k.clone(), dev: k };
    }
    upd::Keys::builtin()
}

/// Downloads go into the user's own data folder, never the shared temp
/// folder another user could prepare.
fn download_ordner() -> PathBuf {
    nurvoice_base::paths::data_root().join("update")
}

/// Whether the service is idle enough to be replaced: no recording, no
/// gespräch, no microphone test, no transcription. A service that does not
/// answer has nothing to lose.
pub fn ruhig(s: Option<&StatusInfo>) -> bool {
    match s {
        None => true,
        Some(s) => !s.recording() && s.meeting.is_none() && s.queued_job_running.is_none(),
    }
}

fn dienst_ruhig() -> bool {
    ruhig(crate::dienst::DIENST.status().ok().as_ref())
}

thread_local! {
    /// the last list the endpoint gave, for the page
    static LISTE: RefCell<Vec<Published>> = const { RefCell::new(Vec::new()) };
    /// the cancel flag of a running update
    static LAUF: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
    /// the version whose installation failed, for AGAIN
    static ERNEUT: RefCell<Option<Published>> = const { RefCell::new(None) };
    /// automatic mode waits for the service to become idle
    static WARTEN: RefCell<Option<Timer>> = const { RefCell::new(None) };
}

/// The line in the window, from what is stored.
pub fn zeigen(ui: &AppWindow) {
    let n = ui.global::<Neuheit>();
    let an = !paketinstallation() && Settings::load().bool(SCHLUESSEL, false);
    match Stand::laden().hinweis(eigene()).filter(|_| an) {
        Some((v, seite)) => {
            n.set_version(v.into());
            n.set_seite(seite.into());
        }
        None => n.set_version("".into()),
    }
    n.set_kann(art().kind().is_some());
}

/// On start: the stored line, and a lookup when one is due. The answer
/// comes back on a thread; a failure leaves one line in the log.
pub fn beim_start(ui: &AppWindow) {
    let paket = paketinstallation();
    let n = ui.global::<Neuheit>();
    n.set_paket(art().kind().is_none());
    n.set_eigene(eigene().into());
    zeigen(ui);
    let cfg = Settings::load();
    einst(ui, &cfg);
    if faellig(&cfg, paket, &Stand::laden(), jetzt()) {
        nachsehen(ui, &cfg, false);
    } else if modus(&cfg) == 2 {
        auto_planen(ui);
    }
}

/// One lookup. `von_hand`: CHECK NOW, which says what came out.
fn nachsehen(ui: &AppWindow, cfg: &Settings, von_hand: bool) {
    let url = adresse(cfg);
    let c = kanal(cfg);
    let w = ui.as_weak();
    ui.global::<Neuheit>().set_sucht(true);
    std::thread::spawn(move || {
        let r = upd::list(&url, ZEIT);
        match &r {
            Ok(l) => match upd::in_channel(l, c).first() {
                Some(n) => eprintln!("update check: newest release {} ({})", n.version, c.key()),
                None => eprintln!("update check: nothing in channel {}", c.key()),
            },
            Err(e) => eprintln!("update check: {e}"),
        }
        let _ = slint::invoke_from_event_loop(move || {
            let mut stand = Stand::laden();
            stand.eintragen(jetzt(), c, &r);
            stand.speichern();
            let Some(ui) = w.upgrade() else { return };
            let n = ui.global::<Neuheit>();
            n.set_sucht(false);
            if let Ok(l) = &r {
                LISTE.with(|x| *x.borrow_mut() = l.clone());
            }
            if von_hand {
                n.set_ergebnis(ergebnis_text(c, &r).into());
            }
            liste_zeigen(&ui);
            zeigen(&ui);
            // "last looked" under the mode
            einst(&ui, &Settings::load());
            // UPDATE NOW before the list was there; NV_UPDATE_TUN=jetzt in tests
            let weiter = WEITER.with(|w| w.replace(false)) || std::env::var("NV_UPDATE_TUN").as_deref() == Ok("jetzt");
            if weiter && let Some(r) = neueste_neuere() {
                installieren(&ui, r);
            } else if modus(&Settings::load()) == 2 {
                auto_planen(&ui);
            }
        });
    });
}

/// What CHECK NOW found, in one sentence.
fn ergebnis_text(c: Channel, r: &Result<Vec<Published>, release::ReleaseError>) -> String {
    match r {
        Ok(l) => match upd::in_channel(l, c).first() {
            Some(n) if release::newer(&n.version, eigene()) => trf("version {version} is out.", &[("version", &n.version)]),
            _ => trf("{version} is the newest version.", &[("version", &eigene())]),
        },
        Err(release::ReleaseError::NotFound) => tr("the release page shows nothing: no versions published yet.").into(),
        Err(_) => tr("could not reach the release page; see the log.").into(),
    }
}

/// The versions of the channel on the page.
fn liste_zeigen(ui: &AppWindow) {
    let c = kanal(&Settings::load());
    let v: Vec<UpdVersion> = LISTE.with(|l| {
        upd::in_channel(&l.borrow(), c)
            .into_iter()
            .map(|r| {
                let art = if release::newer(&r.version, eigene()) {
                    "neu"
                } else if release::newer(eigene(), &r.version) {
                    "alt"
                } else {
                    "jetzt"
                };
                UpdVersion { version: r.version.into(), art: art.into(), dev: r.dev }
            })
            .collect()
    });
    let n = ui.global::<Neuheit>();
    n.set_zurueck(-1);
    n.set_versionen(ModelRc::new(VecModel::from(v)));
}

/// The sentence under the mode.
pub fn zustand_text(cfg: &Settings) -> String {
    if paketinstallation() && !cfg.bool(SCHLUESSEL, false) {
        return tr("installed from a package: your system brings new versions.").into();
    }
    let s = Stand::laden();
    let wann = if s.geprueft == 0 {
        tr("not looked yet.").to_string()
    } else {
        trf("last looked {date}.", &[("date", &wann_text(s.geprueft))])
    };
    match modus(cfg) {
        0 => trf("this is {version}. off: the app does not look by itself.", &[("version", &eigene())]),
        1 => trf("this is {version}. at most once a day when the app starts; {when}", &[("version", &eigene()), ("when", &wann)]),
        _ => trf(
            "this is {version}. looks at most once a day when the app starts and installs what it finds once nothing records; {when}",
            &[("version", &eigene()), ("when", &wann)],
        ),
    }
}

/// "nov 14, 3:05 pm" in the local time.
pub fn wann_text(ts: u64) -> String {
    let (day, vor, jahr, t) = tag_von(ts);
    nurvoice_base::datetime::date_time(day, vor, jahr, t.hour(), t.minute())
}

/// `wann_text`, for a day before yesterday the date alone.
pub fn wann_kurz(ts: u64) -> String {
    let (day, vor, jahr, _) = tag_von(ts);
    if vor > 1 { nurvoice_base::datetime::short_date(day, vor, jahr) } else { wann_text(ts) }
}

/// The local day of `ts`, how many days ago that was, this year, and `ts` in local time.
fn tag_von(ts: u64) -> (nurvoice_base::datetime::Day, i64, i32, time::OffsetDateTime) {
    let off = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
    let t = time::OffsetDateTime::from_unix_timestamp(ts as i64).unwrap_or(time::OffsetDateTime::UNIX_EPOCH).to_offset(off);
    let heute = time::OffsetDateTime::from_unix_timestamp(jetzt() as i64).unwrap_or(time::OffsetDateTime::UNIX_EPOCH).to_offset(off).date();
    let d = t.date();
    let day = nurvoice_base::datetime::Day { year: d.year(), month: u8::from(d.month()), day: d.day(), weekday: d.weekday().number_days_from_monday() };
    (day, (heute - d).whole_days(), heute.year(), t)
}

/// The settings switch: on writes `update_check = true`; off removes the key
/// and forgets what was found.
pub fn schalten(cfg: &mut Settings, an: bool) {
    if an {
        cfg.set_bool(SCHLUESSEL, true);
    } else {
        cfg.remove(SCHLUESSEL);
        let mut s = Stand::laden();
        if s.neueste.is_some() {
            s.neueste = None;
            s.seite = None;
            s.speichern();
        }
    }
}

/// The settings page from the config.
pub fn einst(ui: &AppWindow, cfg: &Settings) {
    let n = ui.global::<Neuheit>();
    let a = art();
    n.set_an(cfg.bool(SCHLUESSEL, false));
    n.set_modus(modus(cfg));
    n.set_kanal(Channel::ALL.iter().position(|c| *c == kanal(cfg)).unwrap_or(0) as i32);
    n.set_zustand(zustand_text(cfg).into());
    n.set_art(a.name().into());
    let v = Stand::laden().neueste.unwrap_or_else(|| eigene().to_string());
    n.set_befehl(a.befehl(&v).unwrap_or_default().into());
}

// ------------------------------------------------------------- installing

fn status(ui: &AppWindow, schritt: &str, fortschritt: f32) {
    let n = ui.global::<Neuheit>();
    n.set_schritt(schritt.into());
    n.set_fortschritt(fortschritt);
}

fn fehlschlag(ui: &AppWindow, text: &str) {
    ERNEUT.with(|e| *e.borrow_mut() = None);
    gescheitert(ui, text);
}

/// An installation failed: the error, and AGAIN for the same version.
fn gescheitert(ui: &AppWindow, text: &str) {
    eprintln!("update: {text}");
    LAUF.with(|l| *l.borrow_mut() = None);
    let n = ui.global::<Neuheit>();
    n.set_laeuft(false);
    n.set_fehler(text.into());
    n.set_erneut(ERNEUT.with(|e| e.borrow().is_some()));
}

/// The newest version of the channel, if it is newer than this program.
fn neueste_neuere() -> Option<Published> {
    let c = kanal(&Settings::load());
    LISTE.with(|l| upd::in_channel(&l.borrow(), c).into_iter().next()).filter(|r| release::newer(&r.version, eigene()))
}

/// UPDATE NOW: the newest newer version of the channel; when the line came
/// from an earlier start, the list is fetched first.
fn aktualisieren(ui: &AppWindow) {
    match neueste_neuere() {
        Some(r) => installieren(ui, r),
        None if !ui.global::<Neuheit>().get_sucht() => {
            WEITER.with(|w| w.set(true));
            nachsehen(ui, &Settings::load(), true);
        }
        None => {}
    }
}

thread_local! {
    /// after the next lookup: install its newest version, if newer
    static WEITER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Downloads, verifies and installs `r`.
fn installieren(ui: &AppWindow, r: Published) {
    let a = art();
    let Some(kind) = a.kind() else { return };
    if LAUF.with(|l| l.borrow().is_some()) {
        return;
    }
    let n = ui.global::<Neuheit>();
    n.set_fehler("".into());
    n.set_erneut(false);
    let Some(asset) = kind.pick(&r).cloned() else {
        return fehlschlag(ui, &trf("{version} has no file for this system.", &[("version", &r.version)]));
    };
    ERNEUT.with(|e| *e.borrow_mut() = Some(r.clone()));
    if !dienst_ruhig() {
        return gescheitert(ui, tr("something records or transcribes right now; update when it is done."));
    }
    let cancel = Arc::new(AtomicBool::new(false));
    LAUF.with(|l| *l.borrow_mut() = Some(cancel.clone()));
    n.set_laeuft(true);
    status(ui, &trf("downloading {version}…", &[("version", &r.version)]), -1.0);
    let w = ui.as_weak();
    let fetch = upd::Fetch;
    eprintln!("update: {} from {}", r.version, asset.name);
    std::thread::spawn(move || {
        let w2 = w.clone();
        let version = r.version.clone();
        let mut zuletzt = std::time::Instant::now();
        let mut fortschritt = |done: u64, total: u64| {
            if zuletzt.elapsed() < Duration::from_millis(150) {
                return;
            }
            zuletzt = std::time::Instant::now();
            let (w, v) = (w2.clone(), version.clone());
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = w.upgrade() {
                    let mb = |b: u64| nurvoice_base::i18n::decimal(format!("{:.1}", b as f64 / 1048576.0));
                    let t = trf("downloading {version}: {done} of {total} MB", &[("version", &v), ("done", &mb(done)), ("total", &mb(total))]);
                    status(&ui, &t, if total > 0 { done as f32 / total as f32 } else { -1.0 });
                }
            });
        };
        let keys = schluessel();
        let res = upd::private_dir(&download_ordner()).and_then(|dir| fetch.verified(&r, &asset, &keys, &dir, &cancel, &mut fortschritt));
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            match res {
                Err(e) => gescheitert(&ui, &e.to_string()),
                Ok(v) => {
                    eprintln!("update: {} verified", v.path.display());
                    anwenden(&ui, &a, &r.version, &v);
                }
            }
        });
    });
}

/// Puts the verified file in place and restarts.
fn anwenden(ui: &AppWindow, a: &Art, version: &str, v: &upd::Verified) {
    // the last chance: a recording may have started during the download
    if !dienst_ruhig() {
        return gescheitert(ui, tr("something records or transcribes right now; update when it is done."));
    }
    status(ui, &trf("installing {version}; nurvoice starts again by itself.", &[("version", &version)]), 1.0);
    let r = match a {
        // hashed once more right before it runs
        Art::Setup => v.check(&v.path).map_err(|e| std::io::Error::other(e.to_string())).and_then(|_| setup_starten(&v.path)),
        Art::AppImage(ziel) => appimage_ersetzen(v, ziel).and_then(|_| {
            // the service runs from the AppImage file: restart it from the new one
            crate::settings::restart_service();
            appimage_starten(ziel)
        }),
        _ => return,
    };
    match r {
        Ok(()) => {
            eprintln!("update: {version} installed, quitting");
            LAUF.with(|l| *l.borrow_mut() = None);
            // the setup ends this process anyway; leave first so it needs not
            Timer::single_shot(Duration::from_millis(800), || {
                let _ = slint::quit_event_loop();
            });
        }
        Err(e) => gescheitert(ui, &trf("not installed: {error}", &[("error", &e)])),
    }
}

/// Starts the setup on its own: `/VERYSILENT` without `/NOSTART`, so it stops
/// service and app, installs and starts both again.
fn setup_starten(exe: &Path) -> std::io::Result<()> {
    let log = exe.with_extension("log");
    let mut c = std::process::Command::new(exe);
    c.args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"]).arg(format!("/LOG={}", log.display()));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP: it outlives this app
        c.creation_flags(0x0000_0008 | 0x0000_0200);
    }
    c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    c.spawn().map(|_| ())
}

/// Replaces the AppImage at `ziel` with the verified download: a new copy
/// next to it (never following a file someone put there), hashed again,
/// then one rename, so the file is either the old or the new one, never half.
pub fn appimage_ersetzen(v: &upd::Verified, ziel: &Path) -> std::io::Result<()> {
    let name = ziel.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "NurVoice.AppImage".into());
    let tmp = ziel.with_file_name(format!(".{name}.update"));
    let _ = std::fs::remove_file(&tmp);
    let r = (|| {
        let mut opt = std::fs::OpenOptions::new();
        opt.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opt.mode(0o700);
        }
        let mut out = opt.open(&tmp)?;
        std::io::copy(&mut std::fs::File::open(&v.path)?, &mut out)?;
        out.sync_all()?;
        drop(out);
        // what becomes the AppImage is what was verified
        v.check(&tmp).map_err(|e| std::io::Error::other(e.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::rename(&tmp, ziel)?;
        if let Some(d) = ziel.parent() {
            // the rename itself on disk
            let _ = std::fs::File::open(d).and_then(|f| f.sync_all());
        }
        Ok(())
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    let _ = std::fs::remove_file(&v.path);
    r
}

fn appimage_starten(ziel: &Path) -> std::io::Result<()> {
    std::process::Command::new(ziel)
        .env_remove("APPIMAGE")
        .env_remove("APPDIR")
        .stdin(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

/// Automatic mode: the newest newer version once the service is idle,
/// looked at every minute until then.
fn auto_planen(ui: &AppWindow) {
    if art().kind().is_none() || LAUF.with(|l| l.borrow().is_some()) {
        return;
    }
    let Some((v, _)) = Stand::laden().hinweis(eigene()) else { return };
    let w = ui.as_weak();
    let versuch = move || {
        let Some(ui) = w.upgrade() else { return };
        if modus(&Settings::load()) != 2 || LAUF.with(|l| l.borrow().is_some()) {
            WARTEN.with(|t| *t.borrow_mut() = None);
            return;
        }
        if !dienst_ruhig() {
            eprintln!("update: {v} waits for the service to be idle");
            return;
        }
        WARTEN.with(|t| *t.borrow_mut() = None);
        let ziel = LISTE.with(|l| l.borrow().iter().find(|r| r.version == v).cloned());
        match ziel {
            Some(r) => installieren(&ui, r),
            // found on an earlier start: the list first
            None => aktualisieren(&ui),
        }
    };
    let t = Timer::default();
    t.start(TimerMode::Repeated, RUHE_PRUEFEN, versuch.clone());
    WARTEN.with(|x| *x.borrow_mut() = Some(t));
    // the first try right away
    Timer::single_shot(Duration::from_millis(500), versuch);
}

/// The callbacks of the global `Neuheit`.
pub fn verbinden(ui: &AppWindow) {
    let n = ui.global::<Neuheit>();
    let w = ui.as_weak();
    n.on_wegklicken({
        let w = w.clone();
        move || {
            let Some(ui) = w.upgrade() else { return };
            let mut s = Stand::laden();
            if let Some(v) = s.neueste.clone()
                && !s.weggeklickt.contains(&v)
            {
                s.weggeklickt.push(v);
                s.speichern();
            }
            zeigen(&ui);
        }
    });
    n.on_seite_oeffnen({
        let w = w.clone();
        move || {
            let Some(ui) = w.upgrade() else { return };
            let seite = ui.global::<Neuheit>().get_seite().to_string();
            if seite.starts_with("https://") || seite.starts_with("http://") {
                crate::daten::oeffnen(&seite);
            }
        }
    });
    n.on_jetzt({
        let w = w.clone();
        move || {
            let Some(ui) = w.upgrade() else { return };
            if ui.global::<Neuheit>().get_sucht() {
                return;
            }
            nachsehen(&ui, &Settings::load(), true);
        }
    });
    n.on_kanal_waehlen({
        let w = w.clone();
        move |i| {
            let Some(ui) = w.upgrade() else { return };
            let Some(c) = Channel::ALL.get(i as usize).copied() else { return };
            let mut cfg = Settings::load();
            cfg.set_str(KANAL, c.key());
            if let Err(e) = cfg.save() {
                einst(&ui, &cfg);
                return fehlschlag(&ui, &trf("not saved: {error}", &[("error", &e)]));
            }
            // what was found belongs to the old channel
            let mut s = Stand::laden();
            if s.kanal.as_deref() != Some(c.key()) {
                s.neueste = None;
                s.seite = None;
                s.speichern();
            }
            einst(&ui, &cfg);
            liste_zeigen(&ui);
            zeigen(&ui);
            ui.global::<Neuheit>().set_ergebnis("".into());
            ui.invoke_quittiere(KANAL.into());
        }
    });
    n.on_modus_waehlen({
        let w = w.clone();
        move |m| {
            let Some(ui) = w.upgrade() else { return };
            let mut cfg = Settings::load();
            modus_setzen(&mut cfg, m);
            if let Err(e) = cfg.save() {
                einst(&ui, &cfg);
                return fehlschlag(&ui, &trf("not saved: {error}", &[("error", &e)]));
            }
            einst(&ui, &cfg);
            zeigen(&ui);
            crate::daten::auffrischen_verlaesst(&ui, &cfg);
            ui.invoke_quittiere(SCHLUESSEL.into());
        }
    });
    n.on_installieren({
        let w = w.clone();
        move |i| {
            let Some(ui) = w.upgrade() else { return };
            let n = ui.global::<Neuheit>();
            let Some(v) = n.get_versionen().row_data(i as usize) else { return };
            if v.art == "alt" {
                n.set_zurueck(i);
                return;
            }
            if let Some(r) = LISTE.with(|l| l.borrow().iter().find(|r| r.version == v.version.as_str()).cloned()) {
                installieren(&ui, r);
            }
        }
    });
    n.on_zurueck_bestaetigen({
        let w = w.clone();
        move || {
            let Some(ui) = w.upgrade() else { return };
            let n = ui.global::<Neuheit>();
            let i = n.get_zurueck();
            n.set_zurueck(-1);
            let Some(v) = n.get_versionen().row_data(i.max(0) as usize) else { return };
            if let Some(r) = LISTE.with(|l| l.borrow().iter().find(|r| r.version == v.version.as_str()).cloned()) {
                installieren(&ui, r);
            }
        }
    });
    n.on_zurueck_abbrechen({
        let w = w.clone();
        move || {
            if let Some(ui) = w.upgrade() {
                ui.global::<Neuheit>().set_zurueck(-1);
            }
        }
    });
    n.on_erneut_versuchen({
        let w = w.clone();
        move || {
            let Some(ui) = w.upgrade() else { return };
            if let Some(r) = ERNEUT.with(|e| e.borrow().clone()) {
                installieren(&ui, r);
            }
        }
    });
    n.on_aktualisieren({
        let w = w.clone();
        move || {
            if let Some(ui) = w.upgrade() {
                aktualisieren(&ui);
            }
        }
    });
    n.on_abbrechen({
        let w = w.clone();
        move || {
            LAUF.with(|l| {
                if let Some(c) = l.borrow().as_ref() {
                    c.store(true, Ordering::Relaxed);
                }
            });
            if let Some(ui) = w.upgrade() {
                status(&ui, tr("cancelling…"), -1.0);
            }
        }
    });
    n.on_befehl_kopieren({
        let w = w.clone();
        move || {
            let Some(ui) = w.upgrade() else { return };
            let b = ui.global::<Neuheit>().get_befehl().to_string();
            if crate::zwischenablage().set_text(&b).is_ok() {
                ui.invoke_quittiere("kopieren".into());
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_inherited_appimage_variable_is_not_ours() {
        let dir = std::env::temp_dir().join(format!("nurvoice-appimage-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("mount/usr/bin")).unwrap();
        let (file, exe) = (dir.join("NurVoice.AppImage"), dir.join("mount/usr/bin/nurvoice-ui"));
        std::fs::write(&file, b"x").unwrap();
        std::fs::write(&exe, b"x").unwrap();
        let of = |exe: &Path, test| appimage_of(Some(file.clone()), Some(dir.join("mount")), Some(exe.to_path_buf()), test);
        assert_eq!(of(&exe, false), Some(file.clone()), "started by the runtime from its mount point");
        // started from another program's AppImage: the variables are that program's
        assert_eq!(of(Path::new("/usr/bin/nurvoice-ui"), false), None);
        assert_eq!(appimage_of(Some(file.clone()), None, Some(exe.clone()), false), None);
        assert_eq!(appimage_of(Some(dir.join("gone.AppImage")), Some(dir.join("mount")), Some(exe.clone()), false), None);
        assert_eq!(appimage_of(None, Some(dir.join("mount")), Some(exe.clone()), false), None);
        assert_eq!(of(Path::new("/usr/bin/nurvoice-ui"), true), Some(file), "the tests' stand-in");
        std::fs::remove_dir_all(dir).unwrap();
    }
    use nurvoice_models::release::ReleaseError;

    fn rel(v: &str, dev: bool) -> Published {
        Published { tag: format!("v{v}"), version: v.into(), page: format!("https://example.com/{v}"), dev, assets: vec![] }
    }

    #[test]
    fn without_an_entry_nothing_is_due() {
        let leer = Settings::from_str("");
        assert!(!faellig(&leer, false, &Stand::default(), 1_000_000));
        let aus = Settings::from_str("update_check = false\n");
        assert!(!faellig(&aus, false, &Stand::default(), 1_000_000));
    }

    #[test]
    fn at_most_once_in_24_hours() {
        let an = Settings::from_str("update_check = true\n");
        let t0 = 1_800_000_000;
        assert!(faellig(&an, false, &Stand::default(), t0), "never asked");
        let s = Stand { geprueft: t0, ..Default::default() };
        assert!(!faellig(&an, false, &s, t0));
        assert!(!faellig(&an, false, &s, t0 + ABSTAND - 1));
        assert!(faellig(&an, false, &s, t0 + ABSTAND));
        assert!(faellig(&an, false, &s, t0 - 60), "a clock set back");
    }

    #[test]
    fn a_package_never_looks() {
        let an = Settings::from_str("update_check = true\n");
        assert!(!faellig(&an, true, &Stand::default(), 1_800_000_000));
        if cfg!(unix) {
            assert!(paket(Path::new("/usr/bin/nurvoice-ui")));
            assert!(paket(Path::new("/usr/lib/nurvoice/nurvoice-ui")));
            assert!(!paket(Path::new("/usr/local/bin/nurvoice-ui")));
            assert!(!paket(Path::new("/home/a/.local/bin/nurvoice-ui")));
            assert!(!paket(Path::new("/tmp/.mount_NurVoiXYZ/usr/bin/nurvoice-ui")), "an AppImage");
            assert!(!paket(Path::new("/usrx/bin/nurvoice-ui")));
        }
    }

    #[test]
    fn the_line_per_version() {
        let mut s = Stand::default();
        let c = Channel::Stable;
        assert_eq!(s.hinweis("0.1.0"), None);
        s.eintragen(5, c, &Ok(vec![rel("0.2.0", false)]));
        assert_eq!(s.geprueft, 5);
        assert_eq!(s.hinweis("0.1.0"), Some(("0.2.0".into(), "https://example.com/0.2.0".into())));
        assert_eq!(s.hinweis("0.2.0"), None, "not newer");
        assert_eq!(s.hinweis("0.3.0-rc.1"), None);
        s.weggeklickt.push("0.2.0".into());
        assert_eq!(s.hinweis("0.1.0"), None, "closed");
        s.eintragen(6, c, &Ok(vec![rel("0.2.1", false), rel("0.2.0", false)]));
        assert_eq!(s.hinweis("0.1.0").map(|h| h.0), Some("0.2.1".into()), "the next version shows again");
        // a failure keeps what was found and counts as asked
        s.eintragen(7, c, &Err(ReleaseError::Net("timeout".into())));
        assert_eq!((s.geprueft, s.hinweis("0.1.0").is_some()), (7, true));
        s.eintragen(8, c, &Err(ReleaseError::Parse("x".into())));
        assert!(s.hinweis("0.1.0").is_some());
        // 404: nothing published
        s.eintragen(9, c, &Err(ReleaseError::NotFound));
        assert_eq!(s.hinweis("0.1.0"), None);
        let text = toml::to_string(&s).unwrap();
        assert_eq!(toml::from_str::<Stand>(&text).unwrap(), s);
        assert_eq!(toml::from_str::<Stand>("").unwrap(), Stand::default());
    }

    #[test]
    fn the_channel_decides_what_is_newest() {
        let l = vec![rel("0.3.0-dev.4+abc", true), rel("0.2.0-rc.1", false), rel("0.1.1", false)];
        let mut s = Stand::default();
        s.eintragen(1, Channel::Stable, &Ok(l.clone()));
        assert_eq!(s.neueste.as_deref(), Some("0.1.1"));
        s.eintragen(1, Channel::Beta, &Ok(l.clone()));
        assert_eq!(s.neueste.as_deref(), Some("0.2.0-rc.1"));
        s.eintragen(1, Channel::Dev, &Ok(l));
        assert_eq!((s.neueste.as_deref(), s.kanal.as_deref()), (Some("0.3.0-dev.4+abc"), Some("dev")));
        assert!(s.hinweis("0.3.0-dev.3+fff").is_some(), "a newer dev build");
        assert!(s.hinweis("0.3.0-dev.4+abc").is_none());
        // without a choice: the channel of the own version
        assert_eq!(kanal(&Settings::from_str("update_channel = \"beta\"\n")), Channel::Beta);
        assert_eq!(kanal(&Settings::from_str("update_channel = \"x\"\n")), Channel::of_version(eigene()));
    }

    #[test]
    fn modes() {
        let mut c = Settings::from_str("# mine\nmodel = \"x\"\n");
        assert_eq!(modus(&c), 0);
        // off on a config without the keys leaves it without
        let vorher = c.text();
        modus_setzen(&mut c, 0);
        assert_eq!(c.text(), vorher);
        modus_setzen(&mut c, 2);
        assert_eq!((modus(&c), c.bool(SCHLUESSEL, false), c.bool(AUTO, false)), (2, true, true));
        modus_setzen(&mut c, 1);
        assert_eq!(modus(&c), 1);
        assert!(!c.doc_has(AUTO));
        modus_setzen(&mut c, 0);
        assert!(!c.doc_has(SCHLUESSEL) && !c.doc_has(AUTO));
    }

    #[test]
    fn idle_is_no_recording_and_no_transcription() {
        assert!(ruhig(None), "a service that does not answer");
        let s = StatusInfo::default();
        assert!(ruhig(Some(&s)));
        for busy in [
            StatusInfo { short_recording: true, ..Default::default() },
            StatusInfo { long_recording: true, ..Default::default() },
            StatusInfo { meeting_recording: true, ..Default::default() },
            StatusInfo { mic_test: true, ..Default::default() },
            StatusInfo { queued_job_running: Some(4), ..Default::default() },
        ] {
            assert!(!ruhig(Some(&busy)), "{busy:?}");
        }
    }

    #[test]
    fn commands_per_installation() {
        assert_eq!(Art::Deb.befehl("v0.2.0+abc").unwrap(), "sudo apt install ./nurvoice_0.2.0_amd64.deb");
        assert_eq!(Art::Arch.befehl("0.2.0").unwrap(), "sudo pacman -U nurvoice-0.2.0-1-x86_64.pkg.tar.zst");
        assert!(Art::Quelle.befehl("0.2.0").unwrap().contains("scripts/install.sh"));
        assert_eq!(Art::Setup.befehl("0.2.0"), None);
        assert_eq!(Art::Setup.kind(), Some(Kind::WindowsSetup));
        assert_eq!(Art::Deb.kind(), None);
    }

    #[cfg(unix)]
    #[test]
    fn an_appimage_is_replaced_in_one_step() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("nv-appimage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let ziel = d.join("NurVoice-x86_64.AppImage");
        let neu = d.join("download");
        let geladen = |text: &str| {
            std::fs::write(&neu, text).unwrap();
            upd::Verified { path: neu.clone(), sha256: upd::sha256_file(&neu).unwrap() }
        };
        std::fs::write(&ziel, "old").unwrap();
        let v = geladen("new");
        // someone put a symlink where the copy goes: it is not followed
        let fremd = d.join("fremd");
        std::fs::write(&fremd, "theirs").unwrap();
        std::os::unix::fs::symlink(&fremd, d.join(".NurVoice-x86_64.AppImage.update")).unwrap();
        appimage_ersetzen(&v, &ziel).unwrap();
        assert_eq!(std::fs::read_to_string(&ziel).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(&fremd).unwrap(), "theirs");
        assert_eq!(std::fs::metadata(&ziel).unwrap().permissions().mode() & 0o777, 0o755);
        assert!(!neu.exists(), "the download is gone");
        std::fs::remove_file(&fremd).unwrap();
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1, "no copy left");
        // changed between the check and the replacement: the old file stays
        let v = geladen("new2");
        std::fs::write(&neu, "evil").unwrap();
        assert!(appimage_ersetzen(&v, &ziel).is_err());
        assert_eq!(std::fs::read_to_string(&ziel).unwrap(), "new");
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1, "no copy left");
        // a folder that cannot be written: the old file stays
        let ro = d.join("ro");
        std::fs::create_dir(&ro).unwrap();
        let ziel2 = ro.join("NurVoice.AppImage");
        std::fs::write(&ziel2, "old").unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        let v = geladen("new");
        let r = appimage_ersetzen(&v, &ziel2);
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        // root may write anyway; then it is replaced like above
        if r.is_err() {
            assert_eq!(std::fs::read_to_string(&ziel2).unwrap(), "old");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_endpoint() {
        assert_eq!(adresse(&Settings::from_str("")), RELEASES);
        assert_eq!(adresse(&Settings::from_str("update_url = \"http://127.0.0.1:9/r\"\n")), "http://127.0.0.1:9/r");
    }
}
