//! Recording indicator: a small pill at the bottom of the screen
//! (`nurvoice_base::overlay`: level meter and running time while recording,
//! walking dots while a dictation is transcribed, PASTED when its text arrived).
//! It is drawn again only when what it shows changes.
//!
//! Where it goes, asked again whenever it is to be shown: a wlr layer-shell
//! surface when the compositor offers one (KWin, Sway, Hyprland); otherwise an
//! X11 window (`overlay_x11`: GNOME's mutter through XWayland, an X11
//! session); with neither, a notification announces each recording. The way
//! taken is reported as `OverlayKind` in the daemon's status.
//!
//! The pill never takes keyboard focus and has an empty input region, so clicks
//! go through to the window below. While hidden the overlay thread blocks on its
//! channel and holds no connection to the display server: an idle daemon does
//! not wake up, and a restarted compositor is picked up on the next show. While
//! the pill is wanted (a long memo), a closed surface or lost connection is
//! retried.
//!
//! Each state that reaches the screen is logged at debug level
//! (`overlay: recording|memo|transcribing|pasted|copied|hidden`); the e2e
//! test reads them.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use nurvoice_base::i18n::tr;
use nurvoice_base::ipc::OverlayKind;
use nurvoice_base::overlay::{Anim, Frame, HEIGHT, MARGIN_BOTTOM, WIDTH, paint};
pub use nurvoice_base::overlay::State;
use nurvoice_base::ports::{Notifier, OverlaySink, OverlayWatch};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, Region};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure,
};
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{delegate_dispatch2, delegate_registry, registry_handlers};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_output, wl_registry, wl_shm, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};

use super::overlay_x11::X11Pill;

/// Buffers are drawn at twice the logical size; the compositor scales them
/// down on outputs below 200 %, which stays sharp at 125 %.
const SCALE: u32 = 2;

/// Handle owned by the control loop. Sending never blocks.
pub struct Overlay {
    tx: Option<Sender<State>>,
    last: State,
    watch: OverlayWatch,
}

impl Overlay {
    /// `notify`: where no pill can be drawn, a notification announces each
    /// recording (only with notifications on).
    pub fn spawn(enabled: bool, notify: bool) -> Result<Self> {
        if !enabled {
            return Ok(Self { tx: None, last: State::Hidden, watch: OverlayWatch::new(OverlayKind::Off) });
        }
        let (tx, rx) = channel();
        let watch = OverlayWatch::default();
        let w = watch.clone();
        thread::Builder::new().name("overlay".into()).spawn(move || run(rx, &w, notify))?;
        Ok(Self { tx: Some(tx), last: State::Hidden, watch })
    }

    pub fn set(&mut self, state: State) {
        if state.same(&self.last) {
            return;
        }
        self.last = state.clone();
        if let Some(tx) = &self.tx {
            let _ = tx.send(state);
        }
    }
}

impl OverlaySink for Overlay {
    fn set(&mut self, state: State) {
        Overlay::set(self, state)
    }

    fn watch(&self) -> OverlayWatch {
        self.watch.clone()
    }
}

/// How `show` ended.
enum Ended {
    /// The state went back to Hidden (or Transcribing timed out).
    Hidden,
    /// The compositor closed the pill (output gone, compositor restart).
    Closed,
    /// The control loop dropped its handle.
    Disconnected,
}

/// After the compositor closed the pill or the connection failed, the pill is
/// shown again after this pause, doubling up to `RETRY_MAX`, as long as it is
/// wanted. Hidden, nothing retries.
const RETRY: Duration = Duration::from_millis(500);
const RETRY_MAX: Duration = Duration::from_secs(8);

fn run(rx: Receiver<State>, watch: &OverlayWatch, notify: bool) {
    let mut kind = probe(OverlayKind::Unknown);
    report(watch, kind);
    let mut want = State::Hidden;
    let mut retry = RETRY;
    loop {
        if matches!(want, State::Hidden) {
            retry = RETRY;
            match rx.recv() {
                Ok(s) => want = s,
                Err(_) => return,
            }
            continue;
        }
        // without layer shell, ask again: the next show may have one
        if kind != OverlayKind::LayerShell {
            kind = probe(kind);
            report(watch, kind);
        }
        // `want` follows every state that arrives while the pill is shown
        let shown = match kind {
            OverlayKind::LayerShell => LayerPill::open().and_then(|p| animate(&rx, &mut want, p)),
            OverlayKind::X11 => X11Pill::open().and_then(|p| animate(&rx, &mut want, p)),
            _ => Ok(announce(&rx, &mut want, notify)),
        };
        let why = match shown {
            Ok(Ended::Hidden) => {
                want = State::Hidden;
                continue;
            }
            Ok(Ended::Disconnected) => return,
            Ok(Ended::Closed) => "the compositor closed the pill".to_string(),
            Err(e) => format!("{e:#}"),
        };
        if retry == RETRY {
            log::warn!("overlay: {why}; showing it again while {} lasts", want.name());
        } else {
            log::debug!("overlay: {why}");
        }
        // a long memo keeps its pill through a compositor restart or a lost output
        match rx.recv_timeout(retry) {
            Ok(s) => want = s,
            Err(RecvTimeoutError::Timeout) => retry = (retry * 2).min(RETRY_MAX),
            Err(RecvTimeoutError::Disconnected) => return,
        }
        // the compositor may have come back as one without layer shell
        kind = probe(kind);
        report(watch, kind);
    }
}

fn report(watch: &OverlayWatch, kind: OverlayKind) {
    if watch.get() != kind {
        log::info!("overlay: shown as {}", kind_name(kind));
        watch.set(kind);
    }
}

fn kind_name(kind: OverlayKind) -> &'static str {
    match kind {
        OverlayKind::LayerShell => "a layer-shell surface",
        OverlayKind::X11 => "an X11 window (no layer shell)",
        OverlayKind::Notification => "a notification (no layer shell, no X11)",
        OverlayKind::Off => "nothing (off)",
        OverlayKind::Unknown | OverlayKind::Window => "unknown",
    }
}

/// How the pill can reach the screen now. A Wayland compositor that does not
/// answer although one is named (a restart) keeps what worked before.
fn probe(prev: OverlayKind) -> OverlayKind {
    let named = |var: &str| std::env::var_os(var).is_some_and(|v| !v.is_empty());
    let wayland = named("WAYLAND_DISPLAY") || named("WAYLAND_SOCKET");
    match wayland.then(layer_shell) {
        Some(Ok(true)) => return OverlayKind::LayerShell,
        Some(Err(e)) if prev != OverlayKind::Unknown => {
            log::debug!("overlay: {e:#}; keeping {}", kind_name(prev));
            return prev;
        }
        _ => {}
    }
    if named("DISPLAY") && super::overlay_x11::reachable() {
        OverlayKind::X11
    } else {
        OverlayKind::Notification
    }
}

/// Whether the compositor offers wlr layer shell.
fn layer_shell() -> Result<bool> {
    let conn = Connection::connect_to_env().context("Wayland connection")?;
    let (globals, _queue) = registry_queue_init::<Globals>(&conn)?;
    Ok(globals.contents().with_list(|l| l.iter().any(|g| g.interface == "zwlr_layer_shell_v1")))
}

/// Only reads the global list.
struct Globals;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Globals {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

/// Neither layer shell nor X11: one notification when a recording starts,
/// then nothing until the state goes back to Hidden. Blocks without waking.
fn announce(rx: &Receiver<State>, state: &mut State, notify: bool) -> Ended {
    let mut logged = "";
    let mut was_recording = false;
    loop {
        let recording = matches!(state, State::Recording { .. });
        if notify && recording && !was_recording {
            super::desktop::NotifySend.notify(tr("NurVoice is recording"), "");
        }
        was_recording = recording;
        if logged != state.name() {
            logged = state.name();
            log::debug!("overlay: {logged}");
        }
        match rx.recv() {
            Ok(State::Hidden | State::Done { .. }) => {
                log::debug!("overlay: hidden");
                return Ended::Hidden;
            }
            Ok(next) => *state = next,
            Err(_) => return Ended::Disconnected,
        }
    }
}

/// A surface the pill is drawn on: a layer surface or an X11 window. Dropping
/// it takes the pill off the screen.
pub(super) trait Pill {
    /// Handles what came from the display server; false once it closed the pill.
    fn pump(&mut self) -> Result<bool>;
    /// The surface may be drawn on (a layer surface after its first configure).
    fn ready(&self) -> bool;
    fn draw(&mut self, frame: &Frame) -> Result<()>;
}

/// Shows the pill until the state goes back to Hidden (or PASTED is over),
/// keeping `state` up to date with what arrives on the channel. Sleeps until
/// the next thing that could change the picture and draws only a changed one.
fn animate(rx: &Receiver<State>, state: &mut State, mut pill: impl Pill) -> Result<Ended> {
    let started = Instant::now();
    let mut anim = Anim::new(state.clone(), started);
    // the state named in the log, once it is on screen
    let mut logged = "";
    loop {
        if !pill.pump()? {
            return Ok(Ended::Closed);
        }
        let now = Instant::now();
        if anim.over(now) {
            // off the screen before the log says so
            drop(pill);
            if !logged.is_empty() {
                log::debug!("overlay: hidden");
            }
            *state = State::Hidden;
            return Ok(Ended::Hidden);
        }
        let mut wait = anim.wait(now);
        if pill.ready() {
            if let Some(f) = anim.frame(now) {
                pill.draw(&f)?;
            }
            if logged != anim.state.name() {
                logged = anim.state.name();
                log::debug!("overlay: {logged}");
            }
            wait = anim.wait(now);
        } else if started.elapsed() > Duration::from_secs(2) {
            return Err(anyhow!("the pill's surface was never configured"));
        } else {
            // the first configure is a round trip away
            wait = wait.min(Duration::from_millis(10));
        }

        match rx.recv_timeout(wait) {
            Ok(next) => {
                anim.set(next, Instant::now());
                *state = anim.state.clone();
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(Ended::Disconnected),
        }
    }
}

/// The pill as a layer-shell surface. Dropping it drops the connection,
/// which destroys the surface on the compositor side.
struct LayerPill {
    conn: Connection,
    queue: EventQueue<App>,
    app: Option<App>,
}

impl LayerPill {
    fn open() -> Result<Self> {
        let conn = Connection::connect_to_env().context("Wayland connection")?;
        let (globals, queue) = registry_queue_init(&conn)?;
        let qh = queue.handle();
        let compositor = CompositorState::bind(&globals, &qh).map_err(|e| anyhow!("wl_compositor: {e}"))?;
        let layer_shell = LayerShell::bind(&globals, &qh).map_err(|e| anyhow!("layer shell: {e}"))?;
        let shm = Shm::bind(&globals, &qh).map_err(|e| anyhow!("wl_shm: {e}"))?;

        let surface = compositor.create_surface(&qh);
        let layer = layer_shell.create_layer_surface(&qh, surface, Layer::Overlay, Some("nurvoice-indicator"), None);
        layer.set_anchor(Anchor::BOTTOM);
        layer.set_margin(0, 0, MARGIN_BOTTOM, 0);
        layer.set_size(WIDTH, HEIGHT);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        let empty = Region::new(&compositor).map_err(|e| anyhow!("wl_region: {e}"))?;
        layer.wl_surface().set_input_region(Some(empty.wl_region()));
        layer.wl_surface().set_buffer_scale(SCALE as i32);
        layer.commit();

        let (bw, bh) = (WIDTH * SCALE, HEIGHT * SCALE);
        let pool = SlotPool::new((bw * bh * 4 * 2) as usize, &shm)?;
        let app = App {
            registry: RegistryState::new(&globals),
            output: OutputState::new(&globals, &qh),
            _compositor: compositor,
            shm,
            layer,
            pool,
            configured: false,
            closed: false,
        };
        Ok(Self { conn, queue, app: Some(app) })
    }
}

impl Pill for LayerPill {
    fn pump(&mut self) -> Result<bool> {
        let Some(app) = self.app.as_mut() else { return Ok(false) };
        // pick up configure/close and release busy buffers
        self.conn.flush()?;
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.queue.dispatch_pending(app)?;
        Ok(!app.closed)
    }

    fn ready(&self) -> bool {
        self.app.as_ref().is_some_and(|a| a.configured)
    }

    fn draw(&mut self, frame: &Frame) -> Result<()> {
        let Some(app) = self.app.as_mut() else { return Ok(()) };
        app.draw(frame)?;
        // the thread may sleep a while now: the commit goes out before it does
        self.conn.flush()?;
        Ok(())
    }
}

impl Drop for LayerPill {
    fn drop(&mut self) {
        drop(self.app.take());
        let _ = self.queue.flush();
    }
}

struct App {
    registry: RegistryState,
    output: OutputState,
    _compositor: CompositorState,
    shm: Shm,
    layer: LayerSurface,
    pool: SlotPool,
    configured: bool,
    closed: bool,
}

impl App {
    fn draw(&mut self, frame: &Frame) -> Result<()> {
        let (w, h) = (WIDTH * SCALE, HEIGHT * SCALE);
        let (buffer, canvas) = self.pool.create_buffer(w as i32, h as i32, (w * 4) as i32, wl_shm::Format::Argb8888)?;
        paint(canvas, w, h, SCALE as f32, frame);
        let surface = self.layer.wl_surface();
        buffer.attach_to(surface)?;
        surface.damage_buffer(0, 0, w as i32, h as i32);
        surface.commit();
        Ok(())
    }
}

// ---------------------------------------------------------------- sctk glue

impl CompositorHandler for App {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: i32) {}
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.closed = true;
    }
    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface, _: LayerSurfaceConfigure, _: u32) {
        self.configured = true;
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers!(OutputState);
}

delegate_dispatch2!(App);
delegate_registry!(App);
