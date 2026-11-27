//! The daemon's idle rule (tests/idle-measure.sh) for the node API: a node
//! without iroh and Bonjour does not wake while nobody calls, nor after a
//! peer it cannot reach had its one retry. A test binary of its own, so
//! its "node" thread is the only one in the process.
#![cfg(target_os = "linux")]

use std::sync::Arc;
use std::time::Duration;

use nurvoice_node::{BoxFuture, CancelToken, TranscribeJob, Transcriber};
use nurvoice_proto::api::{ApiError, ErrorCode, TranscriptionVerbose};
use nurvoiced::config::NodeSettings;
use nurvoiced::node::{HostOptions, NodeHost};

struct NoEngine;

impl Transcriber for NoEngine {
    fn transcribe<'a>(&'a self, _job: &'a TranscribeJob, _cancel: CancelToken) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Box::pin(async { Err(ApiError::new(ErrorCode::ModelUnavailable, "none")) })
    }
}

/// The tests measure the thread named "node": one node at a time.
static ONE_NODE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Context switches of the thread named `name`.
fn switches(name: &str) -> Option<u64> {
    for t in std::fs::read_dir("/proc/self/task").ok()?.flatten() {
        let comm = std::fs::read_to_string(t.path().join("comm")).unwrap_or_default();
        if comm.trim() == name {
            let status = std::fs::read_to_string(t.path().join("status")).ok()?;
            let n = |key: &str| -> u64 {
                status.lines().find_map(|l| l.strip_prefix(key)).and_then(|v| v.trim().parse().ok()).unwrap_or(0)
            };
            return Some(n("voluntary_ctxt_switches:") + n("nonvoluntary_ctxt_switches:"));
        }
    }
    None
}

#[test]
fn an_idle_node_does_not_wake() {
    let _one = ONE_NODE.lock().unwrap_or_else(|p| p.into_inner());
    let root = std::env::temp_dir().join(format!("nurvoice-node-idle-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let settings = NodeSettings {
        enabled: true,
        bind: vec!["127.0.0.1:0".into()],
        tls_bind: vec!["127.0.0.1:0".into()],
        bonjour: false,
        iroh: false,
        ..Default::default()
    };
    let host = NodeHost::start(HostOptions {
        archive_root: root.clone(),
        settings,
        engine: Some(Arc::new(NoEngine)),
        daemon: None,
        watch: None,
    })
    .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let before = switches("node").expect("the node thread");
    std::thread::sleep(Duration::from_secs(3));
    let after = switches("node").unwrap();
    assert_eq!(after, before, "the node thread woke {} times in 3 s", after.saturating_sub(before));
    drop(host);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_unreachable_peer_gets_one_retry_and_then_rest() {
    let _one = ONE_NODE.lock().unwrap_or_else(|p| p.into_inner());
    let root = std::env::temp_dir().join(format!("nurvoice-node-idle-peer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // a port nobody listens on
    let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let settings = NodeSettings {
        enabled: true,
        bind: vec!["127.0.0.1:0".into()],
        tls_bind: Vec::new(),
        bonjour: false,
        iroh: false,
        peers: vec![nurvoiced::config::PeerSettings { url: format!("http://{gone}"), token: "t".into(), ..Default::default() }],
        sync_delay_secs: 0,
        peer_retry_secs: 1,
        ..Default::default()
    };
    let host = NodeHost::start(HostOptions {
        archive_root: root.clone(),
        settings,
        engine: Some(Arc::new(NoEngine)),
        daemon: None,
        watch: None,
    })
    .unwrap();
    // the first round and its one retry
    std::thread::sleep(Duration::from_millis(2500));
    let before = switches("node").expect("the node thread");
    std::thread::sleep(Duration::from_secs(3));
    let after = switches("node").unwrap();
    assert_eq!(after, before, "the node thread woke {} times in 3 s", after.saturating_sub(before));
    drop(host);
    let _ = std::fs::remove_dir_all(root);
}
