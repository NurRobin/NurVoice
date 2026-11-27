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
                list.push(PairedClient { name: name.clone(), own, created_at: 1, last_seen: None });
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
