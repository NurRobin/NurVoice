//! Platform-neutral parts of NurVoice. Pure Rust without OS APIs or C code, so
//! it builds and type-checks for every target from any host; only the
//! feature `opus` (the archive's audio files) links a C library.

pub mod ai;
pub mod asr_proto;
pub mod audio;
pub mod chord;
pub mod config_keys;
pub mod crash;
pub mod datetime;
#[cfg(feature = "dsp")]
pub mod dsp;
pub mod ipc;
pub mod keys;
pub mod i18n;
pub mod lang;
pub mod logging;
pub mod meeting;
#[cfg(feature = "opus")]
pub mod opusfile;
pub mod overlay;
pub mod paste;
pub mod paths;
pub mod ports;
pub mod sound;
pub mod vault;

/// The version this build calls itself: `NURVOICE_VERSION` at build time
/// (a dev build, `0.2.0-dev.17+3fa2c1d`), else the one in Cargo.toml.
pub const VERSION: &str = match option_env!("NURVOICE_VERSION") {
    Some(v) if !v.is_empty() => v,
    _ => env!("CARGO_PKG_VERSION"),
};
