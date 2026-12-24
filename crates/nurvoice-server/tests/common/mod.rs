//! Shared pieces of the server tests: fake nodes (a real nurvoice-node with
//! an engine that "hears" the uploaded bytes), clients and the router.
//! Everything runs on 127.0.0.1 inside the test process.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Full;
use hyper::{Request, StatusCode};
use nurvoice_net::client::{Client, TcpRoute, read_body};
use nurvoice_net::route::{NodeTarget, Selector};
use nurvoice_net::server::{Framing, serve_connection};
use nurvoice_node::{
    BoxFuture, CancelToken, ClientInfo, NetHandler, Node, NodeConfig, StaticTokens, TranscribeJob,
    Transcriber,
};
use nurvoice_proto::api::{ApiError, ErrorCode, JobClass, Roles, TranscriptionVerbose};
use nurvoice_proto::sync::DeviceId;
use nurvoice_server::router::{Gate, Link, NodeEntry, Router, RouterConfig};
use nurvoice_server::tokens::ConfigTokens;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

/// The router's token on every fake node.
pub const ROUTER_TOKEN: &str = "router-at-node";
pub const PHONE: &str = "phone-token";
pub const DESK: &str = "desk-token";
pub const FOREIGN: &str = "foreign-token";
/// An own client without a paired device (a script of the user's).
pub const LOOSE: &str = "loose-token";

pub fn phone_device() -> DeviceId {
    DeviceId::from_bytes([1; 16])
}
pub fn desk_device() -> DeviceId {
    DeviceId::from_bytes([2; 16])
}

/// An engine that answers "<node>: <audio bytes>". With a gate each job
/// waits for a permit; with `fail` set it fails as if the model broke.
pub struct Fake {
    pub name: String,
    pub started: Mutex<Vec<String>>,
    /// The class each started job had on the node.
    pub class: Mutex<Vec<JobClass>>,
    pub gate: Option<Arc<Semaphore>>,
    pub fail: AtomicBool,
    pub gpu_wait: AtomicBool,
    /// Reports speaker separation in `/health`.
    pub speakers: AtomicBool,
}

impl Fake {
    pub fn new(name: &str) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            started: Mutex::default(),
            class: Mutex::default(),
            gate: None,
            gpu_wait: AtomicBool::new(false),
            fail: AtomicBool::new(false),
            speakers: AtomicBool::new(false),
        })
    }
    pub fn gated(name: &str) -> (Arc<Self>, Arc<Semaphore>) {
        let gate = Arc::new(Semaphore::new(0));
        (
            Arc::new(Self {
                name: name.into(),
                started: Mutex::default(),
                class: Mutex::default(),
                gate: Some(gate.clone()),
                gpu_wait: AtomicBool::new(false),
                fail: AtomicBool::new(false),
                speakers: AtomicBool::new(false),
            }),
            gate,
        )
    }
    pub fn started(&self) -> Vec<String> {
        self.started.lock().unwrap().clone()
    }
    pub fn classes(&self) -> Vec<JobClass> {
        self.class.lock().unwrap().clone()
    }
}

impl Transcriber for Fake {
    fn status(&self) -> nurvoice_node::BackendStatus {
        nurvoice_node::BackendStatus {
            model: Some(nurvoice_proto::api::ModelStatus {
                name: "fake".into(),
                loaded: true,
                backend: None,
                speakers: self.speakers.load(Ordering::SeqCst),
            }),
            vram: None,
        }
    }

    fn transcribe<'a>(
        &'a self,
        job: &'a TranscribeJob,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Box::pin(async move {
            let audio = String::from_utf8_lossy(&job.audio.bytes).to_string();
            self.started.lock().unwrap().push(audio.clone());
            self.class.lock().unwrap().push(job.class);
            if self.fail.load(Ordering::SeqCst) {
                return Err(ApiError::new(ErrorCode::ModelUnavailable, "model crashed"));
            }
            if let Some(gate) = &self.gate {
                if self.gpu_wait.load(Ordering::SeqCst) {
                    job.progress.set_gpu_wait(Some("busy".into()));
                    job.progress.mark(nurvoice_proto::timeline::Reason::WaitingGpu);
                }
                tokio::select! {
                    p = gate.acquire() => p.unwrap().forget(),
                    _ = cancel.cancelled() => return Err(ApiError::new(ErrorCode::Cancelled, "cancelled")),
                }
            }
            let text = format!("{}: {audio}", self.name);
            Ok(TranscriptionVerbose {
                task: "transcribe".into(),
                language: "de".into(),
                duration: 1.0,
                text: text.clone(),
                segments: Vec::new(),
                words: None,
                model: Some("fake".into()),
                job_id: Some(job.id),
                recording: None,
            })
        })
    }
}

/// A node on a loopback port. `kill` drops the listener and every open
/// connection at once, as if the machine went away.
pub struct FakeNode {
    pub node: Node,
    pub engine: Arc<Fake>,
    pub addr: SocketAddr,
    pub device: DeviceId,
    server: JoinHandle<()>,
}

impl FakeNode {
    pub async fn start(engine: Arc<Fake>, device_byte: u8) -> Self {
        Self::start_measured(engine, device_byte, None).await
    }

    /// A node whose measured rate is `rate` audio seconds per second.
    pub async fn start_measured(engine: Arc<Fake>, device_byte: u8, rate: Option<f64>) -> Self {
        Self::with_notifier(engine, device_byte, rate, None).await
    }

    pub async fn with_notifier(
        engine: Arc<Fake>, device_byte: u8, rate: Option<f64>, notifier: Option<nurvoice_node::Notifier>,
    ) -> Self {
        let speeds = Arc::new(nurvoice_node::SpeedBook::in_memory());
        if let Some(rate) = rate {
            speeds.record_benchmark("fake", rate * 10.0, 10.0, 1);
        }
        let device = DeviceId::from_bytes([device_byte; 16]);
        let mut cfg = NodeConfig::new(device, engine.name.clone(), Roles::COMPUTE);
        // stands in for a node on the router's own machine as well, which
        // a loopback fallback reaches without a token
        cfg.loopback_without_token = true;
        let node = Node::builder(cfg)
            .tokens(Arc::new(
                StaticTokens::new()
                    .with(ROUTER_TOKEN, ClientInfo::own("router"))
                    .with(FOREIGN, ClientInfo::foreign("gateway")),
            ))
            .transcriber(engine.clone())
            .speeds(speeds);
        let node = match notifier {
            Some(n) => node.notifier(n),
            None => node,
        }.build();
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let server = tokio::spawn(serve_killable(l, node.net_handler()));
        FakeNode {
            node,
            engine,
            addr,
            device,
            server,
        }
    }

    pub fn kill(&self) {
        self.server.abort();
    }

    pub fn target(&self) -> NodeTarget {
        NodeTarget {
            device: self.device,
            token: ROUTER_TOKEN.into(),
            urls: vec![format!("http://{}", self.addr)],
            tls_sha256: None,
            iroh: None,
        }
    }

    pub fn entry(&self) -> NodeEntry {
        NodeEntry {
            name: self.engine.name.clone(),
            link: Link::Remote {
                target: self.target(),
                foreign_token: None,
            },
            own: true,
        }
    }
}

/// Like `nurvoice_net::server::serve_tcp`, but the connections live in a
/// set owned by this task: aborting it closes all of them.
async fn serve_killable(l: TcpListener, h: NetHandler) {
    let mut conns = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            a = l.accept() => {
                let Ok((s, addr)) = a else { continue };
                conns.spawn(serve_connection(s, nurvoice_net::Peer::Tcp(addr), Framing::KeepAlive, h.clone()));
            }
            Some(_) = conns.join_next() => {}
        }
    }
}

pub fn client_tokens() -> ConfigTokens {
    let mut t = ConfigTokens::new()
        .with(
            PHONE,
            ClientInfo {
                device: Some(phone_device()),
                ..ClientInfo::own("phone")
            },
        )
        .with(
            DESK,
            ClientInfo {
                device: Some(desk_device()),
                ..ClientInfo::own("desk")
            },
        )
        .with(FOREIGN, ClientInfo::foreign("n8n"))
        .with(LOOSE, ClientInfo::own("script"));
    t.set_admin("desk");
    t
}

pub fn gate(tokens: &Arc<ConfigTokens>) -> Gate {
    Gate {
        tokens: tokens.clone(),
        local_without_token: true,
    }
}

/// Router settings that keep the tests quick.
pub fn quick() -> RouterConfig {
    RouterConfig {
        health_timeout: Duration::from_millis(500),
        health_ttl: Duration::from_millis(200),
        down_for: Duration::from_secs(30),
        ..RouterConfig::default()
    }
}

/// A server with the router role in front of `nodes`, on a loopback port.
pub struct RouterServer {
    pub router: Router,
    pub route: TcpRoute,
    server: JoinHandle<std::io::Result<()>>,
}

impl Drop for RouterServer {
    fn drop(&mut self) {
        self.server.abort();
    }
}

pub async fn router_server(nodes: Vec<NodeEntry>, cfg: RouterConfig) -> RouterServer {
    let node = Node::builder(NodeConfig::new(
        DeviceId::from_bytes([9; 16]),
        "router",
        Roles::ROUTER,
    ));
    router_server_of(node.tokens(Arc::new(client_tokens())).build(), nodes, cfg).await
}

/// The router role in front of `nodes` on the server of `node`.
pub async fn router_server_of(node: Node, nodes: Vec<NodeEntry>, cfg: RouterConfig) -> RouterServer {
    let tokens = Arc::new(client_tokens());
    let g = gate(&tokens);
    let router = Router::new(cfg, nodes, Selector::new(Client::default()), g.clone());
    let app = nurvoice_server::app::compose(&node, Some(&router), None, g, tokens);
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let server = tokio::spawn(nurvoice_net::server::serve_tcp(
        l,
        NetHandler::for_router(app),
    ));
    RouterServer {
        router,
        route: TcpRoute::parse(&format!("http://{addr}"), None).unwrap(),
        server,
    }
}

pub fn multipart(fields: &[(&str, &str)], file: &[u8]) -> (String, Vec<u8>) {
    let boundary = "server-test-boundary";
    let mut body = Vec::new();
    for (k, v) in fields {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.ogg\"\r\nContent-Type: audio/ogg\r\n\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(file);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: hyper::HeaderMap,
    pub body: Bytes,
}

impl Reply {
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("not JSON ({e}): {}", self.text()))
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

pub async fn send(route: &TcpRoute, req: Request<Full<Bytes>>) -> Reply {
    let resp = route.send(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = read_body(resp, 64 << 20).await.unwrap();
    Reply {
        status,
        headers,
        body,
    }
}

pub fn request(method: &str, path: &str, token: Option<&str>) -> hyper::http::request::Builder {
    let mut b = Request::builder().method(method).uri(path);
    if let Some(t) = token {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    b
}

/// `POST /v1/audio/transcriptions` with `audio` as the file.
pub async fn upload(
    route: &TcpRoute,
    token: Option<&str>,
    fields: &[(&str, &str)],
    audio: &[u8],
) -> Reply {
    upload_with(route, token, fields, audio, &[]).await
}

pub async fn upload_with(
    route: &TcpRoute,
    token: Option<&str>,
    fields: &[(&str, &str)],
    audio: &[u8],
    headers: &[(&str, String)],
) -> Reply {
    let (ct, body) = multipart(fields, audio);
    let mut b = request("POST", "/v1/audio/transcriptions", token).header("content-type", ct);
    for (k, v) in headers {
        b = b.header(*k, v);
    }
    send(route, b.body(Full::new(Bytes::from(body))).unwrap()).await
}

pub async fn get(route: &TcpRoute, path: &str, token: Option<&str>) -> Reply {
    send(
        route,
        request("GET", path, token)
            .body(Full::new(Bytes::new()))
            .unwrap(),
    )
    .await
}

/// Waits (up to 10 s) until `f` holds.
pub async fn until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..1000 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}
