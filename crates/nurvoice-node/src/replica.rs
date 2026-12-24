//! Sync and blob endpoints. The node only speaks HTTP here; the replica
//! (ops, version vectors, blob files) is behind [`SyncStore`] and
//! [`BlobStore`], which nurvoiced implements on its archive and a router on
//! its cache.
//!
//! Blob uploads are resumable: `HEAD /v1/blobs/{hash}` says how many bytes
//! are stored (`Upload-Offset`), `PUT` continues from exactly there with
//! `Upload-Offset` and the full `Upload-Length`. Bytes are handed to the
//! store in pieces as they arrive, so an interrupted upload keeps what came
//! through.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use http_body_util::BodyExt;
use nurvoice_proto::api::{ApiError, ErrorCode};
use nurvoice_proto::endpoints::{DEVICE_HEADER, UPLOAD_LENGTH, UPLOAD_OFFSET};
use nurvoice_proto::sync::{BlobHash, DeviceId, SyncRequest, SyncResponse};

use crate::auth::Caller;
use crate::backend::BoxFuture;
use crate::devices::DeviceBook;
use crate::error::{Failure, bad_request, not_found};
use crate::server::{Auth, Shared};

/// The caller of a sync or blob request.
#[derive(Clone, Debug, PartialEq)]
pub struct SyncCaller {
    pub caller: Caller,
    /// The `NurVoice-Device` header (equal to the request's `device` on
    /// `/v1/sync`).
    pub device: Option<DeviceId>,
}

/// One sync round as described on [`SyncRequest`]: apply the caller's ops,
/// answer with the own vector, the ops the caller lacks and wanted blobs.
pub trait SyncStore: Send + Sync + 'static {
    fn sync<'a>(
        &'a self,
        from: &'a SyncCaller,
        req: SyncRequest,
    ) -> BoxFuture<'a, Result<SyncResponse, ApiError>>;

    /// Changes whenever ops arrive, for long polls (`SyncRequest::wait`);
    /// `None`: this store answers at once.
    fn arrivals(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        None
    }
}

/// Longest a sync long poll is held, whatever the client asks.
pub const MAX_SYNC_WAIT_S: u32 = 25 * 60;

/// How much of a blob is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobStat {
    pub received: u64,
    /// The announced full size; `None` while unknown.
    pub length: Option<u64>,
}

impl BlobStat {
    pub fn complete(&self) -> bool {
        self.length == Some(self.received)
    }
}

/// Content-addressed blob storage with resumable writes.
pub trait BlobStore: Send + Sync + 'static {
    /// `None` when nothing of the blob is stored.
    fn stat<'a>(&'a self, hash: &'a BlobHash) -> BoxFuture<'a, Result<Option<BlobStat>, ApiError>>;

    /// Appends `data` at `offset`, which the node has checked against
    /// [`BlobStat::received`]. When the blob reaches `length` the store
    /// checks the SHA-256 and only then makes it readable; a mismatch is an
    /// error and drops what was stored.
    fn append<'a>(
        &'a self,
        hash: &'a BlobHash,
        offset: u64,
        length: u64,
        data: Bytes,
    ) -> BoxFuture<'a, Result<BlobStat, ApiError>>;

    /// Up to `max` bytes of a complete blob from `offset`.
    fn read<'a>(
        &'a self,
        hash: &'a BlobHash,
        offset: u64,
        max: usize,
    ) -> BoxFuture<'a, Result<Bytes, ApiError>>;
}

/// A [`BlobStore`] in memory, for tests and small caches.
#[derive(Default, Debug)]
pub struct MemoryBlobs {
    blobs: Mutex<HashMap<BlobHash, (Vec<u8>, u64)>>,
}

impl MemoryBlobs {
    pub fn new() -> Self {
        Self::default()
    }
}

impl BlobStore for MemoryBlobs {
    fn stat<'a>(&'a self, hash: &'a BlobHash) -> BoxFuture<'a, Result<Option<BlobStat>, ApiError>> {
        let m = self.blobs.lock().unwrap_or_else(|p| p.into_inner());
        let s = m.get(hash).map(|(b, len)| BlobStat {
            received: b.len() as u64,
            length: Some(*len),
        });
        Box::pin(async move { Ok(s) })
    }

    fn append<'a>(
        &'a self,
        hash: &'a BlobHash,
        offset: u64,
        length: u64,
        data: Bytes,
    ) -> BoxFuture<'a, Result<BlobStat, ApiError>> {
        let mut m = self.blobs.lock().unwrap_or_else(|p| p.into_inner());
        let (buf, len) = m.entry(*hash).or_insert_with(|| (Vec::new(), length));
        let r = if buf.len() as u64 != offset || *len != length {
            Err(ApiError::new(
                ErrorCode::Conflict,
                "offset or length does not match",
            ))
        } else {
            buf.extend_from_slice(&data);
            let stat = BlobStat {
                received: buf.len() as u64,
                length: Some(length),
            };
            if stat.complete() && BlobHash::of(buf) != *hash {
                m.remove(hash);
                Err(ApiError::new(
                    ErrorCode::Conflict,
                    "content does not match the hash",
                ))
            } else {
                Ok(stat)
            }
        };
        Box::pin(async move { r })
    }

    fn read<'a>(
        &'a self,
        hash: &'a BlobHash,
        offset: u64,
        max: usize,
    ) -> BoxFuture<'a, Result<Bytes, ApiError>> {
        let m = self.blobs.lock().unwrap_or_else(|p| p.into_inner());
        let r = match m.get(hash) {
            Some((b, len)) if b.len() as u64 == *len => {
                let start = (offset as usize).min(b.len());
                let end = start.saturating_add(max).min(b.len());
                Ok(Bytes::copy_from_slice(&b[start..end]))
            }
            _ => Err(ApiError::new(ErrorCode::NotFound, "blob not found")),
        };
        Box::pin(async move { r })
    }
}

/// Pieces handed to [`BlobStore::append`] and read by `GET`.
const CHUNK: usize = 1 << 20;

/// Sync and blobs are for the user's own devices, and not for one the
/// device list marks removed or compute-only (it gets no archive).
fn own_only(s: &Shared, c: &Caller) -> Result<(), Failure> {
    if !c.own() {
        return Err(Failure::new(
            ErrorCode::Forbidden,
            "this token may not sync",
        ));
    }
    if let (Some(book), Some(client)) = (&s.devices, c.client())
        && !book.may_sync(client)
    {
        return Err(Failure::new(
            ErrorCode::Forbidden,
            "this device takes no part in sync",
        ));
    }
    Ok(())
}

/// Whether the caller's device may be handed recordings now.
fn gives(s: &Shared, c: &Caller) -> bool {
    match (&s.devices, c.client()) {
        (Some(book), Some(client)) => book.may_receive(client.device),
        _ => true,
    }
}

/// Whether this node takes in what others share.
fn takes(s: &Shared) -> bool {
    s.devices.as_ref().is_none_or(|book| book.receives())
}

/// One round of the store within the rules of both devices. A device that
/// is to receive nothing gets no ops and may still hand over its own. A node
/// that receives nothing itself takes no ops and claims to hold what the
/// caller has, so that an older one does not send them either.
async fn round(s: &Shared, store: &dyn SyncStore, from: &SyncCaller, mut req: SyncRequest) -> Result<SyncResponse, Failure> {
    let takes = takes(s);
    let theirs = (!takes).then(|| req.have.clone());
    if !gives(s, &from.caller) {
        req.limit = Some(0);
    }
    if !takes {
        req.ops.clear();
        req.timelines.clear();
    }
    let mut resp = store.sync(from, req).await?;
    // asked again: the rule may have arrived while the store worked
    if !gives(s, &from.caller) {
        resp.ops.clear();
        resp.more = false;
    }
    if let Some(theirs) = theirs {
        resp.have.merge(&theirs);
        resp.want_blobs.clear();
        resp.timeline_clock_ms = None;
    }
    Ok(resp)
}

fn device_header(h: &HeaderMap) -> Result<Option<DeviceId>, Failure> {
    h.get(DEVICE_HEADER)
        .map(|v| {
            v.to_str()
                .ok()
                .and_then(|s| DeviceId::parse(s).ok())
                .ok_or_else(|| bad_request(format!("invalid {DEVICE_HEADER} header")))
        })
        .transpose()
}

fn u64_header(h: &HeaderMap, name: &str) -> Result<Option<u64>, Failure> {
    h.get(name)
        .map(|v| {
            v.to_str()
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .ok_or_else(|| bad_request(format!("invalid {name} header")))
        })
        .transpose()
}

fn parse_hash(s: &str) -> Result<BlobHash, Failure> {
    BlobHash::parse(s).map_err(|_| bad_request("invalid blob hash"))
}

fn sync_store(s: &Shared) -> Result<&Arc<dyn SyncStore>, Failure> {
    s.sync.as_ref().ok_or_else(|| not_found("sync"))
}

fn blob_store(s: &Shared) -> Result<&Arc<dyn BlobStore>, Failure> {
    s.blobs.as_ref().ok_or_else(|| not_found("blob storage"))
}

pub(crate) async fn post_sync(
    State(s): State<Arc<Shared>>,
    Auth(caller): Auth,
    headers: HeaderMap,
    body: Result<Bytes, axum::extract::rejection::BytesRejection>,
) -> Result<Json<SyncResponse>, Failure> {
    let by = caller.clone();
    DeviceBook::while_authorized(s.devices.as_deref(), &by, sync_round(&s, caller, headers, body)).await
}

async fn sync_round(
    s: &Arc<Shared>,
    caller: Caller,
    headers: HeaderMap,
    body: Result<Bytes, axum::extract::rejection::BytesRejection>,
) -> Result<Json<SyncResponse>, Failure> {
    own_only(s, &caller)?;
    crate::auth::local_json(&caller, &headers)?;
    let store = sync_store(s)?;
    let body = body.map_err(|e| {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            Failure::new(ErrorCode::PayloadTooLarge, "sync request too large")
        } else {
            bad_request(e.body_text())
        }
    })?;
    let req: SyncRequest = serde_json::from_slice(&body)
        .map_err(|e| bad_request(format!("invalid sync request: {e}")))?;
    if req.timelines.len() > nurvoice_proto::sync::TIMELINE_BATCH {
        return Err(bad_request("too many recording histories"));
    }
    let device = device_header(&headers)?;
    if device.is_some_and(|d| d != req.device) {
        return Err(bad_request(format!(
            "{DEVICE_HEADER} differs from the request's device"
        )));
    }
    if let Some(paired) = caller.client().and_then(|c| c.device)
        && paired != req.device
    {
        return Err(Failure::new(
            ErrorCode::Forbidden,
            "this token belongs to another device",
        ));
    }
    let from = SyncCaller {
        caller,
        device: Some(req.device),
    };
    let wait = req.wait.unwrap_or(0).min(MAX_SYNC_WAIT_S);
    let mut arrivals = (wait > 0 && req.ops.is_empty()).then(|| store.arrivals()).flatten();
    if let Some(rx) = arrivals.as_mut() {
        rx.mark_unchanged();
    }
    let again = req.clone();
    let mut resp = round(s, &**store, &from, req).await?;
    let Some(mut rx) = arrivals.filter(|_| resp.ops.is_empty() && !resp.more) else {
        return Ok(Json(resp));
    };
    // nothing for the client yet: hold the answer until there are ops for it,
    // or until the device list is a newer one than it has (no timer runs while
    // nobody waits). What stays on this node is no reason to answer: the
    // client takes empty answers for a node that does not hold them.
    let until = tokio::time::Instant::now() + std::time::Duration::from_secs(wait.into());
    let device = from.caller.client().and_then(|c| c.device);
    loop {
        let news = tokio::select! {
            r = tokio::time::timeout_at(until, rx.changed()) => match r {
                Ok(Ok(())) => false,
                _ => break,
            },
            () = DeviceBook::news_for(s.devices.as_deref(), device) => true,
        };
        // the pairing may have been removed while the answer was held:
        // a client that is no longer paired gets nothing of what came
        s.still_paired(&from.caller, &headers)?;
        own_only(s, &from.caller)?;
        if gives(s, &from.caller) {
            resp = round(s, &**store, &from, again.clone()).await?;
        }
        if news || !resp.ops.is_empty() || resp.more {
            break;
        }
    }
    Ok(Json(resp))
}

pub(crate) async fn head_blob(
    State(s): State<Arc<Shared>>,
    Auth(caller): Auth,
    Path(hash): Path<String>,
) -> Result<Response, Failure> {
    own_only(&s, &caller)?;
    let store = blob_store(&s)?;
    let hash = parse_hash(&hash)?;
    let stat = store.stat(&hash).await?;
    let mut resp = StatusCode::OK.into_response();
    let h = resp.headers_mut();
    h.insert(
        UPLOAD_OFFSET,
        HeaderValue::from(stat.map_or(0, |s| s.received)),
    );
    if let Some(len) = stat.and_then(|s| s.length) {
        h.insert(UPLOAD_LENGTH, HeaderValue::from(len));
    }
    Ok(resp)
}

fn offset_response(status: StatusCode, offset: u64) -> Response {
    let mut resp = status.into_response();
    resp.headers_mut()
        .insert(UPLOAD_OFFSET, HeaderValue::from(offset));
    resp
}

pub(crate) async fn put_blob(
    State(s): State<Arc<Shared>>,
    Auth(caller): Auth,
    Path(hash): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Failure> {
    DeviceBook::while_authorized(s.devices.as_deref(), &caller, take_blob(&s, &caller, hash, headers, body)).await
}

async fn take_blob(
    s: &Shared,
    caller: &Caller,
    hash: String,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Failure> {
    own_only(s, caller)?;
    let refused = || Failure::new(ErrorCode::Forbidden, "this device receives no recordings");
    if !takes(s) {
        return Err(refused());
    }
    let store = blob_store(s)?;
    let hash = parse_hash(&hash)?;
    let offset = u64_header(&headers, UPLOAD_OFFSET)?.unwrap_or(0);
    let length = u64_header(&headers, UPLOAD_LENGTH)?.ok_or_else(|| {
        bad_request(format!("{UPLOAD_LENGTH} is required"))
            .0
            .with_param(UPLOAD_LENGTH)
    })?;
    if length > s.cfg.max_upload_bytes as u64 {
        return Err(Failure::new(ErrorCode::PayloadTooLarge, "blob too large"));
    }
    let stat = store.stat(&hash).await?;
    let received = stat.map_or(0, |s| s.received);
    if stat.is_some_and(|s| s.complete()) {
        // already here: nothing to do, whatever the client sends
        return Ok(offset_response(StatusCode::NO_CONTENT, received));
    }
    if offset != received || stat.and_then(|s| s.length).is_some_and(|l| l != length) {
        let mut f = Failure::new(
            ErrorCode::Conflict,
            format!("upload continues at {received}"),
        );
        f.0.param = Some(UPLOAD_OFFSET.into());
        let mut resp = f.into_response();
        resp.headers_mut()
            .insert(UPLOAD_OFFSET, HeaderValue::from(received));
        return Ok(resp);
    }
    let mut at = offset;
    let mut buf = Vec::with_capacity(CHUNK.min(length.saturating_sub(offset) as usize));
    let mut body = body;
    loop {
        let frame = match body.frame().await {
            None => break,
            Some(Ok(f)) => f,
            Some(Err(e)) => {
                // the connection broke: keep what is complete, the client resumes
                log::info!("blob upload {hash} interrupted at {at}: {e}");
                if !buf.is_empty() {
                    store.append(&hash, at, length, Bytes::from(buf)).await?;
                }
                return Err(bad_request("upload interrupted"));
            }
        };
        let Ok(data) = frame.into_data() else {
            continue;
        };
        if at + (buf.len() + data.len()) as u64 > length {
            return Err(bad_request(format!("body exceeds {UPLOAD_LENGTH}")));
        }
        buf.extend_from_slice(&data);
        if buf.len() >= CHUNK {
            if !takes(s) {
                return Err(refused());
            }
            let n = buf.len() as u64;
            store
                .append(&hash, at, length, Bytes::from(std::mem::take(&mut buf)))
                .await?;
            at += n;
        }
    }
    if !buf.is_empty() {
        let n = buf.len() as u64;
        store.append(&hash, at, length, Bytes::from(buf)).await?;
        at += n;
    }
    Ok(offset_response(StatusCode::NO_CONTENT, at))
}

/// `Range: bytes=a-b` / `bytes=a-` / `bytes=-n` against a blob of `len`.
fn parse_range(v: &str, len: u64) -> Option<(u64, u64)> {
    let spec = v.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (start, end) = match (a.trim(), b.trim()) {
        ("", n) => {
            let n: u64 = n.parse().ok()?;
            (len.saturating_sub(n), len.checked_sub(1)?)
        }
        (a, "") => (a.parse().ok()?, len.checked_sub(1)?),
        (a, b) => (
            a.parse().ok()?,
            b.parse::<u64>().ok()?.min(len.checked_sub(1)?),
        ),
    };
    (start <= end && end < len).then_some((start, end))
}

pub(crate) async fn get_blob(
    State(s): State<Arc<Shared>>,
    Auth(caller): Auth,
    Path(hash): Path<String>,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    own_only(&s, &caller)?;
    if !gives(&s, &caller) {
        return Err(Failure::new(ErrorCode::Forbidden, "the caller's device receives no recordings"));
    }
    let store = Arc::clone(blob_store(&s)?);
    let hash = parse_hash(&hash)?;
    let len = match store.stat(&hash).await? {
        Some(st) if st.complete() => st.received,
        _ => return Err(not_found("blob")),
    };
    let range = match headers.get(RANGE).and_then(|v| v.to_str().ok()) {
        None => None,
        Some(v) => match parse_range(v, len) {
            Some(r) => Some(r),
            None => {
                let mut resp = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                resp.headers_mut().insert(
                    CONTENT_RANGE,
                    HeaderValue::from_str(&format!("bytes */{len}")).expect("ascii"),
                );
                return Ok(resp);
            }
        },
    };
    let (start, end_incl) = range.unwrap_or((0, len.saturating_sub(1)));
    let count = if len == 0 { 0 } else { end_incl - start + 1 };
    let stream = futures_util::stream::unfold((start, count), move |(at, left)| {
        let store = Arc::clone(&store);
        // the device may be removed or restricted while the bytes go out
        let allowed = own_only(&s, &caller).is_ok() && gives(&s, &caller);
        async move {
            if left == 0 {
                return None;
            }
            if !allowed {
                return Some((Err(std::io::Error::other("no longer allowed")), (at, 0)));
            }
            let max = (left as usize).min(CHUNK);
            match store.read(&hash, at, max).await {
                Ok(b) if !b.is_empty() => {
                    let n = b.len() as u64;
                    Some((Ok(b), (at + n, left - n.min(left))))
                }
                Ok(_) => Some((Err(std::io::Error::other("blob ended early")), (at, 0))),
                Err(e) => Some((Err(std::io::Error::other(e.to_string())), (at, 0))),
            }
        }
    });
    let mut resp = Body::from_stream(stream).into_response();
    let h = resp.headers_mut();
    h.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    h.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(CONTENT_LENGTH, HeaderValue::from(count));
    if range.is_some() {
        *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
        resp.headers_mut().insert(
            CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{end_incl}/{len}")).expect("ascii"),
        );
    }
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-9", 100), Some((0, 9)));
        assert_eq!(parse_range("bytes=90-", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=50-500", 100), Some((50, 99)));
        assert_eq!(parse_range("bytes=100-", 100), None);
        assert_eq!(parse_range("bytes=5-1", 100), None);
        assert_eq!(parse_range("bytes=0-1,3-4", 100), None);
        assert_eq!(parse_range("items=0-1", 100), None);
    }
}
