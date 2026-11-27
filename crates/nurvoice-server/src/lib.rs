//! The headless NurVoice server: the node API (nurvoice-node) without the
//! desktop parts, with roles chosen in its configuration:
//!
//! - `worker`: transcribes in the `nurvoice-asr` child, one job at a time,
//!   the model unloaded after a while without jobs ([`worker`]).
//! - `router`: hands jobs to configured nodes by their `/health`, with
//!   failover under the same job id ([`router`]).
//! - `cache`: keeps sync ops and blobs until every device of the swarm has
//!   them ([`cache`]).
//! - `collection`: a full replica of the archive, off by default
//!   ([`collection`]).
//!
//! All roles answer on the same API over every listener: loopback HTTP,
//! HTTPS with a pinned self-signed certificate, the Unix socket and iroh.

pub mod app;
pub mod blobs;
pub mod cache;
pub mod collection;
pub mod config;
#[cfg(feature = "worker")]
pub mod decode;
pub mod router;
pub mod tokens;
pub mod upload;
#[cfg(feature = "worker")]
pub mod worker;
