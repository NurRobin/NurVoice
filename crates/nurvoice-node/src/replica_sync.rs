//! A [`SyncStore`] backed by a nurvoice-sync [`Replica`]: `POST /v1/sync`
//! runs [`Replica::handle_sync`] on it.
//!
//! The replica sits behind a mutex that the caller can share
//! ([`ReplicaSync::replica`]), so local edits, the notes-folder thread and
//! the blob store (which reports finished uploads with
//! [`Replica::blob_stored`]) work on the same replica. Store calls may block
//! (SQLite), so a round runs on Tokio's blocking pool.

use std::sync::{Arc, Mutex};

use nurvoice_proto::api::{ApiError, ErrorCode};
use nurvoice_proto::sync::{SyncRequest, SyncResponse};
use nurvoice_sync::{Replica, Store};

use crate::backend::BoxFuture;
use crate::replica::{SyncCaller, SyncStore};

pub struct ReplicaSync<S: Store> {
    replica: Arc<Mutex<Replica<S>>>,
}

impl<S: Store> ReplicaSync<S> {
    pub fn new(replica: Replica<S>) -> Self {
        Self::shared(Arc::new(Mutex::new(replica)))
    }

    /// Wraps a replica the caller keeps using elsewhere.
    pub fn shared(replica: Arc<Mutex<Replica<S>>>) -> Self {
        Self { replica }
    }

    pub fn replica(&self) -> &Arc<Mutex<Replica<S>>> {
        &self.replica
    }
}

impl<S> SyncStore for ReplicaSync<S>
where
    S: Store + Send + 'static,
{
    fn sync<'a>(
        &'a self,
        _from: &'a SyncCaller,
        req: SyncRequest,
    ) -> BoxFuture<'a, Result<SyncResponse, ApiError>> {
        let replica = self.replica.clone();
        Box::pin(async move {
            let round = tokio::task::spawn_blocking(move || {
                let mut r = replica.lock().unwrap_or_else(|p| p.into_inner());
                r.handle_sync(req, nurvoice_sync::now_ms())
            })
            .await;
            match round {
                Ok(Ok(resp)) => Ok(resp),
                Ok(Err(e)) => {
                    log::warn!("sync round failed: {e}");
                    Err(ApiError::new(
                        ErrorCode::Internal,
                        "the replica store failed",
                    ))
                }
                Err(e) => {
                    log::warn!("sync round panicked: {e}");
                    Err(ApiError::new(ErrorCode::Internal, "the sync round failed"))
                }
            }
        })
    }
}
