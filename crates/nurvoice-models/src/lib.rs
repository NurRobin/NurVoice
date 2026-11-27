//! Speech models for NurVoice: the built-in catalog (pinned Hugging Face
//! revisions with sizes and checksums), detection of what already lies in the
//! model directory, and verified, resumable downloads.
//!
//! The daemon never downloads; the UI (and later a setup assistant) does,
//! straight into [`models_dir`]. Whisper models stay single files there
//! (`ggml-*.bin`), every other model is a directory `models/<id>/`.

use std::path::PathBuf;

mod catalog;
#[cfg(feature = "download")]
mod download;
mod local;
pub mod release;
#[cfg(feature = "download")]
pub mod update;

pub use catalog::{Catalog, Engine, FileSpec, Model, Role};
#[cfg(feature = "download")]
pub use download::{Downloader, Error, Progress, delete, needed_bytes};
pub use local::{Installed, LocalModel, State, detect_engine, engine_of, scan, state, unknown_models};

/// The directory the daemon reads models from (`nurvoice_base::paths`).
pub fn models_dir() -> PathBuf {
    nurvoice_base::paths::models_dir()
}

/// `~/.config/nurvoice/models.toml`: entries there replace built-in ones with
/// the same id or add new ones.
pub fn user_catalog_path() -> PathBuf {
    nurvoice_base::paths::config_file().with_file_name("models.toml")
}
