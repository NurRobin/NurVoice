//! Operating-system backends for the ports in `nurvoice_base::ports`.
//!
//! `native` builds the `Platform` bundle for the running OS. Linux is the
//! reference implementation, Windows has its own backends, and macOS is a
//! stub whose ports report "unsupported" until its backends exist.
//!
//! The daemon's backends sit behind the feature `backends` (default). The UI
//! turns it off and uses `service` (start, stop, autostart of the daemon) and,
//! with the feature `keylabels`, the key labels of the active layout.

#[cfg(feature = "keylabels")]
pub mod keylabels;
pub mod autostart;
pub mod locale;
/// Graphics cards from sysfs (vendor, name, VRAM), without a driver library.
#[cfg(target_os = "linux")]
pub mod drm;
pub mod logfile;
pub mod proxy;
pub mod service;
/// Registry access for autostart and the GPU name (Windows).
#[cfg(windows)]
pub mod winreg;

/// Restricts where this process loads DLLs from at run time to its own
/// folder and System32: a DLL someone put into the working directory or a
/// folder on PATH is never picked up by a later `LoadLibrary`. Call first
/// thing in `main` (Windows; a no-op elsewhere).
pub fn harden_dll_search() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::LibraryLoader::{
            LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
        };
        // SAFETY: plain flags, no pointers
        if unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32) } == 0 {
            eprintln!("DLL search path: {}", std::io::Error::last_os_error());
        }
    }
}

#[cfg(all(target_os = "linux", feature = "backends"))]
pub mod linux;
#[cfg(all(target_os = "linux", feature = "backends"))]
use linux as imp;

#[cfg(all(any(windows, target_os = "macos"), feature = "backends"))]
mod unsupported;

/// Device choice for backends that list devices themselves (cpal).
#[cfg(any(feature = "backends", feature = "sound"))]
pub mod device_pick;
/// Feedback sounds for the daemon and the app.
#[cfg(feature = "sound")]
pub mod sound;
/// Capture through cpal: WASAPI on Windows, CoreAudio on macOS.
#[cfg(all(any(windows, target_os = "macos"), feature = "backends"))]
pub mod cpal_audio;
/// The clipboard: wl-copy or arboard (X11) on Linux, arboard elsewhere.
#[cfg(feature = "clipboard")]
pub mod clipboard;
/// Windows GPU counters, toast id and session end, as plain logic.
#[cfg(feature = "backends")]
pub mod gpu_select;
#[cfg(feature = "backends")]
pub mod session_end;
#[cfg(feature = "backends")]
pub mod toast;
/// The daemon's symbol in the notification area or system tray.
#[cfg(feature = "backends")]
pub mod tray;

// On every system, so the FFI-free logic of the Windows backends is tested
// on Linux too; the FFI modules inside are cfg(windows).
#[cfg(feature = "backends")]
pub mod windows;
#[cfg(all(windows, feature = "backends"))]
use windows as imp;

#[cfg(all(target_os = "macos", feature = "backends"))]
pub mod macos;
#[cfg(all(target_os = "macos", feature = "backends"))]
use macos as imp;

/// Whether the NVIDIA driver is installed and loaded, checked without loading
/// any of its libraries: it decides whether the CUDA build of the
/// transcription child can run.
pub fn nvidia_driver() -> bool {
    #[cfg(target_os = "linux")]
    return std::path::Path::new("/proc/driver/nvidia/version").exists();
    #[cfg(windows)]
    return std::env::var_os("SystemRoot")
        .is_some_and(|r| std::path::Path::new(&r).join("System32").join("nvcuda.dll").exists());
    #[cfg(not(any(target_os = "linux", windows)))]
    return false;
}

/// Whether this process may write /dev/uinput, which the paste keyboard and
/// the mirrors of grabbed keyboards need (Linux); None on other systems.
#[cfg(feature = "backends")]
pub fn uinput_writable() -> Option<bool> {
    #[cfg(target_os = "linux")]
    return Some(unsafe { libc::access(c"/dev/uinput".as_ptr(), libc::W_OK) } == 0);
    #[cfg(not(target_os = "linux"))]
    return None;
}

/// Whether the default output is a loudspeaker (true) or headphones or a
/// headset (false); None where the system does not tell. Asks the sound
/// server and may take a moment, so not for the control loop.
#[cfg(feature = "backends")]
pub fn output_is_speaker() -> Option<bool> {
    #[cfg(target_os = "linux")]
    return linux::apps::output_is_speaker();
    #[cfg(windows)]
    return windows::meeting_audio::output_is_speaker();
    #[cfg(not(any(target_os = "linux", windows)))]
    return None;
}

/// Whether a gespräch can record a single app here: Linux (PipeWire) and
/// Windows 11; elsewhere only the whole desktop.
#[cfg(feature = "backends")]
pub fn app_capture() -> bool {
    #[cfg(target_os = "linux")]
    return true;
    #[cfg(windows)]
    return windows::meeting_audio::app_capture();
    #[cfg(not(any(target_os = "linux", windows)))]
    return false;
}

/// Apps that play sound right now, for `Source::App`; empty where
/// `app_capture` is false. Asks the sound server, so not for the control loop.
#[cfg(feature = "backends")]
pub fn audio_apps() -> anyhow::Result<Vec<nurvoice_base::meeting::AudioApp>> {
    #[cfg(target_os = "linux")]
    return linux::apps::list();
    #[cfg(windows)]
    return windows::meeting_audio::apps();
    #[cfg(not(any(target_os = "linux", windows)))]
    return Ok(Vec::new());
}

/// `native(&opts)`: the backends for this OS; hotkeys start with `HotkeySource::start`.
/// `list_keyboards(filter)`: what the grab would take, without grabbing.
/// `block_shutdown_signals()`: call first in `main`, before any thread starts;
/// `ShutdownSignals::on_signal` later runs a callback on SIGTERM/SIGINT.
#[cfg(feature = "backends")]
pub use imp::{ShutdownSignals, block_shutdown_signals, list_keyboards, native};
