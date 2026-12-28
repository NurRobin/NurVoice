//! The NurVoice symbol in the notification area (Windows) or the system tray
//! (Linux, StatusNotifierItem), owned by the daemon.
//!
//! This part is plain logic and compiled everywhere: which state a status
//! shows, the texts, the menu and the icon pixels. `Tray::spawn` hands the
//! view to the backend of the running OS (`linux::tray`, `windows::tray`);
//! macOS has none yet and reports that. Every backend blocks on its event
//! source while nothing changes, so an idle daemon does not wake for it.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use nurvoice_base::i18n::tr;
use nurvoice_base::ipc::{HotkeyState, StatusInfo};

/// What the symbol shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayState {
    /// The hotkeys are not up yet, or the speech model is loading.
    Loading,
    Ready,
    /// A schnipsel, memo or gespräch records.
    Recording,
    /// The user paused the hotkeys.
    Paused,
    /// The hotkeys cannot work, or the speech model does not load.
    Error,
}

/// Everything a backend draws: symbol, tooltip and menu.
#[derive(Debug, Clone, PartialEq)]
pub struct TrayView {
    pub state: TrayState,
    /// The state in words, for the tooltip and the menu's first line.
    pub status: String,
    pub paused: bool,
    /// The note folder while it is on.
    pub notes: Option<PathBuf>,
}

/// What the user picked on the symbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayCommand {
    /// Open the app (double click, primary activation, the menu).
    OpenApp,
    SetPaused(bool),
    OpenNotes(PathBuf),
    /// End the daemon.
    Quit,
}

/// Receives the commands; called on the backend's thread.
pub type OnCommand = Arc<dyn Fn(TrayCommand) + Send + Sync>;

pub const TITLE: &str = "NurVoice";

impl TrayView {
    /// The view of a daemon status. A recording shows over everything else,
    /// an error over a pause.
    pub fn of(s: &StatusInfo) -> Self {
        let (state, status) = if s.short_recording || s.long_recording || s.meeting_recording {
            (TrayState::Recording, tr("recording").to_string())
        } else if let Some(why) = hotkey_error(&s.hotkeys) {
            (TrayState::Error, why.to_string())
        } else if s.asr_error.is_some() {
            (TrayState::Error, tr("error: the speech model does not load").to_string())
        } else if s.paused {
            (TrayState::Paused, tr("paused").to_string())
        } else if s.asr_loading {
            (TrayState::Loading, tr("loading the speech model …").to_string())
        } else if s.hotkeys == HotkeyState::Unknown {
            (TrayState::Loading, tr("starting …").to_string())
        } else if s.queued_job_running.is_some() {
            (TrayState::Ready, tr("ready, transcribing …").to_string())
        } else {
            (TrayState::Ready, tr("ready").to_string())
        };
        let notes = s.vault.as_ref().filter(|v| v.on && !v.dir.is_empty()).map(|v| PathBuf::from(&v.dir));
        Self { state, status, paused: s.paused, notes }
    }

    /// One line: "NurVoice: ready".
    pub fn tooltip(&self) -> String {
        format!("{TITLE}: {}", self.status)
    }
}

fn hotkey_error(h: &HotkeyState) -> Option<&'static str> {
    match h {
        HotkeyState::NoAccess { .. } => Some(tr("error: no keyboard access")),
        HotkeyState::Keyboards { count: 0 } => Some(tr("error: no keyboard found")),
        _ => None,
    }
}

/// One line of the menu. Ids are fixed, so a host that clicks an id from an
/// older layout still gets the right command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItem {
    pub id: i32,
    pub label: String,
    pub enabled: bool,
    pub separator: bool,
    pub command: Option<TrayCommand>,
}

pub const MENU_STATUS: i32 = 1;
pub const MENU_OPEN: i32 = 2;
pub const MENU_PAUSE: i32 = 3;
pub const MENU_NOTES: i32 = 4;
pub const MENU_SEPARATOR: i32 = 5;
pub const MENU_QUIT: i32 = 6;

/// The menu: the state (not clickable), open the app, pause or resume, the
/// note folder while it is on, and quit.
pub fn menu(view: &TrayView) -> Vec<MenuItem> {
    let item = |id, label: String, command| MenuItem { id, label, enabled: true, separator: false, command: Some(command) };
    let mut m = vec![
        MenuItem { id: MENU_STATUS, label: view.tooltip(), enabled: false, separator: false, command: None },
        item(MENU_OPEN, tr("open NurVoice").into(), TrayCommand::OpenApp),
        if view.paused {
            item(MENU_PAUSE, tr("resume dictation").into(), TrayCommand::SetPaused(false))
        } else {
            item(MENU_PAUSE, tr("pause dictation").into(), TrayCommand::SetPaused(true))
        },
    ];
    if let Some(dir) = &view.notes {
        m.push(item(MENU_NOTES, tr("open note folder").into(), TrayCommand::OpenNotes(dir.clone())));
    }
    m.push(MenuItem { id: MENU_SEPARATOR, label: String::new(), enabled: true, separator: true, command: None });
    m.push(item(MENU_QUIT, tr("quit service").into(), TrayCommand::Quit));
    m
}

/// The command behind menu id `id` in `view`'s menu.
pub fn command_of(view: &TrayView, id: i32) -> Option<TrayCommand> {
    menu(view).into_iter().find(|i| i.id == id).and_then(|i| i.command)
}

// ---------------------------------------------------------------- icon

#[derive(Clone, Copy)]
struct Rgb(u8, u8, u8);

const PAPER: Rgb = Rgb(0xee, 0xee, 0xec);
const INK: Rgb = Rgb(0x12, 0x12, 0x12);
const ORANGE: Rgb = Rgb(0xff, 0x55, 0x00);
const GREY: Rgb = Rgb(0x8a, 0x8a, 0x8a);
const RED: Rgb = Rgb(0xd4, 0x00, 0x1a);
const WHITE: Rgb = Rgb(0xff, 0xff, 0xff);

/// Signed distance from (x, y) to a rounded rectangle; negative inside.
fn rounded_rect(x: f32, y: f32, (x0, y0, x1, y1): (f32, f32, f32, f32), r: f32) -> f32 {
    let (cx, cy, hx, hy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0, (x1 - x0) / 2.0, (y1 - y0) / 2.0);
    let qx = (x - cx).abs() - hx + r;
    let qy = (y - cy).abs() - hy + r;
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

/// The colour at (x, y) of the 128-unit artwork (dist/nurvoice.svg) in
/// `state`; None outside. `line`: stroke and bar width in units, wider at
/// small sizes so they keep a pixel.
fn paint(state: TrayState, x: f32, y: f32, line: f32) -> Option<Rgb> {
    let (fill, frame, bars) = match state {
        TrayState::Ready => (PAPER, INK, INK),
        TrayState::Recording => (ORANGE, INK, INK),
        TrayState::Loading => (PAPER, GREY, GREY),
        TrayState::Paused => (PAPER, GREY, GREY),
        TrayState::Error => (PAPER, RED, INK),
    };
    let tile = rounded_rect(x, y, (8.0, 8.0, 120.0, 120.0), 14.0);
    if tile > line / 2.0 {
        return None;
    }
    let mut c = if tile > -line / 2.0 { frame } else { fill };
    let bar_w = line.max(8.0);
    for (bx, y0, y1) in [(30.0, 54.0, 74.0), (44.0, 42.0, 86.0), (58.0, 32.0, 96.0), (72.0, 46.0, 82.0)] {
        let cx = bx + 4.0;
        if rounded_rect(x, y, (cx - bar_w / 2.0, y0, cx + bar_w / 2.0, y1), 2.0) <= 0.0 {
            c = bars;
        }
    }
    let d = (x - 94.0).hypot(y - 64.0);
    match state {
        TrayState::Ready if d <= 8.0 => c = ORANGE,
        TrayState::Recording if d <= 12.0 => c = WHITE,
        TrayState::Loading if (d - 8.0).abs() <= line.max(3.0) / 2.0 => c = GREY,
        TrayState::Error if d <= 12.0 => c = RED,
        TrayState::Paused => {
            for px in [86.0, 98.0] {
                if rounded_rect(x, y, (px - 3.0, 52.0, px + 3.0, 76.0), 1.0) <= 0.0 {
                    c = INK;
                }
            }
        }
        _ => {}
    }
    Some(c)
}

/// The symbol for `state` as `size`×`size` pixels, RGBA with straight alpha,
/// rows from the top. Antialiased with 4×4 samples per pixel.
pub fn icon_rgba(state: TrayState, size: u32) -> Vec<u8> {
    const N: u32 = 4;
    let scale = 128.0 / size as f32;
    let line = (4.0f32).max(scale * 1.2);
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for py in 0..size {
        for px in 0..size {
            let (mut r, mut g, mut b, mut a) = (0u32, 0u32, 0u32, 0u32);
            for sy in 0..N {
                for sx in 0..N {
                    let x = (px as f32 + (sx as f32 + 0.5) / N as f32) * scale;
                    let y = (py as f32 + (sy as f32 + 0.5) / N as f32) * scale;
                    if let Some(Rgb(cr, cg, cb)) = paint(state, x, y, line) {
                        r += cr as u32;
                        g += cg as u32;
                        b += cb as u32;
                        a += 1;
                    }
                }
            }
            match (r.checked_div(a), g.checked_div(a), b.checked_div(a)) {
                (Some(r), Some(g), Some(b)) => out.extend([r as u8, g as u8, b as u8, (a * 255 / (N * N)) as u8]),
                _ => out.extend([0, 0, 0, 0]),
            }
        }
    }
    out
}

// ---------------------------------------------------------------- backends

/// The running symbol; dropping it removes the symbol.
pub struct Tray {
    #[cfg(all(target_os = "linux", feature = "backends"))]
    inner: crate::linux::tray::SniTray,
    #[cfg(all(windows, feature = "backends"))]
    inner: crate::windows::tray::NotifyIcon,
}

impl Tray {
    /// Shows the symbol with `view`; picks from the menu go to `on_command`.
    /// Linux: when no tray host runs yet, the symbol appears once one starts.
    pub fn spawn(view: TrayView, on_command: OnCommand) -> Result<Self> {
        #[cfg(all(target_os = "linux", feature = "backends"))]
        return Ok(Self { inner: crate::linux::tray::SniTray::spawn(view, on_command, None)? });
        #[cfg(all(windows, feature = "backends"))]
        return Ok(Self { inner: crate::windows::tray::NotifyIcon::spawn(view, on_command)? });
        #[cfg(not(any(all(target_os = "linux", feature = "backends"), all(windows, feature = "backends"))))]
        {
            let _ = (view, on_command);
            anyhow::bail!("no tray symbol on this system yet")
        }
    }

    /// Shows a new state; returns at once.
    pub fn set(&self, view: TrayView) {
        #[cfg(any(all(target_os = "linux", feature = "backends"), all(windows, feature = "backends")))]
        self.inner.set(view);
        #[cfg(not(any(all(target_os = "linux", feature = "backends"), all(windows, feature = "backends"))))]
        let _ = view;
    }
}

/// Starts the app (nurvoice-ui) next to the running daemon, else the one on
/// the PATH; with `recording` it opens that one. `token`: what a clicked
/// notification brought along so the new window gets the focus. Linux, inside the systemd unit: in a scope of its own, so a
/// restart of the service does not end the app with it.
pub fn launch_app(recording: Option<i64>, token: Option<&str>) -> Result<()> {
    let name = format!("nurvoice-ui{}", std::env::consts::EXE_SUFFIX);
    let next_to = std::env::current_exe().ok().map(|e| e.with_file_name(&name)).filter(|p| p.exists());
    let id = recording.map(|id| id.to_string());
    let args: Vec<&std::ffi::OsStr> = id.iter().flat_map(|id| ["--recording".as_ref(), id.as_ref()]).collect();
    // Wayland and X11 name the same thing differently
    let env: Vec<_> = token.iter().flat_map(|t| [("XDG_ACTIVATION_TOKEN", *t), ("DESKTOP_STARTUP_ID", *t)]).collect();
    launch(next_to.unwrap_or_else(|| name.into()).as_os_str(), &args, &env)
}

/// Opens `dir` in the file manager.
pub fn open_folder(dir: &std::path::Path) -> Result<()> {
    #[cfg(windows)]
    return launch("explorer.exe".as_ref(), &[dir.as_os_str()], &[]);
    #[cfg(target_os = "macos")]
    return launch("open".as_ref(), &[dir.as_os_str()], &[]);
    #[cfg(not(any(windows, target_os = "macos")))]
    return launch("xdg-open".as_ref(), &[dir.as_os_str()], &[]);
}

/// Starts `program` detached from the daemon; never waits for it.
fn launch(program: &std::ffi::OsStr, args: &[&std::ffi::OsStr], env: &[(&str, &str)]) -> Result<()> {
    use std::process::{Command, Stdio};
    let mut cmd;
    #[cfg(target_os = "linux")]
    {
        // INVOCATION_ID: started by systemd, so a child would share the
        // service's cgroup and end with every restart of it
        let scoped = std::env::var_os("INVOCATION_ID").is_some() && which("systemd-run");
        if scoped {
            cmd = Command::new("systemd-run");
            cmd.args(["--user", "--scope", "--quiet", "--collect", "--"]).arg(program);
        } else {
            cmd = Command::new(program);
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        cmd = Command::new(program);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    // the daemon blocks SIGTERM and SIGINT for its signal thread; a child
    // would inherit that and could not be ended
    #[cfg(all(target_os = "linux", feature = "backends"))]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: sigprocmask is async-signal-safe
        unsafe {
            cmd.pre_exec(|| nix::sys::signal::SigSet::empty().thread_set_mask().map_err(Into::into));
        }
    }
    cmd.args(args).envs(env.iter().copied()).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| anyhow::anyhow!("{}: {e}", std::path::Path::new(program).display()))?;
    // reaps it when it ends; the thread sleeps in wait() until then
    std::thread::Builder::new().name("launched".into()).spawn(move || {
        let _ = child.wait();
    })?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn which(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(program).is_file()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_base::ipc::VaultStatus;

    fn status(f: impl FnOnce(&mut StatusInfo)) -> StatusInfo {
        let mut s = StatusInfo { hotkeys: HotkeyState::Keyboards { count: 1 }, ..Default::default() };
        f(&mut s);
        s
    }

    #[test]
    fn the_state_of_a_status() {
        let state = |f: fn(&mut StatusInfo)| TrayView::of(&status(f)).state;
        assert_eq!(state(|_| {}), TrayState::Ready);
        assert_eq!(state(|s| s.hotkeys = HotkeyState::Hook), TrayState::Ready);
        assert_eq!(state(|s| s.hotkeys = HotkeyState::Unknown), TrayState::Loading);
        assert_eq!(state(|s| s.asr_loading = true), TrayState::Loading);
        assert_eq!(state(|s| s.short_recording = true), TrayState::Recording);
        assert_eq!(state(|s| s.long_recording = true), TrayState::Recording);
        assert_eq!(state(|s| s.meeting_recording = true), TrayState::Recording);
        assert_eq!(state(|s| s.paused = true), TrayState::Paused);
        assert_eq!(state(|s| s.hotkeys = HotkeyState::Keyboards { count: 0 }), TrayState::Error);
        assert_eq!(state(|s| s.hotkeys = HotkeyState::NoAccess { device: "/dev/input".into() }), TrayState::Error);
        assert_eq!(state(|s| s.asr_error = Some("no model".into())), TrayState::Error);
        // a recording shows over an error, an error over a pause
        assert_eq!(state(|s| { s.asr_error = Some("x".into()); s.meeting_recording = true }), TrayState::Recording);
        assert_eq!(state(|s| { s.asr_error = Some("x".into()); s.paused = true }), TrayState::Error);
        assert_eq!(state(|s| { s.paused = true; s.asr_loading = true }), TrayState::Paused);
    }

    #[test]
    fn the_tooltip_names_the_state() {
        assert_eq!(TrayView::of(&status(|_| {})).tooltip(), "NurVoice: ready");
        assert_eq!(TrayView::of(&status(|s| s.short_recording = true)).tooltip(), "NurVoice: recording");
        assert_eq!(TrayView::of(&status(|s| s.paused = true)).tooltip(), "NurVoice: paused");
        assert_eq!(TrayView::of(&status(|s| s.asr_loading = true)).tooltip(), "NurVoice: loading the speech model …");
        assert_eq!(TrayView::of(&status(|s| s.queued_job_running = Some(3))).tooltip(), "NurVoice: ready, transcribing …");
        assert_eq!(
            TrayView::of(&status(|s| s.hotkeys = HotkeyState::Keyboards { count: 0 })).tooltip(),
            "NurVoice: error: no keyboard found"
        );
    }

    #[test]
    fn the_menu_follows_the_view() {
        let v = TrayView::of(&status(|_| {}));
        let m = menu(&v);
        let ids: Vec<i32> = m.iter().map(|i| i.id).collect();
        assert_eq!(ids, [MENU_STATUS, MENU_OPEN, MENU_PAUSE, MENU_SEPARATOR, MENU_QUIT]);
        assert!(!m[0].enabled && m[0].command.is_none());
        assert_eq!(m[0].label, "NurVoice: ready");
        assert_eq!(command_of(&v, MENU_OPEN), Some(TrayCommand::OpenApp));
        assert_eq!(command_of(&v, MENU_PAUSE), Some(TrayCommand::SetPaused(true)));
        assert_eq!(command_of(&v, MENU_QUIT), Some(TrayCommand::Quit));
        assert_eq!(command_of(&v, MENU_STATUS), None);
        assert_eq!(command_of(&v, 99), None);

        let v = TrayView::of(&status(|s| {
            s.paused = true;
            s.vault = Some(VaultStatus { on: true, dir: "/home/alex/Notizen".into(), audio: true });
        }));
        let m = menu(&v);
        assert_eq!(m.iter().find(|i| i.id == MENU_PAUSE).unwrap().label, "resume dictation");
        assert_eq!(command_of(&v, MENU_PAUSE), Some(TrayCommand::SetPaused(false)));
        assert_eq!(command_of(&v, MENU_NOTES), Some(TrayCommand::OpenNotes("/home/alex/Notizen".into())));
        // a folder that is off is not offered
        let v = TrayView::of(&status(|s| s.vault = Some(VaultStatus { on: false, dir: "/x".into(), audio: true })));
        assert_eq!(command_of(&v, MENU_NOTES), None);
    }

    #[test]
    fn every_state_has_its_own_symbol() {
        let states = [TrayState::Loading, TrayState::Ready, TrayState::Recording, TrayState::Paused, TrayState::Error];
        for size in [16, 22, 32, 64] {
            let icons: Vec<Vec<u8>> = states.iter().map(|s| icon_rgba(*s, size)).collect();
            for (i, a) in icons.iter().enumerate() {
                assert_eq!(a.len(), (size * size * 4) as usize);
                // corners transparent (rounded), the middle opaque
                assert_eq!(a[3], 0, "corner of {:?} at {size}", states[i]);
                let mid = ((size / 2 * size + size / 2) * 4 + 3) as usize;
                assert_eq!(a[mid], 255);
                for (j, b) in icons.iter().enumerate().skip(i + 1) {
                    let differ = a.chunks(4).zip(b.chunks(4)).filter(|(p, q)| p != q).count();
                    assert!(differ * 100 >= (size * size) as usize, "{:?} and {:?} look alike at {size} px ({differ} pixels differ)", states[i], states[j]);
                }
            }
        }
    }
}
