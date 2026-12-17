//! The D-Bus adapter and the local socket serve the same `Handler`: every
//! method called through `busctl` on a private bus and through the socket
//! client reaches the handler as the same `Request` and returns the same data.
//! Needs `dbus-daemon` and `busctl`; skips without them.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use nurvoice_base::ai::{AiConfig, AiTestResult, ProviderKind, Secret};
use nurvoice_base::ipc::{
    Error, GpuReport, Handler, MicStats, MicTestResult, Pong, Request, Response, StatusInfo, VERSION,
};
use nurvoice_base::ports::InputDevice;
use nurvoice_ipc::{Client, ClientError, Server, remove_socket};
use nurvoice_platform::linux::dbus;
use serde_json::{Value, json};

#[derive(Default)]
struct Fake {
    seen: Mutex<Vec<Request>>,
}

impl Handler for Fake {
    fn handle(&self, req: Request) -> Result<Response, Error> {
        self.seen.lock().unwrap().push(req.clone());
        Ok(match req {
            Request::Ping => Response::Pong(Pong { protocol: VERSION, daemon: "test".into(), pid: 42 }),
            Request::List { limit, .. } => Response::Recordings(json!([{"id": 1, "kind": "memo", "limit": limit}])),
            Request::TranscribeNow { .. } | Request::SetShare { .. } | Request::Retranscribe { .. } | Request::Shutdown => Response::Done,
            Request::Timeline { .. } => Response::Timeline(json!([{"reason":"saved", "at_ms":5}])),
            Request::Transcripts { id } => Response::Transcripts(json!([{"recording": id, "text": "hallo"}])),
            Request::CaptureHotkey { .. } => Response::Hotkey("ctrl+alt+y".into()),
            Request::MicTestStart { mic, .. } if mic == "broken" => return Err(Error::failed("no such microphone")),
            Request::MicTestStart { .. } => Response::Done,
            Request::MicTestLevel => Response::Level(0.25),
            Request::MicTestStop => Response::MicTest(MicTestResult {
                stats: MicStats { secs: 2.0, peak_db: -3.5, speech_db: -20.0, noise_db: -61.0, clipped_pct: 0.0, wav: "/t.wav".into() },
                text: Some("hallo welt".into()),
                error: None,
            }),
            Request::Status => Response::Status(StatusInfo { mic_test: true, gpu_idle_secs: Some(12), meeting: Some(Box::new(Default::default())), ..Default::default() }),
            Request::ListAudioApps => Response::AudioApps(vec![]),
            Request::MeetingDefaults { .. } => Response::MeetingDefaults(Box::new(Default::default())),
            Request::MeetingLevels => Response::MeetingLevels(Default::default()),
            Request::MeetingStart { .. } | Request::MeetingUpdate { .. } | Request::MeetingStop | Request::ForgetNames { .. } => Response::Done,
            Request::ListMicrophones => Response::Microphones(vec![InputDevice { id: "alsa_input.x".into(), name: "X".into() }]),
            Request::GpuInfo => Response::Gpu(Some(GpuReport { name: "RTX".into(), vram_total_mb: 8192, vram_free_mb: None, vendor: Default::default(), asr_variants: vec![] })),
            Request::AiTest { config, .. } if config.url.contains("broken") => return Err(Error::failed("keine Verbindung zum Anbieter")),
            Request::AiTest { config, api_key } => Response::AiTest(AiTestResult {
                title: format!("{} {}", config.title_model, api_key.map_or("keyring".into(), |k| k.0)),
                elapsed_ms: 5,
            }),
            Request::AiModels { config, .. } => Response::AiModels(vec![config.url, "claude-haiku-5-5".into()]),
            Request::Resummarize { id } if id <= 0 => return Err(Error::invalid("keine Aufnahme")),
            Request::Resummarize { .. } => Response::Done,
            Request::AccelTest { .. } => return Err(Error::failed("not over D-Bus")),
            Request::KeepAsNote { id } if id <= 0 => return Err(Error::failed("der Notizordner ist aus")),
            Request::KeepAsNote { id } => Response::Note(format!("2026/11/2026-11-14 0930 snippet {id}.md")),
            Request::SetTags { .. } | Request::ShowVersion { .. } | Request::SetVault { .. } => Response::Done,
            // socket only, no D-Bus method
            Request::Diagnose { .. }
            | Request::TranscribeFile { .. }
            | Request::Delete { .. }
            | Request::DeleteAudio { .. }
            | Request::DeleteAll
            | Request::Restore { .. }
            | Request::EmptyTrash
            | Request::Export { .. }
            | Request::SetSpeakers { .. }
            | Request::Pair { .. }
            | Request::PairPeer { .. }
            | Request::Unpair { .. }
            | Request::PairedClients
            | Request::SyncNow
            | Request::CancelAi { .. }
            | Request::Subscribe { .. } => return Err(Error::invalid("not over D-Bus")),
        })
    }
}

/// A private session bus; killed on drop.
struct Bus {
    child: Child,
    address: String,
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn private_bus() -> Option<Bus> {
    let mut child = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut address = String::new();
    BufReader::new(child.stdout.take()?).read_line(&mut address).ok()?;
    Some(Bus { child, address: address.trim().to_string() })
}

/// What `busctl` got back: the single return value (JSON strings decoded when
/// `json` is set), Null for a void method, or the error text.
fn busctl(bus: &Bus, method: &str, args: &[&str], json: bool) -> Result<Value, String> {
    let out = Command::new("busctl")
        .arg(format!("--address={}", bus.address))
        .args(["--json=short", "--timeout=10", "call", dbus::BUS_NAME, dbus::PATH, "org.nurrobin.NurVoice1", method])
        .args(args)
        .output()
        .expect("busctl");
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    if out.stdout.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    let v: Value = serde_json::from_slice(&out.stdout).expect("busctl JSON");
    let data = v["data"].get(0).cloned().unwrap_or(Value::Null);
    Ok(match (json, data) {
        (true, Value::String(s)) => serde_json::from_str(&s).expect("method returns JSON"),
        (_, d) => d,
    })
}

/// The `data` part of a socket answer, Null for `Done`.
fn socket(c: &mut Client, req: &Request) -> Result<Value, String> {
    match c.call(req) {
        Ok(Response::Done) => Ok(Value::Null),
        Ok(r) => Ok(serde_json::to_value(&r).unwrap()["data"].clone()),
        Err(ClientError::Daemon(e)) => Err(e.message),
        Err(e) => panic!("socket: {e}"),
    }
}

#[test]
fn every_method_answers_the_same_on_both_ways() {
    let Some(bus) = private_bus() else {
        eprintln!("skipped: no dbus-daemon");
        return;
    };
    // the only test in this binary, so no other thread reads the environment
    unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &bus.address) };

    let dir = std::env::temp_dir().join(format!("nurvoice-dbus-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let addr = dir.join("nurvoice.sock").to_string_lossy().into_owned();
    let fake = Arc::new(Fake::default());
    Server::bind(&addr).unwrap().spawn(fake.clone()).unwrap();
    dbus::serve(fake.clone()).unwrap();
    let mut client = Client::connect_to(&addr).unwrap();

    // method, busctl arguments, whether D-Bus returns JSON text, the same request
    let cases: Vec<(&str, Vec<&str>, bool, Request)> = vec![
        ("Ping", vec![], true, Request::Ping),
        ("List", vec!["u", "20"], true, Request::list(20)),
        ("TranscribeNow", vec!["x", "0"], false, Request::TranscribeNow { id: None }),
        ("TranscribeNow", vec!["x", "7"], false, Request::TranscribeNow { id: Some(7) }),
        ("Retranscribe", vec!["xs", "7", r#"{"beam_size":1}"#], false, Request::Retranscribe { id: 7, params: json!({"beam_size": 1}) }),
        ("Retranscribe", vec!["xs", "7", ""], false, Request::Retranscribe { id: 7, params: Value::Null }),
        ("Timeline", vec!["x", "7"], true, Request::Timeline { id: 7 }),
        ("Transcripts", vec!["x", "7"], true, Request::Transcripts { id: 7 }),
        ("CaptureHotkey", vec!["u", "5"], false, Request::CaptureHotkey { timeout_secs: 5 }),
        ("MicTestStart", vec!["sdb", "", "6", "true"], false, Request::MicTestStart { mic: String::new(), gain_db: 6.0, denoise: true }),
        ("MicTestStart", vec!["sdb", "broken", "0", "false"], false, Request::MicTestStart { mic: "broken".into(), gain_db: 0.0, denoise: false }),
        ("MicTestLevel", vec![], false, Request::MicTestLevel),
        ("MicTestStop", vec![], true, Request::MicTestStop),
        ("Status", vec![], true, Request::Status),
        ("ListMicrophones", vec![], true, Request::ListMicrophones),
        ("ListAudioApps", vec![], true, Request::ListAudioApps),
        ("MeetingDefaults", vec!["s", "null"], true, Request::MeetingDefaults { source: None }),
        ("MeetingStart", vec!["sss", r#"{"type":"desktop"}"#, r#"["Sam"]"#, r#""Alex""#], false, Request::MeetingStart { source: Some(nurvoice_base::meeting::MeetingSource::Desktop), names: Some(vec!["Sam".into()]), me: Some("Alex".into()) }),
        ("MeetingUpdate", vec!["sss", "null", "[]", "null"], false, Request::MeetingUpdate { source: None, names: Some(vec![]), me: None }),
        ("MeetingLevels", vec![], true, Request::MeetingLevels),
        ("MeetingStop", vec![], false, Request::MeetingStop),
        ("ForgetNames", vec!["s", "null"], false, Request::ForgetNames { source: None }),
        ("GpuInfo", vec![], true, Request::GpuInfo),
        ("Shutdown", vec![], false, Request::Shutdown),
    ];
    let ai = AiConfig {
        provider: Some(ProviderKind::Anthropic),
        url: "http://127.0.0.1:9".into(),
        title_model: "claude-haiku-5-5".into(),
        ..Default::default()
    };
    let ai_json = serde_json::to_string(&ai).unwrap();
    let broken = AiConfig { url: "http://broken".into(), ..ai.clone() };
    let broken_json = serde_json::to_string(&broken).unwrap();
    let ai_cases: Vec<(&str, Vec<&str>, bool, Request)> = vec![
        ("AiTest", vec!["ss", &ai_json, ""], true, Request::AiTest { config: ai.clone(), api_key: None }),
        ("AiTest", vec!["ss", &ai_json, "sk-1"], true, Request::AiTest { config: ai.clone(), api_key: Some(Secret("sk-1".into())) }),
        ("AiTest", vec!["ss", &broken_json, ""], true, Request::AiTest { config: broken.clone(), api_key: None }),
        ("AiModels", vec!["ss", &ai_json, ""], true, Request::AiModels { config: ai.clone(), api_key: None }),
        ("Resummarize", vec!["x", "7"], false, Request::Resummarize { id: 7 }),
        ("Resummarize", vec!["x", "0"], false, Request::Resummarize { id: 0 }),
        ("KeepAsNote", vec!["x", "7"], false, Request::KeepAsNote { id: 7 }),
        ("KeepAsNote", vec!["x", "0"], false, Request::KeepAsNote { id: 0 }),
    ];
    let mut kinds = std::collections::HashSet::new();
    for (method, args, json, req) in cases.into_iter().chain(ai_cases) {
        let via_bus = busctl(&bus, method, &args, json);
        let via_socket = socket(&mut client, &req);
        match (&via_bus, &via_socket) {
            (Ok(b), Ok(s)) => assert_eq!(b, s, "{method}"),
            // busctl prefixes the error text with its own words
            (Err(b), Err(s)) => assert!(b.contains(s.as_str()), "{method}: {b} / {s}"),
            _ => panic!("{method}: D-Bus {via_bus:?}, socket {via_socket:?}"),
        }
        let seen = fake.seen.lock().unwrap();
        let n = seen.len();
        assert!(n >= 2, "{method} reached the handler twice");
        assert_eq!(seen[n - 2], req, "{method} over D-Bus");
        assert_eq!(seen[n - 1], req, "{method} over the socket");
        kinds.insert(std::mem::discriminant(&req));
        // Shutdown ends the socket connection
        if matches!(req, Request::Shutdown) {
            client = Client::connect_to(&addr).unwrap();
        }
    }
    assert_eq!(kinds.len(), 25, "every request type was compared");
    assert!(busctl(&bus, "MeetingStart", &["sss", "invalid", "null", "null"], false).is_err());
    assert_eq!(client.ping().unwrap().pid, 42);
    remove_socket(&addr);
    let _ = std::fs::remove_dir_all(&dir);
}
