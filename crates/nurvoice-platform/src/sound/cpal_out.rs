//! Sounds through cpal (WASAPI on Windows, CoreAudio on macOS). Each sound
//! gets a short-lived thread that opens the output in its own format, plays
//! the resampled clip and drops the stream again; cpal streams are not Send
//! on every host, so the thread that opens one also drops it. A recording
//! (`play`) works the same way, pulled and resampled as the output asks.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use nurvoice_base::ports::SoundSink;
use nurvoice_base::sound::{Sound, render};

use crate::device_pick::{Listed, pick};

/// How long opening the output may take.
const OPEN_TIMEOUT: Duration = Duration::from_secs(2);
/// Extra time after the clip for the device buffer to play out.
const TAIL: Duration = Duration::from_millis(150);

pub struct CpalSound {
    target: Option<String>,
}

impl CpalSound {
    pub fn new(target: Option<String>) -> Self {
        Self { target }
    }
}

impl SoundSink for CpalSound {
    fn play(&self, sound: Sound, gain: f32) {
        let target = self.target.clone();
        let r = thread::Builder::new().name("sound".into()).spawn(move || {
            if let Err(e) = play_blocking(target.as_deref(), sound, gain) {
                log::warn!("sound {}: {e:#}", sound.name());
            }
        });
        if let Err(e) = r {
            log::warn!("sound thread: {e}");
        }
    }
}

fn output(target: Option<&str>) -> Result<Device> {
    let host = cpal::default_host();
    match target.filter(|t| !t.trim().is_empty()) {
        Some(t) => {
            let mut devs = Vec::new();
            let mut list = Vec::new();
            for d in host.output_devices().context("list outputs")? {
                let Ok(id) = d.id() else { continue };
                let name = d.description().map(|x| x.name().to_string()).unwrap_or_else(|_| id.to_string());
                list.push(Listed { id: id.to_string(), name });
                devs.push(d);
            }
            let i = pick(t, &list).ok_or_else(|| anyhow!("output {t:?} not found"))?;
            Ok(devs.swap_remove(i))
        }
        None => host.default_output_device().ok_or_else(|| anyhow!("no audio output")),
    }
}

fn play_blocking(target: Option<&str>, sound: Sound, gain: f32) -> Result<()> {
    let device = output(target)?;
    let supported = device.default_output_config().context("output format")?;
    let config = supported.config();
    let data = render(sound.samples(), config.sample_rate, config.channels, gain);
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, config, data)?,
        SampleFormat::I16 => build::<i16>(&device, config, data)?,
        SampleFormat::U16 => build::<u16>(&device, config, data)?,
        SampleFormat::I32 => build::<i32>(&device, config, data)?,
        other => bail!("sample format {other} is not supported"),
    };
    stream.play().context("start output")?;
    thread::sleep(Duration::from_millis(sound.duration_ms() as u64) + TAIL);
    drop(stream);
    Ok(())
}

fn build<S: SizedSample + FromSample<f32> + Send + 'static>(device: &Device, config: StreamConfig, data: Vec<f32>) -> Result<Stream> {
    let mut pos = 0;
    let stream = device.build_output_stream::<S, _, _>(
        config,
        move |out: &mut [S], _| {
            for o in out.iter_mut() {
                *o = S::from_sample(data.get(pos).copied().unwrap_or(0.0));
                pos += 1;
            }
        },
        |e| log::warn!("sound output: {e}"),
        Some(OPEN_TIMEOUT),
    )?;
    Ok(stream)
}

/// Linear resampling of a pulled mono source to the output's rate and
/// channels, in the output's callback.
struct Resample {
    pull: super::Pull,
    /// source samples per output frame
    step: f64,
    pos: f64,
    /// source samples from just before `pos` on (`pos` counts from `buf[0]`)
    buf: Vec<f32>,
    ended: bool,
    played: Arc<AtomicBool>,
}

impl Resample {
    fn sample(&mut self) -> Option<f32> {
        let i = self.pos as usize;
        while self.buf.len() < i + 2 && !self.ended {
            let mut more = [0f32; 1024];
            let n = (self.pull)(&mut more);
            if n == 0 {
                self.ended = true;
            }
            self.buf.extend_from_slice(&more[..n]);
        }
        let a = *self.buf.get(i)?;
        let b = self.buf.get(i + 1).copied().unwrap_or(a);
        let t = (self.pos - i as f64) as f32;
        self.pos += self.step;
        // drop what lies behind
        let behind = self.pos as usize;
        if behind > 4096 {
            self.buf.drain(..behind);
            self.pos -= behind as f64;
        }
        Some(a + (b - a) * t)
    }

    fn fill<S: SizedSample + FromSample<f32>>(&mut self, out: &mut [S], channels: usize) {
        for frame in out.chunks_mut(channels) {
            let v = self.sample();
            if v.is_none() {
                self.played.store(true, Ordering::Release);
            }
            for o in frame {
                *o = S::from_sample(v.unwrap_or(0.0));
            }
        }
    }
}

/// Plays a recording on a thread of its own until it has played, the output
/// fails or the returned function is called; then the thread sets `done`.
pub fn play(pull: super::Pull, rate: u32, target: Option<String>, done: Arc<AtomicBool>) -> Result<Box<dyn FnOnce() + Send>> {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    thread::Builder::new().name("playback".into()).spawn(move || {
        if let Err(e) = play_until(pull, rate, target.as_deref(), &stopped) {
            log::warn!("playback: {e:#}");
        }
        done.store(true, Ordering::Release);
    })?;
    Ok(Box::new(move || stop.store(true, Ordering::Release)))
}

fn play_until(pull: super::Pull, rate: u32, target: Option<&str>, stop: &AtomicBool) -> Result<()> {
    let device = output(target)?;
    let supported = device.default_output_config().context("output format")?;
    let config = supported.config();
    let played = Arc::new(AtomicBool::new(false));
    let feed = Resample {
        pull,
        step: f64::from(rate) / f64::from(config.sample_rate),
        pos: 0.0,
        buf: Vec::new(),
        ended: false,
        played: played.clone(),
    };
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build_feed::<f32>(&device, config, feed)?,
        SampleFormat::I16 => build_feed::<i16>(&device, config, feed)?,
        SampleFormat::U16 => build_feed::<u16>(&device, config, feed)?,
        SampleFormat::I32 => build_feed::<i32>(&device, config, feed)?,
        other => bail!("sample format {other} is not supported"),
    };
    stream.play().context("start output")?;
    while !played.load(Ordering::Acquire) && !stop.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(50));
    }
    if !stop.load(Ordering::Acquire) {
        thread::sleep(TAIL);
    }
    drop(stream);
    Ok(())
}

fn build_feed<S: SizedSample + FromSample<f32> + Send + 'static>(device: &Device, config: StreamConfig, mut feed: Resample) -> Result<Stream> {
    let channels = config.channels.max(1) as usize;
    let stream = device.build_output_stream::<S, _, _>(
        config,
        move |out: &mut [S], _| feed.fill(out, channels),
        |e| log::warn!("playback: {e}"),
        Some(OPEN_TIMEOUT),
    )?;
    Ok(stream)
}
