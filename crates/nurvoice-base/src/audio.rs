//! Audio types shared by the capture backends and the daemon.

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Every recording is stored and transcribed as mono f32 at this rate.
pub const RATE: u32 = 16_000;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub enum Source {
    /// Default (or named) microphone.
    Mic { target: Option<String> },
    /// What a sink (None: the default output) plays, without NurVoice's own
    /// sounds and playback where the system allows it (Linux; Windows 11 for
    /// the default output). The other systems record the output's loopback.
    Desktop { sink: Option<String> },
    /// What one app plays, by `meeting::AudioApp::id`, without the rest of
    /// the desktop. Silence while the app plays nothing or is gone; the
    /// recording picks the app up again when it comes back.
    App { app: String },
    /// A second microphone: the phone next to the PC, whose recording came
    /// in by sync (`device`: its name). Never captured by this machine.
    Phone { device: Option<String> },
}

/// Live handle to a running recording.
#[derive(Clone, Default)]
pub struct Recording {
    pub id: u64,
    /// What the capture delivered and nobody took yet.
    pub samples: Arc<Mutex<Vec<f32>>>,
    /// Samples taken out of `samples` while the capture runs ([`Recording::drain`]);
    /// changed under the lock of `samples`, so the two add up to the length.
    pub drained: Arc<AtomicUsize>,
    /// Peak of the last buffer as f32 bits, for the level meter.
    pub level: Arc<AtomicU32>,
    /// Highest peak since [`Recording::loudest`] was last asked, as f32 bits.
    pub loudest: Arc<AtomicU32>,
}

impl Recording {
    pub fn new(id: u64) -> Self {
        Self { id, ..Default::default() }
    }
    /// Peak of a new buffer, not negative.
    pub fn set_level(&self, peak: f32) {
        self.level.store(peak.to_bits(), Ordering::Relaxed);
        // the bits of floats that are not negative sort like the floats
        self.loudest.fetch_max(peak.to_bits(), Ordering::Relaxed);
    }
    /// The highest peak since the last call.
    pub fn loudest(&self) -> f32 {
        f32::from_bits(self.loudest.swap(0, Ordering::Relaxed))
    }
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }
    pub fn take(&self) -> Vec<f32> {
        self.drain()
    }
    /// Takes what came in since the last call; a long recording goes to
    /// disk this way while it runs.
    pub fn drain(&self) -> Vec<f32> {
        let mut s = self.samples.lock().unwrap();
        let v = std::mem::take(&mut *s);
        self.drained.fetch_add(v.len(), Ordering::Relaxed);
        v
    }
    /// Samples recorded so far, drained ones included.
    pub fn len(&self) -> usize {
        let s = self.samples.lock().unwrap();
        self.drained.load(Ordering::Relaxed) + s.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A pause shorter than this is jitter, not silence to fill.
pub const GAP_MS: u64 = 200;

/// Pads `out` with silence up to where the clock says it should be, before
/// `incoming` new samples are added; `drained` samples of the track were
/// already taken out of `out`. For captures that only get data while their
/// source plays (one app): a pause becomes silence, so the track stays in
/// step with the microphone.
pub fn fill_gap(out: &mut Vec<f32>, drained: usize, elapsed: std::time::Duration, incoming: usize) {
    let due = (elapsed.as_secs_f64() * RATE as f64) as usize;
    let gap = (RATE as u64 * GAP_MS / 1000) as usize;
    if due > drained + out.len() + incoming + gap {
        out.resize(due - drained - incoming, 0.0);
    }
}

/// What happens to the microphone signal before it is stored and transcribed.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Processing {
    pub gain_db: f32,
    pub denoise: bool,
    /// Run the microphone through the system's echo cancellation where there
    /// is one (gespräch); `AudioBackend::echo_cancelled` tells whether it took.
    pub echo_cancel: bool,
}

impl Processing {
    /// Sample rate the capture stream has to deliver.
    pub fn capture_rate(&self) -> u32 {
        if self.denoise { 48_000 } else { RATE }
    }

    pub fn is_identity(&self) -> bool {
        !self.denoise && self.gain_db == 0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_pause_is_filled_by_the_clock() {
        let mut out = vec![0.5; 16_000];
        // one second in, a buffer of 0.1 s: on time, nothing to fill
        fill_gap(&mut out, 0, Duration::from_millis(1100), 1600);
        assert_eq!(out.len(), 16_000);
        // the app played nothing for four seconds
        fill_gap(&mut out, 0, Duration::from_millis(5100), 1600);
        assert_eq!(out.len(), 5100 * 16 - 1600);
        assert_eq!(out[16_000], 0.0);
        assert_eq!(out[15_999], 0.5);
        // jitter below 200 ms is left alone
        let mut out = vec![0.0; 16_000];
        fill_gap(&mut out, 0, Duration::from_millis(1150), 0);
        assert_eq!(out.len(), 16_000);
        // the first second already went to disk: the clock counts it
        let mut out = vec![0.5; 8_000];
        fill_gap(&mut out, 16_000, Duration::from_millis(1600), 1600);
        assert_eq!(out.len(), 8_000);
        fill_gap(&mut out, 16_000, Duration::from_millis(4100), 1600);
        assert_eq!(out.len(), 4100 * 16 - 16_000 - 1600);
    }

    #[test]
    fn drained_samples_still_count() {
        let r = Recording::new(1);
        r.samples.lock().unwrap().extend([0.1; 300]);
        assert_eq!(r.drain().len(), 300);
        r.samples.lock().unwrap().extend([0.1; 20]);
        assert_eq!(r.len(), 320);
        assert_eq!(r.take().len(), 20);
        assert_eq!(r.len(), 320);
    }
}
