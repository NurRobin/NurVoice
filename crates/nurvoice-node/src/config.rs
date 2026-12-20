//! Settings of a node. nurvoiced and the headless server fill this from
//! their own configuration files; nothing here reads files.


use nurvoice_proto::api::{JobClass, Roles};
use nurvoice_proto::sync::DeviceId;

/// The node's device id as it is now (`/health`, `Job::node`,
/// `JobEvent::node`). A node whose replica found out it was restored from a
/// backup stamps under a new id from then on; [`Identity::former`] are the
/// ids it had before, so clients paired under one of them still know it.
pub trait Identity: Send + Sync {
    fn device(&self) -> DeviceId;
    fn former(&self) -> Vec<DeviceId> {
        Vec::new()
    }
}

/// An id that never changes: [`NodeConfig::device`] unless a node is given
/// another [`Identity`].
#[derive(Clone, Copy, Debug)]
pub struct FixedIdentity(pub DeviceId);

impl Identity for FixedIdentity {
    fn device(&self) -> DeviceId {
        self.0
    }
}

#[derive(Clone, Debug)]
pub struct NodeConfig {
    /// This replica's device id at start (`/health`, `Job::node`,
    /// `JobEvent::node`), unless the node is built with an [`Identity`].
    pub device: DeviceId,
    /// Shown name, e.g. the host name.
    pub name: String,
    pub roles: Roles,
    /// This worker sends audio to an external transcription service.
    pub external_processor: bool,
    /// Program version for `/health`.
    pub version: String,
    /// Unix-socket and in-process requests without a token count as the
    /// local user (the socket's file mode decides who may connect).
    pub local_without_token: bool,
    /// Loopback TCP without a token counts as the local user as well. Off
    /// by default: any program and any browser page on this machine can
    /// reach a loopback port, and a reverse proxy on the same host makes
    /// network traffic look like loopback. Needs `local_without_token`.
    pub loopback_without_token: bool,
    /// Jobs transcribed at the same time, not counting a dictation.
    pub concurrency: usize,
    /// Waiting jobs accepted before uploads get `503 busy`.
    pub max_queued: usize,
    /// A dictation preempts running jobs of this class and lower ones; they
    /// go back to the queue and start over. `None`: a dictation runs next
    /// to them. Default: only foreign jobs yield.
    pub preempt_for_dictation: Option<JobClass>,
    /// Finished jobs kept for `GET /v1/jobs/{id}`, by count and age; pruned
    /// when the next job arrives (no timer).
    pub keep_finished: usize,
    pub keep_finished_ms: u64,
    /// Largest transcription upload (whole multipart body).
    pub max_upload_bytes: usize,
    /// Largest transcription upload of a foreign client (a token that is
    /// not one of the user's own devices); never more than
    /// `max_upload_bytes`.
    pub max_foreign_upload_bytes: usize,
    /// Uploads one foreign client may have in flight at once; a further
    /// one gets `503 busy` before its body is read.
    pub foreign_uploads_at_once: usize,
    /// Jobs one foreign client may have queued or running at once.
    pub foreign_active_jobs: usize,
    /// Largest `POST /v1/sync` body.
    pub max_sync_bytes: usize,
    /// `retry_after_s` of a job that is not final when the client did not
    /// wait (or when the long poll ran out).
    pub poll_hint_s: u32,
}

impl NodeConfig {
    pub fn new(device: DeviceId, name: impl Into<String>, roles: Roles) -> Self {
        Self {
            device,
            name: name.into(),
            roles,
            external_processor: false,
            version: env!("CARGO_PKG_VERSION").into(),
            local_without_token: true,
            loopback_without_token: false,
            concurrency: 1,
            max_queued: 64,
            preempt_for_dictation: Some(JobClass::Foreign),
            keep_finished: 256,
            keep_finished_ms: 24 * 3600 * 1000,
            max_upload_bytes: 512 << 20,
            max_foreign_upload_bytes: 512 << 20,
            foreign_uploads_at_once: 4,
            foreign_active_jobs: 8,
            max_sync_bytes: 64 << 20,
            poll_hint_s: 5,
        }
    }
}
