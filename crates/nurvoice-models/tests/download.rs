//! Downloads against a small HTTP server inside the test, no internet. It
//! answers `/{repo}/resolve/{rev}/{file}` with a relative redirect to
//! `/cdn/{file}` (like Hugging Face), serves byte ranges there and can cut a
//! connection after a number of bytes.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nurvoice_models::{Catalog, Downloader, Engine, Error, FileSpec, Model, State};
use sha2::Digest;

#[derive(Default)]
struct Shared {
    files: HashMap<String, Vec<u8>>,
    /// file -> bytes after which the next response for it is cut off
    cut: HashMap<String, usize>,
    /// file -> how many more responses for it are cut after `cut_every` bytes
    cut_times: HashMap<String, u32>,
    cut_every: usize,
    /// answer every range request with the full file and status 200
    ignore_range: bool,
    /// answer the next range request with content from this offset instead
    wrong_start: Option<usize>,
    /// (path, Range start) of every request
    log: Vec<(String, Option<u64>)>,
}

struct Server {
    base: String,
    shared: Arc<Mutex<Shared>>,
}

impl Server {
    fn start(files: &[(&str, Vec<u8>)]) -> Self {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let shared = Arc::new(Mutex::new(Shared { files: files.iter().map(|(n, b)| (n.to_string(), b.clone())).collect(), ..Default::default() }));
        let s = shared.clone();
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let s = s.clone();
                std::thread::spawn(move || serve(c, &s));
            }
        });
        Server { base, shared }
    }
    fn log(&self) -> Vec<(String, Option<u64>)> {
        self.shared.lock().unwrap().log.clone()
    }
    fn cdn_requests(&self, file: &str) -> Vec<Option<u64>> {
        self.log().into_iter().filter(|(p, _)| p == &format!("/cdn/{file}")).map(|(_, r)| r).collect()
    }
}

fn serve(c: TcpStream, s: &Mutex<Shared>) {
    let mut r = BufReader::new(c.try_clone().unwrap());
    let mut line = String::new();
    if r.read_line(&mut line).is_err() {
        return;
    }
    let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
    let mut range = None;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
            break;
        }
        if let Some(v) = h.to_ascii_lowercase().strip_prefix("range: bytes=") {
            range = v.trim().trim_end_matches('-').parse::<u64>().ok();
        }
    }
    let mut c = c;
    let mut st = s.lock().unwrap();
    st.log.push((path.clone(), range));
    if path.contains("/resolve/") {
        let file = path.rsplit('/').next().unwrap();
        let _ = write!(c, "HTTP/1.1 302 Found\r\nLocation: /cdn/{file}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    }
    let file = path.trim_start_matches("/cdn/").to_string();
    let Some(body) = st.files.get(&file).cloned() else {
        let _ = write!(c, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    };
    let mut cut = st.cut.remove(&file);
    if let Some(n) = st.cut_times.get_mut(&file).filter(|n| **n > 0) {
        *n -= 1;
        cut = Some(st.cut_every);
    }
    let start = if st.ignore_range { 0 } else { range.unwrap_or(0) as usize };
    let start = if range.is_some() { st.wrong_start.take().unwrap_or(start) } else { start };
    drop(st);
    if start > body.len() {
        let _ = write!(c, "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    }
    let part = &body[start..];
    let head = if start > 0 {
        format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\n", body.len() - 1, body.len())
    } else {
        "HTTP/1.1 200 OK\r\n".to_string()
    };
    let _ = write!(c, "{head}Content-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n", part.len());
    let n = cut.unwrap_or(part.len()).min(part.len());
    let _ = c.write_all(&part[..n]);
    let _ = c.flush();
    // dropping the stream closes it: a cut answer ends early
}

fn sha256(b: &[u8]) -> String {
    sha2::Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

fn git_sha1(b: &[u8]) -> String {
    let mut h = sha1::Sha1::new();
    h.update(format!("blob {}\0", b.len()).as_bytes());
    h.update(b);
    h.finalize().iter().map(|x| format!("{x:02x}")).collect()
}

fn data(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u32).wrapping_mul(2654435761).rotate_left(seed as u32) as u8).collect()
}

fn spec(name: &str, b: &[u8]) -> FileSpec {
    FileSpec { name: name.into(), size: b.len() as u64, sha256: Some(sha256(b)), git_sha1: None, repo: None, revision: None, path: None }
}

fn model(id: &str, engine: Engine, files: Vec<FileSpec>) -> Model {
    Model {
        id: id.into(),
        label: id.into(),
        engine,
        role: Default::default(),
        repo: "org/repo".into(),
        revision: "0123456789abcdef0123456789abcdef01234567".into(),
        languages: "1".into(),
        note: String::new(),
        license: String::new(),
        author: String::new(),
        origin: String::new(),
        vram_mb: None,
        files,
    }
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nvm-dl-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn fast(base: &str) -> Downloader {
    Downloader::with_base_url(base).retries(3, Duration::from_millis(10))
}

#[test]
fn downloads_a_directory_model_and_verifies_both_checksum_kinds() {
    let (enc, vocab) = (data(700_000, 3), b"a\nb\nc\n".to_vec());
    let srv = Server::start(&[("encoder-model.int8.onnx", enc.clone()), ("vocab.txt", vocab.clone())]);
    let mut v = spec("vocab.txt", &vocab);
    (v.sha256, v.git_sha1) = (None, Some(git_sha1(&vocab)));
    let m = model("p", Engine::Parakeet, vec![spec("encoder-model.int8.onnx", &enc), v]);
    let d = tmp("dir");
    let mut last = (0, 0);
    let path = fast(&srv.base).download(&m, &d, &AtomicBool::new(false), &mut |p| last = (p.done, p.total)).unwrap();
    assert_eq!(path, d.join("p"));
    assert_eq!(std::fs::read(d.join("p/encoder-model.int8.onnx")).unwrap(), enc);
    assert_eq!(std::fs::read(d.join("p/vocab.txt")).unwrap(), vocab);
    assert_eq!(last, (m.disk_bytes(), m.disk_bytes()));
    assert_eq!(nurvoice_models::state(&m, &d), State::Installed);
    assert!(srv.log().iter().any(|(p, _)| p == "/org/repo/resolve/0123456789abcdef0123456789abcdef01234567/vocab.txt"));
}

#[test]
fn resumes_after_a_cut_connection() {
    let blob = data(1_000_000, 5);
    let srv = Server::start(&[("ggml-x.bin", blob.clone())]);
    srv.shared.lock().unwrap().cut.insert("ggml-x.bin".into(), 300_000);
    let m = model("x", Engine::Whisper, vec![spec("ggml-x.bin", &blob)]);
    let d = tmp("cut");
    fast(&srv.base).download(&m, &d, &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!(std::fs::read(d.join("ggml-x.bin")).unwrap(), blob);
    assert!(!d.join("ggml-x.bin.part").exists());
    // the second request asked for the rest (and the range survived the redirect)
    assert_eq!(srv.cdn_requests("ggml-x.bin"), [None, Some(300_000)]);
}

#[test]
fn a_connection_that_keeps_breaking_but_brings_bytes_is_followed_to_the_end() {
    let blob = data(1_000_000, 6);
    let srv = Server::start(&[("ggml-x.bin", blob.clone())]);
    {
        let mut st = srv.shared.lock().unwrap();
        st.cut_times.insert("ggml-x.bin".into(), 6);
        st.cut_every = 100_000;
    }
    let m = model("x", Engine::Whisper, vec![spec("ggml-x.bin", &blob)]);
    let d = tmp("flaky");
    // one retry per failure, six breaks in a row: each brought bytes
    Downloader::with_base_url(&srv.base)
        .retries(1, Duration::from_millis(10))
        .download(&m, &d, &AtomicBool::new(false), &mut |_| {})
        .map_err(|e| format!("{e} {:?}", srv.log()))
        .unwrap();
    assert_eq!(std::fs::read(d.join("ggml-x.bin")).unwrap(), blob);
    assert_eq!(srv.cdn_requests("ggml-x.bin").len(), 7);
}

#[test]
fn wrong_checksum_is_rejected_and_nothing_stays() {
    let blob = data(50_000, 7);
    let srv = Server::start(&[("ggml-x.bin", blob.clone())]);
    let mut f = spec("ggml-x.bin", &blob);
    f.sha256 = Some(sha256(b"something else"));
    let m = model("x", Engine::Whisper, vec![f]);
    let d = tmp("sum");
    let e = fast(&srv.base).download(&m, &d, &AtomicBool::new(false), &mut |_| {}).unwrap_err();
    assert!(matches!(e, Error::Checksum { .. }), "{e}");
    assert!(!d.join("ggml-x.bin").exists());
    assert!(!d.join("ggml-x.bin.part").exists());
    assert_eq!(nurvoice_models::state(&m, &d), State::Missing);
}

#[test]
fn cancel_leaves_a_part_that_the_next_download_resumes() {
    let blob = data(2_000_000, 9);
    let srv = Server::start(&[("ggml-x.bin", blob.clone())]);
    let m = model("x", Engine::Whisper, vec![spec("ggml-x.bin", &blob)]);
    let d = tmp("cancel");
    let cancel = AtomicBool::new(false);
    let e = fast(&srv.base)
        .download(&m, &d, &cancel, &mut |p| {
            if p.file_done > 0 {
                cancel.store(true, Ordering::SeqCst)
            }
        })
        .unwrap_err();
    assert!(matches!(e, Error::Cancelled), "{e}");
    let have = std::fs::metadata(d.join("ggml-x.bin.part")).unwrap().len();
    assert!(have > 0 && have < blob.len() as u64, "part has {have} bytes");
    assert!(!d.join("ggml-x.bin").exists());
    assert_eq!(nurvoice_models::state(&m, &d), State::Partial { have });
    assert_eq!(nurvoice_models::needed_bytes(&m, &d), blob.len() as u64 - have);

    fast(&srv.base).download(&m, &d, &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!(std::fs::read(d.join("ggml-x.bin")).unwrap(), blob);
    assert_eq!(srv.cdn_requests("ggml-x.bin").last().unwrap(), &Some(have));
}

#[test]
fn a_server_that_ignores_ranges_gives_the_whole_file_again() {
    let blob = data(400_000, 11);
    let srv = Server::start(&[("ggml-x.bin", blob.clone())]);
    srv.shared.lock().unwrap().ignore_range = true;
    let m = model("x", Engine::Whisper, vec![spec("ggml-x.bin", &blob)]);
    let d = tmp("norange");
    std::fs::write(d.join("ggml-x.bin.part"), &blob[..1000]).unwrap();
    fast(&srv.base).download(&m, &d, &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!(std::fs::read(d.join("ggml-x.bin")).unwrap(), blob);
}

#[test]
fn files_already_there_are_not_fetched_again() {
    let blob = data(10_000, 13);
    let srv = Server::start(&[("ggml-x.bin", blob.clone())]);
    let m = model("x", Engine::Whisper, vec![spec("ggml-x.bin", &blob)]);
    let d = tmp("there");
    std::fs::write(d.join("ggml-x.bin"), &blob).unwrap();
    fast(&srv.base).download(&m, &d, &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert!(srv.log().is_empty());
}

#[test]
fn not_enough_space_fails_before_any_request() {
    let srv = Server::start(&[]);
    let mut f = spec("ggml-huge.bin", b"");
    f.size = 1 << 60;
    let m = model("huge", Engine::Whisper, vec![f]);
    let d = tmp("space");
    let e = fast(&srv.base).download(&m, &d, &AtomicBool::new(false), &mut |_| {}).unwrap_err();
    assert!(matches!(e, Error::NoSpace { .. }), "{e}");
    assert!(e.to_string().starts_with("not enough space"));
    assert!(srv.log().is_empty());
}

#[test]
fn missing_file_on_the_server_is_an_http_error() {
    let srv = Server::start(&[]);
    let m = model("x", Engine::Whisper, vec![spec("ggml-x.bin", b"abc")]);
    let e = fast(&srv.base).download(&m, &tmp("404"), &AtomicBool::new(false), &mut |_| {}).unwrap_err();
    assert!(matches!(e, Error::Http { status: 404, .. }), "{e}");
}

#[test]
fn delete_keeps_the_active_model() {
    let d = tmp("delete");
    let w = model("w", Engine::Whisper, vec![spec("ggml-w.bin", b"1234")]);
    let p = model("p", Engine::Parakeet, vec![spec("a.onnx", b"12"), spec("vocab.txt", b"1")]);
    std::fs::write(d.join("ggml-w.bin"), b"1234").unwrap();
    std::fs::create_dir(d.join("p")).unwrap();
    std::fs::write(d.join("p/a.onnx"), b"12").unwrap();
    std::fs::write(d.join("p/vocab.txt.part"), b"").unwrap();

    let active = d.join("ggml-w.bin");
    assert!(matches!(nurvoice_models::delete(&w, &d, Some(&active)), Err(Error::Active)));
    assert!(active.exists());
    nurvoice_models::delete(&p, &d, Some(&active)).unwrap();
    assert!(!d.join("p").exists());
    nurvoice_models::delete(&w, &d, None).unwrap();
    assert!(!active.exists());
}

#[test]
fn installed_builtin_whisper_files_are_recognised() {
    // a file with the catalog name and size counts as installed (no hashing)
    let c = Catalog::builtin();
    let small = c.get("whisper-small").unwrap();
    let d = tmp("builtin");
    let f = std::fs::File::create(d.join("ggml-small.bin")).unwrap();
    f.set_len(small.files[0].size).unwrap();
    let states: Vec<_> = nurvoice_models::scan(&c, &d).into_iter().map(|i| (i.model.id.clone(), i.state)).collect();
    assert!(states.contains(&("whisper-small".into(), State::Installed)));
    assert!(states.contains(&("whisper-turbo".into(), State::Missing)));
}

/// Real Hugging Face with TLS through the platform store and its redirect to
/// the resolve cache, on a 97-byte config file (no model weights).
/// `cargo test -p nurvoice-models -- --ignored`
#[test]
#[ignore = "needs internet"]
fn online_tiny_file_from_hugging_face() {
    let f = FileSpec { name: "config.json".into(), size: 97, sha256: None, git_sha1: Some("02a773005666393de591dfd55230b778da1653d8".into()), repo: None, revision: None, path: None };
    let mut m = model("online", Engine::Parakeet, vec![f]);
    m.repo = "istupakov/parakeet-tdt-0.6b-v3-onnx".into();
    m.revision = "8f23f0c03c8761650bdb5b40aaf3e40d2c15f1ce".into();
    let d = tmp("online");
    Downloader::with_base_url("https://huggingface.co").download(&m, &d, &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!(std::fs::metadata(d.join("online/config.json")).unwrap().len(), 97);
}

#[test]
fn a_resume_at_the_wrong_offset_starts_the_file_over() {
    let blob = data(500_000, 17);
    let srv = Server::start(&[("ggml-x.bin", blob.clone())]);
    let m = model("x", Engine::Whisper, vec![spec("ggml-x.bin", &blob)]);
    let d = tmp("wrongstart");
    std::fs::write(d.join("ggml-x.bin.part"), &blob[..1000]).unwrap();
    srv.shared.lock().unwrap().wrong_start = Some(2000);
    fast(&srv.base).download(&m, &d, &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!(std::fs::read(d.join("ggml-x.bin")).unwrap(), blob);
    assert_eq!(srv.cdn_requests("ggml-x.bin"), [Some(1000), None]);
}

#[test]
fn unsafe_names_are_refused_before_any_request() {
    let srv = Server::start(&[]);
    let d = tmp("unsafe");
    for (id, file) in [("x", "../escape.bin"), ("x", "ggml:ads.bin"), ("..", "ggml-x.bin"), ("x", "NUL.bin")] {
        let m = model(id, Engine::Whisper, vec![spec(file, b"abc")]);
        let e = fast(&srv.base).download(&m, &d, &AtomicBool::new(false), &mut |_| {}).unwrap_err();
        assert!(matches!(e, Error::Invalid(_)), "{id}/{file}: {e}");
    }
    let mut m = model("x", Engine::Whisper, vec![spec("ggml-x.bin", b"abc")]);
    m.repo = "org/../../etc".into();
    assert!(matches!(fast(&srv.base).download(&m, &d, &AtomicBool::new(false), &mut |_| {}), Err(Error::Invalid(_))));
    assert!(srv.log().is_empty());
}
