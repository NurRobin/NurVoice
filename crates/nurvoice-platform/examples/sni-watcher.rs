//! A stand-in StatusNotifierWatcher for tests (tests/e2e-tray.sh,
//! tests/idle-measure.sh with NURVOICE_IDLE_TRAY=1): owns
//! org.kde.StatusNotifierWatcher on the session bus and prints one line per
//! event, flushed:
//!   ready                 the name is ours
//!   registered <service>  an item registered
//!   gone <service>        a registered item left the bus
//! Refuses to run where the name is taken, which is the case on a real
//! desktop's bus: start it inside dbus-run-session.

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("sni-watcher runs on Linux only");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
mod linux {
    use std::io::Write;

    use nurvoice_platform::linux::tray::{WATCHER, WATCHER_PATH};
    use zbus::fdo::{RequestNameFlags, RequestNameReply};
    use zbus::message::Header;

    fn say(line: &str) {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }

    struct Watcher {
        conn: std::sync::OnceLock<zbus::Connection>,
    }

    #[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
    impl Watcher {
        async fn register_status_notifier_item(&self, #[zbus(header)] hdr: Header<'_>, service: &str) {
            say(&format!("registered {service}"));
            let (Some(conn), Some(sender)) = (self.conn.get().cloned(), hdr.sender().map(|s| s.to_owned())) else { return };
            let service = service.to_string();
            // reports the item's end, told by the bus
            tokio::spawn(async move {
                let Ok(dbus) = zbus::fdo::DBusProxy::new(&conn).await else { return };
                let Ok(mut s) = dbus.receive_name_owner_changed_with_args(&[(0, sender.as_str())]).await else { return };
                while let Some(sig) = std::future::poll_fn(|cx| {
                    use zbus::export::futures_core::Stream;
                    std::pin::Pin::new(&mut s).poll_next(cx)
                })
                .await
                {
                    if sig.args().is_ok_and(|a| a.new_owner().is_none()) {
                        say(&format!("gone {service}"));
                        return;
                    }
                }
            });
        }
        fn register_status_notifier_host(&self, _service: &str) {}
        #[zbus(property)]
        fn is_status_notifier_host_registered(&self) -> bool {
            true
        }
        #[zbus(property)]
        fn protocol_version(&self) -> i32 {
            0
        }
        #[zbus(property)]
        fn registered_status_notifier_items(&self) -> Vec<String> {
            Vec::new()
        }
    }

    pub fn main() -> anyhow::Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        rt.block_on(async {
            let conn = zbus::connection::Builder::session()?.build().await?;
            conn.object_server().at(WATCHER_PATH, Watcher { conn: conn.clone().into() }).await?;
            match conn.request_name_with_flags(WATCHER, RequestNameFlags::DoNotQueue.into()).await? {
                RequestNameReply::PrimaryOwner => {}
                r => anyhow::bail!("{WATCHER} is taken ({r:?}): run this on a private bus (dbus-run-session)"),
            }
            say("ready");
            std::future::pending::<()>().await;
            Ok(())
        })
    }
}
