//! The Connect bridge end to end on loopback: a local NurVoice Connect with
//! the bridge on, the daemon's node with `connect_url` (so it has a bridge
//! key and polls its mailbox), and the phone's core, which cannot reach
//! the node and seals its upload for the bridge. The test runs the
//! transfers the core plans the way URLSession would; the transcript must
//! come back through the app's own mailbox, the job must belong to the
//! paired client, and the node's mailbox must be empty afterwards. Uploads
//! that prove no paired client (removed, wrong token, another client's
//! device) are deleted without running.

use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Full;
use hyper::Request;
use nurvoice_mobile::secrets::MemorySecrets;
use nurvoice_mobile::{
    CoreConfig, NetworkConditions, NetworkKind, NurVoiceCore, QueueStage, RecordingKind, TrackRole,
    TransferPurpose, TransferRequest, TransferResponse,
};
use nurvoice_net::client::{TcpRoute, read_body};
use nurvoice_mobile::bridge::{ClientProof, KeyPair, UPLOAD_VERSION, UploadHeader};
use nurvoice_proto::api::{JobId, TranscriptionRequest};
use nurvoice_proto::connect::bridge_mailbox;
use nurvoice_proto::pairing::fingerprint_hex;
use nurvoice_proto::sync::DeviceId;
use nurvoice_proto::pairing::PairingTicket;
use nurvoiced::asr::{AsrParams, Transcript};
use nurvoiced::config::NodeSettings;
use nurvoiced::node::{Daemon, DaemonEngine, HostOptions, NodeHost, NodeWork, PAIRING_VALID_DEFAULT};
use nurvoiced::sync::RemoteChange;

const M4A: &[u8] = include_bytes!("../../nurvoice-decode/tests/data/tone-1s.m4a");
const HEARD: &str = "Brot über die Brücke";

#[derive(Default)]
struct FakeDaemon {
    samples: Mutex<Vec<usize>>,
}

impl Daemon for FakeDaemon {
    fn transcribe(&self, work: NodeWork) {
        self.samples.lock().unwrap().push(work.samples.len());
        let _ = work.reply.send(Ok(Transcript { text: HEARD.into(), segments: vec![], elapsed: Duration::ZERO }));
    }
    fn cancel(&self, _id: u64) {}
    fn dictation(&self, _samples: Vec<f32>, _device: Option<String>, reply: mpsc::Sender<Result<String, String>>) {
        let _ = reply.send(Err("no dictation here".into()));
    }
    fn synced(&self, _changes: Vec<RemoteChange>) {}
}

/// NurVoice Connect with the bridge on, on loopback; it stops when the
/// first value is dropped.
async fn local_connect(dir: &Path) -> (impl Sized, String) {
    nurvoice_connect::install_crypto();
    let text = format!("data_dir = {:?}\n[bridge]\nenabled = true\n", dir.display().to_string());
    let cfg = nurvoice_connect::config::Config::from_toml(&text).unwrap();
    let state = nurvoice_connect::AppState::from_config(&cfg).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(nurvoice_connect::serve(listener, Arc::new(state), async move {
        let _ = stopped.await;
    }));
    (stop, format!("http://{addr}"))
}

fn start(root: &Path, connect_url: Option<String>, daemon: Arc<FakeDaemon>) -> NodeHost {
    let mut settings = NodeSettings {
        enabled: true,
        name: Some("pc".into()),
        bind: vec!["127.0.0.1:0".into()],
        tls_bind: vec![],
        bonjour: false,
        iroh: false,
        ..Default::default()
    };
    settings.notify.connect_url = connect_url;
    let engine = Arc::new(DaemonEngine::new(daemon.clone(), AsrParams::default(), "turbo".into(), Default::default()));
    NodeHost::start(HostOptions {
        archive_root: root.to_path_buf(),
        settings,
        engine: Some(engine),
        daemon: Some(daemon),
        watch: None,
    })
    .unwrap()
}

fn wifi() -> NetworkConditions {
    NetworkConditions { network: NetworkKind::Wifi, expensive: false, constrained: false, low_power: false }
}

/// A plain HTTP exchange on loopback: status and body.
async fn http(method: &str, url: &str, body: Vec<u8>) -> (u16, Vec<u8>) {
    http_as(method, url, body, None).await
}

/// [`http`] with a bearer token.
async fn http_as(method: &str, url: &str, body: Vec<u8>, token: Option<&str>) -> (u16, Vec<u8>) {
    let auth: Vec<(String, String)> = token.map(|t| ("Authorization".to_string(), format!("Bearer {t}"))).into_iter().collect();
    let (status, _, body) = http_with(method, url, body, &auth).await;
    (status, body)
}

/// A plain HTTP exchange with request headers: status, answer headers, body.
async fn http_with(method: &str, url: &str, body: Vec<u8>, headers: &[(String, String)]) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let rest = url.strip_prefix("http://").unwrap();
    let (authority, path) = rest.split_at(rest.find('/').unwrap());
    let route = TcpRoute::parse(&format!("http://{authority}"), None).unwrap();
    let mut req = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        req = req.header(name, value);
    }
    let req = req.body(Full::new(Bytes::from(body))).unwrap();
    let resp = route.send(req).await.unwrap();
    let status = resp.status().as_u16();
    let answered = resp.headers().iter().map(|(n, v)| (n.to_string(), v.to_str().unwrap_or_default().to_string())).collect();
    (status, answered, read_body(resp, 1 << 26).await.unwrap().to_vec())
}

/// The headers that open the node's own mailbox: only the holder of the
/// node's bridge key (`<archive>/node/bridge.key`) can make them.
async fn node_owner(connect_url: &str, root: &Path) -> Vec<(String, String)> {
    let secret: [u8; 32] = std::fs::read(root.join("node/bridge.key")).unwrap().try_into().unwrap();
    let node = nurvoice_node::bridge::KeyPair::from_secret(secret);
    let list = format!("{connect_url}/connect/v1/bridge/{}", bridge_mailbox(&node.public()));
    // without proof nobody lists a mailbox; the refusal names the gateway's key
    let (status, answered, _) = http_with("GET", &list, vec![], &[]).await;
    assert_eq!(status, 401, "a mailbox is closed to everyone but its owner");
    let gateway = answered.iter().find(|(n, _)| n == nurvoice_proto::endpoints::BRIDGE_GATEWAY_KEY).expect("the gateway names its key");
    let gateway = nurvoice_proto::pairing::parse_hex32(&gateway.1).unwrap();
    let proof = nurvoice_mobile::bridge::mailbox_access(&node, &gateway).unwrap();
    vec![
        (nurvoice_proto::endpoints::BRIDGE_MAILBOX_KEY.to_string(), fingerprint_hex(&node.public())),
        ("Authorization".to_string(), format!("Bearer {}", fingerprint_hex(&proof))),
    ]
}

/// Waits until the node has taken everything out of its mailbox.
async fn mailbox_emptied(connect_url: &str, key: &[u8; 32], root: &Path) {
    let list = format!("{connect_url}/connect/v1/bridge/{}", bridge_mailbox(key));
    let owner = node_owner(connect_url, root).await;
    for _ in 0..100 {
        let (status, _, body) = http_with("GET", &list, vec![], &owner).await;
        assert_eq!(status, 200);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        if v["objects"].as_array().unwrap().is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the node leaves objects in its mailbox");
}

/// Seals an upload as an app would, with `token` and `device` in its
/// proof, and puts it into the node's mailbox. Answers the job id.
async fn put_upload(connect_url: &str, node_key: &[u8; 32], token: &str, device: &str, dir: &Path) -> JobId {
    let job = JobId::new();
    let reply = KeyPair::generate();
    let header = UploadHeader {
        version: UPLOAD_VERSION,
        client: ClientProof { device: device.into(), proof: String::new() },
        cloud: None,
        request: TranscriptionRequest { job_id: Some(job), r#async: true, ..Default::default() },
        mime: "audio/mp4".into(),
        file_name: Some("memo.m4a".into()),
        reply_key: fingerprint_hex(&reply.public()),
        reply_mailbox: bridge_mailbox(&reply.public()),
    };
    let (audio, sealed) = (dir.join(format!("{job}.m4a")), dir.join(format!("{job}.nvb")));
    std::fs::write(&audio, M4A).unwrap();
    nurvoice_mobile::bridge::seal_upload_file(node_key, &header, token, &audio, &sealed).unwrap();
    let url = format!("{connect_url}/connect/v1/bridge/{}/{job}.upload", bridge_mailbox(node_key));
    let (status, _) = http("PUT", &url, std::fs::read(&sealed).unwrap()).await;
    assert_eq!(status, 201);
    job
}

/// Runs a planned transfer the way URLSession would.
async fn run(t: &TransferRequest) -> TransferResponse {
    let body = t.body_file.as_ref().map(|f| std::fs::read(f).unwrap()).unwrap_or_default();
    let sent: Vec<(String, String)> = t.headers.iter().map(|h| (h.name.clone(), h.value.clone())).collect();
    let (status, answered, body) = http_with(&t.method, &t.url, body, &sent).await;
    let headers = answered.into_iter().map(|(name, value)| nurvoice_mobile::HttpHeader { name, value }).collect();
    TransferResponse { status, headers, body: Some(body), body_file: None }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_goes_over_the_bridge_and_its_transcript_comes_back() {
    let (connect_dir, root, data, inbox) =
        (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (_connect, connect_url) = local_connect(connect_dir.path()).await;
    let daemon = Arc::new(FakeDaemon::default());
    let host = start(root.path(), Some(connect_url.clone()), daemon.clone());

    // the node's key is kept and new tickets carry it
    let key = host.bridge_key().expect("a bridge key with connect_url");
    let stored = std::fs::read(root.path().join("node/bridge.key")).unwrap();
    assert_eq!(nurvoice_node::bridge::KeyPair::from_secret(stored.try_into().unwrap()).public(), key);
    let (offered, _) = host.pair("phone", true, PAIRING_VALID_DEFAULT).unwrap();
    assert_eq!(offered.bridge_key, Some(key));
    let back: PairingTicket = offered.to_uri().parse().unwrap();
    assert_eq!(back.bridge_key, Some(key));

    // the phone, paired with a token for its device id, reaches the node by
    // no way of its own
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let ticket = PairingTicket {
        addrs: vec![format!("http://127.0.0.1:{dead}")],
        token: String::new(),
        pairing_code: None,
        ..offered
    };
    let core = NurVoiceCore::open_with_secrets(
        CoreConfig {
            data_dir: data.path().to_string_lossy().into_owned(),
            source: "ios".into(),
            connect_url: Some(connect_url.clone()),
            relay_urls: vec![],
            iroh_enabled: false,
            bridge_enabled: true,
        },
        MemorySecrets::new(),
    )
    .unwrap();
    let ticket = PairingTicket {
        token: host.tokens().add("phone", true, Some(DeviceId::parse(&core.device_id()).unwrap())).unwrap(),
        ..ticket
    };
    core.clone().pair(ticket.to_uri(), vec![]).await.unwrap();
    // the node answered as the user's own when it was last reachable (a token
    // that came with the ticket says nothing; `/health` does)
    rusqlite::Connection::open(data.path().join("nurvoice.db"))
        .unwrap()
        .execute("UPDATE m_nodes SET own = 1", [])
        .unwrap();
    assert!(core.clone().connect(vec![]).await.is_err());

    let rec = core.create_recording(RecordingKind::Memo, 1_000, 1_000, Some("ios".into())).unwrap();
    let file = inbox.path().join("memo.m4a");
    std::fs::write(&file, M4A).unwrap();
    core.add_audio(rec.clone(), file.to_string_lossy().into_owned(), "audio/mp4".into(), TrackRole::Mic, 0).unwrap();
    let item = core.enqueue_transcription(rec.clone(), false, Some("de".into())).unwrap()[0].id;

    let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
    assert_eq!(plan.len(), 1, "{plan:?}");
    let up = &plan[0];
    assert_eq!(up.purpose, TransferPurpose::BridgeUpload);
    assert!(up.url.starts_with(&format!("{connect_url}/connect/v1/bridge/{}/", bridge_mailbox(&key))), "{}", up.url);
    let out = core.transfer_finished(up.transfer_id.clone(), run(up).await).unwrap();
    assert_eq!(out.item.unwrap().stage, QueueStage::Waiting);

    // the app long-polls its own mailbox; the node answers into it
    let mut wait = out.follow_up.into_iter().next().expect("a wait for the result");
    let mut rounds = 0;
    loop {
        assert_eq!(wait.purpose, TransferPurpose::BridgeResult);
        let out = core.transfer_finished(wait.transfer_id.clone(), run(&wait).await).unwrap();
        if out.item.as_ref().is_some_and(|i| i.stage == QueueStage::Transcribed) {
            break;
        }
        rounds += 1;
        assert!(rounds < 4, "no result over the bridge: {out:?}");
        wait = out.follow_up.into_iter().next().expect("another wait");
    }
    assert_eq!(core.queue(true).unwrap().iter().find(|i| i.id == item).unwrap().stage, QueueStage::Transcribed);
    let shown = core.recording(rec).unwrap().unwrap().transcript.expect("a transcript on the phone");
    assert_eq!(shown.text.trim(), HEARD);
    assert_eq!(shown.model, "turbo");
    let n = *daemon.samples.lock().unwrap().last().expect("the worker got the audio");
    assert!((15_000..=17_500).contains(&n), "the M4A decoded to about a second at 16 kHz: {n} samples");

    // the job is the phone's, as if it had come over HTTP: its own class,
    // visible to its token, not to another client's
    let job = core.queue(true).unwrap().into_iter().find(|i| i.id == item).unwrap().job;
    let node_url = format!("http://{}/v1/jobs/{job}", host.reachable().local[0]);
    let (status, body) = http_as("GET", &node_url, vec![], Some(&ticket.token)).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let seen: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(seen["class"], "own");
    let friend = host.tokens().add("friend", false, None).unwrap();
    assert_eq!(http_as("GET", &node_url, vec![], Some(&friend)).await.0, 404);

    // the node deleted the upload it consumed
    mailbox_emptied(&connect_url, &key, root.path()).await;
    drop(host);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_connect_or_with_the_bridge_off_there_is_no_bridge_key() {
    let root = tempfile::tempdir().unwrap();
    let host = start(root.path(), None, Arc::new(FakeDaemon::default()));
    assert_eq!(host.bridge_key(), None);
    assert_eq!(host.pair("phone", true, PAIRING_VALID_DEFAULT).unwrap().0.bridge_key, None);
    assert!(!root.path().join("node/bridge.key").exists());
    drop(host);

    let mut s = NodeSettings::default();
    s.notify.connect_url = Some("https://connect.example".into());
    assert_eq!(s.bridge_url(), Some("https://connect.example"));
    s.bridge = Some(false);
    assert_eq!(s.bridge_url(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uploads_that_prove_no_paired_client_are_dropped() {
    let (connect_dir, root, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (_connect, connect_url) = local_connect(connect_dir.path()).await;
    let daemon = Arc::new(FakeDaemon::default());
    let host = start(root.path(), Some(connect_url.clone()), daemon.clone());
    let key = host.bridge_key().unwrap();
    let (phone, tablet) = (DeviceId::new(), DeviceId::new());
    let token = host.tokens().add("phone", true, Some(phone)).unwrap();
    let _tablet_token = host.tokens().add("tablet", true, Some(tablet)).unwrap();
    let ran = || daemon.samples.lock().unwrap().len();

    // the paired phone's own upload runs
    let ok = put_upload(&connect_url, &key, &token, &phone.to_string(), files.path()).await;
    mailbox_emptied(&connect_url, &key, root.path()).await;
    assert_eq!(host.node().job(&ok).unwrap().class, nurvoice_proto::api::JobClass::Own);
    assert_eq!(ran(), 1);

    let dropped = [
        ("a wrong proof", put_upload(&connect_url, &key, "not-the-token", &phone.to_string(), files.path()).await),
        (
            "another paired client's device id with this client's token",
            put_upload(&connect_url, &key, &token, &tablet.to_string(), files.path()).await,
        ),
    ];
    mailbox_emptied(&connect_url, &key, root.path()).await;
    for (what, job) in dropped {
        assert!(host.node().job(&job).is_err(), "{what} ran");
    }

    // removed: its token proves nothing any more
    assert!(host.tokens().remove("phone").unwrap());
    let gone = put_upload(&connect_url, &key, &token, &phone.to_string(), files.path()).await;
    mailbox_emptied(&connect_url, &key, root.path()).await;
    assert!(host.node().job(&gone).is_err(), "an upload of a removed client ran");
    assert_eq!(ran(), 1, "only the paired upload reached the worker");
    drop(host);
}
