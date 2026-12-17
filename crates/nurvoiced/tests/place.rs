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

/// A node that reports `rate` for the model `whisper-turbo` in its `/health`.
fn home_pc(root: &std::path::Path, rate: f64) -> NodeHost {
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
        ..Default::default()
    };
    NodeHost::start(HostOptions { archive_root: root.to_path_buf(), settings, engine: Some(Arc::new(Home)), daemon: None, watch: None }).unwrap()
}

/// The laptop's placer: its own model runs at `rate`, the home PC is its peer.
fn laptop(home: &NodeHost, rate: f64) -> PeerPlacer {
    let token = home.tokens().add("laptop", true, None).unwrap();
    let addr = home.reachable().local[0];
    let peer = Remote { route: Route::Tcp(TcpRoute::parse(&format!("http://{addr}"), None).unwrap()), token };
    let speeds = Arc::new(SpeedBook::in_memory());
    speeds.record_benchmark("whisper-turbo", 30.0, 30.0 / rate, nurvoice_sync::now_ms());
    let p = PeerPlacer::new(vec![peer], speeds);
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

    // a dictation goes the same way and its text is returned to the caller
    assert!(matches!(place(&laptop, 3.0, true).await, Placement::Remote(p) if p.transcript.text == "vom Heim-PC"));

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
