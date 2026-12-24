//! nurvoicectl itself against a fake daemon over a real socket: pairing,
//! the list of pairings and unpairing.

#![cfg(unix)]

use std::process::Command;
use std::sync::{Arc, Mutex};

use nurvoice_base::ipc::{Error, Handler, PairedClient, PairingInfo, Request, Response};
use nurvoice_ipc::{Server, remove_socket};

#[derive(Default)]
struct Pairings(Mutex<Vec<PairedClient>>);

impl Handler for Pairings {
    fn handle(&self, req: Request) -> Result<Response, Error> {
        let mut list = self.0.lock().unwrap();
        Ok(match req {
            Request::Pair { name, own, valid_for_secs } => {
                list.retain(|c| c.name != name);
                list.push(PairedClient { name: name.clone(), own, created_at: 1, last_seen: None, device: None });
                Response::Pairing(PairingInfo {
                    uri: "NURVOICE://PAIR/NV1ABCDEFGHIJKLMNOPQRSTUVWXYZ234567".into(),
                    code: "NV1ABCDEFGHIJKLMNOPQRSTUVWXYZ234567".into(),
                    node: "desk".into(),
                    client: name,
                    expires_at: 1_700_000_000,
                    valid_for_secs: valid_for_secs.unwrap_or(600),
                })
            }
            Request::Unpair { name } => {
                let before = list.len();
                list.retain(|c| c.name != name);
                if list.len() == before {
                    return Err(Error::invalid(format!("no pairing {name:?}")));
                }
                Response::Done
            }
            Request::TranscribeFile { .. } => Response::Transcription {
                text: "hello".into(), language: "en".into(), model: "tiny".into(),
                segments: vec![nurvoice_base::asr_proto::Segment::new(125, 1001, "hello")],
            },
            Request::PairedClients => Response::PairedClients(list.clone()),
            other => return Err(Error::invalid(format!("unexpected {other:?}"))),
        })
    }
}

fn ctl(addr: &str, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_nurvoicectl"))
        .args(args)
        .env("NURVOICE_SOCKET", addr)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    (out.status.success(), String::from_utf8(out.stdout).unwrap())
}

#[test]
fn pair_shows_the_ticket_as_a_qr_code_and_unpair_removes_it() {
    let dir = std::env::temp_dir().join(format!("nurvoice-ctl-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let addr = dir.join("nurvoice.sock").to_string_lossy().into_owned();
    Server::bind(&addr).unwrap().spawn(Arc::new(Pairings::default())).unwrap();

    let (ok, out) = ctl(&addr, &["pair", "iphone"]);
    assert!(ok, "{out}");
    assert!(out.contains("\nNURVOICE://PAIR/NV1ABCDEFGHIJKLMNOPQRSTUVWXYZ234567\n"), "{out}");
    assert!(out.contains("code: NV1ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"), "{out}");
    let qr: Vec<&str> = out.lines().take_while(|l| !l.is_empty()).collect();
    assert!(qr.len() > 10 && qr.iter().any(|l| l.contains('█')), "a QR code before the URI:\n{out}");
    assert!(!out.contains('\x1b'), "no colors when not a terminal");
    assert!(out.contains("within 10 minutes") && out.contains("works once"), "{out}");
    let (ok, out) = ctl(&addr, &["pair", "iphone", "--valid-for", "2h"]);
    assert!(ok && out.contains("within 2 hours"), "{out}");
    assert!(!ctl(&addr, &["pair", "iphone", "--valid-for", "3d"]).0, "not a time nurvoicectl takes");

    // A missing gateway must not silently issue the ticket on the desktop.
    let missing = Command::new(env!("CARGO_BIN_EXE_nurvoicectl"))
        .args(["pair", "automation", "--client"])
        .env("NURVOICE_SOCKET", &addr)
        .env("NURVOICE_SERVER_SOCKET", dir.join("absent.sock"))
        .output().unwrap();
    assert!(!missing.status.success() && missing.stdout.is_empty());
    assert!(ctl(&addr, &["pair", "n8n", "foreign"]).0);
    let (ok, out) = ctl(&addr, &["paired"]);
    assert!(ok);
    let list: Vec<PairedClient> = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(list.iter().map(|c| (c.name.as_str(), c.own)).collect::<Vec<_>>(), [("iphone", true), ("n8n", false)]);

    assert!(ctl(&addr, &["unpair", "iphone"]).0);
    assert!(!ctl(&addr, &["unpair", "iphone"]).0, "gone");
    let (_, out) = ctl(&addr, &["paired"]);
    let list: Vec<PairedClient> = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(list.len(), 1);
    remove_socket(&addr);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn transcribe_json_has_one_contract_on_the_daemon_and_server_sockets() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::UnixListener;
    use serde_json::json;

    let dir = std::env::temp_dir().join(format!("nurvoice-ctl-json-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let daemon = dir.join("daemon.sock");
    let server = dir.join("server.sock");
    let addr = daemon.to_str().unwrap();
    Server::bind(addr).unwrap().spawn(Arc::new(Pairings::default())).unwrap();
    let listener = UnixListener::bind(&server).unwrap();
    let http = std::thread::spawn(move || {
        let mut stream = BufReader::new(listener.accept().unwrap().0);
        let mut len = None;
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(stream.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" { break; }
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                len = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; len.unwrap()];
        stream.read_exact(&mut body).unwrap();
        assert!(String::from_utf8_lossy(&body).contains("verbose_json"));
        let answer = json!({"task":"transcribe","text":"hello","language":"en","model":"tiny","duration":1.1,
            "segments":[{"id":0,"start":0.125,"end":1.001,"text":"hello"}]}).to_string();
        write!(stream.get_mut(), "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{answer}", answer.len()).unwrap();
    });
    let audio = dir.join("audio.m4a");
    std::fs::write(&audio, b"sample").unwrap();
    let expected = json!({"text":"hello","language":"en","model":"tiny",
        "segments":[{"start_ms":125,"end_ms":1001,"text":"hello"}]});
    for options in [vec![], vec!["--server"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_nurvoicectl"))
            .args(options).arg("transcribe").arg(&audio).arg("--json")
            .env("NURVOICE_SOCKET", &daemon).env("NURVOICE_SERVER_SOCKET", &server).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(), expected);
    }
    http.join().unwrap();
    remove_socket(addr);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_join_error_never_prints_the_ticket_as_a_socket_path() {
    let ticket = "NV1ABCDEFGHIJKLMNOP";
    for args in [["join", "--server", ticket], ["--server", ticket, "join"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_nurvoicectl"))
            .args(args).env("NURVOICE_SERVER_SOCKET", "/dev/null/absent.sock")
            .output().unwrap();
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains(ticket));
        assert!(out.stdout.is_empty());
    }
}
