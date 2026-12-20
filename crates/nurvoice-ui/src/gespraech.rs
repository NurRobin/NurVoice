//! The meeting sheet: choose the other side (the whole desktop or one app
//! that plays), the names, start and stop a gespräch, watch its time and the
//! levels of both tracks. The shortcut starts at once with the last source;
//! this sheet prepares and changes.
//!
//! Nothing runs while the sheet is closed. While it is open, the daemon pushes
//! status and levels on a subscribed connection of the sheet's own (levels in
//! the meter's steps, only when one changes), and one thread asks for the app
//! list every two seconds. A daemon from before events is asked for status
//! and levels too, as before. The clock ticks once a second while a gespräch runs.
//!
//! Also here: the transcript of a gespräch as speaker lines for the detail
//! view, its speakers with their names and clips, and the settings group
//! (own name, remembered names).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use nurvoice_base::chord::Target;
use nurvoice_base::i18n::{tr, trf};
use nurvoice_base::ipc::{Event, LevelSteps, Request, StatusInfo};
use nurvoice_base::meeting::{self as mtg, AudioApp, MeetingDefaults, MeetingInfo, MeetingSource, MeetingStatus};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::dienst::{self, DIENST, GespraechVerbindung};
use crate::settings::Settings;
use crate::{AppWindow, Gemerkt, Gespraech, Sprecherzeile, Stimme};

/// The app config key that says the consent note was acknowledged.
pub(crate) const EINWILLIGUNG: &str = "meeting_consent_seen";
/// How often the open sheet asks for status and apps.
const RUNDE: Duration = Duration::from_secs(2);
/// How often it asks for the levels while a gespräch runs (daemon without events).
const PEGEL: Duration = Duration::from_millis(100);
/// Counts openings of the sheet; a stream thread of an earlier one ends at its next event.
static OEFFNUNG: AtomicU64 = AtomicU64::new(0);
/// Most recent names offered under the names field.
const VORSCHLAEGE: usize = 6;

/// Shows a message at the bottom of the window; true: an error.
pub type Melden = Box<dyn Fn(&AppWindow, &str, bool)>;

/// What the main window does for the sheet: a message at the bottom (true:
/// an error) and a fresh list after a gespräch was stored.
pub struct Haken {
    pub melden: Melden,
    pub gespeichert: Box<dyn Fn(&AppWindow)>,
}

#[derive(Default)]
struct Stand {
    vorgaben: Option<MeetingDefaults>,
    apps: Vec<AudioApp>,
    /// the choices as shown, the whole desktop first
    quellen: Vec<MeetingSource>,
    gewaehlt: MeetingSource,
    laeuft: Option<MeetingStatus>,
    /// the names were typed by hand: a source change does not replace them
    andere_getippt: bool,
    /// wakes the poll thread (true: a round now, false: end); it runs while this is set
    poll: Option<Sender<bool>>,
    /// the defaults after opening are not there yet: take source and names over then
    frisch: bool,
    /// the first status after opening is not there yet
    status_frisch: bool,
    /// the clock of a running gespräch while the sheet is open
    uhr: slint::Timer,
    /// when levels came last: while they come, they move the clock along
    /// in the same frame, and the clock's own tick draws nothing
    pegel_zuletzt: Option<Instant>,
}

struct Geteilt {
    stand: RefCell<Stand>,
    haken: Haken,
}

thread_local! {
    static G: RefCell<Option<Rc<Geteilt>>> = const { RefCell::new(None) };
}

fn geteilt() -> Option<Rc<Geteilt>> {
    G.with(|g| g.borrow().clone())
}

/// Runs `f` on the UI thread with the window and the sheet's state.
fn post(w: &slint::Weak<AppWindow>, f: impl FnOnce(&AppWindow, &Geteilt) + Send + 'static) {
    let w = w.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let (Some(ui), Some(g)) = (w.upgrade(), geteilt()) {
            f(&ui, &g)
        }
    });
}

/// Names as typed in one field: split at commas, cleaned like the daemon does.
pub fn namen(feld: &str) -> Vec<String> {
    mtg::clean_names(&feld.split(',').map(str::to_string).collect::<Vec<_>>())
}

fn quelle_text(q: &MeetingSource, apps: &[AudioApp]) -> String {
    match q {
        MeetingSource::Desktop => tr("WHOLE DESKTOP").into(),
        MeetingSource::App { id, name } => {
            let shown = apps.iter().find(|a| a.id == *id).map(|a| a.name.clone());
            match shown {
                Some(n) => n.to_uppercase(),
                None => trf("{name} · NOT PLAYING", &[("name", &if name.is_empty() { id } else { name }.to_uppercase())]),
            }
        }
    }
}

/// A source by its id alone (remembered names keep no display name).
fn quelle_name(q: &MeetingSource) -> String {
    match q {
        MeetingSource::Desktop => tr("WHOLE DESKTOP").into(),
        MeetingSource::App { id, .. } => id.to_uppercase(),
    }
}

/// The source of a remembered-names key ("desktop", "app:<id>").
fn quelle_aus(key: &str) -> MeetingSource {
    match key.strip_prefix("app:") {
        Some(id) => MeetingSource::App { id: id.into(), name: String::new() },
        None => MeetingSource::Desktop,
    }
}

/// "03:12", "1:03:12"
pub fn uhr(secs: i64) -> String {
    mtg::stamp(secs.max(0) * 1000)
}

fn jetzt() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// The default name of the microphone in the interface language.
fn ich_standard() -> &'static str {
    tr("me")
}

/// Ticks the clock once a second while a gespräch runs and the sheet is open.
fn uhr_stellen(ui: &AppWindow, s: &Stand) {
    let Some(m) = s.laeuft.as_ref().filter(|_| s.poll.is_some()) else {
        s.uhr.stop();
        return;
    };
    ui.global::<Gespraech>().set_zeit(uhr(jetzt() - m.started_at).into());
    if s.uhr.running() {
        return;
    }
    let w = ui.as_weak();
    s.uhr.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
        let (Some(ui), Some(g)) = (w.upgrade(), geteilt()) else { return };
        let s = g.stand.borrow();
        if s.pegel_zuletzt.is_some_and(|t| t.elapsed() < Duration::from_millis(700)) {
            return;
        }
        if let Some(m) = &s.laeuft {
            ui.global::<Gespraech>().set_zeit(uhr(jetzt() - m.started_at).into());
        }
    });
}

fn zeichnen(ui: &AppWindow, s: &mut Stand) {
    let g = ui.global::<Gespraech>();
    let nur_desktop = s.vorgaben.as_ref().is_some_and(|d| !d.app_capture);
    let mut quellen = vec![MeetingSource::Desktop];
    if !nur_desktop {
        quellen.extend(s.apps.iter().map(|a| MeetingSource::App { id: a.id.clone(), name: a.name.clone() }));
    }
    if !quellen.iter().any(|q| q.same(&s.gewaehlt)) {
        quellen.push(s.gewaehlt.clone());
    }
    let texte: Vec<SharedString> = quellen.iter().map(|q| quelle_text(q, &s.apps).into()).collect();
    g.set_quelle(quellen.iter().position(|q| q.same(&s.gewaehlt)).unwrap_or(0) as i32);
    g.set_quellen(ModelRc::new(VecModel::from(texte)));
    s.quellen = quellen;
    g.set_nur_desktop(nur_desktop);
    g.set_laeuft(s.laeuft.is_some());
    let schon = namen(&g.get_andere());
    let vorschlaege: Vec<SharedString> = s
        .vorgaben
        .iter()
        .flat_map(|d| d.recent.iter())
        .filter(|n| !schon.iter().any(|s| s.eq_ignore_ascii_case(n)))
        .take(VORSCHLAEGE)
        .map(|n| n.to_uppercase().into())
        .collect();
    g.set_vorschlaege(ModelRc::new(VecModel::from(vorschlaege)));
    match &s.laeuft {
        Some(m) => {
            let ich = m.my_name.clone().unwrap_or_else(|| ich_standard().into());
            g.set_name_ich(ich.to_uppercase().into());
            let andere = if m.names.is_empty() { tr("other side").to_string() } else { m.names.join(", ") };
            g.set_name_andere(andere.to_uppercase().into());
            g.set_lautsprecher(match m.output_speaker {
                Some(true) if m.echo_cancel => 1,
                Some(true) => 2,
                _ => 0,
            });
        }
        None => {
            g.set_pegel_ich(0.0);
            g.set_pegel_andere(0.0);
            g.set_lautsprecher(0);
        }
    }
    uhr_stellen(ui, s);
}

/// A status and app list from the poll thread.
fn runde(ui: &AppWindow, g: &Geteilt, status: Option<StatusInfo>, apps: Option<Vec<AudioApp>>, vorgaben: Option<MeetingDefaults>) {
    let gl = ui.global::<Gespraech>();
    let mut s = g.stand.borrow_mut();
    if let Some(v) = vorgaben {
        if s.frisch && s.laeuft.is_none() {
            s.gewaehlt = v.source.clone();
            if !s.andere_getippt {
                gl.set_andere(v.names.join(", ").into());
            }
            gl.set_ich(v.my_name.clone().unwrap_or_default().into());
        }
        s.frisch = false;
        s.vorgaben = Some(v);
    }
    if let Some(a) = apps {
        s.apps = a;
    }
    gl.set_sucht(false);
    if let Some(st) = status {
        let neu = st.meeting.map(|m| *m);
        // started elsewhere (the shortcut) or just now: show what runs
        if let Some(m) = neu.as_ref().filter(|_| s.laeuft.is_none() || s.status_frisch) {
            s.gewaehlt = m.source.clone();
            gl.set_andere(m.names.join(", ").into());
            gl.set_ich(m.my_name.clone().unwrap_or_default().into());
        }
        s.laeuft = neu;
        s.status_frisch = false;
    }
    zeichnen(ui, &mut s);
}

/// The meters in their steps and the clock with them, in one frame; a value
/// that stays the same draws nothing.
fn pegel(ui: &AppWindow, g: &Geteilt, l: LevelSteps) {
    let gl = ui.global::<Gespraech>();
    gl.set_pegel_ich(LevelSteps::fraction(l.mic));
    gl.set_pegel_andere(LevelSteps::fraction(l.other));
    let mut s = g.stand.borrow_mut();
    s.pegel_zuletzt = Some(Instant::now());
    if let Some(m) = &s.laeuft {
        gl.set_zeit(uhr(jetzt() - m.started_at).into());
    }
}

/// Status and levels pushed by the daemon while the sheet is open (opening
/// `mein`). Sets `push` while subscribed; a daemon without events leaves it
/// unset, and `abfragen` asks for both instead. Reconnects after a break.
fn abonnieren(w: slint::Weak<AppWindow>, mein: u64, push: Arc<AtomicBool>) {
    use dienst::AboNachricht as N;
    let _ = std::thread::Builder::new().name("gespraech-abo".into()).spawn(move || {
        // a closed sheet ends this stream with its next event
        let aktuell = || OEFFNUNG.load(Ordering::SeqCst) == mein;
        dienst::abo_schleife(&DIENST, true, None, aktuell, |n| match n {
            N::Verbunden => push.store(true, Ordering::SeqCst),
            N::Getrennt | N::Alt => push.store(false, Ordering::SeqCst),
            N::Ereignis(Event::Status(status)) => post(&w, move |ui, g| runde(ui, g, Some(status), None, None)),
            N::Ereignis(Event::Levels(l)) => post(&w, move |ui, g| pegel(ui, g, l)),
            N::Ereignis(_) => {}
        });
    });
}

/// Asks the daemon while the sheet is open: the app list (and the defaults
/// once), and while `push` is unset also status and levels. The thread
/// sleeps on `wecker` until the next round (or level reading) is due; `true`
/// there asks for a round at once, `false` or closing the channel ends it. A
/// round that brings nothing new is not passed to the window.
fn abfragen(w: slint::Weak<AppWindow>, wecker: Receiver<bool>, push: Arc<AtomicBool>) {
    let _ = std::thread::Builder::new().name("gespraech".into()).spawn(move || {
        let mut c: Option<GespraechVerbindung> = None;
        let mut letzte: Option<Instant> = None;
        let mut erste = true;
        let mut laeuft = false;
        let mut gesehen: Option<(Option<MeetingStatus>, Option<Vec<AudioApp>>)> = None;
        let mut sofort = false;
        loop {
            if c.is_none() {
                c = GespraechVerbindung::neu(&DIENST).ok();
            }
            let gepusht = push.load(Ordering::SeqCst);
            if let Some(v) = c.as_mut() {
                if sofort || letzte.is_none_or(|t| t.elapsed() >= RUNDE) {
                    letzte = Some(Instant::now());
                    let status = if gepusht { Ok(None) } else { v.status().map(Some) };
                    match status {
                        Ok(status) => {
                            let vorgaben = if erste { v.vorgaben().ok() } else { None };
                            erste = false;
                            let apps = v.apps().ok();
                            laeuft = status.as_ref().is_some_and(|s| s.meeting.is_some());
                            let meeting = match &status {
                                Some(s) => s.meeting.as_deref().cloned(),
                                None => gesehen.as_ref().and_then(|g| g.0.clone()),
                            };
                            let jetzt = (meeting, apps.clone());
                            if sofort || vorgaben.is_some() || gesehen.as_ref() != Some(&jetzt) {
                                gesehen = Some(jetzt);
                                post(&w, move |ui, g| runde(ui, g, status, apps, vorgaben));
                            }
                        }
                        Err(_) => c = None,
                    }
                }
                if laeuft && !gepusht && let Some(v) = c.as_mut() {
                    match v.pegel() {
                        Ok(l) => post(&w, move |ui, g| pegel(ui, g, LevelSteps::of(l))),
                        Err(_) => c = None,
                    }
                }
            }
            let warten = if c.is_none() {
                Duration::from_millis(500)
            } else if laeuft && !gepusht {
                PEGEL
            } else {
                RUNDE.saturating_sub(letzte.map_or(Duration::ZERO, |t| t.elapsed()))
            };
            sofort = match wecker.recv_timeout(warten) {
                Ok(true) => true,
                Ok(false) | Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => false,
            };
        }
    });
}

/// The answer to a start, change or stop, on the UI thread.
fn erledigt(w: &slint::Weak<AppWindow>, req: Request, danach: impl FnOnce(&AppWindow, &Geteilt) + Send + 'static) {
    let ui = w.upgrade();
    if let Some(ui) = &ui {
        ui.global::<Gespraech>().set_wartet(true);
        ui.global::<Gespraech>().set_fehler("".into());
    }
    let w = w.clone();
    std::thread::spawn(move || {
        let r = DIENST.erledigt(&req).map_err(|e| e.to_string());
        post(&w, move |ui, g| {
            let gl = ui.global::<Gespraech>();
            gl.set_wartet(false);
            match r {
                Ok(()) => danach(ui, g),
                Err(e) => gl.set_fehler(e.into()),
            }
            if let Some(tx) = g.stand.borrow().poll.as_ref() {
                let _ = tx.send(true);
            }
        });
    });
}

/// Writes the own name into the app's config without restarting the
/// service: the daemon got it with the request already.
fn name_merken(ich: &str) {
    let mut c = Settings::load();
    let ich = ich.trim();
    if c.string("my_name", "").trim() == ich {
        return;
    }
    if ich.is_empty() { c.remove("my_name") } else { c.set_str("my_name", ich) }
    if let Err(e) = c.save() {
        eprintln!("my_name not saved: {e}");
    }
}

pub fn oeffnen(ui: &AppWindow) {
    let Some(g) = geteilt() else { return };
    let gl = ui.global::<Gespraech>();
    let c = Settings::load();
    gl.set_einwilligung(!c.bool(EINWILLIGUNG, false));
    gl.set_kuerzel(crate::strings(crate::kuerzel::kappen(&c, Target::Meeting)));
    gl.set_ich_standard(ich_standard().into());
    gl.set_fehler("".into());
    gl.set_offen(true);
    let mut s = g.stand.borrow_mut();
    if s.poll.is_some() {
        return;
    }
    s.frisch = true;
    s.status_frisch = true;
    s.andere_getippt = false;
    gl.set_sucht(true);
    let (tx, rx) = channel();
    s.poll = Some(tx);
    zeichnen(ui, &mut s);
    drop(s);
    let mein = OEFFNUNG.fetch_add(1, Ordering::SeqCst) + 1;
    let push = Arc::new(AtomicBool::new(false));
    abonnieren(ui.as_weak(), mein, push.clone());
    abfragen(ui.as_weak(), rx, push);
    ui.invoke_liste_fokus();
}

/// After the interface language changed: the source names, the default
/// names and the other side's label follow.
pub fn texte_neu(ui: &AppWindow) {
    let Some(g) = geteilt() else { return };
    ui.global::<Gespraech>().set_ich_standard(ich_standard().into());
    zeichnen(ui, &mut g.stand.borrow_mut());
}

pub fn schliessen(ui: &AppWindow) {
    ui.global::<Gespraech>().set_offen(false);
    OEFFNUNG.fetch_add(1, Ordering::SeqCst);
    if let Some(g) = geteilt() {
        let mut s = g.stand.borrow_mut();
        if let Some(tx) = s.poll.take() {
            let _ = tx.send(false);
        }
        s.uhr.stop();
    }
    ui.invoke_liste_fokus();
}

/// The daemon's configuration changed (the own name): the open sheet reads
/// its defaults again.
pub fn konfig_neu(ui: &AppWindow) {
    let Some(g) = geteilt() else { return };
    if g.stand.borrow().poll.is_none() {
        return;
    }
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let Ok(v) = DIENST.gespraech_vorgaben(None) else { return };
        post(&w, move |ui, g| {
            let mut s = g.stand.borrow_mut();
            s.vorgaben = Some(v);
            zeichnen(ui, &mut s);
        });
    });
}

/// The list's status poll saw a gespräch start or end (the LED in the top bar).
pub fn status(ui: &AppWindow, status: Option<&StatusInfo>) {
    let laeuft = status.is_some_and(|s| s.meeting.is_some());
    let Some(g) = geteilt() else { return };
    // while the sheet is open, its own poll is fresher
    if g.stand.borrow().poll.is_none() {
        g.stand.borrow_mut().laeuft = status.and_then(|s| s.meeting.clone()).map(|m| *m);
        ui.global::<Gespraech>().set_laeuft(laeuft);
    }
}

pub fn verbinden(ui: &AppWindow, haken: Haken) {
    let g = Rc::new(Geteilt { stand: RefCell::new(Stand::default()), haken });
    G.with(|x| *x.borrow_mut() = Some(g));
    let gl = ui.global::<Gespraech>();
    gl.set_ich_standard(ich_standard().into());
    {
        let w = ui.as_weak();
        gl.on_oeffnen(move || oeffnen(&w.unwrap()));
    }
    {
        let w = ui.as_weak();
        gl.on_schliessen(move || schliessen(&w.unwrap()));
    }
    {
        let w = ui.as_weak();
        gl.on_quelle_waehlen(move |i| {
            let ui = w.unwrap();
            let Some(g) = geteilt() else { return };
            let (neu, laeuft, getippt) = {
                let mut s = g.stand.borrow_mut();
                let Some(q) = s.quellen.get(i.max(0) as usize).cloned() else { return };
                if q.same(&s.gewaehlt) {
                    return;
                }
                s.gewaehlt = q.clone();
                zeichnen(&ui, &mut s);
                (q, s.laeuft.is_some(), s.andere_getippt)
            };
            if laeuft {
                let q = neu.clone();
                erledigt(&w, Request::MeetingUpdate { source: Some(neu), names: None, me: None }, move |_, g| {
                    if let Some(m) = g.stand.borrow_mut().laeuft.as_mut() {
                        m.source = q;
                    }
                });
                return;
            }
            if getippt {
                return;
            }
            // the names remembered for this source
            let w = w.clone();
            std::thread::spawn(move || {
                let Ok(v) = DIENST.gespraech_vorgaben(Some(neu)) else { return };
                post(&w, move |ui, g| {
                    let mut s = g.stand.borrow_mut();
                    if s.andere_getippt || s.laeuft.is_some() || !s.gewaehlt.same(&v.source) {
                        return;
                    }
                    ui.global::<Gespraech>().set_andere(v.names.join(", ").into());
                    s.vorgaben = Some(v);
                    zeichnen(ui, &mut s);
                });
            });
        });
    }
    {
        let w = ui.as_weak();
        gl.on_ich_fertig(move || {
            let ui = w.unwrap();
            let Some(g) = geteilt() else { return };
            let ich = ui.global::<Gespraech>().get_ich().trim().to_string();
            let geaendert = g.stand.borrow().laeuft.as_ref().map(|m| m.my_name.clone().unwrap_or_default() != ich);
            if geaendert == Some(true) {
                name_merken(&ich);
                let neu = (!ich.is_empty()).then(|| ich.clone());
                erledigt(&w, Request::MeetingUpdate { source: None, names: None, me: Some(ich) }, move |ui, g| {
                    let mut s = g.stand.borrow_mut();
                    if let Some(m) = s.laeuft.as_mut() {
                        m.my_name = neu;
                    }
                    zeichnen(ui, &mut s);
                });
            }
        });
    }
    {
        let w = ui.as_weak();
        gl.on_andere_fertig(move || {
            let ui = w.unwrap();
            let Some(g) = geteilt() else { return };
            let feld = namen(&ui.global::<Gespraech>().get_andere());
            let laeuft = {
                let mut s = g.stand.borrow_mut();
                let vorher = s.laeuft.as_ref().map(|m| m.names.clone()).or_else(|| s.vorgaben.as_ref().map(|d| d.names.clone()));
                if vorher.as_ref() != Some(&feld) {
                    s.andere_getippt = true;
                }
                zeichnen(&ui, &mut s);
                s.laeuft.as_ref().map(|m| m.names != feld)
            };
            if laeuft == Some(true) {
                let neu = feld.clone();
                erledigt(&w, Request::MeetingUpdate { source: None, names: Some(feld), me: None }, move |ui, g| {
                    let mut s = g.stand.borrow_mut();
                    if let Some(m) = s.laeuft.as_mut() {
                        m.names = neu;
                    }
                    zeichnen(ui, &mut s);
                });
            }
        });
    }
    {
        let w = ui.as_weak();
        gl.on_vorschlag(move |n| {
            let ui = w.unwrap();
            let gl = ui.global::<Gespraech>();
            // the suggestion as it was remembered, not in capitals
            let echt = geteilt()
                .and_then(|g| g.stand.borrow().vorgaben.as_ref()?.recent.iter().find(|r| r.to_uppercase() == n.as_str()).cloned())
                .unwrap_or_else(|| n.to_string());
            let mut liste = namen(&gl.get_andere());
            liste.push(echt);
            gl.set_andere(liste.join(", ").into());
            gl.invoke_andere_fertig();
        });
    }
    {
        let w = ui.as_weak();
        gl.on_start(move || {
            let ui = w.unwrap();
            let Some(g) = geteilt() else { return };
            let gl = ui.global::<Gespraech>();
            let ich = gl.get_ich().trim().to_string();
            name_merken(&ich);
            let source = g.stand.borrow().gewaehlt.clone();
            let req = Request::MeetingStart { source: Some(source), names: Some(namen(&gl.get_andere())), me: Some(ich) };
            erledigt(&w, req, |ui, g| {
                g.stand.borrow_mut().andere_getippt = false;
                ui.global::<Gespraech>().set_laeuft(true);
            });
        });
    }
    {
        let w = ui.as_weak();
        gl.on_stop(move || {
            erledigt(&w, Request::MeetingStop, |ui, g| {
                {
                    let mut s = g.stand.borrow_mut();
                    s.laeuft = None;
                    zeichnen(ui, &mut s);
                }
                (g.haken.melden)(ui, tr("conversation saved."), false);
                (g.haken.gespeichert)(ui);
            });
        });
    }
    {
        let w = ui.as_weak();
        gl.on_einwilligung_ok(move || {
            let ui = w.unwrap();
            let mut c = Settings::load();
            c.set_bool(EINWILLIGUNG, true);
            if let Err(e) = c.save() {
                if let Some(g) = geteilt() {
                    (g.haken.melden)(&ui, &trf("not saved: {error}", &[("error", &e)]), true);
                }
                return;
            }
            ui.global::<Gespraech>().set_einwilligung(false);
        });
    }
}

// ------------------------------------------------------------ einstellungen

/// The settings group: own name from the config, the remembered names from
/// the daemon (in a worker thread).
pub fn einst_laden(ui: &AppWindow, c: &Settings) {
    let gl = ui.global::<Gespraech>();
    gl.set_mein_name(c.string("my_name", "").trim().into());
    gl.set_ich_standard(ich_standard().into());
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let Ok(v) = DIENST.gespraech_vorgaben(None) else { return };
        post(&w, move |ui, _| gemerkt_zeigen(ui, &v));
    });
}

fn gemerkt_zeigen(ui: &AppWindow, v: &MeetingDefaults) {
    let rows: Vec<Gemerkt> = v
        .remembered
        .iter()
        .filter(|(_, n)| !n.is_empty())
        .map(|(k, n)| Gemerkt { quelle: quelle_name(&quelle_aus(k)).into(), namen: n.join(", ").into() })
        .collect();
    ui.global::<Gespraech>().set_gemerkt(ModelRc::new(VecModel::from(rows)));
}

/// Forgets the names of the `i`-th source of the list (-1: all), then shows
/// the list again; `fertig` runs on the UI thread afterwards.
pub fn vergessen(ui: &AppWindow, i: i32, fertig: impl FnOnce(&AppWindow) + Send + 'static) {
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let source = match i {
            i if i < 0 => None,
            i => {
                let Ok(v) = DIENST.gespraech_vorgaben(None) else { return };
                let Some(k) = v.remembered.iter().filter(|(_, n)| !n.is_empty()).map(|(k, _)| k.clone()).nth(i as usize) else { return };
                Some(quelle_aus(&k))
            }
        };
        let r = DIENST.namen_vergessen(source).and_then(|()| DIENST.gespraech_vorgaben(None));
        post(&w, move |ui, g| match r {
            Ok(v) => {
                gemerkt_zeigen(ui, &v);
                fertig(ui);
            }
            Err(e) => (g.haken.melden)(ui, &e.to_string(), true),
        });
    });
}

// ------------------------------------------------------------ transkript

/// Default names of the microphone in the transcript languages.
const ICH_STANDARD: [&str; 8] = ["en", "de", "fr", "es", "it", "nl", "pt", "pl"];

/// What a speaker row of the detail stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zeile {
    Ich,
    /// the other side as one label (no voices told apart)
    Andere,
    /// voice i of `MeetingInfo::voices`
    Stimme(usize),
}

/// The rows of a finished gespräch's speakers: the microphone, then each
/// voice the speaker separation told apart, or the other side as one.
pub fn zeilen_von(info: &MeetingInfo) -> Vec<Zeile> {
    let mut z = vec![Zeile::Ich];
    if info.voices.is_empty() {
        z.push(Zeile::Andere);
    } else {
        z.extend((0..info.voices.len()).map(Zeile::Stimme));
    }
    z
}

/// The speaker rows for the detail, with the voice `spielt` marked as
/// playing, and the note under them: four voices are the most the model
/// tells apart; without the model the other side keeps one label.
pub fn stimmen(info: &MeetingInfo, spielt: Option<usize>, modell_da: bool) -> (Vec<Stimme>, String) {
    let lang = nurvoice_base::i18n::language();
    let lang = Some(lang.as_str()).filter(|l| !l.is_empty());
    let zeilen = zeilen_von(info)
        .into_iter()
        .map(|z| match z {
            Zeile::Ich => Stimme {
                art: "ich".into(),
                name: info.me.clone().unwrap_or_default().into(),
                standard: mtg::label(mtg::ME_KEY, lang).into(),
                ..Default::default()
            },
            Zeile::Andere => Stimme {
                art: "andere".into(),
                name: info.others.join(", ").into(),
                standard: mtg::label(mtg::OTHER_KEY, lang).into(),
                ..Default::default()
            },
            Zeile::Stimme(i) => {
                let v = &info.voices[i];
                Stimme {
                    art: "stimme".into(),
                    name: v.name.clone().unwrap_or_default().into(),
                    standard: mtg::voice_label(i, lang).into(),
                    dauer: uhr(v.talk_ms / 1000).into(),
                    spielt: spielt == Some(i),
                }
            }
        })
        .collect();
    let hinweis = if info.voices.len() >= mtg::MAX_VOICES {
        tr("four voices told apart, the most the speaker separation can. with more people on the other side, some share a name.")
    } else if info.voices.is_empty() && !modell_da {
        tr("the other side has one name. with the speaker separation from the models page, each voice gets its own.")
    } else {
        ""
    };
    (zeilen, hinweis.to_string())
}

/// What `umbenennen` gives: the new info and what `SetSpeakers` takes.
pub type Umbenannt = (MeetingInfo, Option<String>, Option<Vec<String>>, Option<Vec<String>>);

/// The names of a gespräch after row `i` got `name`: the new info and what
/// `SetSpeakers` takes (me, others, voices); None when nothing changes.
pub fn umbenennen(info: &MeetingInfo, i: usize, name: &str) -> Option<Umbenannt> {
    let mut neu = info.clone();
    match *zeilen_von(info).get(i)? {
        Zeile::Ich => neu.me = mtg::clean_name(name),
        Zeile::Andere => neu.others = mtg::clean_names(&namen(name)),
        Zeile::Stimme(v) => neu.voices[v].name = mtg::clean_name(name),
    }
    if neu == *info {
        return None;
    }
    let me = (neu.me != info.me).then(|| neu.me.clone().unwrap_or_default());
    let others = (neu.others != info.others).then(|| neu.others.clone());
    let voices = (neu.voices != info.voices).then(|| neu.voices.iter().map(|v| v.name.clone().unwrap_or_default()).collect());
    Some((neu, me, others, voices))
}

/// The clip of a voice that plays: recording, voice, the playback (None in
/// a test run without output) and the timer that marks its end.
type Klipp = (i64, usize, Option<nurvoice_platform::sound::Playback>, slint::Timer);

thread_local! {
    static KLIPP: std::cell::RefCell<Option<Klipp>> = const { std::cell::RefCell::new(None) };
}

/// The voice of recording `id` whose clip plays.
pub fn spielt(id: i64) -> Option<usize> {
    KLIPP.with(|k| k.borrow().as_ref().filter(|c| c.0 == id).map(|c| c.1))
}

/// Plays the clip of voice `v` of recording `id` from its other track
/// (`datei`), or stops it when it plays; another clip stops first.
pub fn hoeren(ui: &AppWindow, id: i64, v: usize, voice: &mtg::Voice, datei: &std::path::Path) {
    let war = spielt(id) == Some(v);
    KLIPP.with(|k| k.borrow_mut().take());
    if war {
        stimme_markieren(ui, None);
        return;
    }
    let spiel = crate::sound::ausschnitt(datei, voice.clip_start_ms, voice.clip_end_ms);
    let timer = slint::Timer::default();
    let w = ui.as_weak();
    let dauer = Duration::from_millis((voice.clip_end_ms - voice.clip_start_ms).max(300) as u64 + 200);
    timer.start(slint::TimerMode::SingleShot, dauer, move || {
        // the clip is over: drop it (not from inside its own timer's borrow)
        let alt = KLIPP.with(|k| k.borrow_mut().take());
        slint::Timer::single_shot(Duration::ZERO, move || drop(alt));
        if let Some(ui) = w.upgrade() {
            stimme_markieren(&ui, None);
        }
    });
    KLIPP.with(|k| *k.borrow_mut() = Some((id, v, spiel, timer)));
    stimme_markieren(ui, Some(v));
}

/// Marks the row of the voice that plays, without redrawing the name fields.
fn stimme_markieren(ui: &AppWindow, spielt: Option<usize>) {
    use slint::Model;
    let m = ui.global::<Gespraech>().get_stimmen();
    let mut v = 0;
    for row in 0..m.row_count() {
        let Some(mut s) = m.row_data(row) else { continue };
        if s.art != "stimme" {
            continue;
        }
        let an = spielt == Some(v);
        if s.spielt != an {
            s.spielt = an;
            m.set_row_data(row, s);
        }
        v += 1;
    }
}

/// Whether the speaker separation model is downloaded.
pub fn modell_da() -> bool {
    let (catalog, _) = nurvoice_models::Catalog::load();
    catalog
        .models
        .iter()
        .filter(|m| m.role == nurvoice_models::Role::Diar)
        .any(|m| nurvoice_models::state(m, &nurvoice_models::models_dir()) == nurvoice_models::State::Installed)
}

/// A gespräch's transcript ("[03:07] Name: text" per paragraph) as speaker
/// lines with the byte range of each; empty when a paragraph does not
/// follow that form, so the plain text shows instead.
pub fn zeilen(text: &str, info: Option<&MeetingInfo>) -> Vec<Sprecherzeile> {
    let ist_ich = |name: &str| match info.and_then(|i| i.me.as_deref()) {
        Some(me) => name == me,
        None => ICH_STANDARD.iter().any(|l| mtg::label(mtg::ME_KEY, Some(l)) == name),
    };
    let mut out = Vec::new();
    let mut pos = 0;
    for absatz in text.split("\n\n") {
        let a = pos;
        pos += absatz.len() + 2;
        let t = absatz.trim();
        if t.is_empty() {
            continue;
        }
        let Some(rest) = t.strip_prefix('[') else { return vec![] };
        let Some((zeit, rest)) = rest.split_once("] ") else { return vec![] };
        let Some((name, rede)) = rest.split_once(": ") else { return vec![] };
        if !zeit.chars().all(|c| c.is_ascii_digit() || c == ':') || name.is_empty() {
            return vec![];
        }
        out.push(Sprecherzeile {
            zeit: zeit.into(),
            name: name.to_uppercase().into(),
            text: rede.trim().into(),
            ich: ist_ich(name),
            a: a as i32,
            b: (a + absatz.len()) as i32,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_lines_with_their_byte_ranges() {
        let text = "[00:00] Alex: Hallo, wie geht's?\n\n[00:06] Sam, Anna: Gut. Und dir?\n\n[1:02:03] Alex: Auch.";
        let info = MeetingInfo { me: Some("Alex".into()), ..Default::default() };
        let z = zeilen(text, Some(&info));
        assert_eq!(z.len(), 3);
        assert_eq!((z[0].zeit.as_str(), z[0].name.as_str(), z[0].text.as_str(), z[0].ich), ("00:00", "ALEX", "Hallo, wie geht's?", true));
        assert_eq!((z[1].name.as_str(), z[1].ich), ("SAM, ANNA", false));
        assert_eq!(z[2].zeit.as_str(), "1:02:03");
        for l in &z {
            let teil = &text[l.a as usize..l.b as usize];
            assert!(teil.starts_with('[') && teil.ends_with(l.text.as_str()), "{teil:?}");
        }
    }

    #[test]
    fn the_default_name_marks_the_microphone_without_a_setting() {
        let z = zeilen("[00:01] Ich: Hallo.\n\n[00:03] Gegenüber: Hi.", None);
        assert!(z[0].ich && !z[1].ich);
    }

    fn drei_stimmen() -> MeetingInfo {
        let v = |talk_ms| mtg::Voice { talk_ms, clip_start_ms: 1000, clip_end_ms: 4000, name: None };
        MeetingInfo { voices: vec![v(65_000), v(20_000), v(3_000)], ..Default::default() }
    }

    #[test]
    fn speaker_rows_of_a_finished_gespraech() {
        let info = drei_stimmen();
        let (z, hinweis) = stimmen(&info, Some(1), true);
        let arten: Vec<&str> = z.iter().map(|s| s.art.as_str()).collect();
        assert_eq!(arten, ["ich", "stimme", "stimme", "stimme"]);
        assert_eq!((z[1].dauer.as_str(), z[1].spielt, z[2].spielt), ("01:05", false, true));
        assert!(z[3].standard.ends_with('3'), "{}", z[3].standard);
        assert_eq!(hinweis, "");
        let mut vier = info.clone();
        vier.voices.push(mtg::Voice::default());
        assert!(!stimmen(&vier, None, true).1.is_empty(), "four voices: the note on more people");
        let eine = MeetingInfo { others: vec!["Sam".into(), "Mia".into()], ..Default::default() };
        let (z, hinweis) = stimmen(&eine, None, false);
        assert_eq!((z[1].art.as_str(), z[1].name.as_str()), ("andere", "Sam, Mia"));
        assert!(!hinweis.is_empty(), "without the model: where to get it");
        assert_eq!(stimmen(&eine, None, true).1, "");
    }

    #[test]
    fn renaming_one_row_changes_only_that_name() {
        let info = drei_stimmen();
        let (neu, me, others, voices) = umbenennen(&info, 2, "  Ben ").unwrap();
        assert_eq!(neu.voices[1].name.as_deref(), Some("Ben"));
        assert_eq!((me, others), (None, None));
        assert_eq!(voices.unwrap(), ["", "Ben", ""]);
        assert!(umbenennen(&neu, 2, "Ben").is_none(), "unchanged: nothing to send");
        let (_, me, _, voices) = umbenennen(&neu, 0, "Alex").unwrap();
        assert_eq!((me.as_deref(), voices), (Some("Alex"), None));
        let eine = MeetingInfo { others: vec!["Sam".into()], ..Default::default() };
        let (neu, _, others, _) = umbenennen(&eine, 1, "Sam, Mia").unwrap();
        assert_eq!(others.unwrap(), ["Sam", "Mia"]);
        assert_eq!(neu.others, ["Sam", "Mia"]);
        assert!(umbenennen(&eine, 5, "x").is_none());
    }

    #[test]
    fn plain_text_stays_plain() {
        assert!(zeilen("Nur ein Memo ohne Sprecher.", None).is_empty());
        assert!(zeilen("[00:01] Ich: Hallo.\n\nund ein Absatz ohne Namen", None).is_empty());
    }

    #[test]
    fn names_split_at_commas() {
        assert_eq!(namen(" Sam ,anna,, Sam "), vec!["Sam".to_string(), "anna".into()]);
        assert!(namen("").is_empty());
    }

    #[test]
    fn the_clock_of_a_running_one() {
        assert_eq!(uhr(192), "03:12");
        assert_eq!(uhr(3723), "1:02:03");
    }
}
