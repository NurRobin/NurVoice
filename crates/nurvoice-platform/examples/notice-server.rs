//! A stand-in notification server for tests/e2e-notice.sh: owns
//! org.freedesktop.Notifications on the session bus and prints one line per
//! event, flushed:
//!   ready
//!   notify ID replaces=R entry=E actions=A,B timeout=T SUMMARY | BODY
//!   close ID              the app closed it
//! Commands on stdin, one per line:
//!   click ID [TOKEN]      what a desktop sends for a click on the message:
//!                         ActivationToken (with TOKEN), ActionInvoked for
//!                         "default", then NotificationClosed (dismissed)
//!   expire ID | dismiss ID   NotificationClosed with that reason
//! Refuses to run where the name is taken, which is the case on a real
//! desktop's bus: start it inside dbus-run-session.

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("notice-server runs on Linux only");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;
    use std::io::{BufRead, Write};
    use std::sync::atomic::{AtomicU32, Ordering};

    use nurvoice_platform::linux::notices::{PATH, SERVER};
    use zbus::OwnedVariant;
    use zbus::fdo::{RequestNameFlags, RequestNameReply};
    use zbus::object_server::SignalEmitter;

    fn say(line: &str) {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }

    #[derive(Default)]
    struct Server {
        last: AtomicU32,
    }

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl Server {
        #[allow(clippy::too_many_arguments)]
        fn notify(
            &self, _app_name: String, replaces_id: u32, _icon: String, summary: String, body: String, actions: Vec<String>,
            hints: HashMap<String, OwnedVariant>, expire_timeout: i32,
        ) -> u32 {
            let id = if replaces_id > 0 { replaces_id } else { self.last.fetch_add(1, Ordering::Relaxed) + 1 };
            let entry = hints.get("desktop-entry").and_then(|v| <&str>::try_from(v).ok()).unwrap_or("");
            say(&format!(
                "notify {id} replaces={replaces_id} entry={entry} actions={} timeout={expire_timeout} {summary} | {body}",
                actions.join(",")
            ));
            id
        }
        async fn close_notification(&self, id: u32, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
            say(&format!("close {id}"));
            let _ = Self::notification_closed(&emitter, id, 3).await;
        }
        fn get_capabilities(&self) -> Vec<String> {
            ["actions", "body", "persistence"].map(String::from).to_vec()
        }
        fn get_server_information(&self) -> (String, String, String, String) {
            ("notice-server".into(), "NurVoice".into(), "1".into(), "1.2".into())
        }
        #[zbus(signal)]
        async fn notification_closed(emitter: &SignalEmitter<'_>, id: u32, reason: u32) -> zbus::Result<()>;
        #[zbus(signal)]
        async fn action_invoked(emitter: &SignalEmitter<'_>, id: u32, action_key: &str) -> zbus::Result<()>;
        #[zbus(signal)]
        async fn activation_token(emitter: &SignalEmitter<'_>, id: u32, token: &str) -> zbus::Result<()>;
    }

    pub fn main() -> anyhow::Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        rt.block_on(async {
            let conn = zbus::connection::Builder::session().serve_at(PATH, Server::default()).build().await?;
            match conn.request_name_with_flags(SERVER, RequestNameFlags::DO_NOT_QUEUE).await? {
                RequestNameReply::PrimaryOwner => {}
                r => anyhow::bail!("{SERVER} is taken ({r:?}): run this on a private bus (dbus-run-session)"),
            }
            let (tx, mut commands) = tokio::sync::mpsc::unbounded_channel();
            std::thread::spawn(move || {
                for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                    if tx.send(line).is_err() {
                        return;
                    }
                }
            });
            say("ready");
            let emitter = SignalEmitter::new(&conn, PATH)?;
            while let Some(line) = commands.recv().await {
                let words: Vec<&str> = line.split_whitespace().collect();
                let id = words.get(1).and_then(|w| w.parse().ok()).unwrap_or(0);
                match words.first() {
                    Some(&"click") => {
                        if let Some(token) = words.get(2) {
                            Server::activation_token(&emitter, id, token).await?;
                        }
                        Server::action_invoked(&emitter, id, "default").await?;
                        Server::notification_closed(&emitter, id, 2).await?;
                    }
                    Some(&"expire") => Server::notification_closed(&emitter, id, 1).await?,
                    Some(&"dismiss") => Server::notification_closed(&emitter, id, 2).await?,
                    _ => {}
                }
            }
            // stdin closed: stay on the bus until the test ends this
            std::future::pending::<()>().await;
            Ok(())
        })
    }
}
