//! The app's window in front of the others, asked for by a click on a
//! notification, and whether it has the focus.

use std::cell::Cell;

use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::winit::window::{UserAttentionType, Window};
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::ComponentHandle;

use crate::AppWindow;

thread_local!(static AKTIV: Cell<bool> = const { Cell::new(false) });

/// Whether the window has the keyboard focus.
pub fn aktiv() -> bool {
    AKTIV.get()
}

/// Follows the focus; `bekommen` runs each time the window gets it.
pub fn beobachten(ui: &AppWindow, bekommen: impl Fn() + 'static) {
    ui.window().on_winit_window_event(move |_, e| {
        if let WindowEvent::Focused(an) = e {
            AKTIV.set(*an);
            if *an {
                bekommen();
            }
        }
        EventResult::Propagate
    });
}

/// Brings the window to the front, out of the task bar and from another
/// workspace. Wayland leaves that to the compositor, which wants `token`;
/// without one the window asks for attention.
pub fn nach_vorn(ui: &AppWindow, token: Option<&str>) {
    ui.window().with_winit_window(|w: &Window| {
        w.set_minimized(false);
        w.focus_window();
        #[cfg(target_os = "linux")]
        if let Some(t) = token {
            match wayland::aktivieren(w, t) {
                Ok(true) => return,
                // X11: focus_window did it
                Ok(false) => {}
                Err(e) => eprintln!("window not raised: {e}"),
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = token;
        if !w.has_focus() {
            w.request_user_attention(Some(UserAttentionType::Informational));
        }
    });
}

/// winit takes an activation token only for a new window, so the one that is
/// there is activated here, over winit's own connection.
#[cfg(target_os = "linux")]
mod wayland {
    use std::error::Error;

    use slint::winit_030::winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
    use slint::winit_030::winit::window::Window;
    use wayland_backend::client::{Backend, ObjectId};
    use wayland_client::globals::{GlobalListContents, registry_queue_init};
    use wayland_client::protocol::{wl_registry::WlRegistry, wl_surface::WlSurface};
    use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop};
    use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;

    struct Nichts;

    impl Dispatch<WlRegistry, GlobalListContents> for Nichts {
        fn event(
            _: &mut Self, _: &WlRegistry, _: <WlRegistry as Proxy>::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>,
        ) {
        }
    }
    delegate_noop!(Nichts: XdgActivationV1);

    /// False on X11.
    pub fn aktivieren(w: &Window, token: &str) -> Result<bool, Box<dyn Error>> {
        let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(surface)) =
            (w.display_handle()?.as_raw(), w.window_handle()?.as_raw())
        else {
            return Ok(false);
        };
        // SAFETY: both pointers belong to `w`, which outlives this call; the
        // foreign backend does not close the display when it is dropped
        let conn = Connection::from_backend(unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) });
        let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.surface.as_ptr().cast())? };
        let surface = WlSurface::from_id(&conn, id)?;
        let (globals, queue) = registry_queue_init::<Nichts>(&conn)?;
        let activation: XdgActivationV1 = globals.bind(&queue.handle(), 1..=1, ())?;
        activation.activate(token.to_string(), &surface);
        activation.destroy();
        conn.flush()?;
        Ok(true)
    }
}
