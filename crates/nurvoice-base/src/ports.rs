//! What the daemon needs from the operating system. `nurvoice-platform`
//! implements these traits per OS and bundles them as `Platform`.
//!
//! Trait objects rather than generics: the calls are rare, the hot audio path
//! stays inside the backend, and `Service` needs no type parameters.

use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use anyhow::Result;

use crate::audio::{Processing, Recording, Source};
use crate::chord::{Bindings, HotkeyEvent};
use crate::ipc::{HotkeyState, OverlayKind};
use crate::keys::Key;
use crate::overlay;
use crate::sound::Sound;

/// A keyboard the hotkey backend can see; `grab` tells whether the current
/// filter takes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardInfo {
    pub id: String,
    pub name: String,
    pub grab: bool,
}

/// A capture device for the microphone setting.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InputDevice {
    /// Value for `mic` in the config.
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct GpuSample {
    pub util_pct: u32,
    pub mem_used_mb: u64,
    pub mem_free_mb: u64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct GpuInfo {
    pub name: String,
    /// Dedicated memory; 0 for a card that shares the main memory.
    pub vram_total_mb: u64,
    pub vendor: GpuVendor,
}

/// Maker of a graphics card. It decides which transcription child can use
/// it: CUDA only on NVIDIA, Vulkan on AMD and Intel when switched on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Intel,
    #[default]
    Other,
}

impl GpuVendor {
    /// From the PCI vendor id.
    pub fn from_pci(id: u16) -> Self {
        match id {
            0x10de => Self::Nvidia,
            0x1002 | 0x1022 => Self::Amd,
            0x8086 => Self::Intel,
            _ => Self::Other,
        }
    }

    /// From an adapter name such as "AMD Radeon RX 7600" (Windows registry).
    pub fn from_name(name: &str) -> Self {
        let n = name.to_ascii_lowercase();
        if n.contains("nvidia") || n.contains("geforce") || n.contains("quadro") {
            Self::Nvidia
        } else if n.contains("amd") || n.contains("radeon") {
            Self::Amd
        } else if n.contains("intel") {
            Self::Intel
        } else {
            Self::Other
        }
    }
}

/// A state one backend thread writes and the daemon's status reads, with
/// one hook that hears about each change.
pub struct Watch<T>(Arc<Mutex<T>>, Arc<Mutex<Option<OnChange>>>);

/// Whether the hotkeys work, written by the hotkey backend.
pub type HotkeyWatch = Watch<HotkeyState>;
/// How the recording indicator shows, written by the overlay backend.
pub type OverlayWatch = Watch<OverlayKind>;

type OnChange = Arc<dyn Fn() + Send + Sync>;

impl<T> Clone for Watch<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone(), self.1.clone())
    }
}

impl<T: Default> Default for Watch<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> Watch<T> {
    pub fn new(state: T) -> Self {
        Self(Arc::new(Mutex::new(state)), Arc::new(Mutex::new(None)))
    }

    pub fn get(&self) -> T
    where
        T: Clone,
    {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set(&self, state: T)
    where
        T: PartialEq,
    {
        let changed = {
            let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let changed = *s != state;
            *s = state;
            changed
        };
        let hook = self.1.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if changed && let Some(f) = hook {
            f();
        }
    }

    /// Called after each `set` that changed the state, on the thread that set it.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.1.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
    }
}

/// Global hotkeys. Built idle by `native`; `start` begins feeding hotkey
/// events into the channel, and the handle keeps the source alive.
pub trait HotkeySource: Send {
    /// Linux grabs the keyboards here, so it is called last during startup:
    /// a freshly created input device needs a moment until udev grants access.
    fn start(&mut self, tx: Sender<HotkeyEvent>) -> Result<()>;
    /// Keyboards and whether they are taken; only Linux lists any.
    fn list_keyboards(&self) -> Result<Vec<KeyboardInfo>>;
    /// Where the backend reports whether the hotkeys work; ask before `start`.
    fn watch(&self) -> HotkeyWatch;
}

/// Types a paste chord into the focused window.
pub trait Paster: Send {
    /// Presses the keys in order and releases them in reverse. Fails with
    /// `PasteBlocked` when the system would drop the keys for that window.
    fn paste(&mut self, keys: &[Key]) -> Result<()>;
}

/// The focused window does not take synthetic keys from this process (on
/// Windows: it runs with a higher integrity level, such as an elevated program).
/// The text stays in the clipboard; the daemon tells the user to paste by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteBlocked(pub String);

impl std::fmt::Display for PasteBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PasteBlocked {}

pub trait AudioBackend: Send {
    /// Opens a capture stream; samples arrive as 16 kHz mono in the recording.
    fn start(&self, source: Source, proc: Processing) -> Result<Recording>;
    /// Closes the stream; afterwards the recording's samples are final.
    fn stop(&self, rec: &Recording) -> Result<()>;
    fn inputs(&self) -> Result<Vec<InputDevice>>;
    /// Whether the system's echo cancellation runs on this recording
    /// (asked for with `Processing::echo_cancel`).
    fn echo_cancelled(&self, _rec: &Recording) -> bool {
        false
    }
}

pub trait Clipboard: Send {
    fn set_text(&self, text: &str) -> Result<()>;
}

/// The recording indicator; never blocks.
pub trait OverlaySink: Send {
    fn set(&mut self, state: overlay::State);
    /// Where the backend reports how it shows the indicator.
    fn watch(&self) -> OverlayWatch;
}

/// Plays the feedback sounds (`crate::sound`). Never blocks and keeps no
/// output stream open between sounds; overlapping sounds mix. Failures are
/// logged, not returned: a missing speaker must not stop a recording.
pub trait SoundSink: Send + Sync {
    /// `gain` scales the clip (the volume step).
    fn play(&self, sound: Sound, gain: f32);
}

/// One desktop notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Notice<'a> {
    /// The recording it is about: a new notice about it takes the place of
    /// the last one, and a click opens it. None: a click opens the app.
    pub recording: Option<i64>,
    /// Stays until it is clicked, read or replaced; else gone in seconds.
    pub stays: bool,
    pub summary: &'a str,
    pub body: &'a str,
}

/// The user clicked a notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeClick {
    pub recording: Option<i64>,
    /// What the desktop hands out so the app may come to the front
    /// (xdg-activation, or a startup id on X11).
    pub token: Option<String>,
}

/// Called on the backend's thread; must not block.
pub type OnNoticeClick = Arc<dyn Fn(NoticeClick) + Send + Sync>;

/// Desktop notifications; failures are ignored.
pub trait Notifier: Send {
    fn notify(&self, notice: Notice<'_>);
    /// Takes the notice about `recording` away, if one shows.
    fn close(&self, _recording: i64) {}
    /// Who hears about clicks; set once, before the first notice.
    fn on_click(&mut self, _f: OnNoticeClick) {}
}

/// Keeps the screen on, unlocked and the computer awake. Never blocks; the
/// system lets go by itself when the daemon ends in any way.
pub trait KeepAwake: Send {
    fn set(&mut self, on: bool);
}

/// For systems without a backend.
pub struct NeverAwake;

impl KeepAwake for NeverAwake {
    fn set(&mut self, _on: bool) {}
}

/// One utilization sample from the past.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuPast {
    pub age: std::time::Duration,
    pub util_pct: u32,
    /// NurVoice was using the GPU: a high value does not show foreign load.
    pub own: bool,
}

/// Evidence available only when deciding whether to start a queued job.
#[derive(Debug)]
pub enum GpuReading {
    Unmetered,
    /// A current reading, but no driver history. Observe from now on.
    Current(GpuSample),
    /// Utilization samples from the driver, newest first. A single one is only
    /// load to remember, not a history.
    History(GpuSample, Vec<GpuPast>),
    /// A rate counter needs two collections, without blocking the control loop.
    Priming,
    /// A counter baseline expired. Unlike ordinary priming this breaks continuity.
    Stale,
    /// Only this interval was actually measured by the rate counter.
    Counter(GpuSample, std::time::Duration),
}

pub trait GpuProbe: Send {
    /// Current load. `Ok(None)` where nothing can be measured: the queue treats
    /// the GPU as free. An error counts as busy.
    fn sample(&mut self) -> Result<Option<GpuSample>>;
    /// Keep a bounded look-back only for ASR that actually uses the GPU.
    fn start_history(&mut self, _window: std::time::Duration) {}
    /// If background sampling stops, queue polls must still overlap the driver buffer.
    fn poll_limit(&self) -> Option<std::time::Duration> { None }
    fn queue_sample(&mut self) -> Result<GpuReading> {
        Ok(self.sample()?.map_or(GpuReading::Unmetered, GpuReading::Current))
    }
    /// Name and memory of the GPU. Backends connect lazily.
    fn info(&mut self) -> Option<GpuInfo>;
    /// Release the queue connection when no poll is due. A rolling history
    /// sampler has its own connection and lifetime.
    fn release(&mut self) {}
}

/// Autostart and restart of the daemon, for the UI.
pub trait ServiceControl {
    fn active(&self) -> bool;
    fn enabled(&self) -> bool;
    fn set_enabled(&self, on: bool) -> bool;
    fn restart(&self) -> bool;
}

/// What `nurvoice_platform::native` needs from the config.
#[derive(Debug, Clone)]
pub struct Options {
    /// Keyboards to take by name substring; empty means automatic (Linux only).
    pub keyboards: Vec<String>,
    pub bindings: Bindings,
    /// Let go of the keyboards while the user's session is locked or in the
    /// background (Linux; elsewhere the system keeps the hook to the session).
    pub follow_session: bool,
    /// Show the recording indicator.
    pub overlay: bool,
    /// Desktop notifications are on; where no indicator can be drawn, the
    /// start of a recording is announced with one instead.
    pub notify: bool,
    /// Create the paste device; without it schnipsel only go to the clipboard.
    pub paste: bool,
    /// Open a sound output; off: `Platform::sound` drops everything.
    pub sounds: bool,
    /// Output for the sounds by name (PipeWire node); None: the default output.
    pub sound_target: Option<String>,
    /// Output whose sound the echo cancellation removes from the microphone
    /// (the sink a gespräch records); None: the default output.
    pub echo_reference: Option<String>,
}

/// The backends of one operating system.
pub struct Platform {
    pub hotkeys: Box<dyn HotkeySource>,
    /// None when pasting is off or the device could not be created.
    pub paster: Option<Box<dyn Paster>>,
    pub audio: Box<dyn AudioBackend>,
    pub clipboard: Box<dyn Clipboard>,
    pub overlay: Box<dyn OverlaySink>,
    pub notifier: Box<dyn Notifier>,
    pub gpu: Box<dyn GpuProbe>,
    pub sound: Box<dyn SoundSink>,
    pub awake: Box<dyn KeepAwake>,
}
