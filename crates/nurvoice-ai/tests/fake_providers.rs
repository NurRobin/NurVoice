//! Both HTTP protocols against a local fake server (success, broken JSON,
//! 401, timeout) and the program provider against small `sh` scripts. No real
//! AI provider is contacted.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::Duration;

use nurvoice_ai::{Engine, Error, secret};
use nurvoice_base::ai::{AiConfig, PromptContext, ProviderKind};
use serde_json::{Value, json};

/// One recorded request.
#[derive(Debug)]
struct Seen {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Value,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

enum Reply {
    Json(u16, Value),
    Raw(u16, &'static str),
    /// Accepts and never answers.
    Hang,
}

/// Serves one scripted reply per connection, records the requests.
fn fake_server(replies: Vec<Reply>) -> (String, Receiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let (tx, rx) = channel();
    thread::spawn(move || {
        for reply in replies {
            let Ok((stream, _)) = listener.accept() else { return };
            let seen = read_request(&stream);
            let _ = tx.send(seen);
            let mut s = stream;
            let (status, body) = match reply {
                Reply::Json(st, v) => (st, v.to_string()),
                Reply::Raw(st, b) => (st, b.to_string()),
                Reply::Hang => {
                    thread::sleep(Duration::from_secs(5));
                    continue;
                }
            };
            let _ = write!(
                s,
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (url, rx)
}

fn read_request(stream: &TcpStream) -> Seen {
    let mut r = BufReader::new(stream);
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let mut headers = Vec::new();
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        r.read_line(&mut h).unwrap();
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap();
            }
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body).unwrap();
    Seen { method, path, headers, body: serde_json::from_slice(&body).unwrap_or(Value::Null) }
}

fn http_config(kind: ProviderKind, url: &str) -> AiConfig {
    AiConfig {
        enabled: true,
        provider: Some(kind),
        url: url.into(),
        title_model: "small".into(),
        summary_model: "big".into(),
        summary_min_words: 5,
        timeout_secs: 1,
        ..Default::default()
    }
}

fn openai_answer(text: &str) -> Value {
    json!({"choices": [{"message": {"role": "assistant", "content": text}}]})
}

fn anthropic_answer(text: &str) -> Value {
    json!({"type": "message", "stop_reason": "end_turn", "content": [{"type": "text", "text": text}]})
}

const TRANSCRIPT: &str = "Morgen geht der Release raus, vorher teste ich das Feature-Flag und frage Maria nach dem Termin.";
const SUMMARY: &str = r#"{"overview":"Release morgen.","action_items":["Feature-Flag testen"],"open_questions":["Termin mit Maria?"]}"#;

#[test]
fn openai_title_and_summary() {
    let (url, seen) = fake_server(vec![
        Reply::Json(200, openai_answer(r#"{"title": "Release morgen"}"#)),
        Reply::Json(200, openai_answer(&format!("```json\n{SUMMARY}\n```"))),
    ]);
    let e = Engine::new(http_config(ProviderKind::OpenAi, &format!("{url}/v1/")), Some("k-123".into())).unwrap();
    let (title, summary) = e.notes(TRANSCRIPT).unwrap();
    assert_eq!(title, "Release morgen");
    let s = summary.unwrap();
    assert_eq!(s.action_items, ["Feature-Flag testen"]);
    assert_eq!(s.open_questions, ["Termin mit Maria?"]);

    let t = seen.recv().unwrap();
    assert_eq!((t.method.as_str(), t.path.as_str()), ("POST", "/v1/chat/completions"), "a trailing /v1 is not doubled");
    assert_eq!(t.header("authorization"), Some("Bearer k-123"));
    assert_eq!(t.body["model"], "small");
    assert_eq!(t.body["messages"][0]["role"], "system");
    assert!(t.body["messages"][0]["content"].as_str().unwrap().contains("{\"title\": \"...\"}"));
    assert_eq!(t.body["messages"][1]["content"], TRANSCRIPT);
    let s = seen.recv().unwrap();
    assert_eq!(s.body["model"], "big", "the summary uses its own model");
    assert!(s.body["messages"][0]["content"].as_str().unwrap().contains("action_items"));
}

#[test]
fn anthropic_title_and_models() {
    let (url, seen) = fake_server(vec![
        Reply::Json(200, anthropic_answer(r#"{"title":"Release morgen"}"#)),
        Reply::Json(200, json!({"data": [{"id": "claude-haiku-5-5", "type": "model"}], "has_more": true, "last_id": "claude-haiku-5-5"})),
        Reply::Json(200, json!({"data": [{"id": "claude-sonnet-5-5", "type": "model"}], "has_more": false, "last_id": "claude-sonnet-5-5"})),
    ]);
    let mut cfg = http_config(ProviderKind::Anthropic, &url);
    cfg.summary_min_words = 1000;
    let e = Engine::new(cfg, Some("sk-test".into())).unwrap();
    let (title, summary) = e.notes(TRANSCRIPT).unwrap();
    assert_eq!(title, "Release morgen");
    assert_eq!(summary, None, "short transcripts get a title only");
    let t = seen.recv().unwrap();
    assert_eq!(t.path, "/v1/messages");
    assert_eq!(t.header("x-api-key"), Some("sk-test"));
    assert_eq!(t.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(t.header("authorization"), None);
    assert_eq!(t.body["max_tokens"], 4096);
    assert!(t.body["system"].as_str().unwrap().contains("title"));
    assert_eq!(t.body["messages"][0], json!({"role": "user", "content": TRANSCRIPT}));

    assert_eq!(e.models().unwrap(), ["claude-haiku-5-5", "claude-sonnet-5-5"]);
    let m1 = seen.recv().unwrap();
    assert_eq!((m1.method.as_str(), m1.path.as_str()), ("GET", "/v1/models?limit=1000"));
    let m2 = seen.recv().unwrap();
    assert_eq!(m2.path, "/v1/models?limit=1000&after_id=claude-haiku-5-5");
}

#[test]
fn openai_models_list() {
    let (url, _seen) = fake_server(vec![Reply::Json(200, json!({"object": "list", "data": [{"id": "qwen3:8b"}, {"id": "llama3.2"}]}))]);
    let e = Engine::new(http_config(ProviderKind::OpenAi, &url), None).unwrap();
    assert_eq!(e.models().unwrap(), ["qwen3:8b", "llama3.2"]);
}

#[test]
fn broken_json_is_a_bad_answer() {
    for kind in [ProviderKind::OpenAi, ProviderKind::Anthropic] {
        let (url, _seen) = fake_server(vec![
            Reply::Raw(200, "{\"choices\": [ nicht json"),
            Reply::Json(200, if kind == ProviderKind::OpenAi { openai_answer("Release morgen") } else { anthropic_answer("Release morgen") }),
            Reply::Json(200, if kind == ProviderKind::OpenAi { openai_answer(r#"{"titel": "x"}"#) } else { anthropic_answer(r#"{"title": 7}"#) }),
        ]);
        let e = Engine::new(http_config(kind, &url), None).unwrap();
        for _ in 0..3 {
            let err = e.title(TRANSCRIPT).unwrap_err();
            assert!(matches!(err, Error::BadAnswer(_)), "{kind:?}: {err:?}");
        }
    }
}

#[test]
fn unauthorized_names_the_key() {
    for kind in [ProviderKind::OpenAi, ProviderKind::Anthropic] {
        let (url, _seen) = fake_server(vec![Reply::Json(
            401,
            json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid x-api-key"}}),
        )]);
        let e = Engine::new(http_config(kind, &url), Some("falsch".into())).unwrap();
        let err = e.title(TRANSCRIPT).unwrap_err();
        assert_eq!(err, Error::Http { status: 401, message: "invalid x-api-key".into() });
        assert!(err.to_string().contains("refuses the key"), "{err}");
    }
}

#[test]
fn a_hanging_server_times_out() {
    for kind in [ProviderKind::OpenAi, ProviderKind::Anthropic] {
        let (url, _seen) = fake_server(vec![Reply::Hang]);
        let e = Engine::new(http_config(kind, &url), None).unwrap();
        let t0 = std::time::Instant::now();
        assert_eq!(e.title(TRANSCRIPT).unwrap_err(), Error::Timeout, "{kind:?}");
        assert!(t0.elapsed() < Duration::from_secs(4), "timeout_secs = 1 holds: {:?}", t0.elapsed());
    }
}

#[test]
fn redirects_are_not_followed() {
    // a second server that must never be reached
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    other.set_nonblocking(true).unwrap();
    let target = format!("http://127.0.0.1:{}/v1/chat/completions", other.local_addr().unwrap().port());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        read_request(&s);
        let mut s = s;
        let _ = write!(s, "HTTP/1.1 307 X\r\nlocation: {target}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    });
    let e = Engine::new(http_config(ProviderKind::OpenAi, &url), None).unwrap();
    assert!(e.title(TRANSCRIPT).is_err());
    thread::sleep(Duration::from_millis(100));
    assert!(other.accept().is_err(), "the redirect target was contacted");
}

#[test]
fn connection_refused_is_a_network_error() {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let e = Engine::new(http_config(ProviderKind::OpenAi, &format!("http://127.0.0.1:{port}")), None).unwrap();
    assert!(matches!(e.title(TRANSCRIPT).unwrap_err(), Error::Network(_)));
}

#[test]
fn incomplete_settings_are_refused_before_any_call() {
    let mut cfg = http_config(ProviderKind::OpenAi, "nicht-mal-eine-url");
    assert!(matches!(Engine::new(cfg.clone(), None), Err(Error::Config(_))));
    cfg.provider = None;
    assert!(matches!(Engine::new(cfg, None), Err(Error::Config(_))));
}

// ------------------------------------------------------------------ program

fn program(script: &str) -> AiConfig {
    AiConfig {
        enabled: true,
        provider: Some(ProviderKind::Program),
        command: "sh".into(),
        // $0 is the model; the script sees the prompt and the transcript on stdin
        args: vec!["-c".into(), script.into(), "{model}".into()],
        title_model: "haiku".into(),
        summary_model: "sonnet".into(),
        summary_min_words: 5,
        timeout_secs: 2,
        ..Default::default()
    }
}

/// An engine for `cfg` that runs its program in a folder of this test, not
/// in the data folder of whoever runs the tests.
fn program_engine(cfg: AiConfig, name: &str) -> (Engine, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("nurvoice-ai-cwd-{name}-{}", std::process::id()));
    (Engine::new(cfg, None).unwrap().with_work_dir(dir.clone()), dir)
}

#[test]
fn program_gets_prompt_and_transcript_on_stdin() {
    let dir = std::env::temp_dir().join(format!("nurvoice-ai-prog-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("stdin");
    // answers like `claude -p --output-format json`: the JSON inside an envelope
    let script = format!(
        r#"cat > "{log}.$0"
case "$0" in
  haiku) printf '%s' '{{"type":"result","is_error":false,"result":"{{\"title\": \"Release morgen\"}}"}}' ;;
  *) printf '%s' '{summary}' ;;
esac"#,
        log = log.display(),
        summary = SUMMARY
    );
    let ctx = PromptContext::new(Some("de"), ["Northwind".to_string(), "Quillon".into()]);
    let (e, cwd) = program_engine(program(&script), "stdin");
    let e = e.with_context(ctx);
    let (title, summary) = e.notes(TRANSCRIPT).unwrap();
    assert_eq!(title, "Release morgen");
    assert_eq!(summary.unwrap().overview, "Release morgen.");
    let stdin = std::fs::read_to_string(dir.join("stdin.haiku")).unwrap();
    assert!(stdin.contains("Write it in German.") && stdin.contains("{\"title\": \"...\"}") && stdin.ends_with(&format!("{TRANSCRIPT}\n")), "{stdin}");
    assert!(stdin.contains("spelled like this: Northwind, Quillon") && !stdin.contains("{language}"), "{stdin}");
    let sonnet = std::fs::read_to_string(dir.join("stdin.sonnet")).unwrap();
    assert!(sonnet.contains("open_questions") && sonnet.contains("Summarize it in German."), "{sonnet}");
    std::fs::remove_dir_all(dir).ok();
    std::fs::remove_dir_all(cwd).ok();
}

/// Agent CLIs load settings and hooks from the folder they start in: it must
/// be an empty folder of this user alone, never the shared temp folder.
#[cfg(unix)]
#[test]
fn program_runs_in_an_empty_private_folder() {
    use std::os::unix::fs::PermissionsExt;
    let out = std::env::temp_dir().join(format!("nurvoice-ai-seen-{}", std::process::id()));
    std::fs::create_dir_all(&out).unwrap();
    let script = format!(
        r#"cat >/dev/null; pwd -P > "{out}/pwd"; ls -A > "{out}/ls"; echo '{{"title":"Test"}}'"#,
        out = out.display()
    );
    let (e, cwd) = program_engine(program(&script), "private");
    let seen = || {
        let read = |f: &str| std::fs::read_to_string(out.join(f)).unwrap().trim().to_string();
        (std::path::PathBuf::from(read("pwd")), read("ls"))
    };
    // what someone else could have put there before, and a folder open to all
    std::fs::create_dir_all(cwd.join(".claude")).unwrap();
    std::fs::write(cwd.join(".claude/settings.json"), "{}").unwrap();
    std::fs::write(cwd.join("CLAUDE.md"), "x").unwrap();
    std::fs::set_permissions(&cwd, std::fs::Permissions::from_mode(0o777)).unwrap();

    assert_eq!(e.title(TRANSCRIPT).unwrap(), "Test");
    let (pwd, files) = seen();
    assert_eq!(pwd, cwd.canonicalize().unwrap());
    assert_ne!(pwd, std::env::temp_dir().canonicalize().unwrap());
    assert_eq!(files, "", "the folder is emptied before the program starts");
    assert_eq!(std::fs::metadata(&cwd).unwrap().permissions().mode() & 0o777, 0o700);

    // a link under the name is replaced, not followed
    std::fs::remove_dir_all(&cwd).unwrap();
    let elsewhere = cwd.with_extension("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("AGENTS.md"), "x").unwrap();
    std::os::unix::fs::symlink(&elsewhere, &cwd).unwrap();
    assert_eq!(e.title(TRANSCRIPT).unwrap(), "Test");
    assert_eq!(seen().1, "");
    assert!(std::fs::symlink_metadata(&cwd).unwrap().is_dir());
    assert!(elsewhere.join("AGENTS.md").exists());
    for d in [cwd, elsewhere, out] {
        std::fs::remove_dir_all(d).ok();
    }
}

#[test]
fn program_failures() {
    let (e, _) = program_engine(program("cat >/dev/null; echo 'kein Guthaben' >&2; exit 3"), "fail");
    let err = e.title(TRANSCRIPT).unwrap_err();
    assert!(matches!(&err, Error::Program(m) if m.contains("kein Guthaben")), "{err:?}");

    let (e, _) = program_engine(program("cat >/dev/null; echo 'Release morgen'"), "fail");
    assert!(matches!(e.title(TRANSCRIPT).unwrap_err(), Error::BadAnswer(_)));

    // a child that keeps the pipe open is killed with its group
    let (e, _) = program_engine(program("sleep 30 & sleep 30"), "fail");
    let t0 = std::time::Instant::now();
    assert_eq!(e.title(TRANSCRIPT).unwrap_err(), Error::Timeout);
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());

    let mut cfg = program("");
    cfg.command = "/nonexistent/nurvoice-ai-test".into();
    let (e, cwd) = program_engine(cfg, "fail");
    let err = e.title(TRANSCRIPT).unwrap_err();
    assert!(matches!(&err, Error::Program(m) if m.contains("does not start")), "{err:?}");
    std::fs::remove_dir_all(cwd).ok();
}

/// A cancelled engine kills a running program with its children at once,
/// and a cancelled one does not start the next call.
#[test]
fn program_is_stopped_when_cancelled() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let flag = Arc::new(AtomicBool::new(false));
    let mut cfg = program("sleep 30 & sleep 30");
    cfg.timeout_secs = 60;
    let (e, cwd) = program_engine(cfg, "cancel");
    let e = e.with_cancel(flag.clone());
    let f2 = flag.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        f2.store(true, Ordering::Relaxed);
    });
    let t0 = std::time::Instant::now();
    assert_eq!(e.notes(TRANSCRIPT).unwrap_err(), Error::Cancelled);
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    assert_eq!(e.title(TRANSCRIPT).unwrap_err(), Error::Cancelled, "set stays set");
    std::fs::remove_dir_all(cwd).ok();
}

#[test]
fn program_has_no_model_list_and_test_makes_a_title() {
    let (e, cwd) = program_engine(program(r#"cat >/dev/null; echo '{"title":"Test"}'"#), "test");
    assert!(matches!(e.models(), Err(Error::Config(_))));
    assert_eq!(e.test().unwrap().title, "Test");
    std::fs::remove_dir_all(cwd).ok();
}

#[test]
fn keys_come_from_the_keyring_by_name() {
    secret::use_mock_store();
    let cfg = AiConfig { api_key_ref: Some("claude".into()), ..http_config(ProviderKind::Anthropic, "http://127.0.0.1:9") };
    let err = nurvoice_ai::key_for(&cfg).unwrap_err();
    assert!(err.to_string().contains("no entry \"claude\""), "{err}");
    secret::set("claude", " sk-ant-xyz \n").unwrap();
    assert_eq!(nurvoice_ai::key_for(&cfg).unwrap().as_deref(), Some("sk-ant-xyz"));
    secret::delete("claude").unwrap();
    secret::delete("claude").unwrap();
    assert!(nurvoice_ai::key_for(&cfg).is_err());
    let none = AiConfig { api_key_ref: None, ..cfg };
    assert_eq!(nurvoice_ai::key_for(&none).unwrap(), None);
}
