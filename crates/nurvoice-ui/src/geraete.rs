//! The settings page "geräte" (ui/geraete.slint): the switch for the node
//! API, a pairing ticket with its QR code and the time it has left, the
//! paired devices with when they were last seen, the other nodes this one
//! syncs with, and how the node's connections stand.
//!
//! Connections and peers come with every status the daemon pushes. Only
//! while the page is on screen a timer runs: every second while a ticket
//! waits (its countdown, and the list, to see it redeemed), else every
//! 15 seconds for the times the devices were last seen.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use nurvoice_base::i18n::{tr, trf};
use nurvoice_base::ipc::{NetStatus, PairedClient, StatusInfo};
use slint::{ComponentHandle, Image, ModelRc, Rgb8Pixel, SharedPixelBuffer, Timer, TimerMode, VecModel};

use crate::dienst::DIENST;
use crate::update::wann_text;
use crate::{AbgleichZeile, AppWindow, GeraetZeile, Geraete, NetzZeile};

/// Ticks while a ticket waits, and while none does.
const TAKT_TICKET: Duration = Duration::from_secs(1);
const TAKT_RUHE: Duration = Duration::from_secs(15);
/// How long "sync now" shows as running without a round ending.
const ABGLEICH_HOECHSTENS: i64 = 90;

#[derive(Default)]
struct Stand {
    /// the ticket shown: for whom, when it expires, when it was made (Unix seconds)
    ticket: Option<(String, i64, i64)>,
    geraete: Vec<PairedClient>,
    /// "sync now" was pressed at this time and no round ended since
    abgleich_seit: Option<i64>,
    timer: Option<Rc<Timer>>,
}

thread_local! {
    static STAND: RefCell<Stand> = RefCell::new(Stand::default());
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

fn geraet_zeile(p: &PairedClient) -> GeraetZeile {
    let art = if p.own { tr("own device") } else { tr("foreign service") };
    let gesehen = match p.last_seen {
        Some(t) => trf("last seen {time}", &[("time", &wann(t))]),
        None => tr("not seen yet").to_string(),
    };
    GeraetZeile { name: p.name.clone().into(), text: format!("{art} · {gesehen}").into() }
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

fn abgleich_zeilen(n: &NetStatus) -> Vec<AbgleichZeile> {
    n.peers
        .iter()
        .map(|p| AbgleichZeile {
            name: peer_name(&p.name).into(),
            text: if p.last_ok > 0 {
                trf("last synced {time}", &[("time", &wann(p.last_ok))]).into()
            } else if p.last_try > 0 {
                "".into()
            } else {
                tr("not synced yet").into()
            },
            fehler: p.last_error.clone().unwrap_or_default().into(),
        })
        .collect()
}

/// From each status: whether the node runs, its connections and peers.
pub fn status(ui: &AppWindow, status: Option<&StatusInfo>) {
    let g = ui.global::<Geraete>();
    let net = status.and_then(|s| s.net.as_deref());
    g.set_laeuft(net.is_some());
    let Some(n) = net else {
        g.set_netz(ModelRc::default());
        g.set_abgleich(ModelRc::default());
        g.set_gleicht_ab(false);
        return;
    };
    g.set_netz(ModelRc::new(VecModel::from(netz_zeilen(n))));
    g.set_abgleich(ModelRc::new(VecModel::from(abgleich_zeilen(n))));
    let fertig = STAND.with(|s| {
        let mut s = s.borrow_mut();
        let fertig = s.abgleich_seit.is_some_and(|t| n.peers.iter().all(|p| p.last_try >= t) || jetzt() - t > ABGLEICH_HOECHSTENS);
        if fertig {
            s.abgleich_seit = None;
        }
        s.abgleich_seit.is_none()
    });
    if fertig {
        g.set_gleicht_ab(false);
    }
}

/// The switch as the config says it.
pub fn einst(ui: &AppWindow, cfg: &crate::settings::Settings) {
    ui.global::<Geraete>().set_an(cfg.knoten().is_some());
}

fn zeichne_geraete(ui: &AppWindow) {
    let g = ui.global::<Geraete>();
    STAND.with(|s| {
        let s = s.borrow();
        g.set_geraete(ModelRc::new(VecModel::from(s.geraete.iter().map(geraet_zeile).collect::<Vec<_>>())));
        if let Some((name, _, gemacht)) = &s.ticket {
            // the ticket's code was redeemed: a pairing of its name from then on
            let da = s.geraete.iter().any(|p| &p.name == name && p.created_at >= gemacht - 2);
            g.set_gekoppelt(da);
        }
    });
}

/// Fetches the paired devices on a worker thread.
fn laden(ui: &AppWindow) {
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let r = DIENST.gekoppelte();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            if let Ok(liste) = r {
                STAND.with(|s| s.borrow_mut().geraete = liste);
                zeichne_geraete(&ui);
            }
        });
    });
}

/// Countdown and list while the page is on screen; stops by itself.
fn takt(ui: &AppWindow) {
    let wartet = STAND.with(|s| s.borrow().ticket.as_ref().is_some_and(|(_, bis, _)| *bis > jetzt()));
    let g = ui.global::<Geraete>();
    let takt = if wartet && !g.get_gekoppelt() { TAKT_TICKET } else { TAKT_RUHE };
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

fn entkoppeln(ui: &AppWindow, i: i32) {
    let g = ui.global::<Geraete>();
    g.set_frage(-1);
    let Some(name) = STAND.with(|s| s.borrow().geraete.get(i as usize).map(|p| p.name.clone())) else { return };
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let r = DIENST.entkoppeln(&name);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            match r {
                Ok(()) => {
                    STAND.with(|s| s.borrow_mut().geraete.retain(|p| p.name != name));
                    zeichne_geraete(&ui);
                    laden(&ui);
                }
                Err(e) => ui.global::<Geraete>().set_fehler(e.to_string().into()),
            }
        });
    });
}

fn abgleichen(ui: &AppWindow) {
    let g = ui.global::<Geraete>();
    g.set_gleicht_ab(true);
    STAND.with(|s| s.borrow_mut().abgleich_seit = Some(jetzt()));
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let r = DIENST.jetzt_abgleichen();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<Geraete>();
            match r {
                Ok(()) => {
                    // a round that never ends (the service stops) frees the button anyway
                    let w = ui.as_weak();
                    Timer::single_shot(Duration::from_secs(ABGLEICH_HOECHSTENS as u64 + 1), move || {
                        if let Some(ui) = w.upgrade() {
                            STAND.with(|s| s.borrow_mut().abgleich_seit = None);
                            ui.global::<Geraete>().set_gleicht_ab(false);
                        }
                    });
                }
                Err(e) => {
                    STAND.with(|s| s.borrow_mut().abgleich_seit = None);
                    g.set_gleicht_ab(false);
                    g.set_fehler(e.to_string().into());
                }
            }
        });
    });
}

/// Binds the page's callbacks; `schalten` switches the node API in the
/// config and restarts the service (main.rs owns both).
pub fn verbinden(ui: &AppWindow, schalten: impl Fn(&AppWindow) + 'static) {
    let g = ui.global::<Geraete>();
    let w = ui.as_weak();
    g.on_zeigen({
        let w = w.clone();
        move || {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<Geraete>();
            g.set_frage(-1);
            g.set_sichtbar(true);
            laden(&ui);
            takt(&ui);
            // screenshot aid: NV_KOPPELN=NAME makes a ticket for NAME as if typed and clicked
            if let Ok(name) = std::env::var("NV_KOPPELN")
                && !g.get_ticket()
            {
                g.set_name(name.into());
                erstellen(&ui);
            }
        }
    });
    g.on_schalten({
        let w = w.clone();
        move || {
            if let Some(ui) = w.upgrade() {
                schalten(&ui);
            }
        }
    });
    g.on_erstellen({
        let w = w.clone();
        move || {
            if let Some(ui) = w.upgrade() {
                erstellen(&ui);
            }
        }
    });
    g.on_kopieren({
        let w = w.clone();
        move || {
            let Some(ui) = w.upgrade() else { return };
            let code = ui.global::<Geraete>().get_code().to_string();
            if crate::zwischenablage().set_text(&code).is_ok() {
                ui.invoke_quittiere("node".into());
            }
        }
    });
    g.on_verwerfen({
        let w = w.clone();
        move || {
            if let Some(ui) = w.upgrade() {
                verwerfen(&ui);
            }
        }
    });
    g.on_entkoppeln({
        let w = w.clone();
        move |i| {
            if let Some(ui) = w.upgrade() {
                entkoppeln(&ui, i);
            }
        }
    });
    g.on_neustarten({
        let w = w.clone();
        move || {
            if let Some(ui) = w.upgrade() {
                ui.invoke_e_neustart();
            }
        }
    });
    g.on_abgleichen(move || {
        if let Some(ui) = w.upgrade() {
            abgleichen(&ui);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_base::ipc::{BridgeStatus, LanStatus, PeerStatus, PushStatus, RelayStatus};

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
            peers: vec![PeerStatus { name: "https://10.0.0.2:7473".into(), ..Default::default() }],
            ..Default::default()
        };
        let z: Vec<String> = netz_zeilen(&n).iter().map(|r| r.zustand.to_string()).collect();
        assert_eq!(z, ["", "fehler", "fehler", "ok"]);
        let a = abgleich_zeilen(&n);
        assert_eq!((a[0].name.as_str(), a[0].fehler.as_str()), ("10.0.0.2:7473", ""));
    }
}
