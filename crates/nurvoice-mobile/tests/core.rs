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
        bridge_key,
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
    open_with(dir, MemorySecrets::new())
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
        .pair(ticket(srv.port, None), vec![])
        .await
        .unwrap();
    assert!(paired.active && paired.roles.contains(&Role::Collection));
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
    assert_eq!(after_late_preview.transcript.unwrap().model, "fake-large");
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
        .pair(ticket(srv.port, None), vec![])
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
        .pair(ticket(srv.port, None), vec![])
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
        .pair(ticket(port, Some(node_key.public())), vec![])
        .await
        .unwrap();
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
        .pair(ticket(srv.port, None), vec![])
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
        .pair(ticket(srv.port, None), vec![])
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

    core.clone().pair(ticket(port, None), vec![]).await.unwrap();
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
        .pair(ticket(srv.port, None), vec![])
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
        .pair(ticket(srv.port, None), vec![])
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
        .pair(ticket(srv.port, None), vec![])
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
        .pair(ticket(srv.port, None), vec![])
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
        .pair(ticket(srv.port, None), vec![])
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
        .pair(ticket(srv.port, None), vec![])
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
