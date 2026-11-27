//! Playback of the feedback sounds (`nurvoice_base::sound`) for the daemon
//! and the app, and of recordings for the app (`play`): PipeWire on Linux,
//! cpal (WASAPI, CoreAudio) elsewhere.
//!
//! Each sound opens its own short stream that closes once the sound has
//! played, so between sounds no output stream exists and nothing wakes up.
//! A recording gets a thread and stream of its own that end with it.

use nurvoice_base::ports::SoundSink;
#[cfg(not(any(windows, target_os = "macos")))]
use nurvoice_base::sound::Silent;

#[cfg(target_os = "linux")]
mod pw;
#[cfg(any(windows, target_os = "macos"))]
mod cpal_out;

/// The sound output of this system. `target` names an output (a PipeWire
/// node; tests point it at a null sink), None means the default output. If
/// no output can be opened, sounds are dropped with a warning.
pub fn player(target: Option<&str>) -> Box<dyn SoundSink> {
    // cpal opens its output lazily: nothing to fail here
    #[cfg(any(windows, target_os = "macos"))]
    return Box::new(cpal_out::CpalSound::new(target.map(str::to_owned)));
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        #[cfg(target_os = "linux")]
        let p = pw::PwSound::spawn(target.map(str::to_owned)).map(|p| Box::new(p) as Box<dyn SoundSink>);
        #[cfg(not(target_os = "linux"))]
        let p: anyhow::Result<Box<dyn SoundSink>> = {
            let _ = target;
            Err(anyhow::anyhow!("no sound output on this system"))
        };
        p.unwrap_or_else(|e| {
            log::warn!("sound output: {e:#}; playing no sounds");
            Box::new(Silent)
        })
    }
}

/// Hands out the next mono samples of a recording into the buffer and
/// returns how many it wrote; 0 ends the playback. Called by the output as
/// it needs data, so a long recording is never decoded whole.
pub type Pull = Box<dyn FnMut(&mut [f32]) -> usize + Send>;

/// A recording on the speakers. It plays to its end; `stop` or dropping the
/// handle cuts it off.
pub struct Playback {
    stop: Option<Box<dyn FnOnce() + Send>>,
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Playback {
    pub fn stop(mut self) {
        self.cut();
    }

    /// The output has played everything (or failed).
    pub fn finished(&self) -> bool {
        self.done.load(std::sync::atomic::Ordering::Acquire)
    }

    fn cut(&mut self) {
        if let Some(f) = self.stop.take() {
            f();
        }
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.cut();
    }
}

/// Plays mono samples at `rate` from `pull` on `target` (an output by name)
/// or the default output.
pub fn play(pull: Pull, rate: u32, target: Option<&str>) -> anyhow::Result<Playback> {
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    #[cfg(target_os = "linux")]
    let stop = pw::play(pull, rate, target.map(str::to_owned), done.clone())?;
    #[cfg(any(windows, target_os = "macos"))]
    let stop = cpal_out::play(pull, rate, target.map(str::to_owned), done.clone())?;
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    let stop: Box<dyn FnOnce() + Send> = {
        let _ = (pull, rate, target);
        anyhow::bail!("no sound output on this system")
    };
    Ok(Playback { stop: Some(stop), done })
}
