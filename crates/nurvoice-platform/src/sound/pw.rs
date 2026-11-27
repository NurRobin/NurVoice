//! Sounds through PipeWire. One thread owns a main loop and its own
//! connection; each sound is a playback stream that asks for F32 mono at
//! 48 kHz (PipeWire converts), drains and is then disconnected. The thread
//! sleeps in the main loop between sounds. A recording (`play`) gets a thread
//! and connection of its own that end when it has played.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use nurvoice_base::ports::SoundSink;
use nurvoice_base::sound::{RATE, Sound};
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::pod::Pod;

enum Cmd {
    Play { sound: Sound, gain: f32 },
    /// A stream has played everything; its id.
    Drained(u64),
}

/// A stream that never got linked (missing target) is dropped after this.
const STUCK: Duration = Duration::from_secs(3);

pub struct PwSound {
    tx: pw::channel::Sender<Cmd>,
}

/// State of one playing sound, owned by its stream listener.
struct Voice {
    id: u64,
    samples: &'static [f32],
    pos: usize,
    gain: f32,
    draining: bool,
    tx: pw::channel::Sender<Cmd>,
}

struct Live {
    stream: pw::stream::StreamRc,
    _listener: pw::stream::StreamListener<Voice>,
    started: Instant,
}

fn format_param(rate: u32) -> Vec<u8> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(rate);
    info.set_channels(1);
    // mono, so the channel mixer feeds both speakers
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO;
    info.set_position(position);
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(obj))
        .expect("serialize format pod")
        .0
        .into_inner()
}

fn start_stream(core: &pw::core::CoreRc, target: Option<&str>, voice: Voice) -> Result<Live> {
    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Playback",
        // no media.role: the session manager then keeps the volume under the
        // app name, a slider of its own, instead of the notification sounds,
        // which many desktops mute
        *pw::keys::APP_NAME => "NurVoice",
        *pw::keys::NODE_NAME => "nurvoice-sound",
        // small buffers: the start sound has to come with the key press
        *pw::keys::NODE_LATENCY => "256/48000",
    };
    if let Some(t) = target {
        props.insert(*pw::keys::TARGET_OBJECT, t);
        // a test sink that is gone must not turn into the speakers
        props.insert("node.dont-fallback", "true");
    }
    let stream = pw::stream::StreamRc::new(core.clone(), "nurvoice-sound", props)?;
    let listener = stream
        .add_local_listener_with_user_data(voice)
        .process(|stream, v| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let requested = buffer.requested() as usize;
            let Some(data) = buffer.datas_mut().first_mut() else { return };
            let mut n = 0;
            if let Some(bytes) = data.data() {
                let room = bytes.len() / 4;
                let want = if requested == 0 { room } else { requested.min(room) };
                let rest = &v.samples[v.pos..];
                n = want.min(rest.len());
                for (out, s) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(&rest[..n]) {
                    *out = (s * v.gain).to_le_bytes();
                }
                v.pos += n;
            }
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = 4;
            *chunk.size_mut() = (n * 4) as u32;
            drop(buffer);
            if v.pos >= v.samples.len() && !v.draining {
                v.draining = true;
                let _ = stream.flush(true);
            }
        })
        .drained(|_, v| {
            let _ = v.tx.send(Cmd::Drained(v.id));
        })
        .register()?;
    let fmt = format_param(RATE);
    let mut params = [Pod::from_bytes(&fmt).ok_or_else(|| anyhow!("format pod"))?];
    stream.connect(
        spa::utils::Direction::Output,
        None,
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;
    Ok(Live { stream, _listener: listener, started: Instant::now() })
}

impl PwSound {
    pub fn spawn(target: Option<String>) -> Result<Self> {
        let (tx, rx) = pw::channel::channel::<Cmd>();
        let self_tx = tx.clone();
        let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();
        thread::Builder::new().name("sound".into()).spawn(move || {
            pw::init();
            let setup = || -> Result<(pw::main_loop::MainLoopRc, pw::core::CoreRc)> {
                let mainloop = pw::main_loop::MainLoopRc::new(None)?;
                let context = pw::context::ContextRc::new(&mainloop, None)?;
                let core = context.connect_rc(None)?;
                Ok((mainloop, core))
            };
            let (mainloop, core) = match setup() {
                Ok(v) => v,
                Err(e) => {
                    let _ = init_tx.send(Err(format!("{e:#}")));
                    return;
                }
            };
            let live: Rc<RefCell<HashMap<u64, Live>>> = Default::default();
            let next_id = std::cell::Cell::new(0u64);
            let _rx = rx.attach(mainloop.loop_(), move |cmd| match cmd {
                Cmd::Play { sound, gain } => {
                    live.borrow_mut().retain(|_, l| {
                        let keep = l.started.elapsed() < STUCK;
                        if !keep {
                            let _ = l.stream.disconnect();
                        }
                        keep
                    });
                    let id = next_id.get() + 1;
                    next_id.set(id);
                    let voice = Voice { id, samples: sound.samples(), pos: 0, gain, draining: false, tx: self_tx.clone() };
                    match start_stream(&core, target.as_deref(), voice) {
                        Ok(l) => {
                            live.borrow_mut().insert(id, l);
                        }
                        Err(e) => log::warn!("sound {}: {e:#}", sound.name()),
                    }
                }
                Cmd::Drained(id) => {
                    if let Some(l) = live.borrow_mut().remove(&id) {
                        let _ = l.stream.disconnect();
                    }
                }
            });
            let _ = init_tx.send(Ok(()));
            mainloop.run();
        })?;
        init_rx.recv().context("sound thread died")?.map_err(|e| anyhow!("pipewire: {e}"))?;
        Ok(Self { tx })
    }
}

impl SoundSink for PwSound {
    fn play(&self, sound: Sound, gain: f32) {
        if self.tx.send(Cmd::Play { sound, gain }).is_err() {
            log::warn!("sound thread gone");
        }
    }
}

/// Where a playing recording stands, owned by its stream listener.
struct Feed {
    pull: super::Pull,
    scratch: Vec<f32>,
    draining: bool,
}

/// Plays a recording on a thread of its own until it has drained, the output
/// fails or the returned function is called; the thread ends then and sets
/// `done`.
pub fn play(pull: super::Pull, rate: u32, target: Option<String>, done: Arc<AtomicBool>) -> Result<Box<dyn FnOnce() + Send>> {
    let (tx, rx) = pw::channel::channel::<()>();
    let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();
    thread::Builder::new().name("playback".into()).spawn(move || {
        pw::init();
        let run = || -> Result<()> {
            let mainloop = pw::main_loop::MainLoopRc::new(None)?;
            let context = pw::context::ContextRc::new(&mainloop, None)?;
            let core = context.connect_rc(None)?;
            let mut props = properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CATEGORY => "Playback",
                *pw::keys::APP_NAME => "NurVoice",
                *pw::keys::NODE_NAME => "nurvoice-playback",
            };
            if let Some(t) = &target {
                props.insert(*pw::keys::TARGET_OBJECT, t.as_str());
                props.insert("node.dont-fallback", "true");
            }
            let stream = pw::stream::StreamRc::new(core.clone(), "nurvoice-playback", props)?;
            let (ended, failed) = (mainloop.clone(), mainloop.clone());
            let _listener = stream
                .add_local_listener_with_user_data(Feed { pull, scratch: Vec::new(), draining: false })
                .process(|stream, f| {
                    let Some(mut buffer) = stream.dequeue_buffer() else { return };
                    let requested = buffer.requested() as usize;
                    let Some(data) = buffer.datas_mut().first_mut() else { return };
                    let mut n = 0;
                    if let Some(bytes) = data.data() {
                        let room = bytes.len() / 4;
                        let want = if requested == 0 { room } else { requested.min(room) };
                        f.scratch.resize(want, 0.0);
                        n = if f.draining { 0 } else { (f.pull)(&mut f.scratch[..want]).min(want) };
                        for (out, s) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(&f.scratch[..n]) {
                            *out = s.to_le_bytes();
                        }
                    }
                    let chunk = data.chunk_mut();
                    *chunk.offset_mut() = 0;
                    *chunk.stride_mut() = 4;
                    *chunk.size_mut() = (n * 4) as u32;
                    drop(buffer);
                    if n == 0 && !f.draining {
                        f.draining = true;
                        let _ = stream.flush(true);
                    }
                })
                .drained(move |_, _| ended.quit())
                .state_changed(move |_, _, _, new| {
                    if let pw::stream::StreamState::Error(e) = new {
                        log::warn!("playback: {e}");
                        failed.quit();
                    }
                })
                .register()?;
            let fmt = format_param(rate);
            let mut params = [Pod::from_bytes(&fmt).ok_or_else(|| anyhow!("format pod"))?];
            stream.connect(
                spa::utils::Direction::Output,
                None,
                pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
                &mut params,
            )?;
            let stopped = mainloop.clone();
            let _stop = rx.attach(mainloop.loop_(), move |()| stopped.quit());
            let _ = init_tx.send(Ok(()));
            mainloop.run();
            let _ = stream.disconnect();
            Ok(())
        };
        if let Err(e) = run() {
            let _ = init_tx.send(Err(format!("{e:#}")));
        }
        done.store(true, Ordering::Release);
    })?;
    init_rx.recv().context("playback thread died")?.map_err(|e| anyhow!("pipewire: {e}"))?;
    Ok(Box::new(move || {
        let _ = tx.send(());
    }))
}
