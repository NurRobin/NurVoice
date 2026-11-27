//! The tray symbol (StatusNotifierItem plus dbusmenu) against a test
//! StatusNotifierWatcher on a private bus of its own, never the desktop's:
//! no watcher at first (the item waits), registration once one appears,
//! state changes with their signals, the menu and its commands, a restarted
//! watcher, and the symbol gone when the tray is dropped.
//! Needs `dbus-daemon`; skips without it.
#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use nurvoice_base::ipc::{HotkeyState, StatusInfo, VaultStatus};
use nurvoice_platform::linux::tray::{ITEM_PATH, MENU_PATH, SniTray, WATCHER, WATCHER_PATH};
use nurvoice_platform::tray::{TrayCommand, TrayView};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::time::timeout;
use zbus::message::Header;
use zbus::zvariant::{OwnedValue, Structure, Value};

/// A bus with no service files: nothing can be activated on it.
struct Bus {
    child: Child,
    address: String,
    _dir: tempdir::Dir,
}

mod tempdir {
    pub struct Dir(pub std::path::PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn private_bus() -> Option<Bus> {
    let dir = std::env::temp_dir().join(format!("nurvoice-tray-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let conf = dir.join("bus.conf");
    std::fs::write(
        &conf,
        format!(
            "<busconfig><type>session</type><listen>unix:dir={}</listen>\
             <policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/>\
             <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>",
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
    Some(Bus { child, address: address.trim().to_string(), _dir: tempdir::Dir(dir) })
}

/// The test watcher: reports every registration as (sender, service).
struct Watcher {
    seen: UnboundedSender<(String, String)>,
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    fn register_status_notifier_item(&self, #[zbus(header)] hdr: Header<'_>, service: &str) {
        let sender = hdr.sender().map(|s| s.to_string()).unwrap_or_default();
        let _ = self.seen.send((sender, service.to_string()));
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

async fn watcher(address: &str, seen: UnboundedSender<(String, String)>) -> zbus::Connection {
    zbus::connection::Builder::address(address)
        .unwrap()
        .name(WATCHER)
        .unwrap()
        .serve_at(WATCHER_PATH, Watcher { seen })
        .unwrap()
        .build()
        .await
        .expect("test watcher on the private bus")
}

fn status(f: impl FnOnce(&mut StatusInfo)) -> StatusInfo {
    let mut s = StatusInfo { hotkeys: HotkeyState::Keyboards { count: 1 }, ..Default::default() };
    f(&mut s);
    s
}

async fn prop(conn: &zbus::Connection, dest: &str, path: &str, iface: &str, name: &str) -> OwnedValue {
    let reply = conn
        .call_method(Some(dest), path, Some("org.freedesktop.DBus.Properties"), "Get", &(iface, name))
        .await
        .unwrap_or_else(|e| panic!("Get {name}: {e}"));
    reply.body().deserialize::<OwnedValue>().unwrap()
}

async fn tooltip(conn: &zbus::Connection, dest: &str) -> String {
    let v = prop(conn, dest, ITEM_PATH, "org.kde.StatusNotifierItem", "ToolTip").await;
    let fields = Structure::try_from(Value::from(v)).unwrap().into_fields();
    assert_eq!(fields[2], Value::from("NurVoice"));
    String::try_from(fields[3].try_clone().unwrap()).unwrap()
}

async fn string_prop(conn: &zbus::Connection, dest: &str, name: &str) -> String {
    String::try_from(prop(conn, dest, ITEM_PATH, "org.kde.StatusNotifierItem", name).await).unwrap()
}

/// The pixmaps as (width, height, bytes).
async fn pixmaps(conn: &zbus::Connection, dest: &str) -> Vec<(i32, i32, Vec<u8>)> {
    let v = prop(conn, dest, ITEM_PATH, "org.kde.StatusNotifierItem", "IconPixmap").await;
    Vec::<(i32, i32, Vec<u8>)>::try_from(v).unwrap()
}

/// (id, label, enabled, type) of each menu item, from GetLayout.
async fn layout(conn: &zbus::Connection, dest: &str) -> (u32, Vec<(i32, String, bool, String)>) {
    let reply = conn
        .call_method(Some(dest), MENU_PATH, Some("com.canonical.dbusmenu"), "GetLayout", &(0i32, -1i32, Vec::<String>::new()))
        .await
        .expect("GetLayout");
    type Node = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);
    let (revision, (_id, _props, children)): (u32, Node) = reply.body().deserialize().unwrap();
    let items = children
        .into_iter()
        .map(|c| {
            let f = Structure::try_from(Value::from(c)).unwrap().into_fields();
            let id = i32::try_from(&f[0]).unwrap();
            let props: HashMap<String, OwnedValue> = HashMap::try_from(f[1].try_clone().unwrap()).unwrap();
            let s = |k: &str| props.get(k).map(|v| String::try_from(v.try_clone().unwrap()).unwrap()).unwrap_or_default();
            let enabled = props.get("enabled").is_none_or(|v| bool::try_from(v).unwrap());
            (id, s("label"), enabled, s("type"))
        })
        .collect();
    (revision, items)
}

async fn click(conn: &zbus::Connection, dest: &str, id: i32) {
    conn.call_method(Some(dest), MENU_PATH, Some("com.canonical.dbusmenu"), "Event", &(id, "clicked", Value::from(0i32), 0u32))
        .await
        .expect("Event");
}

async fn names(conn: &zbus::Connection) -> Vec<String> {
    zbus::fdo::DBusProxy::new(conn).await.unwrap().list_names().await.unwrap().into_iter().map(|n| n.to_string()).collect()
}

/// Waits for a signal `member` from `sender` on `path`.
async fn signal(stream: &mut zbus::MessageStream, member: &str) {
    use zbus::export::futures_core::Stream;
    let found = timeout(Duration::from_secs(5), async {
        loop {
            let msg = std::future::poll_fn(|cx| std::pin::Pin::new(&mut *stream).poll_next(cx)).await.expect("stream").unwrap();
            if msg.header().member().is_some_and(|m| m.as_str() == member) {
                return;
            }
        }
    })
    .await;
    assert!(found.is_ok(), "no {member} signal");
}

#[test]
fn the_symbol_registers_shows_its_state_and_answers_its_menu() {
    let Some(bus) = private_bus() else {
        eprintln!("skipped: no dbus-daemon");
        return;
    };
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let test = zbus::connection::Builder::address(bus.address.as_str()).unwrap().build().await.unwrap();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let cmd_tx = std::sync::Mutex::new(cmd_tx);
        let on_command = Arc::new(move |c: TrayCommand| {
            let _ = cmd_tx.lock().unwrap().send(c);
        });
        let item_name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());

        // no watcher yet: the item waits on the bus and nothing fails
        let tray = SniTray::spawn(TrayView::of(&status(|_| {})), on_command, Some(bus.address.clone())).unwrap();
        let up = timeout(Duration::from_secs(5), async {
            while !names(&test).await.contains(&item_name) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(up.is_ok(), "the item never took its name");

        // a watcher appears: the item registers by itself
        let (seen_tx, mut seen) = unbounded_channel();
        let w = watcher(&bus.address, seen_tx).await;
        let (_, service) = timeout(Duration::from_secs(5), seen.recv()).await.expect("no registration").unwrap();
        assert_eq!(service, item_name);

        assert_eq!(tooltip(&test, &item_name).await, "ready");
        assert_eq!(string_prop(&test, &item_name, "Status").await, "Active");
        assert_eq!(string_prop(&test, &item_name, "Id").await, "nurvoice");
        let ready = pixmaps(&test, &item_name).await;
        assert!(ready.iter().any(|(w, h, d)| *w == 16 && *h == 16 && d.len() == 16 * 16 * 4));
        assert!(ready.iter().any(|(w, _, _)| *w == 64));

        let (rev0, items) = layout(&test, &item_name).await;
        let labels: Vec<&str> = items.iter().map(|i| i.1.as_str()).collect();
        assert_eq!(labels, ["NurVoice: ready", "open NurVoice", "pause dictation", "", "quit service"]);
        assert!(!items[0].2, "the status line is not clickable");
        assert_eq!(items[3].3, "separator");

        // a recording: new icon, tooltip and status, each with its signal
        let rule = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).build();
        let mut stream = zbus::MessageStream::for_match_rule(rule, &test, None).await.unwrap();
        tray.set(TrayView::of(&status(|s| s.short_recording = true)));
        signal(&mut stream, "NewIcon").await;
        assert_eq!(tooltip(&test, &item_name).await, "recording");
        assert_eq!(string_prop(&test, &item_name, "Status").await, "NeedsAttention");
        assert_ne!(pixmaps(&test, &item_name).await, ready);

        // loading, error and paused name themselves too
        tray.set(TrayView::of(&status(|s| s.asr_loading = true)));
        signal(&mut stream, "NewToolTip").await;
        assert_eq!(tooltip(&test, &item_name).await, "loading the speech model …");
        tray.set(TrayView::of(&status(|s| s.hotkeys = HotkeyState::NoAccess { device: "/dev/input".into() })));
        signal(&mut stream, "NewToolTip").await;
        assert_eq!(tooltip(&test, &item_name).await, "error: no keyboard access");
        tray.set(TrayView::of(&status(|s| {
            s.paused = true;
            s.vault = Some(VaultStatus { on: true, dir: "/tmp/notes".into(), audio: true });
        })));
        signal(&mut stream, "LayoutUpdated").await;
        assert_eq!(tooltip(&test, &item_name).await, "paused");
        assert_eq!(string_prop(&test, &item_name, "Status").await, "Active");
        let (rev1, items) = layout(&test, &item_name).await;
        assert!(rev1 > rev0, "a changed menu has a new revision");
        let id_of = |label: &str| items.iter().find(|i| i.1 == label).unwrap_or_else(|| panic!("no {label:?} in {items:?}")).0;

        // the menu and the primary click
        click(&test, &item_name, id_of("resume dictation")).await;
        click(&test, &item_name, id_of("open note folder")).await;
        click(&test, &item_name, id_of("open NurVoice")).await;
        click(&test, &item_name, id_of("NurVoice: paused")).await;
        click(&test, &item_name, id_of("quit service")).await;
        test.call_method(Some(item_name.as_str()), ITEM_PATH, Some("org.kde.StatusNotifierItem"), "Activate", &(0i32, 0i32))
            .await
            .unwrap();
        let got: Vec<TrayCommand> = cmd_rx.try_iter().collect();
        assert_eq!(
            got,
            [
                TrayCommand::SetPaused(false),
                TrayCommand::OpenNotes("/tmp/notes".into()),
                TrayCommand::OpenApp,
                TrayCommand::Quit,
                TrayCommand::OpenApp
            ]
        );

        // the panel restarts: the item registers with the new watcher
        drop(w);
        let (seen_tx, mut seen) = unbounded_channel();
        let _w = watcher(&bus.address, seen_tx).await;
        let (_, service) = timeout(Duration::from_secs(5), seen.recv()).await.expect("no registration after the restart").unwrap();
        assert_eq!(service, item_name);

        // the tray goes: so does its name, and with it the symbol
        drop(tray);
        let gone = timeout(Duration::from_secs(5), async {
            while names(&test).await.contains(&item_name) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(gone.is_ok(), "the item stayed on the bus");
    });
}
