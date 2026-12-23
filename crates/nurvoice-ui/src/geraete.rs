//! The settings page "geräte" (ui/geraete.slint): the user's own devices with
//! a page for each, its rules and its removal, a pairing ticket with its QR
//! code and the time it has left, guests, the switch for the node API, and
//! how the sync and the node's connections stand.
//!
//! The devices come from the service's `/local/v1/devices`: when the page
//! opens, and when a status event says that something changed. Only while
//! the page is on screen a timer runs, because "online" ends without an
//! event: every 15 seconds, or every second while a ticket is shown (its
//! countdown, and the pairings, to see it redeemed).

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use nurvoice_base::i18n::{tr, trf};
use nurvoice_base::ipc::{NetStatus, PairedClient, PeerStatus, StatusInfo};
use nurvoice_ipc::ClientError;
use nurvoice_proto::swarm::{Device, Devices, RuleStatus, RulesPatch, SyncFailure};
use slint::{ComponentHandle, Image, Model as _, ModelRc, Rgb8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode, VecModel};

use crate::dienst::{self, DIENST};
use crate::update::{wann_kurz, wann_text};
use crate::{AppWindow, Geraete, Kopplung, NetzZeile, SchwarmGeraet};

/// Ticks while a ticket is shown and waits, and while none is.
const TAKT_TICKET: Duration = Duration::from_secs(1);
const TAKT_RUHE: Duration = Duration::from_secs(15);

/// How long the service may be gone before the page says so: a restart, such
/// as after the switch for the node API, is over by then.
const FRIST_DIENST: Duration = Duration::from_secs(3);

/// What of a status says that the devices have to be asked for again.
type Spur = (u64, bool, Vec<PeerStatus>);

#[derive(Default)]
struct Stand {
    /// the ticket shown: for whom, when it expires, when it was made (Unix seconds)
    ticket: Option<(String, i64, i64)>,
    schwarm: Devices,
    /// why the last answer brought no devices
    fehler: Option<String>,
    kopplungen: Vec<PairedClient>,
    /// id of the device whose page is or was open
    offen: String,
    /// "sync now" was pressed and has not answered yet
    gleicht_ab: bool,
    /// the last status said that a round runs
    dienst_gleicht_ab: bool,
    spur: Option<Spur>,
    /// the last status was that there is none
    dienst_weg: bool,
    /// Loads are numbered: an answer older than the one shown, or than a
    /// change made since, is dropped.
    nummer: u64,
    gilt_ab: u64,
    timer: Option<Rc<Timer>>,
}

impl Stand {
    /// Why there are no devices now: what was known of them stays, except who
    /// is there.
    fn ohne_liste(&mut self, fehler: String) {
        self.fehler = Some(fehler);
        for d in &mut self.schwarm.devices {
            d.reachable = None;
        }
    }
}

thread_local! {
    static STAND: RefCell<Stand> = RefCell::new(Stand::default());
    static SCHWARM: Rc<VecModel<SchwarmGeraet>> = Rc::new(VecModel::default());
    static GAESTE: Rc<VecModel<Kopplung>> = Rc::new(VecModel::default());
    static WEITERE: Rc<VecModel<Kopplung>> = Rc::new(VecModel::default());
}

fn jetzt() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn wann(t: i64) -> String {
    wann_text(t.max(0) as u64)
}

/// "9:41" for seconds left.
pub fn frist_text(sekunden: i64) -> String {
    let s = sekunden.max(0);
    format!("{}:{:02}", s / 60, s % 60)
}

/// The QR code of `text` as an image, one pixel per module, with the quiet
/// zone the frame around it gives.
pub fn qr_bild(text: &str) -> Option<Image> {
    use qrcodegen::{QrCode, QrCodeEcc};
    let qr = QrCode::encode_text(text, QrCodeEcc::Medium).ok()?;
    let n = qr.size() as u32;
    let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(n, n);
    for (i, px) in buf.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = ((i as u32 % n) as i32, (i as u32 / n) as i32);
        let v = if qr.get_module(x, y) { 0 } else { 255 };
        *px = Rgb8Pixel { r: v, g: v, b: v };
    }
    Some(Image::from_rgb8(buf))
}

/// A peer's address as the row shows it: host and port of a URL, the start
/// of an iroh endpoint id.
pub fn peer_name(name: &str) -> String {
    if let Some(rest) = name.split_once("://").map(|(_, r)| r) {
        return rest.trim_end_matches('/').to_string();
    }
    match name.char_indices().nth(12) {
        Some((i, _)) => format!("{}…", &name[..i]),
        None => name.to_string(),
    }
}

/// A relay URL without scheme and slash.
fn host(url: &str) -> String {
    url.split_once("://").map_or(url, |(_, r)| r).trim_end_matches('/').to_string()
}

/// The current name of a device of the list.
pub fn name_von(id: &str) -> Option<String> {
    STAND.with(|s| s.borrow().schwarm.devices.iter().find(|d| d.id == id).map(|d| d.name.clone()))
}

fn art_text(art: &str) -> &'static str {
    match art {
        "pc" => "PC",
        "laptop" => "Laptop",
        "iphone" => "iPhone",
        "ipad" => "iPad",
        "server" => "Server",
        _ => tr("device"),
    }
}

/// What a device does, in words; a task this app does not know has none.
fn aufgaben(tasks: &[String]) -> Vec<&'static str> {
    [
        ("record", tr("records")),
        ("compute", tr("transcribes")),
        ("compute.external", tr("transcribes through a service")),
        ("router", tr("routes jobs")),
        ("cache", tr("stores temporarily")),
        ("collection", tr("stores recordings")),
    ]
    .into_iter()
    .filter(|(task, _)| tasks.iter().any(|t| t == task))
    .map(|(_, wort)| wort)
    .collect()
}

/// "Folio, Mohn", or how many when they would fill the line.
fn namen(alle: &[String]) -> String {
    if alle.len() > 3 { trf("{n} devices", &[("n", &alle.len())]) } else { alle.join(", ") }
}

/// Who has not confirmed a rule yet; "" when nobody is missing or it is not known.
fn ausstehend(status: Option<&RuleStatus>, liste: &[Device]) -> String {
    let Some(s) = status.filter(|s| !s.effective) else { return String::new() };
    let fehlt: Vec<String> = s
        .pending_devices
        .iter()
        .map(|id| liste.iter().find(|d| d.id == *id).map_or_else(|| tr("unknown device").to_string(), |d| d.name.clone()))
        .collect();
    if fehlt.is_empty() { tr("not confirmed yet").into() } else { namen(&fehlt) }
}

fn geraet_zeile(d: &Device, liste: &[Device]) -> SchwarmGeraet {
    let art = d.kind.as_deref().filter(|k| matches!(*k, "pc" | "laptop" | "iphone" | "ipad" | "server")).unwrap_or_default();
    let tut = aufgaben(&d.tasks);
    let text: Vec<&str> = std::iter::once(art_text(art)).chain(tut.iter().copied()).collect();
    SchwarmGeraet {
        id: d.id.clone().into(),
        name: d.name.clone().into(),
        hier: d.local,
        art: art.into(),
        art_text: art_text(art).into(),
        // the page has the kind in its own line
        text: text.join(" · ").into(),
        aufgaben: ModelRc::new(VecModel::from(tut.iter().map(|t| SharedString::from(*t)).collect::<Vec<_>>())),
        online: d.reachable == Some(true),
        zuletzt: d.last_seen_ms.map(|ms| wann_kurz(ms / 1000)).unwrap_or_default().into(),
        teilt: d.share_new.map_or(-1, i32::from),
        empfaengt: d.receive.map_or(-1, i32::from),
        teilt_offen: ausstehend(d.share_new_status.as_ref(), liste).into(),
        empfaengt_offen: ausstehend(d.receive_status.as_ref(), liste).into(),
        aenderbar: d.editable,
    }
}

/// What the sync says: who it failed with, and whether that is trouble. A
/// device that is off is none as long as another one is there.
fn abgleich_fehler(s: &Devices) -> (String, bool) {
    let name = |f: &SyncFailure| {
        let d = f.device.as_ref().and_then(|id| s.devices.iter().find(|d| d.id == *id));
        d.map_or_else(|| peer_name(&f.name), |d| d.name.clone())
    };
    let (weg, kaputt): (Vec<_>, Vec<_>) = s.sync.failures.iter().partition(|f| f.reason == SyncFailure::UNREACHABLE);
    let mut teile = Vec::new();
    if !kaputt.is_empty() {
        teile.push(namen(&kaputt.iter().map(|f| name(f)).collect::<Vec<_>>()));
    }
    if !weg.is_empty() {
        teile.push(trf("{names} not reachable", &[("names", &namen(&weg.iter().map(|f| name(f)).collect::<Vec<_>>()))]));
    }
    let jemand_da = s.devices.iter().any(|d| !d.local && d.reachable == Some(true));
    (teile.join(" · "), !kaputt.is_empty() || (!weg.is_empty() && !jemand_da))
}

/// The pairings that are no device of the list: guests, and own ones the
/// list does not know (from before it, or not confirmed yet).
fn kopplungen(alle: &[PairedClient], liste: &[Device]) -> (Vec<Kopplung>, Vec<Kopplung>) {
    let zeile = |p: &PairedClient| {
        let was = if p.own { tr("own device") } else { tr("transcription only") };
        let gesehen = match p.last_seen {
            Some(t) => trf("last seen {time}", &[("time", &wann(t))]),
            None => tr("not seen yet").to_string(),
        };
        Kopplung { name: p.name.clone().into(), text: format!("{was} · {gesehen}").into() }
    };
    let bekannt = |p: &PairedClient| p.device.as_ref().is_some_and(|id| liste.iter().any(|d| d.id == *id));
    (
        alle.iter().filter(|p| !p.own).map(zeile).collect(),
        alle.iter().filter(|p| p.own && !bekannt(p)).map(zeile).collect(),
    )
}

/// The rows of the connections: home network, relay, bridge, notifications;
/// a part the node does not use has no row.
pub fn netz_zeilen(n: &NetStatus) -> Vec<NetzZeile> {
    let zeile = |titel: &str, text: String, zustand: &str| NetzZeile { titel: titel.into(), text: text.into(), zustand: zustand.into() };
    let mut out = Vec::new();
    let addrs = n.lan.addrs.join(", ");
    out.push(match (n.lan.bonjour, addrs.is_empty()) {
        (true, false) => zeile(tr("home network"), trf("announced · {addresses}", &[("addresses", &addrs)]), "ok"),
        (true, true) => zeile(tr("home network"), tr("announced").into(), "ok"),
        (false, false) => zeile(tr("home network"), trf("not announced · {addresses}", &[("addresses", &addrs)]), ""),
        (false, true) => zeile(tr("home network"), tr("not announced").into(), ""),
    });
    if let Some(r) = &n.relay {
        out.push(match (&r.connected, &r.last_error) {
            _ if !r.configured => zeile(tr("relay"), tr("off").into(), ""),
            (Some(url), _) => zeile(tr("relay"), trf("connected · {relay}", &[("relay", &host(url))]), "ok"),
            (None, Some(e)) => zeile(tr("relay"), trf("not connected: {error}", &[("error", e)]), "fehler"),
            (None, None) => zeile(tr("relay"), tr("connecting …").into(), ""),
        });
    }
    if let Some(b) = &n.bridge {
        out.push(if b.ok {
            zeile(tr("connect bridge"), trf("reachable since {time}", &[("time", &wann(b.since))]), "ok")
        } else {
            let e = b.last_error.clone().unwrap_or_default();
            let next = b.next_try.map(wann).unwrap_or_default();
            zeile(tr("connect bridge"), trf("{error} · next try {time}", &[("error", &e), ("time", &next)]), "fehler")
        });
    }
    if let Some(p) = &n.push {
        out.push(if p.failed == 0 {
            zeile(tr("notifications"), trf("last sent {time}", &[("time", &wann(p.at))]), "ok")
        } else {
            let e = p.error.clone().unwrap_or_default();
            zeile(tr("notifications"), trf("failed {time}: {error}", &[("time", &wann(p.at)), ("error", &e)]), "fehler")
        });
    }
    out
}

/// From each status: whether the node runs and its connections; asks for the
/// devices again when they changed and the page is on screen.
pub fn status(ui: &AppWindow, status: Option<&StatusInfo>) {
    let g = ui.global::<Geraete>();
    let net = status.and_then(|s| s.net.as_deref());
    g.set_laeuft(net.is_some());
    g.set_netz(net.map(|n| ModelRc::new(VecModel::from(netz_zeilen(n)))).unwrap_or_default());
    let spur = net.map(|n| (n.devices_revision, n.syncing, n.peers.clone()));
    let (neu, fehlt, weg) = STAND.with(|s| {
        let mut s = s.borrow_mut();
        let weg = status.is_none() && !s.dienst_weg;
        s.dienst_weg = status.is_none();
        s.dienst_gleicht_ab = net.is_some_and(|n| n.syncing);
        // the number starts anew with the service
        let neu = s.spur != spur || status.is_none();
        s.spur = spur;
        g.set_gleicht_ab(s.gleicht_ab || s.dienst_gleicht_ab);
        (neu, s.schwarm.devices.is_empty() || s.fehler.is_some(), weg)
    });
    if weg {
        let w = ui.as_weak();
        Timer::single_shot(FRIST_DIENST, move || {
            if let Some(ui) = w.upgrade()
                && STAND.with(|s| s.borrow().dienst_weg)
            {
                dienst_fehlt(&ui);
            }
        });
    }
    if neu {
        zeichne(ui);
    }
    // once also without the page, for the names of the recordings' devices
    if neu && status.is_some() && (g.get_sichtbar() || fehlt) {
        laden(ui);
    }
}

/// No service: the devices stay, but nobody can say any more who is there.
fn dienst_fehlt(ui: &AppWindow) {
    STAND.with(|s| {
        let mut s = s.borrow_mut();
        // an answer from before does not bring them back
        s.gilt_ab = s.nummer + 1;
        s.ohne_liste(tr("service not reachable.").into());
    });
    zeichne(ui);
}

/// The switch as the config says it.
pub fn einst(ui: &AppWindow, cfg: &crate::settings::Settings) {
    ui.global::<Geraete>().set_an(cfg.knoten().is_some());
}

pub fn texte_neu(ui: &AppWindow) {
    zeichne(ui);
}

/// The rows into a model that stays: a row that is still there, by its `key`,
/// keeps its element, and with it the keyboard focus.
fn setze<T: Clone + PartialEq + 'static>(m: &VecModel<T>, zeilen: Vec<T>, key: impl Fn(&T) -> &SharedString) {
    for i in (0..m.row_count()).rev() {
        if m.row_data(i).is_some_and(|alt| !zeilen.iter().any(|z| key(z) == key(&alt))) {
            m.remove(i);
        }
    }
    let n = zeilen.len();
    for (i, z) in zeilen.into_iter().enumerate() {
        match (i..m.row_count()).find(|j| m.row_data(*j).is_some_and(|alt| key(&alt) == key(&z))) {
            Some(j) if j == i => {
                if m.row_data(i).as_ref() != Some(&z) {
                    m.set_row_data(i, z);
                }
            }
            Some(j) => {
                m.remove(j);
                m.insert(i, z);
            }
            None => m.insert(i, z),
        }
    }
    while m.row_count() > n {
        m.remove(n);
    }
}

/// Whether this device calls another one itself, and so has a sync of its
/// own. One that was removed stays a peer until the service restarts.
fn ruft_an(peers: &[PeerStatus], liste: &[Device]) -> bool {
    peers.iter().any(|p| p.device.as_ref().is_none_or(|id| liste.iter().any(|d| d.id == *id)))
}

fn zeichne(ui: &AppWindow) {
    let g = ui.global::<Geraete>();
    STAND.with(|s| {
        let s = s.borrow();
        let liste = &s.schwarm.devices;
        SCHWARM.with(|m| setze(m, liste.iter().map(|d| geraet_zeile(d, liste)).collect(), |g| &g.id));
        let (gaeste, weitere) = kopplungen(&s.kopplungen, liste);
        GAESTE.with(|m| setze(m, gaeste, |k| &k.name));
        WEITERE.with(|m| setze(m, weitere, |k| &k.name));
        g.set_liste_fehler(s.fehler.clone().unwrap_or_default().into());
        match liste.iter().find(|d| d.id == s.offen) {
            Some(d) => {
                let mut z = geraet_zeile(d, liste);
                z.text = aufgaben(&d.tasks).join(" · ").into();
                g.set_offen(z);
            }
            // it left the swarm meanwhile
            None if g.get_ansicht() == "geraet" => {
                g.set_frage_entfernen(false);
                g.set_per_taste(false);
                g.set_fokus_auf("".into());
                g.set_ansicht("".into());
            }
            None => {}
        }
        let (fehler, gestoert) = abgleich_fehler(&s.schwarm);
        // without the service there is nothing to try again
        let gestoert = gestoert && s.fehler.is_none();
        g.set_abgleich(s.schwarm.sync.last_ok_ms.map(|ms| wann_text(ms / 1000)).unwrap_or_default().into());
        g.set_abgleich_fehler(fehler.into());
        g.set_abgleich_gestoert(gestoert);
        g.set_partner(s.spur.as_ref().is_some_and(|(_, _, peers)| ruft_an(peers, liste)));
        g.set_gleicht_ab(s.gleicht_ab || s.dienst_gleicht_ab);
        if let Some((name, _, gemacht)) = &s.ticket {
            // the ticket's code was redeemed: a pairing of its name from then on
            g.set_gekoppelt(s.kopplungen.iter().any(|p| &p.name == name && p.created_at >= gemacht - 2));
        }
    });
    fokus_pruefen(ui);
}

/// The page takes the keyboard back from a part that is not there any more.
fn fokus_pruefen(ui: &AppWindow) {
    let g = ui.global::<Geraete>();
    let auf = g.get_fokus_auf();
    let da = match auf.as_str() {
        "" => true,
        "abgleich" => g.get_abgleich_gestoert(),
        "abgleich-jetzt" => g.get_an() && g.get_laeuft() && g.get_partner(),
        "neustart" => !g.get_liste_fehler().is_empty() || (g.get_an() && !g.get_laeuft()),
        "kopieren" => g.get_ticket() && !g.get_abgelaufen() && !g.get_gekoppelt(),
        wer => STAND.with(|s| {
            let s = s.borrow();
            s.schwarm.devices.iter().any(|d| d.id == wer) || s.kopplungen.iter().any(|p| p.name == wer)
        }),
    };
    if !da {
        g.set_fokus_auf("".into());
        if g.get_sichtbar() {
            g.set_fokus_weg(g.get_fokus_weg().wrapping_add(1));
        }
    }
}

/// Why there is no list, in the user's words.
fn liste_fehler(e: &ClientError) -> String {
    match e {
        ClientError::Io(e) if e.kind() == std::io::ErrorKind::Unsupported => tr("the service is older than the app.").into(),
        ClientError::Io(_) | ClientError::Unreachable(_) => tr("service not reachable.").into(),
        e => e.to_string(),
    }
}

/// Fetches the devices and pairings on a worker thread.
fn laden(ui: &AppWindow) {
    let w = ui.as_weak();
    let nummer = naechste();
    std::thread::spawn(move || {
        let (r, gekoppelt) = (DIENST.schwarm(false), DIENST.gekoppelte());
        let _ = slint::invoke_from_event_loop(move || einpflegen(&w, nummer, r, gekoppelt));
    });
}

/// `laden`, now and once more after every device was asked whether it is there.
fn laden_und_fragen(ui: &AppWindow) {
    laden(ui);
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let _ = DIENST.schwarm(true);
        nachladen(&w);
    });
}

/// `laden` from a worker thread.
fn nachladen(w: &slint::Weak<AppWindow>) {
    let _ = w.upgrade_in_event_loop(|ui| laden(&ui));
}

fn naechste() -> u64 {
    STAND.with(|s| {
        let mut s = s.borrow_mut();
        s.nummer += 1;
        s.nummer
    })
}

fn einpflegen(w: &slint::Weak<AppWindow>, nummer: u64, r: dienst::Result<Devices>, gekoppelt: dienst::Result<Vec<PairedClient>>) {
    let Some(ui) = w.upgrade() else { return };
    let gilt = STAND.with(|s| {
        let mut s = s.borrow_mut();
        if nummer < s.gilt_ab {
            return false;
        }
        s.gilt_ab = nummer;
        match r {
            Ok(d) => {
                s.schwarm = d;
                s.fehler = None;
            }
            Err(e) => s.ohne_liste(liste_fehler(&e)),
        }
        match gekoppelt {
            Ok(k) => s.kopplungen = k,
            // without the node nobody is paired
            Err(ClientError::Daemon(_)) => s.kopplungen = vec![],
            Err(_) => {}
        }
        true
    });
    if gilt {
        zeichne(&ui);
    }
}

/// A change was made: answers asked for before it no longer count.
fn geaendert(ui: &AppWindow) {
    STAND.with(|s| {
        let mut s = s.borrow_mut();
        s.gilt_ab = s.nummer + 1;
    });
    laden(ui);
}

/// Countdown and list while the page is on screen; stops by itself.
fn takt(ui: &AppWindow) {
    let wartet = STAND.with(|s| s.borrow().ticket.as_ref().is_some_and(|(_, bis, _)| *bis > jetzt()));
    let g = ui.global::<Geraete>();
    let takt = if wartet && !g.get_gekoppelt() && g.get_ansicht() == "koppeln" { TAKT_TICKET } else { TAKT_RUHE };
    let timer = STAND.with(|s| s.borrow_mut().timer.get_or_insert_with(|| Rc::new(Timer::default())).clone());
    if timer.running() && timer.interval() == takt {
        return;
    }
    let w = ui.as_weak();
    let mut n = 0u32;
    timer.start(TimerMode::Repeated, takt, move || {
        let Some(ui) = w.upgrade() else { return };
        let g = ui.global::<Geraete>();
        if !g.get_sichtbar() {
            STAND.with(|s| {
                if let Some(t) = &s.borrow().timer {
                    t.stop();
                }
            });
            return;
        }
        n += 1;
        frist_zeigen(&ui);
        // while a ticket waits: the list every 3 s, to see it redeemed
        if takt == TAKT_RUHE || n.is_multiple_of(3) {
            laden(&ui);
        }
        takt_pruefen(&ui);
    });
}

/// A ticket that expired or was redeemed needs only the slow tick.
fn takt_pruefen(ui: &AppWindow) {
    let w = ui.as_weak();
    Timer::single_shot(Duration::ZERO, move || {
        if let Some(ui) = w.upgrade() {
            takt(&ui);
        }
    });
}

fn frist_zeigen(ui: &AppWindow) {
    let g = ui.global::<Geraete>();
    STAND.with(|s| {
        if let Some((_, bis, _)) = &s.borrow().ticket {
            let rest = bis - jetzt();
            g.set_abgelaufen(rest <= 0);
            g.set_frist(frist_text(rest).into());
        }
    });
    fokus_pruefen(ui);
}

fn erstellen(ui: &AppWindow) {
    let g = ui.global::<Geraete>();
    let name = g.get_name().trim().to_string();
    if name.is_empty() || g.get_arbeitet() {
        return;
    }
    let own = g.get_art() == 0;
    g.set_arbeitet(true);
    g.set_fehler("".into());
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let r = DIENST.koppeln(&name, own);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<Geraete>();
            g.set_arbeitet(false);
            match r {
                Ok(p) => {
                    let bis = if p.expires_at > 0 { p.expires_at } else { jetzt() + p.valid_for_secs as i64 };
                    STAND.with(|s| s.borrow_mut().ticket = Some((p.client.clone(), bis, jetzt())));
                    g.set_qr(qr_bild(&p.uri).unwrap_or_default());
                    g.set_code(p.code.into());
                    g.set_fuer(p.client.into());
                    g.set_gekoppelt(false);
                    g.set_ticket(true);
                    g.set_name("".into());
                    frist_zeigen(&ui);
                    takt(&ui);
                }
                Err(e) => g.set_fehler(e.to_string().into()),
            }
        });
    });
}

fn verwerfen(ui: &AppWindow) {
    let g = ui.global::<Geraete>();
    STAND.with(|s| s.borrow_mut().ticket = None);
    g.set_ticket(false);
    g.set_qr(Image::default());
    g.set_code("".into());
    takt(ui);
}

fn entkoppeln(ui: &AppWindow, name: String) {
    let g = ui.global::<Geraete>();
    g.set_frage("".into());
    g.set_entkoppeln_fehler("".into());
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let r = DIENST.entkoppeln(&name);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            if let Err(e) = r {
                eprintln!("unpairing {name}: {e}");
                ui.global::<Geraete>().set_entkoppeln_fehler(name.into());
            }
            geaendert(&ui);
        });
    });
}

fn oeffnen(ui: &AppWindow, id: &str) {
    let g = ui.global::<Geraete>();
    STAND.with(|s| s.borrow_mut().offen = id.into());
    g.set_fokus_auf("".into());
    g.set_zuletzt_offen(id.into());
    g.set_regel_fehler("".into());
    g.set_entfernen_fehler(false);
    zeichne(ui);
    g.set_ansicht("geraet".into());
}

/// Whether the page of device `id` is on screen; what fails after it was left
/// is said in a message instead.
fn zeigt(ui: &AppWindow, id: &str) -> bool {
    let g = ui.global::<Geraete>();
    g.get_sichtbar() && g.get_ansicht() == "geraet" && STAND.with(|s| s.borrow().offen == id)
}

/// One rule of the open device. What is shown changes with the answer, not
/// with the click.
fn regel(ui: &AppWindow, was: SharedString, an: bool) {
    let g = ui.global::<Geraete>();
    if g.get_regel_laeuft() {
        return;
    }
    g.set_regel_laeuft(true);
    g.set_regel_fehler("".into());
    let id = STAND.with(|s| s.borrow().offen.clone());
    let neu = if was == "teilt" { RulesPatch { share_new: Some(an), receive: None } } else { RulesPatch { share_new: None, receive: Some(an) } };
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let r = DIENST.regeln(&id, neu);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<Geraete>();
            g.set_regel_laeuft(false);
            match r {
                Ok(r) => {
                    STAND.with(|s| {
                        if let Some(d) = s.borrow_mut().schwarm.devices.iter_mut().find(|d| d.id == id) {
                            d.share_new = Some(r.share_new);
                            d.receive = Some(r.receive);
                            d.share_new_status = r.share_new_status;
                            d.receive_status = r.receive_status;
                        }
                    });
                    zeichne(&ui);
                }
                Err(e) => {
                    eprintln!("rules of {id}: {e}");
                    if zeigt(&ui, &id) {
                        g.set_regel_fehler(was);
                    } else if let Some(name) = name_von(&id) {
                        crate::fehler_melden(&ui, &trf("{name}: change failed", &[("name", &name)]));
                    }
                }
            }
            geaendert(&ui);
        });
    });
}

/// The open device leaves the swarm, after the question.
fn entfernen(ui: &AppWindow) {
    let g = ui.global::<Geraete>();
    g.set_frage_entfernen(false);
    if !g.get_entfernt().is_empty() {
        return;
    }
    let id = STAND.with(|s| s.borrow().offen.clone());
    g.set_entfernt(id.as_str().into());
    g.set_entfernen_fehler(false);
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let r = DIENST.geraet_entfernen(&id);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<Geraete>();
            g.set_entfernt("".into());
            match r {
                Ok(()) => {
                    STAND.with(|s| s.borrow_mut().schwarm.devices.retain(|d| d.id != id));
                    zeichne(&ui);
                }
                Err(e) => {
                    eprintln!("removing {id}: {e}");
                    if zeigt(&ui, &id) {
                        g.set_entfernen_fehler(true);
                    } else if let Some(name) = name_von(&id) {
                        crate::fehler_melden(&ui, &trf("{name}: removal failed", &[("name", &name)]));
                    }
                }
            }
            geaendert(&ui);
        });
    });
}

fn abgleichen(ui: &AppWindow) {
    let g = ui.global::<Geraete>();
    if g.get_gleicht_ab() {
        return;
    }
    STAND.with(|s| s.borrow_mut().gleicht_ab = true);
    g.set_gleicht_ab(true);
    g.set_fehler("".into());
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let r = DIENST.jetzt_abgleichen();
        let _ = DIENST.schwarm(true);
        nachladen(&w);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            STAND.with(|s| s.borrow_mut().gleicht_ab = false);
            if let Err(e) = r {
                ui.global::<Geraete>().set_fehler(e.to_string().into());
            }
            zeichne(&ui);
        });
    });
}

/// Binds the page's callbacks; `schalten` switches the node API in the
/// config and restarts the service (main.rs owns both).
pub fn verbinden(ui: &AppWindow, schalten: impl Fn(&AppWindow) + 'static) {
    let g = ui.global::<Geraete>();
    g.set_schwarm(SCHWARM.with(|m| ModelRc::from(m.clone())));
    g.set_gaeste(GAESTE.with(|m| ModelRc::from(m.clone())));
    g.set_weitere(WEITERE.with(|m| ModelRc::from(m.clone())));
    // `f` with the window, for a callback without arguments
    let mit = |f: fn(&AppWindow)| {
        let w = ui.as_weak();
        move || {
            if let Some(ui) = w.upgrade() {
                f(&ui);
            }
        }
    };
    g.on_zeigen(mit(|ui| {
        let g = ui.global::<Geraete>();
        g.set_fokus_auf("".into());
        g.set_frage("".into());
        g.set_entkoppeln_fehler("".into());
        g.set_fehler("".into());
        laden_und_fragen(ui);
        takt(ui);
        // screenshot aid: NV_KOPPELN=NAME makes a ticket for NAME as if typed and clicked
        if let Ok(name) = std::env::var("NV_KOPPELN")
            && !g.get_ticket()
        {
            g.set_ansicht("koppeln".into());
            g.set_name(name.into());
            erstellen(ui);
        }
    }));
    g.on_gewechselt(mit(|ui| {
        let g = ui.global::<Geraete>();
        g.set_fehler("".into());
        // its row went with the view
        if !g.get_ansicht().is_empty() {
            g.set_fokus_auf("".into());
        }
        frist_zeigen(ui);
        takt(ui);
    }));
    g.on_erstellen(mit(erstellen));
    g.on_verwerfen(mit(verwerfen));
    g.on_entfernen(mit(entfernen));
    g.on_abgleichen(mit(abgleichen));
    g.on_neustarten(mit(|ui| ui.invoke_e_neustart()));
    g.on_kopieren(mit(|ui| {
        let code = ui.global::<Geraete>().get_code().to_string();
        if crate::zwischenablage().set_text(&code).is_ok() {
            ui.invoke_quittiere("node".into());
        }
    }));
    let w = ui.as_weak();
    g.on_schalten(move || {
        if let Some(ui) = w.upgrade() {
            schalten(&ui);
        }
    });
    let w = ui.as_weak();
    g.on_oeffnen(move |id| {
        if let Some(ui) = w.upgrade() {
            oeffnen(&ui, &id);
        }
    });
    let w = ui.as_weak();
    g.on_regel(move |was, an| {
        if let Some(ui) = w.upgrade() {
            regel(&ui, was, an);
        }
    });
    let w = ui.as_weak();
    g.on_entkoppeln(move |name| {
        if let Some(ui) = w.upgrade() {
            entkoppeln(&ui, name.into());
        }
    });
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use nurvoice_base::ipc::{BridgeStatus, LanStatus, PushStatus, RelayStatus};

    #[test]
    fn countdown_and_names() {
        assert_eq!(frist_text(581), "9:41");
        assert_eq!(frist_text(59), "0:59");
        assert_eq!(frist_text(-3), "0:00");
        assert_eq!(peer_name("https://10.0.0.2:7473/"), "10.0.0.2:7473");
        assert_eq!(peer_name("ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6"), "ae58ff883324…");
        assert_eq!(host("https://relay.example.org./"), "relay.example.org.");
    }

    #[test]
    fn the_qr_code_reads_back_as_modules() {
        let img = qr_bild("NURVOICE://PAIR/NV1ABC").unwrap();
        let s = img.size();
        assert_eq!(s.width, s.height);
        assert!(s.width >= 21, "{s:?}");
    }

    #[test]
    fn only_the_parts_in_use_get_a_row() {
        let n = NetStatus { lan: LanStatus { bonjour: true, addrs: vec!["192.0.2.20:7473".into()] }, ..Default::default() };
        let rows = netz_zeilen(&n);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].zustand, "ok");
        assert!(rows[0].text.contains("192.0.2.20:7473"));
        let n = NetStatus {
            relay: Some(RelayStatus { configured: true, connected: None, last_error: Some("dns".into()) }),
            bridge: Some(BridgeStatus { ok: false, since: 1, next_try: Some(2), last_error: Some("HTTP 502".into()) }),
            push: Some(PushStatus { at: 1, sent: 2, failed: 0, error: None }),
            ..Default::default()
        };
        let z: Vec<String> = netz_zeilen(&n).iter().map(|r| r.zustand.to_string()).collect();
        assert_eq!(z, ["", "fehler", "fehler", "ok"]);
    }

    fn beispiel() -> Devices {
        serde_json::from_str(include_str!("../../nurvoice-proto/tests/data/swarm/devices.json")).unwrap()
    }

    #[test]
    fn the_contract_s_devices_as_rows() {
        let d = beispiel();
        let z: Vec<SchwarmGeraet> = d.devices.iter().map(|g| geraet_zeile(g, &d.devices)).collect();
        let (falter, mohn, folio, echo) = (&z[0], &z[1], &z[2], &z[3]);
        assert!(falter.hier && falter.online && falter.zuletzt.is_empty());
        assert_eq!((falter.teilt, falter.empfaengt, falter.text.as_str()), (0, 1, "Laptop · transcribes · stores recordings"));
        // recently seen or not: only a contact now counts as online
        assert!(!mohn.online && !mohn.zuletzt.is_empty() && !folio.online);
        assert_eq!((mohn.teilt_offen.as_str(), mohn.empfaengt_offen.as_str()), ("", "Folio"), "who has not confirmed");
        assert_eq!((echo.teilt, echo.empfaengt, echo.aenderbar), (-1, -1, false));
        assert_eq!((echo.art.as_str(), echo.text.as_str()), ("server", "Server · transcribes"));
    }

    /// Runs with the window of the test in main.rs: only one can have a platform.
    pub fn nobody_is_online_without_the_service(ui: &AppWindow) {
        verbinden(ui, |_| {});
        let g = ui.global::<Geraete>();
        let online = || g.get_schwarm().iter().filter(|z| z.online).count();
        let w = ui.as_weak();
        let vorher = naechste();
        einpflegen(&w, naechste(), Ok(beispiel()), Ok(vec![]));
        assert!(online() > 1 && g.get_liste_fehler().is_empty());
        oeffnen(ui, &beispiel().devices[3].id);
        assert!(g.get_offen().online);

        dienst_fehlt(ui);
        assert_eq!((g.get_schwarm().row_count(), online()), (beispiel().devices.len(), 0), "the devices stay");
        assert!(!g.get_offen().online && !g.get_liste_fehler().is_empty());
        assert!(!g.get_abgleich_gestoert(), "one trouble, not two");
        einpflegen(&w, vorher, Ok(beispiel()), Ok(vec![]));
        assert_eq!(online(), 0, "an answer from before the end");

        // the restart key goes with its row, and the page takes the keyboard
        g.set_sichtbar(true);
        g.set_fokus_auf("neustart".into());
        let weg = g.get_fokus_weg();
        einpflegen(&w, naechste(), Ok(beispiel()), Ok(vec![]));
        assert!(online() > 1 && g.get_offen().online && g.get_liste_fehler().is_empty());
        assert_eq!((g.get_fokus_auf().as_str(), g.get_fokus_weg()), ("", weg + 1));
    }

    #[test]
    fn what_is_not_known_stays_unknown() {
        let d: Devices = serde_json::from_str(include_str!("../../nurvoice-proto/tests/data/swarm/devices-without-rules.json")).unwrap();
        let z = geraet_zeile(&d.devices[1], &d.devices);
        assert_eq!((z.teilt, z.empfaengt, z.online, z.zuletzt.as_str(), z.art.as_str()), (-1, -1, false, "", ""));
        assert_eq!(z.text, "device");
        let neu = Device { kind: Some("watch".into()), tasks: vec!["record".into(), "translate".into()], ..Default::default() };
        let z = geraet_zeile(&neu, &[]);
        assert_eq!((z.art.as_str(), z.text.as_str()), ("", "device · records"), "a kind and a task from a newer device");
    }

    #[test]
    fn a_device_that_is_off_is_no_trouble_while_another_is_there() {
        let mut d = beispiel();
        assert_eq!(abgleich_fehler(&d), ("Folio not reachable".into(), false), "Echo is there");
        d.devices[3].reachable = Some(false);
        assert!(abgleich_fehler(&d).1, "nobody is");
        d.devices[3].reachable = Some(true);
        d.sync.failures[0].reason = SyncFailure::FAILED.into();
        assert_eq!(abgleich_fehler(&d), ("Folio".into(), true));
        d.sync.failures.clear();
        assert_eq!(abgleich_fehler(&d), (String::new(), false));
    }

    #[test]
    fn only_a_device_that_calls_others_has_a_sync_to_start() {
        let d = beispiel();
        let peer = |device: Option<&str>| PeerStatus { name: "https://192.0.2.31:7473".into(), device: device.map(String::from), ..Default::default() };
        assert!(!ruft_an(&[], &d.devices), "the others call this one");
        assert!(ruft_an(&[peer(Some(&d.devices[1].id))], &d.devices));
        assert!(ruft_an(&[peer(None)], &d.devices[..1]), "a partner only the configuration knows");
        assert!(!ruft_an(&[peer(Some("removed"))], &d.devices));
    }

    #[test]
    fn the_model_follows_the_rows() {
        let k = |name: &str, text: &str| Kopplung { name: name.into(), text: text.into() };
        let m = VecModel::from(vec![k("a", "1"), k("b", "1"), k("c", "1")]);
        for zeilen in [
            vec![k("a", "1"), k("c", "2")],
            vec![k("x", "1"), k("a", "1"), k("c", "2")],
            vec![k("c", "2"), k("x", "1"), k("a", "3"), k("a", "4")],
            vec![k("a", "4")],
            vec![],
            vec![k("b", "1")],
        ] {
            setze(&m, zeilen.clone(), |k| &k.name);
            assert_eq!(m.iter().collect::<Vec<_>>(), zeilen);
        }
    }

    #[test]
    fn pairings_that_are_no_device_of_the_list() {
        let d = beispiel();
        let p = |name: &str, own, device: Option<&str>| PairedClient { name: name.into(), own, created_at: 1, last_seen: None, device: device.map(String::from) };
        let alle = [p("Mohn", true, Some(&d.devices[1].id)), p("alt", true, None), p("weg", true, Some("x")), p("n8n", false, None)];
        let (gaeste, weitere) = kopplungen(&alle, &d.devices);
        let namen = |v: &[Kopplung]| v.iter().map(|k| k.name.to_string()).collect::<Vec<_>>();
        assert_eq!((namen(&gaeste), namen(&weitere)), (vec!["n8n".into()], vec!["alt".into(), "weg".into()]));
    }
}
