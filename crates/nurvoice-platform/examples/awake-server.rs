//! A stand-in for the desktop's org.freedesktop.ScreenSaver, for
//! tests/e2e-awake.sh and tests/awake.rs. Prints one line per event, flushed:
//!   ready
//!   hold COOKIE APP: REASON
//!   release COOKIE        the app let go
//!   gone COOKIE           its connection ended without that (a crash)
//! Refuses to run where the name is taken, as on a real desktop's bus.

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("awake-server runs on Linux only");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use nurvoice_platform::linux::awake::{PATH, SERVER};
    use zbus::export::futures_core::Stream;
    use zbus::fdo::{DBusProxy, RequestNameFlags, RequestNameReply};

    fn say(line: &str) {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }

    /// cookie -> bus name of its owner
    type Held = Arc<Mutex<HashMap<u32, String>>>;

    struct Server {
        held: Held,
        last: u32,
    }

    #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
    impl Server {
        fn inhibit(&mut self, app: String, reason: String, #[zbus(header)] header: zbus::message::Header<'_>) -> u32 {
            self.last += 1;
            let owner = header.sender().map(|s| s.to_string()).unwrap_or_default();
            self.held.lock().unwrap().insert(self.last, owner);
            say(&format!("hold {} {app}: {reason}", self.last));
            self.last
        }
        fn un_inhibit(&self, cookie: u32) {
            if self.held.lock().unwrap().remove(&cookie).is_some() {
                say(&format!("release {cookie}"));
            }
        }
    }

    pub fn main() -> anyhow::Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        rt.block_on(async {
            let held = Held::default();
            let server = Server { held: held.clone(), last: 0 };
            let conn = zbus::connection::Builder::session().serve_at(PATH, server).build().await?;
            let mut owners = DBusProxy::new(&conn).await?.receive_name_owner_changed().await?;
            match conn.request_name_with_flags(SERVER, RequestNameFlags::DO_NOT_QUEUE).await? {
                RequestNameReply::PrimaryOwner => {}
                r => anyhow::bail!("{SERVER} is taken ({r:?}): run this on a private bus"),
            }
            say("ready");
            while let Some(change) = std::future::poll_fn(|cx| std::pin::Pin::new(&mut owners).poll_next(cx)).await {
                let args = change.args()?;
                if args.new_owner().is_none() {
                    held.lock().unwrap().retain(|cookie, owner| {
                        let stays = owner.as_str() != args.name().as_str();
                        if !stays {
                            say(&format!("gone {cookie}"));
                        }
                        stays
                    });
                }
            }
            Ok(())
        })
    }
}
