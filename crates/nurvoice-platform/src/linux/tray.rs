//! The tray symbol as a StatusNotifierItem (KDE Plasma, and GNOME with the
//! AppIndicator extension) with its menu over com.canonical.dbusmenu, on a
//! session-bus connection of its own.
//!
//! Hand-written over the zbus the daemon already uses, not with ksni: the
//! UI's Slint pulls ksni with the async-io backend, and ksni refuses to
//! compile with both backends in one workspace build. Like `dbus::serve` it
//! runs on a current-thread tokio runtime in a thread of its own ("tray"),
//! which does not wake while nothing changes.
//!
//! No StatusNotifierWatcher (no tray host, or the panel restarts): the item
//! stays on the bus and registers as soon as a watcher takes the name, told
//! by NameOwnerChanged, never by polling.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::Result;
use serde::Serialize;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Type, Value};

use crate::tray::{MenuItem, OnCommand, TITLE, TrayCommand, TrayState, TrayView, command_of, icon_rgba, menu};

pub const WATCHER: &str = "org.kde.StatusNotifierWatcher";
pub const WATCHER_PATH: &str = "/StatusNotifierWatcher";
pub const ITEM_PATH: &str = "/StatusNotifierItem";
pub const MENU_PATH: &str = "/MenuBar";

/// Sizes offered; the host picks the nearest.
const SIZES: [u32; 6] = [16, 22, 24, 32, 48, 64];

type Pixmaps = Vec<(i32, i32, Vec<u8>)>;

/// The symbol as SNI pixmaps: ARGB32 in network byte order.
fn pixmaps(state: TrayState) -> Pixmaps {
    SIZES
        .iter()
        .map(|&s| {
            let argb = icon_rgba(state, s).chunks(4).flat_map(|p| [p[3], p[0], p[1], p[2]]).collect();
            (s as i32, s as i32, argb)
        })
        .collect()
}

struct Shared {
    view: TrayView,
    pixmaps: Pixmaps,
    /// Layout revision of the menu; goes up with each change of it.
    revision: u32,
}

type State = Arc<Mutex<Shared>>;

fn sni_status(state: TrayState) -> &'static str {
    match state {
        TrayState::Recording | TrayState::Error => "NeedsAttention",
        _ => "Active",
    }
}

struct Item {
    state: State,
    on_command: OnCommand,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }
    #[zbus(property)]
    fn id(&self) -> &str {
        "nurvoice"
    }
    #[zbus(property)]
    fn title(&self) -> &str {
        TITLE
    }
    #[zbus(property)]
    fn status(&self) -> &str {
        sni_status(self.state.lock().unwrap().view.state)
    }
    #[zbus(property)]
    fn window_id(&self) -> i32 {
        0
    }
    #[zbus(property)]
    fn icon_name(&self) -> &str {
        ""
    }
    #[zbus(property)]
    fn icon_pixmap(&self) -> Pixmaps {
        self.state.lock().unwrap().pixmaps.clone()
    }
    #[zbus(property)]
    fn overlay_icon_name(&self) -> &str {
        ""
    }
    #[zbus(property)]
    fn overlay_icon_pixmap(&self) -> Pixmaps {
        Vec::new()
    }
    #[zbus(property)]
    fn attention_icon_name(&self) -> &str {
        ""
    }
    /// While NeedsAttention the host shows this one: the same symbol.
    #[zbus(property)]
    fn attention_icon_pixmap(&self) -> Pixmaps {
        self.state.lock().unwrap().pixmaps.clone()
    }
    #[zbus(property)]
    fn attention_movie_name(&self) -> &str {
        ""
    }
    /// (icon name, icon pixmaps, title, text)
    #[zbus(property)]
    fn tool_tip(&self) -> (String, Pixmaps, String, String) {
        let s = self.state.lock().unwrap();
        (String::new(), Vec::new(), TITLE.into(), s.view.status.clone())
    }
    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn menu(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(MENU_PATH).expect("a valid path")
    }

    /// The primary click opens the app.
    fn activate(&self, _x: i32, _y: i32) {
        (self.on_command)(TrayCommand::OpenApp);
    }
    fn secondary_activate(&self, _x: i32, _y: i32) {}
    /// Hosts show the dbusmenu themselves; nothing to draw here.
    fn context_menu(&self, _x: i32, _y: i32) {}
    fn scroll(&self, _delta: i32, _orientation: &str) {}

    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_attention_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_status(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;
}

/// One node of a dbusmenu layout, `(ia{sv}av)`; the children are layouts
/// in variants.
#[derive(Debug, Serialize, Type)]
pub struct Layout {
    pub id: i32,
    pub properties: HashMap<String, OwnedValue>,
    pub children: Vec<Value<'static>>,
}

impl From<Layout> for Value<'static> {
    fn from(l: Layout) -> Self {
        Value::from(
            zbus::zvariant::StructureBuilder::new()
                .add_field(l.id)
                .add_field(l.properties)
                .add_field(l.children)
                .build()
                .expect("a structure with fields"),
        )
    }
}

fn owned(v: impl Into<Value<'static>>) -> OwnedValue {
    v.into().try_into_owned().expect("no file descriptors in a menu")
}

/// The properties of one menu item; `names` empty means all.
fn properties(item: &MenuItem, names: &[String]) -> HashMap<String, OwnedValue> {
    let mut p = HashMap::new();
    if item.separator {
        p.insert("type".to_string(), owned("separator"));
    } else {
        p.insert("label".to_string(), owned(item.label.replace('_', "__")));
        p.insert("enabled".to_string(), owned(item.enabled));
    }
    p.insert("visible".to_string(), owned(true));
    if !names.is_empty() {
        p.retain(|k, _| names.iter().any(|n| n == k));
    }
    p
}

struct Menu {
    state: State,
    on_command: OnCommand,
}

impl Menu {
    fn items(&self) -> Vec<MenuItem> {
        menu(&self.state.lock().unwrap().view)
    }

    fn click(&self, id: i32, event: &str) -> bool {
        let view = self.state.lock().unwrap().view.clone();
        let known = id == 0 || menu(&view).iter().any(|i| i.id == id);
        if event == "clicked"
            && let Some(cmd) = command_of(&view, id)
        {
            (self.on_command)(cmd);
        }
        known
    }
}

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl Menu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }
    #[zbus(property)]
    fn text_direction(&self) -> &str {
        "ltr"
    }
    #[zbus(property)]
    fn status(&self) -> &str {
        "normal"
    }
    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        Vec::new()
    }

    /// The root (id 0) holds every item; the menu has one level.
    fn get_layout(&self, parent_id: i32, recursion_depth: i32, property_names: Vec<String>) -> zbus::fdo::Result<(u32, Layout)> {
        let revision = self.state.lock().unwrap().revision;
        let items = self.items();
        if parent_id == 0 {
            let children = if recursion_depth == 0 {
                Vec::new()
            } else {
                items
                    .iter()
                    .map(|i| Value::from(Layout { id: i.id, properties: properties(i, &property_names), children: Vec::new() }))
                    .collect()
            };
            let mut root = HashMap::new();
            root.insert("children-display".to_string(), owned("submenu"));
            return Ok((revision, Layout { id: 0, properties: root, children }));
        }
        let item = items.iter().find(|i| i.id == parent_id).ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("no item {parent_id}")))?;
        Ok((revision, Layout { id: item.id, properties: properties(item, &property_names), children: Vec::new() }))
    }

    fn get_group_properties(&self, ids: Vec<i32>, property_names: Vec<String>) -> Vec<(i32, HashMap<String, OwnedValue>)> {
        self.items()
            .iter()
            .filter(|i| ids.is_empty() || ids.contains(&i.id))
            .map(|i| (i.id, properties(i, &property_names)))
            .collect()
    }

    fn get_property(&self, id: i32, name: String) -> zbus::fdo::Result<OwnedValue> {
        let items = self.items();
        let item = items.iter().find(|i| i.id == id).ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("no item {id}")))?;
        properties(item, &[]).remove(&name).ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("no property {name}")))
    }

    fn event(&self, id: i32, event_id: String, _data: OwnedValue, _timestamp: u32) -> zbus::fdo::Result<()> {
        if self.click(id, &event_id) { Ok(()) } else { Err(zbus::fdo::Error::InvalidArgs(format!("no item {id}"))) }
    }

    /// The ids among `events` that do not exist.
    fn event_group(&self, events: Vec<(i32, String, OwnedValue, u32)>) -> Vec<i32> {
        events.into_iter().filter(|(id, ev, _, _)| !self.click(*id, ev)).map(|(id, ..)| id).collect()
    }

    fn about_to_show(&self, _id: i32) -> bool {
        false
    }

    fn about_to_show_group(&self, ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        let items = self.items();
        let missing = ids.into_iter().filter(|id| *id != 0 && !items.iter().any(|i| i.id == *id)).collect();
        (Vec::new(), missing)
    }

    #[zbus(signal)]
    async fn layout_updated(emitter: &SignalEmitter<'_>, revision: u32, parent: i32) -> zbus::Result<()>;
}

enum Msg {
    View(TrayView),
}

/// The running item; dropping it closes its connection, which takes the
/// symbol off the panel.
pub struct SniTray {
    tx: Option<UnboundedSender<Msg>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SniTray {
    /// `address`: a bus address instead of the session bus (tests).
    pub fn spawn(view: TrayView, on_command: OnCommand, address: Option<String>) -> Result<Self> {
        let (tx, rx) = unbounded_channel();
        let thread = thread::Builder::new().name("tray".into()).spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => return log::warn!("tray: {e}"),
            };
            if let Err(e) = rt.block_on(run(view, on_command, address, rx)) {
                log::warn!("tray symbol: {e}; the service runs on without it");
            }
        })?;
        Ok(Self { tx: Some(tx), thread: Some(thread) })
    }

    pub fn set(&self, view: TrayView) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Msg::View(view));
        }
    }
}

impl Drop for SniTray {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The next item of a signal stream.
async fn next<S: zbus::export::futures_core::Stream + Unpin>(s: &mut S) -> Option<S::Item> {
    std::future::poll_fn(|cx| std::pin::Pin::new(&mut *s).poll_next(cx)).await
}

async fn register(conn: &zbus::Connection, name: &str) {
    match conn.call_method(Some(WATCHER), WATCHER_PATH, Some(WATCHER), "RegisterStatusNotifierItem", &(name,)).await {
        Ok(_) => log::info!("tray symbol registered as {name}"),
        Err(e) => log::info!("no tray host yet ({e}); the symbol appears when one starts"),
    }
}

async fn run(view: TrayView, on_command: OnCommand, address: Option<String>, mut rx: UnboundedReceiver<Msg>) -> zbus::Result<()> {
    let state: State = Arc::new(Mutex::new(Shared { pixmaps: pixmaps(view.state), view, revision: 1 }));
    let builder = match &address {
        Some(a) => zbus::connection::Builder::address(a.as_str())?,
        None => zbus::connection::Builder::session()?,
    };
    // the name the spec asks for: unique per process and item
    let name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
    let conn = builder
        .name(name.as_str())?
        .serve_at(ITEM_PATH, Item { state: state.clone(), on_command: on_command.clone() })?
        .serve_at(MENU_PATH, Menu { state: state.clone(), on_command })?
        .build()
        .await?;
    // listen before the first attempt, so a watcher starting in between is not missed
    let dbus = zbus::fdo::DBusProxy::new(&conn).await?;
    let mut owners = dbus.receive_name_owner_changed_with_args(&[(0, WATCHER)]).await?;
    register(&conn, &name).await;
    let watch = {
        let (conn, name) = (conn.clone(), name.clone());
        tokio::spawn(async move {
            while let Some(sig) = next(&mut owners).await {
                if sig.args().is_ok_and(|a| a.new_owner().is_some()) {
                    register(&conn, &name).await;
                }
            }
        })
    };
    while let Some(Msg::View(view)) = rx.recv().await {
        if let Err(e) = show(&conn, &state, view).await {
            log::warn!("tray symbol: {e}");
        }
    }
    watch.abort();
    Ok(())
}

/// Takes `view` and tells the host what changed.
async fn show(conn: &zbus::Connection, state: &State, view: TrayView) -> zbus::Result<()> {
    let (icon, tip, status, layout) = {
        let mut s = state.lock().unwrap();
        let icon = s.view.state != view.state;
        let tip = s.view.status != view.status;
        let status = (sni_status(s.view.state) != sni_status(view.state)).then(|| sni_status(view.state));
        let layout = menu(&s.view) != menu(&view);
        if icon {
            s.pixmaps = pixmaps(view.state);
        }
        if layout {
            s.revision += 1;
        }
        s.view = view;
        (icon, tip, status, layout.then_some(s.revision))
    };
    let item = SignalEmitter::new(conn, ITEM_PATH)?;
    if icon {
        Item::new_icon(&item).await?;
        Item::new_attention_icon(&item).await?;
    }
    if tip {
        Item::new_tool_tip(&item).await?;
    }
    if let Some(s) = status {
        Item::new_status(&item, s).await?;
    }
    if let Some(revision) = layout {
        Menu::layout_updated(&SignalEmitter::new(conn, MENU_PATH)?, revision, 0).await?;
    }
    Ok(())
}
