//! Start, restart and autostart of nurvoiced, for the UI (`ServiceControl`).
//! Linux asks systemd for the user unit. Windows has no service manager for
//! user programs: autostart is the Run value (`crate::autostart`), "running"
//! means the daemon answers a ping on its pipe, and a restart asks it to shut
//! down and starts it again. macOS (LaunchAgent) is not written
//! yet and reports "not running".

use nurvoice_base::ports::ServiceControl;

/// Name of the daemon's service unit.
pub const UNIT: &str = "nurvoiced";

/// The daemon as this OS's service manager knows it.
pub fn native() -> Box<dyn ServiceControl + Send + Sync> {
    #[cfg(target_os = "linux")]
    return Box::new(Systemd::user(UNIT));
    #[cfg(windows)]
    return Box::new(RunKey::new());
    #[cfg(not(any(target_os = "linux", windows)))]
    return Box::new(Unsupported);
}

/// A systemd user unit, driven through `systemctl --user`.
#[cfg(target_os = "linux")]
pub struct Systemd {
    unit: String,
}

#[cfg(target_os = "linux")]
impl Systemd {
    pub fn user(unit: &str) -> Self {
        Self { unit: unit.to_string() }
    }

    fn systemctl(&self, verb: &[&str]) -> bool {
        use std::process::{Command, Stdio};
        Command::new("systemctl")
            .arg("--user")
            .args(verb)
            .arg(&self.unit)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

#[cfg(target_os = "linux")]
impl ServiceControl for Systemd {
    fn active(&self) -> bool {
        self.systemctl(&["is-active", "--quiet"])
    }
    fn enabled(&self) -> bool {
        self.systemctl(&["is-enabled", "--quiet"])
    }
    fn set_enabled(&self, on: bool) -> bool {
        self.systemctl(&[if on { "enable" } else { "disable" }])
    }
    fn restart(&self) -> bool {
        self.systemctl(&["restart"])
    }
}

/// nurvoiced on Windows, started from the Run value and asked over its pipe.
#[cfg(windows)]
pub struct RunKey {
    daemon: std::path::PathBuf,
}

#[cfg(windows)]
impl RunKey {
    /// The daemon next to the running program, else the one the Run value names.
    pub fn new() -> Self {
        use crate::autostart;
        let sibling = std::env::current_exe().map(|e| autostart::daemon_next_to(&e)).unwrap_or_else(|_| autostart::daemon_file_name().into());
        let daemon = if sibling.exists() {
            sibling
        } else {
            crate::winreg::read_string(crate::winreg::HKEY_CURRENT_USER, autostart::RUN_KEY, autostart::VALUE)
                .ok()
                .flatten()
                .and_then(|c| autostart::program_of(&c))
                .unwrap_or(sibling)
        };
        Self { daemon }
    }

    fn answers() -> bool {
        nurvoice_ipc::Client::connect().and_then(|mut c| c.ping()).is_ok()
    }

    /// Waits up to `secs` until `answers()` equals `want`.
    fn wait_for(want: bool, secs: u64) -> bool {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(secs);
        loop {
            if Self::answers() == want {
                return true;
            }
            if std::time::Instant::now() > until {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    }

    fn start(&self) -> bool {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS};
        // detached from the UI: closing the UI must not end the daemon
        Command::new(&self.daemon)
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    }
}

#[cfg(windows)]
impl Default for RunKey {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(windows)]
impl ServiceControl for RunKey {
    fn active(&self) -> bool {
        Self::answers()
    }
    fn enabled(&self) -> bool {
        use crate::{autostart, winreg};
        matches!(winreg::read_string(winreg::HKEY_CURRENT_USER, autostart::RUN_KEY, autostart::VALUE), Ok(Some(_)))
    }
    fn set_enabled(&self, on: bool) -> bool {
        use crate::{autostart, winreg};
        let hkcu = winreg::HKEY_CURRENT_USER;
        if on {
            winreg::set_string(hkcu, autostart::RUN_KEY, autostart::VALUE, &autostart::run_command(&self.daemon)).is_ok()
        } else {
            winreg::delete_value(hkcu, autostart::RUN_KEY, autostart::VALUE).is_ok()
        }
    }
    fn restart(&self) -> bool {
        if let Ok(mut c) = nurvoice_ipc::Client::connect() {
            // saving a running recording can take a moment
            let _ = c.shutdown();
            if !Self::wait_for(false, 15) {
                return false;
            }
        }
        self.start() && Self::wait_for(true, 15)
    }
}

/// No service manager integration yet: nothing runs, nothing can be changed.
#[cfg(not(any(target_os = "linux", windows)))]
pub struct Unsupported;

#[cfg(not(any(target_os = "linux", windows)))]
impl ServiceControl for Unsupported {
    fn active(&self) -> bool {
        false
    }
    fn enabled(&self) -> bool {
        false
    }
    fn set_enabled(&self, _on: bool) -> bool {
        false
    }
    fn restart(&self) -> bool {
        false
    }
}
