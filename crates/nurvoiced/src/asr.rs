//! Transcription types. The engines run in the `nurvoice-asr` child process
//! (asr_process.rs); nurvoiced itself links none of them.

use std::path::Path;

use anyhow::{Context, Result, anyhow};

pub use nurvoice_base::asr_proto::{Aborted, AsrParams, Caps, Segment, Transcript};

/// Read a WAV file and return 16 kHz mono f32 samples.
pub fn read_wav_16k_mono(path: &Path) -> Result<Vec<f32>> {
    let mut r = hound::WavReader::open(path).with_context(|| format!("open {}", path.display()))?;
    let spec = r.spec();
    let raw: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => r.samples::<f32>().collect::<Result<_, _>>()?,
        hound::SampleFormat::Int => {
            let scale = (1u64 << (spec.bits_per_sample - 1)) as f32;
            r.samples::<i32>().map(|s| s.map(|v| v as f32 / scale)).collect::<Result<_, _>>()?
        }
    };
    let ch = spec.channels as usize;
    let mono: Vec<f32> = raw.chunks(ch).map(|c| c.iter().sum::<f32>() / ch as f32).collect();
    if spec.sample_rate != 16_000 {
        return Err(anyhow!(
            "{}: expected 16 kHz, got {} Hz (resampling not implemented yet)",
            path.display(),
            spec.sample_rate
        ));
    }
    Ok(mono)
}
