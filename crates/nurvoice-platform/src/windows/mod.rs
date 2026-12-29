//! Windows backends: keyboard hook, paste, recording indicator,
//! capture (`crate::cpal_audio`), clipboard (`crate::clipboard`),
//! toasts, GPU load and the end-of-session window, put together by `native`.
//!
//! This module is compiled on every system: the tables and state logic
//! (`keymap`, `hook_logic`, `paste_logic`, `overlay_logic`) have no FFI, so
//! their tests run on Linux too. Only the modules marked `cfg(windows)` call
//! the Windows API.

#[cfg(windows)]
pub use crate::unsupported::list_keyboards;

pub mod hook_logic;
pub mod keymap;
pub mod meeting_logic;
pub mod overlay_logic;
pub mod paste_logic;

/// Low-level keyboard hook (`HotkeySource`).
#[cfg(windows)]
pub mod hotkeys;
/// Layered window for the recording indicator (`OverlaySink`).
#[cfg(windows)]
pub mod overlay;
/// `SendInput` paste (`Paster`).
#[cfg(windows)]
pub mod paste;

#[cfg(windows)]
pub use nurvoice_gpu::windows as gpu;
/// One app and the echo-cancelled microphone for a gespräch (WASAPI).
#[cfg(windows)]
pub mod meeting_audio;
#[cfg(windows)]
pub mod notify;
#[cfg(windows)]
mod shutdown;
/// The symbol in the notification area (`crate::tray`).
#[cfg(windows)]
pub mod tray;
#[cfg(windows)]
pub use shutdown::{ShutdownSignals, block_shutdown_signals};

/// The Windows backends for one daemon run.
#[cfg(windows)]
pub fn native(opts: &nurvoice_base::ports::Options) -> anyhow::Result<nurvoice_base::ports::Platform> {
    use nurvoice_base::ports::{Paster, Platform};
    let paster: Option<Box<dyn Paster>> = opts.paste.then(|| Box::new(paste::SendInputPaster) as Box<dyn Paster>);
    Ok(Platform {
        hotkeys: Box::new(hotkeys::Hook::new(opts.bindings)),
        paster,
        audio: Box::new(crate::cpal_audio::CpalAudio::new()),
        clipboard: crate::clipboard::system(),
        overlay: Box::new(overlay::Overlay::spawn(opts.overlay)?),
        notifier: Box::new(notify::Toast::new()),
        gpu: Box::new(gpu::WinGpu::default()),
        sound: if opts.sounds {
            crate::sound::player(opts.sound_target.as_deref())
        } else {
            Box::new(nurvoice_base::sound::Silent)
        },
        awake: Box::new(nurvoice_base::ports::NeverAwake),
    })
}
