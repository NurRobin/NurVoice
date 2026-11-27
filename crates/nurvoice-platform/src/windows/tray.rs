//! The tray symbol in the notification area: `Shell_NotifyIconW` on a hidden
//! top-level window with a thread of its own ("tray").
//!
//! The thread blocks in `GetMessageW` and costs no wakeups while idle. A new
//! view arrives as a posted message. Explorer restarting (or starting after
//! the daemon at login) broadcasts "TaskbarCreated" to top-level windows,
//! never to message-only ones; the symbol is then added again. Double click
//! and Enter open the app, the right button shows the menu, whose picks come
//! back as `WM_COMMAND` with the ids of `crate::tray::menu`.

use std::cell::RefCell;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use anyhow::{Result, anyhow};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS, DeleteObject, HGDIOBJ,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem, GetSystemMetricsForDpi, SetThreadDpiAwarenessContext,
};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_SELECT,
    NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, HICON, ICONINFO, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, MSG, MSGFLT_ALLOW, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
    SM_CXSMICON, SetForegroundWindow, SetMenuDefaultItem, TPM_BOTTOMALIGN, TPM_RIGHTBUTTON, TrackPopupMenu,
    TranslateMessage, WM_APP, WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK, WM_NULL, WNDCLASSW,
    WS_OVERLAPPED,
};

use crate::tray::{MENU_OPEN, OnCommand, TrayCommand, TrayState, TrayView, command_of, icon_rgba, menu};

/// The shell's notifications about the symbol.
const WM_TRAY: u32 = WM_APP + 1;
/// A new view waits in `Shared::pending`.
const WM_VIEW: u32 = WM_APP + 2;
/// Enter or space on the focused symbol.
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const ICON_ID: u32 = 1;

/// What the tray thread did last, for the tests.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Applied {
    pub tip: String,
    pub state: Option<TrayState>,
    /// Successful NIM_ADD calls; one more after each "TaskbarCreated".
    pub adds: u32,
    /// "TaskbarCreated" messages handled.
    pub taskbar_created: u32,
    pub shown: bool,
}

#[derive(Default)]
struct Shared {
    pending: Option<TrayView>,
    applied: Applied,
}

struct Win {
    hwnd: HWND,
    view: TrayView,
    icon: HICON,
    on_command: OnCommand,
    taskbar_created: u32,
    shared: Arc<Mutex<Shared>>,
}

thread_local! {
    static WIN: RefCell<Option<Win>> = const { RefCell::new(None) };
}

/// The running symbol; dropping it removes it from the notification area.
pub struct NotifyIcon {
    hwnd: usize,
    shared: Arc<Mutex<Shared>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl NotifyIcon {
    pub fn spawn(view: TrayView, on_command: OnCommand) -> Result<Self> {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (ready_tx, ready_rx) = mpsc::channel::<Result<usize, String>>();
        let sh = shared.clone();
        let thread = thread::Builder::new().name("tray".into()).spawn(move || run(view, on_command, sh, ready_tx))?;
        let hwnd = ready_rx.recv().map_err(|_| anyhow!("tray thread died"))?.map_err(|e| anyhow!("tray window: {e}"))?;
        Ok(Self { hwnd, shared, thread: Some(thread) })
    }

    pub fn set(&self, view: TrayView) {
        self.shared.lock().unwrap().pending = Some(view);
        unsafe { PostMessageW(self.hwnd as HWND, WM_VIEW, 0, 0) };
    }

    /// What the thread last applied.
    pub fn applied(&self) -> Applied {
        self.shared.lock().unwrap().applied.clone()
    }

    /// The hidden window that gets the symbol's messages.
    pub fn hwnd(&self) -> usize {
        self.hwnd
    }
}

impl Drop for NotifyIcon {
    fn drop(&mut self) {
        unsafe { PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Copies `s` into a fixed UTF-16 field, cut to fit, always terminated.
fn fill(field: &mut [u16], s: &str) {
    let mut n = 0;
    let room = field.len() - 1;
    for (dst, src) in field.iter_mut().zip(s.encode_utf16().take(room)) {
        *dst = src;
        n += 1;
    }
    field[n] = 0;
}

/// The small icon size at the system DPI (the thread is DPI aware, so the
/// shell gets real pixels instead of scaling up 16 px).
fn icon_size() -> u32 {
    let px = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForSystem()) };
    if px > 0 { px as u32 } else { 16 }
}

/// An icon from `icon_rgba`: a top-down 32-bit DIB with straight alpha and
/// an all-zero mask, so the alpha channel decides.
fn make_icon(state: TrayState) -> HICON {
    let size = icon_size();
    let rgba = icon_rgba(state, size);
    unsafe {
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size as i32,
            biHeight: -(size as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let color = CreateDIBSection(std::ptr::null_mut(), &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if color.is_null() || bits.is_null() {
            return std::ptr::null_mut();
        }
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, rgba.len());
        for (d, s) in dst.chunks_exact_mut(4).zip(rgba.chunks_exact(4)) {
            d.copy_from_slice(&[s[2], s[1], s[0], s[3]]);
        }
        let mask_bits = vec![0u8; (size.div_ceil(16) * 2 * size) as usize];
        let mask = CreateBitmap(size as i32, size as i32, 1, 1, mask_bits.as_ptr().cast());
        let ii = ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&ii);
        DeleteObject(color as HGDIOBJ);
        DeleteObject(mask as HGDIOBJ);
        icon
    }
}

impl Win {
    fn data(&self) -> NOTIFYICONDATAW {
        let mut d = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: WM_TRAY,
            hIcon: self.icon,
            ..Default::default()
        };
        fill(&mut d.szTip, &self.view.tooltip());
        d
    }

    /// Puts the symbol in the notification area. Fails while there is no
    /// taskbar yet; "TaskbarCreated" brings it later.
    fn add(&self) {
        let mut d = self.data();
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &d) } != 0;
        if ok {
            d.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            unsafe { Shell_NotifyIconW(NIM_SETVERSION, &d) };
        } else {
            log::info!("tray symbol not added (no taskbar yet?); it comes with the taskbar");
        }
        let mut sh = self.shared.lock().unwrap();
        if ok && !sh.applied.shown {
            log::info!("tray symbol shown");
        }
        sh.applied.adds += ok as u32;
        sh.applied.shown = ok;
        self.note(&mut sh);
    }

    /// After "TaskbarCreated": a new Explorer has no symbol, but the message
    /// also comes with a DPI change while the old one is still there. So the
    /// old one goes first, and the icon is drawn again at the new size.
    fn readd(&mut self) {
        let d = self.data();
        unsafe { Shell_NotifyIconW(NIM_DELETE, &d) };
        let old = std::mem::replace(&mut self.icon, make_icon(self.view.state));
        if !old.is_null() {
            unsafe { DestroyIcon(old) };
        }
        self.add();
    }

    fn note(&self, sh: &mut Shared) {
        sh.applied.tip = self.view.tooltip();
        sh.applied.state = Some(self.view.state);
    }

    fn show(&mut self, view: TrayView) {
        if view.state != self.view.state {
            let old = std::mem::replace(&mut self.icon, make_icon(view.state));
            if !old.is_null() {
                unsafe { DestroyIcon(old) };
            }
        }
        self.view = view;
        let d = self.data();
        let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &d) } != 0;
        let shown = self.shared.lock().unwrap().applied.shown;
        if !ok && !shown {
            // not there yet: try again, the taskbar may have come meanwhile
            self.add();
            return;
        }
        let mut sh = self.shared.lock().unwrap();
        self.note(&mut sh);
    }

    fn remove(&mut self) {
        let d = self.data();
        unsafe { Shell_NotifyIconW(NIM_DELETE, &d) };
        if !self.icon.is_null() {
            unsafe { DestroyIcon(self.icon) };
            self.icon = std::ptr::null_mut();
        }
        self.shared.lock().unwrap().applied.shown = false;
        log::info!("tray symbol removed");
    }
}

/// The menu at the cursor. Picks arrive as `WM_COMMAND`; the window must be
/// in the foreground first or the menu does not close on a click elsewhere.
fn context_menu(hwnd: HWND, view: &TrayView) {
    unsafe {
        let m = CreatePopupMenu();
        if m.is_null() {
            return;
        }
        for item in menu(view) {
            if item.separator {
                AppendMenuW(m, MF_SEPARATOR, 0, std::ptr::null());
            } else {
                let flags = if item.enabled { MF_STRING } else { MF_STRING | MF_GRAYED };
                let label = wide(&item.label.replace('&', "&&"));
                AppendMenuW(m, flags, item.id as usize, label.as_ptr());
            }
        }
        SetMenuDefaultItem(m, MENU_OPEN as u32, 0);
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        TrackPopupMenu(m, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, std::ptr::null());
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(m);
    }
}

/// Runs `f` on this thread's window state, if any. A message that arrives
/// while a call in here waits on another thread (a shell call that sends back)
/// finds it busy and is skipped instead of panicking in the window procedure.
fn with_win<R>(f: impl FnOnce(&mut Win) -> R) -> Option<R> {
    WIN.with(|w| w.try_borrow_mut().ok()?.as_mut().map(f))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let taskbar_created = with_win(|w| w.taskbar_created).unwrap_or(0);
    match msg {
        WM_TRAY => {
            // NOTIFYICON_VERSION_4: the event in the low word of lParam
            match (lparam as u32) & 0xffff {
                WM_LBUTTONDBLCLK | NIN_KEYSELECT => {
                    if let Some(f) = with_win(|w| w.on_command.clone()) {
                        f(TrayCommand::OpenApp);
                    }
                }
                WM_CONTEXTMENU => {
                    // the menu runs a modal loop that calls back in here: no borrow across it
                    if let Some(view) = with_win(|w| w.view.clone()) {
                        context_menu(hwnd, &view);
                    }
                }
                _ => {}
            }
            0
        }
        WM_COMMAND => {
            let id = (wparam & 0xffff) as i32;
            if let Some((f, Some(cmd))) = with_win(|w| (w.on_command.clone(), command_of(&w.view, id))) {
                f(cmd);
            }
            0
        }
        WM_VIEW => {
            with_win(|w| {
                let pending = w.shared.lock().unwrap().pending.take();
                if let Some(v) = pending {
                    w.show(v);
                }
            });
            0
        }
        WM_CLOSE => {
            with_win(Win::remove);
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            0
        }
        m if m != 0 && m == taskbar_created => {
            log::info!("taskbar (re)created: adding the tray symbol again");
            with_win(|w| {
                w.shared.lock().unwrap().applied.taskbar_created += 1;
                w.readd();
            });
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn run(view: TrayView, on_command: OnCommand, shared: Arc<Mutex<Shared>>, ready: mpsc::Sender<Result<usize, String>>) {
    // SAFETY: affects only windows this thread creates; fails harmlessly before Windows 10 1703
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let class = wide("NurVoiceTray");
    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: instance, lpszClassName: class.as_ptr(), ..Default::default() };
    if unsafe { RegisterClassW(&wc) } == 0 {
        let _ = ready.send(Err(format!("RegisterClassW: {}", std::io::Error::last_os_error())));
        return;
    }
    // top-level and never shown: "TaskbarCreated" is broadcast to top-level windows only
    let title = wide("NurVoice tray");
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        let _ = ready.send(Err(format!("CreateWindowExW: {}", std::io::Error::last_os_error())));
        return;
    }
    let taskbar_created = unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) };
    // an elevated daemon would not hear Explorer otherwise
    unsafe { ChangeWindowMessageFilterEx(hwnd, taskbar_created, MSGFLT_ALLOW, std::ptr::null_mut()) };
    let icon = make_icon(view.state);
    WIN.with(|w| *w.borrow_mut() = Some(Win { hwnd, view, icon, on_command, taskbar_created, shared }));
    with_win(|w| w.add());
    let _ = ready.send(Ok(hwnd as usize));
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    WIN.with(|w| w.borrow_mut().take());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tray::{MENU_PAUSE, MENU_QUIT};
    use nurvoice_base::ipc::{HotkeyState, StatusInfo};
    use std::time::{Duration, Instant};

    fn view(f: impl FnOnce(&mut StatusInfo)) -> TrayView {
        let mut s = StatusInfo { hotkeys: HotkeyState::Hook, ..Default::default() };
        f(&mut s);
        TrayView::of(&s)
    }

    fn wait(what: &str, mut f: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(5);
        while !f() {
            assert!(Instant::now() < until, "timed out: {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn the_tip_is_cut_to_fit() {
        let mut f = [1u16; 8];
        fill(&mut f, "NurVoice: ready");
        assert_eq!(String::from_utf16_lossy(&f[..7]), "NurVoic");
        assert_eq!(f[7], 0);
        fill(&mut f, "ab");
        assert_eq!(&f[..3], &[b'a' as u16, b'b' as u16, 0]);
    }

    #[test]
    fn the_symbol_follows_the_status_and_answers_clicks() {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let tray = NotifyIcon::spawn(
            view(|_| {}),
            Arc::new(move |c| {
                let _ = tx.lock().unwrap().send(c);
            }),
        )
        .unwrap();
        let a = tray.applied();
        assert_eq!(a.tip, "NurVoice: ready");
        assert_eq!(a.state, Some(TrayState::Ready));
        eprintln!("symbol shown by the shell: {}", a.shown);

        for (v, tip, state) in [
            (view(|s| s.short_recording = true), "NurVoice: recording", TrayState::Recording),
            (view(|s| s.asr_loading = true), "NurVoice: loading the speech model …", TrayState::Loading),
            (view(|s| s.asr_error = Some("x".into())), "NurVoice: error: the speech model does not load", TrayState::Error),
            (view(|s| s.paused = true), "NurVoice: paused", TrayState::Paused),
        ] {
            tray.set(v);
            wait(tip, || tray.applied().tip == tip);
            assert_eq!(tray.applied().state, Some(state));
        }

        let hwnd = tray.hwnd() as HWND;
        let post = |msg, w, l| assert!(unsafe { PostMessageW(hwnd, msg, w, l) } != 0);
        // double click and Enter open the app; a single click does nothing
        post(WM_TRAY, 0, (WM_LBUTTONDBLCLK | (ICON_ID << 16)) as LPARAM);
        post(WM_TRAY, 0, NIN_SELECT as LPARAM);
        post(WM_TRAY, 0, NIN_KEYSELECT as LPARAM);
        // menu picks (paused, so the pause item resumes)
        post(WM_COMMAND, MENU_PAUSE as WPARAM, 0);
        post(WM_COMMAND, MENU_QUIT as WPARAM, 0);
        post(WM_COMMAND, 999, 0);
        let mut got = Vec::new();
        while got.len() < 4 {
            got.push(rx.recv_timeout(Duration::from_secs(5)).expect("command"));
        }
        assert_eq!(got, [TrayCommand::OpenApp, TrayCommand::OpenApp, TrayCommand::SetPaused(false), TrayCommand::Quit]);
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err(), "nothing for an unknown id");

        // Explorer restarts: the symbol is added again
        let created = unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) };
        let before = tray.applied();
        post(created, 0, 0);
        wait("TaskbarCreated handled", || tray.applied().taskbar_created == 1);
        if before.shown {
            assert_eq!(tray.applied().adds, before.adds + 1, "added again");
        }
        drop(tray);
    }

    #[test]
    fn icons_are_made_for_every_state() {
        for s in [TrayState::Loading, TrayState::Ready, TrayState::Recording, TrayState::Paused, TrayState::Error] {
            let icon = make_icon(s);
            assert!(!icon.is_null(), "{s:?}");
            unsafe { DestroyIcon(icon) };
        }
    }
}
