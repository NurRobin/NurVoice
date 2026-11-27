//! Stands in for the service under systemd's watchdog: sends the signs of
//! life and does nothing else. For a check with a transient unit:
//!   systemd-run --user -p WatchdogSec=6 -p WatchdogSignal=SIGKILL -p NotifyAccess=main \\
//!     target/debug/examples/watchdog-probe
//! stays up; after `kill -STOP` of its process systemd ends it within 6 s.

fn main() {
    #[cfg(target_os = "linux")]
    nurvoice_platform::linux::watchdog::start();
    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}
