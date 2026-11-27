//! The node on real transports: loopback TCP, TLS with a pinned
//! self-signed certificate, a Unix socket and a generic byte stream (as an
//! iroh stream is; iroh itself is tested in nurvoice-net).

mod common;

use std::sync::Arc;

use bytes::Bytes;
use common::*;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::rt::TokioIo;
use nurvoice_node::Peer;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

/// One HTTP/1.1 request on `io`; status and body.
async fn send<I>(io: I, req: Request<Full<Bytes>>) -> (u16, String)
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut s, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io))
        .await
        .unwrap();
    tokio::spawn(conn);
    let resp = s.send_request(req).await.unwrap();
    let status = resp.status().as_u16();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

fn health(token: Option<&str>) -> Request<Full<Bytes>> {
    let mut b = Request::get("/health").header("host", "localhost");
    if let Some(t) = token {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    b.body(Full::new(Bytes::new())).unwrap()
}

fn transcribe(audio: &[u8]) -> Request<Full<Bytes>> {
    let (ct, body) = multipart(&[("response_format", "text")], Some(audio));
    Request::post("/v1/audio/transcriptions")
        .header("host", "localhost")
        .header("content-type", ct)
        .body(Full::new(Bytes::from(body)))
        .unwrap()
}

#[tokio::test]
async fn loopback_tcp_needs_a_token_unless_configured() {
    let mut cfg = config();
    cfg.loopback_without_token = true;
    let open = nurvoice_node::Node::builder(cfg)
        .tokens(tokens())
        .transcriber(Arc::new(Fake::default()))
        .build();
    for (n, tokenless) in [(node(Arc::new(Fake::default())), false), (open, true)] {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            n.serve(l, async {
                let _ = stopped.await;
            })
            .await
        });
        let (status, body) = send(TcpStream::connect(addr).await.unwrap(), transcribe(b"lokal")).await;
        if tokenless {
            assert_eq!((status, body.as_str()), (200, "lokal\n"));
        } else {
            assert_eq!(status, 401, "{body}");
        }
        let mut req = transcribe(b"mit Token");
        req.headers_mut()
            .insert("authorization", format!("Bearer {OWN}").parse().unwrap());
        let (status, body) = send(TcpStream::connect(addr).await.unwrap(), req).await;
        assert_eq!((status, body.as_str()), (200, "mit Token\n"));
        let (_, body) = send(TcpStream::connect(addr).await.unwrap(), health(None)).await;
        assert_eq!(body.contains("\"device\""), tokenless, "health without a token: {body}");
        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn any_stream_counts_as_network() {
    let n = node(Arc::new(Fake::default()));
    let (client, server) = tokio::io::duplex(1 << 16);
    let n2 = n.clone();
    tokio::spawn(async move { n2.serve_connection(server, Peer::network()).await });
    let (mut s, conn) = hyper::client::conn::http1::handshake(TokioIo::new(client))
        .await
        .unwrap();
    tokio::spawn(conn);
    // keep-alive: several requests on the one stream
    let resp = s.send_request(transcribe(b"x")).await.unwrap();
    assert_eq!(resp.status(), 401);
    resp.into_body().collect().await.unwrap();
    let mut req = transcribe(b"ueber iroh");
    req.headers_mut()
        .insert("authorization", format!("Bearer {OWN}").parse().unwrap());
    let resp = s.send_request(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"ueber iroh\n");
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_is_local() {
    let n = node(Arc::new(Fake::default()));
    let dir = std::env::temp_dir().join(format!("nurvoice-node-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("node.sock");
    let _ = std::fs::remove_file(&path);
    let l = tokio::net::UnixListener::bind(&path).unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let n2 = n.clone();
    let server = tokio::spawn(async move {
        n2.serve(l, async {
            let _ = stopped.await;
        })
        .await
    });
    let io = tokio::net::UnixStream::connect(&path).await.unwrap();
    let (status, body) = send(io, transcribe(b"socket")).await;
    assert_eq!((status, body.as_str()), (200, "socket\n"));
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(feature = "tls")]
#[tokio::test]
async fn tls_with_a_pinned_certificate() {
    use nurvoice_node::tls::{cert_sha256, pinned_client_config, server_config};
    use rustls::pki_types::ServerName;

    let ck = rcgen::generate_simple_self_signed(vec!["nurvoice.local".into()]).unwrap();
    let cfg = server_config(
        ck.cert.pem().as_bytes(),
        ck.signing_key.serialize_pem().as_bytes(),
    )
    .unwrap();
    let pin = cert_sha256(ck.cert.der());

    let n = node(Arc::new(Fake::default()));
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let n2 = n.clone();
    let server = tokio::spawn(async move {
        n2.serve_tls(l, cfg, async {
            let _ = stopped.await;
        })
        .await
    });

    let connect = |pin: [u8; 32]| async move {
        let tcp = TcpStream::connect(addr).await.unwrap();
        // the name does not matter, the pin does
        let name = ServerName::try_from("anything.example").unwrap();
        tokio_rustls::TlsConnector::from(pinned_client_config(pin))
            .connect(name, tcp)
            .await
    };
    let tls = connect(pin).await.unwrap();
    let (status, body) = send(tls, health(Some(OWN))).await;
    assert_eq!(status, 200);
    assert!(body.contains("\"name\":\"test-node\""));
    // TLS is the network listener, even over loopback: no token, no access
    let tls = connect(pin).await.unwrap();
    let (status, body) = send(tls, health(None)).await;
    assert_eq!(status, 200);
    assert!(!body.contains("test-node"), "only the public health without a token: {body}");
    let mut wrong = pin;
    wrong[0] ^= 1;
    assert!(
        connect(wrong).await.is_err(),
        "another certificate is refused"
    );
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}
