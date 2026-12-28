//! Notifications over org.freedesktop.Notifications, on a session-bus
//! connection of its own: the server answers with an id, so a later notice
//! about the same recording can take the place of the first, and a click
//! comes back as a signal. `notify-send` offers none of that to a caller
//! that does not wait for it.
//!
//! Runs on a current-thread tokio runtime in a thread of its own ("notices"),
//! started with the first notice; it does not wake while nothing happens.

use std::collections::HashMap;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use nurvoice_base::i18n::tr;
use nurvoice_base::ports::{Notice, NoticeClick, Notifier, OnNoticeClick};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use zbus::Variant;
use zbus::export::futures_core::Stream;

pub const SERVER: &str = "org.freedesktop.Notifications";
pub const PATH: &str = "/org/freedesktop/Notifications";

/// The app's desktop file and window class: the desktop shows its name and
/// icon, and a panel finds the window by it.
const DESKTOP_ENTRY: &str = "nurvoice";
const SHORT_MS: i32 = 4000;
/// For one that stays: a desktop may drop the click of an expired notice.
const NEVER: i32 = 0;
/// A server that hangs must not hold up what comes after.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// Notices remembered for a click; desktops keep about a hundred.
const REMEMBERED: usize = 200;

/// Reasons of NotificationClosed.
const EXPIRED: u32 = 1;

#[derive(Debug)]
enum Msg {
    Show { recording: Option<i64>, stays: bool, summary: String, body: String },
    Close(i64),
}

pub struct Notices {
    /// a bus address instead of the session bus (tests)
    address: Option<String>,
    on_click: Option<OnNoticeClick>,
    running: Mutex<Option<(UnboundedSender<Msg>, thread::JoinHandle<()>)>>,
}

impl Notices {
    pub fn new(address: Option<String>) -> Self {
        Self { address, on_click: None, running: Mutex::new(None) }
    }

    fn send(&self, msg: Msg) {
        let mut running = self.running.lock().unwrap();
        // a connection that broke ended the thread; the next notice gets a new one
        if running.as_ref().is_none_or(|(tx, _)| tx.is_closed()) {
            if matches!(msg, Msg::Close(_)) {
                return;
            }
            let (tx, rx) = unbounded_channel();
            let (address, on_click) = (self.address.clone(), self.on_click.clone());
            let spawned = thread::Builder::new().name("notices".into()).spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => return log::warn!("notifications: {e}"),
                };
                if let Err(e) = rt.block_on(run(address, on_click, rx)) {
                    log::warn!("notifications: {e}");
                }
            });
            match spawned {
                Ok(t) => *running = Some((tx, t)),
                Err(e) => return log::warn!("notifications: {e}"),
            }
        }
        if let Some((tx, _)) = running.as_ref() {
            let _ = tx.send(msg);
        }
    }
}

impl Notifier for Notices {
    fn notify(&self, n: Notice<'_>) {
        self.send(Msg::Show { recording: n.recording, stays: n.stays, summary: n.summary.into(), body: super::desktop::plain(n.body) });
    }
    fn close(&self, recording: i64) {
        self.send(Msg::Close(recording));
    }
    fn on_click(&mut self, f: OnNoticeClick) {
        self.on_click = Some(f);
    }
}

/// Nobody answers a click once the daemon is gone, so its notices go with it.
impl Drop for Notices {
    fn drop(&mut self) {
        if let Some((tx, thread)) = self.running.get_mut().unwrap().take() {
            drop(tx);
            let _ = thread.join();
        }
    }
}

/// What the server shows of ours.
#[derive(Default)]
struct Shown {
    /// server id → recording
    by_id: HashMap<u32, Option<i64>>,
    /// the token that came for a click still on its way
    token: Option<(u32, String)>,
}

impl Shown {
    fn id_of(&self, recording: i64) -> Option<u32> {
        self.by_id.iter().find(|(_, r)| **r == Some(recording)).map(|(id, _)| *id)
    }

    fn add(&mut self, id: u32, recording: Option<i64>) {
        if self.by_id.len() >= REMEMBERED
            && let Some(oldest) = self.by_id.keys().min().copied()
        {
            self.by_id.remove(&oldest);
        }
        self.by_id.insert(id, recording);
    }

    /// Takes one signal of the server; a click on a notice of ours comes
    /// back with the notice's id. Other apps' signals arrive here as well.
    fn signal(&mut self, msg: &zbus::Message) -> Option<(u32, NoticeClick)> {
        let header = msg.header();
        let body = msg.body();
        match header.member()?.as_str() {
            "ActivationToken" => {
                let (id, token) = body.deserialize::<(u32, String)>().ok()?;
                if self.by_id.contains_key(&id) {
                    self.token = Some((id, token));
                }
                None
            }
            "ActionInvoked" => {
                let (id, _) = body.deserialize::<(u32, String)>().ok()?;
                let recording = self.by_id.remove(&id)?;
                let token = self.token.take().filter(|(of, _)| *of == id).map(|(_, t)| t);
                Some((id, NoticeClick { recording, token }))
            }
            "NotificationClosed" => {
                let (id, reason) = body.deserialize::<(u32, u32)>().ok()?;
                // an expired one stays in the desktop's history, where it can
                // still be clicked, replaced and closed
                if reason != EXPIRED {
                    self.by_id.remove(&id);
                }
                None
            }
            _ => None,
        }
    }
}


/// What `run` waits for.
enum Got {
    Msg(Option<Msg>),
    Signal(Option<zbus::Message>),
    Owner(bool),
}

async fn run(address: Option<String>, on_click: Option<OnNoticeClick>, mut rx: UnboundedReceiver<Msg>) -> zbus::Result<()> {
    let builder = match &address {
        Some(a) => zbus::connection::Builder::address(a.as_str()),
        None => zbus::connection::Builder::session(),
    };
    let conn = builder.build().await?;
    let proxy = zbus::Proxy::new(&conn, SERVER, PATH, SERVER).await?;
    // one stream for all signals keeps a token before the click it is for
    let mut signals = proxy.receive_all_signals().await?;
    let dbus = zbus::fdo::DBusProxy::new(&conn).await?;
    let mut owners = dbus.receive_name_owner_changed_with_args(&[(0, SERVER)]).await?;
    let mut shown = Shown::default();
    loop {
        let got = std::future::poll_fn(|cx| {
            use std::task::Poll;
            // signals first: a notice clicked just now is not replaced under the click
            if let Poll::Ready(s) = std::pin::Pin::new(&mut signals).poll_next(cx) {
                return Poll::Ready(Got::Signal(s));
            }
            if let Poll::Ready(o) = std::pin::Pin::new(&mut owners).poll_next(cx) {
                return Poll::Ready(Got::Owner(o.is_some()));
            }
            rx.poll_recv(cx).map(Got::Msg)
        })
        .await;
        match got {
            Got::Signal(Some(msg)) => {
                if let Some((id, click)) = shown.signal(&msg) {
                    log::debug!("notification {id} clicked: {click:?}");
                    if let Some(f) = &on_click {
                        f(click);
                    }
                    // most servers close it by themselves, not all
                    close(&proxy, id).await;
                }
            }
            // another server knows none of the ids
            Got::Owner(true) => shown = Shown::default(),
            Got::Signal(None) | Got::Owner(false) => return Err(zbus::Error::InputOutput(std::sync::Arc::new(std::io::ErrorKind::ConnectionAborted.into()))),
            Got::Msg(Some(Msg::Show { recording, stays, summary, body })) => {
                let replaces = recording.and_then(|r| shown.id_of(r));
                let timeout = if stays { NEVER } else { SHORT_MS };
                match show(&proxy, replaces.unwrap_or(0), &summary, &body, timeout).await {
                    Ok(id) => {
                        if let Some(old) = replaces {
                            shown.by_id.remove(&old);
                        }
                        shown.add(id, recording);
                    }
                    Err(e) => log::warn!("notification not shown: {e}"),
                }
            }
            Got::Msg(Some(Msg::Close(recording))) => {
                if let Some(id) = shown.id_of(recording) {
                    shown.by_id.remove(&id);
                    close(&proxy, id).await;
                }
            }
            Got::Msg(None) => break,
        }
    }
    let all = async {
        for id in shown.by_id.keys() {
            close(&proxy, *id).await;
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(1), all).await;
    Ok(())
}

async fn show(proxy: &zbus::Proxy<'_>, replaces: u32, summary: &str, body: &str, timeout: i32) -> zbus::Result<u32> {
    let hints = HashMap::from([("desktop-entry", Variant::from(DESKTOP_ENTRY))]);
    // "default" is the click on the notification itself, not a button
    let actions = ["default", tr("open NurVoice")];
    let args = ("NurVoice", replaces, "audio-input-microphone", summary, body, &actions[..], hints, timeout);
    let call = proxy.call::<_, _, u32>("Notify", &args);
    tokio::time::timeout(CALL_TIMEOUT, call)
        .await
        .unwrap_or_else(|_| Err(zbus::Error::InputOutput(std::sync::Arc::new(std::io::ErrorKind::TimedOut.into()))))
}

/// An error means it is gone already.
async fn close(proxy: &zbus::Proxy<'_>, id: u32) {
    let _ = tokio::time::timeout(CALL_TIMEOUT, proxy.call::<_, _, ()>("CloseNotification", &(id,))).await;
}
