//! Linux backends, the reference: evdev grab with a uinput mirror, a uinput
//! paste keyboard, PipeWire capture, a layer-shell overlay (an X11 window
//! without layer shell), notify-send and NVML. The clipboard is
//! `crate::clipboard`.

pub mod aec;
pub mod apps;
pub mod audio;
pub mod awake;
pub mod desktop;
pub use nurvoice_gpu::linux as gpu;
pub mod hotkeys;
pub mod notices;
pub mod overlay;
pub mod overlay_x11;
pub mod session;
pub mod tray;
pub mod uinput;
pub mod watchdog;

use std::sync::mpsc::Sender;
use std::thread;

use anyhow::{Context, Result};
use nix::sys::signal::{SigSet, Signal};
use nurvoice_base::chord::{Bindings, HotkeyEvent};
use nurvoice_base::keys::Key;
use nurvoice_base::ports::{HotkeySource, HotkeyWatch, KeyboardInfo, Options, Paster, Platform, SoundSink};
use nurvoice_base::sound::Silent;

/// Starts the capture thread, the overlay thread and the paste device. The
/// keyboard grab begins with `HotkeySource::start`, after the paste device
/// exists, so the grab already sees it and skips it.
pub fn native(opts: &Options) -> Result<Platform> {
    let audio = audio::Audio::spawn_with(opts.echo_reference.clone())?;
    let overlay = overlay::Overlay::spawn(opts.overlay, opts.notify)?;
    let tally = hotkeys::Tally::new(HotkeyWatch::default());
    // without access to /dev/uinput the device comes at the first paste
    // after access was granted (nurvoice-keyboard-access), without a restart
    let paster: Option<Box<dyn Paster>> = opts.paste.then(|| {
        let dev = uinput::Mirror::paster()
            .inspect_err(|e| {
                log::warn!("paste device: {e}; schnipsel only go to the clipboard until it can be made");
                tally.uinput_failed(e);
            })
            .ok();
        Box::new(LayoutPaster { dev, printed: None }) as Box<dyn Paster>
    });
    Ok(Platform {
        hotkeys: Box::new(Grab { filter: opts.keyboards.clone(), bindings: opts.bindings, tally, follow_session: opts.follow_session }),
        paster,
        audio: Box::new(audio),
        clipboard: crate::clipboard::system(),
        overlay: Box::new(overlay),
        notifier: Box::new(notices::Notices::new(None)),
        gpu: Box::new(gpu::GpuWatch::default()),
        sound: sound(opts),
        awake: Box::new(awake::Awake::new(None)),
    })
}

/// The sound output; with sounds off no PipeWire connection is made for it.
fn sound(opts: &Options) -> Box<dyn SoundSink> {
    if opts.sounds { crate::sound::player(opts.sound_target.as_deref()) } else { Box::new(Silent) }
}

/// The paste keyboard, with the paste chord moved to the keys of the active
/// layout (`keylabels::paste_for_layout`). The layout is read at the first
/// paste, not at startup, and kept until the daemon restarts.
struct LayoutPaster {
    dev: Option<uinput::Mirror>,
    printed: Option<Vec<(Key, String)>>,
}

impl Paster for LayoutPaster {
    fn paste(&mut self, keys: &[Key]) -> Result<()> {
        if self.dev.is_none() {
            let dev = uinput::Mirror::paster().map_err(|e| {
                log::warn!("paste device: {e}");
                nurvoice_base::ports::PasteBlocked(nurvoice_base::i18n::tr("No access to /dev/uinput.").into())
            })?;
            // the new device shows up in /dev/input; the grab skips it by name
            self.dev = Some(dev);
        }
        let printed = self.printed.get_or_insert_with(crate::keylabels::printed_keys);
        let keys = crate::keylabels::paste_for_layout(keys, printed);
        self.dev.as_mut().expect("made above").paste(&keys)
    }
}

/// The running grab. Its threads are detached; the kernel releases every
/// grabbed keyboard when the process ends.
struct Grab {
    filter: hotkeys::Filter,
    bindings: Bindings,
    tally: hotkeys::Tally,
    follow_session: bool,
}

impl HotkeySource for Grab {
    fn start(&mut self, tx: Sender<HotkeyEvent>) -> Result<()> {
        hotkeys::spawn(tx, self.filter.clone(), self.bindings, self.tally.clone(), self.follow_session).map(drop).context("keyboard grab")
    }

    fn list_keyboards(&self) -> Result<Vec<KeyboardInfo>> {
        list_keyboards(&self.filter)
    }

    fn watch(&self) -> HotkeyWatch {
        self.tally.watch()
    }
}

/// Keyboards under /dev/input and whether `filter` would grab them; grabs nothing.
pub fn list_keyboards(filter: &[String]) -> Result<Vec<KeyboardInfo>> {
    Ok(hotkeys::list(&filter.to_vec())?
        .into_iter()
        .map(|(path, name, grab)| KeyboardInfo { id: path.display().to_string(), name, grab })
        .collect())
}

/// SIGTERM and SIGINT, blocked in every thread so that one thread can wait
/// for them and the control loop can save recordings in progress.
pub struct ShutdownSignals(SigSet);

/// Must run before any thread exists: threads inherit the signal mask.
pub fn block_shutdown_signals() -> Result<ShutdownSignals> {
    let mut sigs = SigSet::empty();
    sigs.add(Signal::SIGTERM);
    sigs.add(Signal::SIGINT);
    sigs.thread_block()?;
    Ok(ShutdownSignals(sigs))
}

impl ShutdownSignals {
    /// Calls `f` from a thread named "signals" when a shutdown signal arrives.
    pub fn on_signal(self, f: impl FnOnce() + Send + 'static) -> Result<()> {
        thread::Builder::new().name("signals".into()).spawn(move || {
            if let Ok(sig) = self.0.wait() {
                log::info!("{sig:?}, shutting down");
                f();
            }
        })?;
        Ok(())
    }
}
