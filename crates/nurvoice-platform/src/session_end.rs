//! How the daemon's hidden window on Windows reacts to the end of the
//! session. Windows sends `WM_QUERYENDSESSION` and then `WM_ENDSESSION` to
//! every top-level window (message-only windows get neither), and may end
//! the process as soon as `WM_ENDSESSION` returns. So the window starts the
//! shutdown there and waits until the control loop has saved the running
//! recording and the process exits, at most [`SAVE_TIMEOUT`].

use std::time::Duration;

pub const WM_CLOSE: u32 = 0x0010;
pub const WM_QUERYENDSESSION: u32 = 0x0011;
pub const WM_ENDSESSION: u32 = 0x0016;

/// Windows waits about five seconds for a window before it offers to end
/// the program; stay below that.
pub const SAVE_TIMEOUT: Duration = Duration::from_millis(4500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Not a session message: default handling.
    Pass,
    /// `WM_QUERYENDSESSION`: agree (return TRUE); saving starts with the end.
    Agree,
    /// The session really ends: shut down, save, wait for the exit.
    SaveAndWait,
    /// The end was cancelled by another program: carry on.
    Cancelled,
    /// `WM_CLOSE` (e.g. `taskkill` without /F): shut down like on SIGTERM.
    Shutdown,
}

pub fn on_message(msg: u32, wparam: usize) -> Action {
    match msg {
        WM_QUERYENDSESSION => Action::Agree,
        WM_ENDSESSION if wparam != 0 => Action::SaveAndWait,
        WM_ENDSESSION => Action::Cancelled,
        WM_CLOSE => Action::Shutdown,
        _ => Action::Pass,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_messages() {
        assert_eq!(on_message(WM_QUERYENDSESSION, 0), Action::Agree);
        assert_eq!(on_message(WM_ENDSESSION, 1), Action::SaveAndWait);
        assert_eq!(on_message(WM_ENDSESSION, 0), Action::Cancelled);
        assert_eq!(on_message(WM_CLOSE, 0), Action::Shutdown);
        assert_eq!(on_message(0x0001, 0), Action::Pass);
    }
}
