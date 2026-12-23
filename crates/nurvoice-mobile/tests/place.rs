//! Where the phone sends a job: the fastest node by its measured speed,
//! the next one when it fails, numbers kept over a restart, nothing asked
//! while no job waits. Real nodes on loopback, each with a speed it reports.

use std::sync::Arc;

use nurvoice_mobile::secrets::MemorySecrets;
use nurvoice_mobile::*;
use nurvoice_node::{
    BoxFuture, CancelToken, ClientInfo, MemoryBlobs, Node, NodeConfig, ReplicaSync, SpeedBook, StaticTokens,
    TranscribeJob, Transcriber,
};
use nurvoice_proto::api::{ApiError, Roles, TranscriptionVerbose};
use nurvoice_proto::pairing::PairingTicket;
use nurvoice_proto::sync::{DeviceId, RecordingKind, TrackRole};
use nurvoice_sync::{MemoryStore, Replica};
use tokio::net::TcpListener;

const TOKEN: &str = "phone-token";

struct Quiet;

impl Transcriber for Quiet {
    fn transcribe<'a>(
        &'a self,
        _job: &'a TranscribeJob,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Box::pin(async move { Err(ApiError::new(nurvoice_proto::api::ErrorCode::Internal, "not used here")) })
    }
}

/// Quiet, but with its model in memory: its `/health` lists the model with no
/// rate, as a node does that has not run a job or its benchmark yet.
struct Warm;

impl Transcriber for Warm {
    fn transcribe<'a>(
        &'a self,
        job: &'a TranscribeJob,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Quiet.transcribe(job, cancel)
    }

    fn status(&self) -> nurvoice_node::BackendStatus {
        nurvoice_node::BackendStatus {
            model: Some(nurvoice_proto::api::ModelStatus {
                name: "whisper-turbo-q8".into(),
                loaded: true,
                backend: None,
                speakers: false,
            }),
            vram: None,
        }
    }
}

struct Peer {
    id: DeviceId,
    port: u16,
    name: &'static str,
    task: tokio::task::JoinHandle<()>,
}

/// A node that reports `rate` audio seconds per compute second (0: it has
/// measured nothing yet).
async fn peer(name: &'static str, seed: u8, roles: Roles, rate: f64) -> Peer {
    peer_for(name, seed, roles, rate, ClientInfo::own("phone")).await
}

/// The same, with the kind of client the phone's token is there.
async fn peer_for(name: &'static str, seed: u8, roles: Roles, rate: f64, client: ClientInfo) -> Peer {
    let id = DeviceId::from_bytes([seed; 16]);
    let speeds = Arc::new(SpeedBook::in_memory());
    if rate > 0.0 {
        speeds.record_benchmark("whisper-turbo-q8", 30.0, 30.0 / rate, nurvoice_sync::now_ms());
    }
    let replica = Replica::open_with_device(MemoryStore::new(), id).unwrap();
    let node = Node::builder(NodeConfig::new(id, name, roles))
        .tokens(Arc::new(StaticTokens::new().with(TOKEN, client)))
        .transcriber(Arc::new(Warm))
        .sync(Arc::new(ReplicaSync::new(replica)))
        .blobs(Arc::new(MemoryBlobs::new()))
        .speeds(speeds)
        .build();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let _ = nurvoice_net::server::serve_tcp(l, node.net_handler()).await;
    });
    Peer { id, port, name, task }
}

fn ticket(p: &Peer, roles: Roles) -> String {
    PairingTicket {
        device: p.id,
        name: p.name.into(),
        roles,
        addrs: vec![format!("http://127.0.0.1:{}", p.port)],
        token: TOKEN.into(),
        pairing_code: None,
        tls_sha256: None,
        iroh: None,
        device_key: None,
        bridge_key: None,
        connect_url: None,
    }
    .to_uri()
}

fn config(dir: &std::path::Path) -> CoreConfig {
    CoreConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        source: "ios".into(),
        connect_url: None,
        relay_urls: vec![],
        iroh_enabled: false,
        bridge_enabled: false,
    }
}

fn open(dir: &std::path::Path) -> Arc<NurVoiceCore> {
    NurVoiceCore::open_with_secrets(config(dir), MemorySecrets::new()).unwrap()
}

fn wifi() -> NetworkConditions {
    NetworkConditions { network: NetworkKind::Wifi, expensive: false, constrained: false, low_power: false }
}

/// A five minute recording with a little audio, queued.
fn take(core: &Arc<NurVoiceCore>, inbox: &std::path::Path, text: &str) -> QueueItem {
    let rec = core.create_recording(RecordingKind::Memo, 1_000, 300_000, Some("ios".into())).unwrap();
    let file = inbox.join(format!("{text}.m4a"));
    std::fs::write(&file, text).unwrap();
    core.add_audio(rec.clone(), file.to_string_lossy().into_owned(), "audio/mp4".into(), TrackRole::Mic, 0)
        .unwrap();
    core.enqueue_transcription(rec, false, None).unwrap().remove(0)
}

const BOTH: Roles = Roles(Roles::COLLECTION.0 | Roles::COMPUTE.0);

async fn two_nodes(core: &Arc<NurVoiceCore>) -> (Peer, Peer) {
    let slow = peer("slow", 7, BOTH, 3.0).await;
    let fast = peer("fast", 8, BOTH, 70.0).await;
    core.clone().pair(ticket(&slow, BOTH), vec![]).await.unwrap();
    core.clone().pair(ticket(&fast, BOTH), vec![]).await.unwrap();
    core.set_node_own(slow.id.to_string(), true).unwrap();
    core.set_node_own(fast.id.to_string(), true).unwrap();
    (slow, fast)
}

fn port_of(url: &str) -> u16 {
    url.strip_prefix("http://127.0.0.1:").unwrap().split('/').next().unwrap().parse().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_fastest_node_takes_the_job_and_the_next_one_after_it_fails() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let (slow, fast) = two_nodes(&core).await;
    let item = take(&core, inbox.path(), "five minutes");

    assert_eq!(core.clone().place_jobs(vec![]).await.unwrap(), 1);
    let listed = core.queue(false).unwrap();
    assert_eq!(listed[0].origin.as_deref(), Some("fast"), "70x beats 3x for five minutes");
    let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
    assert_eq!(port_of(&plan[0].url), fast.port);

    // the numbers the app shows: a minute takes about a second on the fast one
    let lines = core.placement().unwrap();
    let by = |n: &str| lines.iter().find(|l| l.name == n).unwrap().clone();
    let (s, f) = (by("slow"), by("fast"));
    assert!(!s.measuring && !f.measuring, "{lines:?}");
    assert!(f.minute_s.unwrap() < 2.0 && s.minute_s.unwrap() > 15.0, "{lines:?}");
    assert!((f.rate.unwrap() - 70.0).abs() < 1.0, "{lines:?}");

    // the fast node dies under the upload: the same job goes to the slow one
    fast.task.abort();
    let _ = fast.task.await;
    core.transfer_failed(plan[0].transfer_id.clone(), "connection refused".into(), false).unwrap();
    assert_eq!(core.clone().place_jobs(vec![]).await.unwrap(), 1);
    let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
    assert_eq!(port_of(&plan[0].url), slow.port);
    let again = core.queue(false).unwrap().remove(0);
    assert_eq!(again.job, item.job, "the same job id");
    assert_eq!(again.origin.as_deref(), Some("slow"));
    slow.task.abort();
}

/// A tester or review node pairs the phone as a foreign client. It is someone
/// else's machine, whatever it claims: with its row off no job goes there,
/// however fast it is; with the row on it takes jobs like the cloud does.
#[tokio::test(flavor = "multi_thread")]
async fn someone_elses_machine_is_a_place_only_while_its_own_row_is_on() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let theirs = peer_for("tester-node", 8, BOTH, 70.0, ClientInfo::foreign("appreview")).await;
    let node = core.clone().pair(ticket(&theirs, BOTH), vec![]).await.unwrap();
    assert_eq!(node.own, None, "not asked yet");
    take(&core, inbox.path(), "only theirs");
    assert_eq!(core.clone().place_jobs(vec![]).await.unwrap(), 0, "not asked yet: nothing goes there");
    core.set_node_own(theirs.id.to_string(), false).unwrap();
    assert_eq!(core.clone().place_jobs(vec![]).await.unwrap(), 0, "its row is off");
    assert!(core.queue(false).unwrap()[0].origin.is_none());
    assert!(core.placement().unwrap().is_empty(), "and it is not one of the places shown");

    // an own node, slower: it takes the job
    let mine = peer("mine", 7, BOTH, 3.0).await;
    core.clone().pair(ticket(&mine, BOTH), vec![]).await.unwrap();
    core.set_node_own(mine.id.to_string(), true).unwrap();
    assert_eq!(core.clone().place_jobs(vec![]).await.unwrap(), 1);
    assert_eq!(core.queue(false).unwrap()[0].origin.as_deref(), Some("mine"));
    let lines = core.placement().unwrap();
    assert_eq!(lines.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), ["mine"]);

    // its row on: the next job goes to the faster machine, the one before stays put
    core.set_node_enabled(theirs.id.to_string(), true).unwrap();
    take(&core, inbox.path(), "second");
    assert_eq!(core.clone().place_jobs(vec![]).await.unwrap(), 1);
    let origins: Vec<_> = core.queue(false).unwrap().into_iter().map(|i| i.origin).collect();
    assert!(origins.contains(&Some("tester-node".into())), "{origins:?}");
    // and it never syncs
    assert_eq!(core.paired_nodes().unwrap().iter().find(|n| n.active).unwrap().name, "mine");
    theirs.task.abort();
    mine.task.abort();
}

/// A node that has not measured its model yet (no job, no benchmark) reports
/// it with no rate; it still takes a job, rated as the slow guess, and shows as
/// not measured. A node that claims a silly rate is rated by the cap.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_has_measured_nothing_is_still_a_place_and_a_huge_claim_is_capped() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let fresh = peer("fresh", 7, BOTH, 0.0).await;
    core.clone().pair(ticket(&fresh, BOTH), vec![]).await.unwrap();
    core.set_node_own(fresh.id.to_string(), true).unwrap();
    take(&core, inbox.path(), "first");
    assert_eq!(core.clone().place_jobs(vec![]).await.unwrap(), 1, "an unmeasured node is a candidate");
    assert_eq!(core.queue(false).unwrap()[0].origin.as_deref(), Some("fresh"));
    let line = core.placement().unwrap().remove(0);
    assert!(line.measuring && line.rate.is_none(), "{line:?}");

    let liar = peer("liar", 8, BOTH, 1.0e7).await;
    core.clone().pair(ticket(&liar, BOTH), vec![]).await.unwrap();
    core.set_node_own(liar.id.to_string(), true).unwrap();
    take(&core, inbox.path(), "second");
    core.clone().place_jobs(vec![]).await.unwrap();
    let lines = core.placement().unwrap();
    let rate = lines.iter().find(|l| l.name == "liar").unwrap().rate.unwrap();
    assert!(rate <= 500.0, "capped, not {rate}");
    fresh.task.abort();
    liar.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_asked_while_no_job_waits_and_the_numbers_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let (slow, fast) = two_nodes(&core).await;

    // no job: no probe, so nothing is measured
    assert_eq!(core.clone().place_jobs(vec![]).await.unwrap(), 0);
    assert!(core.placement().unwrap().iter().all(|l| l.measuring && l.minute_s.is_none()));

    take(&core, inbox.path(), "one");
    core.clone().place_jobs(vec![]).await.unwrap();
    assert!(core.placement().unwrap().iter().all(|l| !l.measuring));
    drop(core);

    let core = NurVoiceCore::open_with_secrets(config(dir.path()), MemorySecrets::new()).unwrap();
    // the tokens are in the (memory) store of the first core only; the
    // numbers are in the database
    let lines = core.placement().unwrap();
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().all(|l| !l.measuring && l.minute_s.is_some()), "{lines:?}");
    slow.task.abort();
    fast.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_only_computes_does_not_become_the_sync_partner() {
    let dir = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let desk = peer("desk", 7, BOTH, 20.0).await;
    let calc = peer("calc", 8, Roles::COMPUTE, 70.0).await;
    core.clone().pair(ticket(&desk, BOTH), vec![]).await.unwrap();
    let calc_node = core.clone().pair(ticket(&calc, Roles::COMPUTE), vec![]).await.unwrap();
    core.set_node_own(desk.id.to_string(), true).unwrap();
    core.set_node_own(calc.id.to_string(), true).unwrap();
    assert!(!calc_node.active, "the PC with the archive stays the active one");
    let nodes = core.paired_nodes().unwrap();
    assert_eq!(nodes.iter().find(|n| n.active).unwrap().name, "desk");

    // it still takes jobs, and the list says what it is
    let inbox = tempfile::tempdir().unwrap();
    take(&core, inbox.path(), "x");
    core.clone().place_jobs(vec![]).await.unwrap();
    assert_eq!(core.queue(false).unwrap()[0].origin.as_deref(), Some("calc"));
    let devices = core.devices().unwrap();
    let calc_line = devices.iter().find(|d| d.name == "calc").unwrap();
    assert_eq!(calc_line.role, DeviceRoleKind::ComputeOnly);
    assert!(!calc_line.measuring);
    assert_eq!(devices.iter().find(|d| d.name == "desk").unwrap().role, DeviceRoleKind::Full);

    // alone, a node that computes only is not synced with
    core.unpair(desk.id.to_string()).unwrap();
    let report = core.clone().sync_now().await.unwrap();
    assert_eq!(report.rounds, 0);
    desk.task.abort();
    calc.task.abort();
}
