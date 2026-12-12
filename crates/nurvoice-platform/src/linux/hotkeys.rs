//! Exclusive keyboard grab with pass-through. Every physical keyboard is grabbed
//! (EVIOCGRAB) and mirrored to a uinput device; all events are forwarded except the
//! ones that belong to a NurVoice chord. The kernel drops the grab and the mirror
//! when the process dies, so a crash or kill -9 frees the keyboard immediately.
//!
//! The grab follows the user's session (`session`): while it is locked or
//! another user's is in front, every keyboard is let go and none is taken.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use evdev::raw_stream::RawDevice;
use evdev::{EventType, InputEvent, KeyCode, SynchronizationCode};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nurvoice_base::chord::{Bindings, Chord, HotkeyEvent};
use nurvoice_base::ipc::HotkeyState;
use nurvoice_base::keys::Key;
use nurvoice_base::ports::HotkeyWatch;

use super::uinput::{MIRROR_PREFIX, Mirror};

/// Device names (substrings) to grab. Empty means automatic: every full keyboard
/// that is not part of a mouse. Grabbing a device hides it from every other reader
/// (key remappers, for example), so the list should name only what is needed.
pub type Filter = Vec<String>;

/// What the device threads saw, turned into the reported `HotkeyState`.
#[derive(Clone, Default)]
pub struct Tally {
    watch: HotkeyWatch,
    seen: Arc<Mutex<Seen>>,
}

#[derive(Default)]
struct Seen {
    grabbed: HashSet<PathBuf>,
    /// Devices whose open failed with EACCES; a later open or their removal
    /// takes them out again (udev sets the ACL of a new device a moment late).
    input_denied: HashSet<PathBuf>,
    uinput_denied: bool,
}

impl Tally {
    pub fn new(watch: HotkeyWatch) -> Self {
        let t = Self { watch, seen: Default::default() };
        t.update(|_| {});
        t
    }

    fn update(&self, f: impl FnOnce(&mut Seen)) {
        let mut s = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut s);
        let state = HotkeyState::of_grab(s.grabbed.len() as u32, !s.input_denied.is_empty(), s.uinput_denied);
        if let HotkeyState::NoAccess { device } = &state
            && self.watch.get() != state
        {
            log::error!("no permission for {device}: the hotkeys do not work");
        }
        self.watch.set(state);
    }

    pub fn watch(&self) -> HotkeyWatch {
        self.watch.clone()
    }

    /// The paste keyboard could not be created: /dev/uinput is closed to us
    /// when the error says so.
    pub fn uinput_failed(&self, e: &std::io::Error) {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            self.update(|s| s.uinput_denied = true);
        }
    }
}

/// Whether the user is at the machine, shared by all device threads. `away`
/// is readable in a poll while it holds, so a thread blocked on its keyboard
/// wakes and lets it go.
#[derive(Clone)]
struct Presence {
    away: Arc<AtomicBool>,
    /// an eventfd: readable while away
    wake: Arc<OwnedFd>,
}

impl Presence {
    fn new() -> std::io::Result<Self> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a descriptor eventfd just returned, owned by nobody else
        Ok(Self { away: Default::default(), wake: Arc::new(unsafe { OwnedFd::from_raw_fd(fd) }) })
    }

    fn away(&self) -> bool {
        self.away.load(Ordering::SeqCst)
    }

    fn set_away(&self, away: bool) {
        self.away.store(away, Ordering::SeqCst);
        let mut n = 1u64;
        // SAFETY: eight bytes of `n`, as an eventfd expects; a read that
        // finds the counter at zero fails with EAGAIN, which is fine
        unsafe {
            if away {
                libc::write(self.wake.as_raw_fd(), (&raw const n).cast(), 8);
            } else {
                libc::read(self.wake.as_raw_fd(), (&raw mut n).cast(), 8);
            }
        }
    }
}

fn is_keyboard(dev: &RawDevice, filter: &Filter) -> bool {
    let name = dev.name().unwrap_or("");
    if name.starts_with(MIRROR_PREFIX) || dev.input_id().bus_type().0 == 0x06 {
        return false;
    }
    let full = dev.supported_keys().is_some_and(|k| {
        k.contains(KeyCode::KEY_SPACE) && k.contains(KeyCode::KEY_LEFTCTRL) && k.contains(KeyCode::KEY_A)
    });
    if !filter.is_empty() {
        return full && filter.iter().any(|f| name.contains(f.as_str()));
    }
    // gaming mice expose a full "keyboard" interface next to their pointer
    full && dev.supported_relative_axes().is_none_or(|r| r.iter().next().is_none())
}

/// Read-only overview for `nurvoiced --list-keyboards`: which devices the
/// current filter would grab. Does not grab anything.
pub fn list(filter: &Filter) -> Result<Vec<(PathBuf, String, bool)>> {
    let mut out = Vec::new();
    let mut paths: Vec<PathBuf> = std::fs::read_dir("/dev/input")?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().is_some_and(|n| n.as_bytes().starts_with(b"event")))
        .collect();
    paths.sort_by_key(|p| p.file_name().and_then(|n| n.to_str()?.strip_prefix("event")?.parse::<u32>().ok()));
    for p in paths {
        let Ok(dev) = RawDevice::open(&p) else { continue };
        let full = dev.supported_keys().is_some_and(|k| k.contains(KeyCode::KEY_SPACE) && k.contains(KeyCode::KEY_A));
        if full {
            out.push((p, dev.name().unwrap_or("?").to_string(), is_keyboard(&dev, filter)));
        }
    }
    Ok(out)
}

/// Grabbing while a key is down would leave that key stuck in the compositor,
/// because its release would arrive on the mirror instead of the physical device.
fn wait_until_released(dev: &RawDevice, presence: &Presence) -> Result<()> {
    let start = Instant::now();
    loop {
        if presence.away() || dev.get_key_state()?.iter().next().is_none() {
            return Ok(());
        }
        if start.elapsed() > Duration::from_secs(1) {
            thread::sleep(Duration::from_millis(100));
        } else {
            thread::sleep(Duration::from_millis(20));
        }
    }
}

fn run_device(path: &Path, tx: &Sender<HotkeyEvent>, filter: &Filter, bindings: Bindings, tally: &Tally, presence: &Presence) -> Result<()> {
    // own virtual devices (mirrors, the paste keyboard): skip before opening, udev
    // may not have granted access to a freshly created one yet
    let sys_name = path.file_name().map(|n| Path::new("/sys/class/input").join(n).join("device/name"));
    let own = |n: &str| {
        let n = n.trim_end();
        n.starts_with(MIRROR_PREFIX) || n == super::uinput::paste_name()
    };
    if sys_name.and_then(|p| std::fs::read_to_string(p).ok()).is_some_and(|n| own(&n)) {
        return Ok(());
    }
    let denied = |e: &std::io::Error| e.kind() == std::io::ErrorKind::PermissionDenied;
    let opened = RawDevice::open(path);
    let refused = opened.as_ref().err().is_some_and(denied);
    tally.update(|s| {
        if refused {
            s.input_denied.insert(path.to_path_buf());
        } else {
            s.input_denied.remove(path);
        }
    });
    if opened.as_ref().err().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        // removed again (IN_DELETE, or a device that came and went)
        return Ok(());
    }
    let mut dev = opened.with_context(|| format!("open {}", path.display()))?;
    if !is_keyboard(&dev, filter) {
        return Ok(());
    }
    let name = dev.name().unwrap_or("?").to_string();
    wait_until_released(&dev, presence)?;
    if presence.away() {
        return Ok(());
    }
    let mut mirror = match Mirror::of(&dev) {
        Ok(m) => m,
        Err(e) => {
            if denied(&e) {
                tally.update(|s| s.uinput_denied = true);
            }
            return Err(e).context("create uinput mirror");
        }
    };
    dev.grab().context("EVIOCGRAB (held by another program, such as a key remapper?)")?;
    log::info!("grabbed {} ({name})", path.display());
    tally.update(|s| {
        s.grabbed.insert(path.to_path_buf());
        s.uinput_denied = false;
    });

    let mut chord = Chord::new(bindings);
    // the chord measures taps and double taps on this clock
    let t0 = Instant::now();
    let mut frame: Vec<InputEvent> = Vec::with_capacity(8);
    // keys whose press was seen and whose release was not yet, and whether
    // the kernel just told us its buffer overflowed (SYN_DROPPED)
    let mut down: HashSet<u16> = HashSet::new();
    let mut dropped = false;
    let mut led_forwarder = LedForwarder::default();
    let result = (|| -> Result<()> {
        loop {
            let (dev_ready, mirror_ready) = {
                let mut fds = [
                    PollFd::new(dev.as_fd(), PollFlags::POLLIN),
                    PollFd::new(mirror.as_fd(), PollFlags::POLLIN),
                    PollFd::new(presence.wake.as_fd(), PollFlags::POLLIN),
                ];
                match poll(&mut fds, PollTimeout::NONE) {
                    Err(nix::errno::Errno::EINTR) => continue,
                    r => r?,
                };
                let ready = |f: &PollFd| {
                    f.revents().is_some_and(|r| r.intersects(PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR))
                };
                (ready(&fds[0]), ready(&fds[1]))
            };
            if presence.away() {
                // dropping the device and its mirror ends the grab and lets
                // go of every key the mirror still holds
                return Ok(());
            }
            if mirror_ready {
                // only real changes go down: the compositor may repeat a state
                let leds = led_forwarder.changed(&mirror.read_leds()?);
                if !leds.is_empty() {
                    dev.send_events(&leds)?;
                }
            }
            if !dev_ready {
                continue;
            }
            let events: Vec<InputEvent> = dev.fetch_events()?.collect();
            for ev in events {
                match ev.event_type() {
                    EventType::SYNCHRONIZATION => {
                        if ev.code() == SynchronizationCode::SYN_DROPPED.0 {
                            frame.clear();
                            dropped = true;
                        } else if ev.code() == SynchronizationCode::SYN_REPORT.0 {
                            if dropped {
                                // events were lost, a release among them
                                // perhaps: a key the keyboard no longer holds
                                // is let go here as if its release had come,
                                // or it would stay down on the mirror (and
                                // repeat in the focused window) and in the chord
                                dropped = false;
                                let held = dev.get_key_state()?;
                                let now_ms = t0.elapsed().as_millis() as u64;
                                for code in missed_releases(&down, |c| held.contains(KeyCode::new(c))) {
                                    down.remove(&code);
                                    let (forward, hks) = chord.on_key(Key(code), 0, now_ms);
                                    for hk in hks {
                                        let _ = tx.send(hk);
                                    }
                                    if forward {
                                        frame.push(InputEvent::new(EventType::KEY.0, code, 0));
                                    }
                                }
                            }
                            if !frame.is_empty() {
                                mirror.emit(&frame)?;
                                frame.clear();
                            }
                        }
                    }
                    // the rest of a report the kernel cut is not to be trusted
                    _ if dropped => {}
                    EventType::KEY => {
                        match ev.value() {
                            1 => drop(down.insert(ev.code())),
                            0 => drop(down.remove(&ev.code())),
                            _ => {}
                        }
                        let now_ms = t0.elapsed().as_millis() as u64;
                        let (forward, hks) = chord.on_key(Key(ev.code()), ev.value(), now_ms);
                        for hk in hks {
                            let _ = tx.send(hk);
                        }
                        // the compositor makes its own autorepeat from the press
                        if forward && ev.value() != 2 {
                            frame.push(ev);
                        }
                    }
                    // LED events on the grabbed device are the echo of what we just sent
                    // down from the mirror; passing them up again closes a loop that
                    // floods the keyboard with LED reports when the grabbed device is
                    // itself a remapper's virtual keyboard that forwards LEDs to the real one
                    _ if !forward_grabbed_event(ev) => {}
                    // A dropped key leaves its MSC_SCAN orphaned in the frame; harmless.
                    _ => frame.push(ev),
                }
            }
        }
    })();
    if let Some(hk) = chord.abort() {
        let _ = tx.send(hk);
    }
    tally.update(|s| {
        s.grabbed.remove(path);
    });
    log::info!("released {} ({name}): {result:?}", path.display());
    result
}

/// Passes only the mirror's LED states that changed down to the grabbed device.
#[derive(Default)]
struct LedForwarder {
    last_state: HashMap<u16, i32>,
}

impl LedForwarder {
    fn changed(&mut self, events: &[InputEvent]) -> Vec<InputEvent> {
        events
            .iter()
            .filter_map(|event| {
                let changed = self.last_state.insert(event.code(), event.value()) != Some(event.value());
                changed.then(|| InputEvent::new(event.event_type().0, event.code(), event.value()))
            })
            .collect()
    }
}

/// The grabbed device reports the LEDs we set; those echoes must never go
/// up to the mirror again.
fn forward_grabbed_event(event: InputEvent) -> bool {
    event.event_type() != EventType::LED
}

/// The keys of `seen_down` the keyboard no longer holds, in a fixed order.
fn missed_releases(seen_down: &HashSet<u16>, held: impl Fn(u16) -> bool) -> Vec<u16> {
    let mut gone: Vec<u16> = seen_down.iter().copied().filter(|c| !held(*c)).collect();
    gone.sort_unstable();
    gone
}

/// Whether trying the keyboard again can help: not when access is missing
/// (a change of its rights starts a new try by itself) and not while away.
fn worth_retrying(e: &anyhow::Error) -> bool {
    !e.chain().any(|c| c.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::PermissionDenied))
}

/// Tries after a failed keyboard, with a growing pause in between.
const RETRIES: u32 = 5;

/// Takes a keyboard's path off the list of running threads when its thread
/// ends, also by a panic: a path left there would never be tried again.
struct Running {
    active: Active,
    path: PathBuf,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.active.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.path);
    }
}

type Active = Arc<Mutex<HashSet<PathBuf>>>;

fn spawn_device(path: PathBuf, active: &Active, tx: &Sender<HotkeyEvent>, filter: &Filter, bindings: Bindings, tally: &Tally, presence: &Presence) {
    if !path.file_name().is_some_and(|n| n.as_bytes().starts_with(b"event")) {
        return;
    }
    // a keyboard plugged in at a locked screen is taken when the user is back
    if presence.away() {
        return;
    }
    if !active.lock().unwrap_or_else(|e| e.into_inner()).insert(path.clone()) {
        return;
    }
    let active = active.clone();
    let tx = tx.clone();
    let filter = filter.clone();
    let tally = tally.clone();
    let presence = presence.clone();
    thread::Builder::new()
        .name(format!("kbd-{}", path.file_name().unwrap().to_string_lossy()))
        .spawn(move || {
            let _running = Running { active, path: path.clone() };
            // a keyboard that failed (its mirror would not take a report, a
            // grab held by another program for a moment) is tried again a few
            // times: until now only unplugging it brought its shortcuts back
            let mut pause = Duration::from_secs(1);
            for attempt in 0..=RETRIES {
                let Err(e) = run_device(&path, &tx, &filter, bindings, &tally, &presence) else { return };
                log::warn!("{}: {e:#}", path.display());
                if attempt == RETRIES || !worth_retrying(&e) || presence.away() || !path.exists() {
                    return;
                }
                thread::sleep(pause);
                pause *= 2;
            }
        })
        .expect("spawn keyboard thread");
}

fn spawn_all(active: &Active, tx: &Sender<HotkeyEvent>, filter: &Filter, bindings: Bindings, tally: &Tally, presence: &Presence) -> Result<()> {
    for entry in std::fs::read_dir("/dev/input")? {
        spawn_device(entry?.path(), active, tx, filter, bindings, tally, presence);
    }
    Ok(())
}

/// The running grab: lets go of every keyboard when the user leaves and
/// takes them again when they are back.
#[derive(Clone)]
pub struct Grabs {
    active: Active,
    tx: Sender<HotkeyEvent>,
    filter: Filter,
    bindings: Bindings,
    tally: Tally,
    presence: Presence,
}

impl Grabs {
    /// The threads of the keyboards end by themselves once the user is
    /// away; before the keyboards are taken again this waits for them, since
    /// a keyboard whose thread still runs would be skipped.
    pub fn set_present(&self, is_present: bool) {
        self.presence.set_away(!is_present);
        if !is_present {
            return;
        }
        let start = Instant::now();
        while !self.active.lock().unwrap_or_else(|e| e.into_inner()).is_empty() && start.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(20));
        }
        if let Err(e) = spawn_all(&self.active, &self.tx, &self.filter, self.bindings, &self.tally, &self.presence) {
            log::warn!("/dev/input: {e:#}");
        }
    }
}

/// Grab all present keyboards and keep watching /dev/input for new ones.
/// A device whose permissions change (IN_ATTRIB: nurvoice-keyboard-access
/// sets ACLs) is tried again, and every keyboard when /dev/uinput changes or
/// appears, so access granted while the service runs takes effect without a
/// restart.
///
/// With `follow_session` the keyboards are only held while the user's
/// session is in front and unlocked.
pub fn spawn(tx: Sender<HotkeyEvent>, filter: Filter, bindings: Bindings, tally: Tally, follow: bool) -> Result<Grabs> {
    let active: Active = Default::default();
    let presence = Presence::new().context("eventfd")?;
    spawn_all(&active, &tx, &filter, bindings, &tally, &presence)?;
    let grabs = Grabs {
        active: active.clone(),
        tx: tx.clone(),
        filter: filter.clone(),
        bindings,
        tally: tally.clone(),
        presence: presence.clone(),
    };
    if follow {
        let g = grabs.clone();
        if let Err(e) = super::session::watch(move |is_present| g.set_present(is_present)) {
            log::warn!("session watch: {e}");
        }
    }
    let ino = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
    if ino < 0 {
        return Err(std::io::Error::last_os_error()).context("inotify_init1");
    }
    let wd = unsafe {
        libc::inotify_add_watch(ino, c"/dev/input".as_ptr(), libc::IN_CREATE | libc::IN_ATTRIB | libc::IN_DELETE)
    };
    if wd < 0 {
        return Err(std::io::Error::last_os_error()).context("inotify_add_watch /dev/input");
    }
    // /dev rather than /dev/uinput itself: watching a file needs read access
    // to it, which is what may be missing; IN_CREATE for a module loaded late
    let dev_wd = unsafe { libc::inotify_add_watch(ino, c"/dev".as_ptr(), libc::IN_CREATE | libc::IN_ATTRIB) };
    thread::Builder::new().name("kbd-hotplug".into()).spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe { libc::read(ino, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                log::error!("inotify read failed; hotplug disabled");
                return;
            }
            let mut off = 0usize;
            let mut uinput_changed = false;
            while off + size_of::<libc::inotify_event>() <= n as usize {
                let ev: libc::inotify_event = unsafe { std::ptr::read_unaligned(buf[off..].as_ptr().cast()) };
                let name_start = off + size_of::<libc::inotify_event>();
                let raw = &buf[name_start..name_start + ev.len as usize];
                let name = raw.split(|b| *b == 0).next().unwrap_or_default();
                if dev_wd >= 0 && ev.wd == dev_wd {
                    uinput_changed |= name == b"uinput";
                } else if !name.is_empty() {
                    let path = Path::new("/dev/input").join(OsStr::from_bytes(name));
                    // udev sets the ACL shortly after creation
                    thread::sleep(Duration::from_millis(50));
                    spawn_device(path, &active, &tx, &filter, bindings, &tally, &presence);
                }
                off = name_start + ev.len as usize;
            }
            if uinput_changed {
                log::info!("/dev/uinput changed; trying the keyboards again");
                thread::sleep(Duration::from_millis(50));
                if let Err(e) = spawn_all(&active, &tx, &filter, bindings, &tally, &presence) {
                    log::warn!("/dev/input: {e:#}");
                }
            }
        }
    })?;
    Ok(grabs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn readable(p: &Presence) -> bool {
        let mut fds = [PollFd::new(p.wake.as_fd(), PollFlags::POLLIN)];
        poll(&mut fds, PollTimeout::ZERO).unwrap() > 0
    }

    #[test]
    fn grabbed_led_reports_are_never_forwarded_to_the_mirror() {
        let led = InputEvent::new(EventType::LED.0, 0, 1);
        let key = InputEvent::new(EventType::KEY.0, KeyCode::KEY_A.0, 1);

        assert!(!forward_grabbed_event(led));
        assert!(forward_grabbed_event(key));
    }

    #[test]
    fn the_same_mirror_led_state_is_forwarded_only_once() {
        let mut forwarder = LedForwarder::default();
        let caps_lock_on = InputEvent::new(EventType::LED.0, 0, 1);

        assert_eq!(forwarder.changed(&[caps_lock_on]).len(), 1);
        assert!(forwarder.changed(&[caps_lock_on]).is_empty());
    }

    #[test]
    fn alternating_led_states_and_grabbed_echoes_have_bounded_writes() {
        let mut forwarder = LedForwarder::default();
        let states = [1, 1, 0, 0, 1, 1, 0, 0];
        let mut writes = 0;

        for state in states {
            let mirror_event = InputEvent::new(EventType::LED.0, 0, state);
            let forwarded = forwarder.changed(&[mirror_event]);
            writes += forwarded.len();

            // every write may come back from the grabbed device as an echo;
            // that echo must not produce another event for the mirror
            assert!(forwarded.into_iter().all(|event| !forward_grabbed_event(event)));
        }

        assert_eq!(writes, 4);
        assert!(writes <= states.len());
    }

    /// The device threads sleep in poll on their keyboard; being away has to
    /// wake every one of them, and being back must let them sleep again.
    #[test]
    fn after_lost_events_only_keys_no_longer_held_are_let_go() {
        let seen: HashSet<u16> = [29, 42, 57].into();
        assert_eq!(missed_releases(&seen, |c| c == 42), vec![29, 57]);
        assert_eq!(missed_releases(&seen, |_| true), Vec::<u16>::new());
        assert_eq!(missed_releases(&HashSet::new(), |_| false), Vec::<u16>::new());
    }

    #[test]
    fn a_refused_keyboard_is_left_to_the_watch_of_its_rights() {
        let denied = anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::PermissionDenied)).context("open /dev/input/event3");
        assert!(!worth_retrying(&denied));
        let busy = anyhow::Error::from(std::io::Error::from_raw_os_error(libc::EBUSY)).context("EVIOCGRAB");
        assert!(worth_retrying(&busy));
        assert!(worth_retrying(&anyhow::anyhow!("something else")));
    }

    #[test]
    fn a_thread_that_ends_frees_its_keyboard_for_the_next_try() {
        let active: Active = Default::default();
        let path = PathBuf::from("/dev/input/event99");
        active.lock().unwrap().insert(path.clone());
        let a = active.clone();
        let _ = thread::spawn(move || {
            let _running = Running { active: a, path };
            panic!("the thread dies");
        })
        .join();
        assert!(active.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    }

    #[test]
    fn being_away_wakes_a_poll_until_the_user_is_back() {
        let p = Presence::new().unwrap();
        assert!(!p.away() && !readable(&p));
        for _ in 0..2 {
            p.set_away(true);
            // told twice (locked, then also in the background) is still one state
            p.set_away(true);
            assert!(p.away() && readable(&p) && readable(&p.clone()), "every thread sees it, none consumes it");
            p.set_away(false);
            assert!(!p.away() && !readable(&p));
        }
        p.set_away(false);
        assert!(!readable(&p));
    }
}
