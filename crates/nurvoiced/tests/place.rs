//! Own jobs go to the fastest of this PC and its peers: a slow laptop hands
//! a long job to the faster home PC over the node API, takes a dictation
//! there too (the text comes back here), and transcribes itself when the
//! home PC is gone. No audio hardware: the engines are fakes.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nurvoice_base::asr_proto::AsrParams;
use nurvoice_base::audio::RATE;
use nurvoice_net::client::{Client, Route, TcpRoute};
use nurvoice_node::{BoxFuture, CancelToken, SpeedBook, TranscribeJob, Transcriber};
use nurvoice_proto::api::{ApiError, TranscriptionVerbose};
use nurvoice_proto::placement::NodeSpeed;
use nurvoiced::asr::Transcript;
use nurvoiced::config::NodeSettings;
use nurvoiced::node::{HostOptions, NodeHost};
use nurvoiced::place::{PeerPlacer, PlaceJob, Placement, Placer};
use nurvoiced::sync::Remote;

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nurvoice-place-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The home PC's engine: always hears the same sentence.
struct Home;

impl Transcriber for Home {
    fn status(&self) -> nurvoice_node::BackendStatus {
        nurvoice_node::BackendStatus {
            model: Some(nurvoice_proto::api::ModelStatus {
                name: "whisper-turbo".into(), loaded: true, backend: None, speakers: false,
            }),
            vram: None,
        }
    }

    fn transcribe<'a>(&'a self, _job: &'a TranscribeJob, _cancel: CancelToken) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Box::pin(async {
            let t = Transcript {
                text: "vom Heim-PC".into(),
                segments: vec![nurvoice_base::asr_proto::Segment::new(0, 900, "vom Heim-PC")],
                elapsed: Duration::from_millis(1),
            };
            Ok(nurvoiced::node::verbose(&t, "de", 1.0, "whisper-turbo"))
        })
    }
}

/// A home PC whose engine never finishes on its own and says when it was cancelled.
struct Hung(Arc<std::sync::atomic::AtomicBool>);

impl Transcriber for Hung {
    fn status(&self) -> nurvoice_node::BackendStatus {
        Home.status()
    }

    fn transcribe<'a>(&'a self, _job: &'a TranscribeJob, cancel: CancelToken) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Box::pin(async move {
            tokio::select! {
                _ = cancel.cancelled() => {
                    self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                    Err(ApiError::new(nurvoice_proto::api::ErrorCode::Cancelled, "cancelled"))
                }
                _ = tokio::time::sleep(Duration::from_secs(120)) => Err(ApiError::new(nurvoice_proto::api::ErrorCode::Internal, "never")),
            }
        })
    }
}

/// A node that reports `rate` for the model `whisper-turbo` in its `/health`.
fn home_pc(root: &std::path::Path, rate: f64) -> NodeHost {
    home_pc_with(root, rate, Arc::new(Home))
}

fn home_pc_with(root: &std::path::Path, rate: f64, engine: Arc<dyn Transcriber>) -> NodeHost {
    home_pc_of(root, rate, engine, vec![])
}

fn home_pc_of(root: &std::path::Path, rate: f64, engine: Arc<dyn Transcriber>, peers: Vec<nurvoiced::config::PeerSettings>) -> NodeHost {
    let node_dir = root.join("node");
    std::fs::create_dir_all(&node_dir).unwrap();
    let speed = NodeSpeed { rate, loaded: true, samples: 5, measured_at: nurvoice_sync::now_ms(), ..NodeSpeed::new("whisper-turbo") };
    std::fs::write(node_dir.join("speeds.json"), serde_json::to_vec(&std::collections::BTreeMap::from([("whisper-turbo".to_string(), speed)])).unwrap())
        .unwrap();
    let settings = NodeSettings {
        enabled: true,
        name: Some("home".into()),
        bind: vec!["127.0.0.1:0".into()],
        tls_bind: vec![],
        bonjour: false,
        iroh: false,
        peers,
        ..Default::default()
    };
    NodeHost::start(HostOptions { archive_root: root.to_path_buf(), settings, engine: Some(engine), daemon: None, watch: None }).unwrap()
}

/// The laptop's placer: its own model runs at `rate`, the home PC is its peer.
fn laptop(home: &NodeHost, rate: f64) -> PeerPlacer {
    let token = home.tokens().add("laptop", true, None).unwrap();
    let addr = home.reachable().local[0];
    let peer = Remote { route: Route::Tcp(TcpRoute::parse(&format!("http://{addr}"), None).unwrap()), token };
    let speeds = Arc::new(SpeedBook::in_memory());
    speeds.record_benchmark("whisper-turbo", 30.0, 30.0 / rate, nurvoice_sync::now_ms());
    let p = PeerPlacer::new_dictating_anywhere(vec![peer], speeds);
    p.attach(tokio::runtime::Handle::current(), Client::default());
    p
}

fn tone(secs: f32) -> Vec<f32> {
    (0..(secs * RATE as f32) as usize).map(|i| (i as f32 * 330.0 / RATE as f32 * std::f32::consts::TAU).sin() * 0.3).collect()
}

async fn place(p: &PeerPlacer, secs: f32, short: bool) -> Placement {
    let p = p.clone();
    tokio::task::spawn_blocking(move || {
        let samples = tone(secs);
        let params = AsrParams::default();
        p.place(&PlaceJob { samples: &samples, params: &params, model: "whisper-turbo", short, loaded: true, abort: None }).unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_laptop_gives_a_long_job_to_the_faster_home_pc_and_transcribes_itself_when_it_is_gone() {
    let root = dir("home");
    let home = home_pc(&root, 70.0);
    let laptop = laptop(&home, 3.0);

    // a long job: the home PC (70x) beats the laptop (3x), the text comes back here
    let Placement::Remote(p) = place(&laptop, 90.0, false).await else { panic!("the long job stayed on the laptop") };
    assert_eq!(p.transcript.text, "vom Heim-PC");
    assert_eq!(p.model, "whisper-turbo");
    assert_eq!(p.transcript.segments.len(), 1);

    // a dictation that is clearly faster there goes the same way and its text is returned to the caller
    assert!(matches!(place(&laptop, 6.0, true).await, Placement::Remote(p) if p.transcript.text == "vom Heim-PC"));
    // one that gains less than a second stays here: a long wait is not what a dictation needs
    assert!(matches!(place(&laptop, 3.0, true).await, Placement::Local), "3 s of audio takes 1 s here, the gain is under a second");

    // the home PC goes off: the job is done on the laptop, and the next one does not wait for it
    drop(home);
    assert!(matches!(place(&laptop, 90.0, false).await, Placement::Local), "falls back to itself");
    let t0 = std::time::Instant::now();
    assert!(matches!(place(&laptop, 90.0, false).await, Placement::Local));
    assert!(t0.elapsed() < Duration::from_millis(500), "a peer that failed is not asked again at once");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_that_is_not_faster_gets_nothing() {
    let root = dir("slow-home");
    let home = home_pc(&root, 70.0);
    // this PC is the faster one
    let laptop = laptop(&home, 200.0);
    assert!(matches!(place(&laptop, 90.0, false).await, Placement::Local));
    drop(home);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_dictation_goes_out_only_for_a_clear_gain() {
    use nurvoiced::place::dictation_goes_out;
    assert!(dictation_goes_out(4.0, 1.0));
    assert!(!dictation_goes_out(4.0, 3.0), "less than 30 % sooner");
    assert!(!dictation_goes_out(1.2, 0.3), "under a second sooner");
    assert!(dictation_goes_out(1.5, 0.4));
    assert!(!dictation_goes_out(10.0, 10.0));
}

/// The peer takes too long: the deadline is the time here plus a little, then the
/// dictation is transcribed here and the peer's job is cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dictation_at_a_peer_that_takes_too_long_runs_here_and_the_peer_job_is_cancelled() {
    let root = dir("hung-home");
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let home = home_pc_with(&root, 70.0, Arc::new(Hung(cancelled.clone())));
    let laptop = laptop(&home, 1.0);
    // a dictation uses only what is cached: the first one is done here and warms the cache
    assert!(matches!(place(&laptop, 6.0, true).await, Placement::Local));
    tokio::time::sleep(Duration::from_millis(500)).await;
    // 6 s of audio: 6 s here, 0.1 s at the peer on paper, so it goes out; the peer never answers
    let t0 = std::time::Instant::now();
    assert!(matches!(place(&laptop, 6.0, true).await, Placement::Local));
    let waited = t0.elapsed();
    assert!(waited < Duration::from_secs(9), "gave up at the local time plus a little, not after {waited:?}");
    assert!(waited >= Duration::from_secs(6), "and not before the time it takes here: {waited:?}");
    for _ in 0..40 {
        if cancelled.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(cancelled.load(std::sync::atomic::Ordering::SeqCst), "the job at the peer was cancelled");
    drop(home);
    let _ = std::fs::remove_dir_all(root);
}

/// A dictation goes only to a peer with a proven key; one reached by URL gets long jobs only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dictation_does_not_go_to_a_peer_reached_by_url_but_a_long_job_does() {
    let root = dir("url-home");
    let home = home_pc(&root, 70.0);
    let token = home.tokens().add("laptop", true, None).unwrap();
    let addr = home.reachable().local[0];
    let peer = Remote { route: Route::Tcp(TcpRoute::parse(&format!("http://{addr}"), None).unwrap()), token };
    let speeds = Arc::new(SpeedBook::in_memory());
    speeds.record_benchmark("whisper-turbo", 30.0, 30.0 / 3.0, nurvoice_sync::now_ms());
    let p = PeerPlacer::new(vec![peer], speeds);
    p.attach(tokio::runtime::Handle::current(), Client::default());
    assert!(matches!(place(&p, 6.0, true).await, Placement::Local), "6 s would be clearly faster there, but nothing proves who is there");
    assert!(matches!(place(&p, 90.0, false).await, Placement::Remote(_)));
    drop(home);
    let _ = std::fs::remove_dir_all(root);
}

/// A peer that answers `/health` only after `delay` (and nothing else).
async fn slow_health(delay: Duration) -> Remote {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                if sock.read(&mut buf).await.unwrap_or(0) == 0 {
                    return;
                }
                tokio::time::sleep(delay).await;
                let body = br#"{"protocol":1,"version":"t","roles":[]}"#;
                let head = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(body).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    Remote { route: Route::Tcp(TcpRoute::parse(&format!("http://127.0.0.1:{port}"), None).unwrap()), token: "t".into() }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_health_of_the_peers_is_asked_at_the_same_time() {
    let peers = vec![
        slow_health(Duration::from_millis(700)).await,
        slow_health(Duration::from_millis(700)).await,
        slow_health(Duration::from_millis(700)).await,
    ];
    let p = PeerPlacer::new_dictating_anywhere(peers, Arc::new(SpeedBook::in_memory()));
    p.attach(tokio::runtime::Handle::current(), Client::default());
    let t0 = std::time::Instant::now();
    assert!(matches!(place(&p, 90.0, false).await, Placement::Local));
    let took = t0.elapsed();
    assert!(took >= Duration::from_millis(600), "the answers were waited for: {took:?}");
    assert!(took < Duration::from_millis(1500), "three answers of 0.7 s took {took:?}: one after the other");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dictation_never_waits_for_a_health_answer_and_uses_what_is_cached() {
    let root = dir("cold");
    let home = home_pc(&root, 70.0);
    let laptop = laptop(&home, 3.0);
    // the cache is empty: the dictation is done here at once, though the peer is faster
    let t0 = std::time::Instant::now();
    assert!(matches!(place(&laptop, 6.0, true).await, Placement::Local));
    assert!(t0.elapsed() < Duration::from_millis(300), "no wait for /health: {:?}", t0.elapsed());
    // the answer was fetched meanwhile, so the next dictation knows the peer
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(matches!(place(&laptop, 6.0, true).await, Placement::Remote(_)));

    // a peer that answers after seconds holds a dictation up for no time at all
    let slow = PeerPlacer::new_dictating_anywhere(vec![slow_health(Duration::from_millis(1800)).await], Arc::new(SpeedBook::in_memory()));
    slow.attach(tokio::runtime::Handle::current(), Client::default());
    let t0 = std::time::Instant::now();
    assert!(matches!(place(&slow, 6.0, true).await, Placement::Local));
    assert!(t0.elapsed() < Duration::from_millis(300), "{:?}", t0.elapsed());
    drop(home);
    let _ = std::fs::remove_dir_all(root);
}

/// The one worker of a PC: busy while an own job waits for its place.
struct OneAtATime(Arc<tokio::sync::Mutex<()>>);

impl Transcriber for OneAtATime {
    fn status(&self) -> nurvoice_node::BackendStatus {
        Home.status()
    }

    fn transcribe<'a>(&'a self, job: &'a TranscribeJob, cancel: CancelToken) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Box::pin(async move {
            let _worker = self.0.lock().await;
            Home.transcribe(job, cancel).await
        })
    }
}

/// A server is faster on paper and hands jobs on to this very PC, whose
/// worker waits for the answer. The server knows who sent the job by the
/// token of a paired device, not by an older one that names none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_does_not_hand_a_job_back_to_the_pc_that_waits_for_it() {
    use nurvoice_net::route::{NodeTarget, Selector};
    use nurvoice_node::{ClientInfo, NetHandler, Node, NodeConfig};
    use nurvoice_proto::api::Roles;
    use nurvoice_proto::sync::DeviceId;
    use nurvoice_server::router::{Gate, Link, NodeEntry, Router, RouterConfig};
    use nurvoice_server::tokens::ConfigTokens;

    for (token, other) in [("paired", false), ("older", false), ("paired", true), ("older", true)] {
        let root = dir(&format!("returned-{token}-{other}"));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let peer = nurvoiced::config::PeerSettings { url, token: token.into(), ..Default::default() };
        let worker = Arc::new(tokio::sync::Mutex::new(()));
        let pc = home_pc_of(&root, 3.0, Arc::new(OneAtATime(worker.clone())), vec![peer]);
        let device = pc.list_ticket().device;

        let tokens = Arc::new(
            ConfigTokens::new()
                .with("paired", ClientInfo { device: Some(device), ..ClientInfo::own("pc") })
                .with("older", ClientInfo::own("pc before pairing")),
        );
        let speeds = Arc::new(SpeedBook::in_memory());
        speeds.record_benchmark("whisper-turbo", 700.0, 10.0, nurvoice_sync::now_ms());
        let node = |id: u8, speeds| {
            Node::builder(NodeConfig::new(DeviceId::from_bytes([id; 16]), "server", Roles::COMPUTE | Roles::ROUTER))
                .tokens(tokens.clone())
                .transcriber(Arc::new(Home))
                .speeds(speeds)
                .build()
        };
        let target = NodeTarget {
            device,
            token: pc.tokens().add("server", true, None).unwrap(),
            urls: vec![format!("http://{}", pc.reachable().local[0])],
            tls_sha256: None,
            iroh: None,
        };
        let mut nodes = vec![NodeEntry { name: "pc".into(), link: Link::Remote { target, foreign_token: None }, own: true }];
        if other {
            // slower than the PC, so only the second choice
            nodes.push(NodeEntry { name: "cpu".into(), link: Link::Local(node(8, Arc::default())), own: true });
        }
        let gate = Gate { tokens: tokens.clone(), local_without_token: false };
        let router = Router::new(RouterConfig::default(), nodes, Selector::new(Client::default()), gate.clone());
        let app = nurvoice_server::app::compose(&node(9, speeds), Some(&router), None, gate, tokens.clone());
        let server = tokio::spawn(nurvoice_net::server::serve_tcp(listener, NetHandler::for_router(app)));

        let busy = worker.lock().await;
        let placed = tokio::time::timeout(Duration::from_secs(10), place(pc.placer().unwrap(), 90.0, false)).await;
        let placed = placed.unwrap_or_else(|_| panic!("{token}: the PC and the server wait for each other"));
        assert_eq!(matches!(placed, Placement::Remote(_)), other, "{token}");
        drop(busy);
        server.abort();
        drop(pc);
        let _ = std::fs::remove_dir_all(root);
    }
}
