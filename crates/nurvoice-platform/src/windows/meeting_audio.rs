//! Windows capture for a gespräch, through WASAPI directly (the `wasapi`
//! crate), where cpal has no way in:
//! - one app: process loopback (Windows 11, build 20348 and later), the
//!   app's process with its child processes;
//! - the whole desktop without NurVoice's own sound: process loopback in
//!   exclude mode with this process and its children (same builds); older
//!   Windows records the default output's loopback through cpal, sounds
//!   included. nurvoice-ui is a process of its own, outside that tree: its
//!   player stays on the desktop track;
//! - the microphone with echo cancellation: a capture stream of category
//!   "communications" with the system's AEC fed from the default output.
//!
//! Each capture runs on its own thread until the stop flag is set; between
//! gespräche no thread and no stream exist. The plain logic lives in
//! `meeting_logic` and is tested on every system.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use nurvoice_base::audio::{Processing, Recording, fill_gap};
use nurvoice_base::dsp::DeviceChain;
use nurvoice_base::meeting::AudioApp;
use wasapi::{AudioClient, Direction, DeviceEnumerator, Role, SampleType, SessionState, StreamCategory, StreamMode, WaveFormat};

use super::meeting_logic::{Session, desktop_capture, exe_name, form_factor_is_speaker, pick, process_loopback, resolve};

/// Format asked of WASAPI; it converts (autoconvert) from what the device has.
const RATE: usize = 48_000;
const CHANNELS: u16 = 2;

/// The Windows build number, from the registry.
fn build() -> u32 {
    use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;
    crate::winreg::read_string(HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "CurrentBuildNumber")
        .ok()
        .flatten()
        .and_then(|b| b.trim().parse().ok())
        .unwrap_or(0)
}

/// Whether one app can be recorded on this Windows.
pub fn app_capture() -> bool {
    process_loopback(build())
}

/// Full path of a process's program file.
fn process_path(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    // SAFETY: plain Win32 calls with a buffer of the size we pass; the
    // handle is closed on every path
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        (ok != 0).then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// The audio sessions of the default output with their program files.
fn sessions() -> Result<Vec<Session>> {
    let _ = wasapi::initialize_mta();
    let device = DeviceEnumerator::new()?.get_default_device(Direction::Render)?;
    let list = device.get_iaudiosessionmanager()?.get_audiosessionenumerator()?;
    let me = std::process::id();
    let mut out = Vec::new();
    for i in 0..list.get_count()? {
        let Ok(session) = list.get_session(i) else { continue };
        let Ok(pid) = session.get_process_id() else { continue };
        // pid 0: the system sounds
        if pid == 0 || pid == me {
            continue;
        }
        let Some(path) = process_path(pid) else { continue };
        let active = matches!(session.get_state(), Ok(SessionState::Active));
        out.push(Session { pid, exe: exe_name(&path).to_string(), active });
    }
    Ok(out)
}

/// Apps with a sound session on the default output, by program file.
pub fn apps() -> Result<Vec<AudioApp>> {
    if !app_capture() {
        return Ok(Vec::new());
    }
    let mut by_exe: BTreeMap<String, AudioApp> = BTreeMap::new();
    for s in sessions()? {
        let app = by_exe.entry(s.exe.to_lowercase()).or_insert_with(|| AudioApp {
            id: s.exe.clone(),
            name: s.exe.trim_end_matches(".exe").trim_end_matches(".EXE").to_string(),
            icon: None,
            binary: Some(s.exe.clone()),
            streams: 0,
        });
        app.streams += 1;
    }
    Ok(by_exe.into_values().collect())
}

/// Whether the default output is a loudspeaker, from its form factor.
pub fn output_is_speaker() -> Option<bool> {
    use windows::Win32::Media::Audio::PKEY_AudioEndpoint_FormFactor;
    use windows::Win32::System::Com::STGM_READ;
    let _ = wasapi::initialize_mta();
    let device = DeviceEnumerator::new().ok()?.get_default_device(Direction::Render).ok()?;
    // SAFETY: COM calls on an interface this thread created (MTA)
    let form = unsafe {
        let store = device.as_immdevice().OpenPropertyStore(STGM_READ).ok()?;
        let value = store.GetValue(&PKEY_AudioEndpoint_FormFactor).ok()?;
        u32::try_from(&value).ok()?
    };
    form_factor_is_speaker(form)
}

/// A running capture thread; `stop` ends it and waits until the samples are final.
pub struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Capture {
    pub fn stop(mut self) -> Result<()> {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            t.join().map_err(|_| anyhow!("capture thread panicked"))?;
        }
        Ok(())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// What a capture opens; runs on the capture thread (COM objects stay there).
enum Kind {
    App { exe: String },
    /// Everything that plays except this process tree.
    DesktopExceptSelf,
    /// The default microphone with the system's echo cancellation.
    EchoCancelledMic { proc: Processing },
}

fn open(kind: &Kind, app_pid: Option<u32>) -> Result<(AudioClient, bool)> {
    let format = WaveFormat::new(32, 32, SampleType::Float, RATE, CHANNELS as usize, None);
    let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 0 };
    match kind {
        Kind::App { exe } => {
            let pid = app_pid.ok_or_else(|| anyhow!("{exe} plays no sound right now"))?;
            let mut client = AudioClient::new_application_loopback_client(pid, true)?;
            client.initialize_client(&format, Direction::Capture, mode, None)?;
            Ok((client, true))
        }
        Kind::DesktopExceptSelf => {
            let mut client = AudioClient::new_application_loopback_client(std::process::id(), false)?;
            client.initialize_client(&format, Direction::Capture, mode, None)?;
            Ok((client, true))
        }
        Kind::EchoCancelledMic { .. } => {
            let enumerator = DeviceEnumerator::new()?;
            let mic = enumerator.get_default_device_for_role(Direction::Capture, Role::Console)?;
            let mut client = mic.get_iaudioclient()?;
            // the category lets Windows apply its communications effects, AEC among them
            client.set_properties(wasapi::AudioClientProperties::new().set_category(StreamCategory::Communications))?;
            client.initialize_client(&format, Direction::Capture, mode, None)?;
            if !client.is_aec_supported()? {
                bail!("the microphone has no echo cancellation");
            }
            let reference = enumerator.get_default_device(Direction::Render)?.get_id()?;
            client.get_aec_control()?.set_echo_cancellation_render_endpoint(Some(reference))?;
            Ok((client, false))
        }
    }
}

fn run(kind: Kind, rec: Recording, stop: Arc<AtomicBool>, ready: mpsc::Sender<Result<(), String>>) {
    let _ = wasapi::initialize_mta();
    let proc = match &kind {
        Kind::EchoCancelledMic { proc } => *proc,
        Kind::App { .. } | Kind::DesktopExceptSelf => Processing::default(),
    };
    let mut pid = match &kind {
        Kind::App { exe } => sessions().ok().and_then(|s| pick(&s, exe)),
        _ => None,
    };
    let setup = |pid| -> Result<_> {
        let (client, by_clock) = open(&kind, pid)?;
        let event = client.set_get_eventhandle()?;
        let capture = client.get_audiocaptureclient()?;
        let chain = DeviceChain::new(RATE as u32, CHANNELS, proc)?;
        client.start_stream()?;
        Ok((client, event, capture, chain, by_clock))
    };
    let first = match setup(pid) {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(format!("{e:#}")));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    let t0 = Instant::now();
    let mut next_resolve = Instant::now() + Duration::from_secs(1);
    let mut stream = Some(first);
    let mut bytes: VecDeque<u8> = VecDeque::new();
    let mut frame: Vec<f32> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        if let Kind::App { exe } = &kind
            && Instant::now() >= next_resolve
        {
            next_resolve = Instant::now() + Duration::from_secs(1);
            if let Ok(s) = sessions() {
                let next = resolve(&s, exe, pid);
                if next != pid {
                    if let Some((client, ..)) = stream.take() {
                        let _ = client.stop_stream();
                    }
                    bytes.clear();
                    pid = next;
                }
                if stream.is_none() && pid.is_some() {
                    stream = setup(pid).ok();
                }
            }
        }
        let Some((client, event, capture, chain, by_clock)) = stream.as_mut() else {
            fill_gap(&mut rec.samples.lock().unwrap(), rec.drained.load(Ordering::Relaxed), t0.elapsed(), 0);
            rec.level.store(0.0f32.to_bits(), Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(200));
            continue;
        };
        if event.wait_for_event(200).is_err() {
            continue;
        }
        if capture.read_from_device_to_deque(&mut bytes).is_err() {
            log::warn!("gespräch capture: the stream ended");
            let _ = client.stop_stream();
            if matches!(kind, Kind::App { .. }) {
                stream = None;
                pid = None;
                bytes.clear();
                continue;
            }
            break;
        }
        let whole = bytes.len() / 4 * 4;
        frame.clear();
        frame.extend(bytes.drain(..whole).collect::<Vec<u8>>().chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])));
        let mut out = rec.samples.lock().unwrap();
        if *by_clock {
            let incoming = frame.len() / CHANNELS as usize * nurvoice_base::audio::RATE as usize / RATE;
            fill_gap(&mut out, rec.drained.load(Ordering::Relaxed), t0.elapsed(), incoming);
        }
        let peak = chain.push(&frame, &mut out);
        rec.level.store(peak.to_bits(), Ordering::Relaxed);
    }
    if let Some((client, ..)) = stream { let _ = client.stop_stream(); }
}

fn spawn(kind: Kind, rec: Recording) -> Result<Capture> {
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = mpsc::channel();
    let (r, s) = (rec.clone(), stop.clone());
    let thread = std::thread::Builder::new().name(format!("wasapi-{}", rec.id)).spawn(move || run(kind, r, s, ready_tx))?;
    ready_rx.recv().context("capture thread died")?.map_err(|e| anyhow!("start capture: {e}"))?;
    Ok(Capture { stop, thread: Some(thread) })
}

/// Records what the app `exe` plays (with its child processes).
pub fn start_app(rec: Recording, exe: &str) -> Result<Capture> {
    if !app_capture() {
        bail!("recording a single app needs Windows 11");
    }
    spawn(Kind::App { exe: exe.to_string() }, rec)
}

/// Records everything the computer plays except NurVoice (this process and
/// its children); None below Windows 11, where the caller records the
/// default output's loopback instead.
pub fn start_desktop(rec: Recording) -> Option<Result<Capture>> {
    desktop_capture(build()).then(|| spawn(Kind::DesktopExceptSelf, rec))
}

/// Records the default microphone through the system's echo cancellation;
/// fails where the microphone or Windows has none.
pub fn start_mic_echo_cancelled(rec: Recording, proc: Processing) -> Result<Capture> {
    spawn(Kind::EchoCancelledMic { proc }, rec)
}
