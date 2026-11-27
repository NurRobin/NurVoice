//! Synthesizes the NurVoice sounds into this directory. No samples, no
//! dependencies, a fixed noise seed: the same source gives the same files.
//!
//!     cargo run -p nurvoice-base --example gen_sounds              # writes assets/sounds/*.wav
//!     cargo run -p nurvoice-base --example gen_sounds -- /tmp/x.wav  # plus all sounds in a row
//!
//! Character: short, dry, mechanical-electronic. Clicks, small synth blips,
//! a tape motor that spins up or down. No melodies, no reverb. Every sound is
//! normalized to the same loudness (RMS) with the peak capped, gets a 0.25 ms
//! fade-in and a 4 ms fade-out, and is stored as 16-bit mono at 48 kHz.

use std::f32::consts::TAU;
use std::path::{Path, PathBuf};

const RATE: f32 = 48_000.0;
/// Loudness every sound is normalized to (RMS over its length).
const TARGET_RMS_DB: f32 = -24.0;
/// No sample above this.
const PEAK_DB: f32 = -3.0;

fn ms(t: f32) -> usize {
    (t * RATE / 1000.0) as usize
}

fn db(x: f32) -> f32 {
    10f32.powf(x / 20.0)
}

/// xorshift32: deterministic noise.
struct Noise(u32);

impl Noise {
    fn next(&mut self) -> f32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        (x as f32 / u32::MAX as f32) * 2.0 - 1.0
    }
}

/// One-pole low-pass, in place.
fn lowpass(s: &mut [f32], cutoff: f32) {
    let a = 1.0 - (-TAU * cutoff / RATE).exp();
    let mut y = 0.0;
    for x in s.iter_mut() {
        y += a * (*x - y);
        *x = y;
    }
}

/// One-pole high-pass, in place.
fn highpass(s: &mut [f32], cutoff: f32) {
    let mut lp = s.to_vec();
    lowpass(&mut lp, cutoff);
    for (x, l) in s.iter_mut().zip(lp) {
        *x -= l;
    }
}

/// Noise burst with an exponential decay: the transient of a key or latch.
fn click(len_ms: f32, tau_ms: f32, hp: f32, lp: f32, seed: u32) -> Vec<f32> {
    let mut n = Noise(seed);
    let tau = ms(tau_ms) as f32;
    let mut s: Vec<f32> = (0..ms(len_ms)).map(|i| n.next() * (-(i as f32) / tau).exp()).collect();
    highpass(&mut s, hp);
    lowpass(&mut s, lp);
    s
}

#[derive(Clone, Copy)]
enum Wave {
    /// sine with a little third harmonic: rounder than a square, not as bare as a sine
    Soft,
    Sine,
    /// band-limited by the low-pass afterwards
    Square,
    Saw,
}

/// A tone gliding exponentially from `f0` to `f1` over `glide_ms`, with a
/// 1 ms attack and an exponential decay of `tau_ms` (0: flat).
struct Blip {
    f0: f32,
    f1: f32,
    glide_ms: f32,
    len_ms: f32,
    tau_ms: f32,
    wave: Wave,
    /// slow pitch wobble (wow) in Hz and depth (fraction), for the tape motor
    wow: (f32, f32),
}

impl Blip {
    fn tone(f0: f32, f1: f32, len_ms: f32, tau_ms: f32) -> Self {
        Self { f0, f1, glide_ms: len_ms, len_ms, tau_ms, wave: Wave::Soft, wow: (0.0, 0.0) }
    }

    fn render(&self) -> Vec<f32> {
        let n = ms(self.len_ms);
        let glide = ms(self.glide_ms).max(1) as f32;
        let attack = ms(1.0) as f32;
        let tau = ms(self.tau_ms) as f32;
        let mut phase = 0.0f32;
        (0..n)
            .map(|i| {
                let t = i as f32;
                let k = (t / glide).min(1.0);
                let mut f = self.f0 * (self.f1 / self.f0).powf(k);
                f *= 1.0 + self.wow.1 * (TAU * self.wow.0 * t / RATE).sin();
                phase = (phase + f / RATE).fract();
                let p = TAU * phase;
                let v = match self.wave {
                    Wave::Soft => p.sin() + 0.18 * (3.0 * p).sin(),
                    Wave::Sine => p.sin(),
                    Wave::Square => {
                        if phase < 0.5 {
                            1.0
                        } else {
                            -1.0
                        }
                    }
                    Wave::Saw => 2.0 * phase - 1.0,
                };
                let env = (t / attack).min(1.0) * if self.tau_ms > 0.0 { (-t / tau).exp() } else { 1.0 };
                v * env
            })
            .collect()
    }
}

/// A sound under construction: layers mixed in at offsets.
struct Mix(Vec<f32>);

impl Mix {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn at(mut self, start_ms: f32, gain: f32, layer: Vec<f32>) -> Self {
        let o = ms(start_ms);
        if self.0.len() < o + layer.len() {
            self.0.resize(o + layer.len(), 0.0);
        }
        for (i, x) in layer.into_iter().enumerate() {
            self.0[o + i] += gain * x;
        }
        self
    }

    /// Fades, loudness, peak cap.
    fn finish(mut self) -> Vec<f32> {
        let s = &mut self.0;
        let (fi, fo) = (ms(0.25), ms(4.0));
        let n = s.len();
        for (i, x) in s.iter_mut().take(fi).enumerate() {
            *x *= i as f32 / fi as f32;
        }
        for (i, x) in s.iter_mut().rev().take(fo).enumerate() {
            *x *= i as f32 / fo as f32;
        }
        let rms = (s.iter().map(|x| x * x).sum::<f32>() / n as f32).sqrt();
        let peak = s.iter().fold(0f32, |m, x| m.max(x.abs()));
        let g = (db(TARGET_RMS_DB) / rms).min(db(PEAK_DB) / peak);
        s.iter_mut().for_each(|x| *x *= g);
        self.0
    }
}

/// Spinning tape motor: a saw through a low-pass, gliding between two speeds.
fn motor(f0: f32, f1: f32, len_ms: f32, tau_ms: f32) -> Vec<f32> {
    let mut s = Blip { f0, f1, glide_ms: len_ms, len_ms, tau_ms, wave: Wave::Saw, wow: (9.0, 0.025) }.render();
    lowpass(&mut s, 1400.0);
    lowpass(&mut s, 2200.0);
    s
}

/// A rising envelope for a motor that spins up: quiet at first, then a quick release.
fn swell(mut s: Vec<f32>, release_ms: f32) -> Vec<f32> {
    let n = s.len();
    let r = ms(release_ms).min(n);
    for (i, x) in s.iter_mut().enumerate() {
        let up = (i as f32 / (n - r).max(1) as f32).min(1.0).powf(0.7);
        let down = if i >= n - r { (n - i) as f32 / r as f32 } else { 1.0 };
        *x *= up * down;
    }
    s
}

/// The mechanical latch of a tape deck key: a click and a low thump.
fn latch(seed: u32) -> Vec<f32> {
    let thump = Blip { wave: Wave::Sine, ..Blip::tone(150.0, 95.0, 18.0, 6.0) }.render();
    Mix::new().at(0.0, 0.6, click(10.0, 1.4, 250.0, 3500.0, seed)).at(0.0, 0.5, thump).0
}

fn square_blip(f: f32, len_ms: f32, tau_ms: f32) -> Vec<f32> {
    let mut s = Blip { wave: Wave::Square, ..Blip::tone(f, f, len_ms, tau_ms) }.render();
    lowpass(&mut s, 1500.0);
    lowpass(&mut s, 2500.0);
    s
}

pub fn sounds() -> Vec<(&'static str, Vec<f32>)> {
    vec![
        // schnipsel: tape starts while the chord is held, stops on release
        (
            "snippet_start",
            Mix::new()
                .at(0.0, 0.5, click(5.0, 0.8, 1800.0, 9000.0, 11))
                .at(0.0, 1.0, Blip::tone(700.0, 1400.0, 48.0, 16.0).render())
                .finish(),
        ),
        (
            "snippet_stop",
            Mix::new()
                .at(0.0, 1.0, Blip::tone(1300.0, 620.0, 46.0, 18.0).render())
                .at(40.0, 0.35, click(6.0, 1.0, 1200.0, 7000.0, 12))
                .finish(),
        ),
        // the text arrived: two tiny high ticks
        (
            "pasted",
            Mix::new()
                .at(0.0, 1.0, Blip { wave: Wave::Sine, ..Blip::tone(2600.0, 2600.0, 22.0, 5.0) }.render())
                .at(36.0, 0.9, Blip { wave: Wave::Sine, ..Blip::tone(3150.0, 3150.0, 26.0, 6.0) }.render())
                .finish(),
        ),
        // memo: a deck key latches, the motor spins up / spins down, the key releases
        (
            "memo_start",
            Mix::new().at(0.0, 1.0, latch(21)).at(14.0, 0.9, swell(motor(110.0, 330.0, 120.0, 0.0), 30.0)).finish(),
        ),
        (
            "memo_stop",
            Mix::new().at(0.0, 0.9, motor(330.0, 80.0, 140.0, 60.0)).at(132.0, 0.8, latch(22)).finish(),
        ),
        // gespräch: like the memo, with a double latch and a second motor a hair higher
        (
            "meeting_start",
            Mix::new()
                .at(0.0, 0.8, latch(31))
                .at(42.0, 1.0, latch(32))
                .at(56.0, 0.7, swell(motor(130.0, 390.0, 110.0, 0.0), 28.0))
                .at(56.0, 0.45, swell(motor(131.5, 395.0, 110.0, 0.0), 28.0))
                .finish(),
        ),
        (
            "meeting_stop",
            Mix::new()
                .at(0.0, 0.7, motor(390.0, 90.0, 130.0, 55.0))
                .at(0.0, 0.45, motor(395.0, 91.0, 130.0, 55.0))
                .at(124.0, 0.8, latch(33))
                .at(160.0, 0.9, latch(34))
                .finish(),
        ),
        // something failed: two low buzzy blips, the second lower
        (
            "error",
            Mix::new().at(0.0, 1.0, square_blip(220.0, 60.0, 30.0)).at(90.0, 1.0, square_blip(185.0, 90.0, 40.0)).finish(),
        ),
        // dropped or too short: a dull thud
        (
            "cancel",
            Mix::new()
                .at(0.0, 1.0, Blip { wave: Wave::Sine, ..Blip::tone(240.0, 110.0, 60.0, 18.0) }.render())
                .at(0.0, 0.4, click(8.0, 1.5, 200.0, 2500.0, 41))
                .finish(),
        ),
        // a transcription the user waits for is done: one soft ping
        (
            "done",
            Mix::new()
                .at(0.0, 1.0, Blip { wave: Wave::Sine, ..Blip::tone(1320.0, 1320.0, 200.0, 55.0) }.render())
                .at(0.0, 0.22, Blip { wave: Wave::Sine, ..Blip::tone(2640.0, 2640.0, 120.0, 30.0) }.render())
                .at(0.0, 0.25, click(4.0, 0.6, 2500.0, 9000.0, 51))
                .finish(),
        ),
        // the app: switch on (higher) and off (lower), key press, assistant step, saved
        (
            "toggle_on",
            Mix::new()
                .at(0.0, 0.6, click(6.0, 0.7, 3000.0, 11000.0, 61))
                .at(1.0, 1.0, Blip { wave: Wave::Sine, ..Blip::tone(1900.0, 2300.0, 30.0, 7.0) }.render())
                .finish(),
        ),
        (
            "toggle_off",
            Mix::new()
                .at(0.0, 0.6, click(6.0, 0.7, 2000.0, 8000.0, 62))
                .at(1.0, 1.0, Blip { wave: Wave::Sine, ..Blip::tone(1400.0, 1100.0, 30.0, 7.0) }.render())
                .finish(),
        ),
        (
            "press",
            Mix::new()
                .at(0.0, 1.0, click(18.0, 1.2, 1500.0, 6500.0, 71))
                .at(0.0, 0.5, Blip { wave: Wave::Sine, ..Blip::tone(1550.0, 1550.0, 20.0, 4.0) }.render())
                .finish(),
        ),
        ("step", Mix::new().at(0.0, 1.0, Blip::tone(880.0, 1250.0, 52.0, 15.0).render()).finish()),
        (
            "saved",
            Mix::new()
                .at(0.0, 1.0, Blip::tone(1200.0, 1200.0, 40.0, 11.0).render())
                .at(46.0, 1.0, Blip::tone(1800.0, 1800.0, 60.0, 15.0).render())
                .finish(),
        ),
    ]
}

fn write_wav(path: &Path, samples: &[f32]) -> std::io::Result<()> {
    let data: Vec<u8> = samples.iter().flat_map(|s| ((s.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_le_bytes()).collect();
    let mut out = Vec::with_capacity(44 + data.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&(RATE as u32).to_le_bytes());
    out.extend_from_slice(&(RATE as u32 * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    std::fs::write(path, out)
}

fn main() -> std::io::Result<()> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets/sounds");
    let all = sounds();
    let mut reel = Vec::new();
    for (name, s) in &all {
        write_wav(&dir.join(format!("{name}.wav")), s)?;
        let peak = s.iter().fold(0f32, |m, x| m.max(x.abs()));
        println!("{name:<14} {:>4} ms  peak {:>6.1} dBFS", s.len() * 1000 / RATE as usize, 20.0 * peak.log10());
        reel.extend_from_slice(s);
        reel.resize(reel.len() + ms(700.0), 0.0);
    }
    if let Some(p) = std::env::args().nth(1) {
        let p = PathBuf::from(p);
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d)?;
        }
        write_wav(&p, &reel)?;
        println!("all sounds in a row: {}", p.display());
    }
    Ok(())
}
