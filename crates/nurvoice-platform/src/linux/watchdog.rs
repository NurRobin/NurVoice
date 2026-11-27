//! systemd's watchdog for the service, for whoever adds `WatchdogSec=` to
//! the unit; the units NurVoice ships have none, because a sign of life
//! means a wakeup every few seconds in an otherwise sleeping service. Every
//! key reaches the desktop through this process while it holds the
//! keyboards. The kernel frees them when the process dies, but not when it
//! merely stops running (SIGSTOP, a debugger, a hang of the whole process):
//! then the keyboard would be dead until someone kills the service from
//! another machine. With the watchdog systemd does that after `WatchdogSec`
//! without a sign of life and starts the service again.
//!
//! In a unit: `WatchdogSec=45`, `WatchdogSignal=SIGKILL`, `NotifyAccess=main`
//! (`all` for the AppImage, whose runtime stays the main process).
//!
//! The thread "watchdog" sends `WATCHDOG=1` three times per interval and
//! sleeps in between; started outside systemd (no `WATCHDOG_USEC`) nothing
//! runs at all.

use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::thread;
use std::time::Duration;

/// The interval systemd asks for: `WATCHDOG_USEC`, unless `WATCHDOG_PID`
/// names a process that is neither this one nor its parent. The parent
/// counts for the AppImage: its runtime stays as the unit's main process
/// and the service runs as its child (the unit then says `NotifyAccess=all`).
fn interval(usec: Option<&str>, for_pid: Option<&str>, pid: u32, parent: u32) -> Option<Duration> {
    if for_pid.is_some_and(|p| !p.trim().parse().is_ok_and(|p: u32| p == pid || p == parent)) {
        return None;
    }
    let usec: u64 = usec?.trim().parse().ok()?;
    (usec > 0).then(|| Duration::from_micros(usec))
}

/// `NOTIFY_SOCKET` as an address: a path, or with a leading `@` a name in
/// the abstract namespace.
fn address(socket: &str) -> std::io::Result<SocketAddr> {
    match socket.strip_prefix('@') {
        Some(name) => SocketAddr::from_abstract_name(name),
        None => SocketAddr::from_pathname(socket),
    }
}

/// Starts the sign of life if systemd watches this process.
pub fn start() {
    let var = |k: &str| std::env::var(k).ok();
    let Some(every) = interval(var("WATCHDOG_USEC").as_deref(), var("WATCHDOG_PID").as_deref(), std::process::id(), std::os::unix::process::parent_id())
    else {
        return;
    };
    let Some(socket) = var("NOTIFY_SOCKET") else { return };
    let sock = match address(&socket).and_then(|a| {
        let s = UnixDatagram::unbound()?;
        s.connect_addr(&a)?;
        Ok(s)
    }) {
        Ok(s) => s,
        Err(e) => return log::warn!("watchdog: {socket}: {e}"),
    };
    let spawned = thread::Builder::new().name("watchdog".into()).spawn(move || {
        loop {
            // a failed send is the watchdog's business: without signs of life it restarts the service
            let _ = sock.send(b"WATCHDOG=1");
            thread::sleep(every / 3);
        }
    });
    match spawned {
        Ok(_) => log::info!("watchdog: a sign of life every {:.0?}", every / 3),
        Err(e) => log::warn!("watchdog: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_interval_comes_from_systemd_and_only_for_this_process() {
        assert_eq!(interval(Some("45000000"), None, 7, 1), Some(Duration::from_secs(45)));
        assert_eq!(interval(Some("45000000"), Some("7"), 7, 1), Some(Duration::from_secs(45)));
        assert_eq!(interval(Some("45000000"), Some("6"), 7, 6), Some(Duration::from_secs(45)), "the AppImage runtime is the main process");
        assert_eq!(interval(Some("45000000"), Some("8"), 7, 6), None, "meant for another process");
        assert_eq!(interval(Some("45000000"), Some("x"), 7, 6), None);
        assert_eq!(interval(None, None, 7, 1), None, "not started by systemd, or without WatchdogSec");
        assert_eq!(interval(Some("0"), None, 7, 1), None);
        assert_eq!(interval(Some("soon"), None, 7, 1), None);
    }

    #[test]
    fn a_sign_of_life_reaches_the_socket() {
        let dir = std::env::temp_dir().join(format!("nurvoice-watchdog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("notify");
        let server = UnixDatagram::bind(&path).unwrap();
        let client = UnixDatagram::unbound().unwrap();
        client.connect_addr(&address(path.to_str().unwrap()).unwrap()).unwrap();
        client.send(b"WATCHDOG=1").unwrap();
        let mut buf = [0u8; 32];
        let n = server.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"WATCHDOG=1");
        assert!(address("@nurvoice-test").unwrap().as_abstract_name().is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
