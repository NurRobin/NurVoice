//! Recording indicator: a layered popup window at the bottom of the screen.
//!
//! `WS_EX_LAYERED | WS_EX_TRANSPARENT` with per-pixel alpha lets clicks pass
//! through, `WS_EX_NOACTIVATE` keeps the focus where it is, `WS_EX_TOOLWINDOW`
//! keeps it off the taskbar and Alt+Tab, `WS_EX_TOPMOST` keeps it above normal
//! windows. `nurvoice_base::overlay::Anim` decides when the picture changed;
//! then `nurvoice_base::overlay::paint` draws premultiplied BGRA
//! into a top-down DIB, which `UpdateLayeredWindow` shows as it is.
//!
//! The window exists only while something is shown. While hidden the overlay
//! thread blocks on its channel without a window: no wakeups. On every show
//! the pill goes to the bottom centre of the work area of the monitor with the
//! foreground window, at that monitor's DPI (the thread is per-monitor DPI
//! aware v2, so sizes are physical pixels).

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::Instant;

use anyhow::{Result, anyhow};
use nurvoice_base::overlay::{Anim, Frame, State, paint};
use nurvoice_base::ipc::OverlayKind;
use nurvoice_base::ports::{OverlaySink, OverlayWatch};
use windows_sys::Win32::Foundation::{GetLastError, HWND, POINT, SIZE};
use windows_sys::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow, SelectObject,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI, SetThreadDpiAwarenessContext,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow, MSG, PM_REMOVE,
    PeekMessageW, RegisterClassW, SW_SHOWNOACTIVATE, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use super::hotkeys::wide;
use super::overlay_logic::{Placement, Rect, buffer_len, place};

/// Handle owned by the control loop. Sending never blocks.
pub struct Overlay {
    tx: Option<Sender<State>>,
    last: State,
}

impl Overlay {
    /// Starts the overlay thread; with `enabled` false nothing is ever shown.
    pub fn spawn(enabled: bool) -> Result<Self> {
        if !enabled {
            return Ok(Self { tx: None, last: State::Hidden });
        }
        let (tx, rx) = channel();
        thread::Builder::new().name("overlay".into()).spawn(move || run(rx))?;
        Ok(Self { tx: Some(tx), last: State::Hidden })
    }
}

impl OverlaySink for Overlay {
    fn set(&mut self, state: State) {
        if state.same(&self.last) {
            return;
        }
        self.last = state.clone();
        if let Some(tx) = &self.tx {
            let _ = tx.send(state);
        }
    }

    fn watch(&self) -> OverlayWatch {
        OverlayWatch::new(if self.tx.is_some() { OverlayKind::Window } else { OverlayKind::Off })
    }
}

fn run(rx: Receiver<State>) {
    // SAFETY: affects only windows this thread creates; fails harmlessly before Windows 10 1703
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let mut want = State::Hidden;
    loop {
        if matches!(want, State::Hidden) {
            match rx.recv() {
                Ok(s) => want = s,
                Err(_) => return,
            }
            continue;
        }
        match show(&rx, want) {
            Ok(Some(next)) => want = next,
            Ok(None) => return,
            Err(e) => {
                log::warn!("overlay: {e:#}");
                want = State::Hidden;
            }
        }
    }
}

/// Creates the window, animates it until the state goes back to Hidden and
/// destroys it. Returns the next state (Hidden), or None when the channel closed.
fn show(rx: &Receiver<State>, state: State) -> Result<Option<State>> {
    let at = placement();
    let mut win = Window::create(at)?;
    let mut anim = Anim::new(state, Instant::now());
    loop {
        let now = Instant::now();
        if anim.over(now) {
            return Ok(Some(State::Hidden));
        }
        if let Some(f) = anim.frame(now) {
            win.draw(&f)?;
        }
        win.pump();
        match rx.recv_timeout(anim.wait(now)) {
            Ok(next) => anim.set(next, Instant::now()),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
        }
    }
}

/// Bottom centre of the monitor with the foreground window.
fn placement() -> Placement {
    // SAFETY: plain queries with valid out pointers
    unsafe {
        let monitor = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        let work = if GetMonitorInfoW(monitor, &mut info) != 0 {
            let r = info.rcWork;
            Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
        } else {
            Rect { left: 0, top: 0, right: 1920, bottom: 1040 }
        };
        let (mut dx, mut dy) = (0u32, 0u32);
        let dpi = if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) == 0 { dx } else { 96 };
        place(work, dpi)
    }
}

/// The layered window and its DIB; dropping it destroys both.
struct Window {
    hwnd: HWND,
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    at: Placement,
    shown: bool,
}

impl Window {
    fn create(at: Placement) -> Result<Self> {
        let class = wide("NurVoiceOverlay");
        // SAFETY: all pointers are valid for the duration of the calls; every
        // created object is owned by the returned Window or freed on error
        unsafe {
            let module = GetModuleHandleW(std::ptr::null());
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(DefWindowProcW),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: module,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class.as_ptr(),
            };
            // registered once per process; later calls fail with "class exists"
            RegisterClassW(&wc);
            let title = wide("NurVoice");
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                class.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                at.x,
                at.y,
                at.w,
                at.h,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                module,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                return Err(anyhow!("CreateWindowExW failed: error {}", GetLastError()));
            }
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            if dc.is_null() {
                DestroyWindow(hwnd);
                return Err(anyhow!("CreateCompatibleDC failed"));
            }
            let mut bmi: BITMAPINFO = std::mem::zeroed();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: at.w,
                // negative: rows top-down, as paint writes them
                biHeight: -at.h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            if bitmap.is_null() || bits.is_null() {
                DeleteDC(dc);
                DestroyWindow(hwnd);
                return Err(anyhow!("CreateDIBSection {}x{} failed", at.w, at.h));
            }
            let old = SelectObject(dc, bitmap);
            Ok(Self { hwnd, dc, bitmap, old, bits: bits.cast(), at, shown: false })
        }
    }

    fn draw(&mut self, frame: &Frame) -> Result<()> {
        let len = buffer_len(&self.at);
        // SAFETY: the DIB section holds w*h 32-bit pixels and lives as long as self
        let canvas = unsafe { std::slice::from_raw_parts_mut(self.bits, len) };
        paint(canvas, self.at.w as u32, self.at.h as u32, self.at.scale, frame);
        let pos = POINT { x: self.at.x, y: self.at.y };
        let size = SIZE { cx: self.at.w, cy: self.at.h };
        let src = POINT { x: 0, y: 0 };
        let blend =
            BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
        // SAFETY: hwnd and dc are valid, the pointers live for the call
        let ok = unsafe {
            UpdateLayeredWindow(self.hwnd, std::ptr::null_mut(), &pos, &size, self.dc, &src, 0, &blend, ULW_ALPHA)
        };
        if ok == 0 {
            return Err(anyhow!("UpdateLayeredWindow failed: error {}", unsafe { GetLastError() }));
        }
        if !self.shown {
            // SAFETY: valid window
            unsafe { ShowWindow(self.hwnd, SW_SHOWNOACTIVATE) };
            self.shown = true;
        }
        Ok(())
    }

    /// Handles whatever Windows sent the window (it takes no input).
    fn pump(&self) {
        // SAFETY: msg is a valid MSG; only this window's messages are taken
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, self.hwnd, 0, 0, PM_REMOVE) != 0 {
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: the objects were created in `create` and are released once
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
            DestroyWindow(self.hwnd);
        }
    }
}

