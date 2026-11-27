//! Microphone processing between PipeWire and the recording: noise suppression
//! (RNNoise via nnnoiseless) and a fixed gain. RNNoise only works at 48 kHz, so
//! a denoising stream captures at 48 kHz and is decimated to 16 kHz here; a
//! stream without denoising lets PipeWire resample as before.
//!
//! Backends that get the raw device format (cpal on Windows and macOS: 44.1 or
//! 48 kHz, several channels, i16 or f32) put a [`FrontEnd`] in front of the
//! chain, or use [`DeviceChain`], which does both. Linux keeps letting PipeWire
//! convert.

use anyhow::{Context, ensure};
use nnnoiseless::DenoiseState;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};

pub use crate::audio::Processing;

/// Stateful chain for one stream.
pub struct Chain {
    gain: f32,
    denoise: Option<Denoiser>,
}

struct Denoiser {
    state: Box<DenoiseState<'static>>,
    pending: Vec<f32>,
    frame_out: Vec<f32>,
    down: Decimator,
}

impl Chain {
    pub fn new(p: Processing) -> Self {
        Self {
            gain: 10f32.powf(p.gain_db / 20.0),
            denoise: p.denoise.then(|| Denoiser {
                state: DenoiseState::new(),
                pending: Vec::with_capacity(2 * DenoiseState::FRAME_SIZE),
                frame_out: vec![0.0; DenoiseState::FRAME_SIZE],
                down: Decimator::new(),
            }),
        }
    }

    /// Processes captured samples (at `capture_rate`) and appends 16 kHz output.
    /// Returns the peak of what was appended, for the level meter.
    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) -> f32 {
        let start = out.len();
        match &mut self.denoise {
            None => out.extend_from_slice(input),
            Some(d) => {
                d.pending.extend_from_slice(input);
                let n = DenoiseState::FRAME_SIZE;
                let mut used = 0;
                let mut frame = [0f32; DenoiseState::FRAME_SIZE];
                while d.pending.len() - used >= n {
                    // RNNoise expects 16-bit sample scale
                    for (f, s) in frame.iter_mut().zip(&d.pending[used..used + n]) {
                        *f = s * 32768.0;
                    }
                    d.state.process_frame(&mut d.frame_out, &frame);
                    for s in &d.frame_out {
                        d.down.push(s / 32768.0, out);
                    }
                    used += n;
                }
                d.pending.drain(..used);
            }
        }
        let mut peak = 0f32;
        for s in &mut out[start..] {
            *s = (*s * self.gain).clamp(-1.0, 1.0);
            peak = peak.max(s.abs());
        }
        peak
    }
}

/// 48 kHz → 16 kHz: windowed-sinc low-pass (cut-off 7.2 kHz), every third sample.
struct Decimator {
    taps: Vec<f32>,
    history: Vec<f32>,
    pos: usize,
    phase: usize,
}

const TAPS: usize = 63;

impl Decimator {
    fn new() -> Self {
        let fc = 7200.0 / 48_000.0;
        let m = (TAPS - 1) as f32;
        let mut taps: Vec<f32> = (0..TAPS)
            .map(|i| {
                let x = i as f32 - m / 2.0;
                let sinc = if x == 0.0 {
                    2.0 * fc
                } else {
                    (2.0 * std::f32::consts::PI * fc * x).sin() / (std::f32::consts::PI * x)
                };
                let t = 2.0 * std::f32::consts::PI * i as f32 / m;
                let blackman = 0.42 - 0.5 * t.cos() + 0.08 * (2.0 * t).cos();
                sinc * blackman
            })
            .collect();
        let sum: f32 = taps.iter().sum();
        taps.iter_mut().for_each(|t| *t /= sum);
        Self { taps, history: vec![0.0; TAPS], pos: 0, phase: 0 }
    }

    fn push(&mut self, s: f32, out: &mut Vec<f32>) {
        self.history[self.pos] = s;
        self.pos = (self.pos + 1) % TAPS;
        self.phase += 1;
        if self.phase == 3 {
            self.phase = 0;
            let mut acc = 0.0;
            for (k, t) in self.taps.iter().enumerate() {
                acc += t * self.history[(self.pos + k) % TAPS];
            }
            out.push(acc);
        }
    }
}

/// A sample format a capture device can deliver.
pub trait DeviceSample: Copy {
    fn to_f32(self) -> f32;
}

impl DeviceSample for f32 {
    fn to_f32(self) -> f32 {
        self
    }
}

impl DeviceSample for i16 {
    fn to_f32(self) -> f32 {
        i16_to_f32(self)
    }
}

impl DeviceSample for u16 {
    fn to_f32(self) -> f32 {
        u16_to_f32(self)
    }
}

impl DeviceSample for i32 {
    fn to_f32(self) -> f32 {
        self as f32 / 2_147_483_648.0
    }
}

/// Signed 16-bit to f32 in [-1, 1).
pub fn i16_to_f32(s: i16) -> f32 {
    s as f32 / 32768.0
}

/// Unsigned 16-bit (silence at 32768) to f32 in [-1, 1).
pub fn u16_to_f32(s: u16) -> f32 {
    (s as f32 - 32768.0) / 32768.0
}

/// Device frames → mono at the rate the [`Chain`] wants.
///
/// Downmix is the mean of all channels, so a source that is identical on every
/// channel keeps its level. Resampling is rubato's synchronous FFT resampler
/// with fixed input and output blocks of about 10 ms; its start-up delay
/// (half an output block) is dropped, so output sample 0 lines up with input
/// sample 0. Whatever does not fill a block waits for the next call.
pub struct FrontEnd {
    channels: usize,
    resampler: Option<Fft<f32>>,
    /// Mono samples at device rate that do not fill a resampler block yet.
    pending: Vec<f32>,
    block_out: Vec<f32>,
    /// Output frames of resampler delay still to drop.
    skip: usize,
}

impl FrontEnd {
    pub fn new(device_rate: u32, channels: u16, target_rate: u32) -> anyhow::Result<Self> {
        ensure!(channels > 0, "capture device reports 0 channels");
        ensure!(device_rate > 0 && target_rate > 0, "sample rate 0");
        let resampler = if device_rate == target_rate {
            None
        } else {
            let block = (device_rate as usize / 100).max(1);
            let r = Fft::new(device_rate as usize, target_rate as usize, block, 1, FixedSync::Both)
                .with_context(|| format!("resampler {device_rate} → {target_rate} Hz"))?;
            Some(r)
        };
        let (block_in, block_out, skip) = match &resampler {
            Some(r) => (r.input_frames_max(), r.output_frames_max(), r.output_delay()),
            None => (0, 0, 0),
        };
        Ok(Self {
            channels: channels as usize,
            resampler,
            pending: Vec::with_capacity(4 * block_in),
            block_out: vec![0.0; block_out],
            skip,
        })
    }

    /// Takes interleaved frames (a trailing partial frame is ignored) and
    /// appends mono samples at the target rate to `out`.
    pub fn push<S: DeviceSample>(&mut self, interleaved: &[S], out: &mut Vec<f32>) {
        let ch = self.channels;
        let dest = if self.resampler.is_some() { &mut self.pending } else { &mut *out };
        if ch == 1 {
            dest.extend(interleaved.iter().map(|s| s.to_f32()));
        } else {
            let scale = 1.0 / ch as f32;
            dest.extend(interleaved.chunks_exact(ch).map(|f| f.iter().map(|s| s.to_f32()).sum::<f32>() * scale));
        }
        let Some(r) = &mut self.resampler else { return };
        let n = r.input_frames_next();
        let mut used = 0;
        while self.pending.len() - used >= n {
            let input = InterleavedSlice::new(&self.pending[used..used + n], 1, n).expect("block fits");
            let cap = self.block_out.len();
            let mut output = InterleavedSlice::new_mut(&mut self.block_out[..], 1, cap).expect("block fits");
            // Sizes are fixed at construction, so this cannot fail.
            let (_, written) = r.process_into_buffer(&input, &mut output, None).expect("resampler block sizes");
            let drop = self.skip.min(written);
            self.skip -= drop;
            out.extend_from_slice(&self.block_out[drop..written]);
            used += n;
        }
        self.pending.drain(..used);
    }
}

/// [`FrontEnd`] and [`Chain`] in one: device frames in, processed 16 kHz mono out.
pub struct DeviceChain {
    front: FrontEnd,
    chain: Chain,
    mono: Vec<f32>,
}

impl DeviceChain {
    pub fn new(device_rate: u32, channels: u16, p: Processing) -> anyhow::Result<Self> {
        Ok(Self {
            front: FrontEnd::new(device_rate, channels, p.capture_rate())?,
            chain: Chain::new(p),
            mono: Vec::new(),
        })
    }

    /// Appends 16 kHz output to `out`; returns its peak, like [`Chain::push`].
    pub fn push<S: DeviceSample>(&mut self, interleaved: &[S], out: &mut Vec<f32>) -> f32 {
        self.mono.clear();
        self.front.push(interleaved, &mut self.mono);
        self.chain.push(&self.mono, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, rate: f32, secs: f32) -> Vec<f32> {
        (0..(rate * secs) as usize).map(|i| 0.5 * (2.0 * std::f32::consts::PI * freq * i as f32 / rate).sin()).collect()
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32).sqrt()
    }

    #[test]
    fn decimator_keeps_speech_and_drops_aliases() {
        let mut d = Decimator::new();
        let mut speech = Vec::new();
        sine(1000.0, 48_000.0, 1.0).into_iter().for_each(|s| d.push(s, &mut speech));
        assert_eq!(speech.len(), 16_000);
        assert!((rms(&speech[200..]) - 0.5 / 2f32.sqrt()).abs() < 0.02);
        let mut d = Decimator::new();
        let mut alias = Vec::new();
        // 12 kHz would fold to 4 kHz without the low-pass
        sine(12_000.0, 48_000.0, 1.0).into_iter().for_each(|s| d.push(s, &mut alias));
        assert!(rms(&alias[200..]) < 0.005);
    }

    #[test]
    fn gain_scales_and_clips() {
        let mut c = Chain::new(Processing { gain_db: 6.0, denoise: false, echo_cancel: false });
        let mut out = Vec::new();
        let peak = c.push(&[0.25, -0.25, 0.9], &mut out);
        assert!((out[0] - 0.4988).abs() < 0.001);
        assert_eq!(out[2], 1.0);
        assert_eq!(peak, 1.0);
    }

    #[test]
    fn denoise_outputs_16k_and_quiets_noise() {
        let mut c = Chain::new(Processing { gain_db: 0.0, denoise: true, echo_cancel: false });
        let mut seed = 1u32;
        let noise: Vec<f32> = (0..48_000 * 2)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 8) as f32 / (1u32 << 24) as f32 * 0.1 - 0.05
            })
            .collect();
        let mut out = Vec::new();
        for chunk in noise.chunks(1000) {
            c.push(chunk, &mut out);
        }
        assert!((out.len() as i64 - 32_000).abs() <= 160);
        assert!(rms(&out[16_000..]) < rms(&noise) * 0.5);
    }

    /// Feeds `input` (interleaved) in chunks of the given frame counts, cycling.
    fn run_front(rate: u32, channels: u16, target: u32, input: &[f32], chunks: &[usize]) -> Vec<f32> {
        let mut f = FrontEnd::new(rate, channels, target).unwrap();
        let mut out = Vec::new();
        let ch = channels as usize;
        let mut pos = 0;
        for &c in chunks.iter().cycle() {
            if pos >= input.len() {
                break;
            }
            let end = (pos + c * ch).min(input.len());
            f.push(&input[pos..end], &mut out);
            pos = end;
        }
        out
    }

    fn interleave(mono: &[f32], channels: u16) -> Vec<f32> {
        mono.iter().flat_map(|&s| std::iter::repeat_n(s, channels as usize)).collect()
    }

    const ODD_CHUNKS: &[usize] = &[1, 7, 333, 1021, 64, 4099, 2];

    #[test]
    fn front_end_keeps_tone_amplitude_and_length() {
        for rate in [44_100u32, 48_000, 96_000] {
            for channels in [1u16, 2] {
                for target in [16_000u32, 48_000] {
                    let input = interleave(&sine(1000.0, rate as f32, 1.0), channels);
                    let out = run_front(rate, channels, target, &input, ODD_CHUNKS);
                    let ctx = format!("{rate} Hz, {channels} ch → {target} Hz");
                    // Held back: at most one input block (10 ms) plus the dropped delay.
                    let missing = target as i64 - out.len() as i64;
                    assert!((0..=target as i64 / 50).contains(&missing), "{ctx}: {} samples", out.len());
                    let settled = &out[target as usize / 50..];
                    assert!((rms(settled) - 0.5 / 2f32.sqrt()).abs() < 0.01, "{ctx}: rms {}", rms(settled));
                }
            }
        }
    }

    #[test]
    fn front_end_output_is_time_aligned() {
        // Dropping the resampler delay means a 1 kHz sine comes out in phase.
        let out = run_front(44_100, 1, 16_000, &sine(1000.0, 44_100.0, 0.5), &[441]);
        let want = sine(1000.0, 16_000.0, 0.5);
        let err: f32 = out[800..].iter().zip(&want[800..]).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
        // One output sample of lag would show up as about 0.2 here.
        assert!(err < 0.05, "max deviation {err}");
    }

    #[test]
    fn front_end_drops_tones_above_8k() {
        for rate in [44_100u32, 48_000] {
            // 12 kHz would fold to 4 kHz without the low-pass
            let input = interleave(&sine(12_000.0, rate as f32, 1.0), 2);
            let out = run_front(rate, 2, 16_000, &input, ODD_CHUNKS);
            assert!(rms(&out[320..]) < 0.005, "{rate} Hz: rms {}", rms(&out[320..]));
        }
    }

    #[test]
    fn front_end_downmixes_channels() {
        // L = tone, R = silence → half level; L = -R → silence.
        let tone = sine(1000.0, 48_000.0, 0.5);
        let half: Vec<f32> = tone.iter().flat_map(|&s| [s, 0.0]).collect();
        let out = run_front(48_000, 2, 48_000, &half, ODD_CHUNKS);
        assert_eq!(out.len(), tone.len());
        assert!((rms(&out) - 0.25 / 2f32.sqrt()).abs() < 0.005);
        let cancel: Vec<f32> = tone.iter().flat_map(|&s| [s, -s]).collect();
        assert!(run_front(48_000, 2, 48_000, &cancel, ODD_CHUNKS).iter().all(|&s| s == 0.0));
    }

    #[test]
    fn integer_samples_convert() {
        assert_eq!(i16_to_f32(0), 0.0);
        assert_eq!(i16_to_f32(i16::MIN), -1.0);
        assert_eq!(i16_to_f32(16_384), 0.5);
        assert!((i16_to_f32(i16::MAX) - 1.0).abs() < 1e-4);
        assert_eq!(u16_to_f32(32_768), 0.0);
        assert_eq!(u16_to_f32(0), -1.0);
        assert_eq!(u16_to_f32(49_152), 0.5);
        // The front end takes i16 directly and matches the f32 path.
        let tone = sine(1000.0, 44_100.0, 0.2);
        let ints: Vec<i16> = tone.iter().map(|&s| (s * 32767.0).round() as i16).collect();
        let mut a = FrontEnd::new(44_100, 1, 16_000).unwrap();
        let mut b = FrontEnd::new(44_100, 1, 16_000).unwrap();
        let (mut out_i, mut out_f) = (Vec::new(), Vec::new());
        a.push(&ints, &mut out_i);
        b.push(&ints.iter().map(|&s| i16_to_f32(s)).collect::<Vec<_>>(), &mut out_f);
        assert_eq!(out_i, out_f);
        assert!(out_i.len() > 3000);
    }

    #[test]
    fn device_chain_feeds_the_chain_at_its_rate() {
        // Stereo 44.1 kHz into the denoise chain: front end resamples to 48 kHz,
        // the chain decimates to 16 kHz.
        let mut seed = 1u32;
        let noise: Vec<f32> = (0..44_100)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 8) as f32 / (1u32 << 24) as f32 * 0.1 - 0.05
            })
            .collect();
        let input = interleave(&noise, 2);
        let mut c = DeviceChain::new(44_100, 2, Processing { gain_db: 0.0, denoise: true, echo_cancel: false }).unwrap();
        let mut out = Vec::new();
        for chunk in input.chunks(2 * 999) {
            c.push(chunk, &mut out);
        }
        assert!((out.len() as i64 - 16_000).abs() <= 400, "{} samples", out.len());
        // Without denoise and at 16 kHz device rate the front end passes through.
        let mut c = DeviceChain::new(16_000, 1, Processing::default()).unwrap();
        let mut out = Vec::new();
        c.push(&[0.25f32, -0.5], &mut out);
        assert_eq!(out, [0.25, -0.5]);
    }
}
