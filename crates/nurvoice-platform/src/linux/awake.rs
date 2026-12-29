//! Keeps the screen on and the computer awake while a recording runs, over
//! org.freedesktop.ScreenSaver (Plasma, GNOME, Cinnamon, XFCE and others). On
//! Plasma it covers dimming, the lock and sleep, and PowerDevil lists it.
//!
//! The lock belongs to a bus connection of its own, which lives in a thread
//! ("awake") as long as the lock: the desktop drops it with the connection,
//! so neither a crash nor a kill leaves one behind, and an idle daemon has
//! neither thread nor connection. A desktop without the service costs a line
//! in the debug log.

use std::thread;
use std::time::Duration;

use nurvoice_base::i18n::tr;
use nurvoice_base::ports::KeepAwake;
use tokio::sync::oneshot;

pub const SERVER: &str = "org.freedesktop.ScreenSaver";
/// The path of the specification; Plasma answers on /ScreenSaver as well.
pub const PATH: &str = "/org/freedesktop/ScreenSaver";
/// A desktop that hangs must not keep the thread.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Awake {
    /// a bus address instead of the session bus (tests)
    address: Option<String>,
    /// dropping it releases the lock
    held: Option<oneshot::Sender<()>>,
}

impl Awake {
    pub fn new(address: Option<String>) -> Self {
        Self { address, held: None }
    }
}

impl KeepAwake for Awake {
    fn set(&mut self, on: bool) {
        if on == self.held.is_some() {
            return;
        }
        self.held = None;
        if !on {
            return;
        }
        let (tx, rx) = oneshot::channel();
        let address = self.address.clone();
        let spawned = thread::Builder::new().name("awake".into()).spawn(move || {
            let r = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(zbus::Error::from)
                .and_then(|rt| rt.block_on(hold(address, rx)));
            if let Err(e) = r {
                log::debug!("the screen may turn off while recording: {e}");
            }
        });
        match spawned {
            Ok(_) => self.held = Some(tx),
            Err(e) => log::warn!("the screen may turn off while recording: {e}"),
        }
    }
}

/// Holds the lock until the sender of `release` is gone.
async fn hold(address: Option<String>, release: oneshot::Receiver<()>) -> zbus::Result<()> {
    let take = async {
        let builder = match &address {
            Some(a) => zbus::connection::Builder::address(a.as_str()),
            None => zbus::connection::Builder::session(),
        };
        let conn = builder.build().await?;
        let cookie = conn
            .call_method(Some(SERVER), PATH, Some(SERVER), "Inhibit", &("NurVoice", tr("Recording")))
            .await?
            .body()
            .deserialize::<u32>()?;
        Ok::<_, zbus::Error>((conn, cookie))
    };
    let timeout = |_| zbus::Error::from(std::io::Error::from(std::io::ErrorKind::TimedOut));
    let (conn, cookie) = tokio::time::timeout(CALL_TIMEOUT, take).await.map_err(timeout)??;
    log::debug!("the screen stays on");
    let _ = release.await;
    let args = (cookie,);
    let call = conn.call_method(Some(SERVER), PATH, Some(SERVER), "UnInhibit", &args);
    let _ = tokio::time::timeout(CALL_TIMEOUT, call).await;
    log::debug!("the screen may turn off again");
    Ok(())
}
