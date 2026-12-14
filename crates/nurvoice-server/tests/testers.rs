//! A worker that takes testers, as `deploy/review` runs it: the real
//! server from a configuration file with one client of `[[tokens]]`, the
//! `nurvoice-server tester` commands of the real binary, and the protocol
//! stub of nurvoice-asr as the engine. Everything on 127.0.0.1, no relay.
#![cfg(feature = "opus")]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, Once};
use std::time::Duration;

use bytes::Bytes;
use common::*;
use http_body_util::Full;
use nurvoice_net::client::TcpRoute;
use nurvoice_node::NetHandler;
use nurvoice_proto::api::{ErrorCode, Job, JobClass, JobState};
use nurvoice_proto::pairing::PairingTicket;
use nurvoice_proto::sync::BlobHash;
use nurvoice_server::app::{self, Server};
use nurvoice_server::config::Config;
use tokio::net::TcpListener;

/// The one client the review deployment has besides its testers.
const REVIEW: &str = "review-token-of-the-app-review";
/// One of the operator's own devices, to see that it keeps its rights.
const DESK: &str = "desk-token-of-the-operator";

/// Every log record of this test process, at the most talkative level.
struct Capture(Mutex<Vec<String>>);

static LOG: Capture = Capture(Mutex::new(Vec::new()));

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &log::Record) {
        self.0
            .lock()
            .unwrap()
            .push(format!("{} {}", record.target(), record.args()));
    }
    fn flush(&self) {}
}

fn capture_logs() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        log::set_logger(&LOG).unwrap();
        log::set_max_level(log::LevelFilter::Trace);
    });
}

/// No record names what was said or a secret. The stub's transcripts all
/// start with "stub:".
fn assert_logs_hold_no_content(secrets: &[&str]) {
    let log = LOG.0.lock().unwrap();
    assert!(log.iter().any(|l| l.contains("timeline job=")), "the log was captured");
    for line in log.iter() {
        assert!(!line.contains("stub:"), "a transcript in the log: {line}");
        for s in secrets {
            assert!(!line.contains(s), "a token in the log: {line}");
        }
    }
}

fn wav(seconds: f32) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 16_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::new(&mut out, spec).unwrap();
    for i in 0..(seconds * 16_000.0) as usize {
        w.write_sample(((i as f32 * 0.03).sin() * 3000.0) as i16)
            .unwrap();
    }
    w.finalize().unwrap();
    out.into_inner()
}

/// Silence as Ogg/Opus: minutes of audio in a small upload.
fn opus(seconds: f32) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("silence.opus");
    nurvoice_base::opusfile::write(&path, &vec![0.0; (seconds * 16_000.0) as usize]).unwrap();
    std::fs::read(&path).unwrap()
}

struct Review {
    dir: tempfile::TempDir,
    config: PathBuf,
    server: Server,
    route: TcpRoute,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Drop for Review {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// What `tester add` printed: the token of the ticket.
struct Added {
    token: String,
    ticket: PairingTicket,
}

impl Review {
    /// The server of `deploy/review` in small: role worker, the client
    /// `appreview` by its hash only, testers with tight limits.
    async fn start() -> Self {
        capture_logs();
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("server.toml");
        let text = format!(
            r#"
name = "Review"
data_dir = "{data}"
roles = ["worker"]

[listen]
http = "127.0.0.1:0"

[[tokens]]
client = "appreview"
token_sha256 = "{review}"
own = false
register_push = true

[[tokens]]
client = "desk"
token_sha256 = "{desk}"

[testers]
max_active_jobs = 2
max_upload_mb = 1
max_audio_minutes_per_day = 3
keep_finished_secs = 60

[worker]
asr = "{asr}"
model = "/nowhere/model.bin"
ffmpeg = ""
unload_after_secs = 60
"#,
            data = dir.path().join("data").display(),
            review = BlobHash::of(REVIEW.as_bytes()),
            desk = BlobHash::of(DESK.as_bytes()),
            asr = env!("CARGO_BIN_EXE_server-asr-stub"),
        );
        std::fs::write(&config, text).unwrap();
        let mut cfg = Config::load(&config).unwrap();
        // shorter than a configuration file may say, so the test need not
        // wait a minute for a result to go
        cfg.testers.keep_finished_secs = 1;
        let server = app::build(&cfg, None).unwrap();
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let route = TcpRoute::parse(&format!("http://{}", l.local_addr().unwrap()), None).unwrap();
        let task = tokio::spawn(nurvoice_net::server::serve_tcp(
            l,
            NetHandler::for_router(server.app.clone()),
        ));
        Review {
            dir,
            config,
            server,
            route,
            task,
        }
    }

    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    /// `nurvoice-server --config <file> tester <args>` with the real binary.
    fn tester(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_nurvoice-server"))
            .arg("--config")
            .arg(&self.config)
            .arg("tester")
            .args(args)
            .output()
            .unwrap()
    }

    fn add(&self, name: &str) -> Added {
        let out = self.tester(&["add", name]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        added(&String::from_utf8(out.stdout).unwrap())
    }

    /// Every file the server and the commands wrote, and the configuration.
    fn files(&self) -> Vec<(PathBuf, Vec<u8>)> {
        fn walk(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, out);
                } else {
                    out.push((p.clone(), std::fs::read(&p).unwrap()));
                }
            }
        }
        let mut out = Vec::new();
        walk(self.dir.path(), &mut out);
        out
    }
}

/// Reads the ticket out of what `tester add` wrote for the operator.
fn added(text: &str) -> Added {
    let field = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .unwrap_or_else(|| panic!("no {key:?} in {text}"))
            .trim()
            .to_string()
    };
    let (link, code) = (field("link:"), field("code:"));
    assert!(link.starts_with("NURVOICE://PAIR/NV1"), "{link}");
    assert!(code.starts_with("NV1"), "{code}");
    let ticket = PairingTicket::decode(&link).unwrap();
    assert_eq!(ticket, PairingTicket::decode(&code).unwrap());
    Added {
        token: ticket.token.clone(),
        ticket,
    }
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

async fn job_of(route: &TcpRoute, token: &str, id: &str, wait: u32) -> Reply {
    get(route, &format!("/v1/jobs/{id}/result?wait={wait}"), Some(token)).await
}

async fn cancel(route: &TcpRoute, token: &str, job: &Job) {
    let r = send(
        route,
        request("DELETE", &format!("/v1/jobs/{}", job.id), Some(token))
            .body(Full::new(Bytes::new()))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text());
}

const TEXT: &[(&str, &str)] = &[("response_format", "text")];
const ASYNC: &[(&str, &str)] = &[("async", "true")];
/// The stub transcribes this until it is cancelled.
const HELD: &[(&str, &str)] = &[("async", "true"), ("prompt", "hold")];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_testers_transcribe_side_by_side_within_their_limits() {
    let r = Review::start().await;
    let route = &r.route;

    // the server runs already: testers are added beside it
    let qr = r.dir.path().join("alex.png");
    // a link someone left at that place is replaced, not written through
    let elsewhere = r.dir.path().join("elsewhere");
    std::fs::write(&elsewhere, "untouched").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&elsewhere, &qr).unwrap();
    let out = r.tester(&["add", "alex", "--qr", qr.to_str().unwrap()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let alex = added(&String::from_utf8(out.stdout).unwrap());
    let png = std::fs::read(&qr).unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::symlink_metadata(&qr).unwrap();
        assert!(meta.is_file(), "the link is gone");
        assert_eq!(meta.permissions().mode() & 0o077, 0, "the picture holds the token");
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "untouched");
    }
    // the picture on stdout, the text for the operator on stderr
    let out = r.tester(&["add", "sam", "--qr", "-"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.stdout.starts_with(b"\x89PNG\r\n\x1a\n"));
    let sam = added(&String::from_utf8(out.stderr).unwrap());

    // the ticket leads to this server and carries a token of its own
    assert_eq!(alex.ticket.device, r.server.device);
    assert_eq!(alex.ticket.name, "Review");
    assert_ne!(alex.token, sam.token);
    // nothing on disk holds a token: only the ticket did
    for (path, bytes) in r.files() {
        if path == qr {
            continue;
        }
        assert!(!contains(&bytes, "PNG"), "a picture in {}", path.display());
        for token in [&alex.token, &sam.token, &REVIEW.to_string()] {
            assert!(!contains(&bytes, token), "a token in {}", path.display());
        }
    }
    let table = std::fs::read_to_string(r.data().join("testers.toml")).unwrap();
    assert!(table.contains(&BlobHash::of(alex.token.as_bytes()).to_string()), "{table}");
    let (alex, sam) = (alex.token, sam.token);

    // both at once, each gets its own text
    let (a_audio, s_audio) = (wav(1.0), wav(0.5));
    let (a, s) = tokio::join!(
        upload(route, Some(&alex), TEXT, &a_audio),
        upload(route, Some(&sam), TEXT, &s_audio),
    );
    assert_eq!((a.status.as_u16(), a.text().as_str()), (200, "stub: 16000 samples\n"));
    assert_eq!((s.status.as_u16(), s.text().as_str()), (200, "stub: 8000 samples\n"));

    // as the app sends it: a job, fetched with a long poll, seen by its
    // owner alone
    let (a_audio, s_audio) = (wav(0.25), wav(0.125));
    let (a, s) = tokio::join!(
        upload(route, Some(&alex), ASYNC, &a_audio),
        upload(route, Some(&sam), ASYNC, &s_audio),
    );
    assert_eq!((a.status.as_u16(), s.status.as_u16()), (202, 202));
    let a_job: Job = serde_json::from_slice(&a.body).unwrap();
    let s_job: Job = serde_json::from_slice(&s.body).unwrap();
    let a_done = job_of(route, &alex, &a_job.id.to_string(), 10).await.json();
    let s_done = job_of(route, &sam, &s_job.id.to_string(), 10).await.json();
    assert_eq!(a_done["result"]["text"], "stub: 4000 samples");
    assert_eq!(s_done["result"]["text"], "stub: 2000 samples");
    assert_eq!(job_of(route, &sam, &a_job.id.to_string(), 0).await.status, 404);
    assert_eq!(job_of(route, &alex, &s_job.id.to_string(), 0).await.status, 404);

    // upload size: a megabyte for a tester, the node's limit for appreview
    let large = wav(47.0);
    assert!(large.len() > 1 << 20);
    let refused = upload(route, Some(&alex), TEXT, &large).await;
    assert_eq!(refused.status, 413, "{}", refused.text());
    assert_eq!(refused.json()["error"]["code"], "payload_too_large");
    assert_eq!(
        refused.json()["error"]["message"],
        "upload too large: this client may send up to 1 MB"
    );
    assert_eq!(upload(route, Some(REVIEW), TEXT, &large).await.status, 200);

    // jobs at once: two per tester, the third is asked to come back
    let short = wav(0.1);
    let held: Job = serde_json::from_slice(&upload(route, Some(&alex), HELD, &short).await.body).unwrap();
    until("alex's job runs", || {
        r.server.node.job(&held.id).is_ok_and(|j| j.state == JobState::Running)
    })
    .await;
    let queued: Job = serde_json::from_slice(&upload(route, Some(&alex), HELD, &short).await.body).unwrap();
    let third = upload(route, Some(&alex), ASYNC, &short).await;
    assert_eq!(third.status, 503, "{}", third.text());
    assert_eq!(third.json()["error"]["code"], "busy");
    assert!(third.headers.contains_key("retry-after"));
    // the other tester is taken meanwhile and gets its turn
    let s = upload(route, Some(&sam), ASYNC, &short).await;
    assert_eq!(s.status, 202, "{}", s.text());
    let waiting: Job = serde_json::from_slice(&s.body).unwrap();
    cancel(route, &alex, &held).await;
    cancel(route, &alex, &queued).await;
    let done = job_of(route, &sam, &waiting.id.to_string(), 10).await.json();
    assert_eq!(done["state"], "done", "{done}");

    // audio per day: three minutes. Alex has 1.35 s so far: the job that
    // was cancelled while it ran counts, the one cancelled in the queue
    // never reached the engine.
    let half = wav(30.0);
    assert!(half.len() < 1 << 20);
    assert_eq!(upload(route, Some(&alex), TEXT, &half).await.status, 200);
    // a recording longer than the rest of the day, small as an upload: it
    // is refused with the limit's words, and the attempt counts as a minute
    let long = opus(300.0);
    assert!(long.len() < 1 << 20, "{} bytes", long.len());
    let over = upload(route, Some(&alex), TEXT, &long).await;
    assert_eq!(over.status, 429, "{}", over.text());
    assert_eq!(over.json()["error"]["code"], "rate_limited");
    assert!(over.headers.contains_key("retry-after"));
    // what still fits is taken: 91.35 s are counted now
    assert_eq!(upload(route, Some(&alex), TEXT, &wav(20.0)).await.status, 200);
    assert_eq!(upload(route, Some(&alex), TEXT, &half).await.status, 200);
    assert_eq!(upload(route, Some(&alex), TEXT, &half).await.status, 200);
    // as the app sees it: the job is there and ends as failed, with words
    let over = upload(route, Some(&alex), ASYNC, &wav(20.0)).await;
    assert_eq!(over.status, 202, "{}", over.text());
    let over: Job = serde_json::from_slice(&over.body).unwrap();
    let failed: Job =
        serde_json::from_slice(&job_of(route, &alex, &over.id.to_string(), 10).await.body).unwrap();
    assert_eq!(failed.state, JobState::Failed);
    let error = failed.error.unwrap();
    assert_eq!(error.code, ErrorCode::RateLimited);
    assert!(error.message.contains("3 min per day"), "{}", error.message);
    // that attempt used the day up: the next upload ends when it arrives
    let late = upload(route, Some(&alex), ASYNC, &short).await;
    assert_eq!(late.status, 202, "{}", late.text());
    let late: Job = serde_json::from_slice(&late.body).unwrap();
    assert_eq!(late.state, JobState::Failed);
    // the day is each tester's own, and appreview has no such limit
    assert_eq!(upload(route, Some(&sam), TEXT, &half).await.status, 200);
    for _ in 0..3 {
        assert_eq!(upload(route, Some(REVIEW), TEXT, &half).await.status, 200);
    }
    assert_eq!(upload(route, Some(REVIEW), TEXT, &long).await.status, 200);
    // the count on disk (written beside the requests): client ids and
    // milliseconds
    let on_disk = || -> Option<serde_json::Value> {
        serde_json::from_slice(&std::fs::read(r.data().join("usage.json")).ok()?).ok()
    };
    let alexs = |usage: &serde_json::Value| -> Option<u64> {
        let (_, spent) = usage.as_object()?.iter().find(|(k, _)| k.starts_with("alex."))?;
        spent["ms"].as_u64()
    };
    until("alex's day is on disk", || {
        on_disk().is_some_and(|u| alexs(&u) == Some(180_000))
    })
    .await;
    assert_eq!(on_disk().unwrap().as_object().unwrap().len(), 2);

    // retention: a tester's results go soon after the job ended (here 1 s)
    let last: Job = serde_json::from_slice(&upload(route, Some(&sam), ASYNC, &short).await.body).unwrap();
    let kept: Job = serde_json::from_slice(&upload(route, Some(REVIEW), ASYNC, &short).await.body).unwrap();
    let fetched = job_of(route, &sam, &last.id.to_string(), 10).await.json();
    assert_eq!(fetched["result"]["text"], "stub: 1600 samples");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(job_of(route, &sam, &last.id.to_string(), 0).await.status, 404);
    let mine = get(route, "/v1/jobs", Some(&sam)).await.json();
    assert_eq!(mine, serde_json::json!([]), "none of sam's results is kept");
    assert_eq!(job_of(route, REVIEW, &kept.id.to_string(), 10).await.json()["state"], "done");

    assert_logs_hold_no_content(&[&alex, &sam, REVIEW]);
    for (path, bytes) in r.files() {
        assert!(!contains(&bytes, "stub:"), "a transcript in {}", path.display());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revoked_tester_is_out_and_the_others_stay() {
    let r = Review::start().await;
    let route = &r.route;
    let (alex, sam) = (r.add("alex").token, r.add("sam").token);
    let short = wav(0.1);

    // alex holds the engine, sam waits behind
    let held: Job = serde_json::from_slice(&upload(route, Some(&alex), HELD, &short).await.body).unwrap();
    until("alex's job runs", || {
        r.server.node.job(&held.id).is_ok_and(|j| j.state == JobState::Running)
    })
    .await;
    let waiting: Job = serde_json::from_slice(&upload(route, Some(&sam), ASYNC, &short).await.body).unwrap();

    let out = r.tester(&["revoke", "alex"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("tester alex revoked"));
    assert!(!r.tester(&["revoke", "alex"]).status.success(), "not twice");

    // no restart and no signal: the next request finds alex gone
    let refused = get(route, "/v1/jobs", Some(&alex)).await;
    assert_eq!(refused.status, 401, "{}", refused.text());
    assert_eq!(refused.json()["error"]["code"], "invalid_token");
    assert!(r.server.node.job(&held.id).is_err(), "its job is gone");
    // and its place goes to who waited
    let done = job_of(route, &sam, &waiting.id.to_string(), 10).await.json();
    assert_eq!(done["result"]["text"], "stub: 1600 samples");
    assert_eq!(upload(route, Some(REVIEW), TEXT, &short).await.status, 200);

    let list = String::from_utf8(r.tester(&["list"]).stdout).unwrap();
    assert!(list.contains("sam\t") && !list.contains("alex"), "{list}");

    // the name again is another client: a new token, nothing inherited
    let alex2 = r.add("alex").token;
    assert_ne!(alex2, alex);
    assert_eq!(get(route, "/v1/jobs", Some(&alex)).await.status, 401);
    assert_eq!(get(route, "/v1/jobs", Some(&alex2)).await.json(), serde_json::json!([]));
    assert_eq!(upload(route, Some(&alex2), TEXT, &short).await.status, 200);

    // on SIGHUP the server looks by itself: sam's running job ends without
    // any request coming in
    let held: Job = serde_json::from_slice(&upload(route, Some(&sam), HELD, &short).await.body).unwrap();
    until("sam's job runs", || {
        r.server.node.job(&held.id).is_ok_and(|j| j.state == JobState::Running)
    })
    .await;
    assert!(r.tester(&["revoke", "sam"]).status.success());
    r.server.tokens.refresh();
    assert!(r.server.node.job(&held.id).is_err());
    assert_eq!(get(route, "/v1/jobs", Some(&sam)).await.status, 401);
    assert_eq!(upload(route, Some(&alex2), TEXT, &short).await.status, 200);
    assert_eq!(upload(route, Some(REVIEW), TEXT, &short).await.status, 200);

    // the configuration file was never written to
    let config = std::fs::read_to_string(&r.config).unwrap();
    assert!(config.contains("client = \"appreview\"") && !config.contains("alex"));
    assert_logs_hold_no_content(&[&alex, &alex2, &sam, REVIEW]);
}

async fn put_push(route: &TcpRoute, token: &str) -> Reply {
    let body = serde_json::json!({"targets": [{"via": "connect", "handle": "HANDLE"}]});
    send(
        route,
        request("PUT", nurvoice_proto::endpoints::PUSH, Some(token))
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body.to_string())))
            .unwrap(),
    )
    .await
}

async fn post_sync(route: &TcpRoute, token: &str) -> Reply {
    send(
        route,
        request("POST", nurvoice_proto::endpoints::SYNC, Some(token))
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from_static(b"{}")))
            .unwrap(),
    )
    .await
}

/// Testers and Apple's reviewer are strangers to the operator: foreign
/// clients. What the app needs works (transcription, push registration),
/// what belongs to the owner's devices does not, and an own client of
/// `[[tokens]]` keeps all of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn testers_and_the_reviewer_are_foreign_clients() {
    let r = Review::start().await;
    let route = &r.route;
    let alex = r.add("alex").token;
    let short = wav(0.1);

    // the app registers where its pushes go
    for token in [alex.as_str(), REVIEW, DESK] {
        let p = put_push(route, token).await;
        assert_eq!(p.status, 204, "{token}: {}", p.text());
    }
    let book = std::fs::read_to_string(r.data().join("push.json")).unwrap();
    assert!(book.contains("\"alex.") && book.contains("appreview"), "{book}");

    // what the app sends: urgent, its own source tag. A guest's job runs in
    // the lowest class under its client id, and shows no timeline.
    let fields: &[(&str, &str)] = &[("async", "true"), ("priority", "urgent"), ("source", "ios")];
    let mut ids = Vec::new();
    for token in [alex.as_str(), REVIEW, DESK] {
        let a = upload(route, Some(token), fields, &short).await;
        assert_eq!(a.status, 202, "{token}: {}", a.text());
        let job: Job = serde_json::from_slice(&a.body).unwrap();
        let done: Job =
            serde_json::from_slice(&job_of(route, token, &job.id.to_string(), 10).await.body).unwrap();
        assert_eq!(done.state, JobState::Done, "{token}");
        ids.push(done);
    }
    let (a, review, desk) = (&ids[0], &ids[1], &ids[2]);
    assert_eq!(a.class, JobClass::Foreign);
    assert!(a.source.as_deref().is_some_and(|s| s.starts_with("alex.")), "{:?}", a.source);
    assert!(a.timeline.is_empty(), "a guest sees no timeline");
    assert!(a.gpu_wait_reason.is_none());
    assert_eq!(review.class, JobClass::Foreign);
    assert_eq!(review.source.as_deref(), Some("appreview"));
    assert!(review.timeline.is_empty());
    // the owner's device: unchanged
    assert_eq!(desk.class, JobClass::Urgent);
    assert_eq!(desk.source.as_deref(), Some("ios"));
    assert!(!desk.timeline.is_empty(), "the owner sees the stations");

    // what only the owner's devices may: sync, blobs, a transcript on a
    // recording of the archive, archiving
    let uid = "0190a5a8-0000-7000-8000-000000000001";
    for token in [alex.as_str(), REVIEW] {
        let s = post_sync(route, token).await;
        assert_eq!(s.status, 403, "{token}: {}", s.text());
        let hash = BlobHash::of(b"some audio");
        let b = get(route, &nurvoice_proto::endpoints::blob_path(&hash), Some(token)).await;
        assert_eq!(b.status, 403, "{token}: {}", b.text());
        let rec = upload(route, Some(token), &[("recording", uid)], &short).await;
        assert_eq!(rec.status, 403, "{token}: {}", rec.text());
        assert_eq!(rec.json()["error"]["param"], "recording");
        let arc = upload(route, Some(token), &[("archive", "true")], &short).await;
        assert_eq!(arc.status, 403, "{token}: {}", arc.text());
        assert_eq!(arc.json()["error"]["param"], "archive");
    }
    // the owner's device is not refused for being foreign: this worker has
    // no archive, so sync is simply not here
    assert_eq!(post_sync(route, DESK).await.status, 404);
}

/// Two commands at once each read the table, change it and write it. With
/// the lock none of them writes over what another just wrote: no `add` is
/// lost, and no `add` brings back whom a `revoke` took out meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commands_at_once_do_not_undo_each_other() {
    let r = Review::start().await;
    r.add("gone");
    let config = r.config.clone();
    let run = move |args: Vec<String>| {
        let config = config.clone();
        std::thread::spawn(move || {
            Command::new(env!("CARGO_BIN_EXE_nurvoice-server"))
                .arg("--config")
                .arg(&config)
                .arg("tester")
                .args(&args)
                .output()
                .unwrap()
        })
    };
    let mut running: Vec<_> = (0..8)
        .map(|i| run(vec!["add".into(), format!("tester{i}")]))
        .collect();
    running.insert(4, run(vec!["revoke".into(), "gone".into()]));
    for c in running {
        let out = c.join().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    let table = nurvoice_server::testers::TesterTable::load(&r.data().join("testers.toml")).unwrap();
    let mut names: Vec<&str> = table.testers().iter().map(|t| t.name.as_str()).collect();
    names.sort_unstable();
    let expected: Vec<String> = (0..8).map(|i| format!("tester{i}")).collect();
    assert_eq!(names, expected);
    assert_eq!(table.revoked().len(), 1);
}

/// A router would hand a tester's jobs to other nodes without this
/// server's limits, and a guest has no business next to an archive or a
/// cache, so such a server takes none: not by the command, and not from a
/// table that is there anyway.
#[tokio::test]
async fn only_a_server_that_is_a_worker_and_nothing_else_takes_testers() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    for roles in ["\"cache\"", "\"worker\", \"cache\"", "\"worker\", \"collection\""] {
        let config = dir.path().join("server.toml");
        std::fs::write(
            &config,
            format!(
                "data_dir = \"{}\"\nroles = [{roles}]\n[listen]\nhttp = \"127.0.0.1:0\"\n\
                 [worker]\nasr = \"{}\"\nmodel = \"/nowhere/model.bin\"\n",
                data.display(),
                env!("CARGO_BIN_EXE_server-asr-stub"),
            ),
        )
        .unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_nurvoice-server"))
            .arg("--config")
            .arg(&config)
            .args(["tester", "add", "alex"])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{roles}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("one role is worker"), "{roles}");
        assert!(!data.join("testers.toml").exists(), "{roles}");
    }

    // a table left from when the server was a worker only
    let mut table = nurvoice_server::testers::TesterTable::load(&data.join("testers.toml")).unwrap();
    let token = table.add("alex", &[], 1).unwrap();
    table.save(1).unwrap();
    let cfg = Config::load(&dir.path().join("server.toml")).unwrap();
    let server = app::build(&cfg, None).unwrap();
    use nurvoice_node::TokenStore;
    assert!(server.tokens.authenticate(&token).is_none());
}
