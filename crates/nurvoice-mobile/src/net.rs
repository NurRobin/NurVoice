//! Talking to the node from the core itself (foreground): route choice,
//! JSON requests, sync rounds and resumable blob uploads over whichever way
//! works, iroh included. Background transfers are the app's job
//! ([`crate::transfer`]); this module is for when the app is open.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Frame, SizeHint};
use hyper::header::{CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE};
use hyper::{HeaderMap, Method, Request, StatusCode};
use nurvoice_net::client::{Client, Route, read_body};
use nurvoice_net::discovery::Found;
use nurvoice_net::route::{Attempt, Failure, NodeTarget, PathKind as NetPathKind, Selected};
use nurvoice_proto::api::{ErrorBody, Roles};
use nurvoice_proto::endpoints::{AUTHORIZATION, DEVICE_HEADER, UPLOAD_LENGTH, UPLOAD_OFFSET};
use nurvoice_proto::pairing::fingerprint_hex;
use nurvoice_proto::sync::{BlobHash, BlobHasher, DeviceId};

use crate::MobileError;
use crate::pairing::roles_of;
use crate::types::{HostInfo, LanService, PathKind, RouteInfo};

/// Largest JSON answer read (sync rounds carry up to a few hundred ops).
pub const JSON_LIMIT: usize = 32 * 1024 * 1024;

/// A working way to the active node.
#[derive(Clone, Debug)]
pub struct Link {
    pub client: Client,
    pub route: Route,
    pub target: NodeTarget,
    pub info: RouteInfo,
}

pub fn path_kind(k: NetPathKind) -> PathKind {
    match k {
        NetPathKind::Lan => PathKind::HomeNetwork,
        NetPathKind::Url => PathKind::Url,
        NetPathKind::Iroh => PathKind::Iroh,
    }
}

pub fn host_info(x: &nurvoice_proto::api::Host) -> HostInfo {
    let h = x.health.as_ref();
    HostInfo {
        name: x.name.clone(),
        reachable: h.is_some(),
        node_name: h.and_then(|h| h.name.clone()),
        device: h.and_then(|h| h.device).map(|d| d.to_string()),
        roles: h.map(|h| roles_of(h.roles)).unwrap_or_default(),
        model: h.and_then(|h| h.model.as_ref()).map(|m| m.name.clone()),
        speakers: h.is_some_and(|h| h.speakers()),
        queue_len: h.map_or(0, |h| h.queue_len),
        busy: h.is_some_and(|h| h.dictation_active || h.running.is_some()),
        seen_ms: x.seen_ms,
    }
}

pub fn route_info(sel: &Selected, now_ms: u64) -> RouteInfo {
    let (base_url, pin) = match &sel.route {
        Route::Tcp(t) => (Some(t.url()), t.pin.as_ref().map(fingerprint_hex)),
        Route::Iroh(_) => (None, None),
    };
    let h = &sel.health;
    RouteInfo {
        path: path_kind(sel.kind),
        iroh_direct: None,
        route: sel.route.to_string(),
        base_url,
        pinned_sha256: pin,
        node_name: h.name.clone().unwrap_or_default(),
        roles: roles_of(h.roles),
        queue_len: h.queue_len,
        busy: sel.busy(),
        model: h.model.as_ref().map(|m| m.name.clone()),
        speakers: h.speakers(),
        hosts: h.hosts.iter().map(host_info).collect(),
        checked_ms: now_ms,
        tried: sel.attempts.iter().map(attempt_text).collect(),
    }
}

/// One failed way as text, the same for every platform's details view:
/// `<way> <route>: <code>` with the cause's own words in brackets where
/// there are any, e.g. `lan https://192.0.2.20:7473: timeout` or
/// `iroh iroh:ab12…: unreachable (no relay)`. `<way>` is `lan`, `url` or
/// `iroh`; `<code>` is one of `config`, `no_route`, `unreachable`,
/// `timeout`, `pin_mismatch`, `token_invalid`, `wrong_node`, `busy`,
/// `protocol`.
pub fn attempt_text(a: &Attempt) -> String {
    let way = match a.kind {
        NetPathKind::Lan => "lan",
        NetPathKind::Url => "url",
        NetPathKind::Iroh => "iroh",
    };
    let (code, detail) = match &a.failure {
        Failure::Config(m) => ("config", Some(m.clone())),
        Failure::NoRoute(m) => ("no_route", Some(m.clone())),
        Failure::Unreachable(m) => ("unreachable", Some(m.clone())),
        Failure::Timeout => ("timeout", None),
        Failure::PinMismatch => ("pin_mismatch", None),
        Failure::TokenInvalid => ("token_invalid", None),
        Failure::WrongNode(d) => ("wrong_node", d.map(|d| d.to_string())),
        Failure::Busy { retry_after_s } => ("busy", retry_after_s.map(|s| format!("{s} s"))),
        Failure::Protocol(m) => ("protocol", Some(m.clone())),
    };
    match detail.filter(|d| !d.trim().is_empty()) {
        Some(d) => format!("{way} {}: {code} ({})", a.route, d.trim()),
        None => format!("{way} {}: {code}", a.route),
    }
}

/// A Bonjour result from the app in the form the route selector takes.
pub fn found(s: &LanService) -> Option<Found> {
    let device = DeviceId::parse(&s.device).ok()?;
    let mut addrs: Vec<SocketAddr> = s.addrs.iter().filter_map(|a| a.parse().ok()).collect();
    addrs.sort_by_key(|a| (a.is_ipv6(), *a));
    Some(Found {
        device,
        instance: s.instance.clone(),
        roles: Roles::from_csv(&s.roles),
        proto: s.proto,
        fingerprint_short: s.fingerprint_short.clone(),
        addrs,
    })
}

/// A response read whole.
#[derive(Debug)]
pub struct Answer {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Answer {
    pub fn ok(&self) -> bool {
        self.status.is_success()
    }

    pub fn json<T: serde::de::DeserializeOwned>(&self) -> Result<T, MobileError> {
        serde_json::from_slice(&self.body).map_err(|e| MobileError::Http {
            status: self.status.as_u16(),
            message: format!("unexpected answer: {e}"),
        })
    }

    pub fn header_u64(&self, name: &str) -> Option<u64> {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok())
    }

    /// The API error of a non-2xx answer.
    pub fn error(&self) -> MobileError {
        let message = serde_json::from_slice::<ErrorBody>(&self.body)
            .map(|b| b.error.message)
            .unwrap_or_else(|_| {
                String::from_utf8_lossy(&self.body)
                    .chars()
                    .take(200)
                    .collect()
            });
        MobileError::Http {
            status: self.status.as_u16(),
            message,
        }
    }
}

impl Link {
    fn request(&self, method: Method, path: &str) -> hyper::http::request::Builder {
        Request::builder()
            .method(method)
            .uri(path)
            .header(AUTHORIZATION, format!("Bearer {}", self.target.token))
    }

    pub async fn send<B>(&self, req: Request<B>, limit: usize) -> Result<Answer, MobileError>
    where
        B: Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<nurvoice_net::BoxError>,
    {
        let resp = self
            .client
            .send(&self.route, req)
            .await
            .map_err(|e| MobileError::Network {
                message: e.to_string(),
            })?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = read_body(resp, limit)
            .await
            .map_err(|e| MobileError::Network {
                message: e.to_string(),
            })?;
        Ok(Answer {
            status,
            headers,
            body,
        })
    }

    /// `method path` with a JSON body (or none) and this device's id.
    pub async fn json(
        &self,
        method: Method,
        path: &str,
        device: DeviceId,
        body: Option<Vec<u8>>,
    ) -> Result<Answer, MobileError> {
        let mut b = self
            .request(method, path)
            .header(DEVICE_HEADER, device.to_string());
        if body.is_some() {
            b = b.header(CONTENT_TYPE, "application/json");
        }
        let req = b
            .body(Full::new(Bytes::from(body.unwrap_or_default())))
            .map_err(invalid)?;
        self.send(req, JSON_LIMIT).await
    }

    /// Sends a file as the body (a multipart upload staged on disk).
    pub async fn post_file(
        &self,
        path: &str,
        content_type: &str,
        extra: &[(&str, String)],
        file: PathBuf,
    ) -> Result<Answer, MobileError> {
        let body = FileBody::open(file, 0, None).map_err(io)?;
        let mut b = self
            .request(Method::POST, path)
            .header(CONTENT_TYPE, content_type)
            .header(CONTENT_LENGTH, body.remaining);
        for (k, v) in extra {
            b = b.header(*k, v);
        }
        self.send(b.body(body).map_err(invalid)?, JSON_LIMIT).await
    }

    /// Uploads a blob from a file, continuing where the node stands.
    /// Returns the bytes the node holds afterwards.
    pub async fn upload_blob(
        &self,
        device: DeviceId,
        hash: &nurvoice_proto::sync::BlobHash,
        file: PathBuf,
        size: u64,
    ) -> Result<u64, MobileError> {
        let path = nurvoice_proto::endpoints::blob_path(hash);
        let head = self.json(Method::HEAD, &path, device, None).await?;
        if !head.ok() {
            return Err(head.error());
        }
        let mut offset = head.header_u64(UPLOAD_OFFSET).unwrap_or(0);
        let mut tries = 0;
        while offset < size {
            let body = FileBody::open(file.clone(), offset, None).map_err(io)?;
            let req = self
                .request(Method::PUT, &path)
                .header(DEVICE_HEADER, device.to_string())
                .header(UPLOAD_OFFSET, offset)
                .header(UPLOAD_LENGTH, size)
                .header(CONTENT_LENGTH, body.remaining)
                .header(CONTENT_TYPE, "application/octet-stream")
                .body(body)
                .map_err(invalid)?;
            let a = self.send(req, 64 * 1024).await?;
            match a.status {
                s if s.is_success() => {
                    offset = a.header_u64(UPLOAD_OFFSET).unwrap_or(size);
                    if offset < size {
                        // the node stopped early; go on from what it has
                        tries += 1;
                    }
                }
                StatusCode::CONFLICT => {
                    offset = a.header_u64(UPLOAD_OFFSET).ok_or_else(|| a.error())?;
                    tries += 1;
                }
                _ => return Err(a.error()),
            }
            if tries > 8 {
                return Err(MobileError::Network {
                    message: "blob upload makes no progress".into(),
                });
            }
        }
        Ok(offset)
    }
}

/// Where a resumed download stands: the bytes already in the file and
/// their hash so far.
pub struct Resume {
    pub have: u64,
    pub hasher: BlobHasher,
}

impl Link {
    /// `GET path` into `out`, hashing on the way. With `from` holding the
    /// first bytes already, asks only for the rest (`Range`); a node that
    /// answers with the whole content instead has `out` emptied first. An
    /// answer longer than `limit` bytes in all is refused (by its announced
    /// length or once that many arrived). `seen` hears the bytes in `out`
    /// after each piece. Returns the hash and size of the whole content.
    pub async fn download(
        &self,
        device: DeviceId,
        path: &str,
        out: &mut File,
        limit: u64,
        from: Option<Resume>,
        mut seen: impl FnMut(u64),
    ) -> Result<(BlobHash, u64), MobileError> {
        let mut b = self
            .request(Method::GET, path)
            .header(DEVICE_HEADER, device.to_string());
        if let Some(r) = from.as_ref().filter(|r| r.have > 0) {
            b = b.header(RANGE, format!("bytes={}-", r.have));
        }
        let req = b.body(Full::new(Bytes::new())).map_err(invalid)?;
        let resp = self.client.send(&self.route, req).await.map_err(network)?;
        let status = resp.status();
        if !status.is_success() {
            let headers = resp.headers().clone();
            let body = read_body(resp, 64 * 1024).await.unwrap_or_default();
            return Err(Answer {
                status,
                headers,
                body,
            }
            .error());
        }
        let (mut hasher, mut written) = match from {
            Some(r) if r.have > 0 && status == StatusCode::PARTIAL_CONTENT => {
                let starts = resp
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.strip_prefix("bytes "))
                    .and_then(|v| v.split_once('-'))
                    .and_then(|(a, _)| a.trim().parse::<u64>().ok());
                if starts != Some(r.have) {
                    return Err(network("the node answered a different part than asked for"));
                }
                (r.hasher, r.have)
            }
            _ => {
                // the whole content: what the file held goes
                out.set_len(0).map_err(io)?;
                out.seek(SeekFrom::Start(0)).map_err(io)?;
                (BlobHasher::default(), 0)
            }
        };
        let announced = resp
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        if announced.is_some_and(|n| n.saturating_add(written) > limit) {
            return Err(too_long(limit));
        }
        let mut body = resp.into_body();
        while let Some(frame) = body.frame().await {
            let Ok(data) = frame.map_err(network)?.into_data() else {
                continue;
            };
            written += data.len() as u64;
            if written > limit {
                return Err(too_long(limit));
            }
            hasher.update(&data);
            out.write_all(&data).map_err(io)?;
            seen(written);
        }
        out.flush().map_err(io)?;
        Ok((hasher.finish(), written))
    }
}

fn too_long(limit: u64) -> MobileError {
    MobileError::Network {
        message: format!("the answer is longer than the {limit} bytes expected"),
    }
}

fn network(e: impl std::fmt::Display) -> MobileError {
    MobileError::Network {
        message: e.to_string(),
    }
}

fn invalid(e: impl std::fmt::Display) -> MobileError {
    MobileError::InvalidInput {
        message: e.to_string(),
    }
}

fn io(e: std::io::Error) -> MobileError {
    MobileError::Storage {
        message: e.to_string(),
    }
}

/// A request body read from a file in pieces. Reads are blocking, which is
/// fine for local flash storage and keeps large files out of memory.
pub struct FileBody {
    file: File,
    remaining: u64,
}

impl FileBody {
    pub fn open(path: PathBuf, offset: u64, len: Option<u64>) -> std::io::Result<Self> {
        use std::io::{Seek, SeekFrom};
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        file.seek(SeekFrom::Start(offset))?;
        let rest = size.saturating_sub(offset);
        Ok(FileBody {
            file,
            remaining: len.map_or(rest, |l| l.min(rest)),
        })
    }
}

impl Body for FileBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        if self.remaining == 0 {
            return Poll::Ready(None);
        }
        let want = self.remaining.min(256 * 1024) as usize;
        let mut buf = vec![0u8; want];
        let this = &mut *self;
        match this.file.read(&mut buf) {
            Ok(0) => Poll::Ready(Some(Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "file shrank during upload",
            )))),
            Ok(n) => {
                buf.truncate(n);
                this.remaining -= n as u64;
                Poll::Ready(Some(Ok(Frame::data(Bytes::from(buf)))))
            }
            Err(e) => Poll::Ready(Some(Err(e))),
        }
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attempt(kind: NetPathKind, route: &str, failure: Failure) -> Attempt {
        Attempt {
            kind,
            route: route.into(),
            failure,
        }
    }

    #[test]
    fn a_failed_way_reads_as_way_route_and_code() {
        let a = attempt(
            NetPathKind::Lan,
            "https://192.0.2.20:7473",
            Failure::Timeout,
        );
        assert_eq!(attempt_text(&a), "lan https://192.0.2.20:7473: timeout");
        let a = attempt(
            NetPathKind::Url,
            "https://10.0.0.5:7473",
            Failure::NoRoute("network unreachable".into()),
        );
        assert_eq!(
            attempt_text(&a),
            "url https://10.0.0.5:7473: no_route (network unreachable)"
        );
        let a = attempt(
            NetPathKind::Iroh,
            "iroh:ab12",
            Failure::Busy {
                retry_after_s: Some(30),
            },
        );
        assert_eq!(attempt_text(&a), "iroh iroh:ab12: busy (30 s)");
        let a = attempt(
            NetPathKind::Url,
            "https://x",
            Failure::Unreachable(" ".into()),
        );
        assert_eq!(attempt_text(&a), "url https://x: unreachable");
    }
}
