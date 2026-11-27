//! Virtual test keyboard "NurVoice selftest kbd <tag>" (tag = first argument, so
//! parallel tests do not grab each other's keyboards), driven line by line on stdin:
//!   down ctrl | up space | sleep 200 | grabbed?   (keys: ctrl alt shift meta capslock space a)
//! "grabbed?" prints "grabbed" or "free" depending on whether another process
//! holds an exclusive grab on the device. A udev rule makes KWin ignore it.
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
    eprintln!("fake-kbd runs on Linux only");
    std::process::exit(1);
}
