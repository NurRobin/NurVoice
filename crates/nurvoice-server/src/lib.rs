//! The headless NurVoice server: the node API (nurvoice-node) without the
//! desktop parts. The `gateway`, `gpu`, `home` and `cloud` profiles
//! select the roles below (legacy `roles` lists are still read):
//!
//! - `worker`: transcribes in the `nurvoice-asr` child, one job at a time,
//!   the model unloaded after a while without jobs ([`worker`]).
//!   Instead of a local model a worker can hand the audio to a processor
//!   behind an OpenAI-compatible interface ([`processor`], `[processor]`).
//! - `router`: hands jobs to configured nodes by their `/health`, with
//!   failover under the same job id ([`router`]).
//! - `cache`: keeps sync ops and blobs until every device of the swarm has
//!   them ([`cache`]).
//! - `collection`: a full replica of the archive, off by default
//!   ([`collection`]).
//!
//! All roles answer on the same API over every listener: loopback HTTP,
//! HTTPS with a pinned self-signed certificate, the Unix socket and iroh.
//!
//! A dedicated non-cloud worker can also take testers
//! ([`testers`]): guests with a token and limits of their own, added and
//! revoked while it runs.

pub mod app;
pub mod blobs;
pub mod cache;
pub mod collection;
pub mod config;
mod pairing;
mod swarm;
#[cfg(feature = "worker")]
pub mod decode;
#[cfg(feature = "worker")]
pub mod processor;
pub mod qr;
pub mod router;
pub mod testers;
pub mod tokens;
pub mod upload;
#[cfg(feature = "worker")]
pub mod worker;
