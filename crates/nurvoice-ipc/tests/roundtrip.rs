//! Server and client over a real socket in a temp dir, with a fake handler
//! that answers every request type.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use nurvoice_base::ipc::{
    Error, ErrorKind, GpuReport, Handler, MicStats, MicTestResult, Pong, Request, Response, StatusInfo, VERSION,
};
use nurvoice_base::ports::InputDevice;
use nurvoice_ipc::{Client, ClientError, Server, remove_socket};
use serde_json::{Value, json};

#[derive(Default)]
struct Fake {
    seen: Mutex<Vec<Request>>,
}

fn stats() -> MicStats {
    MicStats { secs: 2.5, peak_db: -4.0, speech_db: -22.0, noise_db: -58.0, clipped_pct: 0.0, wav: "/tmp/t.wav".into() }
}

impl Handler for Fake {
    fn handle(&self, req: Request) -> Result<Response, Error> {
        self.seen.lock().unwrap().push(req.clone());
        Ok(match req {
            Request::Ping => Response::Pong(Pong { protocol: VERSION, daemon: "test".into(), pid: 7 }),
            Request::List { limit, .. } => Response::Recordings(json!([{"id": 1, "limit": limit}])),
            Request::TranscribeNow { .. } | Request::SetShare { .. } => Response::Done,
            Request::TranscribeFile { language, model, .. } => Response::Transcription {
                text: "hello".into(),
                language: language.unwrap_or_else(|| "auto".into()),
                model: model.unwrap_or_else(|| "default".into()),
                segments: vec![nurvoice_base::asr_proto::Segment::new(0, 500, "hello")],
            },
            Request::Retranscribe { params, .. } if !params.is_object() && !params.is_null() => {
                return Err(Error::invalid("params must be a JSON object"));
            }
            Request::Retranscribe { .. } => Response::Done,
            Request::Timeline { .. } => Response::Timeline(json!([{"reason":"saved", "at_ms":5}])),
            Request::Transcripts { id } => Response::Transcripts(json!([{"recording": id, "text": "hallo"}])),
            Request::CaptureHotkey { timeout_secs } => {
                std::thread::sleep(Duration::from_millis(50 * timeout_secs as u64));
                Response::Hotkey("ctrl+a".into())
            }
            Request::MicTestStart { mic, .. } if mic == "broken" => return Err(Error::failed("no such microphone")),
            Request::MicTestStart { .. } => Response::Done,
            Request::MicTestLevel => Response::Level(0.5),
            Request::MicTestStop => Response::MicTest(MicTestResult { stats: stats(), text: Some("hallo welt".into()), error: None }),
            Request::Status => Response::Status(StatusInfo { long_recording: true, queued_job_running: Some(3), ..Default::default() }),
            Request::ListMicrophones => Response::Microphones(vec![InputDevice { id: "alsa_input.usb-mic".into(), name: "USB Mic".into() }]),
            Request::GpuInfo => Response::Gpu(Some(GpuReport { name: "RTX 3070 Ti".into(), vram_total_mb: 8192, vram_free_mb: Some(5000), vendor: Default::default(), asr_variants: vec![] })),
            Request::Shutdown | Request::Resummarize { .. } => Response::Done,
            Request::AiTest { .. } => Response::AiTest(nurvoice_base::ai::AiTestResult { title: "Test".into(), elapsed_ms: 1 }),
            Request::AiModels { .. } => Response::AiModels(vec!["m".into()]),
            Request::AccelTest { variant, .. } => Response::AccelTest(nurvoice_base::ipc::AccelTestResult {
                passed: variant == "vulkan",
                wer: 0.0,
                errors: 0,
                words: 3,
                heard: "a b c".into(),
                expected: "a b c".into(),
                elapsed_ms: 2,
                cpu_ms: None,
            }),
            Request::KeepAsNote { id } => Response::Note(format!("2026/11/{id}.md")),
            Request::SetTags { .. } | Request::ShowVersion { .. } | Request::SetVault { .. } => Response::Done,
            Request::Diagnose { .. } => Response::Diagnose(nurvoice_base::ipc::DiagnoseInfo { path: "/d/x.zip".into(), files: vec![] }),
            Request::ListAudioApps => Response::AudioApps(vec![]),
            Request::Delete { .. } | Request::DeleteAudio { .. } => Response::Deleted(1),
            Request::DeleteAll => Response::Deleted(3),
            Request::Restore { .. } => Response::Done,
            Request::EmptyTrash => Response::Deleted(2),
            Request::Export { dir, .. } => {
                Response::Export(nurvoice_base::ipc::ExportInfo { path: format!("{dir}/NurVoice export"), notes: 1, audio: 1 })
            }
            Request::MeetingStart { .. }
            | Request::MeetingUpdate { .. }
            | Request::MeetingStop
            | Request::ForgetNames { .. }
            | Request::SetSpeakers { .. } => {
                Response::Done
            }
            Request::MeetingDefaults { .. } => Response::MeetingDefaults(Box::default()),
            Request::MeetingLevels => Response::MeetingLevels(Default::default()),
            Request::Pair { name, .. } => Response::Pairing(nurvoice_base::ipc::PairingInfo {
                uri: "NURVOICE://PAIR/NV1X".into(),
                code: "NV1X".into(),
                node: "desk".into(),
                client: name,
                expires_at: 600,
                valid_for_secs: 600,
            }),
            Request::PairPeer { .. } => Response::Peer(nurvoice_base::ipc::PeerEntry {
                device: None,
                node: "desk".into(),
                url: "https://192.0.2.20:7473".into(),
                fingerprint: Some("ab".repeat(32)),
                iroh: None,
                relays: vec![],
                token: "t".into(),
            }),
            Request::Unpair { .. } => Response::Done,
            Request::PairedClients => Response::PairedClients(vec![]),
            Request::SyncNow | Request::CancelAi { .. } => Response::Done,
            // the transport answers it through `Handler::subscribe`
            Request::Recording { .. } => Response::Recordings(serde_json::json!([])),
            Request::Shown { .. } => Response::Done,
            Request::Subscribe { .. } => return Err(Error::invalid("handle never sees Subscribe")),
        })
    }
}

/// A socket file in a fresh temp dir; on Windows a named pipe, the only
/// address the daemon listens on there.
#[cfg(windows)]
fn temp_addr(tag: &str) -> String {
    format!(r"\\.\pipe\nurvoice-ipc-test-{}-{tag}", std::process::id())
}

#[cfg(not(windows))]
fn temp_addr(tag: &str) -> String {
    let dir = std::env::temp_dir().join(format!("nurvoice-ipc-test-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("nurvoice.sock").to_string_lossy().into_owned()
}

impl nurvoice_ipc::LocalApi for Fake {
    fn local(&self, method: &str, path: &str, body: &[u8]) -> (u16, Value) {
        assert_eq!((method,path), ("POST", "/local/v1/devices/renew"));
        assert_eq!(serde_json::from_slice::<Value>(body).unwrap(), json!({"confirm":true}));
        (200, json!({"restart_required":true}))
    }
}

#[test]
fn renewal_uses_http_on_the_owner_socket_and_keeps_legacy_ipc() {
    let addr = temp_addr("renew");
    let fake = Arc::new(Fake::default());
    Server::bind(&addr).unwrap().spawn_local(fake.clone()).unwrap();
    nurvoice_ipc::request_renewal(&addr).unwrap();
    assert!(fake.seen.lock().unwrap().is_empty());
    assert_eq!(Client::connect_to(&addr).unwrap().ping().unwrap().pid,7);
    remove_socket(&addr);
}

#[test]
fn every_request_over_the_socket() {
    let addr = temp_addr("all");
    let fake = Arc::new(Fake::default());
    Server::bind(&addr).unwrap().spawn(fake.clone()).unwrap();
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&addr).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "only the owner may connect");
    }

    let mut c = Client::connect_to(&addr).unwrap();
    assert_eq!(c.ping().unwrap(), Pong { protocol: VERSION, daemon: "test".into(), pid: 7 });
    assert_eq!(c.list(20).unwrap(), json!([{"id": 1, "limit": 20}]));
    c.transcribe_now(None).unwrap();
    c.transcribe_now(Some(4)).unwrap();
    let file = Request::TranscribeFile { path: "/tmp/a.opus".into(), language: Some("en".into()), model: None, keep: false };
    assert!(matches!(c.call(&file).unwrap(), Response::Transcription { language, segments, .. } if language == "en" && segments[0].end_ms == 500));
    c.retranscribe(4, json!({"beam_size": 1})).unwrap();
    assert_eq!(c.timeline(4).unwrap()[0]["reason"], "saved");
    assert_eq!(c.transcripts(4).unwrap()[0]["text"], "hallo");
    assert_eq!(c.capture_hotkey(1).unwrap(), "ctrl+a");
    c.mic_test_start("", 6.0, true).unwrap();
    // the level poll reuses one connection
    for _ in 0..20 {
        assert_eq!(c.mic_test_level().unwrap(), 0.5);
    }
    let r = c.mic_test_stop().unwrap();
    assert_eq!(r.text.as_deref(), Some("hallo welt"));
    assert_eq!(r.stats, stats());
    let st = c.status().unwrap();
    assert!(st.long_recording && st.recording());
    assert_eq!(st.queued_job_running, Some(3));
    assert_eq!(c.list_microphones().unwrap()[0].id, "alsa_input.usb-mic");
    assert_eq!(c.gpu_info().unwrap().unwrap().vram_free_mb, Some(5000));
    assert!(c.accel_test("vulkan", "").unwrap().passed);
    c.shutdown().unwrap();

    let seen = fake.seen.lock().unwrap();
    assert!(seen.contains(&Request::MicTestStart { mic: String::new(), gain_db: 6.0, denoise: true }));
    assert!(seen.contains(&Request::TranscribeNow { id: None }));
    assert!(seen.contains(&Request::Retranscribe { id: 4, params: json!({"beam_size": 1}) }));
    let kinds: std::collections::HashSet<_> = seen.iter().map(std::mem::discriminant).collect();
    assert_eq!(kinds.len(), 16, "every request type reached the handler: {seen:?}");
    drop(seen);
    remove_socket(&addr);
}

#[test]
fn errors_reach_the_client() {
    let addr = temp_addr("err");
    Server::bind(&addr).unwrap().spawn(Arc::new(Fake::default())).unwrap();
    let mut c = Client::connect_to(&addr).unwrap();
    match c.mic_test_start("broken", 0.0, false) {
        Err(ClientError::Daemon(e)) => assert_eq!((e.kind, e.message.as_str()), (ErrorKind::Failed, "no such microphone")),
        other => panic!("{other:?}"),
    }
    match c.retranscribe(1, json!("x")) {
        Err(ClientError::Daemon(e)) => assert_eq!(e.kind, ErrorKind::InvalidArgs),
        other => panic!("{other:?}"),
    }
    // the connection survives errors
    assert_eq!(c.mic_test_level().unwrap(), 0.5);
    // a hand-written line of another protocol version
    let req: Value = json!({"v": 99, "method": "Ping"});
    let raw = raw_call(&addr, &req.to_string());
    assert!(raw.contains(r#""kind":"Version""#), "{raw}");
    remove_socket(&addr);
}

/// Sends one line without the client and returns the answer line.
fn raw_call(addr: &str, line: &str) -> String {
    use interprocess::local_socket::traits::Stream as _;
    use interprocess::local_socket::{GenericFilePath, Stream, ToFsName};
    use std::io::{BufRead, BufReader, Write};
    let mut s = Stream::connect(addr.to_fs_name::<GenericFilePath>().unwrap()).unwrap();
    s.write_all(format!("{line}\n").as_bytes()).unwrap();
    let mut out = String::new();
    BufReader::new(s).read_line(&mut out).unwrap();
    out
}

#[cfg(unix)]
#[test]
fn single_instance_and_stale_socket() {
    let addr = temp_addr("lock");
    let first = Server::bind(&addr).unwrap();
    assert!(matches!(Server::bind(&addr), Err(nurvoice_ipc::BindError::AlreadyRunning(_))));

    drop(first);

    // a crashed daemon leaves its socket file behind: nobody answers there
    let stale = temp_addr("stale");
    {
        let l = std::os::unix::net::UnixListener::bind(&stale).unwrap();
        drop(l); // closes the socket but leaves the file, like a kill -9
    }
    assert!(std::path::Path::new(&stale).exists());
    let srv = Server::bind(&stale).expect("stale socket is replaced");
    srv.spawn(Arc::new(Fake::default())).unwrap();
    assert_eq!(Client::connect_to(&stale).unwrap().ping().unwrap().pid, 7);

    // a regular file at the address is never deleted
    let file = temp_addr("file");
    std::fs::write(&file, "keep").unwrap();
    assert!(matches!(Server::bind(&file), Err(nurvoice_ipc::BindError::Io(_))));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
    remove_socket(&stale);
}

#[test]
fn nobody_listening_is_unreachable() {
    let addr = temp_addr("none");
    assert!(matches!(Client::connect_to(&addr), Err(ClientError::Unreachable(_))));
}

#[test]
fn concurrent_clients_do_not_block_each_other() {
    let addr = temp_addr("conc");
    Server::bind(&addr).unwrap().spawn(Arc::new(Fake::default())).unwrap();
    // one client waits in CaptureHotkey (1 s), the other polls meanwhile
    let a2 = addr.clone();
    let slow = std::thread::spawn(move || Client::connect_to(&a2).unwrap().capture_hotkey(20).unwrap());
    let t = std::time::Instant::now();
    let mut c = Client::connect_to(&addr).unwrap();
    for _ in 0..10 {
        c.mic_test_level().unwrap();
    }
    assert!(t.elapsed() < Duration::from_millis(500));
    assert_eq!(slow.join().unwrap(), "ctrl+a");
    remove_socket(&addr);
}

#[test]
fn a_late_answer_does_not_leak_into_the_next_call() {
    let addr = temp_addr("late");
    Server::bind(&addr).unwrap().spawn(Arc::new(Fake::default())).unwrap();
    let mut c = Client::connect_to(&addr).unwrap();
    // the fake answers after 1 s; the client gives up after 100 ms
    let r = c.call_timeout(&Request::CaptureHotkey { timeout_secs: 20 }, Duration::from_millis(100));
    assert!(matches!(r, Err(ClientError::Io(_))), "{r:?}");
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(c.ping().unwrap().pid, 7, "the next call gets its own answer, not the late hotkey");
}

/// The Windows path (named pipes have no read timeouts): answers arrive
/// through a read thread, a timeout reconnects, and a late answer is lost.
#[test]
fn the_read_thread_path_times_out_and_recovers() {
    let addr = temp_addr("thread");
    Server::bind(&addr).unwrap().spawn(Arc::new(Fake::default())).unwrap();
    let mut c = Client::connect_to(&addr).unwrap().with_read_thread();
    assert_eq!(c.ping().unwrap().pid, 7);
    let t = std::time::Instant::now();
    let r = c.call_timeout(&Request::CaptureHotkey { timeout_secs: 20 }, Duration::from_millis(100));
    assert!(matches!(&r, Err(ClientError::Io(e)) if e.kind() == std::io::ErrorKind::TimedOut), "{r:?}");
    assert!(t.elapsed() < Duration::from_millis(900), "gave up after the timeout, not after the answer");
    assert_eq!(c.ping().unwrap().pid, 7, "reconnected at once");
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(c.ping().unwrap().pid, 7, "the late hotkey never shows up");
    assert_eq!(c.capture_hotkey(1).unwrap(), "ctrl+a");
    remove_socket(&addr);
}

/// Hands each subscriber a channel and keeps the senders, so a test can push.
#[derive(Default)]
struct Pusher {
    subs: Mutex<Vec<(bool, std::sync::mpsc::Sender<nurvoice_base::ipc::Event>)>>,
}

impl Handler for Pusher {
    fn handle(&self, req: Request) -> Result<Response, Error> {
        Ok(match req {
            Request::Status => Response::Status(StatusInfo::default()),
            Request::List { limit, brief, .. } => Response::Recordings(json!([{"id": 1, "limit": limit, "brief": brief}])),
            _ => Response::Done,
        })
    }

    fn subscribe(&self, levels: bool, _app: bool) -> Result<std::sync::mpsc::Receiver<nurvoice_base::ipc::Event>, Error> {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(nurvoice_base::ipc::Event::Status(StatusInfo::default())).unwrap();
        self.subs.lock().unwrap().push((levels, tx));
        Ok(rx)
    }
}

impl Pusher {
    fn push(&self, ev: nurvoice_base::ipc::Event) {
        self.subs.lock().unwrap().retain(|(_, tx)| tx.send(ev.clone()).is_ok());
    }
    fn wait_for(&self, n: usize) {
        for _ in 0..200 {
            if self.subs.lock().unwrap().len() >= n {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("no subscriber");
    }
}

#[test]
fn a_subscribed_connection_gets_pushed_events_while_others_keep_asking() {
    use nurvoice_base::ipc::{Event, LevelSteps};
    let addr = temp_addr("events");
    let pusher = Arc::new(Pusher::default());
    Server::bind(&addr).unwrap().spawn(pusher.clone()).unwrap();
    let mut events = Client::connect_to(&addr).unwrap().subscribe(true).unwrap();
    assert_eq!(events.next_event().unwrap(), Some(Event::Status(StatusInfo::default())), "the current status comes first");
    pusher.wait_for(1);
    assert!(pusher.subs.lock().unwrap()[0].0, "levels asked for");
    // a client on another connection, old style, is not disturbed
    let mut c = Client::connect_to(&addr).unwrap();
    assert_eq!(c.list(5).unwrap(), json!([{"id": 1, "limit": 5, "brief": false}]));
    pusher.push(Event::Recording(json!({"id": 9, "status": "done"})));
    pusher.push(Event::Levels(LevelSteps { mic: 3, other: 30 }));
    pusher.push(Event::Transcript { id: 9 });
    assert_eq!(events.next_event().unwrap(), Some(Event::Recording(json!({"id": 9, "status": "done"}))));
    assert_eq!(events.next_event().unwrap(), Some(Event::Levels(LevelSteps { mic: 3, other: 30 })));
    assert_eq!(events.next_event().unwrap(), Some(Event::Transcript { id: 9 }));
    // the handler gives up on the stream: the client sees its end
    pusher.push(Event::Lagged);
    pusher.subs.lock().unwrap().clear();
    assert_eq!(events.next_event().unwrap(), Some(Event::Lagged));
    assert_eq!(events.next_event().unwrap(), None);
    assert_eq!(c.status().unwrap(), StatusInfo::default());
    remove_socket(&addr);
}

#[test]
fn a_client_that_went_away_is_dropped_at_the_next_event() {
    use nurvoice_base::ipc::Event;
    let addr = temp_addr("gone");
    let pusher = Arc::new(Pusher::default());
    Server::bind(&addr).unwrap().spawn(pusher.clone()).unwrap();
    drop(Client::connect_to(&addr).unwrap().subscribe(false).unwrap());
    pusher.wait_for(1);
    // the first write may still land in the socket buffer; a later one fails
    for _ in 0..50 {
        pusher.push(Event::Config);
        if pusher.subs.lock().unwrap().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(pusher.subs.lock().unwrap().is_empty(), "the stream thread ended and dropped its receiver");
    remove_socket(&addr);
}

/// A daemon from before events: `Subscribe` is an unknown method there, and
/// a new client can tell that from a broken connection.
#[test]
fn a_daemon_without_events_refuses_subscribe_and_keeps_answering() {
    let addr = temp_addr("noevents");
    Server::bind(&addr).unwrap().spawn(Arc::new(Fake::default())).unwrap();
    match Client::connect_to(&addr).unwrap().subscribe(false) {
        Err(ClientError::Daemon(e)) => assert_eq!(e.kind, ErrorKind::InvalidArgs),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("subscribed to a handler without events"),
    }
    // the line an old daemon gets for an unknown method
    let raw = raw_call(&addr, r#"{"v":1,"method":"Subscribe","params":{"levels":false}}"#);
    assert!(raw.contains(r#""kind":"InvalidArgs""#), "{raw}");
    let mut c = Client::connect_to(&addr).unwrap();
    assert!(c.ping().is_ok());
    remove_socket(&addr);
}
