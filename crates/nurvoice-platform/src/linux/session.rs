//! Whether the user is at the machine: their graphical session is the active
//! one of its seat and its screen is not locked (logind's `Active` and
//! `LockedHint`, which KDE, GNOME and others set). The keyboard grab follows
//! it (`hotkeys`): the group nurvoice opens the keyboards whoever sits at
//! them, so without this the service would read and pass on the keys of
//! another user after a switch, and its shortcuts would start recordings from
//! a locked screen.
//!
//! One thread ("session") with a current-thread tokio runtime on the system
//! bus; it wakes only when logind reports a change. Without logind, or when
//! the bus goes away, the user counts as present: the service then works as
//! it did before, it never loses the keyboards for good.

use std::thread;

use zbus::names::InterfaceName;
use zbus::zvariant::OwnedObjectPath;

const LOGIND: &str = "org.freedesktop.login1";
const USER: &str = "org.freedesktop.login1.User";
const SESSION: &str = "org.freedesktop.login1.Session";

/// Present unless the session is in the background or locked.
pub fn present(active: bool, locked: bool) -> bool {
    active && !locked
}

/// Calls `on_change(present)` from the thread "session" whenever presence
/// changes, starting from "present"; so the first call, if any, says "away".
pub fn watch(on_change: impl Fn(bool) + Send + 'static) -> std::io::Result<()> {
    thread::Builder::new().name("session".into()).spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => return log::warn!("session watch: {e}"),
        };
        let mut is_present = true;
        let r = rt.block_on(run(&mut is_present, &on_change));
        if !is_present {
            on_change(true);
        }
        if let Err(e) = r {
            log::info!("session state unknown ({e}): the keyboards stay with the service while the screen is locked");
        }
    })?;
    Ok(())
}

async fn next<S: zbus::export::futures_core::Stream + Unpin>(s: &mut S) -> Option<S::Item> {
    std::future::poll_fn(|cx| std::pin::Pin::new(&mut *s).poll_next(cx)).await
}

async fn run(is_present: &mut bool, on_change: &impl Fn(bool)) -> zbus::Result<()> {
    let conn = zbus::Connection::system().await?;
    // the session the user's display runs in; the service itself is a unit
    // of the user manager and belongs to none
    let user = zbus::fdo::PropertiesProxy::builder(&conn)
        .destination(LOGIND)?
        .path("/org/freedesktop/login1/user/self")?
        .build()
        .await?;
    let display = user.get(InterfaceName::from_static_str_unchecked(USER), "Display").await?;
    let (id, path): (String, OwnedObjectPath) = display.try_into()?;
    if id.is_empty() {
        return Err(zbus::Error::Failure("the user has no graphical session".into()));
    }
    let session = zbus::fdo::PropertiesProxy::builder(&conn).destination(LOGIND)?.path(path)?.build().await?;
    // subscribed before the first read, so no change in between is lost
    let mut changes = session.receive_properties_changed().await?;
    let iface = InterfaceName::from_static_str_unchecked(SESSION);
    loop {
        let active: bool = session.get(iface.clone(), "Active").await?.try_into()?;
        let locked: bool = session.get(iface.clone(), "LockedHint").await?.try_into()?;
        let now = present(active, locked);
        if now != *is_present {
            *is_present = now;
            log::info!("session {id}: {}", if now { "the user is back" } else { "locked or in the background" });
            on_change(now);
        }
        if next(&mut changes).await.is_none() {
            return Err(zbus::Error::Failure("the system bus closed".into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_active_unlocked_session_counts_as_present() {
        assert!(present(true, false));
        assert!(!present(true, true), "locked");
        assert!(!present(false, false), "another user's session is in front");
        assert!(!present(false, true));
    }

    /// Against the real logind of this machine: `cargo test -p nurvoice-platform
    /// session -- --ignored`. Compares the first report with what busctl reads.
    #[test]
    #[ignore = "needs logind and a graphical session"]
    fn the_watch_reports_what_logind_says() {
        let get = |path: &str, iface: &str, prop: &str| {
            let o = std::process::Command::new("busctl")
                .args(["get-property", LOGIND, path, iface, prop])
                .output()
                .expect("busctl");
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        let display = get("/org/freedesktop/login1/user/self", USER, "Display");
        let path = display.rsplit('"').nth(1).expect("a session path").to_string();
        let expected = present(get(&path, SESSION, "Active") == "b true", get(&path, SESSION, "LockedHint") == "b true");
        let (tx, rx) = std::sync::mpsc::channel();
        watch(move |p| {
            let _ = tx.send(p);
        })
        .unwrap();
        let first = rx.recv_timeout(std::time::Duration::from_secs(3)).ok();
        // the watch starts from "present" and only reports a difference
        assert_eq!(first, (!expected).then_some(false), "logind says present = {expected}");
    }
}
