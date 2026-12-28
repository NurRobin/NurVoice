//! The two captures of a gespräch against a PipeWire of its own (private
//! runtime folder and session bus, no sound card), never the desktop's:
//! every kind of microphone with every kind of other side, a microphone and
//! an output that vanish in the middle. PipeWire unloads the echo
//! cancellation by itself when one of its streams loses its target; the
//! daemon once freed it a second time and crashed.
//!
//! Needs pipewire, wireplumber, pw-loopback and dbus-daemon; skips without them, unless
//! NURVOICE_NEED_PIPEWIRE is set (CI).
#![cfg(target_os = "linux")]

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use nurvoice_base::audio::{RATE, Source};
use nurvoice_base::dsp::Processing;
use nurvoice_platform::linux::audio::Audio;

/// Ends its process when dropped.
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A helper that ends with the thread that started it, also when a crash
/// takes the test down.
fn run(program: &str, args: &[&str]) -> Option<Proc> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: prctl is async-signal-safe
    unsafe {
        cmd.pre_exec(|| match libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        });
    }
    cmd.spawn().ok().map(Proc)
}

struct Server {
    dir: PathBuf,
    /// WirePlumber 0.4 (Ubuntu 24.04, CI): it takes the default device for a
    /// target that is missing, and PipeWire 1.0 next to it leaves recordings
    /// silent when the machine has few cores. Only crashes, hangs and the end
    /// of the echo cancellation count there, not the sound.
    old: bool,
    _procs: Vec<Proc>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Outputs nv_out and nv_voice; nv_voice gets a tone, nv_mic is a microphone
/// that hears it.
const NODES: &str = r#"
context.objects = [
  { factory = adapter args = { factory.name = support.null-audio-sink node.name = nv_out media.class = Audio/Sink audio.position = [ FL FR ] } }
  { factory = adapter args = { factory.name = support.null-audio-sink node.name = nv_voice media.class = Audio/Sink audio.position = [ FL FR ] } }
]
context.modules = [
  { name = libpipewire-module-loopback args = {
      capture.props = { node.name = nv_mic_in target.object = nv_voice stream.capture.sink = true }
      playback.props = { node.name = nv_mic media.class = Audio/Source audio.position = [ MONO ] } } }
]
"#;

fn server() -> Option<Server> {
    let dir = std::env::temp_dir().join(format!("nurvoice-meeting-test-{}", std::process::id()));
    let conf = dir.join("pipewire/pipewire.conf.d");
    std::fs::create_dir_all(&conf).ok()?;
    std::fs::write(conf.join("nodes.conf"), NODES).ok()?;
    std::fs::write(
        dir.join("bus.conf"),
        format!(
            "<busconfig><type>session</type><listen>unix:path={}/bus</listen><policy context=\"default\">\
             <allow send_destination=\"*\"/><allow receive_sender=\"*\"/><allow own=\"*\"/></policy></busconfig>",
            dir.display()
        ),
    )
    .ok()?;
    let version = Command::new("wireplumber").arg("--version").output().ok()?;
    let old = String::from_utf8_lossy(&version.stdout).contains(" 0.4.");
    // SAFETY: the only test of this program, before any other thread exists
    unsafe {
        for k in ["XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "HOME"] {
            std::env::set_var(k, &dir);
        }
        for k in ["PIPEWIRE_REMOTE", "PIPEWIRE_RUNTIME_DIR", "PULSE_SERVER"] {
            std::env::remove_var(k);
        }
        std::env::set_var("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/bus", dir.display()));
        std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent");
    }
    let mut server = Server { dir, old, _procs: vec![] };
    // WirePlumber 0.4 ends without a session bus; this one starts no services
    let bus = format!("--config-file={}/bus.conf", server.dir.display());
    server._procs.push(run("dbus-daemon", &[&bus, "--nofork", "--nopidfile"])?);
    wait("the session bus", || server.dir.join("bus").exists());
    server._procs.push(run("pipewire", &[])?);
    wait("the socket of PipeWire", || server.dir.join("pipewire-0").exists());
    // 0.5: linking only, no look at sound cards; 0.4 has no profiles
    server._procs.push(run("wireplumber", if old { &[] } else { &["-p", "policy"] })?);
    wait("the test nodes", || ["nv_out", "nv_voice", "nv_mic"].iter().all(|n| exists(n)));
    // the session manager has to know them too, or 0.4 plays elsewhere
    sleep(Duration::from_secs(1));
    let wav = tone(&server.dir);
    server._procs.push(run("pw-play", &["--target", "nv_voice", wav.to_str()?])?);
    Some(server)
}

fn wait(what: &str, ok: impl Fn() -> bool) {
    let t0 = Instant::now();
    while !ok() {
        assert!(t0.elapsed() < Duration::from_secs(10), "no {what} after 10 s");
        sleep(Duration::from_millis(50));
    }
}

/// `pw-cli ls Node`; pw-cli 1.0 hangs now and then.
fn nodes() -> String {
    let out = Command::new("timeout").args(["3", "pw-cli", "ls", "Node"]).stdin(Stdio::null()).output().expect("pw-cli");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn exists(node: &str) -> bool {
    nodes().contains(&format!("node.name = \"{node}\""))
}

/// Destroys the node whose name starts with `prefix`, as a session manager may.
fn destroy(prefix: &str) {
    let mut id = String::new();
    for line in nodes().lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("id ") {
            id = rest.split(',').next().unwrap_or_default().to_string();
        } else if line.starts_with(&format!("node.name = \"{prefix}")) {
            assert!(Command::new("timeout").args(["3", "pw-cli", "destroy", &id]).stdout(Stdio::null()).status().expect("pw-cli").success());
            return;
        }
    }
    panic!("no node {prefix}");
}

/// A minute of notes that come and go, as speech does.
fn tone(dir: &Path) -> PathBuf {
    let rate = 16_000u32;
    let samples = (0..rate * 60).map(|i| {
        let t = i as f32 / rate as f32;
        let hz = 200.0 + 60.0 * (t * 4.0).floor().rem_euclid(5.0);
        let loud = 0.5 + 0.5 * (t * 3.0 * std::f32::consts::TAU).sin();
        ((t * hz * std::f32::consts::TAU).sin() * loud * 12_000.0) as i16
    });
    let data: Vec<u8> = samples.flat_map(i16::to_le_bytes).collect();
    let mut wav = Vec::new();
    wav.extend(b"RIFF");
    wav.extend((36 + data.len() as u32).to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend(rate.to_le_bytes());
    wav.extend((rate * 2).to_le_bytes());
    wav.extend(b"\x02\0\x10\0data");
    wav.extend((data.len() as u32).to_le_bytes());
    wav.extend(data);
    let path = dir.join("tone.wav");
    std::fs::write(&path, wav).unwrap();
    path
}

fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0, |m, s| m.max(s.abs()))
}

struct Heard {
    mic: Vec<f32>,
    /// echo cancellation at the end
    echo: bool,
    took: Duration,
}

impl Heard {
    fn secs(&self) -> f32 {
        self.mic.len() as f32 / RATE as f32
    }
    /// The track is as long as the recording took, or nearly.
    fn whole(&self) -> bool {
        (self.secs() - self.took.as_secs_f32()).abs() < 1.0
    }
}

/// A gespräch of `mic` and what `output` plays, as the daemon starts it;
/// `during` runs while it records.
fn gespraech(mic: Option<&str>, output: Option<&str>, during: impl FnOnce()) -> Heard {
    let output = output.map(str::to_string);
    let audio = Audio::spawn_with(output.clone()).expect("connect to the test server");
    let proc = Processing { echo_cancel: true, ..Default::default() };
    let t0 = Instant::now();
    let me = audio.start_with(Source::Mic { target: mic.map(str::to_string) }, proc).expect("microphone");
    let other = audio.start(Source::Desktop { sink: output }).expect("other side");
    during();
    let echo = nurvoice_base::ports::AudioBackend::echo_cancelled(&audio, &me);
    // the crash was here, on the pipewire thread: it takes the process along
    audio.stop(&me).expect("stop the microphone");
    let took = t0.elapsed();
    audio.stop(&other).expect("stop the other side");
    Heard { mic: me.take(), echo, took }
}

fn seconds(n: u64) -> impl FnOnce() {
    move || sleep(Duration::from_secs(n))
}

#[test]
fn every_microphone_with_every_other_side() {
    let Some(server) = server() else {
        assert!(std::env::var_os("NURVOICE_NEED_PIPEWIRE").is_none(), "pipewire, wireplumber, pw-play or dbus-daemon is missing");
        eprintln!("skipped: needs pipewire, wireplumber and pw-play");
        return;
    };
    // freed memory freed again may also hang instead of crashing
    thread::spawn(|| {
        sleep(Duration::from_secs(120));
        eprintln!("the test hangs");
        std::process::abort();
    });
    // the reported crash, by itself
    gespraech(Some("nv_out.monitor"), Some("nv_out"), seconds(1));
    // the same on any session manager: a stream of the echo cancellation goes
    let h = gespraech(Some("nv_mic"), Some("nv_out"), || {
        sleep(Duration::from_secs(1));
        destroy("nurvoice-aec-ref-");
        sleep(Duration::from_secs(2));
    });
    let old = server.old;
    assert!(!h.echo, "the echo cancellation is gone and nobody noticed");
    assert!(old || h.whole(), "{:.1} s of {:.1} s", h.secs(), h.took.as_secs_f32());
    assert!(old || peak(&h.mic[2 * RATE as usize..]) > 0.05, "nothing after the echo cancellation went");
    let mics = [Some("nv_mic"), Some("nv_voice.monitor"), Some("nv_out.monitor"), Some("nv_missing"), Some("nv_missing.monitor"), None];
    let outputs = [Some("nv_out"), Some("nv_voice"), Some("nv_missing"), None];
    // one microphone at a time: a CI machine has few cores
    for mic in mics {
        thread::scope(|s| {
            for output in outputs {
                s.spawn(move || {
                    let h = gespraech(mic, output, seconds(3));
                    let what = format!("microphone {mic:?}, other side {output:?}: {:.1} s, echo {}, peak {}", h.secs(), h.echo, peak(&h.mic));
                    println!("{what}");
                    if old {
                        return;
                    }
                    let gone = output == Some("nv_missing");
                    assert_eq!(h.echo, !gone, "{what}");
                    match mic {
                        Some("nv_mic" | "nv_voice.monitor") => {
                            assert!(h.whole(), "{what}");
                            // where the other side is the same sound, the cancellation may take it out
                            assert!(output == Some("nv_voice") || output.is_none() || peak(&h.mic) > 0.05, "{what}");
                        }
                        Some("nv_missing" | "nv_missing.monitor") => assert_eq!(peak(&h.mic), 0.0, "another microphone was recorded: {what}"),
                        _ => {}
                    }
                });
            }
        });
    }
    thread::scope(|s| {
        // the microphone is unplugged and plugged in again
        s.spawn(|| {
            let plug = || {
                let p = run("pw-loopback", &[
                    "-C", "nv_voice", "--capture-props", "{ stream.capture.sink = true }",
                    "--playback-props", "{ node.name = nv_usb_mic media.class = Audio/Source }",
                ]);
                wait("the plugged microphone", || exists("nv_usb_mic"));
                p.expect("pw-loopback")
            };
            let first = plug();
            // sample at which it was out and in again
            let (mut out, mut back) = (0, 0);
            let t0 = Instant::now();
            let now = || (t0.elapsed().as_secs_f32() * RATE as f32) as usize;
            let h = gespraech(Some("nv_usb_mic"), Some("nv_out"), || {
                sleep(Duration::from_secs(3));
                drop(first);
                out = now();
                sleep(Duration::from_secs(4));
                back = now();
                let again = plug();
                sleep(Duration::from_secs(4));
                drop(again);
            });
            println!("unplugged microphone: {:.1} s of {:.1} s, echo {}", h.secs(), h.took.as_secs_f32(), h.echo);
            if old {
                return;
            }
            assert!(h.whole(), "the pause is missing: {:.1} s of {:.1} s", h.secs(), h.took.as_secs_f32());
            assert!(peak(&h.mic[..out]) > 0.05, "nothing before the pause");
            assert!(peak(&h.mic[out + RATE as usize..back - RATE as usize]) < 0.01, "sound while it was unplugged");
            assert!(peak(&h.mic[h.mic.len() - 2 * RATE as usize..]) > 0.05, "nothing after it was plugged in again");
        });
        // the output of the other side is unplugged: the microphone goes on
        s.spawn(|| {
            let out = run("pw-loopback", &["--capture-props", "{ node.name = nv_headset media.class = Audio/Sink }", "-P", "nv_out"]).expect("pw-loopback");
            wait("the plugged output", || exists("nv_headset"));
            let h = gespraech(Some("nv_mic"), Some("nv_headset"), || {
                sleep(Duration::from_secs(2));
                drop(out);
                sleep(Duration::from_secs(3));
            });
            println!("unplugged output: {:.1} s of {:.1} s, echo {}", h.secs(), h.took.as_secs_f32(), h.echo);
            if old {
                return;
            }
            assert!(h.whole(), "{:.1} s of {:.1} s", h.secs(), h.took.as_secs_f32());
            assert!(!h.echo, "echo cancellation without an output");
            assert!(peak(&h.mic[h.mic.len() - RATE as usize..]) > 0.05, "nothing after the output went");
        });
    });
    drop(server);
}
