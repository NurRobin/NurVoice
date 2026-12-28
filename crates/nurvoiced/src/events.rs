//! Pushes the daemon's state changes to subscribed IPC connections
//! (`Request::Subscribe`): status, new or changed recordings, finished
//! transcripts, config changes and, to those who ask, the levels of a running
//! gespräch.
//!
//! Nothing here runs on its own while nothing changes: events go out from
//! the thread that made the change (control loop, worker, store, AI and note
//! folder threads through their `Archive`), and the level sampler only runs
//! while a gespräch records and somebody subscribed to levels.

use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use nurvoice_base::crash::CrashInfo;
use nurvoice_base::ipc::{Event, LevelSteps, StatusInfo};
use nurvoice_base::meeting::MeetingLevels;
use nurvoice_base::ipc::HotkeyState;
use nurvoice_base::ports::{HotkeyWatch, OverlayWatch};

use crate::archive::{RecordingRow, Watch};
use crate::service::{SharedLevels, SharedStatus};

/// Events one subscriber may have waiting; a client this far behind is
/// dropped with `Event::Lagged` and fetches the state again.
const QUEUE: usize = 256;

/// A level that did not change for this long counts as silence: a capture
/// whose source went quiet gets no buffers, so its peak would stand.
pub const LEVEL_STALE: Duration = Duration::from_millis(400);

/// How often the sampler reads the levels of a running gespräch. Only a
/// change worth a frame goes out (`worth_sending`), so silence costs the
/// clients nothing. Every event is a frame of the meeting window (about 4.5
/// wakeups with the GL renderer); 4 a second keep the meters live and the
/// window of a running gespräch under 40 wakeups a second.
const LEVEL_EVERY: Duration = Duration::from_millis(250);

/// Whether new levels are worth a redraw on every client: a step of two or
/// more on either track, or a track going silent or starting to sound.
/// Speech moves the peak by a step nearly every reading, and each event costs
/// the client a frame.
fn worth_sending(last: LevelSteps, now: LevelSteps) -> bool {
    let moved = |a: u8, b: u8| a.abs_diff(b) >= 2 || (a == 0) != (b == 0);
    moved(last.mic, now.mic) || moved(last.other, now.other)
}

struct Sub {
    tx: SyncSender<Event>,
    levels: bool,
    /// The app's window, by a number of its own (`Hub::open_in_app`).
    app: Option<u64>,
}

/// What the app's windows reported last.
#[derive(Default)]
struct Apps {
    /// windows that ever subscribed
    opened: u64,
    /// `Shown` requests so far, and the last one's recording
    shown: (u64, Option<i64>),
}

/// How long the app may take to answer a click, in growing steps: about 3 s.
const ANSWER_STEPS: [Duration; 6] = [
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(400),
    Duration::from_millis(800),
    Duration::from_millis(1600),
];

/// How long a started app may take until it is there for the next click.
const APP_START: Duration = Duration::from_secs(5);

pub struct Hub {
    subs: Mutex<Vec<Sub>>,
    status: SharedStatus,
    hotkeys: HotkeyWatch,
    overlay: OverlayWatch,
    last_crash: Option<CrashInfo>,
    /// the last status sent, to send only changes
    sent: Mutex<Option<StatusInfo>>,
    levels: SharedLevels,
    /// the last reading per track and since when it stands still
    level_seen: Mutex<[(u32, Option<Instant>); 2]>,
    /// the level sampler thread runs
    sampling: Mutex<bool>,
    /// The daemon's own watcher (the tray symbol): called with every status
    /// that goes out, from the thread that changed it; must not block.
    on_status: Mutex<Option<StatusWatch>>,
    /// The node API's connections while it runs.
    net: Mutex<Option<Arc<crate::netstate::NetBoard>>>,
    /// The configured speech model; every status says whether it is on disk.
    model: Mutex<Option<std::path::PathBuf>>,
    /// What config.toml is at the moment (`config_watch`).
    config: Mutex<crate::config_watch::ConfigState>,
    apps: Mutex<Apps>,
    apps_changed: Condvar,
    /// One click after the other: the second finds the window the first opened.
    opening: Mutex<()>,
}

pub type StatusWatch = Box<dyn Fn(&StatusInfo) + Send + Sync>;

/// What a status is compared by: the GPU figures move with every poll while
/// something waits for the GPU, and alone are no reason to wake every client.
fn comparable(s: &StatusInfo) -> StatusInfo {
    StatusInfo { gpu_idle_secs: None, last_gpu_util: None, last_vram_free_mb: None, last_vram_total_mb: None, ..s.clone() }
}

impl Hub {
    /// `status`: the snapshot the control loop and worker keep; `hotkeys`,
    /// `overlay` and `last_crash` complete every status. A change of the
    /// hotkey state or of the indicator's kind is pushed as it happens.
    pub fn new(status: SharedStatus, hotkeys: HotkeyWatch, overlay: OverlayWatch, last_crash: Option<CrashInfo>) -> Arc<Self> {
        let hub = Arc::new(Self {
            subs: Mutex::new(Vec::new()),
            status,
            hotkeys: hotkeys.clone(),
            overlay: overlay.clone(),
            last_crash,
            sent: Mutex::new(None),
            levels: Default::default(),
            level_seen: Mutex::new([(0, None); 2]),
            sampling: Mutex::new(false),
            on_status: Mutex::new(None),
            net: Mutex::new(None),
            model: Mutex::new(None),
            config: Mutex::new(crate::config_watch::ConfigState::Fine),
            apps: Default::default(),
            apps_changed: Condvar::new(),
            opening: Mutex::new(()),
        });
        let weak: Weak<Hub> = Arc::downgrade(&hub);
        hotkeys.on_change(move || {
            if let Some(h) = weak.upgrade() {
                h.status_changed();
            }
        });
        let weak: Weak<Hub> = Arc::downgrade(&hub);
        overlay.on_change(move || {
            if let Some(h) = weak.upgrade() {
                h.status_changed();
            }
        });
        hub
    }

    /// The status snapshot the control loop and worker write; call
    /// `status_changed` after a change.
    pub fn status_handle(&self) -> SharedStatus {
        self.status.clone()
    }

    /// The level handles of a running gespräch; the control loop fills them.
    pub fn levels(&self) -> SharedLevels {
        self.levels.clone()
    }

    /// The whole status as `Request::Status` answers it.
    pub fn status(&self) -> StatusInfo {
        let mut s = self.status.lock().unwrap().clone();
        s.hotkeys = self.hotkeys.get();
        s.keyboards = match s.hotkeys {
            HotkeyState::Keyboards { count } => count,
            _ => 0,
        };
        s.uinput = nurvoice_platform::uinput_writable();
        s.overlay = self.overlay.get();
        s.last_crash = self.last_crash.clone().map(Box::new);
        s.sync = crate::sync::health();
        s.net = self.net.lock().unwrap().as_ref().map(|n| Box::new(n.snapshot()));
        s.model_missing = self.model.lock().unwrap().as_ref().is_some_and(|m| !m.exists());
        match &*self.config.lock().unwrap() {
            crate::config_watch::ConfigState::Fine => {}
            crate::config_watch::ConfigState::Broken(e) => s.config_error = Some(e.clone()),
            crate::config_watch::ConfigState::RestartNeeded => s.config_restart = true,
        }
        s
    }

    /// Records what config.toml is (`config_watch`) and tells the clients;
    /// nothing goes out when it is the same as before.
    pub fn set_config_state(&self, state: crate::config_watch::ConfigState) {
        {
            let mut c = self.config.lock().unwrap();
            if *c == state {
                return;
            }
            *c = state;
        }
        self.status_changed();
        self.config_changed();
    }

    /// The speech model the status checks for on disk.
    pub fn set_model(&self, model: std::path::PathBuf) {
        *self.model.lock().unwrap() = Some(model);
    }

    /// Adds the node's connections to every status from now on; each change
    /// there goes out as a status.
    pub fn watch_net(self: &Arc<Self>, board: Arc<crate::netstate::NetBoard>) {
        let weak = Arc::downgrade(self);
        board.on_change(move || {
            if let Some(h) = weak.upgrade() {
                h.status_changed();
            }
        });
        *self.net.lock().unwrap() = Some(board);
        self.status_changed();
    }

    /// Call after changing the shared status; sends it when it differs from
    /// the last one sent.
    pub fn status_changed(&self) {
        let now = self.status();
        {
            let mut sent = self.sent.lock().unwrap();
            if sent.as_ref().is_some_and(|s| comparable(s) == comparable(&now)) {
                return;
            }
            *sent = Some(now.clone());
            // under the lock, so the watcher sees the changes in order
            if let Some(f) = self.on_status.lock().unwrap().as_ref() {
                f(&now);
            }
        }
        self.send(Event::Status(now));
    }

    /// Calls `f` with each changed status (the same ones subscribers get);
    /// replaces an earlier watcher.
    pub fn on_status(&self, f: StatusWatch) {
        *self.on_status.lock().unwrap() = Some(f);
    }

    /// The daemon's configuration changed while it runs.
    pub fn config_changed(&self) {
        self.send(Event::Config);
    }

    /// A recording is new or changed; `transcript`: a version was added.
    pub fn recording_changed(&self, row: &RecordingRow, transcript: bool) {
        if self.subs.lock().unwrap().is_empty() {
            return;
        }
        match serde_json::to_value(row) {
            Ok(v) => self.send(Event::Recording(v)),
            Err(e) => log::warn!("event for recording {}: {e}", row.id),
        }
        if transcript {
            self.send(Event::Transcript { id: row.id });
        }
    }

    /// A recording was deleted.
    pub fn recording_removed(&self, id: i64) {
        self.send(Event::Removed { id });
    }

    /// What an `Archive` calls after each change of a recording.
    pub fn archive_watch(self: &Arc<Self>) -> Watch {
        let weak = Arc::downgrade(self);
        Arc::new(move |row: &RecordingRow, transcript: bool| {
            if let Some(h) = weak.upgrade() {
                h.recording_changed(row, transcript);
            }
        })
    }

    /// Whether anybody listens; an archive skips reading the row otherwise.
    pub fn has_subscribers(&self) -> bool {
        !self.subs.lock().unwrap().is_empty()
    }

    /// A new subscriber; its first event is the current status.
    pub fn subscribe(self: &Arc<Self>, levels: bool) -> Receiver<Event> {
        self.subscribe_as(levels, false)
    }

    /// `app`: the subscriber is the app's window (`open_in_app`).
    pub fn subscribe_as(self: &Arc<Self>, levels: bool, app: bool) -> Receiver<Event> {
        let (tx, rx) = sync_channel(QUEUE);
        let _ = tx.try_send(Event::Status(self.status()));
        let app = app.then(|| {
            let mut apps = self.apps.lock().unwrap();
            apps.opened += 1;
            apps.opened
        });
        self.subs.lock().unwrap().push(Sub { tx, levels, app });
        self.apps_changed.notify_all();
        if levels {
            self.levels_changed();
        }
        rx
    }

    /// The app reported that it shows `recording`.
    pub fn shown(&self, recording: Option<i64>) {
        let mut apps = self.apps.lock().unwrap();
        apps.shown = (apps.shown.0 + 1, recording);
        self.apps_changed.notify_all();
    }

    /// The user clicked a notification: the open window shows `recording`,
    /// or `launch` starts the app with it. Blocks until the app is there; not
    /// for the control loop.
    pub fn open_app(&self, recording: Option<i64>, token: Option<String>, launch: impl FnOnce() -> anyhow::Result<()>) {
        let _one = self.opening.lock().unwrap();
        if self.open_in_app(recording, token) {
            return;
        }
        let before = self.apps.lock().unwrap().opened;
        if let Err(e) = launch() {
            log::warn!("the app does not start: {e:#}");
            return;
        }
        let apps = self.apps.lock().unwrap();
        let _ = self.apps_changed.wait_timeout_while(apps, APP_START, |a| a.opened == before);
    }

    /// Asks the window opened last to show `recording`; false when no window
    /// answers. A closed window stays subscribed until something is written
    /// to it, so only its `Shown` counts.
    fn open_in_app(&self, recording: Option<i64>, token: Option<String>) -> bool {
        loop {
            let newest = self.subs.lock().unwrap().iter().filter_map(|s| Some((s.app?, s.tx.clone()))).max_by_key(|(n, _)| *n);
            let Some((n, tx)) = newest else { return false };
            let before = self.apps.lock().unwrap().shown.0;
            let mut ev = Event::Open { id: recording, token: token.clone() };
            for step in ANSWER_STEPS {
                match tx.try_send(ev) {
                    Ok(()) => {}
                    Err(TrySendError::Disconnected(_)) => break,
                    Err(TrySendError::Full(_)) => return false,
                }
                let apps = self.apps.lock().unwrap();
                let (apps, _) = self
                    .apps_changed
                    .wait_timeout_while(apps, step, |a| a.shown.0 == before || a.shown.1 != recording)
                    .unwrap();
                if apps.shown.0 != before && apps.shown.1 == recording {
                    return true;
                }
                // tells a closed window from a slow one
                ev = Event::Status(self.status());
            }
            // gone, or it hangs: not asked again
            self.subs.lock().unwrap().retain(|s| s.app != Some(n));
        }
    }

    fn send(&self, ev: Event) {
        let levels = matches!(ev, Event::Levels(_));
        self.subs.lock().unwrap().retain(|s| {
            if levels && !s.levels {
                return true;
            }
            match s.tx.try_send(ev.clone()) {
                Ok(()) => true,
                Err(TrySendError::Disconnected(_)) => false,
                Err(TrySendError::Full(_)) => {
                    // the stream thread writes what waits, then Lagged, then ends
                    let tx = s.tx.clone();
                    let _ = thread::Builder::new().name("ipc-lagged".into()).spawn(move || {
                        let _ = tx.send(Event::Lagged);
                    });
                    log::warn!("an event subscriber fell behind; it fetches the state again");
                    false
                }
            }
        });
    }

    /// Peaks of microphone and other side; 0 for a track whose peak has not
    /// moved for `LEVEL_STALE` and while no gespräch runs.
    pub fn meeting_levels(&self) -> MeetingLevels {
        let Some(levels) = self.levels.lock().unwrap().clone() else { return MeetingLevels::default() };
        let mut seen = self.level_seen.lock().unwrap();
        let now = Instant::now();
        let v: Vec<f64> = levels
            .iter()
            .zip(seen.iter_mut())
            .map(|(l, (last, since))| {
                let bits = l.load(Ordering::Relaxed);
                if bits != *last || since.is_none() {
                    *last = bits;
                    *since = Some(now);
                }
                if since.is_some_and(|t| now - t > LEVEL_STALE) { 0.0 } else { f32::from_bits(bits) as f64 }
            })
            .collect();
        MeetingLevels { mic: v[0], other: v[1] }
    }

    fn wants_levels(&self) -> bool {
        self.levels.lock().unwrap().is_some() && self.subs.lock().unwrap().iter().any(|s| s.levels)
    }

    /// Call when a gespräch starts, ends or changes its source: starts the
    /// sampler when a gespräch runs and somebody wants its levels.
    pub fn levels_changed(self: &Arc<Self>) {
        let mut sampling = self.sampling.lock().unwrap();
        if *sampling || !self.wants_levels() {
            return;
        }
        *sampling = true;
        let weak = Arc::downgrade(self);
        let spawned = thread::Builder::new().name("levels".into()).spawn(move || {
            let mut last: Option<LevelSteps> = None;
            loop {
                thread::sleep(LEVEL_EVERY);
                let Some(h) = weak.upgrade() else { return };
                let mut sampling = h.sampling.lock().unwrap();
                if !h.wants_levels() {
                    *sampling = false;
                    drop(sampling);
                    // the meters go dark with the gespräch
                    if last.is_some_and(|l| l != LevelSteps::default()) {
                        h.send(Event::Levels(LevelSteps::default()));
                    }
                    return;
                }
                drop(sampling);
                let now = LevelSteps::of(h.meeting_levels());
                if last.is_none_or(|l| worth_sending(l, now)) {
                    last = Some(now);
                    h.send(Event::Levels(now));
                }
            }
        });
        if let Err(e) = spawned {
            log::warn!("level sampler: {e}");
            *sampling = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_base::ipc::OverlayKind;
    use std::sync::atomic::AtomicU32;

    fn hub() -> Arc<Hub> {
        Hub::new(Default::default(), HotkeyWatch::default(), OverlayWatch::default(), None)
    }

    #[test]
    fn a_subscriber_gets_the_status_first_and_then_only_changes() {
        let h = hub();
        let rx = h.subscribe(false);
        assert!(matches!(rx.try_recv(), Ok(Event::Status(s)) if !s.short_recording));
        h.status.lock().unwrap().short_recording = true;
        h.status_changed();
        h.status_changed();
        assert!(matches!(rx.try_recv(), Ok(Event::Status(s)) if s.short_recording));
        assert!(rx.try_recv().is_err(), "the same status is not sent twice");
        // the GPU figures alone are no change
        h.status.lock().unwrap().gpu_idle_secs = Some(4);
        h.status_changed();
        assert!(rx.try_recv().is_err());
        // The reason a job waits, unlike the idle counter, is a status change.
        h.status.lock().unwrap().gpu_wait_reason = Some("GPU busy".into());
        h.status_changed();
        assert!(matches!(rx.try_recv(), Ok(Event::Status(s)) if s.gpu_wait_reason.as_deref() == Some("GPU busy")));
        h.status.lock().unwrap().gpu_wait_reason = None;
        h.status_changed();
        assert!(matches!(rx.try_recv(), Ok(Event::Status(s)) if s.gpu_wait_reason.is_none()));
        // a keyboard plugged in reaches the clients at once
        h.hotkeys.set(HotkeyState::Keyboards { count: 1 });
        assert!(matches!(rx.try_recv(), Ok(Event::Status(s)) if s.hotkeys == HotkeyState::Keyboards { count: 1 } && s.keyboards == 1 && s.gpu_idle_secs == Some(4)));
        // so does the indicator falling back to an X11 window
        h.overlay.set(OverlayKind::X11);
        assert!(matches!(rx.try_recv(), Ok(Event::Status(s)) if s.overlay == OverlayKind::X11));
        h.config_changed();
        assert_eq!(rx.try_recv().unwrap(), Event::Config);
    }

    #[test]
    fn a_click_goes_to_the_open_window_and_starts_the_app_without_one() {
        let h = hub();
        let started = AtomicU32::new(0);
        let start = |h: &Arc<Hub>| {
            started.fetch_add(1, Ordering::Relaxed);
            // the started app subscribes; its window closes again at once
            drop(h.subscribe_as(false, true));
            Ok(())
        };
        // somebody listens (nurvoicectl events), but no window
        let other = h.subscribe(false);
        h.open_app(Some(3), None, || start(&h));
        assert_eq!(started.load(Ordering::Relaxed), 1);
        // a window that was closed does not swallow the click
        h.open_app(Some(3), None, || start(&h));
        assert_eq!(started.load(Ordering::Relaxed), 2);
        // an open one gets it, with the token, and nothing starts
        let app = h.subscribe_as(false, true);
        let h2 = h.clone();
        let window = thread::spawn(move || {
            for ev in app {
                if let Event::Open { id, token } = ev {
                    h2.shown(id);
                    return (id, token);
                }
            }
            unreachable!("the window was not asked")
        });
        h.open_app(Some(4), Some("t".into()), || start(&h));
        assert_eq!(window.join().unwrap(), (Some(4), Some("t".into())));
        assert_eq!(started.load(Ordering::Relaxed), 2);
        assert!(!other.try_iter().any(|e| matches!(e, Event::Open { .. })), "only the app is asked");
    }

    #[test]
    fn a_subscriber_that_falls_behind_gets_lagged_and_is_dropped() {
        let h = hub();
        let rx = h.subscribe(false);
        for _ in 0..QUEUE + 5 {
            h.config_changed();
        }
        assert!(!h.has_subscribers());
        let got: Vec<Event> = rx.iter().collect();
        assert_eq!(got.last(), Some(&Event::Lagged));
        assert!(got.len() <= QUEUE + 1);
        // one that went away is dropped at the next event
        let rx = h.subscribe(false);
        drop(rx);
        h.config_changed();
        assert!(!h.has_subscribers());
    }

    #[test]
    fn levels_go_out_in_steps_only_when_they_change_and_only_to_who_asked() {
        let h = hub();
        let plain = h.subscribe(false);
        let meter = h.subscribe(true);
        let _ = (plain.try_recv(), meter.try_recv());
        let mic = Arc::new(AtomicU32::new(0.5f32.to_bits()));
        let other = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        *h.levels.lock().unwrap() = Some([mic.clone(), other.clone()]);
        h.levels_changed();
        let first = meter.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(first, Event::Levels(LevelSteps { mic: LevelSteps::step(0.5), other: 0 }));
        // a peak a hair higher stays in the same step, one step up is not worth a frame either;
        // each wait covers one reading but ends before a standing peak counts as silence
        let one_reading = LEVEL_EVERY + Duration::from_millis(100);
        assert!(one_reading < LEVEL_STALE);
        mic.store(0.501f32.to_bits(), Ordering::Relaxed);
        assert!(meter.recv_timeout(one_reading).is_err());
        mic.store(0.58f32.to_bits(), Ordering::Relaxed);
        assert_eq!(LevelSteps::step(0.58), LevelSteps::step(0.5) + 1);
        assert!(meter.recv_timeout(one_reading).is_err());
        mic.store(0.05f32.to_bits(), Ordering::Relaxed);
        assert_eq!(meter.recv_timeout(Duration::from_secs(2)).unwrap(), Event::Levels(LevelSteps { mic: LevelSteps::step(0.05), other: 0 }));
        // the gespräch ends: the meters go dark and the sampler stops
        *h.levels.lock().unwrap() = None;
        assert_eq!(meter.recv_timeout(Duration::from_secs(2)).unwrap(), Event::Levels(LevelSteps::default()));
        thread::sleep(LEVEL_EVERY * 2);
        assert!(!*h.sampling.lock().unwrap());
        assert!(plain.try_recv().is_err(), "no levels for who did not ask");
    }

    #[test]
    fn levels_are_sent_for_two_steps_or_silence() {
        let l = |mic, other| LevelSteps { mic, other };
        assert!(!worth_sending(l(10, 0), l(11, 0)));
        assert!(!worth_sending(l(10, 5), l(9, 6)));
        assert!(worth_sending(l(10, 0), l(12, 0)));
        assert!(worth_sending(l(10, 5), l(10, 3)));
        assert!(worth_sending(l(1, 0), l(0, 0)), "going silent shows");
        assert!(worth_sending(l(0, 0), l(0, 1)), "starting to sound shows");
    }

    #[test]
    fn meeting_levels_are_zero_without_a_gespraech_and_when_a_track_stands_still() {
        let h = hub();
        assert_eq!(h.meeting_levels(), MeetingLevels::default());
        let mic = Arc::new(AtomicU32::new(0.5f32.to_bits()));
        let other = Arc::new(AtomicU32::new(0.25f32.to_bits()));
        *h.levels.lock().unwrap() = Some([mic.clone(), other.clone()]);
        assert_eq!(h.meeting_levels(), MeetingLevels { mic: 0.5, other: 0.25 });
        thread::sleep(LEVEL_STALE + Duration::from_millis(50));
        mic.store(0.75f32.to_bits(), Ordering::Relaxed);
        // the other side got no buffer since: its source went quiet
        assert_eq!(h.meeting_levels(), MeetingLevels { mic: 0.75, other: 0.0 });
    }
}
