//! The NurVoice node API as a library: what nurvoiced and the headless
//! server serve on port 7473 (protocol v1, types in `nurvoice-proto`).
//!
//! - `POST /v1/audio/transcriptions`: OpenAI-compatible multipart upload,
//!   synchronous or `async=true` (202 + job).
//! - `GET /v1/jobs`, `GET|DELETE /v1/jobs/{id}`, `GET /v1/jobs/{id}/result`
//!   with `?wait=<s>` as long poll for the app's background download.
//! - `POST /v1/jobs/{id}/notify`: release the winning routed job's event.
//! - `GET /health`.
//! - `POST /v1/sync`, `HEAD|GET|PUT /v1/blobs/{hash}` behind the
//!   [`SyncStore`] and [`BlobStore`] traits.
//!
//! The engine is a [`Transcriber`], the archive an [`ArchiveHook`], tokens
//! a [`TokenStore`]; job ends go to webhooks, ntfy, NurVoice Connect or
//! APNs through the [`Notifier`]. The node runs on any Tokio runtime
//! (nurvoiced: a current-thread runtime in its own thread) and does no work
//! while idle: no timers, no polling.
//!
//! Transports: [`Node::serve`] on a loopback [`tokio::net::TcpListener`] or
//! a Unix socket, [`Node::serve_tls`] on the network, and
//! [`Node::serve_connection`] for any other byte stream. With the `net`
//! feature, [`Node::net_handler`] serves the same router through
//! nurvoice-net, including iroh; with `replica`, [`ReplicaSync`] answers
//! sync rounds from a nurvoice-sync replica.

pub mod auth;
pub mod backend;
pub mod bridge;
pub mod config;
pub mod devices;
pub mod error;
pub mod cloud;
pub mod format;
pub mod notify;
pub mod push;
mod queue;
pub mod replica;
mod server;
pub mod speed;
pub mod usage;

#[cfg(feature = "apns")]
pub mod apns;
#[cfg(feature = "net")]
pub mod net;
#[cfg(feature = "net")]
pub mod redeem;
#[cfg(feature = "replica")]
pub mod replica_sync;
#[cfg(feature = "tls")]
pub mod tls;

pub use auth::{
    Caller, ClientInfo, ClientLimits, LocalAccess, Owner, PairKind, Peer, StaticTokens, TokenStore,
    RequestLine, authenticate, authenticate_request, authenticate_with, restrict_request,
};
pub use backend::{
    ArchiveHook, ArchiveItem, Audio, BackendStatus, BoxFuture, CancelToken, Progress,
    RecordingForgetter, TranscribeJob, Transcriber,
};
pub use cloud::{Cloud, CloudConfig, CloudTag, ClassLimit, Period};
pub use devices::{DeviceBook, DeviceRows, Introductions, MemoryRows, ListPeer};
pub use config::{FixedIdentity, Identity, NodeConfig};
pub use error::Failure;
pub use notify::{Delivery, Notifier, NotifyConfig, Ntfy, PushTarget, Webhook};
pub use push::PushBook;
pub use queue::{QueueStats, Submission};
pub use replica::{BlobStat, BlobStore, MemoryBlobs, SyncCaller, SyncStore};
pub use server::{LocalRouter, Node, NodeBuilder, StreamListener};
pub use speed::SpeedBook;
pub use usage::AudioUsage;

#[cfg(feature = "net")]
pub use net::NetHandler;
#[cfg(feature = "replica")]
pub use replica_sync::ReplicaSync;
