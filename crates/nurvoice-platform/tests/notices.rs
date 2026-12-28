//! Notifications against a test server on a private bus of its own, never
//! the desktop's: replacing, clicks with their token, closing, expiry.
//! Needs `dbus-daemon`; skips without it.
#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use nurvoice_base::ports::{Notice, NoticeClick, Notifier};
use nurvoice_platform::linux::notices::{Notices, PATH, SERVER};
use zbus::OwnedVariant;
use zbus::object_server::SignalEmitter;

struct Bus {
    child: Child,
    address: String,
    dir: std::path::PathBuf,
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn private_bus() -> Option<Bus> {
    let dir = std::env::temp_dir().join(format!("nurvoice-notices-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let conf = dir.join("bus.conf");
    std::fs::write(
        &conf,
        format!(
            "<busconfig><type>session</type><listen>unix:dir={}</listen><policy context=\"default\">\
             <allow send_destination=\"*\"/><allow receive_sender=\"*\"/><allow own=\"*\"/></policy></busconfig>",
            dir.display()
        ),
    )
    .ok()?;
    let mut child = Command::new("dbus-daemon")
        .arg(format!("--config-file={}", conf.display()))
        .args(["--nofork", "--nopidfile", "--print-address=1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut address = String::new();
    BufReader::new(child.stdout.take()?).read_line(&mut address).ok()?;
    Some(Bus { child, address: address.trim().to_string(), dir })
}

#[derive(Debug, PartialEq)]
enum Call {
    /// id, replaces, summary, body, actions, desktop-entry
    Notify(u32, u32, String, String, Vec<String>, String),
    Close(u32),
}

struct Server {
    last: AtomicU32,
    calls: Sender<Call>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Server {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self, _app: String, replaces: u32, _icon: String, summary: String, body: String, actions: Vec<String>,
        hints: HashMap<String, OwnedVariant>, _timeout: i32,
    ) -> u32 {
        let id = if replaces > 0 { replaces } else { self.last.fetch_add(1, Ordering::Relaxed) + 1 };
        let entry = hints.get("desktop-entry").and_then(|v| <&str>::try_from(v).ok()).unwrap_or_default().to_string();
        let _ = self.calls.send(Call::Notify(id, replaces, summary, body, actions, entry));
        id
    }
    fn close_notification(&self, id: u32) {
        let _ = self.calls.send(Call::Close(id));
    }
    #[zbus(signal)]
    async fn notification_closed(emitter: &SignalEmitter<'_>, id: u32, reason: u32) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn action_invoked(emitter: &SignalEmitter<'_>, id: u32, action_key: &str) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn activation_token(emitter: &SignalEmitter<'_>, id: u32, token: &str) -> zbus::Result<()>;
}

const WAIT: Duration = Duration::from_secs(5);

fn shown(calls: &Receiver<Call>) -> (u32, u32, String) {
    match calls.recv_timeout(WAIT).expect("a call") {
        Call::Notify(id, replaces, summary, ..) => (id, replaces, summary),
        c => panic!("{c:?}"),
    }
}

#[test]
fn a_notice_is_replaced_clicked_and_closed() {
    let Some(bus) = private_bus() else { return eprintln!("skipped: no dbus-daemon") };
    let driver = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let rt = driver.handle().clone();
    // answers while this thread waits; ends with the test process
    std::thread::spawn(move || driver.block_on(std::future::pending::<()>()));
    let (tx, calls) = channel();
    let conn = rt.block_on(async {
        zbus::connection::Builder::address(bus.address.as_str())
            .name(SERVER)
            .serve_at(PATH, Server { last: AtomicU32::new(0), calls: tx })
            .build()
            .await
            .unwrap()
    });
    let emitter = SignalEmitter::new(&conn, PATH).unwrap();
    let mut notices = Notices::new(Some(bus.address.clone()));
    let (tx, clicks) = channel();
    let tx = std::sync::Mutex::new(tx);
    notices.on_click(Arc::new(move |c| {
        let _ = tx.lock().unwrap().send(c);
    }));
    let show = |recording, summary| notices.notify(Notice { recording, stays: true, summary, body: "a < b" });

    show(Some(7), "waits");
    let actions = calls.recv_timeout(WAIT).unwrap();
    let Call::Notify(a, 0, _, body, actions, entry) = actions else { panic!("{actions:?}") };
    assert_eq!((body.as_str(), entry.as_str(), actions[0].as_str(), actions.len()), ("a &lt; b", "nurvoice", "default", 2));
    show(Some(8), "waits");
    let (b, replaces, _) = shown(&calls);
    assert!(a != b && replaces == 0, "another recording, another notice");

    // the same recording again, even after the desktop put the first away as expired
    rt.block_on(Server::notification_closed(&emitter, a, 1)).unwrap();
    show(Some(7), "ready");
    assert_eq!(shown(&calls), (a, a, "ready".into()));

    // other apps' notices are clicked too
    rt.block_on(async {
        Server::action_invoked(&emitter, 99, "default").await.unwrap();
        Server::activation_token(&emitter, a, "token").await.unwrap();
        Server::action_invoked(&emitter, a, "default").await.unwrap();
        Server::notification_closed(&emitter, a, 2).await.unwrap();
    });
    assert_eq!(clicks.recv_timeout(WAIT).unwrap(), NoticeClick { recording: Some(7), token: Some("token".into()) });
    assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Close(a));

    // the clicked one is gone: the next is new, and the old token is not used again
    show(Some(7), "again");
    let (c, replaces, _) = shown(&calls);
    assert!(c != a && replaces == 0);
    rt.block_on(Server::action_invoked(&emitter, c, "default")).unwrap();
    assert_eq!(clicks.recv_timeout(WAIT).unwrap(), NoticeClick { recording: Some(7), token: None });
    assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Close(c));

    // read or deleted: closed once
    notices.close(8);
    notices.close(8);
    assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Close(b));

    // without a recording: a click opens the app; the rest goes with the daemon
    show(None, "no model");
    let (d, ..) = shown(&calls);
    rt.block_on(Server::action_invoked(&emitter, d, "default")).unwrap();
    assert_eq!(clicks.recv_timeout(WAIT).unwrap().recording, None);
    assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Close(d));
    show(Some(9), "waits");
    let (e, ..) = shown(&calls);
    drop(notices);
    assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Close(e));
    assert!(calls.try_recv().is_err());
}
