//! Pastes with `SendInput`. The key events carry `OWN_INPUT` in `dwExtraInfo`,
//! so the keyboard hook lets them through without feeding the chord.
//!
//! Before sending, the integrity level of the foreground window's process is
//! compared with ours: UIPI drops synthetic keys into higher windows without
//! any error, so in that case the paster reports `PasteBlocked` and the daemon
//! tells the user the text is in the clipboard.

use anyhow::{Result, bail};
use nurvoice_base::keys::Key;
use nurvoice_base::ports::{PasteBlocked, Paster};
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    TokenIntegrityLevel,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, SendInput,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use super::hook_logic::OWN_INPUT;
use super::paste_logic::{Target, blocked, strokes};

pub struct SendInputPaster;

impl Paster for SendInputPaster {
    fn paste(&mut self, keys: &[Key]) -> Result<()> {
        let target = foreground_level();
        if blocked(own_level(), target) {
            return Err(PasteBlocked(nurvoice_base::i18n::tr("The window in front runs with administrator rights.").into()).into());
        }
        let inputs: Vec<INPUT> = strokes(keys)?
            .into_iter()
            .map(|s| INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: s.vk,
                        wScan: s.scan,
                        dwFlags: if s.extended { KEYEVENTF_EXTENDEDKEY } else { 0 }
                            | if s.up { KEYEVENTF_KEYUP } else { 0 },
                        time: 0,
                        dwExtraInfo: OWN_INPUT,
                    },
                },
            })
            .collect();
        // SAFETY: inputs is a valid slice of INPUT
        let n = unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32) };
        if n as usize != inputs.len() {
            bail!("SendInput sent {n} of {} key events (error {})", inputs.len(), unsafe { GetLastError() });
        }
        Ok(())
    }
}

/// Integrity level of this process; None if it cannot be read.
fn own_level() -> Option<u32> {
    // SAFETY: the pseudo handle of the current process needs no closing
    integrity_of(unsafe { GetCurrentProcess() }).ok()
}

/// Integrity level of the process that owns the foreground window.
fn foreground_level() -> Target {
    // SAFETY: plain queries; the process handle is closed below
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return Target::Unknown;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 {
            return Target::Unknown;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return denied_or_unknown(GetLastError());
        }
        let level = integrity_of(process);
        CloseHandle(process);
        match level {
            Ok(l) => Target::Level(l),
            Err(e) => denied_or_unknown(e),
        }
    }
}

fn denied_or_unknown(error: u32) -> Target {
    if error == ERROR_ACCESS_DENIED { Target::Denied } else { Target::Unknown }
}

/// The mandatory label of a process token; the error is the Win32 error code.
fn integrity_of(process: HANDLE) -> Result<u32, u32> {
    // SAFETY: the buffer is sized by the first GetTokenInformation call and
    // u64-aligned; the token handle is closed before returning
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            return Err(GetLastError());
        }
        let mut len = 0u32;
        GetTokenInformation(token, TokenIntegrityLevel, std::ptr::null_mut(), 0, &mut len);
        let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
        let ok = GetTokenInformation(token, TokenIntegrityLevel, buf.as_mut_ptr().cast(), len, &mut len);
        let err = GetLastError();
        CloseHandle(token);
        if ok == 0 {
            return Err(err);
        }
        let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
        let sid = label.Label.Sid;
        let count = *GetSidSubAuthorityCount(sid);
        if count == 0 {
            return Err(0);
        }
        Ok(*GetSidSubAuthority(sid, count as u32 - 1))
    }
}
