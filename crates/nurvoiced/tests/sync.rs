//! Two archives of the daemon, each in a folder of its own (what
//! NURVOICE_DATA_DIR gives a daemon), sync through the node API over
//! loopback: one serves (NodeHost), the other is the client (sync_with).
//! No audio hardware: tracks are written from generated samples and the
//! engine is a fake.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Full;
use hyper::Request;
use nurvoice_base::audio::{RATE, Source};
use nurvoice_net::client::{Client, Route, TcpRoute, read_body};
use nurvoice_node::{BoxFuture, CancelToken, TranscribeJob, Transcriber};
use nurvoice_proto::api::{ApiError, TranscriptionJson, TranscriptionVerbose};
use nurvoiced::archive::{Archive, Kind};
use nurvoiced::asr::{AsrParams, Transcript};
use nurvoiced::config::NodeSettings;
use nurvoiced::node::{Daemon, HostOptions, NodeHost, NodeWork};
use nurvoiced::sync::{Remote, RemoteChange, sync_with};

/// An archive with the share mode applied, as the daemon does at start (an
/// archive whose mode is unknown keeps every new recording on its device).
fn open_shared(root: &std::path::Path) -> Archive {
    let a = Archive::open(root).unwrap();
    a.set_share_mode(Default::default());
    a
}

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nurvoice-sync-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn tone(secs: f32, f: f32) -> Vec<f32> {
    (0..(secs * RATE as f32) as usize).map(|i| (i as f32 * f / RATE as f32 * std::f32::consts::TAU).sin() * 0.3).collect()
}

fn said(a: &Archive, id: i64, text: &str) {
    let t = Transcript { text: text.into(), segments: vec![], elapsed: Duration::from_millis(3) };
    a.add_transcript(id, "turbo", &AsrParams::default(), &t, text).unwrap();
}

/// The engine of the serving node: "hears" a fixed sentence.
struct Fake;

impl Transcriber for Fake {
    fn transcribe<'a>(&'a self, _job: &'a TranscribeJob, _cancel: CancelToken) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Box::pin(async {
            let t = Transcript {
                text: "Hallo vom Handy".into(),
                segments: vec![nurvoice_base::asr_proto::Segment::new(0, 900, "Hallo vom Handy")],
                elapsed: Duration::from_millis(1),
            };
            Ok(nurvoiced::node::verbose(&t, "de", 1.0, "fake"))
        })
    }
}

/// The daemon side the node talks to: dictations get a fixed text, texts
/// for the clipboard and synced changes are collected.
#[derive(Default)]
struct FakeDaemon {
    synced: Mutex<Vec<RemoteChange>>,
    dictated: Mutex<Vec<(usize, Option<String>)>>,
    clipboard: Mutex<Vec<(String, Option<String>)>>,
}

impl Daemon for FakeDaemon {
    fn transcribe(&self, work: NodeWork) {
        let _ = work.reply.send(Ok(Transcript { text: "vom Worker".into(), segments: vec![], elapsed: Duration::ZERO }));
    }
    fn cancel(&self, _id: u64) {}
    fn dictation(&self, samples: Vec<f32>, device: Option<String>, reply: mpsc::Sender<Result<String, String>>) {
        self.dictated.lock().unwrap().push((samples.len(), device));
        let _ = reply.send(Ok("diktiert".into()));
    }
    fn clipboard(&self, text: String, device: Option<String>, reply: mpsc::Sender<Result<(), String>>) {
        self.clipboard.lock().unwrap().push((text, device));
        let _ = reply.send(Ok(()));
    }
    fn synced(&self, changes: Vec<RemoteChange>) {
        self.synced.lock().unwrap().extend(changes);
    }
}

fn serve(root: &Path, daemon: Arc<FakeDaemon>) -> NodeHost {
    serve_with(root, daemon, Arc::new(Fake))
}

/// With the daemon's own engine, which decodes the upload before the
/// worker gets it.
fn serve_decoding(root: &Path, daemon: Arc<FakeDaemon>) -> NodeHost {
    let engine = nurvoiced::node::DaemonEngine::new(daemon.clone(), AsrParams::default(), "turbo".into(), Default::default());
    serve_with(root, daemon, Arc::new(engine))
}

fn serve_with(root: &Path, daemon: Arc<FakeDaemon>, engine: Arc<dyn Transcriber>) -> NodeHost {
    let settings = NodeSettings {
        enabled: true,
        name: Some("desk".into()),
        bind: vec!["127.0.0.1:0".into()],
        tls_bind: vec![],
        bonjour: false,
        iroh: false,
        ..Default::default()
    };
    NodeHost::start(HostOptions {
        archive_root: root.to_path_buf(),
        settings,
        engine: Some(engine),
        daemon: Some(daemon),
        watch: None,
    })
    .unwrap()
}

fn remote(host: &NodeHost, token: &str) -> Remote {
    let addr = host.reachable().local[0];
    Remote { route: Route::Tcp(TcpRoute::parse(&format!("http://{addr}"), None).unwrap()), token: token.into() }
}

/// What both sides must agree on, per recording uid.
type View = (String, Option<String>, Vec<String>, Option<String>, Vec<String>, Option<String>);

fn view(a: &Archive) -> Vec<View> {
    let mut v: Vec<_> = a
        .list(1000)
        .unwrap()
        .into_iter()
        .map(|r| {
            let mut tags = r.tags.clone();
            tags.sort();
            let mut conflicts = r.note_conflicts.clone();
            conflicts.sort();
            (r.uid.clone().unwrap(), r.notes.title.clone(), tags, r.user_notes.clone(), conflicts, r.text.clone())
        })
        .collect();
    v.sort();
    v
}

fn by_uid(a: &Archive, uid: &str) -> Option<nurvoiced::archive::RecordingRow> {
    a.list(1000).unwrap().into_iter().find(|r| r.uid.as_deref() == Some(uid))
}

#[tokio::test]
async fn a_peer_sync_waiting_for_the_archive_does_not_stall_the_runtime() {
    use std::sync::atomic::{AtomicU32, Ordering};
    let (ra, rb) = (dir("stall-a"), dir("stall-b"));
    let host = serve(&rb, Arc::new(FakeDaemon::default()));
    let token = host.tokens().add("laptop", true, None).unwrap();
    let a = Arc::new(Mutex::new(open_shared(&ra)));
    // the node's runtime has one thread; something else holds the archive
    let ticks = Arc::new(AtomicU32::new(0));
    let ticker = tokio::spawn({
        let ticks = ticks.clone();
        async move {
            loop {
                tokio::time::sleep(Duration::from_millis(20)).await;
                ticks.fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    let held = {
        let (a, ticks) = (a.clone(), ticks.clone());
        let (tx, rx) = mpsc::channel();
        let t = std::thread::spawn(move || {
            let _g = a.lock().unwrap();
            tx.send(()).unwrap();
            let start = ticks.load(Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(500));
            ticks.load(Ordering::SeqCst) - start
        });
        rx.recv().unwrap();
        t
    };
    sync_with(&a, &Client::default(), &remote(&host, &token)).await.unwrap();
    let ticked = held.join().unwrap();
    assert!(ticked >= 10, "the runtime ran {ticked} times in 500 ms while the sync waited for the archive");
    ticker.abort();
    drop(host);
    let _ = std::fs::remove_dir_all(ra);
    let _ = std::fs::remove_dir_all(rb);
}

#[tokio::test]
async fn two_archives_converge_also_with_concurrent_offline_edits() {
    let (ra, rb) = (dir("a"), dir("b"));
    let daemon = Arc::new(FakeDaemon::default());
    let host = serve(&rb, daemon.clone());
    let token = host.tokens().add("laptop", true, None).unwrap();
    let a = Arc::new(Mutex::new(open_shared(&ra)));
    let b = open_shared(&rb);
    let client = Client::default();
    let peer = remote(&host, &token);

    // each side records something
    let (a1, a1_uid) = {
        let a = a.lock().unwrap();
        let id = a.add_recording(Kind::Memo, 1, &[(Source::Mic { target: None }, tone(1.0, 440.0))]).unwrap();
        said(&a, id, "eins von A");
        a.set_user_title(id, Some("A1")).unwrap();
        a.set_tags(id, &["x".into(), "y".into()]).unwrap();
        a.set_user_notes(id, "Notiz A").unwrap();
        (id, a.row(id, false).unwrap().unwrap().uid.unwrap())
    };
    let b1 = b.add_recording(Kind::Snippet, 1, &[(Source::Mic { target: None }, tone(0.5, 220.0))]).unwrap();
    said(&b, b1, "von B");
    let b1_uid = b.row(b1, false).unwrap().unwrap().uid.unwrap();

    let r = sync_with(&a, &client, &peer).await.unwrap();
    assert_eq!((r.blobs_up, r.blobs_down), (1, 1), "each side's audio went over: {r:?}");
    let got = by_uid(&b, &a1_uid).expect("A's memo is on B");
    assert_eq!(got.notes.title.as_deref(), Some("A1"));
    assert_eq!(got.text.as_deref(), Some("eins von A"));
    assert_eq!(got.user_notes.as_deref(), Some("Notiz A"));
    assert_eq!(got.kind, Kind::Memo);
    let track = &b.tracks(got.id).unwrap()[0];
    assert_eq!(std::fs::read(&track.path).unwrap(), std::fs::read(&a.lock().unwrap().tracks(a1).unwrap()[0].path).unwrap());
    assert_eq!(b.load_audio(got.id).unwrap().len(), RATE as usize, "the synced audio plays");
    {
        let a = a.lock().unwrap();
        let mine = by_uid(&a, &b1_uid).expect("B's schnipsel is on A");
        assert_eq!(mine.text.as_deref(), Some("von B"));
        assert_eq!(mine.status, nurvoiced::archive::Status::Done, "it is not transcribed again");
        assert_eq!(a.load_audio(mine.id).unwrap().len(), RATE as usize / 2);
        assert_eq!(view(&a), view(&b));
    }
    assert!(daemon.synced.lock().unwrap().iter().any(|c| c.id == got.id), "the daemon heard of the new recording");

    // offline on both sides, the same recordings
    let b_a1 = got.id;
    {
        let a = a.lock().unwrap();
        a.set_user_title(a1, Some("Titel A")).unwrap();
        a.set_tags(a1, &["x".into(), "z".into()]).unwrap();
        a.set_user_notes(a1, "A sagt").unwrap();
        let b1_here = by_uid(&a, &b1_uid).unwrap().id;
        a.set_user_title(b1_here, Some("bearbeitet, aber gelöscht")).unwrap();
    }
    std::thread::sleep(Duration::from_millis(5));
    b.set_user_title(b_a1, Some("Titel B")).unwrap();
    b.set_tags(b_a1, &["x".into(), "y".into(), "w".into()]).unwrap();
    b.set_user_notes(b_a1, "B sagt").unwrap();
    b.delete(b1).unwrap();

    sync_with(&a, &client, &peer).await.unwrap();
    {
        let a = a.lock().unwrap();
        assert_eq!(view(&a), view(&b), "both show the same");
        let r = by_uid(&a, &a1_uid).unwrap();
        assert_eq!(r.notes.title.as_deref(), Some("Titel B"), "the later title wins");
        let mut tags = r.tags.clone();
        tags.sort();
        assert_eq!(tags, ["w", "x", "z"], "y removed on A, w added on B, z added on A");
        assert_eq!(r.user_notes.as_deref(), Some("B sagt"));
        assert_eq!(r.note_conflicts, ["A sagt"], "the other edit stays visible");
        assert!(by_uid(&a, &b1_uid).is_none(), "deleting beats editing");
        let b1_on_a = a.id_of(nurvoice_proto::sync::Uid::parse(&b1_uid).unwrap()).unwrap().unwrap();
        assert!(a.is_trashed(b1_on_a).unwrap() && b.is_trashed(b1).unwrap(), "in the trash on both");
    }
    // emptying the trash on B takes it off A too
    b.purge(b1).unwrap();
    sync_with(&a, &client, &peer).await.unwrap();
    assert_eq!(a.lock().unwrap().id_of(nurvoice_proto::sync::Uid::parse(&b1_uid).unwrap()).unwrap(), None);

    // nothing left to do: a third round moves nothing
    drop(a);
    let r = sync_with(&Arc::new(Mutex::new(open_shared(&ra))), &client, &peer).await.unwrap();
    assert_eq!((r.received_ops, r.blobs_up, r.blobs_down), (0, 0, 0), "{r:?}");
    assert!(r.changes.is_empty());
    drop(host);
    let _ = std::fs::remove_dir_all(ra);
    let _ = std::fs::remove_dir_all(rb);
}

fn multipart(fields: &[(&str, &str)], file: &[u8]) -> (String, Vec<u8>) {
    let boundary = "nurvoice-test-boundary";
    let mut body = Vec::new();
    for (k, v) in fields {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
    }
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(file);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

#[tokio::test]
async fn an_upload_with_archive_lands_in_the_collection_and_syncs_on() {
    let (ra, rb) = (dir("up-a"), dir("up-b"));
    let host = serve(&rb, Arc::new(FakeDaemon::default()));
    let phone = host.tokens().add("iphone", true, None).unwrap();
    let laptop = host.tokens().add("laptop", true, None).unwrap();
    let route = TcpRoute::parse(&format!("http://{}", host.reachable().local[0]), None).unwrap();
    let wav = nurvoiced::audio_in::wav_bytes(&tone(1.0, 330.0)).unwrap();
    let (ct, body) = multipart(&[("response_format", "verbose_json"), ("archive", "true"), ("source", "iphone")], &wav);
    let req = Request::post("/v1/audio/transcriptions")
        .header("content-type", ct)
        .header("authorization", format!("Bearer {phone}"))
        .body(Full::new(Bytes::from(body)))
        .unwrap();
    let resp = route.send(req).await.unwrap();
    let status = resp.status();
    let body = read_body(resp, 1 << 20).await.unwrap();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let v: TranscriptionVerbose = serde_json::from_slice(&body).unwrap();
    assert_eq!(v.text, "Hallo vom Handy");
    let uid = v.recording.expect("archived").to_string();
    let b = open_shared(&rb);
    let row = by_uid(&b, &uid).unwrap();
    assert_eq!((row.text.as_deref(), row.tags.clone()), (Some("Hallo vom Handy"), vec!["iphone".to_string()]));
    assert!(matches!(b.tracks(row.id).unwrap()[0].source, Source::Phone { .. }));

    let a = Arc::new(Mutex::new(open_shared(&ra)));
    let r = sync_with(&a, &Client::default(), &remote(&host, &laptop)).await.unwrap();
    assert_eq!(r.blobs_down, 1);
    let a = a.lock().unwrap();
    let here = by_uid(&a, &uid).unwrap();
    assert_eq!(here.text.as_deref(), Some("Hallo vom Handy"));
    assert_eq!(a.load_audio(here.id).unwrap().len(), RATE as usize);
    drop(host);
    let _ = std::fs::remove_dir_all(ra);
    let _ = std::fs::remove_dir_all(rb);
}

/// What the iPhone records (AAC in M4A) and what people share (MP3) are
/// transcribed and archived, not answered with 415.
#[tokio::test]
async fn compressed_uploads_are_transcribed_and_archived() {
    let rb = dir("m4a");
    let host = serve_decoding(&rb, Arc::new(FakeDaemon::default()));
    let phone = host.tokens().add("iphone", true, None).unwrap();
    let route = TcpRoute::parse(&format!("http://{}", host.reachable().local[0]), None).unwrap();
    for (name, ct, bytes) in [
        ("a.m4a", "audio/mp4", &include_bytes!("../../nurvoice-decode/tests/data/tone-1s.m4a")[..]),
        ("tail.m4a", "audio/mp4", &include_bytes!("../../nurvoice-decode/tests/data/tone-tail.m4a")[..]),
        ("a.aac", "audio/aac", &include_bytes!("../../nurvoice-decode/tests/data/tone-1s.aac")[..]),
        ("a.mp3", "audio/mpeg", &include_bytes!("../../nurvoice-decode/tests/data/tone-1s.mp3")[..]),
        ("a.flac", "audio/flac", &include_bytes!("../../nurvoice-decode/tests/data/tone-1s.flac")[..]),
    ] {
        let boundary = "nurvoice-test-boundary";
        let mut body = Vec::new();
        for (k, v) in [("response_format", "verbose_json"), ("archive", "true")] {
            body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
        }
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: {ct}\r\n\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let req = Request::post("/v1/audio/transcriptions")
            .header("content-type", format!("multipart/form-data; boundary={boundary}"))
            .header("authorization", format!("Bearer {phone}"))
            .body(Full::new(Bytes::from(body)))
            .unwrap();
        let resp = route.send(req).await.unwrap();
        let status = resp.status();
        let body = read_body(resp, 1 << 20).await.unwrap();
        assert_eq!(status, 200, "{name}: {}", String::from_utf8_lossy(&body));
        let v: TranscriptionVerbose = serde_json::from_slice(&body).unwrap();
        assert_eq!(v.text, "vom Worker", "{name}");
        let expected = if ct == "audio/aac" { 16_384 } else { 16_000 };
        assert_eq!(v.duration, expected as f64 / 16_000.0, "{name}");
        let b = open_shared(&rb);
        let row = by_uid(&b, &v.recording.expect("archived").to_string()).unwrap();
        let n = b.load_audio(row.id).unwrap().len();
        assert_eq!(n, expected, "{name}: archived {n} samples");
    }
    drop(host);
    let _ = std::fs::remove_dir_all(rb);
}

#[tokio::test]
async fn the_phone_dictates_into_the_pc() {
    let rb = dir("mic");
    let daemon = Arc::new(FakeDaemon::default());
    let host = serve(&rb, daemon.clone());
    let own = host.tokens().add("iphone", true, None).unwrap();
    let foreign = host.tokens().add("n8n", false, None).unwrap();
    let route = TcpRoute::parse(&format!("http://{}", host.reachable().local[0]), None).unwrap();
    let pcm: Vec<u8> = tone(0.5, 300.0).iter().flat_map(|s| ((s * 32767.0) as i16).to_le_bytes()).collect();
    let send = |token: Option<&str>| {
        let mut b = Request::post(nurvoiced::node::DICTATION).header("content-type", "audio/L16; rate=16000");
        if let Some(t) = token {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        let req = b.body(Full::new(Bytes::from(pcm.clone()))).unwrap();
        let route = route.clone();
        async move {
            let resp = route.send(req).await.unwrap();
            let s = resp.status().as_u16();
            (s, read_body(resp, 1 << 16).await.unwrap())
        }
    };
    let (s, body) = send(Some(&own)).await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(serde_json::from_slice::<TranscriptionJson>(&body).unwrap().text, "diktiert");
    assert_eq!(daemon.dictated.lock().unwrap()[0], (8000, Some("iphone".into())));
    assert_eq!(send(Some(&foreign)).await.0, 403, "a foreign service cannot type on this PC");
    assert_eq!(send(Some("stale")).await.0, 401);
    assert_eq!(send(None).await.0, 401, "loopback TCP is no way in without a token: every process here reaches it");
    assert_eq!(daemon.dictated.lock().unwrap().len(), 1);

    // the media type must name the format, and the body must be it
    let post = |ct: &str, body: Vec<u8>| {
        let req = Request::post(nurvoiced::node::DICTATION)
            .header("content-type", ct)
            .header("authorization", format!("Bearer {own}"))
            .body(Full::new(Bytes::from(body)))
            .unwrap();
        let route = route.clone();
        async move { route.send(req).await.unwrap().status().as_u16() }
    };
    let m4a = include_bytes!("../../nurvoice-decode/tests/data/tone-1s.m4a").to_vec();
    for ct in ["text/plain", "application/octet-stream", "multipart/form-data; boundary=x", "audio/L16; rate=1"] {
        assert_eq!(post(ct, pcm.clone()).await, 415, "{ct}");
    }
    assert_eq!(post("audio/wav", m4a.clone()).await, 400, "an M4A sent as WAV");
    assert_eq!(post("audio/mp4", m4a).await, 200, "the iPhone's own format");
    let n = daemon.dictated.lock().unwrap()[1].0;
    assert_eq!(n, 16_000);
    assert_eq!(post("audio/mpeg", include_bytes!("../../nurvoice-decode/tests/data/tone-1s.mp3").to_vec()).await, 200);
    drop(host);
    let _ = std::fs::remove_dir_all(rb);
}

#[tokio::test]
async fn the_phone_puts_text_on_the_pcs_clipboard() {
    let rb = dir("clip");
    let daemon = Arc::new(FakeDaemon::default());
    let host = serve(&rb, daemon.clone());
    let own = host.tokens().add("iphone", true, None).unwrap();
    let foreign = host.tokens().add("n8n", false, None).unwrap();
    let route = TcpRoute::parse(&format!("http://{}", host.reachable().local[0]), None).unwrap();
    let send = |token: Option<&str>, body: Vec<u8>| {
        let mut b = Request::post(nurvoiced::node::CLIPBOARD).header("content-type", "application/json");
        if let Some(t) = token {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        let req = b.body(Full::new(Bytes::from(body))).unwrap();
        let route = route.clone();
        async move {
            let resp = route.send(req).await.unwrap();
            let s = resp.status().as_u16();
            (s, read_body(resp, 1 << 16).await.unwrap())
        }
    };
    let json = |text: &str| serde_json::to_vec(&nurvoice_proto::api::ClipboardRequest { text: text.into() }).unwrap();
    let (s, body) = send(Some(&own), json("Hallo vom Handy")).await;
    assert_eq!(s, 204, "{}", String::from_utf8_lossy(&body));
    assert_eq!(daemon.clipboard.lock().unwrap()[0], ("Hallo vom Handy".into(), Some("iphone".into())));
    assert_eq!(send(Some(&foreign), json("x")).await.0, 403, "a foreign service cannot fill this PC's clipboard");
    assert_eq!(send(Some("stale"), json("x")).await.0, 401);
    assert_eq!(send(None, json("x")).await.0, 401, "loopback TCP is no way in without a token: every process here reaches it");
    assert_eq!(send(Some(&own), json(" \n ")).await.0, 400, "no text");
    assert_eq!(send(Some(&own), b"not json".to_vec()).await.0, 400);
    assert_eq!(send(Some(&own), json(&"a".repeat(300 << 10))).await.0, 413);
    assert_eq!(daemon.clipboard.lock().unwrap().len(), 1);
    drop(host);
    let _ = std::fs::remove_dir_all(rb);
}

#[tokio::test]
async fn pairing_over_ipc_gives_a_one_time_code_for_a_token_that_works_until_unpaired() {
    use nurvoice_base::ipc::{Handler, Request as IpcRequest, Response};
    use nurvoice_proto::pairing::PairingTicket;
    let rb = dir("pair");
    let host = Arc::new(serve(&rb, Arc::new(FakeDaemon::default())));
    let route = TcpRoute::parse(&format!("http://{}", host.reachable().local[0]), None).unwrap();
    let (tx, _rx) = mpsc::channel();
    let pair = |name: &str, valid_for_secs: Option<u64>| IpcRequest::Pair { name: name.into(), own: true, valid_for_secs };
    let off = nurvoiced::ipc::Daemon::new(open_shared(&rb), tx.clone(), Default::default(), AsrParams::default());
    assert!(off.handle(pair("iphone", None)).is_err(), "no pairing while the node is off");
    let d = nurvoiced::ipc::Daemon::new(open_shared(&rb), tx, Default::default(), AsrParams::default())
        .with_node(Some(host.clone()));
    assert!(d.handle(pair(" ", None)).is_err());
    assert!(d.handle(pair("iphone", Some(25 * 3600))).is_err(), "at most 24 hours");
    assert!(d.handle(pair("iphone", Some(0))).is_err());
    let Response::Pairing(info) = d.handle(pair("iphone", None)).unwrap() else { panic!() };
    assert!(info.uri.starts_with("NURVOICE://PAIR/NV1"));
    assert_eq!(info.valid_for_secs, 600, "10 minutes unless asked otherwise");
    let ticket: PairingTicket = info.uri.parse().unwrap();
    assert_eq!(ticket, info.code.parse().unwrap());
    assert_eq!((ticket.name.as_str(), ticket.device), ("desk", open_shared(&rb).device()));
    assert_eq!(ticket.token, "", "no token in the ticket");
    let code = ticket.pairing_code.clone().expect("a one-time code");

    let call = |req: Request<Full<Bytes>>| {
        let route = route.clone();
        async move {
            let resp = route.send(req).await.unwrap();
            let status = resp.status().as_u16();
            (status, read_body(resp, 1 << 16).await.unwrap())
        }
    };
    let jobs = |token: String| {
        let req = Request::get("/v1/jobs").header("authorization", format!("Bearer {token}")).body(Full::new(Bytes::new())).unwrap();
        async move { call(req).await.0 }
    };
    let redeem = |code: String| {
        let body = serde_json::to_vec(&nurvoice_proto::pairing::RedeemRequest { code, attempt: None, proof: None }).unwrap();
        let req = Request::post(nurvoice_proto::endpoints::PAIR_REDEEM)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body)))
            .unwrap();
        async move {
            let (status, body) = call(req).await;
            (status, serde_json::from_slice::<nurvoice_proto::pairing::RedeemAnswer>(&body).ok().map(|a| a.token))
        }
    };

    assert_eq!(jobs(code.clone()).await, 401, "the code is no bearer token");
    let Response::PairedClients(list) = d.handle(IpcRequest::PairedClients).unwrap() else { panic!() };
    assert!(list.is_empty(), "nobody is paired before the code is redeemed");

    let (status, token) = redeem(code.clone()).await;
    assert_eq!(status, 200);
    let token = token.expect("a token");
    assert_ne!(token, code);
    assert_eq!(jobs(token.clone()).await, 200);
    assert_eq!(jobs(code.clone()).await, 401, "not even after redeeming");
    assert_eq!(redeem(code.clone()).await, (403, None), "a code works once");
    assert_eq!(redeem("nonsense".into()).await, (403, None), "an unknown code gets the same answer");
    let Response::PairedClients(list) = d.handle(IpcRequest::PairedClients).unwrap() else { panic!() };
    assert_eq!(list.iter().map(|c| (c.name.as_str(), c.own)).collect::<Vec<_>>(), [("iphone", true)]);

    // a newer ticket for the name voids the older one; redeeming it replaces the pairing
    let older = |i: &nurvoice_base::ipc::PairingInfo| i.code.parse::<PairingTicket>().unwrap().pairing_code.unwrap();
    let Response::Pairing(first) = d.handle(pair("iphone", Some(3600))).unwrap() else { panic!() };
    assert_eq!(first.valid_for_secs, 3600);
    let Response::Pairing(second) = d.handle(pair("iphone", None)).unwrap() else { panic!() };
    assert_eq!(jobs(token.clone()).await, 200, "a ticket alone changes nothing");
    assert_eq!(redeem(older(&first)).await, (403, None), "voided by the newer ticket");
    let (status, again) = redeem(older(&second)).await;
    assert_eq!(status, 200);
    assert_eq!(jobs(token).await, 401, "the earlier pairing of the name is replaced");
    let again = again.unwrap();
    assert_eq!(jobs(again.clone()).await, 200);

    d.handle(IpcRequest::Unpair { name: "iphone".into() }).unwrap();
    assert_eq!(jobs(again).await, 401, "the token stopped working at once");
    drop(d);
    drop(host);
    let _ = std::fs::remove_dir_all(rb);
}

/// The phone recorded the same gespräch as a second microphone and sends
/// its track by sync: the PC queues the gespräch again, and once the audio
/// is in, the phone track is laid over the PC microphone.
#[tokio::test]
async fn a_phone_track_joins_a_gespraech_and_queues_it_again() {
    let rb = dir("phone-track");
    let file = rb.join("phone.opus");
    nurvoiced::opusfile::write(&file, &tone(4.0, 180.0)[RATE as usize..]).unwrap();
    let bytes = std::fs::read(&file).unwrap();
    std::fs::remove_file(&file).unwrap();
    let (tracks, offsets) = phone_track(&rb, bytes, "audio/ogg; codecs=opus", 1100).await;
    assert_eq!(offsets, [0, 0, 1100]);
    assert_eq!(tracks[2].1.len(), 3 * RATE as usize);
    let laid = nurvoiced::align::lay_phone_over(tracks, &offsets);
    assert_eq!(laid.len(), 2, "microphone (with the phone on it) and the other side");
    let _ = std::fs::remove_dir_all(rb);
}

/// The iPhone records AAC in M4A; that track loads like the PC's own Opus.
#[tokio::test]
async fn an_m4a_phone_track_from_the_iphone_loads() {
    let rb = dir("phone-m4a");
    let bytes = include_bytes!("../../nurvoice-decode/tests/data/tone-1s.m4a").to_vec();
    let (tracks, offsets) = phone_track(&rb, bytes, "audio/mp4", 500).await;
    assert_eq!(offsets, [0, 0, 500]);
    let n = tracks[2].1.len();
    assert_eq!(n, 16_000);
    assert_eq!(nurvoiced::align::lay_phone_over(tracks, &offsets).len(), 2);
    let _ = std::fs::remove_dir_all(rb);
}

/// A start time no recording can have is not kept.
#[tokio::test]
async fn a_synced_track_with_an_absurd_offset_starts_at_zero() {
    let rb = dir("phone-offset");
    let bytes = include_bytes!("../../nurvoice-decode/tests/data/tone-1s.mp3").to_vec();
    let (tracks, offsets) = phone_track(&rb, bytes, "audio/mpeg", i64::MIN).await;
    assert_eq!(offsets, [0, 0, 0]);
    let laid = nurvoiced::align::lay_phone_over(tracks, &offsets);
    assert_eq!(laid[0].1.len(), 4 * RATE as usize, "no hours of silence");
    let _ = std::fs::remove_dir_all(rb);
}

/// A gespräch of 4 s on the PC that a phone adds `bytes` to by sync, as a
/// track starting at `offset`; answers its tracks and offsets once the
/// audio is in.
async fn phone_track(rb: &Path, bytes: Vec<u8>, mime: &str, offset: i64) -> (Vec<(Source, Vec<f32>)>, Vec<i64>) {
    use nurvoice_proto::endpoints::{DEVICE_HEADER, SYNC, UPLOAD_LENGTH, UPLOAD_OFFSET, blob_path};
    use nurvoice_proto::sync::{BlobHash, BlobRef, SyncResponse, TrackRole, Uid};
    use nurvoice_sync::{MemoryStore, Replica};
    let rb = rb.to_path_buf();
    let host = serve(&rb, Arc::new(FakeDaemon::default()));
    let token = host.tokens().add("iphone", true, None).unwrap();
    let route = TcpRoute::parse(&format!("http://{}", host.reachable().local[0]), None).unwrap();
    let b = open_shared(&rb);
    let room = tone(4.0, 180.0);
    let meeting = b
        .add_recording(Kind::Meeting, 1, &[(Source::Mic { target: None }, room.clone()), (Source::Desktop { sink: None }, vec![0.0; room.len()])])
        .unwrap();
    said(&b, meeting, "[00:00] Ich: Hallo");
    assert_eq!(b.next_queued().unwrap(), None);
    let uid = Uid::parse(&b.row(meeting, false).unwrap().unwrap().uid.unwrap()).unwrap();

    let mut phone = Replica::open(MemoryStore::new()).unwrap();
    let phone_id = phone.device();
    let post = |body: Vec<u8>| {
        let req = Request::post(SYNC)
            .header("authorization", format!("Bearer {token}"))
            .header(DEVICE_HEADER, phone_id.to_string())
            .body(Full::new(Bytes::from(body)))
            .unwrap();
        let route = route.clone();
        async move {
            let resp = route.send(req).await.unwrap();
            assert_eq!(resp.status(), 200);
            serde_json::from_slice::<SyncResponse>(&read_body(resp, 1 << 24).await.unwrap()).unwrap()
        }
    };
    // learn the collection, then add the phone's track to the gespräch
    let first = post(serde_json::to_vec(&phone.sync_request(None, None, None).unwrap()).unwrap()).await;
    let server_have = first.have.clone();
    phone.absorb(first, nurvoice_sync::now_ms()).unwrap();
    assert!(phone.recording(uid).unwrap().is_some());
    let blob = BlobRef { hash: BlobHash::of(&bytes), size: bytes.len() as u64, mime: mime.into() };
    phone.add_track(uid, blob.clone(), TrackRole::Phone, offset, nurvoice_sync::now_ms()).unwrap();
    let resp = post(serde_json::to_vec(&phone.sync_request(Some(&server_have), None, None).unwrap()).unwrap()).await;
    assert_eq!(resp.want_blobs, [blob.hash], "the PC asks for the phone's audio");
    assert_eq!(b.row(meeting, false).unwrap().unwrap().status, nurvoiced::archive::Status::Queued);
    assert_eq!(b.next_queued().unwrap(), None, "it waits for the audio");

    // resumable upload in two pieces
    for (from, to) in [(0, bytes.len() / 2), (bytes.len() / 2, bytes.len())] {
        let req = Request::put(blob_path(&blob.hash))
            .header("authorization", format!("Bearer {token}"))
            .header(UPLOAD_OFFSET, from)
            .header(UPLOAD_LENGTH, bytes.len())
            .body(Full::new(Bytes::copy_from_slice(&bytes[from..to])))
            .unwrap();
        let resp = route.send(req).await.unwrap();
        assert_eq!(resp.status(), 204);
    }
    assert_eq!(b.next_queued().unwrap(), Some(meeting), "with the audio here it is transcribed again");
    let tracks = b.load_tracks(meeting).unwrap();
    assert!(matches!(tracks[2].0, Source::Phone { .. }));
    drop(host);
    (tracks, b.track_offsets(meeting).unwrap())
}

/// A peer knows more ops of the PC's id than its archive (the archive came
/// back from a backup): the PC takes a new id, and from then on `/health`
/// and new pairing tickets name it; the old id stays known, also after a
/// restart, so a phone paired before still finds the node.
#[tokio::test]
async fn after_a_new_device_id_health_and_tickets_name_it() {
    use nurvoice_proto::endpoints::{DEVICE_HEADER, SYNC};
    use nurvoice_proto::sync::{RecordingKind, SyncResponse};
    use nurvoice_sync::{MemoryStore, Replica};
    let rb = dir("rotate");
    let host = serve(&rb, Arc::new(FakeDaemon::default()));
    let old = open_shared(&rb).device();
    assert_eq!(host.node().health().device, Some(old));
    assert!(host.node().health().former_devices.is_empty());

    // what the PC had made before the backup was taken, on the phone
    let mut before = Replica::open_with_device(MemoryStore::new(), old).unwrap();
    for i in 0..3 {
        before.create_recording(RecordingKind::Memo, 1_000 + i, 1, None, 1_000 + i).unwrap();
    }
    let mut phone = Replica::open(MemoryStore::new()).unwrap();
    let (ops, _) = before.ops_since(&Default::default(), None).unwrap();
    phone.receive(ops, nurvoice_sync::now_ms()).unwrap();

    let token = host.tokens().add("iphone", true, None).unwrap();
    let route = TcpRoute::parse(&format!("http://{}", host.reachable().local[0]), None).unwrap();
    let req = Request::post(SYNC)
        .header("authorization", format!("Bearer {token}"))
        .header(DEVICE_HEADER, phone.device().to_string())
        .body(Full::new(Bytes::from(serde_json::to_vec(&phone.sync_request(None, None, None).unwrap()).unwrap())))
        .unwrap();
    let resp = route.send(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    let resp: SyncResponse = serde_json::from_slice(&read_body(resp, 1 << 24).await.unwrap()).unwrap();
    let new = open_shared(&rb).device();
    assert_ne!(new, old, "the PC stamps under a new id");
    assert_eq!(resp.device, new);

    let h = host.node().health();
    assert_eq!((h.device, h.former_devices), (Some(new), vec![old]));
    assert_eq!(host.pair("ipad", true, nurvoiced::node::PAIRING_VALID_DEFAULT).unwrap().0.device, new);
    drop(host);

    let host = serve(&rb, Arc::new(FakeDaemon::default()));
    let h = host.node().health();
    assert_eq!((h.device, h.former_devices), (Some(new), vec![old]), "also after a restart");
    drop(host);
    let _ = std::fs::remove_dir_all(rb);
}

// ------------------------------------------------------------ what leaves

fn uid_of(a: &Archive, id: i64) -> String {
    a.row(id, false).unwrap().unwrap().uid.unwrap()
}

fn memo(a: &Archive, text: &str) -> (i64, String) {
    // each text its own audio: a blob the other side holds is not sent again
    let freq = 200.0 + text.len() as f32 * 7.0;
    let id = a.add_recording(Kind::Memo, 1, &[(Source::Mic { target: None }, tone(0.5, freq))]).unwrap();
    said(a, id, text);
    (id, uid_of(a, id))
}

#[tokio::test]
async fn blacklist_keeps_marked_recordings_back_and_sharing_and_blocking_work_afterwards() {
    use nurvoice_base::ipc::ShareMark;
    let (ra, rb) = (dir("share-a"), dir("share-b"));
    let host = serve(&rb, Arc::new(FakeDaemon::default()));
    let token = host.tokens().add("laptop", true, None).unwrap();
    let b = open_shared(&rb);
    let a = Arc::new(Mutex::new(open_shared(&ra)));
    let (client, peer) = (Client::default(), remote(&host, &token));

    let ((open, open_uid), (private, private_uid)) = {
        let a = a.lock().unwrap();
        (memo(&a, "alle duerfen das"), memo(&a, "nur fuer mich"))
    };
    // marked after the fact, before anything went out
    a.lock().unwrap().set_share(private, Some(ShareMark::Local)).unwrap();
    sync_with(&a, &client, &peer).await.unwrap();
    assert!(by_uid(&b, &open_uid).is_some(), "the unmarked one is offered");
    assert!(by_uid(&b, &private_uid).is_none(), "the marked one is not");
    assert_eq!(b.list(1000).unwrap().len(), 1);

    // later edits of a local recording stay on this device too
    let private_now = {
        let a = a.lock().unwrap();
        let id = a.id_of(nurvoice_proto::sync::Uid::parse(&private_uid).unwrap()).unwrap();
        assert_eq!(id, None, "the row moved to a uid of its own");
        let id = a.list(1000).unwrap().into_iter().find(|r| r.text.as_deref() == Some("nur fuer mich")).unwrap().id;
        a.set_user_title(id, Some("geheim")).unwrap();
        said(&a, id, "noch mehr nur fuer mich");
        assert_eq!(a.share_of(id).unwrap(), (Some(ShareMark::Local), false));
        id
    };
    let r = sync_with(&a, &client, &peer).await.unwrap();
    assert_eq!(r.sent_ops, 0, "nothing of it goes out: {r:?}");
    assert_eq!(b.list(1000).unwrap().len(), 1);

    // shared afterwards: it goes out with its audio and both transcripts
    a.lock().unwrap().set_share(private_now, Some(ShareMark::Shared)).unwrap();
    let r = sync_with(&a, &client, &peer).await.unwrap();
    assert_eq!(r.blobs_up, 1, "{r:?}");
    let shown = {
        let a = a.lock().unwrap();
        uid_of(&a, private_now)
    };
    let got = by_uid(&b, &shown).expect("shared now");
    assert_eq!(got.notes.title.as_deref(), Some("geheim"));
    assert_eq!(b.load_audio(got.id).unwrap().len(), RATE as usize / 2);
    assert_eq!(b.transcripts(got.id).unwrap().len(), 2);

    // blocked again: the others drop it, this device keeps it
    a.lock().unwrap().set_share(private_now, Some(ShareMark::Local)).unwrap();
    sync_with(&a, &client, &peer).await.unwrap();
    assert!(by_uid(&b, &shown).is_none(), "gone at the other device");
    assert_eq!(b.list(1000).unwrap().len(), 1, "the open one stays");
    {
        let a = a.lock().unwrap();
        let mine = a.list(1000).unwrap();
        assert_eq!(mine.len(), 2, "both are still here");
        let kept = mine.iter().find(|r| r.text.as_deref() == Some("noch mehr nur fuer mich")).expect("kept with its text");
        assert_eq!(kept.notes.title.as_deref(), Some("geheim"));
        assert_eq!(a.load_audio(kept.id).unwrap().len(), RATE as usize / 2);
    }
    // a recording of the other device cannot be called back from here
    let (from_b, from_b_uid) = memo(&b, "von B");
    let _ = from_b;
    sync_with(&a, &client, &peer).await.unwrap();
    let a = a.lock().unwrap();
    let id = a.id_of(nurvoice_proto::sync::Uid::parse(&from_b_uid).unwrap()).unwrap().unwrap();
    assert!(a.set_share(id, Some(ShareMark::Local)).is_err());
    let share = a.sharing(id).unwrap().unwrap();
    assert_eq!((share.origin, share.origin_name.as_deref()), (Some(b.device().to_string()), None), "the list does not know it yet");
    assert!(!share.made_here && !share.editable && share.shared == Some(true) && share.override_shared.is_none());
    rusqlite::Connection::open(ra.join("nurvoice.db")).unwrap()
        .execute("INSERT INTO device_list (id, json) VALUES (?1, '{\"body\":{\"name\":\"Folio\"}}')", [b.device().to_string()])
        .unwrap();
    assert_eq!(a.sharing(id).unwrap().unwrap().origin_name.as_deref(), Some("Folio"));
    let shares: Vec<_> = a.list(1000).unwrap().into_iter().map(|r| (r.share.made_here, r.share.shared)).collect();
    assert_eq!(shares.iter().filter(|s| **s == (true, Some(false))).count(), 1, "{shares:?}");
    assert_eq!(shares.iter().filter(|s| **s == (true, Some(true))).count(), 1, "{shares:?}");
    let _ = open;
    drop(a);
    drop(host);
    let _ = std::fs::remove_dir_all(ra);
    let _ = std::fs::remove_dir_all(rb);
}

#[tokio::test]
async fn whitelist_gives_nothing_but_still_receives_everything() {
    use nurvoice_base::ipc::ShareMark;
    let (ra, rb) = (dir("white-a"), dir("white-b"));
    let host = serve(&rb, Arc::new(FakeDaemon::default()));
    let token = host.tokens().add("laptop", true, None).unwrap();
    let b = open_shared(&rb);
    let a = Arc::new(Mutex::new(open_shared(&ra)));
    a.lock().unwrap().set_share_mode(nurvoiced::config::ShareMode::Whitelist);
    let (client, peer) = (Client::default(), remote(&host, &token));

    let (mine, mine_uid) = memo(&a.lock().unwrap(), "bleibt hier");
    let (_, home_uid) = memo(&b, "vom Heim-PC");
    let r = sync_with(&a, &client, &peer).await.unwrap();
    assert_eq!(r.sent_ops, 0, "a device on the whitelist gives nothing: {r:?}");
    assert!(by_uid(&a.lock().unwrap(), &home_uid).is_some(), "but it receives all of the other");
    assert!(by_uid(&b, &mine_uid).is_none());

    // a repeated round neither loops nor leaks
    let r = sync_with(&a, &client, &peer).await.unwrap();
    assert_eq!((r.sent_ops, r.blobs_up), (0, 0), "{r:?}");

    // freed: it goes out; held back again: it is removed there
    a.lock().unwrap().set_share(mine, Some(ShareMark::Shared)).unwrap();
    sync_with(&a, &client, &peer).await.unwrap();
    let now_uid = uid_of(&a.lock().unwrap(), mine);
    assert!(by_uid(&b, &now_uid).is_some());
    a.lock().unwrap().set_share(mine, None).unwrap();
    sync_with(&a, &client, &peer).await.unwrap();
    assert!(by_uid(&b, &now_uid).is_none(), "the default of a whitelist is to keep it");
    assert!(a.lock().unwrap().list(1000).unwrap().iter().any(|r| r.text.as_deref() == Some("bleibt hier")));
    drop(host);
    let _ = std::fs::remove_dir_all(ra);
    let _ = std::fs::remove_dir_all(rb);
}
