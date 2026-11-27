//! Test helper for the recording pill in a nested KWin (tests/pill-check.sh):
//!
//!   pill-probe window          fullscreen window that prints what it receives:
//!                              `configure W H`, `keyboard enter|leave`,
//!                              `key CODE pressed|released`, `button X Y pressed|released`
//!   pill-probe click X Y       left click at (X, Y) through KWin's fake input
//!   pill-probe key CODE        presses and releases an evdev key code the same way
//!
//! The window shows whether the pill takes the keyboard focus or catches clicks.

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["window"] => linux::window(),
        ["click", x, y] => linux::inject(linux::Input::Click(x.parse()?, y.parse()?)),
        ["key", code] => linux::inject(linux::Input::Key(code.parse()?)),
        _ => anyhow::bail!("usage: pill-probe window | click X Y | key CODE"),
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
mod linux {
    use std::io::Write;

    use anyhow::{Result, anyhow};
    use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
    use smithay_client_toolkit::output::{OutputHandler, OutputState};
    use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
    use smithay_client_toolkit::seat::pointer::{PointerEvent, PointerEventKind, PointerHandler};
    use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
    use smithay_client_toolkit::shell::WaylandSurface;
    use smithay_client_toolkit::shell::xdg::XdgShell;
    use smithay_client_toolkit::shell::xdg::window::{Window, WindowConfigure, WindowDecorations, WindowHandler};
    use smithay_client_toolkit::shm::slot::SlotPool;
    use smithay_client_toolkit::shm::{Shm, ShmHandler};
    use smithay_client_toolkit::{delegate_dispatch2, delegate_registry, registry_handlers};
    use wayland_client::globals::{GlobalListContents, registry_queue_init};
    use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_surface};
    use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
    use wayland_protocols_plasma::fake_input::client::org_kde_kwin_fake_input::OrgKdeKwinFakeInput;

    fn say(line: String) {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }

    // ------------------------------------------------------------ window

    pub fn window() -> Result<()> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init(&conn)?;
        let qh = queue.handle();
        let compositor = CompositorState::bind(&globals, &qh).map_err(|e| anyhow!("wl_compositor: {e}"))?;
        let xdg = XdgShell::bind(&globals, &qh).map_err(|e| anyhow!("xdg_wm_base: {e}"))?;
        let shm = Shm::bind(&globals, &qh).map_err(|e| anyhow!("wl_shm: {e}"))?;
        let surface = compositor.create_surface(&qh);
        let window = xdg.create_window(surface, WindowDecorations::None, &qh);
        window.set_title("pill-probe");
        window.set_app_id("pill-probe");
        window.set_fullscreen(None);
        window.commit();
        let mut app = Probe {
            registry: RegistryState::new(&globals),
            seat: SeatState::new(&globals, &qh),
            output: OutputState::new(&globals, &qh),
            pool: SlotPool::new(800 * 600 * 4, &shm)?,
            shm,
            window,
            keyboard: None,
            pointer: None,
        };
        say("ready".into());
        loop {
            queue.blocking_dispatch(&mut app)?;
        }
    }

    struct Probe {
        registry: RegistryState,
        seat: SeatState,
        output: OutputState,
        shm: Shm,
        pool: SlotPool,
        window: Window,
        keyboard: Option<wl_keyboard::WlKeyboard>,
        pointer: Option<wl_pointer::WlPointer>,
    }

    impl Probe {
        fn paint(&mut self, w: u32, h: u32) -> Result<()> {
            let (buffer, canvas) =
                self.pool.create_buffer(w as i32, h as i32, (w * 4) as i32, wl_shm::Format::Argb8888)?;
            // a light grey-blue page, so the dark pill stands out in screenshots
            for px in canvas.chunks_exact_mut(4) {
                px.copy_from_slice(&[0xd8, 0xc8, 0xb0, 0xff]);
            }
            let surface = self.window.wl_surface();
            buffer.attach_to(surface)?;
            surface.damage_buffer(0, 0, w as i32, h as i32);
            surface.commit();
            Ok(())
        }
    }

    impl WindowHandler for Probe {
        fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
            std::process::exit(0);
        }
        fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window, c: WindowConfigure, _: u32) {
            let w = c.new_size.0.map_or(800, |v| v.get());
            let h = c.new_size.1.map_or(600, |v| v.get());
            say(format!("configure {w} {h}"));
            if let Err(e) = self.paint(w, h) {
                say(format!("paint failed: {e:#}"));
            }
        }
    }

    impl SeatHandler for Probe {
        fn seat_state(&mut self) -> &mut SeatState {
            &mut self.seat
        }
        fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
        fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, cap: Capability) {
            if cap == Capability::Keyboard && self.keyboard.is_none() {
                self.keyboard = Some(seat.get_keyboard(qh, ()));
            }
            if cap == Capability::Pointer && self.pointer.is_none() {
                self.pointer = self.seat.get_pointer(qh, &seat).ok();
            }
        }
        fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, _: Capability) {}
        fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    }

    impl Dispatch<wl_keyboard::WlKeyboard, ()> for Probe {
        fn event(
            _: &mut Self,
            _: &wl_keyboard::WlKeyboard,
            event: wl_keyboard::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                wl_keyboard::Event::Enter { .. } => say("keyboard enter".into()),
                wl_keyboard::Event::Leave { .. } => say("keyboard leave".into()),
                wl_keyboard::Event::Key { key, state, .. } => {
                    let s = if state == WEnum::Value(wl_keyboard::KeyState::Pressed) { "pressed" } else { "released" };
                    say(format!("key {key} {s}"));
                }
                _ => {}
            }
        }
    }

    impl PointerHandler for Probe {
        fn pointer_frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_pointer::WlPointer, events: &[PointerEvent]) {
            for e in events {
                let (x, y) = (e.position.0.round(), e.position.1.round());
                match e.kind {
                    PointerEventKind::Press { .. } => say(format!("button {x} {y} pressed")),
                    PointerEventKind::Release { .. } => say(format!("button {x} {y} released")),
                    _ => {}
                }
            }
        }
    }

    impl CompositorHandler for Probe {
        fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: i32) {}
        fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
        fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
        fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
        fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    }

    impl OutputHandler for Probe {
        fn output_state(&mut self) -> &mut OutputState {
            &mut self.output
        }
        fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
        fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
        fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    }

    impl ShmHandler for Probe {
        fn shm_state(&mut self) -> &mut Shm {
            &mut self.shm
        }
    }

    impl ProvidesRegistryState for Probe {
        fn registry(&mut self) -> &mut RegistryState {
            &mut self.registry
        }
        registry_handlers!(OutputState, SeatState);
    }

    delegate_dispatch2!(Probe);
    delegate_registry!(Probe);

    // ------------------------------------------------------------ fake input

    pub enum Input {
        Click(f64, f64),
        Key(u32),
    }

    struct Injector;

    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Injector {
        fn event(
            _: &mut Self,
            _: &wl_registry::WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<OrgKdeKwinFakeInput, ()> for Injector {
        fn event(
            _: &mut Self,
            _: &OrgKdeKwinFakeInput,
            _: <OrgKdeKwinFakeInput as wayland_client::Proxy>::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    pub fn inject(input: Input) -> Result<()> {
        const BTN_LEFT: u32 = 0x110;
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<Injector>(&conn)?;
        let qh = queue.handle();
        let fake: OrgKdeKwinFakeInput = globals.bind(&qh, 4..=5, ()).map_err(|e| anyhow!("org_kde_kwin_fake_input: {e}"))?;
        fake.authenticate("pill-probe".into(), "NurVoice pill test".into());
        match input {
            Input::Click(x, y) => {
                fake.pointer_motion_absolute(x, y);
                queue.roundtrip(&mut Injector)?;
                fake.button(BTN_LEFT, 1);
                fake.button(BTN_LEFT, 0);
            }
            Input::Key(code) => {
                fake.keyboard_key(code, 1);
                fake.keyboard_key(code, 0);
            }
        }
        queue.roundtrip(&mut Injector)?;
        Ok(())
    }
}
