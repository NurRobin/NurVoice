//! Transcribes one audio file on the node of a pairing ticket from the
//! outside: the client has no IP transport, so the request can only travel
//! through the ticket's relay (as a phone away from home would). Prints the
//! transcript, the time from upload to answer and the path used.
//!
//!   NV_TICKET_FILE=ticket.txt cargo run --release -p nurvoice-net \
//!       --example ticket_transcribe -- clip.wav [language]
//!
//! The ticket file holds the `NV1...` or `nurvoice://pair/...` form on its
//! first line; it carries a token, so keep it private.

use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::Full;
use hyper::Request;
use iroh::SecretKey;
use nurvoice_net::client::read_body;
use nurvoice_net::p2p::{P2p, P2pConfig, endpoint_addr};
use nurvoice_net::relay::RelayPolicy;
use nurvoice_proto::endpoints::{AUTHORIZATION, TRANSCRIPTIONS};
use nurvoice_proto::pairing::PairingTicket;

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let ticket_file = std::env::var("NV_TICKET_FILE").expect("NV_TICKET_FILE");
    let text = std::fs::read_to_string(&ticket_file).expect("read ticket file");
    let ticket =
        PairingTicket::decode(text.lines().next().unwrap_or_default()).expect("pairing ticket");
    let mut args = std::env::args().skip(1);
    let audio_path = args.next().expect("audio file");
    let language = args.next();
    let audio = std::fs::read(&audio_path).expect("read audio");

    let iroh = ticket
        .iroh
        .as_ref()
        .expect("the ticket names no iroh endpoint");
    let relays =
        RelayPolicy::parse_urls(iroh.relays.iter().map(String::as_str)).expect("relay urls");
    assert!(!relays.is_empty(), "the ticket names no relay");
    let mut cfg = P2pConfig::new(SecretKey::generate());
    cfg.relays = RelayPolicy::only(relays.clone());
    cfg.direct = false;
    let p2p = P2p::bind(cfg).await.expect("bind endpoint");
    let addr = endpoint_addr(iroh, &relays, &[]).expect("node address");
    println!(
        "node {} ({}) via {:?}",
        ticket.name,
        addr.id.fmt_short(),
        iroh.relays
    );

    let boundary = "nurvoice-probe-boundary";
    let mut body = Vec::with_capacity(audio.len() + 512);
    let name = std::path::Path::new(&audio_path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "audio.wav".into());
    let mut field = |k: &str, v: &str| {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                .as_bytes(),
        );
    };
    field("response_format", "verbose_json");
    if let Some(l) = &language {
        field("language", l);
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&audio);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let started = Instant::now();
    let req = Request::post(TRANSCRIPTIONS)
        .header(AUTHORIZATION, format!("Bearer {}", ticket.token))
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Full::new(Bytes::from(body)))
        .expect("request");
    let resp = tokio::time::timeout(Duration::from_secs(300), p2p.send(addr.clone(), req))
        .await
        .expect("answer in time")
        .expect("send");
    let status = resp.status();
    let answer = read_body(resp, 16 << 20).await.expect("read answer");
    let elapsed = started.elapsed();
    println!("status {status} after {:.2} s", elapsed.as_secs_f64());
    let json: serde_json::Value = serde_json::from_slice(&answer).unwrap_or_else(|_| {
        serde_json::Value::String(String::from_utf8_lossy(&answer).into_owned())
    });
    for k in ["text", "language", "duration", "model"] {
        if let Some(v) = json.get(k) {
            println!("{k}: {v}");
        }
    }
    if json.get("text").is_none() {
        println!("{json}");
    }
    for p in p2p.paths_to(addr.id).unwrap_or_default() {
        println!("path {p:?}");
    }
    p2p.close().await;
    assert!(status.is_success(), "node answered {status}");
}
