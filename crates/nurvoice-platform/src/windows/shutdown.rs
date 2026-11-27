//! The Windows counterpart of SIGTERM handling: a hidden top-level window on
//! its own thread that hears the end of the session (`WM_ENDSESSION`) and
//! `WM_CLOSE`, and then runs the shutdown callback so the control loop saves
//! a recording in progress. The reaction per message is `crate::session_end`.
//!
//! `GetMessageW` blocks, so the thread costs no wakeups while idle.

use std::sync::{Mutex, mpsc};
use std::thread;

use anyhow::{Result, anyhow};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, RegisterClassW, TranslateMessage, WNDCLASSW,
    WS_OVERLAPPED,
};

use crate::session_end::{Action, SAVE_TIMEOUT, on_message};

type Callback = Box<dyn FnOnce() + Send>;

/// The callback; taken by the first message that ends the daemon.
static ON_END: Mutex<Option<Callback>> = Mutex::new(None);

fn fire() {
    let f = ON_END.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(f) = f {
        log::info!("session ends, shutting down");
        f();
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match on_message(msg, wparam) {
        Action::Pass => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        Action::Agree => 1,
        Action::SaveAndWait => {
            // shown on the "these apps prevent shutdown" screen while saving
            let reason = wide(nurvoice_base::i18n::tr("NurVoice is saving the running recording"));
            unsafe { ShutdownBlockReasonCreate(hwnd, reason.as_ptr()) };
            fire();
            // the process exits as soon as the control loop is done; Windows
            // ends it after this returns anyway
            thread::sleep(SAVE_TIMEOUT);
            unsafe { ShutdownBlockReasonDestroy(hwnd) };
            0
        }
        Action::Cancelled => 0,
        Action::Shutdown => {
            fire();
            0
        }
    }
}

/// Nothing to block on Windows; kept for the same call order as on Linux.
pub struct ShutdownSignals;

pub fn block_shutdown_signals() -> Result<ShutdownSignals> {
    Ok(ShutdownSignals)
}

impl ShutdownSignals {
    /// Calls `f` once when the session ends or the window gets `WM_CLOSE`.
    pub fn on_signal(self, f: impl FnOnce() + Send + 'static) -> Result<()> {
        *ON_END.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        thread::Builder::new().name("session".into()).spawn(move || {
            let class = wide("NurVoiceSession");
            let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
            let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: instance, lpszClassName: class.as_ptr(), ..Default::default() };
            if unsafe { RegisterClassW(&wc) } == 0 {
                let _ = ready_tx.send(Err(format!("RegisterClassW: {}", std::io::Error::last_os_error())));
                return;
            }
            // a top-level window, never shown: message-only windows do not
            // receive the session messages
            let title = wide("NurVoice");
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
                let _ = ready_tx.send(Err(format!("CreateWindowExW: {}", std::io::Error::last_os_error())));
                return;
            }
            let _ = ready_tx.send(Ok(()));
            let mut msg = MSG::default();
            while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        })?;
        ready_rx.recv().map_err(|_| anyhow!("session thread died"))?.map_err(|e| anyhow!("session window: {e}"))
    }
}
