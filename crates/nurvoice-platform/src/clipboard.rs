//! The clipboard for the daemon and the app.
//!
//! Windows and macOS: arboard, the system keeps the text after the call.
//! Linux: `wl-copy` in a Wayland session where it is installed (it forks and
//! keeps serving the selection after the call returns); otherwise arboard
//! over X11, which covers X11 sessions and Wayland desktops without `wl-copy`
//! through XWayland (the compositor passes the selection on to Wayland
//! windows). Under X11 the owner of a selection has to serve it, so the
//! handle keeps arboard's connection and its serving thread, which blocks on
//! the connection and only wakes when another program asks for the text.

use anyhow::{Context, Result};
use nurvoice_base::ports::Clipboard;

/// The clipboard of this session.
pub fn system() -> Box<dyn Clipboard> {
    #[cfg(target_os = "linux")]
    {
        let set = |var: &str| std::env::var_os(var).is_some_and(|v| !v.is_empty());
        let x11_session = std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "x11");
        if linux::wl_copy_first(set("WAYLAND_DISPLAY") && !x11_session, linux::on_path("wl-copy")) {
            return Box::new(linux::WlCopy);
        }
    }
    Box::new(Arboard::default())
}

/// The clipboard through arboard.
#[derive(Default)]
pub struct Arboard {
    /// Linux: the open clipboard, which serves the text while it is held.
    #[cfg(target_os = "linux")]
    held: std::sync::Mutex<Option<arboard::Clipboard>>,
}

impl Clipboard for Arboard {
    #[cfg(target_os = "linux")]
    fn set_text(&self, text: &str) -> Result<()> {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        // a handle from before an X server restart fails once: open it again
        for retry in [false, true] {
            if held.is_none() {
                *held = Some(arboard::Clipboard::new().context("open the clipboard (X11)")?);
            }
            match held.as_mut().map(|cb| cb.set_text(text)) {
                Some(Err(e)) if !retry => {
                    log::debug!("clipboard: {e}; opening it again");
                    *held = None;
                }
                Some(r) => return r.context("set clipboard text"),
                None => unreachable!("opened above"),
            }
        }
        unreachable!("the second try returns")
    }

    #[cfg(not(target_os = "linux"))]
    fn set_text(&self, text: &str) -> Result<()> {
        let mut cb = arboard::Clipboard::new().context("open clipboard")?;
        let set = cb.set();
        // dictations may hold work content: never upload them to the Windows
        // cloud clipboard; the local history (Win+V) keeps them, which is
        // how a lost dictation gets pasted again
        #[cfg(windows)]
        let set = arboard::SetExtWindows::exclude_from_cloud(set);
        set.text(text).context("set clipboard text")
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::process::{Command, Stdio};

    use anyhow::{Context, Result, bail};
    use nurvoice_base::ports::Clipboard;

    /// `wl-copy` when the session is Wayland and the tool is there; arboard
    /// (X11, XWayland) otherwise.
    pub fn wl_copy_first(wayland: bool, wl_copy: bool) -> bool {
        wayland && wl_copy
    }

    /// Whether an executable of this name is on PATH.
    pub fn on_path(name: &str) -> bool {
        use std::os::unix::fs::PermissionsExt;
        let Some(path) = std::env::var_os("PATH") else { return false };
        std::env::split_paths(&path)
            .map(|d| d.join(name))
            .any(|p| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
    }

    /// `wl-copy` forks and keeps serving the selection after this call returns,
    /// also after the daemon ended: the units stop only the daemon itself
    /// (`KillMode=process`), so a restart does not empty the clipboard.
    pub struct WlCopy;

    impl Clipboard for WlCopy {
        fn set_text(&self, text: &str) -> Result<()> {
            use std::io::Write;
            let mut cmd = Command::new("wl-copy");
            cmd.stdin(Stdio::piped());
            #[cfg(feature = "backends")]
            crate::unblock_signals(&mut cmd);
            let mut child = cmd.spawn().context("start wl-copy")?;
            child.stdin.take().context("wl-copy stdin")?.write_all(text.as_bytes())?;
            let status = child.wait()?;
            if !status.success() {
                bail!("wl-copy: {status}");
            }
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn wl_copy_only_in_a_wayland_session_that_has_it() {
            assert!(wl_copy_first(true, true));
            assert!(!wl_copy_first(true, false), "no wl-copy: arboard through XWayland");
            assert!(!wl_copy_first(false, true), "X11 session: arboard");
            assert!(!wl_copy_first(false, false));
        }

        #[test]
        fn finds_programs_on_path() {
            assert!(on_path("sh"));
            assert!(!on_path("nurvoice-no-such-program"));
        }
    }
}
