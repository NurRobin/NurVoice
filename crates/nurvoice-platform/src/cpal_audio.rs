//! Capture through cpal for Windows (WASAPI) and macOS (CoreAudio).
//!
//! cpal hands over the device's own format (44.1 or 48 kHz, several
//! channels, f32 or integer samples); `nurvoice_base::dsp::DeviceChain`
//! downmixes, resamples and runs the usual gain and noise suppression.
//!
//! Each recording gets its own thread that opens the stream, waits for the
//! stop message and drops the stream again. Between recordings no stream and
//! no thread exist, so an idle daemon has no audio wakeups.
//!
//! The desktop sound is loopback capture of an output device, which cpal
//! does itself: WASAPI opens a render endpoint with the loopback flag, macOS
//! (14.2 and later) builds an aggregate device with a process tap; there the
//! first use asks for the "system audio recording" permission.
//!
//! A gespräch on Windows records one app, the whole desktop without
//! NurVoice's own sound (Windows 11) and the echo-cancelled microphone
//! through `windows::meeting_audio` (WASAPI directly); macOS offers none of
//! these yet, so a gespräch there records the whole desktop, sounds included.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, SizedSample, Stream, StreamConfig};
use nurvoice_base::audio::{Processing, Recording, Source};
use nurvoice_base::dsp::{DeviceChain, DeviceSample};
use nurvoice_base::ports::{AudioBackend, InputDevice};

use crate::device_pick::{Listed, pick};

/// How long opening a device may take (Bluetooth headsets switch profiles).
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);

/// A running recording: its thread holds the stream until `stop` fires.
enum Live {
    Cpal {
        stop: mpsc::Sender<()>,
        done: mpsc::Receiver<()>,
    },
    #[cfg(windows)]
    Wasapi(crate::windows::meeting_audio::Capture),
}

#[derive(Default)]
pub struct CpalAudio {
    next_id: AtomicU64,
    live: Mutex<HashMap<u64, Live>>,
    /// recordings whose microphone runs through echo cancellation
    echo: Mutex<std::collections::HashSet<u64>>,
}

impl CpalAudio {
    pub fn new() -> Self {
        Self::default()
    }
}

fn listed(devices: impl Iterator<Item = Device>) -> (Vec<Device>, Vec<Listed>) {
    let mut devs = Vec::new();
    let mut list = Vec::new();
    for d in devices {
        let Ok(id) = d.id() else { continue };
        let name = d.description().map(|x| x.name().to_string()).unwrap_or_else(|_| id.to_string());
        list.push(Listed { id: id.to_string(), name });
        devs.push(d);
    }
    (devs, list)
}

/// The device and its format for a source. A named device that is missing
/// is an error, never the default device in its place.
fn open_device(source: &Source) -> Result<(Device, cpal::SupportedStreamConfig, bool)> {
    let host = cpal::default_host();
    let (wanted, loopback) = match source {
        Source::Mic { target } => (target.as_deref(), false),
        Source::Desktop { sink } => (sink.as_deref(), true),
        Source::App { .. } => bail!("recording a single app is not available on this system"),
        Source::Phone { .. } => bail!("a phone track arrives by sync; it is not captured here"),
    };
    let device = match wanted.filter(|w| !w.trim().is_empty()) {
        Some(w) => {
            let all = if loopback { host.output_devices() } else { host.input_devices() }.context("list audio devices")?;
            let (mut devs, list) = listed(all);
            let i = pick(w, &list).ok_or_else(|| anyhow!("audio device {w:?} not found"))?;
            devs.swap_remove(i)
        }
        None if loopback => host.default_output_device().ok_or_else(|| anyhow!("no audio output to record"))?,
        None => host.default_input_device().ok_or_else(|| anyhow!("no microphone"))?,
    };
    // loopback records the mix the output plays, in the output's format
    let config = if loopback { device.default_output_config() } else { device.default_input_config() }
        .with_context(|| format!("format of {}", device.id().map(|i| i.to_string()).unwrap_or_default()))?;
    Ok((device, config, loopback))
}

fn build<S: SizedSample + DeviceSample + Send + 'static>(
    device: &Device,
    config: StreamConfig,
    rec: Recording,
    mut chain: DeviceChain,
) -> Result<Stream> {
    let stream = device.build_input_stream::<S, _, _>(
        config,
        move |data: &[S], _| {
            let mut out = rec.samples.lock().unwrap();
            let peak = chain.push(data, &mut out);
            rec.level.store(peak.to_bits(), Ordering::Relaxed);
        },
        |e| log::warn!("audio stream: {e}"),
        Some(OPEN_TIMEOUT),
    )?;
    Ok(stream)
}

fn start_stream(rec: Recording, source: &Source, proc: Processing) -> Result<Stream> {
    let (device, supported, loopback) = open_device(source)?;
    // the desktop is captured as it plays
    let proc = if loopback { Processing::default() } else { proc };
    let config = supported.config();
    let chain = DeviceChain::new(config.sample_rate, config.channels, proc)?;
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, config, rec, chain)?,
        SampleFormat::I16 => build::<i16>(&device, config, rec, chain)?,
        SampleFormat::U16 => build::<u16>(&device, config, rec, chain)?,
        SampleFormat::I32 => build::<i32>(&device, config, rec, chain)?,
        other => bail!("sample format {other} is not supported"),
    };
    stream.play().context("start capture")?;
    Ok(stream)
}

impl CpalAudio {
    /// A gespräch's own captures on Windows: one app, or the default
    /// microphone with echo cancellation. None: the usual cpal capture.
    #[cfg(windows)]
    fn start_wasapi(&self, rec: &Recording, source: &Source, proc: Processing) -> Result<Option<Live>> {
        use crate::windows::meeting_audio;
        match source {
            Source::App { app } => Ok(Some(Live::Wasapi(meeting_audio::start_app(rec.clone(), app)?))),
            Source::Desktop { sink: None } => match meeting_audio::start_desktop(rec.clone()) {
                Some(c) => Ok(Some(Live::Wasapi(c?))),
                None => Ok(None),
            },
            Source::Mic { target: None } if proc.echo_cancel => match meeting_audio::start_mic_echo_cancelled(rec.clone(), proc) {
                Ok(c) => {
                    self.echo.lock().unwrap().insert(rec.id);
                    Ok(Some(Live::Wasapi(c)))
                }
                Err(e) => {
                    log::warn!("echo cancellation unavailable: {e:#}");
                    Ok(None)
                }
            },
            _ => Ok(None),
        }
    }

    #[cfg(not(windows))]
    fn start_wasapi(&self, _rec: &Recording, _source: &Source, _proc: Processing) -> Result<Option<Live>> {
        Ok(None)
    }
}

impl AudioBackend for CpalAudio {
    fn start(&self, source: Source, proc: Processing) -> Result<Recording> {
        let rec = Recording::new(self.next_id.fetch_add(1, Ordering::Relaxed) + 1);
        if let Some(live) = self.start_wasapi(&rec, &source, proc)? {
            self.live.lock().unwrap().insert(rec.id, live);
            return Ok(rec);
        }
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let r = rec.clone();
        // cpal streams are not Send on every host, so the thread that opens
        // one also drops it
        thread::Builder::new().name(format!("audio-{}", rec.id)).spawn(move || {
            let stream = match start_stream(r, &source, proc) {
                Ok(s) => s,
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("{e:#}")));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(()));
            // a dropped sender (backend gone) stops as well
            let _ = stop_rx.recv();
            drop(stream);
            let _ = done_tx.send(());
        })?;
        ready_rx.recv().context("audio thread died")?.map_err(|e| anyhow!("start capture: {e}"))?;
        self.live.lock().unwrap().insert(rec.id, Live::Cpal { stop: stop_tx, done: done_rx });
        Ok(rec)
    }

    fn stop(&self, rec: &Recording) -> Result<()> {
        self.echo.lock().unwrap().remove(&rec.id);
        let Some(live) = self.live.lock().unwrap().remove(&rec.id) else { return Ok(()) };
        match live {
            Live::Cpal { stop, done } => {
                let _ = stop.send(());
                // dropping the stream joins cpal's capture thread, after which the
                // samples are final; a driver that hangs must not block the daemon
                done.recv_timeout(Duration::from_secs(3)).map_err(|_| anyhow!("audio device did not close in time"))?;
            }
            #[cfg(windows)]
            Live::Wasapi(capture) => capture.stop()?,
        }
        Ok(())
    }

    fn echo_cancelled(&self, rec: &Recording) -> bool {
        self.echo.lock().unwrap().contains(&rec.id)
    }

    fn inputs(&self) -> Result<Vec<InputDevice>> {
        let host = cpal::default_host();
        let (_, list) = listed(host.input_devices().context("list microphones")?);
        Ok(list.into_iter().map(|l| InputDevice { id: l.id, name: l.name }).collect())
    }
}
