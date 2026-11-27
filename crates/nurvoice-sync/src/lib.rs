//! The NurVoice sync engine: replicas of the archive that converge.
//!
//! The wire types (ops, [`Hlc`](nurvoice_proto::sync::Hlc), version vectors,
//! sync messages) are in [`nurvoice_proto::sync`]; this crate runs them:
//!
//! - [`Replica`]: stamps local changes, takes in ops from peers in any order
//!   and any number of times, answers "ops since vector", tracks missing
//!   blobs, and plays both sides of `POST /v1/sync`.
//! - [`RecordingState`]: the merged state of one recording; it depends only
//!   on the set of ops applied.
//! - [`Store`]: where a replica keeps its log and states; [`MemoryStore`] and,
//!   with the `sqlite` feature, [`SqliteStore`].
//!
//! No network, no threads, no timers: callers pass the wall time and move
//! the messages, so an idle replica costs nothing.

pub mod replica;
pub mod state;
pub mod store;

#[cfg(feature = "sqlite")]
pub mod sqlite;

pub use replica::{ApplyReport, MAX_HOLD_AHEAD_MS, MAX_SEQ_GAP, Replica, now_ms};
#[cfg(feature = "hash")]
pub use replica::job_uid;
pub use state::RecordingState;
pub use store::{BlobState, MemoryStore, Meta, Retired, Store};

#[cfg(feature = "sqlite")]
pub use sqlite::{SqliteError, SqliteStore};
