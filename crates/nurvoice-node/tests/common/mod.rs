//! Shared pieces of the node tests: a fake engine and request helpers.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use http_body_util::BodyExt;
use nurvoice_node::{
    BoxFuture, CancelToken, ClientInfo, Node, NodeConfig, Peer, StaticTokens, TranscribeJob,
    Transcriber,
};
use nurvoice_proto::api::{ApiError, ErrorCode, Roles, Segment, TranscriptionVerbose, Word};
use nurvoice_proto::sync::DeviceId;
use tokio::sync::Semaphore;
use tower::ServiceExt;

pub const OWN: &str = "own-token";
pub const FOREIGN: &str = "foreign-token";

/// An engine that "hears" the audio bytes as text. With a gate, each job
/// waits for one permit (or its cancellation) before it finishes.
#[derive(Default)]
pub struct Fake {
    pub started: Mutex<Vec<String>>,
    pub batches: Mutex<Vec<u64>>,
    pub gate: Option<Arc<Semaphore>>,
}

impl Fake {
    pub fn gated() -> (Arc<Self>, Arc<Semaphore>) {
        let gate = Arc::new(Semaphore::new(0));
        (
            Arc::new(Self {
                started: Mutex::default(),
                batches: Mutex::default(),
                gate: Some(gate.clone()),
            }),
            gate,
        )
    }
    pub fn started(&self) -> Vec<String> {
        self.started.lock().unwrap().clone()
    }
}

pub fn heard(text: &str) -> TranscriptionVerbose {
    TranscriptionVerbose {
        task: "transcribe".into(),
        language: "de".into(),
        duration: 1.5,
        text: text.into(),
        segments: vec![Segment {
            id: 0,
            seek: 0,
            start: 0.0,
            end: 1.5,
            text: format!(" {text}"),
            tokens: vec![1, 2],
            temperature: 0.0,
            avg_logprob: -0.2,
            compression_ratio: 1.1,
            no_speech_prob: 0.01,
            speaker: None,
        }],
        words: Some(vec![Word {
            word: text.into(),
            start: 0.0,
            end: 1.5,
        }]),
        model: Some("fake".into()),
        job_id: None,
        recording: None,
    }
}

impl Transcriber for Fake {
    fn transcribe<'a>(
        &'a self,
        job: &'a TranscribeJob,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Box::pin(async move {
            let text = String::from_utf8_lossy(&job.audio.bytes).to_string();
            self.batches.lock().unwrap().push(job.batch);
            self.started.lock().unwrap().push(text.clone());
            if let Some(gate) = &self.gate {
                job.progress.set_gpu_wait(Some("GPU busy: 72 % in the last 60 s".into()));
                tokio::select! {
                    p = gate.acquire() => p.unwrap().forget(),
                    _ = cancel.cancelled() => {
                        return Err(ApiError::new(ErrorCode::Cancelled, "cancelled"));
                    }
                }
            }
            job.progress.set(1.0);
            Ok(heard(&text))
        })
    }
}

pub fn config() -> NodeConfig {
    NodeConfig::new(
        DeviceId::from_bytes([7; 16]),
        "test-node",
        Roles::COLLECTION | Roles::COMPUTE,
    )
}

pub fn tokens() -> Arc<StaticTokens> {
    let phone = ClientInfo {
        device: Some(DeviceId::from_bytes([1; 16])),
        ..ClientInfo::own("phone")
    };
    Arc::new(
        StaticTokens::new()
            .with(OWN, phone)
            .with(FOREIGN, ClientInfo::foreign("n8n")),
    )
}

pub fn node(engine: Arc<Fake>) -> Node {
    Node::builder(config())
        .tokens(tokens())
        .transcriber(engine)
        .build()
}

/// A multipart body with the text fields and an optional file part.
pub fn multipart(fields: &[(&str, &str)], file: Option<&[u8]>) -> (String, Vec<u8>) {
    let boundary = "nurvoice-test-boundary";
    let mut body = Vec::new();
    for (k, v) in fields {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                .as_bytes(),
        );
    }
    if let Some(f) = file {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.ogg\"\r\nContent-Type: audio/ogg\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(f);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Reply {
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("not JSON ({e}): {:?}", String::from_utf8_lossy(&self.body)))
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// Who sends a test request.
#[derive(Clone, Copy)]
pub enum From {
    Local,
    Net(Option<&'static str>),
}

pub async fn call(node: &Node, from: From, mut req: Request<Body>) -> Reply {
    match from {
        From::Local => {
            req.extensions_mut().insert(Peer::local());
        }
        From::Net(token) => {
            req.extensions_mut()
                .insert(Peer::tcp("192.0.2.178:50000".parse().unwrap()));
            if let Some(t) = token {
                req.headers_mut()
                    .insert("authorization", format!("Bearer {t}").parse().unwrap());
            }
        }
    }
    let resp = node.router().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        headers,
        body,
    }
}

pub fn upload(fields: &[(&str, &str)], audio: &[u8]) -> Request<Body> {
    let (ct, body) = multipart(fields, Some(audio));
    Request::post("/v1/audio/transcriptions")
        .header("content-type", ct)
        .body(Body::from(body))
        .unwrap()
}

pub fn get(path: &str) -> Request<Body> {
    Request::get(path).body(Body::empty()).unwrap()
}
