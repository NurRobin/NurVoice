//! The release lookup against a small HTTP server inside the test: an
//! answer, 404 (nothing published, or a private repository), a server that
//! never answers, and a broken body.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

use nurvoice_models::release::{Release, ReleaseError, latest_release};

fn server() -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            std::thread::spawn(move || {
                let mut r = BufReader::new(c.try_clone().unwrap());
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                }
                let (status, body) = match path.as_str() {
                    "/ok" => ("200 OK", r#"{"tag_name":"v0.2.0","html_url":"https://example.com/releases/tag/v0.2.0"}"#),
                    "/broken" => ("200 OK", r#"{"tag_name":"v0."#),
                    "/silent" => {
                        std::thread::sleep(Duration::from_secs(10));
                        return;
                    }
                    _ => ("404 Not Found", r#"{"message":"Not Found"}"#),
                };
                let mut c = c;
                let _ = write!(c, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            });
        }
    });
    base
}

#[test]
fn the_newest_release_and_every_failure() {
    let base = server();
    let t = Duration::from_secs(5);
    assert_eq!(
        latest_release(&format!("{base}/ok"), t).unwrap(),
        Release { version: "0.2.0".into(), page: "https://example.com/releases/tag/v0.2.0".into() }
    );
    assert!(matches!(latest_release(&format!("{base}/repos/x/y/releases/latest"), t), Err(ReleaseError::NotFound)));
    assert!(matches!(latest_release(&format!("{base}/broken"), t), Err(ReleaseError::Parse(_))));
    let start = Instant::now();
    let e = latest_release(&format!("{base}/silent"), Duration::from_millis(400)).unwrap_err();
    assert!(matches!(&e, ReleaseError::Net(m) if m.contains("no answer within 0.4 s")), "{e:?}");
    assert!(start.elapsed() < Duration::from_secs(3), "the timeout holds: {:?}", start.elapsed());
    // nobody listens there
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = format!("http://{}/x", l.local_addr().unwrap());
    drop(l);
    assert!(matches!(latest_release(&dead, t), Err(ReleaseError::Net(_))));
}
