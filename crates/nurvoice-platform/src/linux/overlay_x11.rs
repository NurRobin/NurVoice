//! The pill as an X11 window, for compositors without layer shell (GNOME's
//! mutter, through XWayland) and for X11 sessions. An override-redirect
//! window: no frame, no taskbar entry, never focused, above normal windows.
//! Its input shape is empty, so clicks reach the window below. The window
//! lives only while the pill is shown; the connection goes with it.

use anyhow::{Context, Result, anyhow};
use nurvoice_base::overlay::{Frame, HEIGHT, MARGIN_BOTTOM, WIDTH, paint};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    AtomEnum, ClipOrdering, ColormapAlloc, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux,
    EventMask, Gcontext, ImageFormat, ImageOrder, PropMode, Screen, StackMode, VisualClass, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::overlay::Pill;

/// Name and class of the window, for tests and window rules.
pub const NAME: &str = "nurvoice-indicator";

/// Whether an X server answers on $DISPLAY.
pub fn reachable() -> bool {
    x11rb::connect(None).is_ok()
}

pub struct X11Pill {
    conn: RustConnection,
    win: Window,
    gc: Gcontext,
    depth: u8,
    scale: u32,
    swap: bool,
    buf: Vec<u8>,
    closed: bool,
}

/// Where on the root window the pill goes: centred above the bottom edge of
/// the primary monitor.
#[derive(Debug, PartialEq)]
struct Area {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
}

fn place(area: &Area, scale: u32) -> (i16, i16) {
    let (w, h) = ((WIDTH * scale) as i32, (HEIGHT * scale) as i32);
    let x = i32::from(area.x) + (i32::from(area.width) - w) / 2;
    let y = i32::from(area.y) + i32::from(area.height) - h - MARGIN_BOTTOM * scale as i32;
    (x as i16, y.max(i32::from(area.y)) as i16)
}

/// Device pixels per logical pixel from `Xft.dpi` (96 is 1).
fn scale_of(resources: &str) -> u32 {
    resources
        .lines()
        .find_map(|l| l.strip_prefix("Xft.dpi:"))
        .and_then(|v| v.trim().parse::<f32>().ok())
        .map_or(1, |dpi| (dpi / 96.0).round().clamp(1.0, 4.0) as u32)
}

impl X11Pill {
    pub fn open() -> Result<Self> {
        let (conn, n) = x11rb::connect(None).context("X11 connection")?;
        let screen = conn.setup().roots.get(n).cloned().ok_or_else(|| anyhow!("no X11 screen {n}"))?;
        let resources = conn
            .get_property(false, screen.root, AtomEnum::RESOURCE_MANAGER, AtomEnum::STRING, 0, 1 << 16)?
            .reply()
            .map(|r| String::from_utf8_lossy(&r.value).into_owned())
            .unwrap_or_default();
        let scale = scale_of(&resources);
        let (w, h) = ((WIDTH * scale) as u16, (HEIGHT * scale) as u16);
        let (x, y) = place(&monitor(&conn, &screen), scale);

        // a compositing manager blends the pill's soft edges; without one it
        // stays a plain rectangle, which its square corners allow
        let argb = composited(&conn, n).then(|| argb_visual(&screen)).flatten();
        let (depth, visual, colormap) = match argb {
            Some(v) => {
                let cm = conn.generate_id()?;
                conn.create_colormap(ColormapAlloc::NONE, cm, screen.root, v)?;
                (32, v, cm)
            }
            None => (screen.root_depth, screen.root_visual, screen.default_colormap),
        };
        let win = conn.generate_id()?;
        let aux = CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(0)
            .border_pixel(0)
            .colormap(colormap)
            .event_mask(EventMask::STRUCTURE_NOTIFY);
        conn.create_window(depth, win, screen.root, x, y, w, h, 0, WindowClass::INPUT_OUTPUT, visual, &aux)?;
        conn.change_property8(PropMode::REPLACE, win, AtomEnum::WM_NAME, AtomEnum::STRING, NAME.as_bytes())?;
        let class = format!("{NAME}\0NurVoice\0");
        conn.change_property8(PropMode::REPLACE, win, AtomEnum::WM_CLASS, AtomEnum::STRING, class.as_bytes())?;
        let atom = |name: &str| -> Result<u32> { Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom) };
        let (kind, notification) = (atom("_NET_WM_WINDOW_TYPE")?, atom("_NET_WM_WINDOW_TYPE_NOTIFICATION")?);
        conn.change_property32(PropMode::REPLACE, win, kind, AtomEnum::ATOM, &[notification])?;
        if conn.extension_information(shape::X11_EXTENSION_NAME)?.is_some() {
            // clicks go through to the window below
            conn.shape_rectangles(shape::SO::SET, shape::SK::INPUT, ClipOrdering::UNSORTED, win, 0, 0, &[])?;
        }
        let gc = conn.generate_id()?;
        conn.create_gc(gc, win, &CreateGCAux::new())?;
        conn.map_window(win)?;
        conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))?;
        conn.flush()?;
        let swap = conn.setup().image_byte_order != ImageOrder::LSB_FIRST;
        let buf = vec![0; (w as usize) * (h as usize) * 4];
        Ok(Self { conn, win, gc, depth, scale, swap, buf, closed: false })
    }
}

/// The primary monitor (RandR 1.5), else the first one, else the whole screen.
fn monitor(conn: &RustConnection, screen: &Screen) -> Area {
    let whole = Area { x: 0, y: 0, width: screen.width_in_pixels, height: screen.height_in_pixels };
    let Ok(Some(_)) = conn.extension_information(x11rb::protocol::randr::X11_EXTENSION_NAME) else { return whole };
    let Ok(reply) = conn.randr_get_monitors(screen.root, true).map_err(anyhow::Error::from).and_then(|c| Ok(c.reply()?)) else {
        return whole;
    };
    let m = reply.monitors.iter().find(|m| m.primary).or(reply.monitors.first());
    m.map_or(whole, |m| Area { x: m.x, y: m.y, width: m.width, height: m.height })
}

/// Whether a compositing manager runs on screen `n`.
fn composited(conn: &RustConnection, n: usize) -> bool {
    let name = format!("_NET_WM_CM_S{n}");
    let Ok(Ok(atom)) = conn.intern_atom(false, name.as_bytes()).map(|c| c.reply()) else { return false };
    conn.get_selection_owner(atom.atom).ok().and_then(|c| c.reply().ok()).is_some_and(|r| r.owner != x11rb::NONE)
}

/// A 32-bit TrueColor visual, whose alpha a compositing manager honours.
fn argb_visual(screen: &Screen) -> Option<u32> {
    screen
        .allowed_depths
        .iter()
        .filter(|d| d.depth == 32)
        .flat_map(|d| d.visuals.iter())
        .find(|v| v.class == VisualClass::TRUE_COLOR)
        .map(|v| v.visual_id)
}

impl Pill for X11Pill {
    fn pump(&mut self) -> Result<bool> {
        while let Some(ev) = self.conn.poll_for_event()? {
            if let Event::DestroyNotify(_) = ev {
                self.closed = true;
            }
        }
        Ok(!self.closed)
    }

    fn ready(&self) -> bool {
        true
    }

    fn draw(&mut self, frame: &Frame) -> Result<()> {
        let (w, h) = (WIDTH * self.scale, HEIGHT * self.scale);
        paint(&mut self.buf, w, h, self.scale as f32, frame);
        if self.swap {
            self.buf.as_chunks_mut::<4>().0.iter_mut().for_each(|px| px.reverse());
        }
        // in slices of rows that fit one request
        let row = (w * 4) as usize;
        let rows = ((self.conn.maximum_request_bytes().saturating_sub(64)) / row).clamp(1, h as usize);
        for (i, chunk) in self.buf.chunks(rows * row).enumerate() {
            let n = (chunk.len() / row) as u16;
            let y = (i * rows) as i16;
            self.conn.put_image(ImageFormat::Z_PIXMAP, self.win, self.gc, w as u16, n, 0, y, 0, self.depth, chunk)?;
        }
        self.conn.flush()?;
        Ok(())
    }
}

impl Drop for X11Pill {
    fn drop(&mut self) {
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pill_sits_centred_above_the_bottom_of_the_monitor() {
        let area = Area { x: 1920, y: 0, width: 1280, height: 1024 };
        let (x, y) = place(&area, 1);
        assert_eq!(x, 1920 + (1280 - WIDTH as i16) / 2);
        assert_eq!(y, 1024 - HEIGHT as i16 - MARGIN_BOTTOM as i16);
        let (_, y2) = place(&area, 2);
        assert_eq!(y2, 1024 - 2 * (HEIGHT as i16 + MARGIN_BOTTOM as i16));
        // a screen too small for the margin keeps the pill on it
        assert_eq!(place(&Area { x: 0, y: 0, width: 200, height: 40 }, 1).1, 0);
    }

    #[test]
    fn the_scale_follows_xft_dpi() {
        assert_eq!(scale_of(""), 1);
        assert_eq!(scale_of("Xft.antialias:\t1\nXft.dpi:\t96\n"), 1);
        assert_eq!(scale_of("Xft.dpi:\t192\n"), 2);
        assert_eq!(scale_of("Xft.dpi:\t120\n"), 1);
        assert_eq!(scale_of("Xft.dpi:\t144\n"), 2);
        assert_eq!(scale_of("Xft.dpi: lots\n"), 1);
    }
}
