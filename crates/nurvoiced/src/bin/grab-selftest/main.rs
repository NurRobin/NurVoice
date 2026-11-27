//! Self-test for the keyboard grab without touching a real keyboard.
//!
//! Creates a fake USB keyboard via uinput, lets a child process grab only that
//! device, types chords on it and checks (a) what the mirror forwards, (b) which
//! hotkeys fire, and (c) that kill -9 of the child frees the device at once.
//! The mirror's events reach the focused app; only modifiers are forwarded, so
//! nothing gets typed.
//!
//! Usage: grab-selftest            (runs the test)
//!        grab-selftest probe NAME (internal: child that grabs devices matching NAME)
//!
//! Linux only (uinput/evdev); elsewhere the binary just says so.

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("grab-selftest runs on Linux only");
    std::process::exit(1);
}
