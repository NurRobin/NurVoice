//! Checks a deployed relay from the outside: two endpoints without any IP
//! transport (so the relay is the only possible path) connect through the
//! relay, exchange one request and its answer, and report the path used.
//!
//!   NV_RELAY_URL=https://relay.example/ cargo run -p nurvoice-net --example relay_probe

use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, RelayMode, RelayUrl, SecretKey};
use std::time::Duration;

const ALPN: &[u8] = b"nurvoice/relay-probe";

async fn relay_only(url: &RelayUrl, accept: bool) -> Endpoint {
    let mut b = Endpoint::builder(presets::Minimal)
        .secret_key(SecretKey::generate())
        .relay_mode(RelayMode::custom([url.clone()]))
        .clear_ip_transports();
    if accept {
        b = b.alpns(vec![ALPN.to_vec()]);
    }
    b.bind().await.expect("bind endpoint")
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let url: RelayUrl = std::env::var("NV_RELAY_URL")
        .expect("NV_RELAY_URL")
        .parse()
        .expect("relay url");
    let limit = Duration::from_secs(30);

    let server = relay_only(&url, true).await;
    let client = relay_only(&url, false).await;
    tokio::time::timeout(limit, server.online())
        .await
        .expect("server reaches the relay");
    tokio::time::timeout(limit, client.online())
        .await
        .expect("client reaches the relay");
    println!("both endpoints online at {url}");

    let s = server.clone();
    tokio::spawn(async move {
        let conn = s.accept().await.expect("incoming").await.expect("accept");
        let (mut send, mut recv) = conn.accept_bi().await.expect("stream");
        let req = recv.read_to_end(1 << 16).await.expect("read request");
        let mut answer = b"echo: ".to_vec();
        answer.extend_from_slice(&req);
        send.write_all(&answer).await.expect("write answer");
        send.finish().expect("finish");
        conn.closed().await;
    });

    // Only the server's id and its relay: no IP address to try.
    let addr = EndpointAddr::new(server.id()).with_relay_url(url.clone());
    let conn = tokio::time::timeout(limit, client.connect(addr, ALPN))
        .await
        .expect("connect in time")
        .expect("connect");
    let (mut send, mut recv) = conn.open_bi().await.expect("open stream");
    send.write_all(b"ping over relay").await.expect("write");
    send.finish().expect("finish");
    let answer = tokio::time::timeout(limit, recv.read_to_end(1 << 16))
        .await
        .expect("answer in time")
        .expect("read answer");
    let answer = String::from_utf8(answer).expect("utf-8");
    println!("answer: {answer}");
    assert_eq!(answer, "echo: ping over relay");

    let paths = conn.paths();
    let mut relay_selected = false;
    for p in paths.iter() {
        println!(
            "path {:?} relay={} selected={}",
            p.remote_addr(),
            p.is_relay(),
            p.is_selected()
        );
        assert!(!p.is_ip(), "an IP path appeared");
        relay_selected |= p.is_relay() && p.is_selected();
    }
    assert!(relay_selected, "the relay path carries the data");
    conn.close(0u32.into(), b"done");
    client.close().await;
    server.close().await;
    println!("relay probe ok");
}
