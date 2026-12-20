//! AI notes in the daemon: off unless switched on (no connection, no program),
//! and when on, title and summary land in the archive, errors too, with the
//! transcript untouched. Provider: the ai-stub program or a local listener.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::Duration;

use nurvoice_base::ai::{AiStatus, ProviderKind};
use nurvoice_base::audio::Source;
use nurvoice_base::ipc::{ErrorKind, Handler, Request};
use nurvoiced::archive::{Archive, Kind};
use nurvoiced::asr::{AsrParams, Transcript};
use nurvoiced::config::{Config, ConfigExt};
use nurvoiced::ipc::Daemon;

const TEXT: &str = "Morgen geht der Release raus und vorher teste ich das Feature-Flag für den Login";

fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nurvoice-ai-notes-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// An archive with one transcribed memo.
fn archive_with_memo(root: &Path) -> (Archive, i64) {
    let a = Archive::open(root).unwrap();
    let id = a.add_recording(Kind::Memo, 1, &[(Source::Mic { target: None }, vec![0.0; 1600])]).unwrap();
    let t = Transcript { text: TEXT.into(), segments: vec![], elapsed: Duration::from_millis(1) };
    a.add_transcript(id, "turbo", &AsrParams::default(), &t, TEXT).unwrap();
    (a, id)
}

/// Counts connections; answers each like an OpenAI-compatible server.
fn listener() -> (String, Arc<AtomicUsize>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            h.fetch_add(1, Ordering::SeqCst);
            let mut r = BufReader::new(&s);
            let mut len = 0;
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; len];
            let _ = std::io::Read::read_exact(&mut r, &mut body);
            let answer = r#"{"choices":[{"message":{"content":"{\"title\": \"Vom Server\"}"}}]}"#;
            let mut s = s;
            let _ = write!(s, "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}", answer.len());
        }
    });
    (url, hits)
}

fn config(toml: &str) -> Config {
    toml::from_str(toml).unwrap()
}

fn daemon(root: &Path, cfg: &Config) -> (Daemon, std::sync::mpsc::Receiver<nurvoiced::service::Ev>) {
    let (tx, rx) = channel();
    let d = Daemon::new(Archive::open(root).unwrap(), tx, Default::default(), cfg.asr_params()).with_ai(cfg.ai.clone(), cfg.prompt_context());
    (d, rx)
}

#[test]
fn without_consent_no_connection_and_no_program() {
    let root = temp("off");
    let (archive, id) = archive_with_memo(&root);
    let (url, hits) = listener();
    let marker = root.join("program-started");
    let program = format!(
        "[ai]\nprovider = \"program\"\ncommand = \"sh\"\nargs = [\"-c\", \"touch {}\"]\ntitle_model = \"x\"\n",
        marker.display()
    );
    let cases = [
        ("fresh config", String::new()),
        ("old config", "mic = \"x\"\nnotify = false\nhotkey_snippet = \"ctrl+alt+space\"\nmemo_now_max_secs = 3\n".into()),
        ("program set up, not enabled", program.clone()),
        ("program set up, enabled = false", program.replace("[ai]\n", "[ai]\nenabled = false\n")),
        ("server set up, not enabled", format!("[ai]\nprovider = \"openai\"\nurl = \"{url}\"\ntitle_model = \"m\"\n")),
        ("enabled without a provider", "[ai]\nenabled = true\n".into()),
    ];
    for (what, toml) in cases {
        let cfg = config(&toml);
        let started = nurvoiced::notes::start(&cfg.ai, cfg.prompt_context(), &root, |_, _| panic!("no job may run")).unwrap();
        assert!(started.is_none(), "{what}: the AI worker started");
        // the user asking for notes again changes nothing either
        let (d, rx) = daemon(&root, &cfg);
        let e = d.handle(Request::Resummarize { id }).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Failed, "{what}");
        assert!(e.message.contains("off"), "{what}: {e}");
        assert!(rx.try_recv().is_err(), "{what}: the control loop got a job");
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(hits.load(Ordering::SeqCst), 0, "a provider was contacted");
    assert!(!marker.exists(), "a program was started");
    let row = archive.list(1).unwrap().remove(0);
    assert_eq!(row.notes.title.as_deref(), Some("Morgen geht der Release raus und vorher teste…"), "first words as title");
    assert_eq!(row.notes.summary, None);
    std::fs::remove_dir_all(root).ok();
}

#[test]
fn when_enabled_the_same_setup_reaches_the_provider() {
    // the counter-check for the test above: switched on, the listener is contacted
    let root = temp("on-http");
    let (archive, id) = archive_with_memo(&root);
    let (url, hits) = listener();
    let cfg = config(&format!("[ai]\nenabled = true\nprovider = \"openai\"\nurl = \"{url}\"\ntitle_model = \"m\"\nsummary_min_words = 1000\n"));
    let (tx, rx) = channel();
    let h = nurvoiced::notes::start(&cfg.ai, cfg.prompt_context(), &root, move |id, r| tx.send((id, r)).unwrap()).unwrap().expect("worker");
    assert!(h.gpu_queue, "127.0.0.1 is a local model and goes through the GPU queue");
    h.send(id);
    let (got, r) = rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!((got, r), (id, Ok(())));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let row = archive.list(1).unwrap().remove(0);
    assert_eq!(row.notes.title.as_deref(), Some("Vom Server"));
    assert_eq!(row.notes.ai_status, Some(AiStatus::Done));
    assert_eq!(row.notes.summary, None, "below summary_min_words");
    std::fs::remove_dir_all(root).ok();
}

fn stub_config(extra_args: &str) -> Config {
    config(&format!(
        "[ai]\nenabled = true\nprovider = \"program\"\ncommand = \"{}\"\nargs = [\"--envelope\", \"--model\", \"{{model}}\"{extra_args}]\n\
         title_model = \"haiku\"\nsummary_model = \"sonnet\"\nsummary_min_words = 5\ntimeout_secs = 20\n",
        env!("CARGO_BIN_EXE_ai-stub")
    ))
}

#[test]
fn program_notes_land_in_the_archive() {
    let root = temp("on-program");
    let (archive, id) = archive_with_memo(&root);
    let cfg = stub_config("");
    assert_eq!(cfg.ai.provider, Some(ProviderKind::Program));
    let (tx, rx) = channel();
    let h = nurvoiced::notes::start(&cfg.ai, cfg.prompt_context(), &root, move |id, r| tx.send((id, r)).unwrap()).unwrap().expect("worker");
    assert!(!h.gpu_queue, "programs run at once");
    h.send(id);
    assert_eq!(rx.recv_timeout(Duration::from_secs(20)).unwrap(), (id, Ok(())));
    let row = archive.list(1).unwrap().remove(0);
    assert_eq!(row.notes.title.as_deref(), Some("Stub: Morgen geht der"));
    let s = row.notes.summary.expect("summary");
    assert_eq!(s.overview, "Stub-Überblick über 14 Wörter.");
    assert_eq!(s.action_items, ["Mit \"Morgen\" weitermachen"]);
    assert_eq!(s.open_questions, ["Stimmt das?"]);
    assert_eq!(row.text.as_deref(), Some(TEXT));
    let versions = archive.transcripts(id).unwrap();
    assert_eq!(versions[0].notes.ai_status, Some(AiStatus::Done));
    std::fs::remove_dir_all(root).ok();
}

#[test]
fn a_failing_provider_keeps_transcript_and_first_words() {
    let root = temp("fail");
    let (archive, id) = archive_with_memo(&root);
    let cfg = stub_config(", \"--fail\"");
    let (tx, rx) = channel();
    let h = nurvoiced::notes::start(&cfg.ai, cfg.prompt_context(), &root, move |id, r| tx.send((id, r)).unwrap()).unwrap().unwrap();
    h.send(id);
    let (_, r) = rx.recv_timeout(Duration::from_secs(20)).unwrap();
    assert!(r.unwrap_err().contains("kein Guthaben"));
    let row = archive.list(1).unwrap().remove(0);
    assert_eq!(row.notes.ai_status, Some(AiStatus::Failed));
    assert!(row.notes.ai_error.as_deref().unwrap().contains("kein Guthaben"), "{:?}", row.notes.ai_error);
    assert_eq!(row.notes.title.as_deref(), Some("Morgen geht der Release raus und vorher teste…"));
    assert_eq!(row.text.as_deref(), Some(TEXT));
    assert_eq!(archive.transcripts(id).unwrap().len(), 1);

    // asking again goes to the control loop
    let (d, rx) = daemon(&root, &cfg);
    d.handle(Request::Resummarize { id }).unwrap();
    assert!(matches!(rx.try_recv().unwrap(), nurvoiced::service::Ev::Resummarize(i) if i == id));
    assert_eq!(d.handle(Request::Resummarize { id: 999 }).unwrap_err().kind, ErrorKind::InvalidArgs);
    // a schnipsel never goes to the provider
    let snip = archive.add_recording(Kind::Snippet, 1, &[(Source::Mic { target: None }, vec![0.0; 1600])]).unwrap();
    let t = Transcript { text: "geheimes Diktat".into(), segments: vec![], elapsed: Duration::from_millis(1) };
    archive.add_transcript(snip, "turbo", &AsrParams::default(), &t, "geheimes Diktat").unwrap();
    let e = d.handle(Request::Resummarize { id: snip }).unwrap_err();
    assert!(e.message.contains("snippets"), "{e}");
    assert!(rx.try_recv().is_err());
    std::fs::remove_dir_all(root).ok();
}

#[test]
fn connection_test_and_model_list_use_the_given_config() {
    let root = temp("test");
    let (url, hits) = listener();
    let (d, _rx) = daemon(&root, &Config::default());
    // AI is off in the loaded config; the test still works on request
    let cfg = stub_config("");
    match d.handle(Request::AiTest { config: cfg.ai.clone(), api_key: None }).unwrap() {
        nurvoice_base::ipc::Response::AiTest(r) => assert!(r.title.starts_with("Stub: A short test"), "{r:?}"),
        r => panic!("{r:?}"),
    }
    let e = d.handle(Request::AiModels { config: cfg.ai, api_key: None }).unwrap_err();
    assert!(e.message.contains("no model list"), "{e}");
    let http = config(&format!("[ai]\nprovider = \"openai\"\nurl = \"{url}\"\ntitle_model = \"m\"\n")).ai;
    match d.handle(Request::AiTest { config: http, api_key: Some(nurvoice_base::ai::Secret("k".into())) }).unwrap() {
        nurvoice_base::ipc::Response::AiTest(r) => assert_eq!(r.title, "Vom Server"),
        r => panic!("{r:?}"),
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let e = d.handle(Request::AiTest { config: Default::default(), api_key: None }).unwrap_err();
    assert_eq!(e.kind, ErrorKind::InvalidArgs);
    std::fs::remove_dir_all(root).ok();
}

#[test]
fn the_stored_key_only_goes_to_the_saved_provider() {
    nurvoice_ai::secret::use_mock_store();
    nurvoice_ai::secret::set("claude", "sk-stored").unwrap();
    let root = temp("key");
    let (url, hits) = listener();
    let saved = config(&format!(
        "[ai]\nenabled = true\nprovider = \"openai\"\nurl = \"{url}\"\napi_key_ref = \"claude\"\ntitle_model = \"m\"\n"
    ));
    let (d, _rx) = daemon(&root, &saved);
    // the saved provider (written with /v1/) gets the stored key
    let same = nurvoice_base::ai::AiConfig { url: format!("{url}/v1/"), title_model: "anderes".into(), ..saved.ai.clone() };
    assert!(d.handle(Request::AiTest { config: same, api_key: None }).is_ok());
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    // another address with the same keyring entry: refused before any connection
    let (other_url, other_hits) = listener();
    let other = nurvoice_base::ai::AiConfig { url: other_url, ..saved.ai.clone() };
    let e = d.handle(Request::AiModels { config: other.clone(), api_key: None }).unwrap_err();
    assert_eq!(e.kind, ErrorKind::InvalidArgs);
    assert!(e.message.contains("enter the key"), "{e}");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(other_hits.load(Ordering::SeqCst), 0, "the other address was contacted");
    // with a key typed in, it works
    assert!(d.handle(Request::AiTest { config: other, api_key: Some(nurvoice_base::ai::Secret("sk-typed".into())) }).is_ok());
    assert_eq!(other_hits.load(Ordering::SeqCst), 1);
    std::fs::remove_dir_all(root).ok();
}

/// Cancelled notes: a running program is stopped at once, a waiting job is
/// skipped, and neither writes anything (the control loop marks them).
#[test]
fn cancelled_notes_stop_the_program_and_store_nothing() {
    let root = temp("cancel");
    let (archive, id) = archive_with_memo(&root);
    let (second, _) = {
        let t = Transcript { text: TEXT.into(), segments: vec![], elapsed: Duration::from_millis(1) };
        let s = archive.add_recording(Kind::Memo, 1, &[(Source::Mic { target: None }, vec![0.0; 1600])]).unwrap();
        archive.add_transcript(s, "turbo", &AsrParams::default(), &t, TEXT).unwrap();
        (s, ())
    };
    let cfg = config("[ai]\nenabled = true\nprovider = \"program\"\ncommand = \"sh\"\nargs = [\"-c\", \"sleep 30\"]\ntitle_model = \"x\"\ntimeout_secs = 60\n");
    let (tx, rx) = channel();
    let h = nurvoiced::notes::start(&cfg.ai, cfg.prompt_context(), &root, move |id, r| tx.send((id, r)).unwrap()).unwrap().expect("worker");
    h.send(id);
    h.send(second);
    let t0 = std::time::Instant::now();
    while archive.list(5).unwrap().iter().find(|r| r.id == id).unwrap().notes.ai_status != Some(AiStatus::Running) {
        assert!(t0.elapsed() < Duration::from_secs(10), "the job never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    h.cancel(second);
    h.cancel(id);
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), (id, Err("cancelled".into())));
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), (second, Err("cancelled".into())));
    assert!(t0.elapsed() < Duration::from_secs(10), "the program was not stopped: {:?}", t0.elapsed());
    let row = archive.list(5).unwrap().into_iter().find(|r| r.id == id).unwrap();
    assert_eq!(row.notes.ai_status, Some(AiStatus::Running), "the worker wrote nothing");
    assert_eq!(row.notes.ai_error, None);
    // asked again, it runs again
    h.send(second);
    while archive.list(5).unwrap().iter().find(|r| r.id == second).unwrap().notes.ai_status != Some(AiStatus::Running) {
        assert!(t0.elapsed() < Duration::from_secs(20), "the new job did not run");
        std::thread::sleep(Duration::from_millis(20));
    }
    h.cancel(second);
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), (second, Err("cancelled".into())));
    std::fs::remove_dir_all(root).ok();
}
