//! Hears when the host's addresses change, without polling.
//!
//! On Linux a thread blocks in `poll(2)` on an rtnetlink socket subscribed
//! to IPv4 and IPv6 address notifications. When one arrives it drains
//! whatever else follows until the notifications have been quiet for
//! [`SETTLE`] (a network switch is a burst: old addresses go, new ones
//! come, DHCP and router advertisements add more), then calls the owner
//! once. While nothing changes the thread does not wake at all.
//!
//! The owner decides whether the change matters: an IPv6 router
//! advertisement that only refreshes address lifetimes arrives as a
//! notification too and leaves the address set as it was.
//!
//! Other systems have no source here yet; [`watch`] reports that, and the
//! owner keeps what it had.

use std::io;
use std::time::Duration;

/// How long notifications must be quiet before the owner hears of them.
pub const SETTLE: Duration = Duration::from_secs(2);

/// A running watch; dropping it ends the thread.
pub struct AddrWatch {
    #[cfg(target_os = "linux")]
    stop: Option<std::os::unix::net::UnixStream>,
    #[cfg(target_os = "linux")]
    thread: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for AddrWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddrWatch").finish_non_exhaustive()
    }
}

/// Calls `changed` on a thread named `nv-addrwatch` after each settled
/// burst of address notifications.
#[cfg(target_os = "linux")]
pub fn watch(changed: impl FnMut() + Send + 'static) -> io::Result<AddrWatch> {
    use netlink_sys::{Socket, SocketAddr, protocols::NETLINK_ROUTE};
    // RTMGRP_IPV4_IFADDR | RTMGRP_IPV6_IFADDR
    const GROUPS: u32 = 0x10 | 0x100;
    let mut sock = Socket::new(NETLINK_ROUTE)?;
    sock.bind(&SocketAddr::new(0, GROUPS))?;
    sock.set_non_blocking(true)?;
    // a burst larger than the receive buffer is still a change
    let _ = sock.set_no_enobufs(true);
    watch_source(NetlinkSource(sock), SETTLE, "nv-addrwatch", changed)
}

/// No address notifications on this system.
#[cfg(not(target_os = "linux"))]
pub fn watch(_changed: impl FnMut() + Send + 'static) -> io::Result<AddrWatch> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "no address notifications on this system",
    ))
}

#[cfg(target_os = "linux")]
impl Drop for AddrWatch {
    fn drop(&mut self) {
        // closing our end makes the other end readable (EOF)
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Something whose readiness means "notifications arrived".
#[cfg(target_os = "linux")]
pub(crate) trait Source: Send + 'static {
    fn fd(&self) -> std::os::fd::RawFd;
    /// Reads everything waiting without blocking. An error other than
    /// "nothing more" ends the watch.
    fn drain(&mut self) -> io::Result<()>;
}

#[cfg(target_os = "linux")]
struct NetlinkSource(netlink_sys::Socket);

#[cfg(target_os = "linux")]
impl Source for NetlinkSource {
    fn fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.0.as_raw_fd()
    }

    fn drain(&mut self) -> io::Result<()> {
        let mut buf: Vec<u8> = Vec::with_capacity(16 * 1024);
        loop {
            buf.clear();
            match self.0.recv(&mut buf, 0) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                // ENOBUFS: notifications were lost; still a change
                Err(e) if e.raw_os_error() == Some(libc::ENOBUFS) => {}
                Err(e) => return Err(e),
            }
        }
    }
}

/// What one `poll` saw.
#[cfg(target_os = "linux")]
enum Woke {
    Source,
    Stop,
    Quiet,
}

/// Waits for the source or the stop socket; `timeout` None waits forever.
#[cfg(target_os = "linux")]
fn wait(
    source: std::os::fd::RawFd,
    stop: std::os::fd::RawFd,
    timeout: Option<Duration>,
) -> io::Result<Woke> {
    let mut fds = [
        libc::pollfd {
            fd: source,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: stop,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let ms = timeout.map_or(-1, |t| t.as_millis().min(i32::MAX as u128) as i32);
    loop {
        // SAFETY: `fds` is a valid array of two pollfd for the whole call.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            return Ok(Woke::Quiet);
        }
        if fds[1].revents != 0 {
            return Ok(Woke::Stop);
        }
        if fds[0].revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
            return Err(io::Error::other("the notification socket failed"));
        }
        return Ok(Woke::Source);
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn watch_source<S: Source>(
    mut source: S,
    settle: Duration,
    name: &str,
    mut changed: impl FnMut() + Send + 'static,
) -> io::Result<AddrWatch> {
    use std::os::fd::AsRawFd;
    let (stop, stopped) = std::os::unix::net::UnixStream::pair()?;
    let thread = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let (src, stop) = (source.fd(), stopped.as_raw_fd());
            let mut pending = false;
            loop {
                let woke = match wait(src, stop, pending.then_some(settle)) {
                    Ok(w) => w,
                    Err(e) => return log::warn!("address watch ended: {e}"),
                };
                match woke {
                    Woke::Stop => return,
                    Woke::Source => {
                        if let Err(e) = source.drain() {
                            return log::warn!("address watch ended: {e}");
                        }
                        pending = true;
                    }
                    Woke::Quiet => {
                        pending = false;
                        changed();
                    }
                }
            }
        })?;
    Ok(AddrWatch {
        stop: Some(stop),
        thread: Some(thread),
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    struct Pipe(UnixStream);

    impl Source for Pipe {
        fn fd(&self) -> std::os::fd::RawFd {
            self.0.as_raw_fd()
        }

        fn drain(&mut self) -> io::Result<()> {
            let mut buf = [0u8; 256];
            loop {
                match self.0.read(&mut buf) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    Err(e) => return Err(e),
                }
            }
        }
    }

    /// Whether the thread named `name` in this process sleeps, and its context
    /// switches so far.
    fn thread(name: &str) -> Option<(bool, u64)> {
        for t in std::fs::read_dir("/proc/self/task").ok()?.flatten() {
            let comm = std::fs::read_to_string(t.path().join("comm")).unwrap_or_default();
            if comm.trim() == name {
                let status = std::fs::read_to_string(t.path().join("status")).ok()?;
                let n = |key: &str| -> u64 {
                    status
                        .lines()
                        .find_map(|l| l.strip_prefix(key))
                        .and_then(|v| v.trim().parse().ok())
                        .unwrap_or(0)
                };
                let sleeps = status
                    .lines()
                    .any(|l| l.strip_prefix("State:").is_some_and(|v| v.trim().starts_with('S')));
                return Some((sleeps, n("voluntary_ctxt_switches:") + n("nonvoluntary_ctxt_switches:")));
            }
        }
        None
    }

    /// Waits until `f` gives a value; how long that takes is up to the
    /// scheduler.
    fn eventually<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
        for _ in 0..600 {
            if let Some(v) = f() {
                return v;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("never: {what}");
    }

    /// A watch on a pipe and the times at which it told of a change.
    fn watch_pipe(name: &str, settle: Duration) -> (UnixStream, Arc<Mutex<Vec<Instant>>>, AddrWatch) {
        let (tx, rx) = UnixStream::pair().unwrap();
        rx.set_nonblocking(true).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let c = calls.clone();
        let w = watch_source(Pipe(rx), settle, name, move || c.lock().unwrap().push(Instant::now())).unwrap();
        (tx, calls, w)
    }

    #[test]
    fn a_burst_of_notifications_is_one_change() {
        // far longer than a busy machine holds up the loop below
        const SETTLE: Duration = Duration::from_secs(1);
        let (mut tx, calls, w) = watch_pipe("nv-aw-burst", SETTLE);
        for (n, notifications) in [5, 1].into_iter().enumerate() {
            let mut last = Instant::now();
            for _ in 0..notifications {
                std::thread::sleep(Duration::from_millis(30));
                last = Instant::now();
                tx.write_all(b"x").unwrap();
            }
            let heard = eventually("the change is heard", || calls.lock().unwrap().get(n).copied());
            assert!(heard >= last + SETTLE, "not before it settled");
            std::thread::sleep(SETTLE + Duration::from_millis(200));
            assert_eq!(calls.lock().unwrap().len(), n + 1, "heard once");
        }
        drop(w);
    }

    #[test]
    fn a_quiet_watch_does_not_wake_and_stops_on_drop() {
        let (_tx, calls, w) = watch_pipe("nv-aw-quiet", Duration::from_millis(200));
        // started and waiting: asleep, with no switch between two looks
        let mut last = None;
        let before = eventually("the watch thread waits", || {
            let now = thread("nv-aw-quiet").filter(|(sleeps, _)| *sleeps);
            let settled = now.filter(|_| now == last);
            last = now;
            settled
        });
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!(
            thread("nv-aw-quiet"),
            Some(before),
            "woke without a notification"
        );
        assert!(calls.lock().unwrap().is_empty());
        // returns once the thread is done; the kernel takes its entry out of
        // /proc a moment later
        drop(w);
        eventually("the thread is gone", || thread("nv-aw-quiet").is_none().then_some(()));
    }

    #[test]
    fn the_netlink_watch_starts_and_stops() {
        let w = watch(|| {}).expect("rtnetlink needs no privilege to listen");
        drop(w);
    }
}
