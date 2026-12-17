//! The client against a local fake of the OpenAI-compatible interface.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nurvoice_processor::{Client, Error, Provider, Request, Settings};

struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
    delay: Duration,
}

fn reply(status: u16, body: &str) -> Reply {
    Reply { status, headers: Vec::new(), body: body.into(), delay: Duration::ZERO }
}

#[derive(Debug)]
struct Seen {
    request_line: String,
    headers: String,
    body: Vec<u8>,
}

struct Fake {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Fake {
    fn start(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { return };
                let (log, queue) = (log.clone(), queue.clone());
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let head_end = loop {
                        let n = s.read(&mut chunk).unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let len: usize = head
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                        .unwrap_or(0);
                    while buf.len() < head_end + len {
                        let n = s.read(&mut chunk).unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let mut lines = head.lines();
                    log.lock().unwrap().push(Seen {
                        request_line: lines.next().unwrap_or_default().to_string(),
                        headers: lines.collect::<Vec<_>>().join("\n"),
                        body: buf[head_end..].to_vec(),
                    });
                    let r = queue.lock().unwrap().pop_front().unwrap_or_else(|| reply(500, "no more replies"));
                    std::thread::sleep(r.delay);
                    let mut out = format!(
                        "HTTP/1.1 {} X\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n",
                        r.status,
                        r.body.len()
                    );
                    for (k, v) in &r.headers {
                        out.push_str(&format!("{k}: {v}\r\n"));
                    }
                    out.push_str("\r\n");
                    let _ = s.write_all(out.as_bytes());
                    let _ = s.write_all(r.body.as_bytes());
                });
            }
        });
        Fake { addr, seen }
    }

    fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn settings(&self, key_file: Option<&std::path::Path>) -> Settings {
        Settings {
            provider: Provider::OpenAiCompatible,
            endpoint: format!("http://{}", self.addr),
            model: "whisper-large-v3-turbo".into(),
            api_key_file: key_file.map(Into::into),
            timeout_secs: 5,
        }
    }
}

fn call(c: &Client) -> Result<nurvoice_processor::Transcript, Error> {
    c.transcribe(&Request {
        audio: b"OggS-pretend-audio",
        file_name: "rec.ogg",
        content_type: "audio/ogg",
        language: Some("de"),
        prompt: None,
    })
}

fn key_file(dir: &tempfile_dir::Dir, text: &str) -> std::path::PathBuf {
    let p = dir.0.join("key");
    std::fs::write(&p, text).unwrap();
    p
}

/// A scratch directory without another dependency.
mod tempfile_dir {
    pub struct Dir(pub std::path::PathBuf);
    impl Dir {
        pub fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("nurvoice-processor-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Dir(p)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

const GOOD: &str = r#"{"task":"transcribe","language":"german","duration":12.25,"text":" Guten Morgen.",
    "segments":[{"id":0,"start":0.0,"end":2.5,"text":" Guten Morgen."}]}"#;

#[test]
fn a_transcript_comes_back_with_its_segments() {
    let dir = tempfile_dir::Dir::new("ok");
    let fake = Fake::start(vec![reply(200, GOOD)]);
    let key = key_file(&dir, "gsk_secret\n");
    let c = Client::new(&fake.settings(Some(&key))).unwrap();
    let t = call(&c).unwrap();
    assert_eq!(t.text, "Guten Morgen.");
    assert_eq!((t.duration, t.language.as_deref()), (Some(12.25), Some("german")));
    assert_eq!(t.segments.len(), 1);
    assert_eq!(t.segments[0].end, 2.5);

    let seen = fake.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].request_line, "POST /v1/audio/transcriptions HTTP/1.1");
    let headers = seen[0].headers.to_ascii_lowercase();
    assert!(headers.contains("authorization: bearer gsk_secret"), "{headers}");
    assert!(headers.contains("content-type: multipart/form-data; boundary="), "{headers}");
    let body = String::from_utf8_lossy(&seen[0].body);
    for want in [
        "name=\"model\"\r\n\r\nwhisper-large-v3-turbo",
        "name=\"response_format\"\r\n\r\nverbose_json",
        "name=\"language\"\r\n\r\nde",
        "filename=\"rec.ogg\"",
        "OggS-pretend-audio",
    ] {
        assert!(body.contains(want), "{want}\n{body}");
    }
}

#[test]
fn without_a_key_file_no_authorization_is_sent_and_a_rotated_key_is_read_again() {
    let dir = tempfile_dir::Dir::new("rotate");
    let fake = Fake::start(vec![reply(200, GOOD), reply(200, GOOD), reply(200, GOOD)]);
    call(&Client::new(&fake.settings(None)).unwrap()).unwrap();
    let key = key_file(&dir, "old");
    let c = Client::new(&fake.settings(Some(&key))).unwrap();
    call(&c).unwrap();
    std::fs::write(&key, "new").unwrap();
    call(&c).unwrap();
    let seen = fake.seen.lock().unwrap();
    let auth = |i: usize| seen[i].headers.to_ascii_lowercase().contains("authorization");
    assert!(!auth(0));
    assert!(seen[1].headers.to_ascii_lowercase().contains("bearer old"));
    assert!(seen[2].headers.to_ascii_lowercase().contains("bearer new"));
}

#[test]
fn a_refused_key_is_final_and_asked_once() {
    let dir = tempfile_dir::Dir::new("401");
    for status in [401, 403] {
        let fake = Fake::start(vec![reply(status, r#"{"error":{"message":"Invalid API Key"}}"#)]);
        let key = key_file(&dir, "gsk_bad");
        let e = call(&Client::new(&fake.settings(Some(&key))).unwrap()).unwrap_err();
        assert_eq!(e, Error::Unauthorized { status });
        assert!(!e.to_string().contains("gsk_"), "{e}");
        assert_eq!(fake.requests(), 1, "no retry");
    }
}

#[test]
fn a_busy_processor_says_when_to_come_back() {
    let with_retry = |s: u16, v: &str| Reply { headers: vec![("Retry-After", v.into())], ..reply(s, "{}") };
    let fake = Fake::start(vec![
        with_retry(429, "17"),
        reply(429, "{}"),
        with_retry(429, "99999999"),
        with_retry(503, "5"),
        reply(500, "boom"),
        with_retry(429, "Wed, 21 Oct 2026 07:28:00 GMT"),
        with_retry(429, "0"),
    ]);
    let c = Client::new(&fake.settings(None)).unwrap();
    let busy = |after: u64, status: u16| Error::Busy { retry_after_s: after, status: Some(status) };
    assert_eq!(call(&c).unwrap_err(), busy(17, 429));
    assert_eq!(call(&c).unwrap_err(), busy(nurvoice_processor::DEFAULT_RETRY_S, 429));
    assert_eq!(call(&c).unwrap_err(), busy(nurvoice_processor::MAX_RETRY_S, 429));
    assert_eq!(call(&c).unwrap_err(), busy(5, 503));
    assert_eq!(call(&c).unwrap_err(), busy(nurvoice_processor::DEFAULT_RETRY_S, 500));
    assert_eq!(call(&c).unwrap_err(), busy(nurvoice_processor::DEFAULT_RETRY_S, 429), "a date is not read");
    assert_eq!(call(&c).unwrap_err(), busy(1, 429));
    assert_eq!(fake.requests(), 7, "each call asked once: the caller decides about waiting");
}

#[test]
fn other_client_errors_are_final_and_not_retried() {
    for status in [400, 404, 413, 422] {
        let fake = Fake::start(vec![reply(status, r#"{"error":{"message":"bad file"}}"#)]);
        let e = call(&Client::new(&fake.settings(None)).unwrap()).unwrap_err();
        assert_eq!(e, Error::Rejected { status });
        assert_eq!(fake.requests(), 1);
    }
}

#[test]
fn a_slow_processor_times_out_as_busy() {
    let fake = Fake::start(vec![Reply { delay: Duration::from_secs(4), ..reply(200, GOOD) }]);
    let s = Settings { timeout_secs: 1, ..fake.settings(None) };
    let started = std::time::Instant::now();
    let e = call(&Client::new(&s).unwrap()).unwrap_err();
    assert_eq!(e, Error::Busy { retry_after_s: nurvoice_processor::DEFAULT_RETRY_S, status: None });
    assert!(started.elapsed() < Duration::from_secs(4), "gave up at the timeout");
}

#[test]
fn a_refused_connection_is_busy_not_a_panic() {
    let addr = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let s = Settings { endpoint: format!("http://{addr}"), ..Fake::start(vec![]).settings(None) };
    assert!(matches!(call(&Client::new(&s).unwrap()), Err(Error::Busy { status: None, .. })));
}

#[test]
fn a_redirect_is_not_followed() {
    let target = Fake::start(vec![reply(200, GOOD)]);
    let moved = Reply {
        headers: vec![("Location", format!("http://{}/elsewhere", target.addr))],
        ..reply(302, "")
    };
    let fake = Fake::start(vec![moved]);
    let e = call(&Client::new(&fake.settings(None)).unwrap()).unwrap_err();
    assert_eq!(e, Error::Rejected { status: 302 });
    assert_eq!(target.requests(), 0, "the audio went to the configured address only");
}

#[test]
fn an_answer_that_is_no_transcript_and_a_missing_key_are_told_apart() {
    let fake = Fake::start(vec![reply(200, "<html>captive portal</html>"), reply(200, r#"{"nope":1}"#)]);
    let c = Client::new(&fake.settings(None)).unwrap();
    assert_eq!(call(&c).unwrap_err(), Error::BadAnswer);
    assert_eq!(call(&c).unwrap_err(), Error::BadAnswer);
    let missing = Settings { api_key_file: Some("/nonexistent/nurvoice-key".into()), ..fake.settings(None) };
    let e = call(&Client::new(&missing).unwrap()).unwrap_err();
    assert!(matches!(e, Error::Setup(_)), "{e:?}");
    assert_eq!(fake.requests(), 2, "nothing is sent without the key");
}
