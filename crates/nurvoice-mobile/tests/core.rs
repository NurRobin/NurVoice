//! The mobile core against a real node on loopback: pairing, route choice,
//! background transfers as URLSession would run them, foreground upload,
//! sync with blobs, conflicts, search, retention. Nothing leaves 127.0.0.1.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http_body_util::Full;
use hyper::Request;
use nurvoice_mobile::bridge::{self, KeyPair};
use nurvoice_mobile::secrets::{IROH_KEY, MemorySecrets, SecretError, SecretStore};
use nurvoice_mobile::*;
use nurvoice_net::client::{TcpRoute, read_body};
use nurvoice_node::{
    BoxFuture, CancelToken, ClientInfo, MemoryBlobs, Node, NodeConfig, ReplicaSync, StaticTokens,
    TranscribeJob, Transcriber,
};
use nurvoice_proto::api::{ApiError, Roles, Segment, TranscriptionVerbose};
use nurvoice_proto::pairing::{PairingTicket, fingerprint_hex};
use nurvoice_proto::sync::{DeviceId, Field, Uid};
use nurvoice_sync::{MemoryStore, Replica};
use tokio::net::TcpListener;

const TOKEN: &str = "phone-token";

/// Hears the audio bytes as text, in two segments.
struct Fake;

impl Transcriber for Fake {
    fn transcribe<'a>(
        &'a self,
        job: &'a TranscribeJob,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Box::pin(async move {
            let text = String::from_utf8_lossy(&job.audio.bytes).to_string();
            job.progress.set(1.0);
            let seg = |id, start: f64, t: &str| Segment {
                id,
                seek: 0,
                start,
                end: start + 1.0,
                text: format!(" {t}"),
                tokens: vec![],
                temperature: 0.0,
                avg_logprob: 0.0,
                compression_ratio: 1.0,
                no_speech_prob: 0.0,
                speaker: Some(id),
            };
            Ok(TranscriptionVerbose {
                task: "transcribe".into(),
                language: "de".into(),
                duration: 2.0,
                text: text.clone(),
                segments: vec![seg(0, 0.0, &text), seg(1, 1.0, "ende")],
                words: None,
                model: Some("fake-large".into()),
                job_id: None,
                recording: None,
            })
        })
    }
}

struct Server {
    port: u16,
    replica: Arc<Mutex<Replica<MemoryStore>>>,
    task: tokio::task::JoinHandle<()>,
}

async fn server(phone: DeviceId) -> Server {
    server_with(phone, Arc::new(Fake)).await
}

/// Takes a while before it hears anything, so a job is still open when
/// its upload is answered.
struct Slow;

impl Transcriber for Slow {
    fn transcribe<'a>(
        &'a self,
        job: &'a TranscribeJob,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Box::pin(async move {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => {}
                _ = cancel.cancelled() => {
                    return Err(ApiError::new(nurvoice_proto::api::ErrorCode::Cancelled, "cancelled"));
                }
            }
            Fake.transcribe(job, cancel).await
        })
    }
}

async fn server_with(phone: DeviceId, transcriber: Arc<dyn Transcriber>) -> Server {
    let node_id = DeviceId::from_bytes([7; 16]);
    let replica = Replica::open_with_device(MemoryStore::new(), node_id).unwrap();
    let sync = Arc::new(ReplicaSync::new(replica));
    let tokens = StaticTokens::new().with(
        TOKEN,
        ClientInfo {
            device: Some(phone),
            ..ClientInfo::own("phone")
        },
    );
    let node = Node::builder(NodeConfig::new(
        node_id,
        "desk",
        Roles::COLLECTION | Roles::COMPUTE,
    ))
    .tokens(Arc::new(tokens))
    .transcriber(transcriber)
    .sync(sync.clone())
    .blobs(Arc::new(MemoryBlobs::new()))
    .build();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let _ = nurvoice_net::server::serve_tcp(l, node.net_handler()).await;
    });
    Server {
        port,
        replica: sync.replica().clone(),
        task,
    }
}

fn ticket(port: u16, bridge_key: Option<[u8; 32]>) -> String {
    PairingTicket {
        device: DeviceId::from_bytes([7; 16]),
        name: "desk".into(),
        roles: Roles::COLLECTION | Roles::COMPUTE,
        addrs: vec![format!("http://127.0.0.1:{port}")],
        token: TOKEN.into(),
        pairing_code: None,
        tls_sha256: None,
        iroh: None,
        device_key: None,
        bridge_key,
        connect_url: None,
    }
    .to_uri()
}

/// The user said the node `ticket()` pairs is their own PC; these tests set
/// it behind the core's back, where `pair_now` was used.
fn node_said_own(dir: &std::path::Path) {
    let db = rusqlite::Connection::open(dir.join("nurvoice.db")).unwrap();
    db.execute("UPDATE m_nodes SET own = 1 WHERE device = ?1", [DeviceId::from_bytes([7; 16]).to_string()]).unwrap();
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
    open_with(dir, MemorySecrets::new())
}

/// `pair` as the user does it for their own PC: scan, then answer "my pc".
trait PairOwn {
    async fn pair_own(self, code: String, lan: Vec<LanService>) -> Result<PairedNode, MobileError>;
}

impl PairOwn for Arc<NurVoiceCore> {
    async fn pair_own(self, code: String, lan: Vec<LanService>) -> Result<PairedNode, MobileError> {
        let node = self.clone().pair(code, lan).await?;
        self.set_node_own(node.device.clone(), true)?;
        Ok(node)
    }
}

/// `pair` from a test without a runtime of its own.
fn pair_now(core: &Arc<NurVoiceCore>, code: String) -> Result<PairedNode, MobileError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(core.clone().pair(code, vec![]))
}

fn open_with(dir: &std::path::Path, secrets: Arc<MemorySecrets>) -> Arc<NurVoiceCore> {
    NurVoiceCore::open_with_secrets(config(dir), secrets).unwrap()
}

fn wifi() -> NetworkConditions {
    NetworkConditions {
        network: NetworkKind::Wifi,
        expensive: false,
        constrained: false,
        low_power: false,
    }
}

/// Runs a planned transfer the way URLSession would, over plain HTTP.
async fn run(t: &TransferRequest) -> TransferResponse {
    let url = t.url.strip_prefix("http://").unwrap();
    let (authority, path) = url.split_at(url.find('/').unwrap());
    let route = TcpRoute::parse(&format!("http://{authority}"), None).unwrap();
    let mut b = Request::builder().method(t.method.as_str()).uri(path);
    for h in &t.headers {
        b = b.header(h.name.as_str(), h.value.as_str());
    }
    let body = match &t.body_file {
        Some(f) => std::fs::read(f).unwrap(),
        None => Vec::new(),
    };
    let resp = route
        .send(b.body(Full::new(Bytes::from(body))).unwrap())
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let headers = resp
        .headers()
        .iter()
        .map(|(k, v)| HttpHeader {
            name: k.to_string(),
            value: v.to_str().unwrap().to_string(),
        })
        .collect();
    let body = read_body(resp, 1 << 24).await.unwrap().to_vec();
    TransferResponse {
        status,
        headers,
        body: Some(body),
        body_file: None,
    }
}

fn audio_file(dir: &std::path::Path, name: &str, text: &str) -> String {
    let p = dir.join(name);
    std::fs::write(&p, text).unwrap();
    p.to_string_lossy().into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn background_transfers_bring_the_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let phone = DeviceId::parse(&core.device_id()).unwrap();
    let srv = server(phone).await;

    // not paired yet: the queue says so
    let rec = core
        .create_recording(RecordingKind::Memo, 1_000, 2_000, Some("ios".into()))
        .unwrap();
    core.add_audio(
        rec.clone(),
        audio_file(inbox.path(), "a.m4a", "Einkaufsliste Milch Brot"),
        "audio/mp4".into(),
        TrackRole::Mic,
        0,
    )
    .unwrap();
    core.add_preview_transcript(
        rec.clone(),
        "einkaufs liste milch brot".into(),
        vec![TimedSegment {
            start_ms: 0,
            end_ms: 900,
            text: "einkaufs liste".into(),
            speaker: None,
        }],
        Some("de".into()),
    )
    .unwrap();
    core.add_marker(rec.clone(), 500, Some("wichtig".into()))
        .unwrap();
    let items = core
        .enqueue_transcription(rec.clone(), false, None)
        .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(
        core.evaluate_queue(wifi()).unwrap()[0].blocked,
        Some(BlockReason::NotPaired)
    );

    let paired = core
        .clone()
        .pair_own(ticket(srv.port, None), vec![])
        .await
        .unwrap();
    assert!(paired.roles.contains(&Role::Collection));
    assert!(core.paired_nodes().unwrap()[0].active, "the answer 'my pc' makes it the active node");
    let route = core.clone().connect(vec![]).await.unwrap();
    assert_eq!(route.path, PathKind::Url);
    assert_eq!(route.node_name, "desk");
    assert!(route.base_url.is_some());

    // the rules hold the upload back without network
    let mut offline = wifi();
    offline.network = NetworkKind::None;
    assert!(core.next_transfers(offline, vec![], 4).unwrap().is_empty());
    assert_eq!(
        core.queue(false).unwrap()[0].blocked,
        Some(BlockReason::NoNetwork)
    );

    let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
    assert_eq!(plan.len(), 1);
    let up = &plan[0];
    assert_eq!(up.purpose, TransferPurpose::Transcription);
    assert_eq!(up.transfer_id, format!("up:{}", items[0].id));
    // running already: not planned twice
    assert!(
        core.next_transfers(wifi(), vec![up.transfer_id.clone()], 4)
            .unwrap()
            .is_empty()
    );

    let out = core
        .transfer_finished(up.transfer_id.clone(), run(up).await)
        .unwrap();
    assert!(!std::path::Path::new(up.body_file.as_ref().unwrap()).exists());
    let mut out = out;
    // the job may be done already or still waiting: follow the long poll
    let mut rounds = 0;
    while out.notice.is_none() {
        let poll = out.follow_up.first().expect("a result poll").clone();
        assert_eq!(poll.purpose, TransferPurpose::JobResult);
        out = core
            .transfer_finished(poll.transfer_id.clone(), run(&poll).await)
            .unwrap();
        rounds += 1;
        assert!(rounds < 5);
    }
    let history = core.recording_timeline(Some(rec.clone())).unwrap();
    assert!(history.contains("\"network\":\"wifi\""));
    for key in ["upload", "uploaded", "arrived", "done", "delivered"] {
        assert!(history.contains(&format!("\"reason\":\"{key}\"")), "{history}");
    }
    assert!(!history.contains("desk"));
    let notice = out.notice.unwrap();
    assert_eq!(notice.kind, NoticeKind::TranscriptReady);
    assert_eq!(notice.recording, rec);
    assert_eq!(out.item.unwrap().stage, QueueStage::Transcribed);

    let d = core.recording(rec.clone()).unwrap().unwrap();
    let shown = d.transcript.unwrap();
    assert_eq!(
        shown.model, "fake-large",
        "the node's version replaces the preview"
    );
    assert!(!shown.preview);
    assert_eq!(d.transcripts.len(), 2);
    assert!(d.transcripts[1].preview);
    assert_eq!(shown.segments[1].start_ms, 1000);
    assert_eq!(d.markers[0].at_ms, 500);
    assert_eq!(d.summary.transcript_model.as_deref(), Some("fake-large"));
    // Das PC-Ergebnis hat die Sperre vor der Vorschau erreicht.
    assert!(
        core.add_preview_transcript(rec.clone(), "zu spät".into(), vec![], None)
            .unwrap()
            .is_none()
    );
    let after_late_preview = core.recording(rec.clone()).unwrap().unwrap();
    assert_eq!(after_late_preview.transcripts.len(), 2);
    let shown = after_late_preview.transcript.unwrap();
    assert_eq!(shown.model, "fake-large");
    // every transcript shows where it was made: the PC's name, none for the preview
    assert_eq!(shown.place.as_deref(), Some("desk"));
    assert!(after_late_preview.transcripts.iter().filter(|t| t.preview).all(|t| t.place.is_none()));
    // the transcript's uid comes from the job, as on the node
    let job = Uid::parse(&items[0].job).unwrap();
    assert_eq!(
        shown.id,
        nurvoice_sync::job_uid(job, "transcript").to_string()
    );

    // the end reported once more (two polls crossed): nothing doubles
    let poll = TransferRequest {
        transfer_id: format!("res:{}", items[0].id),
        purpose: TransferPurpose::JobResult,
        item_id: Some(items[0].id),
        method: "GET".into(),
        url: format!(
            "http://127.0.0.1:{}{}",
            srv.port,
            nurvoice_proto::endpoints::job_result_path(
                &nurvoice_proto::api::JobId::parse(&items[0].job).unwrap(),
                0
            )
        ),
        headers: vec![HttpHeader {
            name: "Authorization".into(),
            value: format!("Bearer {TOKEN}"),
        }],
        body_file: None,
        pinned_sha256: None,
        not_before_ms: None,
    };
    let resp = run(&poll).await;
    assert_eq!(resp.status, 200);
    let again = core
        .transfer_finished(poll.transfer_id.clone(), resp)
        .unwrap();
    assert!(again.notice.is_none(), "no second notice");
    assert!(!again.sync_suggested);
    let d = core.recording(rec.clone()).unwrap().unwrap();
    assert_eq!(d.transcripts.len(), 2, "still one node transcript");

    // offline search over the shown transcript, prefix and diacritics
    let hits = core.search("einkauf mil".into(), 10, false).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].recording.id, rec);
    assert_eq!(hits[0].field, "transcript");
    assert!(hits[0].snippet.contains('['));
    srv.task.abort();
}

/// The screenshot case: items the node took while nobody polled (route
/// over iroh, app suspended) stayed "next in line" for good. A job that
/// finished meanwhile is closed by the next refresh, and a result that
/// came by sync closes its item without any poll.
#[tokio::test(flavor = "multi_thread")]
async fn finished_jobs_close_their_items_without_the_long_poll() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let phone = DeviceId::parse(&core.device_id()).unwrap();
    let srv = server(phone).await;
    core.clone()
        .pair_own(ticket(srv.port, None), vec![])
        .await
        .unwrap();
    core.clone().connect(vec![]).await.unwrap();

    let take = |name: &str, text: &str| {
        let rec = core
            .create_recording(RecordingKind::Memo, 1_000, 1_000, Some("ios".into()))
            .unwrap();
        core.add_audio(
            rec.clone(),
            audio_file(inbox.path(), name, text),
            "audio/mp4".into(),
            TrackRole::Mic,
            0,
        )
        .unwrap();
        let item = core
            .enqueue_transcription(rec.clone(), false, None)
            .unwrap()[0]
            .clone();
        (rec, item)
    };

    // uploaded, the answer taken, then no long poll (the app went away)
    let (rec, item) = take("a.m4a", "polled later");
    let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
    let up = plan.iter().find(|p| p.item_id == Some(item.id)).unwrap();
    let out = core
        .transfer_finished(up.transfer_id.clone(), run(up).await)
        .unwrap();
    let stage = out.item.unwrap().stage;
    assert!(
        matches!(
            stage,
            QueueStage::Waiting | QueueStage::Transcribing | QueueStage::Transcribed
        ),
        "{stage:?}"
    );
    let mut closed = stage == QueueStage::Transcribed;
    for _ in 0..50 {
        if closed {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let outs = core.clone().refresh_jobs().await.unwrap();
        closed = outs
            .iter()
            .filter_map(|o| o.item.as_ref())
            .any(|i| i.id == item.id && i.stage == QueueStage::Transcribed);
    }
    assert!(closed, "the finished job closed its item");
    let d = core.recording(rec).unwrap().unwrap();
    assert_eq!(d.summary.transcript_model.as_deref(), Some("fake-large"));

    // never polled at all: the node filed the result into its archive
    // (under the id made from the job) and sync brought it
    let (rec2, item2) = take("b.m4a", "came by sync");
    core.clone().sync_now().await.unwrap();
    {
        let mut r = srv.replica.lock().unwrap();
        let job = Uid::parse(&item2.job).unwrap();
        r.record(
            Uid::parse(&rec2).unwrap(),
            nurvoice_proto::sync::OpBody::TranscriptAdded {
                transcript: nurvoice_sync::job_uid(job, "transcript"),
                model: "fake-large".into(),
                language: Some("de".into()),
                text: "came by sync".into(),
                segments: vec![],
                tracks: vec![],
                elapsed_ms: None,
            },
            nurvoice_sync::now_ms(),
        )
        .unwrap();
    }
    assert!(core.queue(false).unwrap().iter().any(|i| i.id == item2.id));
    core.clone().sync_now().await.unwrap();
    let all = core.queue(true).unwrap();
    let it = all.iter().find(|i| i.id == item2.id).unwrap();
    assert_eq!(it.stage, QueueStage::Transcribed, "{it:?}");
    assert_eq!((it.blocked, it.position), (None, None));
    assert!(!core.queue(false).unwrap().iter().any(|i| i.id == item2.id));
    // Sync won, then two crossed polls deliver the same history on a PC
    // whose clock is ten minutes ahead. Neither may replace the synced text.
    let pc = nurvoice_sync::now_ms() + 600_000;
    let report = serde_json::json!({
        "id": item2.job, "state": "done", "class": "own", "created_ms": pc,
        "result": {"language":"de", "duration":1.0, "text":"other text"},
        "timeline": [
            {"reason":"waiting_gpu", "at_ms":pc, "gpu_pct":72},
            {"reason":"loading", "at_ms":pc+50},
            {"reason":"transcribing", "at_ms":pc+70},
            {"reason":"done", "at_ms":pc+110}
        ]
    }).to_string();
    for _ in 0..2 {
        let late = core.transfer_finished(format!("res:{}", item2.id), answer(200, &report)).unwrap();
        assert!(late.notice.is_none() && late.follow_up.is_empty());
    }
    let t: nurvoice_proto::timeline::Timeline = serde_json::from_str(&core.recording_timeline(Some(rec2.clone())).unwrap()).unwrap();
    let remote: Vec<_> = t.events().iter().filter(|s| s.pc_clock_reliable == Some(false)).collect();
    assert_eq!(remote.len(), 4);
    assert_eq!(remote[0].gpu_pct, Some(72));
    assert_eq!(remote[3].at_ms - remote[2].at_ms, 40);
    let delivered: Vec<_> = t.events().iter().filter(|s| s.reason == nurvoice_proto::timeline::Reason::Delivered).collect();
    assert_eq!(delivered.len(), 1);
    assert!(remote[3].at_ms <= delivered[0].at_ms);
    let d = core.recording(rec2).unwrap().unwrap();
    assert_eq!(d.transcripts.len(), 1);
    assert_eq!(d.transcript.unwrap().text, "came by sync");
    srv.task.abort();
}

#[test]
fn a_direct_retry_with_a_cancelled_409_gets_a_fresh_job_id() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let item = one_take(&core, inbox.path(), "memo");
    core.cancel(item.id).unwrap();
    let retry = core.retry(item.id).unwrap();
    assert_eq!(retry.job, item.job);
    let response = answer(409, r#"{"error":{"code":"cancelled","message":"the job was cancelled"}}"#);
    let after = core.transfer_finished(format!("up:{}", item.id), response).unwrap().item.unwrap();
    assert_ne!(after.job, item.job);
    assert_eq!(after.stage, QueueStage::Recorded);
    assert_eq!(after.sent, 0);
    assert!(!after.node_confirmed);
    assert!(after.retry_at_ms.is_some());
    assert_eq!(core.queue(false).unwrap()[0].job, after.job);
}

#[test]
fn a_taken_job_id_gets_a_new_one_instead_of_endless_retries() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let rec = core
        .create_recording(RecordingKind::Memo, 1_000, 2_000, Some("ios".into()))
        .unwrap();
    core.add_audio(
        rec.clone(),
        audio_file(inbox.path(), "a.m4a", "x"),
        "audio/mp4".into(),
        TrackRole::Mic,
        0,
    )
    .unwrap();
    let item = core
        .enqueue_transcription(rec, false, None)
        .unwrap()
        .remove(0);
    let conflict = TransferResponse {
        status: 409,
        headers: vec![],
        body: Some(
            br#"{"error":{"code":"conflict","message":"job_id is already used for other content"}}"#
                .to_vec(),
        ),
        body_file: None,
    };
    let out = core
        .transfer_finished(format!("up:{}", item.id), conflict)
        .unwrap();
    let after = out.item.unwrap();
    assert_ne!(after.job, item.job, "a fresh job id");
    assert_eq!(after.stage, QueueStage::Recorded);
    assert_eq!(after.attempts, 1);
    let listed = core.queue(true).unwrap();
    assert_eq!(listed[0].job, after.job, "kept in the queue table");
}

#[tokio::test(flavor = "multi_thread")]
async fn foreground_upload_sync_blobs_conflicts_and_retention() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let phone = DeviceId::parse(&core.device_id()).unwrap();
    let srv = server(phone).await;
    core.clone()
        .pair_own(ticket(srv.port, None), vec![])
        .await
        .unwrap();

    let rec = core
        .create_recording(RecordingKind::Note, 5_000, 3_000, None)
        .unwrap();
    // two pieces: the second after an interrupting call
    core.add_audio(
        rec.clone(),
        audio_file(inbox.path(), "p1.m4a", "erster Teil"),
        "audio/mp4".into(),
        TrackRole::Mic,
        0,
    )
    .unwrap();
    core.add_audio(
        rec.clone(),
        audio_file(inbox.path(), "p2.m4a", "zweiter Teil"),
        "audio/mp4".into(),
        TrackRole::Mic,
        60_000,
    )
    .unwrap();
    let items = core
        .enqueue_transcription(rec.clone(), true, Some("de".into()))
        .unwrap();
    assert_eq!(items.len(), 2);
    assert!(
        core.enqueue_transcription(rec.clone(), true, None)
            .unwrap()
            .is_empty()
    );

    for it in &items {
        let up = core.clone().upload_now(it.id).await.unwrap();
        assert!(up.stage >= QueueStage::Waiting, "{up:?}");
        let mut tries = 0;
        loop {
            let out = core.clone().poll_result(it.id, 5).await.unwrap();
            if out.item.as_ref().unwrap().stage == QueueStage::Transcribed {
                break;
            }
            tries += 1;
            assert!(tries < 5);
        }
    }
    let d = core.recording(rec.clone()).unwrap().unwrap();
    let t = d.transcript.unwrap();
    assert_eq!(d.transcripts.len(), 1, "both pieces make one version");
    assert!(t.text.contains("erster Teil") && t.text.contains("zweiter Teil"));
    assert_eq!(t.segments.len(), 4);
    assert_eq!(t.segments[2].start_ms, 60_000);

    core.set_title(rec.clone(), Some("Besprechung".into()))
        .unwrap();
    core.add_tag(rec.clone(), "arbeit".into()).unwrap();
    core.set_notes(rec.clone(), Some("vom Handy".into()))
        .unwrap();

    // first sync: ops go up, the node wants the audio, the core sends it
    let rep = core.clone().sync_now().await.unwrap();
    assert!(rep.sent_ops > 0, "{rep:?}");
    assert_eq!(rep.blobs_uploaded, 2, "{rep:?}");
    {
        let r = srv.replica.lock().unwrap();
        let s = r.recording(Uid::parse(&rec).unwrap()).unwrap().unwrap();
        assert_eq!(s.title(), Some("Besprechung"));
        assert!(s.has_tag("arbeit"));
        assert_eq!(s.transcripts.len(), 1);
    }

    // concurrent note edits on the PC and the phone
    {
        let mut r = srv.replica.lock().unwrap();
        r.set_field(
            Uid::parse(&rec).unwrap(),
            Field::UserNotes,
            Some("vom PC".into()),
            nurvoice_sync::now_ms(),
        )
        .unwrap();
    }
    core.set_notes(rec.clone(), Some("unterwegs ergänzt".into()))
        .unwrap();
    let rep = core.clone().sync_now().await.unwrap();
    assert_eq!(rep.conflicts, 1, "{rep:?}");
    assert_eq!(
        (
            rep.rejected,
            rep.conflicting,
            rep.clock_skewed,
            rep.unconfirmed_stubs
        ),
        (0, 0, 0, 0)
    );
    let c = core.conflicts().unwrap();
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].versions.len(), 1);
    core.resolve_notes(rec.clone(), Some("beides".into()))
        .unwrap();
    assert!(core.conflicts().unwrap().is_empty());
    core.clone().sync_now().await.unwrap();
    assert_eq!(
        srv.replica
            .lock()
            .unwrap()
            .recording(Uid::parse(&rec).unwrap())
            .unwrap()
            .unwrap()
            .notes(),
        Some("beides")
    );

    // a node whose clock runs two days ahead: its op waits, the report
    // counts it in every round it comes
    {
        let mut r = srv.replica.lock().unwrap();
        let other = r
            .create_recording(
                RecordingKind::Memo,
                1,
                1,
                None,
                nurvoice_sync::now_ms() + 2 * nurvoice_proto::sync::MAX_CLOCK_SKEW_MS,
            )
            .unwrap()
            .0;
        assert_ne!(other.to_string(), rec);
    }
    let rep = core.clone().sync_now().await.unwrap();
    assert!(rep.clock_skewed >= 1, "{rep:?}");

    // retention: the audio is on the node and transcribed, so it may go
    let before = core.storage_overview().unwrap();
    assert_eq!(before.audio_files, 2);
    assert_eq!(before.freeable_files, 2);
    assert_eq!(before.only_here_bytes, 0);
    core.set_keep_audio(rec.clone(), true).unwrap();
    assert_eq!(core.storage_overview().unwrap().freeable_files, 0);
    core.set_keep_audio(rec.clone(), false).unwrap();
    let freed = core
        .free_space(RetentionPolicy {
            keep_days: 0,
            target_bytes: 0,
        })
        .unwrap();
    assert_eq!(freed.files, 2);
    let d = core.recording(rec.clone()).unwrap().unwrap();
    assert!(d.tracks.iter().all(|t| t.local_path.is_none()));
    assert!(!d.summary.audio_on_device);
    assert!(d.transcript.is_some(), "freeing audio is not deleting");

    // fetching the audio to play, over the route the core holds (iroh
    // when away from home); both pieces, with progress, into a cache
    let cache = inbox.path().join("cache");
    let heard = Arc::new(Heard::default());
    let mut fetched = Vec::new();
    for (t, text) in d.tracks.iter().zip(["erster Teil", "zweiter Teil"]) {
        let p = core
            .clone()
            .fetch_audio(
                t.hash.clone(),
                cache.to_string_lossy().into_owned(),
                Some(heard.clone()),
            )
            .await
            .unwrap();
        assert!(
            p.starts_with(&*cache.to_string_lossy()) && p.ends_with(".m4a"),
            "{p}"
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
        fetched.push(p);
    }
    {
        let seen = heard.0.lock().unwrap();
        assert_eq!(seen.first(), Some(&(0, 11)));
        assert!(
            seen.contains(&(11, 11)) && seen.contains(&(12, 12)),
            "{seen:?}"
        );
    }
    assert_eq!(
        std::fs::read_dir(&cache).unwrap().count(),
        2,
        "no partial files left"
    );
    assert!(
        !core
            .recording(rec.clone())
            .unwrap()
            .unwrap()
            .summary
            .audio_on_device,
        "a cached file is not the archive"
    );
    // the second time it is the cached file, without a download
    let before = heard.0.lock().unwrap().len();
    let again = core
        .clone()
        .fetch_audio(
            d.tracks[0].hash.clone(),
            cache.to_string_lossy().into_owned(),
            Some(heard.clone()),
        )
        .await
        .unwrap();
    assert_eq!(again, fetched[0]);
    assert_eq!(heard.0.lock().unwrap().len(), before);
    // a cached file of the wrong size is fetched anew
    std::fs::write(&fetched[1], "kaputt").unwrap();
    let again = core
        .clone()
        .fetch_audio(
            d.tracks[1].hash.clone(),
            cache.to_string_lossy().into_owned(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&again).unwrap(), "zweiter Teil");
    // an interrupted fetch left the first bytes: only the rest is asked for
    let resumed = inbox.path().join("resumed");
    std::fs::create_dir_all(&resumed).unwrap();
    let part = resumed.join(format!("{}.part", d.tracks[1].hash));
    std::fs::write(&part, "zweiter").unwrap();
    let heard = Arc::new(Heard::default());
    let p = core
        .clone()
        .fetch_audio(
            d.tracks[1].hash.clone(),
            resumed.to_string_lossy().into_owned(),
            Some(heard.clone()),
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "zweiter Teil");
    assert_eq!(heard.0.lock().unwrap().first(), Some(&(7, 12)));
    assert!(!part.exists());
    // bytes that are not the audio's beginning fail the check at the end,
    // and the next fetch starts over
    std::fs::remove_file(&p).unwrap();
    std::fs::write(&part, "kaputt").unwrap();
    let damaged = core
        .clone()
        .fetch_audio(
            d.tracks[1].hash.clone(),
            resumed.to_string_lossy().into_owned(),
            None,
        )
        .await;
    assert!(
        matches!(damaged, Err(MobileError::InvalidInput { .. })),
        "{damaged:?}"
    );
    assert!(!part.exists(), "a damaged part is not kept");
    let p = core
        .clone()
        .fetch_audio(
            d.tracks[1].hash.clone(),
            resumed.to_string_lossy().into_owned(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "zweiter Teil");
    // audio no track names is not fetched
    let other = "ab".repeat(32);
    assert!(matches!(
        core.clone()
            .fetch_audio(other, cache.to_string_lossy().into_owned(), None)
            .await,
        Err(MobileError::NotFound { .. })
    ));

    // fetching the audio back
    let hash = d.tracks[0].hash.clone();
    let dl = core.audio_download(hash.clone()).unwrap().unwrap();
    let resp = run(&dl).await;
    assert_eq!(resp.status, 200);
    core.transfer_finished(dl.transfer_id.clone(), resp)
        .unwrap();
    assert!(
        core.recording(rec.clone())
            .unwrap()
            .unwrap()
            .summary
            .audio_on_device
    );
    // audio in the archive answers its archive file
    let archived = core
        .clone()
        .fetch_audio(hash.clone(), cache.to_string_lossy().into_owned(), None)
        .await
        .unwrap();
    assert!(
        !archived.starts_with(&*cache.to_string_lossy()),
        "{archived}"
    );
    assert_eq!(std::fs::read_to_string(&archived).unwrap(), "erster Teil");

    // the phone as a radio microphone: a live request outside the queue
    let live = core.live_dictation().unwrap().unwrap();
    assert_eq!(live.purpose, TransferPurpose::Live);
    assert_eq!(live.method, "POST");
    assert!(live.url.ends_with("/v1/audio/transcriptions"));
    let queued_before = core.queue(true).unwrap().len();
    let boundary = "nvlive";
    let mut body = Vec::new();
    for (name, value) in [
        ("response_format", "json"),
        ("source", "phone-mic"),
        ("priority", "urgent"),
    ] {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"live.wav\"\r\n\
             Content-Type: audio/wav\r\n\r\nlive diktat\r\n--{boundary}--\r\n"
        )
        .as_bytes(),
    );
    let body_file = inbox.path().join("live.body");
    std::fs::write(&body_file, body).unwrap();
    let mut req = live.clone();
    req.headers.push(HttpHeader {
        name: "Content-Type".into(),
        value: format!("multipart/form-data; boundary={boundary}"),
    });
    req.body_file = Some(body_file.to_string_lossy().into_owned());
    let resp = run(&req).await;
    assert_eq!(
        resp.status,
        200,
        "{:?}",
        String::from_utf8_lossy(resp.body.as_deref().unwrap_or_default())
    );
    let text: serde_json::Value = serde_json::from_slice(resp.body.as_deref().unwrap()).unwrap();
    assert!(
        text["text"].as_str().unwrap().contains("live diktat"),
        "{text}"
    );
    assert_eq!(
        core.queue(true).unwrap().len(),
        queued_before,
        "nothing queued"
    );

    // trash and inbox
    let all = ListFilter {
        inbox_only: false,
        project: None,
        tag: Some("arbeit".into()),
        kind: None,
        trash: false,
        limit: 0,
        offset: 0,
    };
    assert_eq!(core.recordings(all.clone()).unwrap().len(), 1);
    core.set_project(rec.clone(), Some("Kunde".into())).unwrap();
    assert!(
        core.recordings(ListFilter {
            inbox_only: true,
            tag: None,
            ..all.clone()
        })
        .unwrap()
        .is_empty()
    );
    assert_eq!(core.projects().unwrap(), vec!["Kunde".to_string()]);
    core.delete_recording(rec.clone()).unwrap();
    assert!(core.recordings(all.clone()).unwrap().is_empty());
    assert!(
        core.search("besprechung".into(), 5, false)
            .unwrap()
            .is_empty()
    );
    assert_eq!(core.search("besprechung".into(), 5, true).unwrap().len(), 1);
    assert_eq!(
        core.recordings(ListFilter {
            trash: true,
            ..all.clone()
        })
        .unwrap()
        .len(),
        1
    );
    core.restore_recording(rec.clone()).unwrap();
    assert_eq!(core.recordings(all).unwrap().len(), 1);
    srv.task.abort();

    // the node goes away mid-way: an error, and nothing left in the cache
    let gone = inbox.path().join("gone");
    let lost = core
        .clone()
        .fetch_audio(
            d.tracks[1].hash.clone(),
            gone.to_string_lossy().into_owned(),
            None,
        )
        .await;
    assert!(
        matches!(
            lost,
            Err(MobileError::Network { .. } | MobileError::Unreachable { .. })
        ),
        "{lost:?}"
    );
    assert_eq!(std::fs::read_dir(&gone).unwrap().count(), 0);
}

/// Progress reports of `fetch_audio`.
#[derive(Default)]
struct Heard(Mutex<Vec<(u64, u64)>>);

impl FetchProgress for Heard {
    fn progress(&self, received: u64, total: u64) {
        self.0.lock().unwrap().push((received, total));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn unreachable_node_and_bridge_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let node_key = KeyPair::generate();
    let core = NurVoiceCore::open_with_secrets(
        CoreConfig {
            connect_url: Some("https://connect.example".into()),
            bridge_enabled: true,
            ..config(dir.path())
        },
        MemorySecrets::new(),
    )
    .unwrap();
    // a port nobody listens on
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    drop(l);
    core.clone()
        .pair_own(ticket(port, Some(node_key.public())), vec![])
        .await
        .unwrap();
    node_said_own(dir.path());
    match core.clone().connect(vec![]).await {
        Err(MobileError::Unreachable {
            reason, attempts, ..
        }) => {
            assert_eq!(reason, BlockReason::NodeOffline);
            assert_eq!(attempts.len(), 1);
        }
        other => panic!("{other:?}"),
    }

    let rec = core
        .create_recording(RecordingKind::Memo, 1, 1, None)
        .unwrap();
    core.add_audio(
        rec.clone(),
        audio_file(inbox.path(), "x.m4a", "geheim"),
        "audio/mp4".into(),
        TrackRole::Mic,
        0,
    )
    .unwrap();
    let it = &core.enqueue_transcription(rec, false, None).unwrap()[0];
    let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
    assert_eq!(plan.len(), 1);
    let t = &plan[0];
    assert_eq!(t.purpose, TransferPurpose::BridgeUpload);
    assert_eq!(t.method, "PUT");
    let mailbox = nurvoice_proto::connect::bridge_mailbox(&node_key.public());
    assert_eq!(
        t.url,
        format!(
            "https://connect.example/connect/v1/bridge/{mailbox}/{}.upload",
            it.job
        )
    );
    assert!(t.pinned_sha256.is_none());
    // the bridge only ever sees ciphertext; the node's side of the bridge
    // opens it under the object name the app put it at
    let sealed = std::fs::read(t.body_file.as_ref().unwrap()).unwrap();
    assert!(!sealed.windows(6).any(|w| w == b"geheim"));
    let name = t.url.rsplit('/').next().unwrap();
    let upload = nurvoice_node::bridge::open_upload(&node_key, name, &sealed).unwrap();
    assert_eq!(upload.job.to_string(), it.job);
    assert_eq!(upload.audio, b"geheim");
    // it proves the app's pairing token, not another one
    let paired = StaticTokens::new().with(TOKEN, ClientInfo::own("phone"));
    assert_eq!(
        nurvoice_node::bridge::client_of(&paired, &upload)
            .unwrap()
            .id,
        "phone"
    );
    let stranger = StaticTokens::new().with("other-token", ClientInfo::own("phone"));
    assert!(nurvoice_node::bridge::client_of(&stranger, &upload).is_err());
    let header = upload.header.clone();
    // ... and nowhere else: not under another job's name, not with another key
    let moved = format!("{}.upload", nurvoice_proto::api::JobId::new());
    assert!(nurvoice_node::bridge::open_upload(&node_key, &moved, &sealed).is_err());
    assert!(
        nurvoice_node::bridge::open_upload(&node_key, &format!("{}.result", it.job), &sealed)
            .is_err()
    );
    assert!(nurvoice_node::bridge::open_upload(&KeyPair::generate(), name, &sealed).is_err());
    assert_eq!(header.reply_key, core.bridge_reply_key());
    assert_eq!(header.request.job_id.unwrap().to_string(), it.job);
    assert_eq!(header.request.phone_recording.unwrap().to_string(), it.recording);

    let out = core
        .transfer_finished(
            t.transfer_id.clone(),
            TransferResponse {
                status: 201,
                headers: vec![],
                body: None,
                body_file: None,
            },
        )
        .unwrap();
    let mailbox_item = out.item.unwrap();
    assert_eq!(mailbox_item.stage, QueueStage::Waiting);
    assert!(!mailbox_item.node_confirmed);
    assert_eq!(mailbox_item.failure_origin, None);
    let wait = &out.follow_up[0];
    assert_eq!(wait.purpose, TransferPurpose::BridgeResult);

    // the node seals the finished job to the app's reply key, with its own
    // bridge key, bound to the job
    let reply_key = nurvoice_proto::pairing::parse_hex32(&header.reply_key).unwrap();
    let job_json = |id: &str| {
        serde_json::json!({
            "id": id, "state": "done", "class": "own", "created_ms": 1,
            "started_ms": 2, "finished_ms": 3,
            "result": {"language": "de", "duration": 1.0, "text": "geheim", "model": "m"}
        })
        .to_string()
    };
    let deliver = |body: Vec<u8>| {
        core.transfer_finished(
            wait.transfer_id.clone(),
            TransferResponse {
                status: 200,
                headers: vec![],
                body: Some(body),
                body_file: None,
            },
        )
    };
    let stage = || core.queue(true).unwrap()[0].stage;
    let other = nurvoice_proto::api::JobId::new().to_string();

    // refused, and the item keeps waiting: a sealed result whose job is
    // another one, another job's result object, a seal by someone who only
    // knows the public reply key, and one by a different node key
    for body in [
        bridge::seal_result(&node_key, &reply_key, &it.job, job_json(&other).as_bytes()).unwrap(),
        bridge::seal_result(&node_key, &reply_key, &other, job_json(&it.job).as_bytes()).unwrap(),
        bridge::seal(
            &reply_key,
            None,
            &bridge::Binding::object(&it.job, nurvoice_proto::connect::BridgeObjectKind::Result),
            0,
            job_json(&it.job).as_bytes(),
        )
        .unwrap(),
        bridge::seal_result(
            &KeyPair::generate(),
            &reply_key,
            &it.job,
            job_json(&it.job).as_bytes(),
        )
        .unwrap(),
    ] {
        // not the node's result: the app keeps waiting and asks again
        let out = deliver(body).unwrap();
        assert_eq!(stage(), QueueStage::Waiting);
        assert_eq!(out.follow_up.len(), 1, "{out:?}");
    }

    let failed_json = serde_json::json!({
        "id": it.job, "state": "failed", "class": "own", "created_ms": 1,
        "started_ms": 2, "finished_ms": 3
    })
    .to_string();
    let failed =
        bridge::seal_result(&node_key, &reply_key, &it.job, failed_json.as_bytes()).unwrap();
    let failed_item = deliver(failed).unwrap().item.unwrap();
    assert!(failed_item.node_confirmed);
    assert_eq!(failed_item.failure_origin, Some(FailureOrigin::NodeJob));
    let retried = core.retry(it.id).unwrap();
    assert!(!retried.node_confirmed);
    assert_eq!(retried.failure_origin, None);
    // A retry over the bridge is a new job. The failed job's
    // result object stays in the app's mailbox (written once), so the same
    // id would bring that failure back again.
    assert_ne!(retried.job, it.job);
    let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
    let t2 = &plan[0];
    assert_eq!(t2.purpose, TransferPurpose::BridgeUpload);
    assert!(t2.url.ends_with(&format!("{}.upload", retried.job)), "{}", t2.url);
    let name2 = format!("{}.upload", retried.job);
    let upload2 =
        nurvoice_node::bridge::open_upload(&node_key, &name2, &std::fs::read(t2.body_file.as_ref().unwrap()).unwrap())
            .unwrap();
    assert_eq!(upload2.job.to_string(), retried.job);
    assert_eq!(upload2.audio, b"geheim");
    let out = core
        .transfer_finished(t2.transfer_id.clone(), answer(201, ""))
        .unwrap();
    let uploaded = out.item.unwrap();
    assert!(!uploaded.node_confirmed);
    let wait = &out.follow_up[0];

    // the node's side seals the finished job; it goes where the app waits
    let job: nurvoice_proto::api::Job = serde_json::from_str(&job_json(&retried.job)).unwrap();
    let wrong: nurvoice_proto::api::Job = serde_json::from_str(&job_json(&other)).unwrap();
    assert!(nurvoice_node::bridge::seal_result(&node_key, &upload2, &wrong).is_err());
    let res = nurvoice_node::bridge::seal_result(&node_key, &upload2, &job).unwrap();
    assert!(
        wait.url
            .contains(&format!("/connect/v1/bridge/{}/{}?", res.mailbox, res.name)),
        "{} vs {res:?}",
        wait.url
    );
    let good = res.envelope;
    let out = deliver(good.clone()).unwrap();
    assert_eq!(out.notice.unwrap().kind, NoticeKind::TranscriptReady);
    assert_eq!(stage(), QueueStage::Transcribed);
    // the same result again is refused and changes nothing
    assert!(matches!(deliver(good), Err(MobileError::Crypto { .. })));
    assert_eq!(stage(), QueueStage::Transcribed);
    let _ = fingerprint_hex;
}

/// The phone's take of a conversation moves to the PC's recording as a
/// second track; purging the take must not delete the shared audio file.
#[test]
fn audio_moved_to_another_recording_survives_purge() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let take = core
        .create_recording(RecordingKind::Meeting, 10_000, 5_000, None)
        .unwrap();
    let added = core
        .add_audio(
            take.clone(),
            audio_file(inbox.path(), "take.m4a", "vom handy"),
            "audio/mp4".into(),
            TrackRole::Mic,
            0,
        )
        .unwrap();
    let pc = core
        .create_recording(RecordingKind::Meeting, 9_000, 60_000, None)
        .unwrap();
    let moved = core
        .add_audio(
            pc.clone(),
            added.path.clone(),
            "audio/mp4".into(),
            TrackRole::Phone,
            1_000,
        )
        .unwrap();
    assert_eq!(moved.hash, added.hash);
    core.purge_recording(take.clone()).unwrap();
    assert!(std::path::Path::new(&moved.path).exists());
    let d = core.recording(pc).unwrap().unwrap();
    assert_eq!(d.tracks.len(), 1);
    assert_eq!(d.tracks[0].role, TrackRole::Phone);
    assert_eq!(d.tracks[0].offset_ms, 1_000);
    assert_eq!(d.tracks[0].local_path.as_deref(), Some(moved.path.as_str()));
}

#[test]
fn audio_two_recordings_share_goes_with_the_last_of_them() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let first = core
        .create_recording(RecordingKind::Meeting, 10_000, 5_000, None)
        .unwrap();
    let added = core
        .add_audio(
            first.clone(),
            audio_file(inbox.path(), "take.m4a", "beide"),
            "audio/mp4".into(),
            TrackRole::Mic,
            0,
        )
        .unwrap();
    let second = core
        .create_recording(RecordingKind::Meeting, 9_000, 60_000, None)
        .unwrap();
    core.add_audio(
        second.clone(),
        added.path.clone(),
        "audio/mp4".into(),
        TrackRole::Phone,
        0,
    )
    .unwrap();
    // the recording that owns the file row goes first: the other keeps it
    core.purge_recording(second).unwrap();
    assert!(std::path::Path::new(&added.path).exists());
    let d = core.recording(first.clone()).unwrap().unwrap();
    assert_eq!(d.tracks[0].local_path.as_deref(), Some(added.path.as_str()));
    core.purge_recording(first).unwrap();
    assert!(!std::path::Path::new(&added.path).exists());
}

#[test]
fn reopening_keeps_device_pairing_and_index() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = MemorySecrets::new();
    let (device, rec) = {
        let core = open_with(dir.path(), secrets.clone());
        pair_now(&core, ticket(1, None)).unwrap();
        let rec = core
            .create_recording(RecordingKind::Meeting, 9, 9, None)
            .unwrap();
        core.set_title(rec.clone(), Some("Jour fixe".into()))
            .unwrap();
        (core.device_id(), rec)
    };
    let core = open_with(dir.path(), secrets.clone());
    assert_eq!(core.device_id(), device);
    assert_eq!(core.paired_nodes().unwrap().len(), 1);
    assert_eq!(
        core.search("jour".into(), 5, false).unwrap()[0]
            .recording
            .id,
        rec
    );
    assert!(preview_pairing("NV1AAAA".into()).is_err());
    core.unpair(core.paired_nodes().unwrap()[0].device.clone())
        .unwrap();
    assert!(core.paired_nodes().unwrap().is_empty());
}

fn desk() -> DeviceId {
    DeviceId::from_bytes([7; 16])
}

fn token_key() -> String {
    format!("node-token/{}", desk())
}

/// The ticket text in `m_nodes`, read past the core.
fn stored_ticket(dir: &std::path::Path) -> PairingTicket {
    let db = rusqlite::Connection::open(dir.join("nurvoice.db")).unwrap();
    let t: String = db
        .query_row("SELECT ticket FROM m_nodes", [], |r| r.get(0))
        .unwrap();
    t.parse().unwrap()
}

fn not_paired(core: &NurVoiceCore) -> bool {
    let rec = core
        .create_recording(RecordingKind::Memo, 1, 1, None)
        .unwrap();
    let inbox = tempfile::tempdir().unwrap();
    core.add_audio(
        rec.clone(),
        audio_file(inbox.path(), "a.m4a", "hallo"),
        "audio/mp4".into(),
        TrackRole::Mic,
        0,
    )
    .unwrap();
    core.enqueue_transcription(rec, false, None).unwrap();
    core.evaluate_queue(wifi())
        .unwrap()
        .iter()
        .all(|i| i.blocked == Some(BlockReason::NotPaired))
}

#[test]
fn the_token_lives_in_the_secret_store_and_goes_with_unpair() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = MemorySecrets::new();
    let core = open_with(dir.path(), secrets.clone());
    pair_now(&core, ticket(1, None)).unwrap();
    assert_eq!(
        secrets.get(token_key()).unwrap().as_deref(),
        Some(TOKEN.as_bytes())
    );
    assert_eq!(
        stored_ticket(dir.path()).token,
        "",
        "no token in the database"
    );
    assert_eq!(core.paired_nodes().unwrap()[0].device, desk().to_string());
    assert!(not_paired(&core), "not active until the user says it is their PC");
    core.set_node_own(desk().to_string(), true).unwrap();
    assert!(!not_paired(&core));
    core.unpair(desk().to_string()).unwrap();
    assert_eq!(secrets.get(token_key()).unwrap(), None);
}

#[test]
fn a_pairing_code_that_cannot_be_redeemed_stores_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = MemorySecrets::new();
    let core = open_with(dir.path(), secrets.clone());
    let mut t: PairingTicket = ticket(1, None).parse().unwrap();
    t.token = String::new();
    t.pairing_code = Some("one-time".into());
    assert!(matches!(
        pair_now(&core, t.to_uri()),
        Err(MobileError::Unreachable { .. })
    ));
    assert!(core.paired_nodes().unwrap().is_empty());
    assert_eq!(secrets.get(token_key()).unwrap(), None);
    assert!(
        preview_pairing(t.to_uri()).is_ok(),
        "the preview shows the node before anything is redeemed"
    );
}

#[test]
fn a_ticket_whose_token_is_gone_counts_as_not_paired() {
    let dir = tempfile::tempdir().unwrap();
    pair_now(
        &open_with(dir.path(), MemorySecrets::new()),
        ticket(1, None),
    )
    .unwrap();
    // e.g. the database came to another phone, the keychain did not
    let core = open_with(dir.path(), MemorySecrets::new());
    assert_eq!(core.paired_nodes().unwrap().len(), 1);
    assert!(not_paired(&core));
}

#[test]
fn opening_moves_the_token_and_the_iroh_key_of_earlier_versions_into_the_store() {
    let dir = tempfile::tempdir().unwrap();
    {
        let core = open_with(dir.path(), MemorySecrets::new());
        pair_now(&core, ticket(1, None)).unwrap();
    }
    // what an earlier version left: the ticket with its token, a key file
    let db = rusqlite::Connection::open(dir.path().join("nurvoice.db")).unwrap();
    db.execute("UPDATE m_nodes SET ticket = ?1", [ticket(1, None)])
        .unwrap();
    drop(db);
    let key_file = dir.path().join("iroh.key");
    std::fs::write(&key_file, [5u8; 32]).unwrap();

    let secrets = MemorySecrets::new();
    let core = open_with(dir.path(), secrets.clone());
    assert_eq!(
        secrets.get(token_key()).unwrap().as_deref(),
        Some(TOKEN.as_bytes())
    );
    assert_eq!(secrets.get(IROH_KEY.into()).unwrap(), Some(vec![5u8; 32]));
    assert!(!key_file.exists(), "the key file is gone");
    assert_eq!(stored_ticket(dir.path()).token, "");
    core.set_node_own(desk().to_string(), true).unwrap();
    assert!(!not_paired(&core));
    assert_eq!(secrets.keys(), [IROH_KEY.to_string(), token_key()]);
    // the bridge reply key comes into the store when it is first needed
    assert_eq!(core.bridge_reply_key().len(), 64);
    assert!(
        secrets
            .keys()
            .contains(&nurvoice_mobile::secrets::REPLY_KEY.to_string())
    );
}

/// A keychain before the first unlock.
struct Locked;

impl SecretStore for Locked {
    fn get(&self, _: String) -> Result<Option<Vec<u8>>, SecretError> {
        Err(SecretError::Unavailable {
            message: "locked".into(),
        })
    }
    fn set(&self, _: String, _: Vec<u8>) -> Result<(), SecretError> {
        self.get(String::new()).map(drop)
    }
    fn delete(&self, _: String) -> Result<(), SecretError> {
        self.get(String::new()).map(drop)
    }
}

#[test]
fn an_unreadable_store_is_its_own_error() {
    let dir = tempfile::tempdir().unwrap();
    let core = NurVoiceCore::open_with_secrets(config(dir.path()), Arc::new(Locked)).unwrap();
    assert!(matches!(
        pair_now(&core, ticket(1, None)),
        Err(MobileError::Secrets { .. })
    ));
    assert!(core.paired_nodes().unwrap().is_empty());
    drop(core);
    pair_now(
        &open_with(dir.path(), MemorySecrets::new()),
        ticket(1, None),
    )
    .unwrap();
    let core = NurVoiceCore::open_with_secrets(config(dir.path()), Arc::new(Locked)).unwrap();
    assert!(matches!(
        core.unpair(desk().to_string()),
        Err(MobileError::Secrets { .. })
    ));
    // a ticket left from an earlier version cannot move: opening fails
    drop(core);
    let db = rusqlite::Connection::open(dir.path().join("nurvoice.db")).unwrap();
    db.execute("UPDATE m_nodes SET ticket = ?1", [ticket(1, None)])
        .unwrap();
    drop(db);
    assert!(matches!(
        NurVoiceCore::open_with_secrets(config(dir.path()), Arc::new(Locked)),
        Err(MobileError::Secrets { .. })
    ));
}

/// iOS gives the app a new container path on reinstall (and may on an
/// update). A database written with absolute audio paths under the old
/// container still finds its audio under the new one, keeps it relative
/// from then on, and its queued job uploads instead of failing with "the
/// audio is no longer on this device".
#[tokio::test(flavor = "multi_thread")]
async fn audio_is_found_after_the_data_directory_moved() {
    let base = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let old = base
        .path()
        .join("Container-A/Library/Application Support/NurVoice");
    let new = base
        .path()
        .join("Container-B/Library/Application Support/NurVoice");
    let secrets = MemorySecrets::new();
    let (device, rec, item) = {
        let core = open_with(&old, secrets.clone());
        let rec = core
            .import_audio(
                audio_file(inbox.path(), "shared.m4a", "Sprachnachricht"),
                "audio/mp4".into(),
                RecordingKind::Memo,
                1_000,
                2_000,
                None,
                Some("share".into()),
            )
            .unwrap();
        let item = core.queue(false).unwrap().remove(0);
        (core.device_id(), rec, item)
    };
    let stored = |root: &std::path::Path| -> String {
        rusqlite::Connection::open(root.join("nurvoice.db"))
            .unwrap()
            .query_row("SELECT path FROM m_audio", [], |r| r.get(0))
            .unwrap()
    };
    let rel = stored(&old);
    assert!(rel.starts_with("audio/"), "stored relative: {rel}");
    // what earlier versions wrote: the absolute path in the old container
    rusqlite::Connection::open(old.join("nurvoice.db"))
        .unwrap()
        .execute(
            "UPDATE m_audio SET path = ?1",
            [old.join(&rel).to_string_lossy()],
        )
        .unwrap();
    std::fs::create_dir_all(new.parent().unwrap()).unwrap();
    std::fs::rename(&old, &new).unwrap();

    let srv = server(DeviceId::parse(&device).unwrap()).await;
    let core = open_with(&new, secrets.clone());
    assert_eq!(stored(&new), rel, "made relative on open");
    let detail = core.recording(rec.clone()).unwrap().unwrap();
    let local = detail.tracks[0].local_path.clone().expect("audio is here");
    assert!(std::path::Path::new(&local).starts_with(&new), "{local}");

    core.clone()
        .pair_own(ticket(srv.port, None), vec![])
        .await
        .unwrap();
    core.clone().connect(vec![]).await.unwrap();
    let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
    assert_eq!(plan.len(), 1, "the upload is planned");
    assert_eq!(plan[0].transfer_id, format!("up:{}", item.id));
    let out = core
        .transfer_finished(plan[0].transfer_id.clone(), run(&plan[0]).await)
        .unwrap();
    let it = out.item.unwrap();
    assert!(
        matches!(
            it.stage,
            QueueStage::Waiting | QueueStage::Transcribing | QueueStage::Transcribed
        ),
        "{:?} {:?}",
        it.stage,
        it.detail
    );
    srv.task.abort();
}

/// The session still has the upload from before the recording was kept here
/// when the app sends it in the foreground: that answer counts, the old one
/// does not.
#[tokio::test(flavor = "multi_thread")]
async fn a_foreground_upload_counts_beside_one_that_was_taken_back() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let srv = server(DeviceId::parse(&core.device_id()).unwrap()).await;
    core.clone().pair_own(ticket(srv.port, None), vec![]).await.unwrap();
    core.clone().connect(vec![]).await.unwrap();
    let file = audio_file(inbox.path(), "a.m4a", "bleibt hier");
    let rec = core
        .import_audio(file, "audio/mp4".into(), RecordingKind::Memo, 1_000, 2_000, None, None)
        .unwrap();
    let old = core.next_transfers(wifi(), vec![], 4).unwrap().remove(0);
    let answer = run(&old).await;
    core.set_recording_share(rec, Some(false)).unwrap();
    core.clone().connect(vec![]).await.unwrap();

    let sent = core.clone().upload_now(old.item_id.unwrap()).await.unwrap();
    assert!(sent.stage >= QueueStage::Waiting, "{sent:?}");
    let flight = vec![old.transfer_id.clone()];
    assert_eq!(core.revoked_transfers(flight.clone()).unwrap(), flight);
    assert!(core.transfer_finished(old.transfer_id, answer).unwrap().item.is_none());
    let now = core.queue(false).unwrap().remove(0);
    assert_eq!((now.job, now.stage), (sent.job, sent.stage));
    srv.task.abort();
}

/// Six imports at once: each pump plans at most `limit` transfers, and two
/// pumps may run at once, each listing the session's tasks before the
/// other started its own. Every item gets planned, none twice, without a
/// relaunch.
#[tokio::test(flavor = "multi_thread")]
async fn six_imports_at_once_all_get_planned() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let srv = server(DeviceId::parse(&core.device_id()).unwrap()).await;
    core.clone()
        .pair_own(ticket(srv.port, None), vec![])
        .await
        .unwrap();
    core.clone().connect(vec![]).await.unwrap();
    for i in 0..6u64 {
        core.import_audio(
            audio_file(inbox.path(), &format!("{i}.m4a"), &format!("Nachricht {i}")),
            "audio/mp4".into(),
            RecordingKind::Memo,
            1_000 + i,
            2_000,
            None,
            Some("share".into()),
        )
        .unwrap();
    }
    let items: BTreeSet<String> = core
        .queue(false)
        .unwrap()
        .iter()
        .map(|i| format!("up:{}", i.id))
        .collect();
    assert_eq!(items.len(), 6);
    let ids = |p: &[TransferRequest]| -> Vec<String> {
        p.iter().map(|t| t.transfer_id.clone()).collect()
    };

    // two pumps at once: neither sees the other's tasks yet
    let first = core.next_transfers(wifi(), vec![], 4).unwrap();
    let second = core.next_transfers(wifi(), vec![], 4).unwrap();
    assert_eq!(first.len(), 4);
    assert_eq!(ids(&second).len(), 2, "the rest, not the first four again");
    let planned: BTreeSet<String> = ids(&first).into_iter().chain(ids(&second)).collect();
    assert_eq!(planned, items);
    // the body files of the first plan were not written over
    for t in first.iter().chain(&second) {
        assert!(std::path::Path::new(t.body_file.as_ref().unwrap()).exists());
    }

    // the session lists only some of them yet: still nothing new
    assert!(
        core.next_transfers(wifi(), ids(&first[..2]), 4)
            .unwrap()
            .is_empty()
    );

    // one upload ends; the pump after it starts nothing twice (its result
    // poll came as follow-up)
    let out = core
        .transfer_finished(first[0].transfer_id.clone(), run(&first[0]).await)
        .unwrap();
    let running: Vec<String> = ids(&first[1..]).into_iter().chain(ids(&second)).collect();
    let again = core.next_transfers(wifi(), running.clone(), 4).unwrap();
    assert!(
        again.iter().all(|t| !t.transfer_id.starts_with("up:")
            && !out.follow_up.iter().any(|f| f.transfer_id == t.transfer_id)),
        "{:?}",
        ids(&again)
    );

    // an upload the app never got to start is planned again once a
    // retry clears it
    let item: i64 = second[0].transfer_id[3..].parse().unwrap();
    core.retry(item).unwrap();
    let retried = core.next_transfers(wifi(), vec![], 4).unwrap();
    assert!(ids(&retried).contains(&second[0].transfer_id));
    srv.task.abort();
}

/// The clipboard key: the text goes to the active node with the phone's
/// token. A plain node in front answers `/v1/clipboard` the way nurvoiced
/// does; a headless node without it answers 404, which comes back as an
/// error.
#[tokio::test(flavor = "multi_thread")]
async fn send_to_clipboard_posts_the_text_to_the_active_node() {
    use http_body_util::BodyExt;
    use nurvoice_net::server::Handler;
    let dir = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let phone = DeviceId::parse(&core.device_id()).unwrap();
    let srv = server(phone).await;
    let node = Node::builder(NodeConfig::new(
        DeviceId::from_bytes([7; 16]),
        "desk",
        Roles::COLLECTION | Roles::COMPUTE,
    ))
    .tokens(Arc::new(StaticTokens::new().with(
        TOKEN,
        ClientInfo {
            device: Some(phone),
            ..ClientInfo::own("phone")
        },
    )))
    .build()
    .net_handler();
    // (authorization header, text) of each call
    type Calls = Arc<Mutex<Vec<(Option<String>, String)>>>;
    let got: Calls = Arc::default();
    let seen = got.clone();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let handler = move |req: Request<hyper::body::Incoming>| {
            let node = node.clone();
            let seen = seen.clone();
            async move {
                if req.uri().path() != nurvoice_proto::endpoints::CLIPBOARD {
                    return node.call(req).await;
                }
                let auth = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let body = req.into_body().collect().await.unwrap().to_bytes();
                let r: nurvoice_proto::api::ClipboardRequest =
                    serde_json::from_slice(&body).unwrap();
                seen.lock().unwrap().push((auth, r.text));
                let mut resp = hyper::Response::new(nurvoice_net::full(Vec::new()));
                *resp.status_mut() = hyper::StatusCode::NO_CONTENT;
                resp
            }
        };
        let _ = nurvoice_net::server::serve_tcp(l, handler).await;
    });

    core.clone().pair_own(ticket(port, None), vec![]).await.unwrap();
    assert!(matches!(
        core.clone().send_to_clipboard("  \n".into()).await,
        Err(MobileError::InvalidInput { .. })
    ));
    core.clone()
        .send_to_clipboard("Milch und Brot".into())
        .await
        .unwrap();
    assert_eq!(
        got.lock().unwrap().as_slice(),
        &[(
            Some(format!("Bearer {TOKEN}")),
            "Milch und Brot".to_string()
        )]
    );
    task.abort();

    // a headless node has no clipboard
    let other = tempfile::tempdir().unwrap();
    let core = open(other.path());
    core.clone()
        .pair_own(ticket(srv.port, None), vec![])
        .await
        .unwrap();
    match core.clone().send_to_clipboard("x".into()).await {
        Err(MobileError::Http { status: 404, .. }) => {}
        other => panic!("{other:?}"),
    }
    srv.task.abort();
}

/// One queued take, for the tests below.
fn one_take(core: &Arc<NurVoiceCore>, inbox: &std::path::Path, text: &str) -> QueueItem {
    let rec = core
        .create_recording(RecordingKind::Memo, 1_000, 1_000, Some("ios".into()))
        .unwrap();
    core.add_audio(
        rec.clone(),
        audio_file(inbox, &format!("{text}.m4a"), text),
        "audio/mp4".into(),
        TrackRole::Mic,
        0,
    )
    .unwrap();
    core.enqueue_transcription(rec, false, None)
        .unwrap()
        .remove(0)
}

fn answer(status: u16, body: &str) -> TransferResponse {
    TransferResponse {
        status,
        headers: vec![],
        body: Some(body.as_bytes().to_vec()),
        body_file: None,
    }
}

#[test]
fn recording_timeline_reopens_retries_and_purges_without_content() {
    use nurvoice_proto::timeline::{Reason::*, Timeline};
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let item = one_take(&core, inbox.path(), "private");
    let key = item.recording;
    core.set_title(key.clone(), Some("private".into())).unwrap();
    core.preview_station(key.clone(), PreviewStep::Started);
    core.preview_station(key.clone(), PreviewStep::Saved);
    core.cancel(item.id).unwrap();
    drop(core);
    let core = open(dir.path());
    core.retry(item.id).unwrap();
    let json = core.recording_timeline(None).unwrap();
    assert!(!json.contains("private") && !json.contains(&key));
    let t: Timeline = serde_json::from_str(&json).unwrap();
    assert_eq!(t.events().iter().map(|s| s.reason).collect::<Vec<_>>(),
        [Recording, Stopped, Saved, Queued, Preview, PreviewDone, Cancelled, Retry]);
    core.delete_recording(key.clone()).unwrap();
    assert_eq!(core.recording_timeline(None).unwrap(), "[]");
    core.purge_recording(key.clone()).unwrap();
    assert!(core.recording_timeline(Some(key)).is_err());
}

#[test]
fn job_confirmation_failure_origin_cancel_and_retry() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let make_job = |id: &str, state: &str| {
        serde_json::json!({
            "id": id, "state": state, "class": "own", "created_ms": 1,
            "started_ms": 2, "finished_ms": 3,
            "result": {"language": "de", "duration": 1.0, "text": "hello", "model": "m"}
        })
        .to_string()
    };
    let item = one_take(&core, inbox.path(), "direct-success");
    let done = core
        .transfer_finished(
            format!("up:{}", item.id),
            answer(200, &make_job(&item.job, "done")),
        )
        .unwrap()
        .item
        .unwrap();
    assert!(done.node_confirmed);
    assert_eq!(done.failure_origin, None);

    let item = one_take(&core, inbox.path(), "direct-failure");
    let failed = core
        .transfer_finished(
            format!("up:{}", item.id),
            answer(200, &make_job(&item.job, "failed")),
        )
        .unwrap()
        .item
        .unwrap();
    assert!(failed.node_confirmed);
    assert_eq!(failed.failure_origin, Some(FailureOrigin::NodeJob));
    let cancelled = core.cancel(item.id).unwrap();
    assert!(cancelled.node_confirmed);
    assert_eq!(cancelled.failure_origin, None);
    let retried = core.retry(item.id).unwrap();
    assert!(!retried.node_confirmed);
    assert_eq!(retried.failure_origin, None);

    let item = one_take(&core, inbox.path(), "fetch-failure");
    let confirmed = core
        .transfer_finished(
            format!("up:{}", item.id),
            answer(200, &make_job(&item.job, "running")),
        )
        .unwrap()
        .item
        .unwrap();
    assert!(confirmed.node_confirmed);
    let failed = core
        .transfer_finished(format!("res:{}", item.id), answer(400, "bad request"))
        .unwrap()
        .item
        .unwrap();
    assert!(failed.node_confirmed);
    assert_eq!(failed.failure_origin, Some(FailureOrigin::Transport));
    let saved = core
        .queue(true)
        .unwrap()
        .into_iter()
        .find(|it| it.id == item.id)
        .unwrap();
    assert_eq!(saved.failure_origin, Some(FailureOrigin::Transport));

    let item = one_take(&core, inbox.path(), "forgotten-job");
    let wrong = nurvoice_proto::api::JobId::new().to_string();
    assert!(core.transfer_finished(format!("up:{}", item.id), answer(200, &make_job(&wrong, "running"))).is_err());
    assert!(!core.queue(true).unwrap().into_iter().find(|it| it.id == item.id).unwrap().node_confirmed);
    core.transfer_finished(format!("up:{}", item.id), answer(200, &make_job(&item.job, "running"))).unwrap();
    let forgotten = core.transfer_finished(format!("res:{}", item.id), answer(404, "gone")).unwrap().item.unwrap();
    assert_eq!(forgotten.stage, QueueStage::Recorded);
    assert!(!forgotten.node_confirmed);
    assert_eq!(forgotten.failure_origin, None);
}

/// A node that no longer takes the token answered the upload with 401.
/// Every ended transfer makes the app ask for the next ones at once, so the
/// item must not be planned again before a route works: that was a loop of
/// uploads, each refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_token_stops_the_uploads_until_a_route_works_again() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let phone = DeviceId::parse(&core.device_id()).unwrap();
    let srv = server(phone).await;
    core.clone()
        .pair_own(ticket(srv.port, None), vec![])
        .await
        .unwrap();
    core.clone().connect(vec![]).await.unwrap();
    let item = one_take(&core, inbox.path(), "refused");
    let up = core.next_transfers(wifi(), vec![], 4).unwrap().remove(0);
    let out = core
        .transfer_finished(
            up.transfer_id.clone(),
            answer(
                401,
                r#"{"error":{"code":"invalid_token","message":"unknown token"}}"#,
            ),
        )
        .unwrap();
    assert_eq!(out.notice.unwrap().kind, NoticeKind::PairAgain);
    for _ in 0..3 {
        assert!(
            core.next_transfers(wifi(), vec![], 4).unwrap().is_empty(),
            "planned again after a 401"
        );
    }
    assert_eq!(
        core.queue(false).unwrap()[0].blocked,
        Some(BlockReason::TokenInvalid)
    );
    // the token works again (paired anew): the next route clears it
    core.clone().connect(vec![]).await.unwrap();
    let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
    assert_eq!(plan[0].item_id, Some(item.id));
    srv.task.abort();
}

/// A failed upload waits for its backoff. It used to wait for some event
/// that pumps the queue (there is no timer); now it goes to the session at
/// once with its start time, and the item still shows as waiting.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_upload_is_planned_for_its_retry_time() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let phone = DeviceId::parse(&core.device_id()).unwrap();
    let srv = server(phone).await;
    core.clone()
        .pair_own(ticket(srv.port, None), vec![])
        .await
        .unwrap();
    core.clone().connect(vec![]).await.unwrap();
    let item = one_take(&core, inbox.path(), "later");
    let up = core.next_transfers(wifi(), vec![], 4).unwrap().remove(0);
    core.upload_started(item.id, wifi());
    let failed = core
        .transfer_failed(up.transfer_id.clone(), "timed out".into(), false)
        .unwrap()
        .unwrap();
    let at = failed.retry_at_ms.unwrap();
    // the failure dropped the route; a new one is found (the app connects)
    core.clone().connect(vec![]).await.unwrap();
    let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
    let again = plan.iter().find(|p| p.item_id == Some(item.id)).unwrap();
    assert_eq!(again.not_before_ms, Some(at));
    let listed = core.queue(false).unwrap();
    assert_eq!(listed[0].stage, QueueStage::Recorded, "not sending yet");
    use nurvoice_proto::timeline::{Network, Reason, Timeline};
    let events = || -> Timeline { serde_json::from_str(&core.recording_timeline(Some(item.recording.clone())).unwrap()).unwrap() };
    assert_eq!(events().events().iter().filter(|s| s.reason == Reason::Upload).count(), 1);
    // running on the session now: not planned twice
    assert!(
        core.next_transfers(wifi(), vec![again.transfer_id.clone()], 4)
            .unwrap()
            .is_empty()
    );
    let mut cellular = wifi();
    cellular.network = NetworkKind::Cellular;
    cellular.expensive = true;
    core.upload_started(item.id, cellular);
    core.upload_started(item.id, wifi()); // duplicate progress, not a new task
    core.transfer_finished(again.transfer_id.clone(), run(again).await).unwrap();
    let history = events();
    let transfers: Vec<_> = history.events().iter().filter_map(|s| s.transfer).collect();
    assert_eq!(transfers.len(), 3);
    assert_eq!(transfers[0].network, Network::Wifi);
    assert_eq!(transfers[1].network, Network::Cellular);
    assert!(transfers[1].expensive);
    assert_eq!(transfers[1], transfers[2]);
    srv.task.abort();
}

/// The app went to the background (`suspend` forgets the route) while an
/// upload ran. Its answer must still lead to the long poll for the result,
/// at the address the upload went to; it used to end there, and the result
/// waited for a push, the next opening or a sync.
#[tokio::test(flavor = "multi_thread")]
async fn the_result_poll_follows_an_upload_answered_after_suspend() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let phone = DeviceId::parse(&core.device_id()).unwrap();
    let srv = server_with(phone, Arc::new(Slow)).await;
    core.clone()
        .pair_own(ticket(srv.port, None), vec![])
        .await
        .unwrap();
    core.clone().connect(vec![]).await.unwrap();
    let item = one_take(&core, inbox.path(), "backgrounded");
    let up = core.next_transfers(wifi(), vec![], 4).unwrap().remove(0);
    core.clone().suspend().await;
    assert!(core.route().is_none());
    let out = core
        .transfer_finished(up.transfer_id.clone(), run(&up).await)
        .unwrap();
    assert!(matches!(
        out.item.unwrap().stage,
        QueueStage::Waiting | QueueStage::Transcribing
    ));
    let poll = out.follow_up.first().expect("the long poll for the result");
    assert_eq!(poll.transfer_id, format!("res:{}", item.id));
    assert!(
        poll.url
            .starts_with(&format!("http://127.0.0.1:{}/", srv.port))
    );
    // and the poll that failed meanwhile is planned again, still without a route
    core.transfer_failed(poll.transfer_id.clone(), "offline".into(), false)
        .unwrap();
    let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
    let again = plan.iter().find(|p| p.item_id == Some(item.id)).unwrap();
    assert_eq!(again.transfer_id, poll.transfer_id);
    assert!(again.not_before_ms.is_some());
    srv.task.abort();
}

/// "Wi-Fi only" holds for the audio a sync sends as well: opening the app
/// on cellular used to upload it anyway, the background pieces did not.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_on_cellular_keeps_the_audio_when_wifi_only() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let phone = DeviceId::parse(&core.device_id()).unwrap();
    let srv = server(phone).await;
    core.clone()
        .pair_own(ticket(srv.port, None), vec![])
        .await
        .unwrap();
    let rec = core
        .create_recording(RecordingKind::Memo, 1_000, 1_000, None)
        .unwrap();
    core.add_audio(
        rec,
        audio_file(inbox.path(), "w.m4a", "nur im wlan"),
        "audio/mp4".into(),
        TrackRole::Mic,
        0,
    )
    .unwrap();
    let mut rules = core.upload_rules();
    rules.wifi_only = true;
    core.set_upload_rules(rules).unwrap();
    let mut cellular = wifi();
    cellular.network = NetworkKind::Cellular;
    core.evaluate_queue(cellular).unwrap();
    let rep = core.clone().sync_now().await.unwrap();
    assert!(rep.sent_ops > 0, "{rep:?}");
    assert_eq!(rep.blobs_uploaded, 0, "{rep:?}");
    // back on Wi-Fi the next sync sends it
    core.evaluate_queue(wifi()).unwrap();
    let rep = core.clone().sync_now().await.unwrap();
    assert_eq!(rep.blobs_uploaded, 1, "{rep:?}");
    srv.task.abort();
}

/// Cancelling an item whose job the node holds stops it there too (the
/// documented call for it did not exist; the PC went on transcribing).
#[tokio::test(flavor = "multi_thread")]
async fn cancelling_an_item_cancels_its_job_on_the_node() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let phone = DeviceId::parse(&core.device_id()).unwrap();
    let srv = server_with(phone, Arc::new(Slow)).await;
    core.clone()
        .pair_own(ticket(srv.port, None), vec![])
        .await
        .unwrap();
    core.clone().connect(vec![]).await.unwrap();
    let item = one_take(&core, inbox.path(), "abgebrochen");
    let up = core.next_transfers(wifi(), vec![], 4).unwrap().remove(0);
    core.transfer_finished(up.transfer_id.clone(), run(&up).await)
        .unwrap();
    assert_eq!(core.cancel(item.id).unwrap().stage, QueueStage::Cancelled);
    let job = nurvoice_proto::api::JobId::parse(&item.job).unwrap();
    let get = TransferRequest {
        transfer_id: "check".into(),
        purpose: TransferPurpose::JobResult,
        item_id: None,
        method: "GET".into(),
        url: format!(
            "http://127.0.0.1:{}{}",
            srv.port,
            nurvoice_proto::endpoints::job_path(&job)
        ),
        headers: vec![HttpHeader {
            name: "Authorization".into(),
            value: format!("Bearer {TOKEN}"),
        }],
        body_file: None,
        pinned_sha256: None,
        not_before_ms: None,
    };
    let mut state = String::new();
    for _ in 0..30 {
        let resp = run(&get).await;
        let v: serde_json::Value = serde_json::from_slice(resp.body.as_ref().unwrap()).unwrap();
        state = v["state"].as_str().unwrap_or_default().to_string();
        if state == "cancelled" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(state, "cancelled");
    srv.task.abort();
}

// --- the cloud as a target ------------------------------------------------

mod cloud {
    use super::*;
    use nurvoice_proto::grant::{
        self, AnchorKind, GRANT_VERSION, Grant, GrantClass, GrantRequest, SigningKey,
    };

    /// The phone's device key: its iroh key.
    const DEVICE: [u8; 32] = [5; 32];
    const CONNECT: &str = "https://connect.example";

    fn now_s() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    fn gate() -> SigningKey {
        SigningKey::from_bytes(&[9; 32])
    }

    fn token(device: [u8; 32], gate: &SigningKey, expires_in: i64) -> String {
        token_of(device, gate, expires_in, GrantClass::Beta, "media")
    }

    fn token_of(
        device: [u8; 32],
        gate: &SigningKey,
        expires_in: i64,
        class: GrantClass,
        processor: &str,
    ) -> String {
        Grant {
            v: GRANT_VERSION,
            anchor: AnchorKind::Apple,
            bucket: "ab".repeat(32),
            class,
            processor: processor.into(),
            device_key: fingerprint_hex(&SigningKey::from_bytes(&device).verifying_key().to_bytes()),
            issued_at: now_s() - 10,
            expires_at: now_s() + expires_in,
            receipt_hash: None,
        }
        .sign(gate)
        .to_token()
    }

    fn grant_answer(token: &str, expires_in: i64) -> Vec<u8> {
        serde_json::json!({"grant": token, "expires_at": now_s() + expires_in, "class": "beta"})
            .to_string()
            .into_bytes()
    }

    fn cloud_core(dir: &std::path::Path, secrets: Arc<MemorySecrets>, node: &KeyPair) -> Arc<NurVoiceCore> {
        secrets.set(IROH_KEY.into(), DEVICE.to_vec()).unwrap();
        let core = NurVoiceCore::open_with_secrets(
            CoreConfig {
                connect_url: Some(CONNECT.into()),
                ..config(dir)
            },
            secrets,
        )
        .unwrap();
        core.set_cloud_target(Some(CloudTarget {
            bridge_key: fingerprint_hex(&node.public()),
            gate_key: fingerprint_hex(&gate().verifying_key().to_bytes()),
        }))
        .unwrap();
        core
    }

    fn header<'a>(t: &'a TransferRequest, name: &str) -> Option<&'a str> {
        t.headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
    }

    #[test]
    fn a_grant_is_asked_for_checked_stored_and_found_again() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = MemorySecrets::new();
        let node = KeyPair::generate();
        let core = cloud_core(dir.path(), secrets.clone(), &node);
        let dev = SigningKey::from_bytes(&DEVICE).verifying_key().to_bytes();

        // off until the first tap, then on without a grant
        assert!(!core.cloud_enabled());
        assert_eq!(core.cloud_state().unwrap(), CloudState::Off);
        core.set_cloud_enabled(true, Some("media".into())).unwrap();
        assert_eq!(core.cloud_state().unwrap(), CloudState::NoGrant);
        assert_eq!(core.cloud_support_label(), None);

        // what App Attest signs, and the request that carries the proof
        let data = core
            .cloud_grant_client_data("AAAAAAAA-0000-4000-8000-000000000001".into(), "jws".into(), 100)
            .unwrap();
        assert_eq!(
            data,
            grant::client_data(&dev, "jws", 100, "AAAAAAAA-0000-4000-8000-000000000001")
        );
        let req = core
            .cloud_grant_request(
                "key".into(),
                AppAttestProof::Attestation { data: vec![1, 2, 3] },
                "jws".into(),
                "AAAAAAAA-0000-4000-8000-000000000001".into(),
                100,
                vec![],
            )
            .unwrap();
        assert_eq!((req.method.as_str(), req.url.as_str()), ("POST", "https://connect.example/connect/v1/grant"));
        let body: GrantRequest = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(body.device_key, fingerprint_hex(&dev));
        assert_eq!(body.attestation.as_deref(), Some("AQID"));
        assert_eq!(body.assertion, None);
        assert_eq!((body.key_id.as_str(), body.timestamp), ("key", 100));

        // a grant for another device key, or by another gate, is not stored
        let other_device = token([6; 32], &gate(), 30 * 86400);
        assert!(core.cloud_grant_answer(200, grant_answer(&other_device, 30 * 86400), None).is_err());
        let other_gate = token(DEVICE, &SigningKey::from_bytes(&[8; 32]), 30 * 86400);
        assert!(core.cloud_grant_answer(200, grant_answer(&other_gate, 30 * 86400), None).is_err());
        assert!(core.cloud_grant_answer(200, b"nonsense".to_vec(), None).is_err());
        assert_eq!(core.cloud_state().unwrap(), CloudState::NoGrant);
        assert!(!secrets.keys().contains(&"cloud-grant".to_string()));

        let good = token(DEVICE, &gate(), 30 * 86400);
        let state = core.cloud_grant_answer(200, grant_answer(&good, 30 * 86400), None).unwrap();
        assert!(matches!(&state, CloudState::Valid { class, .. } if class == "beta"), "{state:?}");
        assert!(secrets.keys().contains(&"cloud-grant".to_string()));
        assert_eq!(core.cloud_support_label().as_deref(), Some("apple:abababab"));

        // the next run finds it in the secret store; the switch still holds
        drop(core);
        let core = cloud_core(dir.path(), secrets.clone(), &node);
        assert!(core.cloud_enabled());
        assert!(matches!(core.cloud_state().unwrap(), CloudState::Valid { .. }));
        core.set_cloud_enabled(false, None).unwrap();
        assert_eq!(core.cloud_state().unwrap(), CloudState::Off);

        // four days left: renew
        core.set_cloud_enabled(true, Some("media".into())).unwrap();
        let soon = token(DEVICE, &gate(), 4 * 86400);
        let state = core.cloud_grant_answer(200, grant_answer(&soon, 4 * 86400), None).unwrap();
        assert!(matches!(state, CloudState::ExpiresSoon { .. }), "{state:?}");

        // an ended grant is no grant, but still names its bucket
        let ended = token(DEVICE, &gate(), -1);
        secrets.set("cloud-grant".into(), ended.into_bytes()).unwrap();
        assert_eq!(core.cloud_state().unwrap(), CloudState::NoGrant);
        assert_eq!(core.cloud_support_label().as_deref(), Some("apple:abababab"));
        core.cloud_forget_grant().unwrap();
        assert_eq!(core.cloud_support_label(), None);

        // no target, no Connect URL: not configured
        core.set_cloud_target(None).unwrap();
        assert_eq!(core.cloud_state().unwrap(), CloudState::NotConfigured);
    }

    #[test]
    fn refusals_are_states_with_a_code_and_a_new_grant_ends_them() {
        let dir = tempfile::tempdir().unwrap();
        let node = KeyPair::generate();
        let core = cloud_core(dir.path(), MemorySecrets::new(), &node);
        core.set_cloud_enabled(true, Some("media".into())).unwrap();

        // 401 with nothing stored: attest anew
        assert_eq!(core.cloud_grant_answer(401, vec![], None).unwrap(), CloudState::NoGrant);
        // 429: later, as the gate says
        let CloudState::Refused { reason, status, retry_at_ms } =
            core.cloud_grant_answer(429, vec![], Some(120)).unwrap()
        else {
            panic!("429 is a refusal")
        };
        assert_eq!((reason, status), (CloudRefusal::Later, 429));
        assert!(retry_at_ms.unwrap() > 100_000);
        // 403: blocked, with no end of its own
        let blocked = core.cloud_grant_answer(403, vec![], None).unwrap();
        assert!(matches!(blocked, CloudState::Refused { reason: CloudRefusal::Blocked, status: 403, .. }));
        // a grant clears it
        let good = token(DEVICE, &gate(), 30 * 86400);
        let state = core.cloud_grant_answer(200, grant_answer(&good, 30 * 86400), None).unwrap();
        assert!(matches!(state, CloudState::Valid { .. }), "{state:?}");
        // a valid grant the cloud no longer takes (401): attest anew
        let state = core.cloud_grant_answer(401, vec![], None).unwrap();
        assert!(matches!(state, CloudState::Refused { reason: CloudRefusal::Reattest, .. }), "{state:?}");
    }

    fn queued(core: &Arc<NurVoiceCore>, inbox: &std::path::Path) -> QueueItem {
        one_take(core, inbox, "geheim")
    }

    /// No node paired, the cloud on and a grant: the job goes to the cloud
    /// mailbox with a version 3 header and the signed headers Connect
    /// checks; its result comes back through the same mailbox.
    #[tokio::test(flavor = "multi_thread")]
    async fn without_a_node_the_job_goes_to_the_cloud_and_its_result_comes_back() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = tempfile::tempdir().unwrap();
        let node = KeyPair::generate();
        let core = cloud_core(dir.path(), MemorySecrets::new(), &node);
        let it = queued(&core, inbox.path());

        // switch off: nothing leaves, the job waits
        assert!(core.next_transfers(wifi(), vec![], 4).unwrap().is_empty());
        let waiting = &core.queue(false).unwrap()[0];
        assert_eq!(waiting.blocked, Some(BlockReason::NotPaired));
        assert_eq!(waiting.origin, None);
        // on, no grant: waits for one
        core.set_cloud_enabled(true, Some("media".into())).unwrap();
        assert!(core.next_transfers(wifi(), vec![], 4).unwrap().is_empty());
        assert_eq!(core.queue(false).unwrap()[0].blocked, Some(BlockReason::CloudNeedsGrant));
        // a grant: it runs by itself
        let good = token(DEVICE, &gate(), 30 * 86400);
        core.cloud_grant_answer(200, grant_answer(&good, 30 * 86400), None).unwrap();
        let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
        assert_eq!(plan.len(), 1);
        let t = &plan[0];
        assert_eq!(t.purpose, TransferPurpose::BridgeUpload);
        let mailbox = nurvoice_proto::connect::bridge_mailbox(&node.public());
        let object = format!("{}.upload", it.job);
        assert_eq!(t.url, format!("{CONNECT}/connect/v1/bridge/{mailbox}/{object}"));
        assert!(t.pinned_sha256.is_none());
        let item = &core.queue(false).unwrap()[0];
        assert_eq!((item.origin.as_deref(), item.via, item.blocked), (Some("cloud"), Some(Via::Bridge), None));

        // the headers Connect checks: the grant and the device key's
        // signature over this very put
        assert_eq!(header(t, "authorization"), Some(format!("Grant {good}").as_str()));
        let time: i64 = header(t, grant::HEADER_DEVICE_TIME).unwrap().parse().unwrap();
        assert!((time - now_s()).abs() < 60);
        let sig = grant::parse_sig_hex(header(t, grant::HEADER_DEVICE_SIG).unwrap()).unwrap();
        let dev = SigningKey::from_bytes(&DEVICE).verifying_key().to_bytes();
        assert!(grant::verify_message(&dev, &grant::put_message(&mailbox, &object, time, &good), &sig));
        assert!(!grant::verify_message(&dev, &grant::put_message(&mailbox, &object, time + 1, &good), &sig));

        // the node's side: a version 3 upload, proven by the grant and the
        // device key, with the audio only it can read
        let sealed = std::fs::read(t.body_file.as_ref().unwrap()).unwrap();
        assert!(!sealed.windows(6).any(|w| w == b"geheim"));
        let upload = nurvoice_node::bridge::open_upload(&node, &object, &sealed).unwrap();
        assert_eq!(upload.header.version, bridge::UPLOAD_VERSION_CLOUD);
        assert_eq!(upload.audio, b"geheim");
        assert_eq!(upload.header.reply_key, core.bridge_reply_key());
        let cloud = nurvoice_node::Cloud::new(nurvoice_node::CloudConfig::new(vec![gate().verifying_key()]));
        let proven = nurvoice_node::bridge::proven_upload(
            &StaticTokens::new(),
            Some(&cloud),
            &upload,
            now_s(),
        )
        .unwrap();
        assert!(proven.client.cloud.is_some());

        // delivered: the item waits for the result on the app's mailbox
        let out = core.transfer_finished(t.transfer_id.clone(), answer(201, "")).unwrap();
        assert_eq!(out.item.unwrap().stage, QueueStage::Waiting);
        let wait = &out.follow_up[0];
        assert_eq!(wait.purpose, TransferPurpose::BridgeResult);
        let job_json = serde_json::json!({
            "id": it.job, "state": "done", "class": "own", "created_ms": 1,
            "started_ms": 2, "finished_ms": 3,
            "result": {"language": "de", "duration": 1.0, "text": "geheim", "model": "m"}
        });
        let job: nurvoice_proto::api::Job = serde_json::from_value(job_json).unwrap();
        // sealed by the cloud node's key, not by one the phone does not know
        let res = nurvoice_node::bridge::seal_result(&node, &upload, &job).unwrap();
        let out = core
            .transfer_finished(
                wait.transfer_id.clone(),
                TransferResponse { status: 200, headers: vec![], body: Some(res.envelope), body_file: None },
            )
            .unwrap();
        assert_eq!(out.notice.unwrap().kind, NoticeKind::TranscriptReady);
        let done = &core.queue(true).unwrap()[0];
        assert_eq!((done.stage, done.origin.as_deref()), (QueueStage::Transcribed, Some("cloud")));
    }

    /// 429 is "wait", not a failure: no attempt is counted, the job is not
    /// handed out again before its time, and runs when the time is there.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_429_makes_the_job_wait_and_it_runs_later_by_itself() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = tempfile::tempdir().unwrap();
        let node = KeyPair::generate();
        let core = cloud_core(dir.path(), MemorySecrets::new(), &node);
        core.set_cloud_enabled(true, Some("media".into())).unwrap();
        let good = token(DEVICE, &gate(), 30 * 86400);
        core.cloud_grant_answer(200, grant_answer(&good, 30 * 86400), None).unwrap();
        let it = queued(&core, inbox.path());
        let t = core.next_transfers(wifi(), vec![], 4).unwrap().remove(0);

        let busy = TransferResponse {
            status: 429,
            headers: vec![HttpHeader { name: "Retry-After".into(), value: "3600".into() }],
            body: Some(br#"{"error":{"code":"rate_limited","message":"daily limit"}}"#.to_vec()),
            body_file: None,
        };
        let out = core.transfer_finished(t.transfer_id.clone(), busy).unwrap();
        assert!(out.notice.is_none());
        let waiting = out.item.unwrap();
        assert_eq!(waiting.stage, QueueStage::Recorded);
        assert_eq!(waiting.blocked, Some(BlockReason::CloudWaiting));
        assert_eq!((waiting.attempts, waiting.failure_origin), (0, None));
        assert_eq!(waiting.origin.as_deref(), Some("cloud"));
        assert!(waiting.retry_at_ms.unwrap() >= nurvoice_sync::now_ms() + 3_500_000);
        // the list says the same after evaluating, and nothing goes out
        assert_eq!(core.evaluate_queue(wifi()).unwrap()[0].blocked, Some(BlockReason::CloudWaiting));
        assert!(core.next_transfers(wifi(), vec![], 4).unwrap().is_empty());
        // "try now" runs it
        core.retry(it.id).unwrap();
        let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].purpose, TransferPurpose::BridgeUpload);

        // a blocked allowance is a state, not an error either
        let out = core.transfer_finished(plan[0].transfer_id.clone(), answer(403, "")).unwrap();
        assert_eq!(out.item.unwrap().blocked, Some(BlockReason::CloudRefused));
        assert!(matches!(
            core.cloud_state().unwrap(),
            CloudState::Refused { reason: CloudRefusal::Blocked, .. }
        ));
        assert!(core.next_transfers(wifi(), vec![], 4).unwrap().is_empty());
    }

    /// The fastest place takes the job, own node or cloud: a node
    /// nothing is known about counts slow, the cloud counts 50 times
    /// real time, so with the cloud on it takes the job; with it off the
    /// node keeps it.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_cloud_takes_a_job_only_when_it_is_on_and_faster() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = tempfile::tempdir().unwrap();
        let cloud_node = KeyPair::generate();
        let own = KeyPair::generate();
        let core = NurVoiceCore::open_with_secrets(
            CoreConfig {
                connect_url: Some(CONNECT.into()),
                bridge_enabled: true,
                ..config(dir.path())
            },
            {
                let s = MemorySecrets::new();
                s.set(IROH_KEY.into(), DEVICE.to_vec()).unwrap();
                s
            },
        )
        .unwrap();
        core.set_cloud_target(Some(CloudTarget {
            bridge_key: fingerprint_hex(&cloud_node.public()),
            gate_key: fingerprint_hex(&gate().verifying_key().to_bytes()),
        }))
        .unwrap();
        core.set_cloud_enabled(true, Some("media".into())).unwrap();
        let good = token(DEVICE, &gate(), 30 * 86400);
        core.cloud_grant_answer(200, grant_answer(&good, 30 * 86400), None).unwrap();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        core.clone().pair_own(ticket(port, Some(own.public())), vec![]).await.unwrap();
        node_said_own(dir.path());
        let _ = queued(&core, inbox.path());
        let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
        assert_eq!(plan.len(), 1);
        let cloud_box = nurvoice_proto::connect::bridge_mailbox(&cloud_node.public());
        assert!(plan[0].url.contains(&cloud_box), "{}", plan[0].url);
        assert!(header(&plan[0], "authorization").is_some());
        assert_eq!(core.queue(false).unwrap()[0].origin.as_deref(), Some("cloud"));

        // switched off, the cloud is never a candidate: the next job goes to the node
        core.set_cloud_enabled(false, None).unwrap();
        let inbox2 = tempfile::tempdir().unwrap();
        let second = queued(&core, inbox2.path());
        let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
        let mine = plan.iter().find(|p| p.item_id == Some(second.id)).unwrap();
        let own_box = nurvoice_proto::connect::bridge_mailbox(&own.public());
        assert!(mine.url.contains(&own_box), "{}", mine.url);
        assert!(header(mine, "authorization").is_none());
        let item = core.queue(false).unwrap().into_iter().find(|i| i.id == second.id).unwrap();
        assert_eq!(item.origin.as_deref(), Some("desk"));
    }

    fn waiting_job(
        id: &str,
        retry_after_s: u32,
        reason: &str,
        message: &str,
    ) -> nurvoice_proto::api::Job {
        serde_json::from_value(serde_json::json!({
            "id": id, "state": "queued", "class": "own",
            "created_ms": nurvoice_sync::now_ms(), "retry_after_s": retry_after_s,
            "error": {"message": message, "type": "rate_limit_error", "code": "rate_limited",
                      "param": reason, "retry_after_s": retry_after_s}
        }))
        .unwrap()
    }

    /// A job the node failed because it refuses the grant (its fixed `param`).
    fn failed_job(id: &str, code: &str) -> nurvoice_proto::api::Job {
        serde_json::from_value(serde_json::json!({
            "id": id, "state": "failed", "class": "own", "created_ms": 1, "finished_ms": 2,
            "error": {"message": "refused", "type": "x", "code": code,
                      "param": nurvoice_proto::grant::PARAM_GRANT_REFUSED}
        }))
        .unwrap()
    }

    /// A cloud core with a grant and one job that went out and is awaited:
    /// the item, what the node opened, and the plan of the result poll.
    fn sent(
        dir: &std::path::Path,
        inbox: &std::path::Path,
        node: &KeyPair,
    ) -> (Arc<NurVoiceCore>, QueueItem, nurvoice_node::bridge::BridgeUpload, TransferRequest) {
        let core = cloud_core(dir, MemorySecrets::new(), node);
        core.set_cloud_enabled(true, Some("media".into())).unwrap();
        let good = token(DEVICE, &gate(), 30 * 86400);
        core.cloud_grant_answer(200, grant_answer(&good, 30 * 86400), None).unwrap();
        let it = queued(&core, inbox);
        let t = core.next_transfers(wifi(), vec![], 4).unwrap().remove(0);
        let sealed = std::fs::read(t.body_file.as_ref().unwrap()).unwrap();
        let upload = nurvoice_node::bridge::open_upload(node, &format!("{}.upload", it.job), &sealed).unwrap();
        let mut out = core.transfer_finished(t.transfer_id, answer(201, "")).unwrap();
        (core, it, upload, out.follow_up.remove(0))
    }

    fn envelope(r: nurvoice_node::bridge::ResultObject) -> TransferResponse {
        TransferResponse { status: 200, headers: vec![], body: Some(r.envelope), body_file: None }
    }

    /// 413 (no allowance could hold it now) waits like 429: never a failure.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_413_or_429_from_the_cloud_mailbox_waits_and_never_fails() {
        for status in [413u16, 429] {
            let dir = tempfile::tempdir().unwrap();
            let inbox = tempfile::tempdir().unwrap();
            let core = cloud_core(dir.path(), MemorySecrets::new(), &KeyPair::generate());
            core.set_cloud_enabled(true, Some("media".into())).unwrap();
            let good = token(DEVICE, &gate(), 30 * 86400);
            core.cloud_grant_answer(200, grant_answer(&good, 30 * 86400), None).unwrap();
            let _ = queued(&core, inbox.path());
            let t = core.next_transfers(wifi(), vec![], 4).unwrap().remove(0);
            let r = TransferResponse {
                status,
                headers: vec![HttpHeader { name: "Retry-After".into(), value: "600".into() }],
                body: Some(br#"{"error":{"code":"rate_limited","message":"waiting already"}}"#.to_vec()),
                body_file: None,
            };
            let out = core.transfer_finished(t.transfer_id, r).unwrap();
            assert!(out.notice.is_none(), "{status}");
            let item = out.item.unwrap();
            assert_eq!(item.stage, QueueStage::Recorded, "{status}");
            assert_eq!(item.blocked, Some(BlockReason::CloudWaiting), "{status}");
            assert!(item.retry_at_ms.unwrap() >= nurvoice_sync::now_ms() + 500_000, "{status}");
        }
    }

    /// A 401 about the put's time is no fault of the grant, however often it
    /// comes; a 401 about anything else sends the job to a new grant.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_401_about_the_time_is_not_a_grant_failure() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = tempfile::tempdir().unwrap();
        let core = cloud_core(dir.path(), MemorySecrets::new(), &KeyPair::generate());
        core.set_cloud_enabled(true, Some("media".into())).unwrap();
        let good = token(DEVICE, &gate(), 30 * 86400);
        core.cloud_grant_answer(200, grant_answer(&good, 30 * 86400), None).unwrap();
        let it = queued(&core, inbox.path());
        let t = core.next_transfers(wifi(), vec![], 4).unwrap().remove(0);
        let stale = format!(r#"{{"error":{{"type":"x","code":"invalid_token","message":"{}"}}}}"#, grant::MSG_STALE_TIME);
        for _ in 0..5 {
            let out = core.transfer_finished(t.transfer_id.clone(), answer(401, &stale)).unwrap();
            assert_ne!(out.item.unwrap().blocked, Some(BlockReason::CloudNeedsGrant));
        }
        assert!(matches!(core.cloud_state().unwrap(), CloudState::Valid { .. }));
        let mut last = None;
        for _ in 0..3 {
            let other = r#"{"error":{"type":"x","code":"invalid_token","message":"the grant is not for this device"}}"#;
            last = core.transfer_finished(t.transfer_id.clone(), answer(401, other)).unwrap().item;
        }
        assert_eq!(last.unwrap().blocked, Some(BlockReason::CloudNeedsGrant));
        let _ = it;
    }

    /// The node answers a refused grant with a failed result: 401 asks for a
    /// new grant and the job goes out again, under a new id, once it is there.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_that_refuses_the_grant_with_401_gets_the_job_again_after_a_new_grant() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = tempfile::tempdir().unwrap();
        let node = KeyPair::generate();
        let (core, it, upload, poll) = sent(dir.path(), inbox.path(), &node);
        let job = failed_job(&it.job, "invalid_token");
        let res = nurvoice_node::bridge::seal_result(&node, &upload, &job).unwrap();
        let out = core.transfer_finished(poll.transfer_id, envelope(res)).unwrap();
        assert!(out.notice.is_none(), "not a failed job");
        let item = out.item.unwrap();
        assert_eq!((item.stage, item.blocked), (QueueStage::Recorded, Some(BlockReason::CloudNeedsGrant)));
        assert_ne!(item.job, it.job, "a new job id");
        assert!(matches!(
            core.cloud_state().unwrap(),
            CloudState::Refused { reason: CloudRefusal::Reattest, .. }
        ));
        assert!(core.next_transfers(wifi(), vec![], 4).unwrap().is_empty());
        // a new grant: it goes out again by itself
        let fresh = token(DEVICE, &gate(), 30 * 86400);
        core.cloud_grant_answer(200, grant_answer(&fresh, 30 * 86400), None).unwrap();
        let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].purpose, TransferPurpose::BridgeUpload);
        assert!(plan[0].url.ends_with(&format!("{}.upload", item.job)), "{}", plan[0].url);
    }

    /// 403 from the node: blocked, tried again after 24 h with a new id.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_that_blocks_the_allowance_with_403_is_tried_again_after_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = tempfile::tempdir().unwrap();
        let node = KeyPair::generate();
        let (core, it, upload, poll) = sent(dir.path(), inbox.path(), &node);
        let res = nurvoice_node::bridge::seal_result(&node, &upload, &failed_job(&it.job, "forbidden")).unwrap();
        let out = core.transfer_finished(poll.transfer_id, envelope(res)).unwrap();
        let item = out.item.unwrap();
        assert_eq!((item.stage, item.blocked), (QueueStage::Recorded, Some(BlockReason::CloudRefused)));
        assert_ne!(item.job, it.job);
        let CloudState::Refused { reason, status, retry_at_ms } = core.cloud_state().unwrap() else {
            panic!("blocked is a refusal")
        };
        assert_eq!((reason, status), (CloudRefusal::Blocked, 403));
        let day = 24 * 3600 * 1000;
        let at = retry_at_ms.expect("a blocked allowance is tried again");
        let now = nurvoice_sync::now_ms();
        assert!(at >= now + day - 60_000 && at <= now + day + 60_000, "{at} vs {now}");
        assert!(core.next_transfers(wifi(), vec![], 4).unwrap().is_empty());
    }

    /// A 413 without Retry-After says the upload is too large for good: it
    /// fails as before. Only 413 with Retry-After, 429 and 503 wait.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_413_without_retry_after_fails_the_job() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = tempfile::tempdir().unwrap();
        let core = cloud_core(dir.path(), MemorySecrets::new(), &KeyPair::generate());
        core.set_cloud_enabled(true, Some("media".into())).unwrap();
        let good = token(DEVICE, &gate(), 30 * 86400);
        core.cloud_grant_answer(200, grant_answer(&good, 30 * 86400), None).unwrap();
        let _ = queued(&core, inbox.path());
        let t = core.next_transfers(wifi(), vec![], 4).unwrap().remove(0);
        let body = r#"{"error":{"code":"payload_too_large","message":"too large"}}"#;
        let out = core.transfer_finished(t.transfer_id, answer(413, body)).unwrap();
        assert_eq!(out.notice.unwrap().kind, NoticeKind::JobFailed);
        assert_eq!(out.item.unwrap().stage, QueueStage::Failed);
        // 503 waits
        let dir = tempfile::tempdir().unwrap();
        let core = cloud_core(dir.path(), MemorySecrets::new(), &KeyPair::generate());
        core.set_cloud_enabled(true, Some("media".into())).unwrap();
        core.cloud_grant_answer(200, grant_answer(&good, 30 * 86400), None).unwrap();
        let _ = queued(&core, inbox.path());
        let t = core.next_transfers(wifi(), vec![], 4).unwrap().remove(0);
        let out = core.transfer_finished(t.transfer_id, answer(503, "")).unwrap();
        assert_eq!(out.item.unwrap().blocked, Some(BlockReason::CloudWaiting));
    }

    /// A node that refuses the fresh grant again is left alone for a while:
    /// 1 h after the second refusal in a row, 2 h after the third.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_that_keeps_refusing_fresh_grants_is_backed_off_from() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = tempfile::tempdir().unwrap();
        let node = KeyPair::generate();
        let (core, it, upload, poll) = sent(dir.path(), inbox.path(), &node);
        let refuse = |job: &str| {
            let r = nurvoice_node::bridge::seal_result(&node, &upload, &failed_job(job, "invalid_token")).unwrap();
            envelope(r)
        };
        let fresh = || {
            let g = token(DEVICE, &gate(), 30 * 86400);
            core.cloud_grant_answer(200, grant_answer(&g, 30 * 86400), None).unwrap();
        };
        // first: a new grant helps; it goes out at once
        let out = core.transfer_finished(poll.transfer_id, refuse(&it.job)).unwrap();
        let item = out.item.unwrap();
        assert_eq!(item.blocked, Some(BlockReason::CloudNeedsGrant));
        fresh();
        let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
        assert_eq!(plan.len(), 1);
        // second, despite a fresh grant: wait an hour, even with another grant
        let (job2, upload2) = (item.job.clone(), upload_of(&node, &plan[0], &item.job));
        let poll2 = after_upload(&core, plan[0].transfer_id.clone());
        let r2 = nurvoice_node::bridge::seal_result(&node, &upload2, &failed_job(&job2, "invalid_token")).unwrap();
        let item = core.transfer_finished(poll2, envelope(r2)).unwrap().item.unwrap();
        assert_eq!(item.blocked, Some(BlockReason::CloudWaiting));
        let at = item.retry_at_ms.unwrap();
        let now = nurvoice_sync::now_ms();
        assert!(at >= now + 3_540_000 && at <= now + 3_660_000, "{at} vs {now}");
        let CloudState::Refused { reason, retry_at_ms, .. } = core.cloud_state().unwrap() else {
            panic!("backed off")
        };
        assert_eq!((reason, retry_at_ms), (CloudRefusal::Later, Some(at)));
        fresh();
        assert!(core.next_transfers(wifi(), vec![], 4).unwrap().is_empty(), "no upload during the backoff");
    }

    /// The upload the node would open, from a planned bridge upload.
    fn upload_of(
        node: &KeyPair,
        t: &TransferRequest,
        job: &str,
    ) -> nurvoice_node::bridge::BridgeUpload {
        let sealed = std::fs::read(t.body_file.as_ref().unwrap()).unwrap();
        nurvoice_node::bridge::open_upload(node, &format!("{job}.upload"), &sealed).unwrap()
    }

    /// Answers a planned upload with 201 and returns the id of the result poll.
    fn after_upload(core: &NurVoiceCore, transfer_id: String) -> String {
        core.transfer_finished(transfer_id, answer(201, "")).unwrap().follow_up.remove(0).transfer_id
    }

    /// Only the node's own refusal (its fixed marker) sends a job to a new
    /// grant; a job that ends with 401 or 403 for another reason is failed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_job_with_a_401_for_another_reason_is_no_grant_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = tempfile::tempdir().unwrap();
        let node = KeyPair::generate();
        let (core, it, upload, poll) = sent(dir.path(), inbox.path(), &node);
        let mut job = failed_job(&it.job, "invalid_token");
        job.error.as_mut().unwrap().param = None;
        let res = nurvoice_node::bridge::seal_result(&node, &upload, &job).unwrap();
        let out = core.transfer_finished(poll.transfer_id, envelope(res)).unwrap();
        let item = out.item.unwrap();
        assert_eq!(item.stage, QueueStage::Failed);
        assert_eq!(item.job, it.job, "no new job id");
        assert!(matches!(core.cloud_state().unwrap(), CloudState::Valid { .. }));
    }

    /// The cloud mailbox never reuses a name: a 409 on a job's own upload
    /// means it is there (or was taken). No new job id; the app waits.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_409_on_the_jobs_own_cloud_upload_waits_for_the_result() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = tempfile::tempdir().unwrap();
        let core = cloud_core(dir.path(), MemorySecrets::new(), &KeyPair::generate());
        core.set_cloud_enabled(true, Some("media".into())).unwrap();
        let good = token(DEVICE, &gate(), 30 * 86400);
        core.cloud_grant_answer(200, grant_answer(&good, 30 * 86400), None).unwrap();
        let it = queued(&core, inbox.path());
        let t = core.next_transfers(wifi(), vec![], 4).unwrap().remove(0);
        let out = core.transfer_finished(t.transfer_id, answer(409, "")).unwrap();
        let item = out.item.unwrap();
        assert_eq!(item.job, it.job, "no double job");
        assert_eq!(item.stage, QueueStage::Waiting);
        assert!(out.follow_up[0].url.contains(".result"), "{}", out.follow_up[0].url);
        assert!(core.next_transfers(wifi(), vec![], 4).unwrap().iter().all(|t| t.purpose != TransferPurpose::BridgeUpload));
    }

    /// A stored block without an end (an older app) ends a day after it is
    /// first looked at, and that time is kept.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stored_block_without_an_end_is_tried_again_after_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let core = cloud_core(dir.path(), MemorySecrets::new(), &KeyPair::generate());
        core.set_cloud_enabled(true, Some("media".into())).unwrap();
        let good = token(DEVICE, &gate(), 30 * 86400);
        core.cloud_grant_answer(200, grant_answer(&good, 30 * 86400), None).unwrap();
        let db = rusqlite::Connection::open(dir.path().join("nurvoice.db")).unwrap();
        db.execute(
            "INSERT INTO m_kv (key, value) VALUES ('cloud_refusal', '{\"status\":403,\"retry_at_ms\":null}')",
            [],
        )
        .unwrap();
        let CloudState::Refused { retry_at_ms, .. } = core.cloud_state().unwrap() else {
            panic!("blocked")
        };
        let at = retry_at_ms.expect("an end is set");
        let now = nurvoice_sync::now_ms();
        assert!(at >= now + 86_400_000 - 60_000 && at <= now + 86_400_000 + 60_000, "{at} vs {now}");
        std::thread::sleep(std::time::Duration::from_millis(20));
        let CloudState::Refused { retry_at_ms: again, .. } = core.cloud_state().unwrap() else {
            panic!("still blocked")
        };
        assert_eq!(again, Some(at), "the end is kept, not pushed out");
    }

    /// The node left the upload for a used-up day and said so: the item
    /// waits with the time and the daily limit shows; nothing is sent again;
    /// the final result takes the place of the waiting state.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_waiting_state_from_the_node_shows_the_daily_limit_and_sends_nothing_again() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = tempfile::tempdir().unwrap();
        let node = KeyPair::generate();
        let (core, it, upload, poll) = sent(dir.path(), inbox.path(), &node);
        // no result yet: the waiting state is looked for
        let out = core.transfer_finished(poll.transfer_id, answer(404, "")).unwrap();
        let look = &out.follow_up[0];
        assert!(look.url.ends_with(&format!("{}.wait", it.job)), "{}", look.url);
        // none there: the result poll goes on
        let out = core.transfer_finished(look.transfer_id.clone(), answer(404, "")).unwrap();
        assert!(out.follow_up[0].url.ends_with(&format!("{}.result?wait=55", it.job)), "{}", out.follow_up[0].url);
        let out = core.transfer_finished(out.follow_up[0].transfer_id.clone(), answer(404, "")).unwrap();
        let look = &out.follow_up[0];
        assert!(look.url.contains(".wait"));

        let w = waiting_job(&it.job, 7200, "daily_limit", "the allowance of this account is used up for today");
        let sealed = nurvoice_node::bridge::seal_wait(&node, &upload, &w).unwrap();
        let out = core.transfer_finished(look.transfer_id.clone(), envelope(sealed)).unwrap();
        let item = out.item.unwrap();
        assert_eq!(item.blocked, Some(BlockReason::CloudWaiting));
        assert_eq!(item.wait_reason, Some(WaitReason::DailyLimit));
        assert_eq!(item.stage, QueueStage::Waiting);
        let at = item.retry_at_ms.unwrap();
        assert!(at >= nurvoice_sync::now_ms() + 7_100_000 && at <= nurvoice_sync::now_ms() + 7_300_000);
        let detail = item.detail.unwrap();
        assert!(detail.contains("today"), "the daily limit is recognisable: {detail}");
        // the result is asked for at that time, and shown as waiting meanwhile
        let next = &out.follow_up[0];
        assert!(next.url.contains(".result"));
        assert_eq!(next.not_before_ms, Some(at));
        assert_eq!(core.evaluate_queue(wifi()).unwrap()[0].blocked, Some(BlockReason::CloudWaiting));
        assert!(
            core.next_transfers(wifi(), vec![], 4).unwrap().iter().all(|t| t.purpose != TransferPurpose::BridgeUpload),
            "the node holds the upload: no new one"
        );
        // the final result replaces the waiting state
        let job: nurvoice_proto::api::Job = serde_json::from_value(serde_json::json!({
            "id": it.job, "state": "done", "class": "own", "created_ms": 1, "started_ms": 2,
            "finished_ms": 3, "result": {"language": "de", "duration": 1.0, "text": "geheim", "model": "m"}
        }))
        .unwrap();
        let res = nurvoice_node::bridge::seal_result(&node, &upload, &job).unwrap();
        let out = core.transfer_finished(next.transfer_id.clone(), envelope(res)).unwrap();
        assert_eq!(out.notice.unwrap().kind, NoticeKind::TranscriptReady);
        assert_eq!(core.queue(true).unwrap()[0].blocked, None);
        assert_eq!(core.queue(true).unwrap()[0].wait_reason, None);
    }

    fn json(r: &CloudHttpRequest) -> serde_json::Value {
        serde_json::from_slice(&r.body).unwrap()
    }

    #[test]
    fn a_grant_request_carries_the_transactions_and_forget_asks_with_an_assertion() {
        let dir = tempfile::tempdir().unwrap();
        let core = cloud_core(dir.path(), MemorySecrets::new(), &KeyPair::generate());
        let ask = |tx: Vec<String>| {
            core.cloud_grant_request(
                "key".into(),
                AppAttestProof::Assertion { data: vec![1, 2, 3] },
                "jws".into(),
                " AAAAAAAA-0000-4000-8000-000000000001 ".into(),
                100,
                tx,
            )
        };
        let r = ask(vec![]).unwrap();
        assert_eq!(r.url, format!("{CONNECT}/connect/v1/grant"));
        assert!(json(&r).get("transactions").is_none(), "none: the field is left out");
        let r = ask(vec!["a.b.c".into(), "d.e.f".into()]).unwrap();
        let req: GrantRequest = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(req.transactions, ["a.b.c", "d.e.f"]);
        assert_eq!(req.device_verification_id, "AAAAAAAA-0000-4000-8000-000000000001");
        assert_eq!(
            req.device_key,
            fingerprint_hex(&SigningKey::from_bytes(&DEVICE).verifying_key().to_bytes())
        );
        assert!(ask(vec!["x".into(); grant::MAX_TRANSACTIONS + 1]).is_err());

        let f = core
            .cloud_forget_request("key".into(), vec![9, 9], "jws".into(), "AAAAAAAA-0000-4000-8000-000000000001".into(), 100)
            .unwrap();
        assert_eq!((f.method.as_str(), f.url.as_str()), ("POST", &*format!("{CONNECT}/connect/v1/grant/forget")));
        let req: GrantRequest = serde_json::from_slice(&f.body).unwrap();
        assert!(req.attestation.is_none() && req.assertion.is_some() && req.transactions.is_empty());
    }

    #[test]
    fn forgetting_drops_the_grant_only_when_the_gate_said_yes() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = MemorySecrets::new();
        let core = cloud_core(dir.path(), secrets.clone(), &KeyPair::generate());
        core.set_cloud_enabled(true, Some("media".into())).unwrap();
        let good = token(DEVICE, &gate(), 30 * 86400);
        core.cloud_grant_answer(200, grant_answer(&good, 30 * 86400), None).unwrap();
        for status in [401u16, 429, 500] {
            assert!(core.cloud_forget_answer(status, br#"{"error":{"message":"no"}}"#.to_vec()).is_err());
            assert!(matches!(core.cloud_state().unwrap(), CloudState::Valid { .. }), "{status}");
        }
        core.cloud_forget_answer(200, br#"{"keys_removed":1}"#.to_vec()).unwrap();
        assert_eq!(core.cloud_state().unwrap(), CloudState::NoGrant);
        assert!(!secrets.keys().contains(&"cloud-grant".to_string()));
    }

    /// The node says the free sample is used up: the item says why, keeps
    /// saying it after the node's time (the waiting object is written once)
    /// and nothing is sent again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_used_up_sample_is_a_wait_for_a_purchase_and_stays_one() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = tempfile::tempdir().unwrap();
        let node = KeyPair::generate();
        let (core, it, upload, poll) = sent(dir.path(), inbox.path(), &node);
        let out = core.transfer_finished(poll.transfer_id, answer(404, "")).unwrap();
        let look = out.follow_up[0].transfer_id.clone();

        // a node's object that is a day old already
        let mut w = waiting_job(&it.job, 86_400, "trial_used", "the free sample is used up");
        w.created_ms = nurvoice_sync::now_ms() - 90_000_000;
        let sealed = nurvoice_node::bridge::seal_wait(&node, &upload, &w).unwrap();
        let out = core.transfer_finished(look, envelope(sealed)).unwrap();
        let item = out.item.unwrap();
        assert_eq!(item.wait_reason, Some(WaitReason::TrialUsed));
        assert_eq!(item.blocked, Some(BlockReason::CloudWaiting));
        assert!(item.retry_at_ms.unwrap() > nurvoice_sync::now_ms() + 80_000_000);
        let listed = &core.evaluate_queue(wifi()).unwrap()[0];
        assert_eq!((listed.blocked, listed.wait_reason), (Some(BlockReason::CloudWaiting), Some(WaitReason::TrialUsed)));
        assert!(core.next_transfers(wifi(), vec![], 4).unwrap().iter().all(|t| t.purpose != TransferPurpose::BridgeUpload));
    }

    /// The purchase came first, the node's "sample used up" object after:
    /// the job restarts at once under a new id instead of waiting for a
    /// purchase that happened.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_trial_used_wait_that_arrives_after_the_purchase_restarts_the_job() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = tempfile::tempdir().unwrap();
        let node = KeyPair::generate();
        let (core, it, upload, poll) = sent(dir.path(), inbox.path(), &node);
        let out = core.transfer_finished(poll.transfer_id, answer(404, "")).unwrap();
        let look = out.follow_up[0].transfer_id.clone();

        // bought while the upload was out: nothing waits yet to restart
        let paid = token_of(DEVICE, &gate(), 30 * 86400, GrantClass::Subscription, "media");
        core.cloud_grant_answer(200, grant_answer(&paid, 30 * 86400), None).unwrap();
        assert_eq!(core.queue(false).unwrap()[0].job, it.job);

        let mut w = waiting_job(&it.job, 86_400, "trial_used", "the free sample is used up");
        w.created_ms = nurvoice_sync::now_ms() - 90_000_000;
        let sealed = nurvoice_node::bridge::seal_wait(&node, &upload, &w).unwrap();
        let out = core.transfer_finished(look, envelope(sealed)).unwrap();
        let item = out.item.unwrap();
        assert_ne!(item.job, it.job, "a new job id");
        assert_eq!((item.stage, item.blocked, item.wait_reason, item.sent), (QueueStage::Recorded, None, None, 0));
        assert!(out.follow_up.is_empty(), "no poll for the old job");
        let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
        assert!(plan[0].url.ends_with(&format!("{}.upload", item.job)), "{}", plan[0].url);
    }

    /// A purchase: the new grant is a subscription's, the job that waited
    /// for the sample's end goes out again under a new id and with that
    /// grant, with no further step. Jobs that wait for other reasons stay.
    #[tokio::test(flavor = "multi_thread")]
    async fn after_a_purchase_the_job_of_a_used_up_sample_is_uploaded_again_under_a_new_id() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = tempfile::tempdir().unwrap();
        let node = KeyPair::generate();
        let core = cloud_core(dir.path(), MemorySecrets::new(), &node);
        core.set_cloud_enabled(true, Some("groq".into())).unwrap();
        let trial = token_of(DEVICE, &gate(), 30 * 86400, GrantClass::Trial, "groq");
        core.cloud_grant_answer(200, grant_answer(&trial, 30 * 86400), None).unwrap();
        let first = queued(&core, inbox.path());
        let second = one_take(&core, inbox.path(), "zweite");
        let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
        assert_eq!(plan.len(), 2);
        let mut polls = Vec::new();
        let sealed: Vec<Vec<u8>> = plan.iter().map(|t| std::fs::read(t.body_file.as_ref().unwrap()).unwrap()).collect();
        for t in &plan {
            let out = core.transfer_finished(t.transfer_id.clone(), answer(201, "")).unwrap();
            polls.push(out.follow_up[0].clone());
        }
        // both are announced as waiting: the first for the sample, the
        // second for the month
        for (item, reason) in [(&first, "trial_used"), (&second, "monthly_limit")] {
            let poll = polls.iter().find(|p| p.url.contains(&item.job)).unwrap();
            let out = core.transfer_finished(poll.transfer_id.clone(), answer(404, "")).unwrap();
            let look = &out.follow_up[0];
            let n = plan.iter().position(|t| t.url.contains(&item.job)).unwrap();
            let up = nurvoice_node::bridge::open_upload(&node, &format!("{}.upload", item.job), &sealed[n]).unwrap();
            let w = waiting_job(&item.job, 86_400, reason, "waits");
            let sealed = nurvoice_node::bridge::seal_wait(&node, &up, &w).unwrap();
            core.transfer_finished(look.transfer_id.clone(), envelope(sealed)).unwrap();
        }
        let items = core.queue(false).unwrap();
        let of = |id: i64| items.iter().find(|i| i.id == id).unwrap().wait_reason;
        assert_eq!((of(first.id), of(second.id)), (Some(WaitReason::TrialUsed), Some(WaitReason::MonthlyLimit)));

        // a grant that is not a purchase changes nothing
        let again = token_of(DEVICE, &gate(), 30 * 86400, GrantClass::Trial, "groq");
        core.cloud_grant_answer(200, grant_answer(&again, 30 * 86400), None).unwrap();
        assert!(core.queue(false).unwrap().iter().all(|i| i.wait_reason.is_some()));

        // the purchase
        let paid = token_of(DEVICE, &gate(), 30 * 86400, GrantClass::Subscription, "groq");
        core.cloud_grant_answer(200, grant_answer(&paid, 30 * 86400), None).unwrap();
        let items = core.queue(false).unwrap();
        let a = items.iter().find(|i| i.id == first.id).unwrap();
        let b = items.iter().find(|i| i.id == second.id).unwrap();
        assert_ne!(a.job, first.job, "a new job id: the node writes a name once");
        assert_eq!((a.stage, a.blocked, a.wait_reason, a.sent), (QueueStage::Recorded, None, None, 0));
        assert_eq!((b.job.as_str(), b.wait_reason), (second.job.as_str(), Some(WaitReason::MonthlyLimit)));

        // the old job's answer, still on its way, does not start a poll chain
        let stale = polls.iter().find(|p| p.url.contains(&first.job)).unwrap();
        let out = core.transfer_finished(stale.transfer_id.clone(), answer(404, "")).unwrap();
        assert!(out.follow_up.is_empty());

        // the next pump uploads it with the subscription grant
        let plan = core.next_transfers(wifi(), vec![], 4).unwrap();
        assert_eq!(plan.len(), 1, "only the restarted job goes out");
        assert!(plan[0].url.ends_with(&format!("{}.upload", a.job)), "{}", plan[0].url);
        let sealed = std::fs::read(plan[0].body_file.as_ref().unwrap()).unwrap();
        let upload = nurvoice_node::bridge::open_upload(&node, &format!("{}.upload", a.job), &sealed).unwrap();
        assert_eq!(upload.audio, b"geheim");
        let mut cfg = nurvoice_node::CloudConfig::new(vec![gate().verifying_key()]);
        cfg.processor = "groq".into();
        cfg.external_processor = true;
        let cloud = nurvoice_node::Cloud::new(cfg);
        let proven = nurvoice_node::bridge::proven_upload(&StaticTokens::new(), Some(&cloud), &upload, now_s()).unwrap();
        assert_eq!(proven.client.cloud.unwrap().class, GrantClass::Subscription);
    }

    /// The processor is named by the grant. A phone that agreed to the beta
    /// machine is asked once when `groq` comes, and nothing goes out before.
    #[tokio::test(flavor = "multi_thread")]
    async fn another_processor_is_asked_for_once_and_nothing_goes_out_before() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = tempfile::tempdir().unwrap();
        let core = cloud_core(dir.path(), MemorySecrets::new(), &KeyPair::generate());
        // agreed before processors were named: the beta machine
        let db = rusqlite::Connection::open(dir.path().join("nurvoice.db")).unwrap();
        db.execute("INSERT INTO m_kv (key, value) VALUES ('cloud_enabled', '1')", []).unwrap();
        drop(db);
        let core = {
            drop(core);
            cloud_core(dir.path(), MemorySecrets::new(), &KeyPair::generate())
        };
        assert!(core.cloud_enabled());
        let beta = token(DEVICE, &gate(), 30 * 86400);
        core.cloud_grant_answer(200, grant_answer(&beta, 30 * 86400), None).unwrap();
        assert_eq!(core.cloud_processor().as_deref(), Some("media"));
        assert!(matches!(core.cloud_state().unwrap(), CloudState::Valid { .. }));

        let it = queued(&core, inbox.path());
        let groq = token_of(DEVICE, &gate(), 30 * 86400, GrantClass::Trial, "groq");
        let state = core.cloud_grant_answer(200, grant_answer(&groq, 30 * 86400), None).unwrap();
        assert_eq!(state, CloudState::NeedsConsent { processor: "groq".into() });
        assert_eq!(core.cloud_processor().as_deref(), Some("groq"));
        assert!(core.next_transfers(wifi(), vec![], 4).unwrap().is_empty());
        assert_eq!(core.queue(false).unwrap()[0].blocked, Some(BlockReason::CloudNeedsConsent));
        assert_eq!(core.queue(false).unwrap()[0].job, it.job);

        // agreeing to a processor that was not the one named changes nothing
        assert!(core.cloud_consent_accept("media".into()).is_err());
        assert_eq!(core.cloud_state().unwrap(), CloudState::NeedsConsent { processor: "groq".into() });
        assert!(core.next_transfers(wifi(), vec![], 4).unwrap().is_empty());

        let state = core.cloud_consent_accept("groq".into()).unwrap();
        assert!(matches!(state, CloudState::Valid { .. }));
        assert_eq!(core.next_transfers(wifi(), vec![], 4).unwrap().len(), 1);
        // asked once: a renewal does not ask again
        core.cloud_grant_answer(200, grant_answer(&groq, 30 * 86400), None).unwrap();
        assert!(matches!(core.cloud_state().unwrap(), CloudState::Valid { .. }));
    }

    /// Turning the switch on agrees only to the processor the text named. A
    /// first grant with another one asks; with none shown, any grant asks.
    #[test]
    fn turning_the_switch_on_agrees_only_to_the_processor_shown() {
        let dir = tempfile::tempdir().unwrap();
        let core = cloud_core(dir.path(), MemorySecrets::new(), &KeyPair::generate());
        assert!(core.cloud_consent_accept("groq".into()).is_err(), "no grant, nothing to agree to");

        // the text named the beta machine, the first grant names groq
        core.set_cloud_enabled(true, Some("media".into())).unwrap();
        let groq = token_of(DEVICE, &gate(), 30 * 86400, GrantClass::Trial, "groq");
        let state = core.cloud_grant_answer(200, grant_answer(&groq, 30 * 86400), None).unwrap();
        assert_eq!(state, CloudState::NeedsConsent { processor: "groq".into() });
        assert!(matches!(core.cloud_consent_accept("groq".into()).unwrap(), CloudState::Valid { .. }));

        // the shown one is the grant's: no question
        core.set_cloud_enabled(false, None).unwrap();
        core.set_cloud_enabled(true, Some("groq".into())).unwrap();
        assert!(matches!(core.cloud_state().unwrap(), CloudState::Valid { .. }));

        // nothing shown: whatever the grant names is asked, also media
        core.set_cloud_enabled(false, None).unwrap();
        core.set_cloud_enabled(true, None).unwrap();
        assert_eq!(core.cloud_state().unwrap(), CloudState::NeedsConsent { processor: "groq".into() });
        let beta = token(DEVICE, &gate(), 30 * 86400);
        let state = core.cloud_grant_answer(200, grant_answer(&beta, 30 * 86400), None).unwrap();
        assert_eq!(state, CloudState::NeedsConsent { processor: "media".into() });
        assert!(matches!(core.cloud_consent_accept("media".into()).unwrap(), CloudState::Valid { .. }));

        // a first grant after forgetting names a third one: asked, not adopted
        core.cloud_forget_grant().unwrap();
        core.set_cloud_enabled(false, None).unwrap();
        core.set_cloud_enabled(true, Some("media".into())).unwrap();
        let other = token_of(DEVICE, &gate(), 30 * 86400, GrantClass::Trial, "mistral");
        let state = core.cloud_grant_answer(200, grant_answer(&other, 30 * 86400), None).unwrap();
        assert_eq!(state, CloudState::NeedsConsent { processor: "mistral".into() });
    }
}

#[test]
fn rotating_the_device_id_keeps_recordings_and_survives_a_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let core = open(dir.path());
    let old = core.device_id();
    let rec = core
        .create_recording(RecordingKind::Memo, 1_000, 2_000, Some("ios".into()))
        .unwrap();
    let new = core.rotate_device_id().unwrap();
    assert_ne!(new, old);
    assert_eq!(core.device_id(), new);
    let all = || ListFilter {
        inbox_only: false,
        project: None,
        tag: None,
        kind: None,
        trash: false,
        limit: 0,
        offset: 0,
    };
    assert!(core.recordings(all()).unwrap().iter().any(|r| r.id == rec));
    drop(core);
    let core = open(dir.path());
    assert_eq!(core.device_id(), new);
    assert_eq!(core.recordings(all()).unwrap().len(), 1);
}
