//! The daemon's tray symbol (`nurvoice_platform::tray`): shows each status
//! change the hub sends out and turns picks from its menu into events of the
//! control loop. Shown from the moment the daemon is ready until the
//! returned handle is dropped; `tray = false` in the config leaves it out.

use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use nurvoice_platform::tray::{self, OnCommand, Tray, TrayCommand, TrayView};

use crate::events::Hub;
use crate::service::Ev;

/// Shows the symbol for `hub`'s status; None where the system has no tray
/// (logged, the daemon runs on without it).
pub fn start(hub: &Arc<Hub>, events: Sender<Ev>) -> Option<Arc<Tray>> {
    let events = Mutex::new(events);
    let on_command: OnCommand = Arc::new(move |cmd| {
        log::debug!("tray: {cmd:?}");
        let send = |ev| {
            let _ = events.lock().unwrap().send(ev);
        };
        match cmd {
            TrayCommand::OpenApp => {
                if let Err(e) = tray::launch_app(None, None) {
                    log::warn!("tray: the app does not start: {e:#}");
                }
            }
            TrayCommand::OpenNotes(dir) => {
                if let Err(e) = tray::open_folder(&dir) {
                    log::warn!("tray: {} does not open: {e:#}", dir.display());
                }
            }
            TrayCommand::SetPaused(on) => send(Ev::SetPaused(on)),
            TrayCommand::Quit => send(Ev::Shutdown),
        }
    });
    let view = TrayView::of(&hub.status());
    let tray = match Tray::spawn(view.clone(), on_command) {
        Ok(t) => Arc::new(t),
        Err(e) => {
            log::info!("no tray symbol: {e:#}");
            return None;
        }
    };
    let weak = Arc::downgrade(&tray);
    let last = Mutex::new(view);
    hub.on_status(Box::new(move |s| {
        let view = TrayView::of(s);
        let mut last = last.lock().unwrap();
        if *last == view {
            return;
        }
        *last = view.clone();
        if let Some(t) = weak.upgrade() {
            t.set(view);
        }
    }));
    Some(tray)
}
