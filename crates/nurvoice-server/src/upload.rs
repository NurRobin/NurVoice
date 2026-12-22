//! An upload the router forwards while it still arrives, and can send
//! again from the start when the first node fails.
//!
//! The ingest side appends the multipart body it builds for the node; every
//! attempt reads it from the first byte through [`Upload::body`], waiting
//! for bytes that have not arrived yet. The bytes stay in memory until the
//! job is final, which is what makes a failover with the same job possible.

use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http_body_util::{BodyExt, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::Frame;
use nurvoice_proto::api::JobId;
use tokio::sync::Notify;

/// A request body the router sends to a node. Its error is a concrete
/// type: with a boxed `dyn Error` the `Into<BoxError>` bounds of the
/// clients make the spawned futures fail rustc's `Send` check.
pub type ReqBody = UnsyncBoxBody<Bytes, BodyError>;

/// Why an upload stopped before its end.
#[derive(Debug, Clone)]
pub struct BodyError(pub String);

impl std::fmt::Display for BodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BodyError {}

pub fn empty_body() -> ReqBody {
    http_body_util::Empty::new()
        .map_err(|e| match e {})
        .boxed_unsync()
}

#[derive(Default)]
struct State {
    chunks: Vec<Bytes>,
    job_id: Option<JobId>,
    bytes: usize,
    /// `Some(Ok)`: complete; `Some(Err)`: abandoned, readers fail.
    end: Option<Result<(), String>>,
}

pub struct Upload {
    boundary: String,
    st: Mutex<State>,
    notify: Notify,
}

impl std::fmt::Debug for Upload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Upload")
            .field("bytes", &self.len())
            .finish_non_exhaustive()
    }
}

impl Upload {
    pub fn new(boundary: String) -> Arc<Self> {
        Arc::new(Self {
            boundary,
            st: Mutex::default(),
            notify: Notify::new(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn content_type(&self) -> String {
        format!("multipart/form-data; boundary={}", self.boundary)
    }

    pub fn len(&self) -> usize {
        self.lock().bytes
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn push(&self, b: impl Into<Bytes>) {
        let b = b.into();
        if b.is_empty() {
            return;
        }
        let mut st = self.lock();
        if st.end.is_some() {
            return;
        }
        st.bytes += b.len();
        st.chunks.push(b);
        drop(st);
        self.notify.notify_waiters();
    }

    /// A text field of the multipart body.
    pub fn push_field(&self, name: &str, value: &str) {
        self.push(format!(
            "--{}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{value}\r\n",
            self.boundary,
            quote(name)
        ));
    }

    /// The head of the file part; its bytes follow with [`Upload::push`]
    /// and end with [`Upload::end_file`].
    pub fn begin_file(&self, name: &str, file_name: Option<&str>, content_type: Option<&str>) {
        self.push(format!(
            "--{}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
            self.boundary,
            quote(name),
            quote(file_name.unwrap_or("audio")),
            content_type
                .filter(|c| !c.contains(['\r', '\n']))
                .unwrap_or("application/octet-stream"),
        ));
    }

    pub fn end_file(&self) {
        self.push(&b"\r\n"[..]);
    }

    /// The ID can arrive after the file. Publish it before any reader
    /// can take the closing boundary, so even the first POST can be revoked.
    pub(crate) fn finish_job(&self, id: JobId) {
        self.lock().job_id = Some(id);
        self.finish();
    }

    pub(crate) fn job_id(&self) -> Option<JobId> {
        self.lock().job_id
    }

    /// Writes the closing boundary; readers reach the end.
    pub fn finish(&self) {
        self.push(format!("--{}--\r\n", self.boundary));
        let mut st = self.lock();
        st.end.get_or_insert(Ok(()));
        drop(st);
        self.notify.notify_waiters();
    }

    /// Abandons the upload: every reader fails, so a node never sees a
    /// complete body.
    pub fn fail(&self, why: &str) {
        let mut st = self.lock();
        if st.end.is_none() {
            st.end = Some(Err(why.to_string()));
            st.chunks.clear();
        }
        drop(st);
        self.notify.notify_waiters();
    }

    pub fn failed(&self) -> bool {
        matches!(self.lock().end, Some(Err(_)))
    }

    /// Every byte of the client's upload is here.
    pub fn complete(&self) -> bool {
        matches!(self.lock().end, Some(Ok(())))
    }

    /// Chunk `i`, waiting until it arrives; `None` at the end.
    async fn chunk(&self, i: usize) -> Option<Result<Bytes, String>> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let st = self.lock();
                match &st.end {
                    Some(Err(e)) => return Some(Err(e.clone())),
                    _ if i < st.chunks.len() => return Some(Ok(st.chunks[i].clone())),
                    Some(Ok(())) => return None,
                    None => {}
                }
            }
            notified.await;
        }
    }

    /// The whole body from the start, as a request body for one attempt.
    pub fn body(self: &Arc<Self>) -> ReqBody {
        self.body_telling(Arc::new(Notify::new()))
    }

    /// [`Self::body`], telling `sent` (one permit) once the reader took the
    /// last byte: from then on only the node's answer is missing.
    pub fn body_telling(self: &Arc<Self>, sent: Arc<Notify>) -> ReqBody {
        self.reader(sent, None)
    }

    /// The HTTP connection runs independently of the placement future.
    /// Dropping the attempt must stop it pulling more audio from the replay.
    pub(crate) fn replay(self: &Arc<Self>, sent: Arc<Notify>, live: &Arc<()>) -> ReqBody {
        self.reader(sent, Some(Arc::downgrade(live)))
    }

    fn reader(self: &Arc<Self>, sent: Arc<Notify>, live: Option<std::sync::Weak<()>>) -> ReqBody {
        let s = futures_util::stream::unfold(
            (self.clone(), 0usize, false),
            move |(up, i, stop)| {
                let sent = sent.clone();
                let live = live.clone();
                async move {
                    if stop {
                        return None;
                    }
                    let cancelled = || live.as_ref().is_some_and(|attempt| attempt.upgrade().is_none());
                    if cancelled() {
                        return Some((Err(BodyError("transfer cancelled".into())), (up, i, true)));
                    }
                    match up.chunk(i).await {
                        Some(Ok(_)) if cancelled() => Some((Err(BodyError("transfer cancelled".into())), (up, i, true))),
                        Some(Ok(b)) => Some((Ok(Frame::data(b)), (up, i + 1, false))),
                        Some(Err(e)) => Some((Err(BodyError(e)), (up, i, true))),
                        None => {
                            sent.notify_one();
                            None
                        }
                    }
                }
            },
        );
        StreamBody::new(s).boxed_unsync()
    }
}

/// A value inside a quoted header parameter.
fn quote(s: &str) -> String {
    s.chars()
        .map(|c| {
            if matches!(c, '"' | '\r' | '\n' | '\\') {
                '_'
            } else {
                c
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn readers_replay_and_wait() {
        let up = Upload::new("b".into());
        up.push_field("model", "x");
        let early = tokio::spawn({
            let up = up.clone();
            async move { up.body().collect().await.map(|c| c.to_bytes()) }
        });
        tokio::task::yield_now().await;
        up.begin_file("file", Some("a\".ogg"), Some("audio/ogg"));
        up.push(&b"abc"[..]);
        up.end_file();
        up.finish();
        let a = early.await.unwrap().unwrap();
        let b = up.body().collect().await.unwrap().to_bytes();
        assert_eq!(a, b);
        let text = String::from_utf8_lossy(&a);
        assert!(text.contains("filename=\"a_.ogg\""));
        assert!(text.ends_with("--b--\r\n"));
    }

    #[tokio::test]
    async fn a_reader_tells_when_it_took_the_last_byte() {
        let up = Upload::new("b".into());
        up.push_field("model", "x");
        let sent = Arc::new(Notify::new());
        let mut body = up.body_telling(sent.clone());
        let first = body.frame().await.unwrap().unwrap();
        assert!(first.is_data());
        up.finish();
        let told = tokio::time::timeout(std::time::Duration::from_millis(50), sent.notified());
        assert!(told.await.is_err(), "not before the end was read");
        while body.frame().await.is_some() {}
        tokio::time::timeout(std::time::Duration::from_secs(1), sent.notified())
            .await
            .expect("told at the end");
    }

    #[tokio::test]
    async fn dropping_a_transfer_stops_its_reader_but_preserves_the_original() {
        let up = Upload::new("b".into());
        up.push_field("model", "x");
        up.finish();
        let live = Arc::new(());
        let mut reader = up.replay(Arc::new(Notify::new()), &live);
        assert!(reader.frame().await.unwrap().is_ok());
        drop(live);
        assert!(reader.frame().await.unwrap().is_err());
        assert!(up.body().collect().await.is_ok());
    }

    #[tokio::test]
    async fn a_failed_upload_fails_its_readers() {
        let up = Upload::new("b".into());
        up.push(&b"x"[..]);
        let r = tokio::spawn({
            let up = up.clone();
            async move { up.body().collect().await.is_err() }
        });
        tokio::task::yield_now().await;
        up.fail("client gone");
        assert!(r.await.unwrap());
        assert!(up.failed());
    }
}
