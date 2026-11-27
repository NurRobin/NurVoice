//! Global hotkeys through a low-level keyboard hook (`WH_KEYBOARD_LL`).
//!
//! A thread named "hotkeys" installs the hook and runs a `GetMessage` loop;
//! Windows calls the hook procedure on that thread. `GetMessage` blocks, so an
//! idle keyboard costs no wakeups. The same thread owns a hidden window that
//! receives session changes (lock, unlock, switch user, remote connect) and
//! resume from sleep: then every key state is dropped and the hook installed
//! again.
//!
//! Time limit: Windows waits for the hook procedure at most
//! `LowLevelHooksTimeout` milliseconds (HKCU\Control Panel\Desktop; since
//! Windows 10 1709 never more than 1000 ms). A hook that misses it is removed
//! without notice from Windows 7 on, and the chord is dead until the next
//! reinstall. So the hook procedure only runs `HookLogic` (a table lookup, the
//! chord state machine, at most eight `GetAsyncKeyState` calls), sends on an
//! unbounded channel and posts a thread message for the masking key. It never
//! blocks, allocates only for the rare hotkey event and does no I/O; the
//! masking key is injected from the message loop after the hook returned.
//!
//! Limits that stay: while an elevated window has the focus, and on the lock
//! screen and in UAC prompts, a normal process gets no keys at all.

use std::cell::RefCell;
use std::sync::mpsc::{Sender, sync_channel};
use std::thread;

use anyhow::{Context, Result, anyhow, bail};
use nurvoice_base::chord::{Bindings, HotkeyEvent};
use nurvoice_base::keys::Key;
use nurvoice_base::ipc::HotkeyState;
use nurvoice_base::ports::{HotkeySource, HotkeyWatch, KeyboardInfo};
use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HC_ACTION,
    HHOOK, KBDLLHOOKSTRUCT, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, PostThreadMessageW,
    RegisterClassW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_APP, WM_POWERBROADCAST, WM_QUIT,
    WM_WTSSESSION_CHANGE, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP, WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT,
    WTS_REMOTE_CONNECT, WTS_REMOTE_DISCONNECT, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};

use super::hook_logic::{HookLogic, MASK_SEQUENCE, OWN_INPUT, RawKey, Verdict};
use super::keymap::modifier_vk;

/// Thread message: inject the masking key.
const WM_NV_MASK: u32 = WM_APP + 1;

/// UTF-16 with a trailing NUL, for the W functions.
pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The hotkey source of `native`. `start` spawns the hook thread; dropping it
/// ends the thread and removes the hook (the process ending does the same).
pub struct Hook {
    bindings: Bindings,
    thread: Option<u32>,
    watch: HotkeyWatch,
}

impl Hook {
    pub fn new(bindings: Bindings) -> Self {
        Self { bindings, thread: None, watch: HotkeyWatch::default() }
    }
}

impl HotkeySource for Hook {
    fn start(&mut self, tx: Sender<HotkeyEvent>) -> Result<()> {
        if self.thread.is_some() {
            bail!("the keyboard hook is already running");
        }
        let (ready_tx, ready_rx) = sync_channel(1);
        let bindings = self.bindings;
        thread::Builder::new().name("hotkeys".into()).spawn(move || run(bindings, tx, ready_tx))?;
        let id = ready_rx.recv().context("hotkey thread ended during start")??;
        self.thread = Some(id);
        self.watch.set(HotkeyState::Hook);
        Ok(())
    }

    /// The hook sees every keyboard; there is nothing to choose.
    fn list_keyboards(&self) -> Result<Vec<KeyboardInfo>> {
        Ok(Vec::new())
    }

    fn watch(&self) -> HotkeyWatch {
        self.watch.clone()
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        if let Some(id) = self.thread {
            // SAFETY: plain message post to a thread id; fails harmlessly if the thread is gone
            unsafe { PostThreadMessageW(id, WM_QUIT, 0, 0) };
        }
    }
}

/// Everything the hook procedure and the window procedure share. Both run on
/// the hook thread, never at the same time.
struct HookState {
    logic: HookLogic,
    tx: Sender<HotkeyEvent>,
    hook: HHOOK,
    thread: u32,
    events: Vec<HotkeyEvent>,
}

thread_local! {
    static STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

fn run(bindings: Bindings, tx: Sender<HotkeyEvent>, ready: std::sync::mpsc::SyncSender<Result<u32>>) {
    // SAFETY: called on this thread only
    let thread = unsafe { GetCurrentThreadId() };
    let hook = match install() {
        Ok(h) => h,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    STATE.with(|s| {
        *s.borrow_mut() =
            Some(HookState { logic: HookLogic::new(bindings), tx, hook, thread, events: Vec::with_capacity(4) })
    });
    let window = match session_window() {
        Ok(w) => Some(w),
        Err(e) => {
            log::warn!("no session notifications, the hook is not renewed after unlock: {e:#}");
            None
        }
    };
    let _ = ready.send(Ok(thread));
    log::info!("keyboard hook installed");

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: msg is a valid MSG; null HWND takes thread messages too
        let r = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if r == 0 || r == -1 {
            break;
        }
        if msg.hwnd.is_null() && msg.message == WM_NV_MASK {
            send_mask();
            continue;
        }
        // SAFETY: msg came from GetMessageW
        unsafe { DispatchMessageW(&msg) };
    }

    if let Some(w) = window {
        // SAFETY: w is the window created above on this thread
        unsafe {
            WTSUnRegisterSessionNotification(w);
            DestroyWindow(w);
        }
    }
    STATE.with(|s| {
        if let Some(st) = s.borrow_mut().take() {
            // SAFETY: the hook handle from SetWindowsHookExW
            unsafe { UnhookWindowsHookEx(st.hook) };
        }
    });
    log::info!("keyboard hook removed");
}

fn install() -> Result<HHOOK> {
    // SAFETY: hook_proc has the HOOKPROC signature; a global LL hook needs the module handle
    let hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), GetModuleHandleW(std::ptr::null()), 0) };
    if hook.is_null() {
        bail!("SetWindowsHookExW(WH_KEYBOARD_LL) failed: error {}", unsafe { GetLastError() });
    }
    Ok(hook)
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to a KBDLLHOOKSTRUCT
        let k = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        let raw = RawKey { vk: k.vkCode, scan: k.scanCode, flags: k.flags, time: k.time, extra: k.dwExtraInfo };
        let verdict = STATE.with(|s| {
            let Ok(mut s) = s.try_borrow_mut() else { return Verdict::Pass };
            let Some(st) = s.as_mut() else { return Verdict::Pass };
            let verdict = st.logic.on_key(raw, is_down, &mut st.events);
            for ev in st.events.drain(..) {
                let _ = st.tx.send(ev);
            }
            if verdict == Verdict::SwallowAndMask {
                // SAFETY: posting to our own thread; handled after this procedure returned
                unsafe { PostThreadMessageW(st.thread, WM_NV_MASK, 0, 0) };
            }
            verdict
        });
        if verdict != Verdict::Pass {
            return 1;
        }
    }
    // SAFETY: forwarding the unchanged arguments
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

/// Whether the system has `key` down. Inside the hook this is the state
/// before the current event.
fn is_down(key: Key) -> bool {
    match modifier_vk(key) {
        // SAFETY: plain query
        Some(vk) => (unsafe { GetAsyncKeyState(vk as i32) }) < 0,
        None => false,
    }
}

/// The masking key, down and up, marked as ours so the hook lets it through.
fn send_mask() {
    let inputs = MASK_SEQUENCE.map(|(vk, up)| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if up { KEYEVENTF_KEYUP } else { 0 },
                time: 0,
                dwExtraInfo: OWN_INPUT,
            },
        },
    });
    // SAFETY: inputs is a valid array of INPUT
    let n = unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32) };
    if n as usize != inputs.len() {
        log::debug!("masking key: SendInput sent {n} of {} (error {})", inputs.len(), unsafe { GetLastError() });
    }
}

/// Drops all key state, ends a held schnipsel, and with `renew` installs the
/// hook again (Windows may have removed it while the session was away).
fn reset(renew: bool) {
    STATE.with(|s| {
        let Ok(mut s) = s.try_borrow_mut() else { return };
        let Some(st) = s.as_mut() else { return };
        if let Some(ev) = st.logic.reset() {
            let _ = st.tx.send(ev);
        }
        if renew {
            // SAFETY: the old handle; failing because Windows already removed it is fine
            unsafe { UnhookWindowsHookEx(st.hook) };
            match install() {
                Ok(h) => {
                    st.hook = h;
                    log::info!("keyboard hook renewed");
                }
                Err(e) => log::error!("keyboard hook lost: {e:#}"),
            }
        }
    });
}

unsafe extern "system" fn session_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_WTSSESSION_CHANGE => {
            match wparam as u32 {
                WTS_SESSION_LOCK | WTS_CONSOLE_DISCONNECT | WTS_REMOTE_DISCONNECT => reset(false),
                WTS_SESSION_UNLOCK | WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT => reset(true),
                _ => {}
            }
            0
        }
        WM_POWERBROADCAST => {
            match wparam as u32 {
                PBT_APMSUSPEND => reset(false),
                PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => reset(true),
                _ => {}
            }
            1
        }
        // SAFETY: default handling with the unchanged arguments
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// A hidden top-level window: power broadcasts only reach top-level windows,
/// and session notifications need a window.
fn session_window() -> Result<HWND> {
    let class = wide("NurVoiceHotkeys");
    // SAFETY: all pointers are valid for the duration of the calls
    unsafe {
        let module = GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(session_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: module,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
        };
        // a second Hook in the same process finds the class already registered
        RegisterClassW(&wc);
        let title = wide("NurVoice hotkeys");
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            module,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return Err(anyhow!("CreateWindowExW failed: error {}", GetLastError()));
        }
        if WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) == 0 {
            log::warn!("WTSRegisterSessionNotification failed: error {}", GetLastError());
        }
        Ok(hwnd)
    }
}
