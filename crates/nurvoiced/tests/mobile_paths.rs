//! The phone's Rust core (nurvoice-mobile, driven the way the iOS app
//! drives it) against the daemon's node (NodeHost, each archive in a folder
//! of its own) over the ways the app knows, end to end: pairing with the
//! node's ticket (its one-time code redeemed over the way that works), an AAC/M4A upload through the node's real decoding to a
//! fake worker, the transcript back on the phone, field changes synced in
//! both directions.
//!
//! - Home network: the app passes what its Bonjour browser found. Here the
//!   record is the node's own announcement with its loopback address (no
//!   multicast in the test); the ticket's URL and iroh are there as well,
//!   and the home network must win.
//! - iroh through a relay: the Connect relay runs in the test on loopback
//!   (plain HTTP, like `iroh-relay --dev`); the node has no direct iroh
//!   path, the ticket no URL. A second archive syncs with the first as an
//!   iroh peer. The paths iroh reports must all go through that relay.
//! - The same against a deployed relay, when `NV_RELAY_URL` is set
//!   (ignored by default, it needs the internet).

use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use nurvoice_mobile::{
    CoreConfig, LanService, MobileError, NurVoiceCore, PathKind, QueueStage, RecordingKind, TrackRole,
};
use nurvoice_net::iroh::{EndpointId, RelayUrl, TransportAddr};
use nurvoice_net::p2p::PathSeen;
use nurvoice_proto::pairing::fingerprint_hex;
use nurvoiced::archive::{Archive, RecordingRow};
use nurvoiced::asr::{AsrParams, Transcript};
use nurvoiced::config::{NodeSettings, PeerSettings};
use nurvoiced::node::{Daemon, DaemonEngine, HostOptions, NodeHost, NodeWork, PAIRING_VALID_DEFAULT};
use nurvoiced::sync::RemoteChange;

const M4A: &[u8] = include_bytes!("../../nurvoice-decode/tests/data/tone-1s.m4a");
const HEARD: &str = "Milch und Brot";

/// The daemon behind the node: the worker "hears" a fixed sentence and
/// notes how many samples the decoded upload had.
#[derive(Default)]
struct FakeDaemon {
    samples: Mutex<Vec<usize>>,
}

impl Daemon for FakeDaemon {
    fn transcribe(&self, work: NodeWork) {
        use nurvoice_proto::timeline::Reason;
        work.progress.mark(Reason::WaitingGpu);
        work.progress.mark(Reason::Loading);
        work.progress.mark(Reason::Transcribing);
        self.samples.lock().unwrap().push(work.samples.len());
        let _ = work.reply.send(Ok(Transcript { text: HEARD.into(), segments: vec![], elapsed: Duration::ZERO }));
    }
    fn cancel(&self, _id: u64) {}
    fn dictation(&self, _samples: Vec<f32>, _device: Option<String>, reply: mpsc::Sender<Result<String, String>>) {
        let _ = reply.send(Err("no dictation here".into()));
    }
    fn synced(&self, _changes: Vec<RemoteChange>) {}
}

fn start(root: &Path, settings: NodeSettings, daemon: Option<Arc<FakeDaemon>>) -> NodeHost {
    let engine = daemon.clone().map(|d| Arc::new(DaemonEngine::new(d, AsrParams::default(), "turbo".into(), Default::default())) as _);
    NodeHost::start(HostOptions {
        archive_root: root.to_path_buf(),
        settings,
        engine,
        daemon: daemon.map(|d| d as Arc<dyn Daemon>),
        watch: None,
    })
    .unwrap()
}

/// A node that is reached only the ways a test names.
fn node(name: &str) -> NodeSettings {
    NodeSettings {
        enabled: true,
        name: Some(name.into()),
        bind: vec![],
        tls_bind: vec![],
        bonjour: false,
        iroh: false,
        sync_delay_secs: 0,
        peer_retry_secs: 1,
        ..Default::default()
    }
}

fn phone(dir: &Path, relay: &RelayUrl) -> Arc<NurVoiceCore> {
    NurVoiceCore::open_with_secrets(
        CoreConfig {
            data_dir: dir.to_string_lossy().into_owned(),
            source: "ios".into(),
            connect_url: None,
            relay_urls: vec![relay.to_string()],
            iroh_enabled: true,
            bridge_enabled: false,
        },
        nurvoice_mobile::secrets::MemorySecrets::new(),
    )
    .unwrap()
}

/// The Connect relay on loopback over plain HTTP; it stops when the first
/// value is dropped.
async fn local_relay() -> (impl Sized, RelayUrl) {
    nurvoice_connect::install_crypto();
    let cfg = nurvoice_connect::config::RelayConfig {
        enabled: true,
        http_bind: "127.0.0.1:0".parse().unwrap(),
        ..Default::default()
    };
    let server = nurvoice_connect::relay::spawn(&cfg).await.unwrap();
    let url = format!("http://{}", server.http_addr().unwrap()).parse().unwrap();
    (server, url)
}

fn by_uid(a: &Archive, uid: &str) -> Option<RecordingRow> {
    a.list(1000).unwrap().into_iter().find(|r| r.uid.as_deref() == Some(uid))
}

/// Polls `f` until it gives something, up to `secs`.
async fn until<T>(what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(tokio::time::Instant::now() < deadline, "no {what} within {secs} s");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Records a memo with the M4A on the phone, has the node transcribe it
/// over the current route, and checks the transcript arrived. Answers the
/// recording's uid.
async fn memo_transcribed(core: &Arc<NurVoiceCore>, inbox: &Path, daemon: &FakeDaemon) -> String {
    let rec = core.create_recording(RecordingKind::Memo, 1_000, 1_000, Some("ios".into())).unwrap();
    let file = inbox.join("memo.m4a");
    std::fs::write(&file, M4A).unwrap();
    core.add_audio(rec.clone(), file.to_string_lossy().into_owned(), "audio/mp4".into(), TrackRole::Mic, 0).unwrap();
    let items = core.enqueue_transcription(rec.clone(), false, Some("de".into())).unwrap();
    assert_eq!(items.len(), 1);
    let up = core.clone().upload_now(items[0].id).await.unwrap();
    assert!(up.stage >= QueueStage::Waiting, "{up:?}");
    let mut tries = 0;
    while core.clone().poll_result(items[0].id, 5).await.unwrap().item.unwrap().stage != QueueStage::Transcribed {
        tries += 1;
        assert!(tries < 6, "no result");
    }
    let shown = core.recording(rec.clone()).unwrap().unwrap().transcript.expect("a transcript on the phone");
    assert_eq!(shown.text.trim(), HEARD);
    assert_eq!(shown.model, "turbo");
    let n = *daemon.samples.lock().unwrap().last().expect("the worker got the audio");
    assert!((15_000..=17_500).contains(&n), "the M4A decoded to about a second at 16 kHz: {n} samples");
    rec
}

/// The phone names and tags the memo and syncs; the node's archive has
/// it with transcript and audio. Then the PC retitles it and the phone
/// sees that after its next sync. Answers the archive row id on the node.
async fn fields_both_ways(core: &Arc<NurVoiceCore>, root: &Path, rec: &str) -> i64 {
    core.set_title(rec.into(), Some("Einkauf".into())).unwrap();
    core.add_tag(rec.into(), "liste".into()).unwrap();
    let rep = core.clone().sync_now().await.unwrap();
    assert!(rep.sent_ops > 0, "{rep:?}");
    assert_eq!(rep.blobs_uploaded, 1, "the node asked for the audio: {rep:?}");
    let a = Archive::open(root).unwrap();
    let row = by_uid(&a, rec).expect("the memo is in the node's archive");
    use nurvoice_proto::timeline::Reason;
    let history = a.timeline(row.id).unwrap();
    let reasons = history.events().iter().map(|s| s.reason).collect::<Vec<_>>();
    for reason in [Reason::Recording, Reason::Saved, Reason::Upload, Reason::Uploaded, Reason::WaitingGpu,
                   Reason::Loading, Reason::Transcribing, Reason::Done, Reason::Delivered] {
        assert_eq!(reasons.iter().filter(|&&s| s == reason).count(), 1, "{reasons:?}");
    }
    assert!(!serde_json::to_string(&history).unwrap().contains(HEARD));
    assert_eq!(row.notes.title.as_deref(), Some("Einkauf"));
    assert_eq!(row.tags, ["liste"]);
    assert_eq!(row.text.as_deref().map(str::trim), Some(HEARD));
    let n = a.load_audio(row.id).unwrap().len();
    assert!((15_000..=17_500).contains(&n), "the synced M4A plays on the PC: {n} samples");

    std::thread::sleep(Duration::from_millis(5));
    a.set_user_title(row.id, Some("Einkauf (am PC)")).unwrap();
    let rep = core.clone().sync_now().await.unwrap();
    assert!(rep.received_ops > 0, "{rep:?}");
    assert_eq!(a.timeline(row.id).unwrap(), history, "another round must not duplicate stations");
    let d = core.recording(rec.into()).unwrap().unwrap();
    assert_eq!(d.summary.title.as_deref(), Some("Einkauf (am PC)"));
    row.id
}

/// Every path iroh has open goes through `relay`, and one of them is selected.
fn all_through(paths: &[PathSeen], relay: &RelayUrl) {
    assert!(!paths.is_empty());
    for p in paths {
        assert!(matches!(&p.addr, TransportAddr::Relay(u) if u == relay), "a path not through {relay}: {paths:?}");
    }
    assert!(paths.iter().any(|p| p.selected), "{paths:?}");
}

fn show(paths: &[PathSeen]) -> String {
    paths.iter().map(|p| format!("{:?}{}", p.addr, if p.selected { " (selected)" } else { "" })).collect::<Vec<_>>().join(", ")
}

#[test]
fn pinned_desktop_pairing_lists_both_endpoints() {
    nurvoice_connect::install_crypto();
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let first = start(a.path(), NodeSettings {
        tls_bind: vec![format!("127.0.0.1:{port}")], urls: vec![format!("https://127.0.0.1:{port}")], ..node("desk")
    }, None);
    let second = start(b.path(), node("laptop"), None);
    let (ticket,_) = first.pair("laptop",true,PAIRING_VALID_DEFAULT).unwrap();
    let peer = second.redeem_peer(&ticket.to_uri()).unwrap();
    assert!(peer.fingerprint.is_some());
    let b_id = second.devices().unwrap().device();
    assert!(first.devices().unwrap().snapshot().is_listed(&b_id));
    assert_eq!((peer.device, second.devices().unwrap().snapshot().is_listed(&ticket.device)),(Some(ticket.device),true));
    second.remove_device(ticket.device).unwrap();
    let (fresh,_) = first.pair("other",true,PAIRING_VALID_DEFAULT).unwrap();
    assert!(second.redeem_peer(&fresh.to_uri()).unwrap_err().to_string().contains("new identity"));
    let c = tempfile::tempdir().unwrap();
    let third = start(c.path(),node("third"),None);
    assert_eq!(third.redeem_peer(&fresh.to_uri()).unwrap().device,Some(ticket.device),"Code blieb unbenutzt");
}

/// The laptop scanned the code of the PC, so only the laptop calls, and then it
/// waits at the PC. What is new at the PC reaches it there: a recording, rules,
/// also one that lets out what was held back, and a removal, also while the
/// laptop takes no recordings in and after the PC was started again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_of_the_list_reaches_a_device_that_waits_here() {
    use nurvoice_base::audio::Source;
    use nurvoice_proto::swarm::RulesPatch;
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let port = free_port();
    let (pc, laptop) = (issuer(a.path(), port), start(b.path(), node("laptop"), None));
    let ticket = code(&pc, "laptop", true);
    tokio::task::block_in_place(|| laptop.redeem_peer(&ticket)).unwrap();
    drop(laptop);
    let laptop = start(b.path(), node("laptop"), None);
    let (here, there) = (pc.devices().unwrap().clone(), laptop.devices().unwrap());
    let (pc_id, laptop_id) = (here.device(), there.device());
    let key = nurvoice_proto::grant::SigningKey::from_bytes(&[3; 32]);
    let third_id = nurvoice_proto::sync::DeviceId::new();
    let third = nurvoice_proto::devices::NewDevice {
        id: third_id,
        key: key.verifying_key().to_bytes(),
        name: "third".into(),
        role: nurvoice_proto::devices::DeviceRole::Full,
        ticket: String::new(),
    };
    here.adopt(third.clone(), nurvoice_sync::now_ms()).unwrap();
    let mut its_list = here.snapshot();
    its_list.announce_self(third, &key, nurvoice_sync::now_ms()).unwrap();
    here.absorb(nurvoice_node::ListPeer::Device(third_id), its_list.message(third_id)).unwrap();
    until("the third device", 20, || there.live_record(&third_id)).await;
    // nobody has anything left to say, and the laptop is still there
    let quiet = async || {
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(here.contacts().state(&laptop_id).0, Some(true));
    };
    quiet().await;

    let (at_pc, archive) = (Archive::open(a.path()).unwrap(), Archive::open(b.path()).unwrap());
    let record = |archive: &Archive| {
        let id = archive.add_recording(nurvoiced::archive::Kind::Memo, 1, &[(Source::Mic { target: None }, vec![0.0; 1600])]).unwrap();
        archive.row(id, false).unwrap().unwrap().uid.unwrap()
    };
    let arrived = |archive: &Archive, uid: &str| archive.id_of(nurvoice_proto::sync::Uid::parse(uid).unwrap()).unwrap();
    let made_there = record(&at_pc);
    until("the PC's recording", 4, || arrived(&archive, &made_there)).await;
    quiet().await;

    here.set_rules(pc_id, RulesPatch { share_new: None, receive: Some(false) }).unwrap();
    until("the PC's block", 4, || (!there.may_receive(Some(pc_id))).then_some(())).await;
    let held_back = record(&archive);
    quiet().await;
    assert!(arrived(&at_pc, &held_back).is_none());
    here.set_rules(pc_id, RulesPatch { share_new: None, receive: Some(true) }).unwrap();
    until("what was held back", 4, || arrived(&at_pc, &held_back)).await;
    quiet().await;

    here.set_rules(laptop_id, RulesPatch { share_new: Some(false), receive: None }).unwrap();
    until("the laptop's rule", 4, || there.live_record(&laptop_id).filter(|r| r.shares_new() == Some(false))).await;

    there.set_rules(laptop_id, RulesPatch { share_new: None, receive: Some(false) }).unwrap();
    until("the laptop's block", 4, || (!here.may_receive(Some(laptop_id))).then_some(())).await;
    quiet().await;
    pc.remove_device(third_id).unwrap();
    until("the removal", 4, || there.is_removed(&third_id).then_some(())).await;
    quiet().await;

    drop((here, pc));
    let pc = issuer(a.path(), port);
    pc.devices().unwrap().set_rules(pc_id, RulesPatch { share_new: Some(false), receive: None }).unwrap();
    until("a rule after the restart", 20, || there.live_record(&pc_id).filter(|r| r.shares_new() == Some(false))).await;
}

/// A peer from before this version: it answers the long poll at once. Counts
/// the sync requests.
struct AnswersAtOnce(nurvoice_node::ReplicaSync<nurvoice_sync::MemoryStore>, Arc<std::sync::atomic::AtomicUsize>);

impl nurvoice_node::SyncStore for AnswersAtOnce {
    fn sync<'a>(
        &'a self, from: &'a nurvoice_node::SyncCaller, req: nurvoice_proto::sync::SyncRequest,
    ) -> nurvoice_node::BoxFuture<'a, Result<nurvoice_proto::sync::SyncResponse, nurvoice_proto::api::ApiError>> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0.sync(from, req)
    }
}

/// This PC is updated first, the two it syncs with are not, and nobody has
/// anything to say. What one of them answers is no reason to ask the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_updated_pc_comes_to_rest_at_two_older_peers() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let mut peers = Vec::new();
    for n in 0..2 {
        let device = nurvoice_proto::sync::DeviceId::new();
        let replica = nurvoice_sync::Replica::open_with_device(nurvoice_sync::MemoryStore::new(), device).unwrap();
        let store = AnswersAtOnce(nurvoice_node::ReplicaSync::shared(Arc::new(Mutex::new(replica))), asked.clone());
        let token = format!("token-of-peer-{n}");
        let tokens = nurvoice_node::StaticTokens::new().with(&token, nurvoice_node::ClientInfo::own("pc"));
        let config = nurvoice_node::NodeConfig::new(device, format!("peer-{n}"), nurvoice_proto::api::Roles::COLLECTION);
        let older = nurvoice_node::Node::builder(config).tokens(Arc::new(tokens)).sync(Arc::new(store)).build();
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        peers.push(PeerSettings { url: format!("http://{}", l.local_addr().unwrap()), token, ..Default::default() });
        tokio::spawn(async move { older.serve(l, std::future::pending()).await });
    }
    let _pc = start(dir.path(), NodeSettings { peers, ..node("pc") }, None);
    tokio::time::sleep(Duration::from_secs(10)).await;
    let n = asked.load(Ordering::SeqCst);
    assert!(n >= 4, "it did sync: {n}");
    assert!(n < 30, "{n} sync requests in 10 s with nothing to say");
}

/// The PC keeps what it records, and the laptop waits there. That is nothing
/// for the laptop, and it goes on waiting: it hears of a rule at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recordings_the_pc_keeps_do_not_turn_a_waiting_device_away() {
    use nurvoice_base::audio::Source;
    use nurvoice_proto::swarm::RulesPatch;
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (pc, laptop) = (issuer(a.path(), free_port()), start(b.path(), node("laptop"), None));
    let ticket = code(&pc, "laptop", true);
    tokio::task::block_in_place(|| laptop.redeem_peer(&ticket)).unwrap();
    drop(laptop);
    let laptop = start(b.path(), node("laptop"), None);
    let (here, there) = (pc.devices().unwrap().clone(), laptop.devices().unwrap());
    let (pc_id, laptop_id) = (here.device(), there.device());
    until("the lists", 20, || (here.live_record(&laptop_id).is_some() && there.live_record(&pc_id).is_some()).then_some(())).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    here.set_rules(pc_id, RulesPatch { share_new: Some(false), receive: None }).unwrap();
    until("the PC's rule", 4, || there.live_record(&pc_id).filter(|r| r.shares_new() == Some(false))).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (at_pc, archive) = (Archive::open(a.path()).unwrap(), Archive::open(b.path()).unwrap());
    for _ in 0..2 {
        at_pc.add_recording(nurvoiced::archive::Kind::Memo, 1, &[(Source::Mic { target: None }, vec![0.0; 1600])]).unwrap();
        // longer than the first rest after an answer for nothing; the second is 10 s
        tokio::time::sleep(Duration::from_secs(6)).await;
    }
    assert!(archive.list(10).unwrap().is_empty(), "kept at the PC");
    here.set_rules(laptop_id, RulesPatch { share_new: Some(false), receive: None }).unwrap();
    until("the laptop's rule", 4, || there.live_record(&laptop_id).filter(|r| r.shares_new() == Some(false))).await;
}

#[test]
fn removed_desktop_cannot_redeem_as_an_unbound_app() {
    use nurvoice_node::TokenStore;
    nurvoice_connect::install_crypto();
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let first = start(a.path(), NodeSettings {
        tls_bind: vec![format!("127.0.0.1:{port}")], urls: vec![format!("https://127.0.0.1:{port}")], ..node("desk")
    }, None);
    let second = start(b.path(), node("laptop"), None);
    let (ticket,_) = first.pair("laptop",true,PAIRING_VALID_DEFAULT).unwrap();
    let peer = second.redeem_peer(&ticket.to_uri()).unwrap();
    let b_id = second.devices().unwrap().device();
    first.remove_device(b_id).unwrap();
    assert!(first.tokens().authenticate(&peer.token).is_none());
    let (ticket,_) = first.pair("laptop",true,PAIRING_VALID_DEFAULT).unwrap();
    let error = second.redeem_peer(&ticket.to_uri()).unwrap_err();
    assert!(error.to_string().contains("new identity"), "{error}");
    assert!(first.tokens().list().unwrap().is_empty());
    let old_key = second.devices().unwrap().live_record(&b_id).unwrap().key;
    second.request_renewal().unwrap();
    drop(second);
    let fresh = start(b.path(), node("laptop"), None);
    let new_id = fresh.devices().unwrap().device();
    assert_ne!(new_id, b_id);
    assert_ne!(fresh.devices().unwrap().live_record(&new_id).unwrap().key, old_key);
    let peer = fresh.redeem_peer(&ticket.to_uri()).unwrap();
    assert_eq!(first.tokens().authenticate(&peer.token).unwrap().device,Some(new_id));
    assert!(first.devices().unwrap().is_removed(&b_id));
    drop(fresh);
    let reopened = start(b.path(), node("laptop"), None);
    assert_eq!(reopened.devices().unwrap().device(), new_id);
    assert_eq!(reopened.net().snapshot().peers.len(),1,"kein manueller Konfigurationseintrag nötig");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_phone_knows_a_gateway_before_its_first_archive_sync() {
    nurvoice_connect::install_crypto();
    let data = tempfile::tempdir().unwrap();
    let server = tempfile::tempdir().unwrap();
    let core = NurVoiceCore::open_with_secrets(CoreConfig {
        data_dir: data.path().to_string_lossy().into_owned(), source: "ios".into(), connect_url: None,
        relay_urls: vec![], iroh_enabled: false, bridge_enabled: false,
    }, nurvoice_mobile::secrets::MemorySecrets::new()).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut cfg: nurvoice_server::config::Config = toml::from_str("profile = 'gateway'\nname = 'gateway'").unwrap();
    cfg.data_dir = server.path().into();
    cfg.listen.https = Some(addr);
    cfg.listen.public_urls = vec![format!("https://{addr}")];
    let gateway = nurvoice_server::app::build(&cfg, None).unwrap();
    let handler = nurvoice_node::NetHandler::for_router(gateway.app.clone());
    let code = server_device_ticket(handler.clone()).await;
    let cert = nurvoice_net::tls::NodeCert::load_or_create(server.path(), &cfg.listen.tls_names).unwrap();
    let task = tokio::spawn(nurvoice_net::server::serve_tls(listener, cert.acceptor().unwrap(), handler));
    let paired = core.clone().pair(code, vec![]).await.unwrap();
    core.set_node_own(paired.device.clone(), true).unwrap();
    let devices = core.swarm_devices().unwrap();
    assert!(devices.iter().any(|d| d.id == paired.device && d.profile.as_deref() == Some("gateway")));
    let first = core.clone().sync_now().await;
    assert_eq!(core.clone().sync_devices().await.unwrap().reached,1);
    assert_eq!(core.clone().sync_now().await.unwrap().rounds,0);
    task.abort();
    assert_eq!(first.unwrap().rounds,0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_phone_can_explicitly_return_with_a_new_identity_and_its_archive() {
    use nurvoice_proto::sync::DeviceId;
    nurvoice_connect::install_crypto();
    let data = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let secrets = nurvoice_mobile::secrets::MemorySecrets::new();
    let open = || NurVoiceCore::open_with_secrets(CoreConfig {
        data_dir: data.path().to_string_lossy().into_owned(), source: "ios".into(), connect_url: None,
        relay_urls: vec![], iroh_enabled: false, bridge_enabled: false,
    }, secrets.clone()).unwrap();
    let core = open();
    let recording = core.create_recording(RecordingKind::Memo, 100, 100, None).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let pc = start(dir.path(), NodeSettings {
        tls_bind: vec![format!("127.0.0.1:{port}")], urls: vec![format!("https://127.0.0.1:{port}")], ..node("desk")
    }, None);
    let issue = || pc.pair("phone",true,PAIRING_VALID_DEFAULT).unwrap().0.to_uri();
    let first = core.clone().pair(issue(),vec![]).await.unwrap();
    core.set_node_own(first.device,true).unwrap();
    let old = DeviceId::parse(&core.device_id()).unwrap();
    let old_key = pc.devices().unwrap().live_record(&old).unwrap().key;
    pc.remove_device(old).unwrap();
    // paired with none any more, but known from before
    let node = core.paired_nodes().unwrap()[0].device.clone();
    let code = issue();
    core.unpair(node).unwrap();
    assert!(matches!(core.clone().pair(code.clone(),vec![]).await, Err(MobileError::CodeRejected { renew: true })));
    assert!(core.clone().renew_device(false).await.is_err());
    assert_eq!(core.device_id(),old.to_string());
    let new = core.clone().renew_device(true).await.unwrap();
    drop(core);
    let core = open();
    assert_eq!(new,core.device_id());
    assert!(core.recording(recording).unwrap().is_some());
    let second = core.clone().pair(code,vec![]).await.unwrap();
    core.set_node_own(second.device,true).unwrap();
    assert_eq!(core.clone().sync_devices().await.unwrap().reached,1);
    assert_ne!(old_key,pc.devices().unwrap().live_record(&DeviceId::parse(&new).unwrap()).unwrap().key);
    assert!(pc.devices().unwrap().is_removed(&old));
}

/// The way back into the swarm from the pairing sheet: a phone the PCs no
/// longer know hears whether a new identity may help, and the code it scanned
/// is still good after it. One that was only unpaired needs none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_code_turned_down_says_whether_a_renewal_may_help() {
    use nurvoice_proto::sync::DeviceId;
    for removed in [true, false] {
        let data = tempfile::tempdir().unwrap();
        let core = NurVoiceCore::open_with_secrets(CoreConfig {
            data_dir: data.path().to_string_lossy().into_owned(), source: "ios".into(), connect_url: None,
            relay_urls: vec![], iroh_enabled: false, bridge_enabled: false,
        }, nurvoice_mobile::secrets::MemorySecrets::new()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let pc = issuer(dir.path(), free_port());
        let spent = code(&pc, "other", true);
        let other = tempfile::tempdir().unwrap();
        start(other.path(), node("laptop"), None).redeem_peer(&spent).unwrap();
        let turned_down = |r: Result<nurvoice_mobile::PairedNode, MobileError>| match r {
            Err(MobileError::CodeRejected { renew }) => renew,
            r => panic!("not turned down: {r:?}"),
        };
        assert!(!turned_down(core.clone().pair(spent.clone(), vec![]).await), "nobody knows this phone yet");

        let desk = core.clone().pair(code(&pc, "phone", true), vec![]).await.unwrap().device;
        core.set_node_own(desk.clone(), true).unwrap();
        core.clone().sync_devices().await.unwrap();
        assert!(!turned_down(core.clone().pair(spent, vec![]).await), "its pairing works");

        if removed {
            pc.remove_device(DeviceId::parse(&core.device_id()).unwrap()).unwrap();
        } else {
            for c in pc.tokens().list().unwrap() {
                pc.tokens().remove(&c.name).unwrap();
            }
        }
        core.clone().sync_devices().await.ok();
        let fresh = code(&pc, "phone", true);
        if removed {
            assert!(turned_down(core.clone().pair(fresh.clone(), vec![]).await));
            core.clone().renew_device(true).await.unwrap();
        }
        core.clone().pair(fresh, vec![]).await.unwrap();
        core.set_node_own(desk, true).unwrap();
        assert_eq!(core.clone().sync_devices().await.unwrap().reached, 1);
        assert!(core.swarm_sync().failures.is_empty());
    }
}

/// A real HTTP call as the local owner, without a system socket.
async fn server_device_ticket(handler: nurvoice_node::NetHandler) -> String {
    let (status, json) = on_server_socket(handler, "POST /local/v1/pair", r#"{"name":"mobile","own":true}"#).await;
    assert_eq!(status, 200, "{json}");
    json["uri"].as_str().unwrap().into()
}

/// A request over the server's own socket.
async fn on_server_socket(handler: nurvoice_node::NetHandler, what: &str, body: &str) -> (u16, serde_json::Value) {
    use nurvoice_net::server::{Framing, serve_connection};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve_connection(server, nurvoice_net::Peer::Unix, Framing::Single, handler));
    let request = format!("{what} HTTP/1.0\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    client.write_all(request.as_bytes()).await.unwrap();
    let mut reply = String::new();
    client.read_to_string(&mut reply).await.unwrap();
    task.await.unwrap();
    let (head, json) = reply.split_once("\r\n\r\n").unwrap();
    (head.split(' ').nth(1).unwrap().parse().unwrap(), serde_json::from_str(json).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn phone_connects_pc_and_headless_server_and_removes_the_server() {
    use nurvoice_proto::sync::DeviceId;
    nurvoice_connect::install_crypto();
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let server = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let pc = start(root.path(), NodeSettings {
        tls_bind: vec![format!("127.0.0.1:{port}")], urls: vec![format!("https://127.0.0.1:{port}")], ..node("desk")
    }, None);
    let core = NurVoiceCore::open_with_secrets(CoreConfig {
        data_dir: data.path().to_string_lossy().into_owned(), source: "ios".into(), connect_url: None,
        relay_urls: vec![], iroh_enabled: false, bridge_enabled: false,
    }, nurvoice_mobile::secrets::MemorySecrets::new()).unwrap();
    let (desk, _) = pc.pair("mobile", true, PAIRING_VALID_DEFAULT).unwrap();
    core.clone().pair(desk.to_uri(), vec![]).await.unwrap();
    core.set_node_own(desk.device.to_string(), true).unwrap();
    assert_eq!(core.clone().sync_devices().await.unwrap().reached, 1);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut cfg: nurvoice_server::config::Config = toml::from_str("profile = 'gateway'\nname = 'gateway'").unwrap();
    cfg.data_dir = server.path().into();
    cfg.listen.https = Some(addr);
    cfg.listen.public_urls = vec![format!("https://{addr}")];
    let gateway = nurvoice_server::app::build(&cfg, None).unwrap();
    let handler = nurvoice_node::NetHandler::for_router(gateway.app.clone());
    let pc_code = server_device_ticket(handler.clone()).await;
    let direct = tempfile::tempdir().unwrap();
    let other = start(direct.path(), node("laptop"), None);
    let second = handler.clone();
    let cert = nurvoice_net::tls::NodeCert::load_or_create(server.path(), &cfg.listen.tls_names).unwrap();
    let task = tokio::spawn(nurvoice_net::server::serve_tls(listener, cert.acceptor().unwrap(), handler));
    let peer = tokio::task::block_in_place(|| other.redeem_peer(&pc_code)).unwrap();
    assert_eq!(peer.device, Some(gateway.device));
    let direct_list = other.devices().unwrap().snapshot();
    assert_eq!(direct_list.live(&gateway.device).unwrap().profile.as_ref().unwrap().profile, "gateway");
    let code = server_device_ticket(second).await;
    let paired = core.clone().pair(code, vec![]).await.unwrap();
    assert_eq!(paired.claims_own, Some(true));
    assert_eq!(core.swarm_devices().unwrap().len(), 2, "keine Aufnahme ohne Bestätigung");
    core.set_node_own(paired.device.clone(), true).unwrap();
    let introduced = core.clone().introduce_new(paired.device.clone()).await.unwrap();
    assert!(introduced.failed.is_empty() && introduced.linked.is_empty());
    assert!(pc.devices().unwrap().snapshot().is_member(&gateway.device));
    let devices = core.clone().refresh_swarm_devices().await.unwrap();
    assert_eq!(devices.len(), 3, "{devices:?}");
    let entry = devices.iter().find(|d| d.id == paired.device).unwrap();
    assert_eq!(entry.profile.as_deref(), Some("gateway"));
    assert_eq!((entry.tasks.as_slice(), entry.kind.as_deref()), (["router".to_string()].as_slice(), Some("server")));
    assert!(!entry.editable && entry.reachable == Some(true) && entry.last_seen_ms.is_some());
    assert_eq!(core.clone().sync_devices().await.unwrap().reached, 2);
    let list = pc.devices().unwrap().snapshot();
    assert!(list.is_member(&DeviceId::parse(&core.device_id()).unwrap()));
    let row = list.live(&gateway.device).unwrap();
    assert_eq!(row.profile.as_ref().unwrap().profile, "gateway");
    let report = core.clone().remove_device(paired.device).await.unwrap();
    assert_eq!(report.told, 1);
    assert!(pc.devices().unwrap().snapshot().get(&gateway.device).unwrap().tomb.is_some());
    assert_eq!(core.swarm_devices().unwrap().len(), 2);
    task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_phone_takes_the_home_network_first() {
    let (relay, relay_url) = local_relay().await;
    let (root, data, inbox) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let daemon = Arc::new(FakeDaemon::default());
    let host = start(
        root.path(),
        NodeSettings {
            tls_bind: vec![format!("127.0.0.1:{port}")],
            // what a NetBird or Tailscale name would be
            urls: vec![format!("https://localhost:{port}")],
            iroh: true,
            relays: vec![relay_url.to_string()],
            relay_fallback: false,
            ..node("desk")
        },
        Some(daemon.clone()),
    );
    let (ticket, _) = host.pair("iphone", true, PAIRING_VALID_DEFAULT).unwrap();
    assert!(ticket.iroh.is_some() && ticket.tls_sha256.is_some() && ticket.addrs.len() == 1, "all three ways: {ticket:?}");
    assert!(ticket.token.is_empty() && ticket.pairing_code.is_some(), "a one-time code, no token");
    let core = phone(data.path(), &relay_url);
    let paired = core.clone().pair(ticket.to_uri(), vec![]).await.unwrap();
    for n in core.paired_nodes().unwrap() {
        core.set_node_own(n.device, true).unwrap();
    }
    assert_eq!(paired.device, ticket.device.to_string());
    let again = phone(&data.path().join("second"), &relay_url);
    assert!(again.clone().pair(ticket.to_uri(), vec![]).await.is_err(), "the ticket works once");
    assert!(again.paired_nodes().unwrap().is_empty());
    // the same phone again (as when the first answer got lost): a new
    // token for the same pairing, the earlier one stops working
    let repaired = core.clone().pair(ticket.to_uri(), vec![]).await.expect("the same phone recovers its pairing");
    assert_eq!(repaired.device, paired.device);
    assert_eq!(host.tokens().list().unwrap().iter().filter(|p| p.name == "iphone").count(), 1);

    // The node's Bonjour record, as the app's NWBrowser hands it over.
    let cert = nurvoice_net::tls::NodeCert::load_or_create(&root.path().join("node"), &["desk".into()]).unwrap();
    assert_eq!(Some(cert.fingerprint()), ticket.tls_sha256);
    let announced = nurvoice_net::discovery::Announcement {
        device: ticket.device,
        name: "desk".into(),
        roles: ticket.roles,
        port,
        fingerprint_short: Some(cert.fingerprint_short()),
    }
    .service_info()
    .unwrap();
    let props: Vec<_> = announced.get_properties().iter().cloned().collect();
    let record = mdns_sd::ServiceInfo::new(
        announced.get_type(),
        &mdns_sd::instance_name_unescaped(announced.get_fullname()),
        announced.get_hostname(),
        "127.0.0.1",
        port,
        props,
    )
    .unwrap();
    let found = nurvoice_net::discovery::Found::from_resolved(&record.as_resolved_service()).unwrap();
    let lan = LanService {
        device: found.device.to_string(),
        fingerprint_short: found.fingerprint_short.clone(),
        addrs: found.addrs.iter().map(|a| a.to_string()).collect(),
        roles: found.roles.to_csv(),
        proto: found.proto,
        instance: found.instance.clone(),
    };

    let route = core.clone().connect(vec![lan]).await.unwrap();
    assert_eq!(route.path, PathKind::HomeNetwork, "{route:?}");
    assert_eq!(route.route, format!("https://127.0.0.1:{port}"));
    assert_eq!(route.base_url.as_deref(), Some(format!("https://127.0.0.1:{port}").as_str()));
    assert_eq!(route.pinned_sha256, ticket.tls_sha256.as_ref().map(fingerprint_hex));
    assert!(core.iroh_paths().await.is_none(), "nothing went over iroh");

    let rec = memo_transcribed(&core, inbox.path(), &daemon).await;
    let row = fields_both_ways(&core, root.path(), &rec).await;
    // Three identical uploads under different recording UIDs. Keep one
    // in the cache while purging its siblings by two different paths.
    let pending = memo_transcribed(&core, inbox.path(), &daemon).await;
    let survivor = memo_transcribed(&core, inbox.path(), &daemon).await;
    let job = |key: &str| {
        let item = core.queue(true).unwrap().into_iter().find(|it| it.recording == key).unwrap();
        nurvoice_proto::api::JobId::parse(&item.job).unwrap()
    };
    let (first, unsynced, other) = (job(&rec), job(&pending), job(&survivor));
    let archive = Archive::open(root.path()).unwrap();
    let cached = |id| host.node().job(&id).is_ok_and(|j| j.result.is_some() && !j.timeline.is_empty());
    assert!(cached(first) && cached(unsynced) && cached(other));
    archive.delete_audio(row).unwrap();
    archive.purge(row).unwrap();
    assert!(host.node().job(&first).is_err());
    assert!(cached(unsynced) && cached(other));
    assert!(by_uid(&archive, &pending).is_none());
    core.delete_recording(pending.clone()).unwrap();
    core.purge_recording(pending).unwrap();
    core.clone().sync_now().await.unwrap();
    assert!(host.node().job(&unsynced).is_err());
    assert!(cached(other));
    assert_eq!(core.route().unwrap().path, PathKind::HomeNetwork, "the whole exchange stayed on the home network");

    // A browse that found nothing this time (cut short, in the background)
    // does not push the phone off the home network: the last result counts.
    let route = core.clone().connect(vec![]).await.unwrap();
    assert_eq!((route.path, route.route.as_str()), (PathKind::HomeNetwork, format!("https://127.0.0.1:{port}").as_str()));

    drop(host);
    drop(relay);
}

/// A home address that answered once is kept per network of the phone and
/// tried at the next start even when Bonjour finds nothing (permission not
/// given yet, a browse cut short in the background): the phone goes over
/// the home network instead of iroh, so the background session can send.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_phone_remembers_the_home_address_per_network() {
    // needs an address besides loopback (CI runners and PCs have one)
    let Some(ip) = nurvoice_net::discovery::local_nets().into_iter().map(|n| n.ip).find(|ip| ip.is_ipv4()) else {
        eprintln!("no IPv4 address besides loopback; skipped");
        return;
    };
    let (_relay, relay_url) = local_relay().await;
    let (root, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let port = std::net::TcpListener::bind((ip, 0)).unwrap().local_addr().unwrap().port();
    // iroh only so the ticket names a way at all; the phone has it off
    let settings = NodeSettings {
        tls_bind: vec![format!("{ip}:{port}")],
        iroh: true,
        relays: vec![relay_url.to_string()],
        relay_fallback: false,
        ..node("desk")
    };
    let host = start(root.path(), settings, None);
    let (ticket, _) = host.pair("iphone", true, PAIRING_VALID_DEFAULT).unwrap();
    assert!(ticket.addrs.is_empty(), "no URL, only the home network: {ticket:?}");
    let cert = nurvoice_net::tls::NodeCert::load_or_create(&root.path().join("node"), &["desk".into()]).unwrap();
    let lan = LanService {
        device: ticket.device.to_string(),
        fingerprint_short: Some(cert.fingerprint_short()),
        addrs: vec![format!("{ip}:{port}")],
        roles: "collection,compute".into(),
        proto: 1,
        instance: "desk".into(),
    };
    let secrets = nurvoice_mobile::secrets::MemorySecrets::new();
    let open = || {
        NurVoiceCore::open_with_secrets(
            CoreConfig {
                data_dir: data.path().to_string_lossy().into_owned(),
                source: "ios".into(),
                connect_url: None,
                relay_urls: vec![relay_url.to_string()],
                iroh_enabled: false,
                bridge_enabled: false,
            },
            secrets.clone(),
        )
        .unwrap()
    };
    let core = open();
    core.clone().pair(ticket.to_uri(), vec![lan.clone()]).await.unwrap();
    for n in core.paired_nodes().unwrap() {
        core.set_node_own(n.device, true).unwrap();
    }
    let route = core.clone().connect(vec![lan]).await.unwrap();
    assert_eq!(route.path, PathKind::HomeNetwork, "{route:?}");
    drop(core);

    // a fresh start, Bonjour found nothing: the remembered address works
    let core = open();
    let route = core.clone().connect(vec![]).await.unwrap();
    assert_eq!(route.path, PathKind::HomeNetwork, "{route:?}");
    assert_eq!(route.base_url.as_deref(), Some(format!("https://{ip}:{port}").as_str()));
    assert_eq!(route.iroh_direct, None);
    drop(host);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_phone_and_a_second_archive_go_through_the_local_relay() {
    let (relay, relay_url) = local_relay().await;
    through_relay(&relay_url).await;
    drop(relay);
}

/// Against a deployed relay:
/// `NV_RELAY_URL=https://relay.example/ cargo test -p nurvoiced --test mobile_paths -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the internet and NV_RELAY_URL"]
async fn the_phone_and_a_second_archive_go_through_a_deployed_relay() {
    let url: RelayUrl = std::env::var("NV_RELAY_URL").expect("NV_RELAY_URL").parse().expect("relay URL");
    through_relay(&url).await;
}

async fn through_relay(relay: &RelayUrl) {
    let (ra, rb, data, inbox) =
        (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let iroh_only = |name: &str| NodeSettings {
        iroh: true,
        relays: vec![relay.to_string()],
        relay_fallback: false,
        ..node(name)
    };
    let daemon = Arc::new(FakeDaemon::default());
    // no direct iroh path: everything to this node goes through the relay
    let a = start(ra.path(), NodeSettings { iroh_relay_only: true, ..iroh_only("desk") }, Some(daemon.clone()));
    let (ticket, _) = a.pair("iphone", true, PAIRING_VALID_DEFAULT).unwrap();
    assert!(ticket.addrs.is_empty() && ticket.tls_sha256.is_none(), "iroh is the only way: {ticket:?}");
    let a_iroh = ticket.iroh.clone().expect("iroh in the ticket");
    assert_eq!(a_iroh.relays, [relay.to_string()]);
    let a_id = EndpointId::from_bytes(&a_iroh.endpoint_id).unwrap();

    let core = phone(data.path(), relay);
    core.clone().pair(ticket.to_uri(), vec![]).await.unwrap();
    for n in core.paired_nodes().unwrap() {
        core.set_node_own(n.device, true).unwrap();
    }
    let route = core.clone().connect(vec![]).await.unwrap();
    assert_eq!(route.path, PathKind::Iroh, "{route:?}");
    assert_eq!(route.base_url, None, "no URL for background transfers over iroh");
    let paths = core.iroh_paths().await.expect("an open iroh connection");
    println!("phone -> node: {}", show(&paths));
    all_through(&paths, relay);

    let rec = memo_transcribed(&core, inbox.path(), &daemon).await;
    let paths = core.iroh_paths().await.expect("still open after the upload");
    println!("phone -> node after the upload: {}", show(&paths));
    all_through(&paths, relay);
    let a_row = fields_both_ways(&core, ra.path(), &rec).await;
    all_through(&core.iroh_paths().await.unwrap(), relay);

    // Playing it away from home: no URL to stream from, so the audio comes
    // over iroh into the app's cache, checked against the track.
    let freed = core.free_space(nurvoice_mobile::RetentionPolicy { keep_days: 0, target_bytes: 0 }).unwrap();
    assert_eq!(freed.files, 1, "the memo's audio is on the node and transcribed");
    let track = core.recording(rec.clone()).unwrap().unwrap().tracks.remove(0);
    assert_eq!(track.local_path, None);
    assert!(core.audio_download(track.hash.clone()).unwrap().is_none(), "no direct route to stream from");
    let cache = inbox.path().join("cache");
    let file = core.clone().fetch_audio(track.hash.clone(), cache.to_string_lossy().into_owned(), None).await.unwrap();
    assert!(file.starts_with(&*cache.to_string_lossy()) && file.ends_with(".m4a"), "{file}");
    assert_eq!(std::fs::read(&file).unwrap(), M4A, "the node's copy of the memo, byte for byte");
    all_through(&core.iroh_paths().await.unwrap(), relay);

    // A second archive (a laptop) pairs with the first from its ticket and
    // syncs with it as its iroh peer.
    let (laptop, _) = a.pair("laptop", true, PAIRING_VALID_DEFAULT).unwrap();
    let b = start(rb.path(), iroh_only("laptop"), None);
    let peer: PeerSettings = tokio::task::block_in_place(|| b.redeem_peer(&laptop.encode())).unwrap();
    assert_eq!((peer.url.as_str(), peer.iroh.as_deref()), ("", Some(a_id.to_string().as_str())));
    assert_eq!(peer.relays, [relay.to_string()]);
    assert!(tokio::task::block_in_place(|| b.redeem_peer(&laptop.encode())).is_err(), "the ticket works once");
    drop(b);
    // Opening an archive runs migrations and writes schema metadata. Do
    // that once before peer sync starts, not from a poll racing its writes.
    let laptop_archive = Archive::open(rb.path()).unwrap();
    let desk_archive = Archive::open(ra.path()).unwrap();
    let b_settings = NodeSettings { peers: vec![peer], ..iroh_only("laptop") };
    let b = start(rb.path(), b_settings.clone(), None);
    let b_row = until("the memo on the laptop", 60, || {
        let r = by_uid(&laptop_archive, &rec)?;
        (r.notes.title.as_deref() == Some("Einkauf (am PC)")).then_some(r)
    })
    .await;
    assert_eq!(b_row.text.as_deref().map(str::trim), Some(HEARD));
    assert_eq!(b_row.tags, ["liste"]);
    assert!(laptop_archive.timeline(b_row.id).unwrap().is_empty(), "no onward replication");
    let n = until("the audio on the laptop", 30, || {
        let n = laptop_archive.load_audio(b_row.id).ok()?.len();
        (n > 0).then_some(n)
    })
    .await;
    assert!((15_000..=17_500).contains(&n), "{n} samples");
    // The laptop reached the desk through the relay as well.
    let paths = until("the laptop's connection to the desk", 20, || b.p2p().unwrap().paths_to(a_id)).await;
    println!("laptop -> desk: {}", show(&paths));
    all_through(&paths, relay);

    // the phone tags the memo: the laptop waiting at the desk hears of it
    core.add_tag(rec.clone(), "eilig".into()).unwrap();
    let rep = core.clone().sync_now().await.unwrap();
    assert!(rep.sent_ops > 0, "{rep:?}");
    assert!(by_uid(&desk_archive, &rec).unwrap().tags.iter().any(|t| t == "eilig"));
    until("the phone's tag on the laptop", 30, || {
        by_uid(&laptop_archive, &rec).filter(|r| r.tags.iter().any(|t| t == "eilig"))
    })
    .await;

    // the laptop edits offline; back online, its change reaches the desk and the phone
    drop(b);
    let mut tags = by_uid(&laptop_archive, &rec).unwrap().tags;
    tags.push("vom-laptop".into());
    laptop_archive.set_tags(b_row.id, &tags).unwrap();
    drop(laptop_archive);
    let b = start(rb.path(), b_settings, None);
    until("the laptop's tag on the desk", 60, || {
        let r = desk_archive.row(a_row, false).ok()??;
        r.tags.iter().any(|t| t == "vom-laptop").then_some(())
    })
    .await;
    core.clone().sync_now().await.unwrap();
    let mut tags = core.recording(rec.clone()).unwrap().unwrap().summary.tags;
    tags.sort();
    assert_eq!(tags, ["eilig", "liste", "vom-laptop"]);
    let paths = core.iroh_paths().await.unwrap();
    println!("phone -> node at the end: {}", show(&paths));
    all_through(&paths, relay);

    drop(b);
    drop(a);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fallback_relays_come_in_when_the_primary_relay_goes_away_later() {
    use nurvoice_net::p2p::{P2p, P2pConfig};
    use nurvoice_net::relay::RelayPolicy;
    let (primary, primary_url) = local_relay().await;
    let (_fallback, fallback_url) = local_relay().await;
    let mut cfg = P2pConfig::new(nurvoice_net::iroh::SecretKey::generate());
    cfg.bind = vec!["127.0.0.1:0".parse().unwrap()];
    cfg.relays =
        RelayPolicy { primary: vec![primary_url.clone()], fallback: vec![fallback_url.clone()], fallback_after: Duration::from_millis(500) };
    let p = P2p::bind(cfg).await.unwrap();
    let connected_to = |p: &P2p, url: &RelayUrl| {
        use nurvoice_net::iroh::Watcher;
        p.endpoint().home_relay_status().get().iter().any(|s| s.url() == url && s.is_connected())
    };
    until("the primary relay", 10, || connected_to(&p, &primary_url).then_some(())).await;
    // connected in time: no fallback yet
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(!connected_to(&p, &fallback_url), "the fallback relays came in while the primary one worked");
    // the primary relay goes away long after the start
    drop(primary);
    // iroh 1.5 may report a relay that went away as connected until its
    // own ping fails, close to a minute; only then does the fallback start
    until("the fallback relay", 90, || connected_to(&p, &fallback_url).then_some(())).await;
    p.close().await;
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// A node the others reach over pinned HTTPS at `port`.
fn issuer(root: &Path, port: u16) -> NodeHost {
    issuer_with(root, port, None)
}

fn issuer_with(root: &Path, port: u16, daemon: Option<Arc<FakeDaemon>>) -> NodeHost {
    nurvoice_connect::install_crypto();
    let https = NodeSettings {
        tls_bind: vec![format!("127.0.0.1:{port}")],
        urls: vec![format!("https://127.0.0.1:{port}")],
        ..node("desk")
    };
    start(root, https, daemon)
}

fn two_desks(a: &Path, b: &Path) -> (NodeHost, NodeHost) {
    let first = issuer(a, free_port());
    (first, start(b, node("laptop"), None))
}

fn code(h: &NodeHost, name: &str, own: bool) -> String {
    h.pair(name, own, PAIRING_VALID_DEFAULT).unwrap().0.to_uri()
}

fn id_of(h: &NodeHost) -> nurvoice_proto::sync::DeviceId {
    h.devices().unwrap().device()
}

fn lists(h: &NodeHost, other: &NodeHost) -> bool {
    h.devices().unwrap().snapshot().is_listed(&id_of(other))
}

/// Makes every insert into `table` fail while it exists.
struct Broken(rusqlite::Connection);

impl Broken {
    fn table(root: &Path, table: &str) -> Self {
        let db = rusqlite::Connection::open(root.join("nurvoice.db")).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        db.execute_batch(&format!(
            "CREATE TRIGGER broken BEFORE INSERT ON {table} BEGIN SELECT RAISE(FAIL, 'io failed'); END;"
        ))
        .unwrap();
        Self(db)
    }

    fn repair(self) {
        self.0.execute_batch("DROP TRIGGER broken").unwrap();
    }
}

#[test]
fn a_client_code_brings_a_token_without_a_sync_peer() {
    use nurvoice_node::TokenStore;
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (first, second) = two_desks(a.path(), b.path());
    let ticket = code(&first, "automation", false);
    let peer = second.redeem_peer(&ticket).unwrap();
    assert!(peer.device.is_none());
    assert!(!first.tokens().authenticate(&peer.token).unwrap().own);
    assert!(!lists(&first, &second) && !lists(&second, &first));
    // the token was handed over: the code is spent for this node as well
    assert!(second.redeem_peer(&ticket).is_err());
    assert!(first.tokens().authenticate(&peer.token).is_some());
}

#[test]
fn the_same_ticket_finishes_a_pairing_that_could_not_be_stored() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let port = free_port();
    let first = issuer(a.path(), port);
    let second = start(b.path(), node("laptop"), None);
    let ticket = code(&first, "laptop", true);
    let broken = Broken::table(b.path(), "linked_peers");
    let err = second.redeem_peer(&ticket).unwrap_err();
    assert!(format!("{err:#}").contains("io failed"), "{err:#}");
    assert!(lists(&first, &second), "the issuer took the device in");
    assert!(!lists(&second, &first), "no half pairing here");
    // the attempt outlives both processes
    drop((first, second));
    broken.repair();
    let first = issuer(a.path(), port);
    let second = start(b.path(), node("laptop"), None);
    let peer = second.redeem_peer(&ticket).unwrap();
    assert_eq!(peer.device, Some(id_of(&first)));
    assert!(lists(&first, &second) && lists(&second, &first));
    assert_eq!(first.tokens().list().unwrap().len(), 1);
    assert!(second.redeem_peer(&ticket).is_err(), "finished: the code is spent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_renewal_drops_a_pairing_the_user_has_not_confirmed() {
    let (a, b, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let pc = issuer(a.path(), free_port());
    let other = issuer(b.path(), free_port());
    let core = NurVoiceCore::open_with_secrets(
        CoreConfig {
            data_dir: data.path().to_string_lossy().into_owned(),
            source: "ios".into(),
            connect_url: None,
            relay_urls: vec![],
            iroh_enabled: false,
            bridge_enabled: false,
        },
        nurvoice_mobile::secrets::MemorySecrets::new(),
    )
    .unwrap();
    let old = core.device_id();
    core.clone().pair(code(&pc, "phone", true), vec![]).await.unwrap();
    let foreign = core.clone().pair(code(&other, "phone", false), vec![]).await.unwrap();
    core.set_device_name("Telefon".into()).unwrap();
    assert_ne!(core.clone().renew_device(true).await.unwrap(), old);
    assert_eq!(core.device_name(), "Telefon");
    let left: Vec<String> = core.paired_nodes().unwrap().into_iter().map(|n| n.device).collect();
    assert_eq!(left, [foreign.device], "bound to the old identity, or a client of someone else's");
    // the new identity pairs like any device
    let again = core.clone().pair(code(&pc, "phone", true), vec![]).await.unwrap();
    core.set_node_own(again.device, true).unwrap();
    assert_eq!(core.clone().sync_devices().await.unwrap().reached, 1);
}

#[test]
fn a_removed_desktop_issues_and_honours_no_own_codes() {
    use nurvoice_node::TokenStore;
    let (a, b, c) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let port = free_port();
    let first = issuer(a.path(), port);
    let second = start(b.path(), node("laptop"), None);
    let third = start(c.path(), node("third"), None);
    let link = third.redeem_peer(&code(&first, "third", true)).unwrap();
    let before = code(&first, "laptop", true);
    let client = first.tokens().authenticate(&link.token).unwrap();
    third.remove_device(id_of(&first)).unwrap();
    let list = third.devices().unwrap().snapshot().message(id_of(&third));
    first.devices().unwrap().exchange(&client, list).unwrap();
    assert!(first.devices().unwrap().removed_self());

    assert!(first.pair("laptop", true, PAIRING_VALID_DEFAULT).is_err());
    assert!(second.redeem_peer(&before).is_err(), "issued before the removal");
    // a client that sends no proof (an older app) gets none either
    let t: nurvoice_proto::pairing::PairingTicket = before.parse().unwrap();
    assert!(first.tokens().redeem(t.pairing_code.as_deref().unwrap()).unwrap().is_none());
    assert!(first.tokens().list().unwrap().iter().all(|p| p.name != "laptop"));
    let foreign = second.redeem_peer(&code(&first, "automation", false)).unwrap();
    assert!(!first.tokens().authenticate(&foreign.token).unwrap().own);

    first.request_renewal().unwrap();
    drop(first);
    let first = issuer(a.path(), port);
    assert!(first.tokens().authenticate(&foreign.token).is_some(), "a client is no device");
    let peer = second.redeem_peer(&code(&first, "laptop", true)).unwrap();
    assert!(first.tokens().authenticate(&peer.token).unwrap().own);
}

#[test]
fn a_failed_pairing_keeps_the_previous_token() {
    use nurvoice_node::TokenStore;
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (first, second) = two_desks(a.path(), b.path());
    let old = first.tokens().add("laptop", true, Some(nurvoice_proto::sync::DeviceId::new())).unwrap();
    let ticket = code(&first, "laptop", true);
    // the list entry fails, then the token after it
    for table in ["device_list", "paired_clients"] {
        let broken = Broken::table(a.path(), table);
        assert!(second.redeem_peer(&ticket).is_err());
        assert!(first.tokens().authenticate(&old).is_some(), "{table}");
        assert!(!lists(&first, &second) && !lists(&second, &first), "{table}");
        broken.repair();
    }
    let peer = second.redeem_peer(&ticket).unwrap();
    assert!(first.tokens().authenticate(&old).is_none());
    assert!(first.tokens().authenticate(&peer.token).is_some());
}

#[test]
fn another_device_key_is_found_before_the_code_is_spent() {
    use nurvoice_proto::devices::{DeviceRole, NewDevice};
    let (a, b, c) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (first, second) = two_desks(a.path(), b.path());
    let ticket = code(&first, "laptop", true);
    let t: nurvoice_proto::pairing::PairingTicket = ticket.parse().unwrap();
    assert!(t.iroh.is_none() && t.device_key.is_some());
    let other = NewDevice {
        id: t.device,
        key: nurvoice_proto::grant::SigningKey::from_bytes(&[13; 32]).verifying_key().to_bytes(),
        name: "earlier".into(),
        role: DeviceRole::Full,
        ticket: String::new(),
    };
    second.devices().unwrap().announce(other, 100).unwrap();
    let err = second.redeem_peer(&ticket).unwrap_err();
    assert!(err.to_string().contains("key"), "{err:#}");
    assert!(!lists(&first, &second) && first.tokens().list().unwrap().is_empty());
    let third = start(c.path(), node("third"), None);
    assert!(third.redeem_peer(&ticket).is_ok(), "the code was not spent");
}

/// A request body fed by the test.
struct Fed(tokio::sync::mpsc::Receiver<bytes::Bytes>);

impl hyper::body::Body for Fed {
    type Data = bytes::Bytes;
    type Error = std::io::Error;
    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<bytes::Bytes>, std::io::Error>>> {
        self.0.poll_recv(cx).map(|b| b.map(|b| Ok(hyper::body::Frame::data(b))))
    }
}

async fn send<B>(ticket: &nurvoice_proto::pairing::PairingTicket, path: &str, kind: &str, token: &str, body: B) -> (u16, bytes::Bytes)
where
    B: hyper::body::Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<nurvoice_net::BoxError>,
{
    use http_body_util::BodyExt;
    let route = nurvoice_net::client::TcpRoute::parse(&ticket.addrs[0], ticket.tls_sha256).unwrap();
    let req = hyper::Request::post(path)
        .header("content-type", kind)
        .header("authorization", format!("Bearer {token}"))
        .body(body)
        .unwrap();
    let r = route.send(req).await.unwrap();
    (r.status().as_u16(), r.into_body().collect().await.unwrap().to_bytes())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dictation_ends_when_its_phone_is_removed() {
    use nurvoice_proto::devices::RedeemProof;
    let a = tempfile::tempdir().unwrap();
    // without a daemon the node turns a dictation down before it reads the body
    let desk = issuer_with(a.path(), free_port(), Some(Arc::default()));
    let phone = nurvoice_proto::sync::DeviceId::new();
    let key = nurvoice_proto::grant::SigningKey::from_bytes(&[21; 32]);
    let ticket: nurvoice_proto::pairing::PairingTicket = code(&desk, "phone", true).parse().unwrap();
    let code = ticket.pairing_code.clone().unwrap();
    let proof = RedeemProof::sign(&key, phone, ticket.device, &code);
    let body = serde_json::json!({"code": code, "proof": proof}).to_string();
    let (status, answer) = send(&ticket, "/v1/pair/redeem", "application/json", "", nurvoice_net::full(body)).await;
    assert_eq!(status, 200);
    let token = serde_json::from_slice::<nurvoice_proto::pairing::RedeemAnswer>(&answer).unwrap().token;
    // the body never ends: only the removal ends the request
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let running = tokio::spawn(async move {
        send(&ticket, "/v1/dictation", "audio/wav", &token, Fed(rx)).await
    });
    for _ in 0..3 {
        tx.send(bytes::Bytes::from_static(b"RIFF")).await.unwrap();
    }
    // all of it is sent: what is still on its way would meet a closed connection
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!running.is_finished());
    desk.remove_device(phone).unwrap();
    let (status, _) = tokio::time::timeout(Duration::from_secs(10), running).await.unwrap().unwrap();
    assert_eq!(status, 401);
}

/// The daemon's owner socket over `host`'s archive, in the test's own folder.
#[cfg(unix)]
fn owner_socket(root: &Path, host: &Arc<NodeHost>) -> String {
    let socket = root.join("owner.sock").to_str().unwrap().to_string();
    let (tx, _) = mpsc::channel();
    let daemon = nurvoiced::ipc::Daemon::new(Archive::open(root).unwrap(), tx, Default::default(), AsrParams::default())
        .with_node(Some(host.clone()));
    nurvoice_ipc::Server::bind(&socket).unwrap().spawn_local(Arc::new(daemon)).unwrap();
    socket
}

#[cfg(unix)]
#[test]
fn desktop_http_and_ipc_share_the_owner_socket() {
    use nurvoice_proto::{devices::{DeviceRole, NewDevice}, grant::SigningKey, swarm::*, sync::DeviceId};
    use std::io::{Read, Write};
    let root = tempfile::tempdir().unwrap();
    let pc = Arc::new(start(root.path(), node("desk"), None));
    let book = pc.devices().unwrap();
    let (me, other) = (book.device(), DeviceId::new());
    let key = SigningKey::from_bytes(&[2; 32]).verifying_key().to_bytes();
    let before = pc.net().snapshot().devices_revision;
    book.adopt(NewDevice { id: other, key, role: DeviceRole::Full, name: "phone".into(), ticket: String::new() }, 1).unwrap();
    let added = pc.net().snapshot().devices_revision;
    assert_ne!(added, before, "a new device is announced");
    let socket = owner_socket(root.path(), &pc);
    let call = |method: &str, path: &str, body: Option<serde_json::Value>, status: u16| {
        let (got, answer) = nurvoice_ipc::local_call(&socket, method, path, body.as_ref()).unwrap();
        assert_eq!(got, status, "{method} {path}: {answer}");
        assert!(status == 200 || !nurvoice_ipc::local_error(&answer).is_empty());
        answer
    };
    let list = || serde_json::from_value::<Devices>(call("GET", DEVICES, None, 200)).unwrap();
    let phone = |d: Devices| d.devices.into_iter().find(|d| d.id == other.to_string()).unwrap();
    assert!(list().devices[0].local && list().devices[0].id == me.to_string());
    assert_eq!((phone(list()).reachable, phone(list()).last_seen_ms), (None, None), "never in contact");

    let token = pc.tokens().add("phone", true, Some(other)).unwrap();
    assert!(nurvoice_node::TokenStore::authenticate(pc.tokens(), &token).is_some());
    let row = phone(list());
    assert!(row.reachable == Some(true) && row.last_seen_ms.is_some());
    assert_ne!(pc.net().snapshot().devices_revision, added, "it came");
    assert!(row.share_new.is_none() && row.receive.is_none() && row.receive_status.is_none() && !row.editable);
    let refreshed: Devices = serde_json::from_value(call("POST", DEVICES_REFRESH, None, 200)).unwrap();
    assert_eq!(refreshed.devices.len(), 2);
    let text = call("GET", DEVICES, None, 200).to_string();
    assert!(!text.contains(&token) && !text.contains("ticket"));

    let desk = || list().devices.remove(0);
    assert_eq!((desk().share_new, desk().receive, desk().editable), (Some(true), Some(true), true));
    let stop = serde_json::json!({"receive": false});
    call("PATCH", &rules_path(&other.to_string()), Some(stop.clone()), 503);
    let rules: Rules = serde_json::from_value(call("PATCH", &rules_path(&me.to_string()), Some(stop.clone()), 200)).unwrap();
    assert!(rules.share_new && !rules.receive);
    // the other device has an older app: it may go on handing things to this one
    let status = rules.receive_status.unwrap();
    assert_eq!((status.effective, status.pending_devices), (false, vec![other.to_string()]));
    let revision = pc.net().snapshot().devices_revision;
    let both = serde_json::json!({"share_new": false, "receive": true});
    call("PATCH", &rules_path(&me.to_string()), Some(both), 200);
    assert_eq!((desk().share_new, desk().receive), (Some(false), Some(true)));
    assert_ne!(pc.net().snapshot().devices_revision, revision, "a rule is announced");
    call("PATCH", &rules_path(&DeviceId::new().to_string()), Some(stop), 404);
    call("PATCH", &rules_path(&other.to_string()), Some(serde_json::json!({})), 400);
    call("PATCH", &rules_path(&other.to_string()), Some(serde_json::json!({"recieve": false})), 400);
    assert_eq!(phone(list()).receive, None);

    let path = |id: &str| format!("{DEVICES}/{id}");
    call("DELETE", &path(&me.to_string()), None, 400);
    call("DELETE", &path("nobody"), None, 400);
    call("DELETE", &path(&DeviceId::new().to_string()), None, 404);
    call("GET", "/local/v1/nothing", None, 404);
    let mut stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    write!(stream, "DELETE {} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nContent-Length: 0\r\n\r\n", path(&other.to_string())).unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
    assert_eq!(call("DELETE", &path(&other.to_string()), None, 200), serde_json::json!({"listed": true, "told": 0}));
    assert!(nurvoice_node::TokenStore::authenticate(pc.tokens(), &token).is_none());
    assert_eq!(list().devices.len(), 1);
    nurvoice_ipc::Client::connect_to(&socket).unwrap().ping().unwrap();
}

#[cfg(unix)]
#[test]
fn a_recordings_share_is_in_its_row_and_changes_over_the_owner_socket() {
    use nurvoice_base::audio::Source;
    use nurvoice_proto::swarm::*;
    let root = tempfile::tempdir().unwrap();
    let pc = Arc::new(start(root.path(), node("desk"), None));
    let socket = owner_socket(root.path(), &pc);
    let archive = Archive::open(root.path()).unwrap();
    let id = archive.add_recording(nurvoiced::archive::Kind::Memo, 1, &[(Source::Mic { target: None }, vec![0.0; 1600])]).unwrap();
    let me = Some(id_of(&pc).to_string());
    let row = || {
        let rows = nurvoice_ipc::Client::connect_to(&socket).unwrap().list(5).unwrap();
        serde_json::from_value::<RecordingShare>(rows[0]["share"].clone()).unwrap()
    };
    let fresh = row();
    assert_eq!((fresh.recording.as_str(), &fresh.origin, &fresh.origin_name), (id.to_string().as_str(), &me, &None));
    assert!(fresh.made_here && fresh.editable && fresh.shared == Some(true) && fresh.override_shared.is_none());
    let put = |shared: serde_json::Value, status: u16| {
        let body = serde_json::json!({ "shared": shared });
        let (got, answer) = nurvoice_ipc::local_call(&socket, "PUT", &share_path(&id.to_string()), Some(&body)).unwrap();
        assert_eq!(got, status, "{answer}");
        answer
    };
    assert_eq!(serde_json::from_value::<RecordingShare>(put(serde_json::Value::Null, 200)).unwrap(), fresh, "it has no mark to drop");
    let kept: RecordingShare = serde_json::from_value(put(false.into(), 200)).unwrap();
    assert_eq!((kept.shared, kept.override_shared, kept.recording.clone()), (Some(false), Some(false), id.to_string()));
    assert_eq!((row(), &kept.origin), (kept.clone(), &me), "its log moved, it was still made here");
    let (status, got) = nurvoice_ipc::local_call(&socket, "GET", &share_path(&id.to_string()), None).unwrap();
    assert_eq!((status, serde_json::from_value::<RecordingShare>(got).unwrap()), (200, kept));
    put("yes".into(), 400);
    // without a mark it goes by the rule for new ones as it is now
    let dropped: RecordingShare = serde_json::from_value(put(serde_json::Value::Null, 200)).unwrap();
    assert_eq!((dropped.shared, dropped.override_shared), (Some(true), None));
    pc.devices().unwrap().set_rules(id_of(&pc), RulesPatch { share_new: Some(false), receive: None }).unwrap();
    assert_eq!(row(), dropped, "the rule is for new ones");
    assert_eq!(serde_json::from_value::<RecordingShare>(put(true.into(), 200)).unwrap().shared, Some(true));
    let dropped: RecordingShare = serde_json::from_value(put(serde_json::Value::Null, 200)).unwrap();
    assert_eq!((dropped.shared, dropped.override_shared), (Some(false), None));
    let new = archive.add_recording(nurvoiced::archive::Kind::Memo, 1, &[(Source::Mic { target: None }, vec![0.0; 1600])]).unwrap();
    assert_eq!(archive.sharing(new).unwrap().unwrap().shared, Some(false));
    for unknown in ["999", "x"] {
        assert_eq!(nurvoice_ipc::local_call(&socket, "GET", &share_path(unknown), None).unwrap().0, 404);
    }
}

/// Without a call from here: the waiting connection says that the other one
/// is there and that it went.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_desktop_that_goes_is_noticed_and_reported_without_asking() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let port = free_port();
    let first = issuer(a.path(), port);
    let second = start(b.path(), node("laptop"), None);
    tokio::task::block_in_place(|| second.redeem_peer(&code(&first, "laptop", true))).unwrap();
    drop(second);
    // a peer paired at run time is one from the next start on
    let second = start(b.path(), node("laptop"), None);
    let desk = id_of(&first).to_string();
    let seen = |h: &NodeHost, id: &str| {
        let s = h.swarm();
        (s.devices.into_iter().find(|d| d.id == id).unwrap(), s.sync)
    };
    until("the first round", 20, || seen(&second, &desk).1.last_ok_ms).await;
    let laptop = id_of(&second).to_string();
    until("the wait at the desktop", 20, || (seen(&second, &desk).0.reachable == Some(true)).then_some(())).await;
    assert_eq!(seen(&first, &laptop).0.reachable, Some(true), "and the other way round");
    assert!(seen(&second, &desk).1.failures.is_empty());
    let revision = second.net().snapshot().devices_revision;
    drop(first);
    let (gone, _) = until("the desktop's end", 20, || Some(seen(&second, &desk)).filter(|(d, _)| d.reachable == Some(false))).await;
    assert!(gone.last_seen_ms.is_some());
    assert_ne!(second.net().snapshot().devices_revision, revision);
    second.net().sync_now();
    let failure = until("the failed round", 20, || seen(&second, &desk).1.failures.pop()).await;
    assert_eq!((failure.reason.as_str(), failure.device.as_deref(), failure.name.as_str()), ("unreachable", Some(desk.as_str()), "desk"));
    let first = issuer(a.path(), port);
    tokio::task::block_in_place(|| second.refresh_devices());
    assert_eq!(seen(&second, &desk).0.reachable, Some(true), "a refresh finds it again");
    // the one retry may have come before the desktop was back
    second.net().sync_now();
    until("the round after it", 20, || seen(&second, &desk).1.failures.is_empty().then_some(())).await;
    // the time is kept over a restart
    drop((first, second));
    let second = start(b.path(), node("laptop"), None);
    assert!(seen(&second, &desk).0.last_seen_ms.is_some());
}

/// There is no archive to sync with a gateway; the list exchange alone
/// decides how the round went.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gateway_that_does_not_answer_is_in_the_sync_state_and_tried_again() {
    nurvoice_connect::install_crypto();
    let (server, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut cfg: nurvoice_server::config::Config = toml::from_str("profile = 'gateway'\nname = 'gateway'").unwrap();
    cfg.data_dir = server.path().into();
    cfg.listen.https = Some(addr);
    cfg.listen.public_urls = vec![format!("https://{addr}")];
    let gateway = nurvoice_server::app::build(&cfg, None).unwrap();
    let handler = nurvoice_node::NetHandler::for_router(gateway.app.clone());
    let cert = nurvoice_net::tls::NodeCert::load_or_create(server.path(), &cfg.listen.tls_names).unwrap();
    let task = tokio::spawn(nurvoice_net::server::serve_tls(listener, cert.acceptor().unwrap(), handler.clone()));
    let ticket = server_device_ticket(handler.clone()).await;
    let pc = start(root.path(), node("desk"), None);
    tokio::task::block_in_place(|| pc.redeem_peer(&ticket)).unwrap();
    drop(pc);
    let pc = start(root.path(), node("desk"), None);
    until("a round with the gateway", 20, || pc.swarm().sync.last_ok_ms).await;
    assert!(pc.swarm().sync.failures.is_empty());
    task.abort();
    let _ = task.await;
    pc.net().sync_now();
    let failure = until("the failure", 20, || pc.swarm().sync.failures.pop()).await;
    assert_eq!((failure.device, failure.reason.as_str()), (Some(gateway.device.to_string()), "unreachable"));
    let away = pc.swarm().devices.into_iter().find(|d| !d.local).unwrap();
    assert_eq!((away.reachable, away.kind.as_deref()), (Some(false), Some("server")));
    // back before the one retry: no change here is needed to find it
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let task = tokio::spawn(nurvoice_net::server::serve_tls(listener, cert.acceptor().unwrap(), handler));
    pc.net().sync_now();
    until("the gateway again", 20, || pc.swarm().sync.failures.is_empty().then_some(())).await;
    task.abort();
}

fn phone_core(data: &Path, secrets: &Arc<nurvoice_mobile::secrets::MemorySecrets>) -> Arc<NurVoiceCore> {
    NurVoiceCore::open_with_secrets(
        CoreConfig {
            data_dir: data.to_string_lossy().into_owned(),
            source: "ios".into(),
            connect_url: None,
            relay_urls: vec![],
            iroh_enabled: false,
            bridge_enabled: false,
        },
        secrets.clone(),
    )
    .unwrap()
}

/// A home server with a full archive over pinned HTTPS, as long as it runs.
struct Home {
    server: nurvoice_server::app::Server,
    handler: nurvoice_node::NetHandler,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Home {
    async fn start(dir: &Path, addr: std::net::SocketAddr) -> Self {
        nurvoice_connect::install_crypto();
        let mut cfg: nurvoice_server::config::Config = toml::from_str("profile = 'home'\nstorage = 'collection'\nname = 'depot'").unwrap();
        // the server of this build has no worker
        cfg.roles.retain(|r| *r != nurvoice_server::config::Role::Worker);
        cfg.data_dir = dir.into();
        cfg.listen.https = Some(addr);
        cfg.listen.public_urls = vec![format!("https://{addr}")];
        let server = nurvoice_server::app::build(&cfg, None).unwrap();
        let handler = nurvoice_node::NetHandler::for_router(server.app.clone());
        let cert = nurvoice_net::tls::NodeCert::load_or_create(dir, &cfg.listen.tls_names).unwrap();
        let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
        let task = tokio::spawn(nurvoice_net::server::serve_tls(listener, cert.acceptor().unwrap(), handler.clone()));
        Self { server, handler, task }
    }

    /// The recording `uid` as the archive there has it.
    fn title(&self, uid: &str) -> Option<String> {
        let replica = self.server.collection.as_ref().unwrap().replica().lock().unwrap();
        let state = replica.recording(nurvoice_proto::sync::Uid::parse(uid).unwrap()).unwrap()?;
        (!state.is_purged()).then(|| state.title().unwrap_or_default().to_owned())
    }

    /// Everything its log holds.
    fn log(&self) -> String {
        let replica = self.server.collection.as_ref().unwrap().replica().lock().unwrap();
        serde_json::to_string(&replica.ops_since(&Default::default(), None).unwrap().0).unwrap()
    }

    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

/// How many files under `dir` hold `needle`.
fn holding(dir: &Path, needle: &[u8]) -> usize {
    let entries = std::fs::read_dir(dir).map(|all| all.filter_map(Result::ok)).into_iter().flatten();
    entries
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                return holding(&path, needle);
            }
            usize::from(std::fs::read(&path).is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle)))
        })
        .sum()
}

/// A phone, a PC and a home server behind the PC, none of which knows a rule
/// before another one hands it over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rules_hold_between_a_phone_a_pc_and_a_home_server() {
    use nurvoice_base::audio::Source;
    use nurvoice_mobile::MobileError;
    use nurvoice_proto::swarm::RulesPatch;
    use nurvoiced::archive::Kind;
    let (root, data, depot, inbox) =
        (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let addr: std::net::SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let home = Home::start(depot.path(), addr).await;
    let port = free_port();
    let daemon = Arc::new(FakeDaemon::default());
    let open_pc = || {
        let https = NodeSettings { tls_bind: vec![format!("127.0.0.1:{port}")], urls: vec![format!("https://127.0.0.1:{port}")], ..node("desk") };
        start(root.path(), https, Some(daemon.clone()))
    };
    let pc = open_pc();
    let ticket = server_device_ticket(home.handler.clone()).await;
    tokio::task::block_in_place(|| pc.redeem_peer(&ticket)).unwrap();
    drop(pc);
    let pc = open_pc();
    let secrets = nurvoice_mobile::secrets::MemorySecrets::new();
    let core = phone_core(data.path(), &secrets);
    let paired = core.clone().pair(code(&pc, "phone", true), vec![]).await.unwrap();
    core.set_node_own(paired.device.clone(), true).unwrap();
    core.clone().sync_devices().await.unwrap();
    let (desk, phone_id, home_id) = (id_of(&pc), core.device_id(), home.server.device);
    let phone_dev = nurvoice_proto::sync::DeviceId::parse(&phone_id).unwrap();
    until("the home server's list", 20, || {
        core.swarm_devices().unwrap().iter().any(|d| d.id == home_id.to_string()).then_some(())
            .filter(|()| pc.devices().unwrap().snapshot().is_listed(&home_id))
            .or_else(|| { let c = core.clone(); tokio::spawn(async move { c.sync_devices().await }); None })
    })
    .await;
    let archive = Archive::open(root.path()).unwrap();
    let record = |title: &str| {
        let id = archive.add_recording(Kind::Memo, 1, &[(Source::Mic { target: None }, vec![0.0; 1600])]).unwrap();
        archive.set_user_title(id, Some(title)).unwrap();
        (id, archive.row(id, false).unwrap().unwrap().uid.unwrap())
    };
    let (_, first) = record("vom PC");
    until("the PC's recording on the home server", 20, || home.title(&first).filter(|t| t == "vom PC")).await;

    // ---- the phone turns sharing off at the PC, from afar
    let rules = core.set_device_rules(desk.to_string(), Some(false), None).unwrap();
    assert_eq!(rules.share_new_status.unwrap().pending_devices, [desk.to_string()], "the PC has not confirmed it");
    let refused = core.set_device_rules(desk.to_string(), Some(true), None);
    assert!(matches!(refused, Err(MobileError::Forbidden { .. })), "{refused:?}");
    let devices = core.clone().refresh_swarm_devices().await.unwrap();
    let row = devices.iter().find(|d| d.id == desk.to_string()).unwrap();
    assert!(row.share_new == Some(false) && row.share_new_status.as_ref().unwrap().effective && row.editable);
    let (kept_row, kept) = record("geheim am PC");
    core.clone().sync_now().await.unwrap();
    assert!(core.recording(kept.clone()).unwrap().is_none());
    // the home server cannot loosen it either
    let patch = format!("PATCH {}", nurvoice_proto::swarm::rules_path(&desk.to_string()));
    let mut answer = (0, serde_json::Value::Null);
    for _ in 0..100 {
        answer = on_server_socket(home.handler.clone(), &patch, r#"{"share_new":true}"#).await;
        if answer.0 == 403 {
            break;
        }
        assert_eq!((answer.0, &answer.1["share_new"]), (200, &true.into()), "nothing to loosen before it heard of it");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(answer.0, 403, "{}", answer.1);
    assert!(!home.log().contains("geheim"));
    // one recording of the PC against the rule, and back
    archive.set_share(kept_row, Some(nurvoice_base::ipc::ShareMark::Shared)).unwrap();
    let out = archive.row(kept_row, false).unwrap().unwrap().uid.unwrap();
    until("the released recording on the home server", 20, || home.title(&out)).await;
    archive.set_share(kept_row, None).unwrap();
    until("its end there", 20, || home.title(&out).is_none().then_some(())).await;
    until("no word of it", 20, || (!home.log().contains("geheim")).then_some(())).await;

    // ---- a recording of the phone: shared, kept back, shared again
    let memo = memo_transcribed(&core, inbox.path(), &daemon).await;
    core.set_title(memo.clone(), Some("vom Telefon".into())).unwrap();
    core.clone().sync_now().await.unwrap();
    assert!(by_uid(&archive, &memo).is_some());
    until("the phone's recording on the home server", 20, || home.title(&memo).filter(|t| t == "vom Telefon")).await;
    let back = core.set_recording_share(memo.clone(), Some(false)).unwrap().recording;
    core.clone().sync_now().await.unwrap();
    assert!(by_uid(&archive, &memo).is_none() && by_uid(&archive, &back).is_none());
    until("its end on the home server", 20, || home.title(&memo).is_none().then_some(())).await;
    let state = core.recording(back.clone()).unwrap().unwrap();
    assert!(state.summary.audio_on_device && state.transcript.is_some(), "the original stays whole");
    let again = core.set_recording_share(back.clone(), Some(true)).unwrap().recording;
    core.clone().sync_now().await.unwrap();
    assert_eq!(by_uid(&archive, &again).unwrap().text.as_deref().map(str::trim), Some(HEARD));
    until("it is back on the home server", 20, || home.title(&again)).await;

    // ---- a recording kept on the phone is transcribed by the PC and never lies there
    core.set_device_rules(phone_id.clone(), Some(false), None).unwrap();
    let private = memo_transcribed(&core, inbox.path(), &daemon).await;
    core.set_title(private.clone(), Some("nur hier".into())).unwrap();
    core.clone().sync_now().await.unwrap();
    assert!(core.recording(private.clone()).unwrap().unwrap().transcript.is_some());
    assert!(by_uid(&archive, &private).is_none() && home.title(&private).is_none());
    let item = core.queue(true).unwrap().into_iter().find(|i| i.recording == private).unwrap();
    let job = pc.node().job(&nurvoice_proto::api::JobId::parse(&item.job).unwrap()).unwrap();
    assert!(job.recording.is_none() && job.result.is_some());
    for dir in [root.path(), depot.path()] {
        assert_eq!((holding(dir, private.as_bytes()), holding(dir, b"nur hier")), (0, 0), "{}", dir.display());
    }

    // ---- the home server is away while the phone is told to receive nothing
    home.stop().await;
    pc.devices().unwrap().set_rules(phone_dev, RulesPatch { share_new: None, receive: Some(false) }).unwrap();
    let missing = |h: &NodeHost| h.devices().unwrap().snapshot().rules_of(phone_dev).unwrap().receive_status.unwrap().pending_devices;
    assert_eq!(missing(&pc), [home_id.to_string()], "it may still hand something to the phone");
    archive.set_share(kept_row, Some(nurvoice_base::ipc::ShareMark::Shared)).unwrap();
    let news = archive.row(kept_row, false).unwrap().unwrap().uid.unwrap();
    // the phone has not heard yet; the PC holds back all the same
    let r = core.clone().sync_now().await.unwrap();
    assert_eq!(r.received_ops, 0);
    // restarts on both sides change nothing
    drop((pc, core));
    let pc = open_pc();
    let core = phone_core(data.path(), &secrets);
    assert_eq!(missing(&pc), [home_id.to_string()]);
    core.clone().sync_devices().await.unwrap();
    let me = core.swarm_devices().unwrap().remove(0);
    assert_eq!((me.share_new, me.receive, me.editable), (Some(false), Some(false), true));
    assert_eq!(core.recording_share(private.clone()).unwrap().shared, Some(false));
    let r = core.clone().sync_now().await.unwrap();
    assert!(r.received_ops == 0 && core.recording(news.clone()).unwrap().is_none());
    assert!(core.recording(first.clone()).unwrap().is_some(), "what it has stays");

    // ---- the home server comes back: it confirms, the phone allows it again
    let home = Home::start(depot.path(), addr).await;
    pc.net().sync_now();
    until("the confirmation of the home server", 30, || missing(&pc).is_empty().then_some(())).await;
    until("what it missed", 20, || home.title(&news)).await;
    core.set_device_rules(phone_id, Some(true), Some(true)).unwrap();
    core.clone().sync_devices().await.unwrap();
    core.clone().sync_now().await.unwrap();
    assert!(core.recording(news).unwrap().is_some(), "what was held back follows");
    assert!(home.title(&private).is_none() && core.recording_share(private).unwrap().shared == Some(false));
    home.stop().await;
}

#[test]
fn the_configured_share_mode_starts_the_rule_and_counts_again_when_it_changed() {
    use nurvoice_base::{audio::Source, ipc::ShareMark};
    use nurvoice_proto::{devices::{DeviceRole, NewDevice}, grant::SigningKey, swarm::RulesPatch, sync::DeviceId};
    use nurvoiced::{archive::Kind, config::ShareMode};
    let root = tempfile::tempdir().unwrap();
    let archive = Archive::open(root.path()).unwrap();
    archive.set_share_mode(ShareMode::Whitelist);
    let record = || archive.add_recording(Kind::Memo, 1, &[(Source::Mic { target: None }, vec![0.0; 1600])]).unwrap();
    let shared = |id: i64| archive.sharing(id).unwrap().unwrap().shared.unwrap();
    // an archive from before the rules, one recording marked by hand
    let (plain, marked) = (record(), record());
    archive.set_share(marked, Some(ShareMark::Shared)).unwrap();
    let start = |mode| start(root.path(), NodeSettings { share: Some(mode), ..node("desk") }, None);
    let rule = |h: &NodeHost| h.swarm().devices.remove(0).share_new.unwrap();
    let set = |h: &NodeHost, share: bool| {
        h.devices().unwrap().set_rules(id_of(h), RulesPatch { share_new: Some(share), receive: None }).unwrap();
    };

    let pc = start(ShareMode::Whitelist);
    assert!(!rule(&pc) && !shared(record()));
    assert_eq!((shared(plain), shared(marked)), (false, true), "what is there stays as it was");
    // changed on the device: the rule decides, also after a restart with the old setting
    set(&pc, true);
    assert!(shared(record()));
    drop(pc);
    let pc = start(ShareMode::Whitelist);
    assert!(rule(&pc) && shared(record()));
    set(&pc, false);
    drop(pc);
    // a new setting is a decision on the device too
    let pc = start(ShareMode::Blacklist);
    assert!(rule(&pc) && shared(record()));

    // a block of another device: the setting that was there before does not lift it
    let (other, key) = (DeviceId::new(), SigningKey::from_bytes(&[2; 32]));
    let book = pc.devices().unwrap();
    book.adopt(NewDevice { id: other, key: key.verifying_key().to_bytes(), role: DeviceRole::Full, name: "phone".into(), ticket: String::new() }, 1).unwrap();
    let mut list = book.snapshot();
    list.announce_self(NewDevice { id: other, key: key.verifying_key().to_bytes(), role: DeviceRole::Full, name: "phone".into(), ticket: String::new() }, &key, 2).unwrap();
    list.set_rules(other, &key, id_of(&pc), RulesPatch { share_new: Some(false), receive: None }).unwrap();
    book.absorb(nurvoice_node::ListPeer::Device(other), list.message(other)).unwrap();
    assert!(!rule(&pc) && !shared(record()), "from the moment it is stored");
    drop(pc);
    // the daemon records before its node is up
    archive.set_share_mode(ShareMode::Blacklist);
    assert!(!shared(record()));
    let pc = start(ShareMode::Blacklist);
    assert!(!rule(&pc) && !shared(record()));
    drop(pc);
    // an older version ran in between and wrote the list without the rules
    let db = rusqlite::Connection::open(root.path().join("nurvoice.db")).unwrap();
    db.execute("UPDATE device_list SET json = json_remove(json, '$.rules', '$.rules_seen')", []).unwrap();
    drop(db);
    assert!(!shared(record()));
    let pc = start(ShareMode::Blacklist);
    assert!(!rule(&pc) && !shared(record()));
    set(&pc, true);
    assert!(shared(record()));
    drop(pc);
    // a stricter setting counts before the node took it over
    archive.set_share_mode(ShareMode::Whitelist);
    assert!(!shared(record()));
    archive.set_share_mode(ShareMode::Blacklist);
    assert!(shared(record()));
    // an entry that cannot be read may hold a block
    let db = rusqlite::Connection::open(root.path().join("nurvoice.db")).unwrap();
    db.execute("UPDATE device_list SET json = '{'", []).unwrap();
    assert!(!shared(record()));
}

/// The list of a device whose clock runs ahead is news once, not with every
/// round, or each round would start the next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_entry_from_a_clock_that_runs_ahead_leaves_the_sync_idle() {
    use nurvoice_proto::devices::NewDevice;
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (one, two) = two_desks(a.path(), b.path());
    let ticket = code(&one, "laptop", true);
    tokio::task::block_in_place(|| two.redeem_peer(&ticket)).unwrap();
    drop(two);
    let two = start(b.path(), node("laptop"), None);
    until("lists", 20, || (lists(&one, &two) && lists(&two, &one)).then_some(())).await;
    let book = one.devices().unwrap();
    let rec = book.live_record(&book.device()).unwrap();
    let key = nurvoice_net::keys::load_or_create_secret_key(&a.path().join("node").join("iroh.key")).unwrap();
    let ahead = nurvoice_sync::now_ms() + 3_600_000;
    let renamed = NewDevice { id: rec.id, key: rec.key, name: "umbenannt".into(), role: rec.body.role, ticket: rec.body.ticket.clone() };
    book.announce_self(renamed, &nurvoice_proto::grant::SigningKey::from_bytes(&key.to_bytes()), ahead).unwrap();
    two.net().sync_now();
    let there = two.devices().unwrap();
    until("the new name", 20, || there.live_record(&rec.id).filter(|r| r.body.name == "umbenannt")).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let mut changes = there.changes();
    for _ in 0..3 {
        two.net().sync_now();
        let changed = tokio::time::timeout(Duration::from_secs(1), changes.changed()).await;
        assert!(changed.is_err(), "the same entry counted as a change");
    }
}

/// A recording kept back leaves nothing at the devices that had it, the
/// audio file of the home server included, and comes back whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recording_kept_back_leaves_no_audio_at_the_others() {
    let (root, data, depot, inbox) =
        (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let addr: std::net::SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let home = Home::start(depot.path(), addr).await;
    let port = free_port();
    let daemon = Arc::new(FakeDaemon::default());
    let open_pc = || {
        let https = NodeSettings { tls_bind: vec![format!("127.0.0.1:{port}")], urls: vec![format!("https://127.0.0.1:{port}")], ..node("desk") };
        start(root.path(), https, Some(daemon.clone()))
    };
    let pc = open_pc();
    let ticket = server_device_ticket(home.handler.clone()).await;
    tokio::task::block_in_place(|| pc.redeem_peer(&ticket)).unwrap();
    drop(pc);
    let pc = open_pc();
    let core = phone_core(data.path(), &nurvoice_mobile::secrets::MemorySecrets::new());
    let paired = core.clone().pair(code(&pc, "phone", true), vec![]).await.unwrap();
    core.set_node_own(paired.device.clone(), true).unwrap();
    core.clone().sync_devices().await.unwrap();
    let memo = memo_transcribed(&core, inbox.path(), &daemon).await;
    core.set_title(memo.clone(), Some("vom Telefon".into())).unwrap();
    core.clone().sync_now().await.unwrap();
    let sound = &M4A[M4A.len() / 2..M4A.len() / 2 + 64];
    let with_audio = |n: usize| {
        let copies = [root.path(), depot.path()].map(|dir| holding(dir, sound));
        (copies == [n, n]).then_some(())
    };
    until("the audio at both", 30, || with_audio(1)).await;
    let kept = core.set_recording_share(memo.clone(), Some(false)).unwrap().recording;
    core.clone().sync_now().await.unwrap();
    until("its end at both", 20, || with_audio(0).filter(|()| home.title(&memo).is_none())).await;
    // the same audio under a new id is asked for again
    let again = core.set_recording_share(kept, Some(true)).unwrap().recording;
    core.clone().sync_now().await.unwrap();
    until("the audio at both again", 30, || with_audio(1).filter(|()| home.title(&again).is_some())).await;
    home.stop().await;
}
