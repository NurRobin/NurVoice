//! PipeWire capture. One thread owns the PipeWire main loop; recordings are
//! started and stopped through a pipewire channel. Every stream asks for
//! F32 mono 16 kHz, PipeWire converts, so the samples go straight to Whisper;
//! only a denoised microphone runs at 48 kHz and is decimated in dsp.rs.
//!
//! A gespräch adds two things: the other side, one app or the whole desktop
//! without NurVoice's own sound, comes from `apps.rs`, which links the
//! streams to a capture stream that does not autoconnect; and the microphone
//! can run through echo cancellation (`aec.rs`). That capture is stereo and
//! downmixed here by averaging, as PipeWire does for a monitor: linking both
//! channels of a stream into one mono port would add them up (+6 dB, clipping).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};

use nurvoice_base::audio::{RATE, Recording, Source, fill_gap};
use nurvoice_base::dsp::{Chain, Processing};
use nurvoice_base::ports::{AudioBackend, InputDevice};
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::pod::Pod;

use super::aec::{self, EchoCancel};
use super::apps::{AppLinks, Pick};

enum Cmd {
    Start { rec: Recording, source: Source, proc: Processing, ready: mpsc::Sender<Result<(), String>> },
    /// The echo cancellation of this recording unloaded itself.
    EchoGone { id: u64 },
    Stop { id: u64, done: mpsc::Sender<()> },
}

/// Recording ids, unique in this process.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub struct Audio {
    tx: pw::channel::Sender<Cmd>,
    /// recordings whose microphone runs through echo cancellation
    echo: Arc<Mutex<HashSet<u64>>>,
}

struct Live {
    stream: pw::stream::StreamRc,
    _listener: pw::stream::StreamListener<Capture>,
    /// links the other side's streams to `stream` (Source::App, Source::Desktop)
    _links: Option<AppLinks>,
    /// dropped after the stream disconnected
    aec: Option<EchoCancel>,
    /// to go on without echo cancellation: what was started and when
    origin: (Recording, Source, Processing, Instant),
}

/// The pipewire thread's connection.
struct Server {
    context: pw::context::ContextRc,
    core: pw::core::CoreRc,
    /// to this thread's own loop, for [`Cmd::EchoGone`]
    events: pw::channel::Sender<Cmd>,
}

/// What the process callback carries.
struct Capture {
    chain: Chain,
    /// Set for linked streams: the capture only gets data while one of them
    /// plays, so a pause (the app stopped or went away) is filled with
    /// silence by the clock, which keeps the track in step with the microphone.
    clock: Option<Instant>,
    /// Set for a microphone: when its last buffer came. One that was away
    /// (unplugged, or its echo cancellation ended) leaves a pause as long as
    /// it was gone. None: nothing came yet and the delay does not count.
    heard: Option<Instant>,
    /// interleaved stereo, averaged to mono before the chain
    stereo: bool,
}

/// A microphone that delivers nothing for this long was away.
const AWAY: Duration = Duration::from_secs(1);

/// Mono from interleaved stereo: the mean of both channels.
fn downmix(input: &[f32]) -> Vec<f32> {
    input.as_chunks::<2>().0.iter().map(|[a, b]| (a + b) * 0.5).collect()
}

impl Capture {
    /// `drained`: samples of the track already taken out of `out`.
    fn push(&mut self, input: &[f32], out: &mut Vec<f32>, drained: usize) -> f32 {
        let mono;
        let input = if self.stereo {
            mono = downmix(input);
            &mono[..]
        } else {
            input
        };
        if let Some(t0) = self.clock {
            fill_gap(out, drained, t0.elapsed(), input.len());
        } else {
            if let Some(away) = self.heard.map(|t| t.elapsed()).filter(|t| *t > AWAY) {
                out.resize(out.len() + samples_in(away), 0.0);
            }
            self.heard = Some(Instant::now());
        }
        self.chain.push(input, out)
    }
}

fn format_param(rate: u32, stereo: bool) -> Vec<u8> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(rate);
    if stereo {
        info.set_channels(2);
        let mut position = [0; spa::param::audio::MAX_CHANNELS];
        position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
        position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
        info.set_position(position);
    } else {
        info.set_channels(1);
    }
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .expect("serialize format pod")
    .0
    .into_inner()
}

fn samples_in(t: Duration) -> usize {
    (t.as_secs_f64() * RATE as f64) as usize
}

/// Opens the capture stream. `echo_reference` is the output the echo
/// cancellation listens to; only used with `proc.echo_cancel`. `heard`: see
/// [`Capture::heard`].
fn start_stream(
    server: &Server,
    rec: Recording,
    source: &Source,
    proc: Processing,
    echo_reference: Option<&str>,
    heard: Option<Instant>,
) -> Result<Live> {
    let Server { context, core, events } = server;
    let origin = (rec.clone(), source.clone(), proc, Instant::now());
    // the desktop and apps are captured as they play
    let proc = if matches!(source, Source::Mic { .. }) { proc } else { Processing::default() };
    // targets and links go by name: no other NurVoice on this sound server
    // (a second daemon, a test) may have a node of the same one
    let tag = format!("{}-{}", std::process::id(), rec.id);
    let node_name = format!("nurvoice-rec-{tag}");
    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Communication",
        *pw::keys::APP_NAME => "NurVoice",
        *pw::keys::NODE_NAME => node_name.as_str(),
        // a recording needs no small quantum. PipeWire caps the request at
        // clock.max-quantum (2048 by default): buffers of 43 ms wake the
        // daemon about 24 times a second instead of 47, when nothing else asks for less
        "node.latency" => "4096/48000",
    };
    let mut aec = None;
    let mut pick = None;
    match source {
        Source::Mic { target } => {
            if proc.echo_cancel {
                let (events, id) = (events.clone(), rec.id);
                aec = aec::load(context, &tag, target.as_deref(), echo_reference, move || {
                    let _ = events.send(Cmd::EchoGone { id });
                });
            }
            let target = match &aec {
                Some(a) => Some((a.source.as_str(), false)),
                None => target.as_deref().map(aec::mic_node),
            };
            if let Some((node, monitor)) = target {
                props.insert(*pw::keys::TARGET_OBJECT, node);
                // never fall back to the default microphone when the target is
                // missing, but wait for it: it may be plugged in again
                props.insert("node.dont-fallback", "true");
                props.insert("node.linger", "true");
                if monitor {
                    props.insert(*pw::keys::STREAM_CAPTURE_SINK, "true");
                }
            }
        }
        Source::Desktop { sink } => pick = Some(Pick::Desktop { sink: sink.clone() }),
        Source::App { app } => pick = Some(Pick::App(app.clone())),
        Source::Phone { .. } => return Err(anyhow!("a phone track arrives by sync; it is not captured here")),
    }
    if pick.is_some() {
        // linked by AppLinks, never by the session manager
        props.insert("node.autoconnect", "false");
    }
    let stream = pw::stream::StreamRc::new(core.clone(), "nurvoice-capture", props)?;
    let linked = pick.is_some();
    let clock = linked.then(Instant::now);
    let listener = stream
        .add_local_listener_with_user_data(Capture { chain: Chain::new(proc), clock, heard, stereo: linked })
        .process(move |stream, cap| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else { return };
            let size = data.chunk().size() as usize;
            let offset = data.chunk().offset() as usize;
            let Some(bytes) = data.data() else { return };
            let end = (offset + size).min(bytes.len());
            let bytes = &bytes[offset.min(end)..end];
            let input: Vec<f32> = bytes.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect();
            let mut out = rec.samples.lock().unwrap();
            let peak = cap.push(&input, &mut out, rec.drained.load(Ordering::Relaxed));
            rec.level.store(peak.to_bits(), Ordering::Relaxed);
        })
        .register()?;
    let fmt = format_param(proc.capture_rate(), linked);
    let mut params = [Pod::from_bytes(&fmt).ok_or_else(|| anyhow!("format pod"))?];
    let mut flags = pw::stream::StreamFlags::MAP_BUFFERS;
    if !linked {
        flags |= pw::stream::StreamFlags::AUTOCONNECT;
    }
    stream.connect(spa::utils::Direction::Input, None, flags, &mut params)?;
    let links = pick.map(|p| AppLinks::new(core, p, &node_name)).transpose()?;
    Ok(Live { stream, _listener: listener, _links: links, aec, origin })
}

impl Audio {
    pub fn spawn() -> Result<Self> {
        Self::spawn_with(None)
    }

    /// `echo_reference`: the output whose sound echo cancellation removes
    /// from the microphone; None: the default output.
    pub fn spawn_with(echo_reference: Option<String>) -> Result<Self> {
        let (tx, rx) = pw::channel::channel::<Cmd>();
        let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();
        let echo = Arc::new(Mutex::new(HashSet::new()));
        let (events, echo_on) = (tx.clone(), echo.clone());
        thread::Builder::new().name("pipewire".into()).spawn(move || {
            pw::init();
            let setup = || -> Result<(pw::main_loop::MainLoopRc, pw::context::ContextRc, pw::core::CoreRc)> {
                let mainloop = pw::main_loop::MainLoopRc::new(None)?;
                let context = pw::context::ContextRc::new(&mainloop, None)?;
                let core = context.connect_rc(None)?;
                Ok((mainloop, context, core))
            };
            let (mainloop, context, core) = match setup() {
                Ok(v) => v,
                Err(e) => {
                    let _ = init_tx.send(Err(format!("{e:#}")));
                    return;
                }
            };
            let server = Server { context, core, events };
            let live: Rc<RefCell<HashMap<u64, Live>>> = Default::default();
            let _rx = rx.attach(mainloop.loop_(), move |cmd| match cmd {
                Cmd::Start { rec, source, proc, ready } => {
                    let id = rec.id;
                    // a gespräch: the microphone's track counts from here, however late it comes
                    let heard = proc.echo_cancel.then(Instant::now);
                    match start_stream(&server, rec, &source, proc, echo_reference.as_deref(), heard) {
                        Ok(l) => {
                            if l.aec.is_some() {
                                echo_on.lock().unwrap().insert(id);
                            }
                            live.borrow_mut().insert(id, l);
                            let _ = ready.send(Ok(()));
                        }
                        Err(e) => {
                            let _ = ready.send(Err(format!("{e:#}")));
                        }
                    }
                }
                Cmd::EchoGone { id } => {
                    echo_on.lock().unwrap().remove(&id);
                    // stopped in the meantime: nothing to go on with
                    let Some(l) = live.borrow_mut().remove(&id) else { return };
                    log::warn!("echo cancellation ended (its output is gone); recording the microphone without it");
                    let _ = l.stream.disconnect();
                    let (rec, source, proc, started) = l.origin.clone();
                    drop(l);
                    // what the track misses until now
                    let missing = started.elapsed().saturating_sub(Duration::from_secs_f64(rec.len() as f64 / RATE as f64));
                    let heard = Instant::now().checked_sub(missing);
                    let proc = Processing { echo_cancel: false, ..proc };
                    match start_stream(&server, rec, &source, proc, None, heard) {
                        Ok(l) => {
                            live.borrow_mut().insert(id, l);
                        }
                        Err(e) => log::error!("the microphone stopped recording: {e:#}"),
                    }
                }
                Cmd::Stop { id, done } => {
                    if let Some(mut l) = live.borrow_mut().remove(&id) {
                        let _ = l.stream.disconnect();
                        // the module's nodes go only after nothing records from them
                        drop(l.aec.take());
                    }
                    let _ = done.send(());
                }
            });
            let _ = init_tx.send(Ok(()));
            mainloop.run();
        })?;
        init_rx
            .recv()
            .context("pipewire thread died")?
            .map_err(|e| anyhow!("pipewire init: {e}"))?;
        Ok(Self { tx, echo })
    }

    pub fn start(&self, source: Source) -> Result<Recording> {
        self.start_with(source, Processing::default())
    }

    /// Microphone recording through gain and noise suppression (dsp.rs).
    pub fn start_with(&self, source: Source, proc: Processing) -> Result<Recording> {
        let rec = Recording::new(NEXT_ID.fetch_add(1, Ordering::Relaxed));
        let (ready_tx, ready_rx) = mpsc::channel();
        self.tx
            .send(Cmd::Start { rec: rec.clone(), source, proc, ready: ready_tx })
            .map_err(|_| anyhow!("pipewire thread gone"))?;
        ready_rx.recv()?.map_err(|e| anyhow!("start capture: {e}"))?;
        Ok(rec)
    }

    /// Disconnects the stream; afterwards `rec.samples` is final.
    pub fn stop(&self, rec: &Recording) -> Result<()> {
        let (done_tx, done_rx) = mpsc::channel();
        self.tx
            .send(Cmd::Stop { id: rec.id, done: done_tx })
            .map_err(|_| anyhow!("pipewire thread gone"))?;
        done_rx.recv()?;
        self.echo.lock().unwrap().remove(&rec.id);
        Ok(())
    }
}

impl AudioBackend for Audio {
    fn start(&self, source: Source, proc: Processing) -> Result<Recording> {
        self.start_with(source, proc)
    }

    fn stop(&self, rec: &Recording) -> Result<()> {
        Audio::stop(self, rec)
    }

    fn inputs(&self) -> Result<Vec<InputDevice>> {
        // runs on the control loop: a hanging pipewire-pulse must not stall hotkeys
        let out = std::process::Command::new("timeout")
            .args(["3", "pactl", "-f", "json", "list", "sources"])
            .stderr(std::process::Stdio::null())
            .output()
            .context("pactl")?;
        anyhow::ensure!(out.status.success(), "pactl list sources: {}", out.status);
        microphones(&out.stdout)
    }

    fn echo_cancelled(&self, rec: &Recording) -> bool {
        self.echo.lock().unwrap().contains(&rec.id)
    }
}

/// The sources of `pactl -f json list sources` that are microphones: no
/// monitors of outputs, no NurVoice test devices ("nv_...") and nothing the
/// user marked internal with a description starting with "zzz".
fn microphones(pactl_json: &[u8]) -> Result<Vec<InputDevice>> {
    let list: Vec<serde_json::Value> = serde_json::from_slice(pactl_json).context("pactl output")?;
    Ok(list
        .iter()
        .filter_map(|s| {
            Some(InputDevice { id: s["name"].as_str()?.to_string(), name: s["description"].as_str().unwrap_or("").to_string() })
        })
        .filter(|d| !d.id.ends_with(".monitor") && !d.id.starts_with("nv_") && !d.name.starts_with("zzz"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_is_averaged_to_mono() {
        assert_eq!(downmix(&[1.0, 0.0, 0.5, 0.5, -1.0, 1.0]), vec![0.5, 0.5, 0.0]);
        // a mono stream linked into both inputs keeps its level
        assert_eq!(downmix(&[0.8, 0.8]), vec![0.8]);
    }

    #[test]
    fn microphones_skip_monitors_and_test_devices() {
        let json = br#"[
            {"index":1,"name":"alsa_output.pci.analog-stereo.monitor","description":"Monitor of Built-in"},
            {"index":2,"name":"alsa_input.usb-Rode.mono","description":"Rode NT-USB"},
            {"index":3,"name":"nv_e2e_mic","description":"Remapped"},
            {"index":4,"name":"loopback.internal","description":"zzz loopback"},
            {"index":5,"description":"no name"}
        ]"#;
        let mics = microphones(json).unwrap();
        assert_eq!(mics, vec![InputDevice { id: "alsa_input.usb-Rode.mono".into(), name: "Rode NT-USB".into() }]);
        assert!(microphones(b"not json").is_err());
    }
}
