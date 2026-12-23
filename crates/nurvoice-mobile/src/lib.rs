//! The Rust core of the NurVoice iOS app, exported to Swift with UniFFI.
//!
//! The app does what only iOS can do: record, play, show, run background
//! `URLSession` transfers, browse Bonjour, keep the core's secrets in the
//! keychain ([`secrets`]). The core keeps the data and decides:
//!
//! - local archive: a [`nurvoice_sync::Replica`] on SQLite plus the app's
//!   own tables with an FTS5 index for offline full-text search
//!   ([`store`], [`app`]);
//! - sync client: rounds of `POST /v1/sync` and resumable blob uploads,
//!   conflict list for notes edited on two devices;
//! - transcription queue with stages and block reasons, upload rules
//!   (Wi-Fi only, cellular limit, Low Power Mode) as inputs from Swift
//!   ([`queue`]);
//! - upload plans: content hash, multipart body and resumable pieces on
//!   disk for background transfers ([`upload`], [`transfer`]);
//! - pairing from the QR code and the way to the node: home network,
//!   ticket URLs, iroh, through `nurvoice-net` ([`pairing`], [`net`]);
//! - end-to-end encryption for the NurVoice Connect bridge ([`bridge`]);
//! - the cloud as a target without pairing: grant, switch, state ([`cloud`]);
//! - where a job goes: the fastest of the own nodes and the cloud by
//!   measured speed ([`place`]), and the device list that ties the own
//!   devices together ([`devices`], for the app [`swarm`]);
//! - Apple's on-device transcript as a version with model `ios-speech`,
//!   markers, audio retention ("not on this device" is not a delete) and
//!   the storage overview.
//!
//! Nothing here runs by itself: no timers, no polling. Every call does its
//! work and returns; the async calls run on one shared Tokio runtime.

pub mod app;
pub mod bridge;
pub mod cloud;
pub mod devices;
pub mod net;
pub mod pairing;
pub mod place;
pub mod queue;
pub mod secrets;
pub mod store;
pub mod swarm;
mod timeline;
pub mod transfer;
pub mod types;
pub mod upload;

pub use crate::app::{NurVoiceCore, PREVIEW_MODEL, preview_pairing};
pub use crate::cloud::*;
pub use crate::devices::{DeviceInfo, DevicesReport, IntroduceReport, RemoveReport};
pub use crate::place::{DeviceRoleKind, PlaceCandidate, PlaceKind};
pub use crate::secrets::{SecretError, SecretStore};
pub use crate::swarm::{
    DeviceRules, RecordingShare, RuleStatus, SwarmDevice, SwarmObserver, SwarmSync, SwarmSyncFailure,
};
pub use crate::transfer::{AUDIO_FETCH_LIMIT, FetchProgress};
pub use crate::types::*;

pub use nurvoice_proto::sync::{RecordingKind, TrackRole};

uniffi::setup_scaffolding!();

#[uniffi::remote(Enum)]
pub enum RecordingKind {
    Memo,
    Note,
    Meeting,
}

#[uniffi::remote(Enum)]
pub enum TrackRole {
    Mic,
    System,
    Phone,
    Mixed,
    Imported,
}

/// Errors as Swift sees them.
#[derive(Debug, uniffi::Error)]
pub enum MobileError {
    InvalidInput {
        message: String,
    },
    NotFound {
        message: String,
    },
    /// No node is paired (or the active one was removed).
    NotPaired,
    /// No way to the node works; `reason` is what the queue shows,
    /// `attempts` each way tried as [`crate::net::attempt_text`] writes it.
    Unreachable {
        reason: BlockReason,
        message: String,
        attempts: Vec<String>,
    },
    /// The connection broke or timed out.
    Network {
        message: String,
    },
    /// The node answered with an error.
    Http {
        status: u16,
        message: String,
    },
    Storage {
        message: String,
    },
    Crypto {
        message: String,
    },
    /// This phone may not change that.
    Forbidden {
        message: String,
    },
    /// The core cannot do that yet, or not right now.
    Unavailable {
        message: String,
    },
    /// The app's secret store (the keychain) could not be read or written,
    /// e.g. before the first unlock after a restart.
    Secrets {
        message: String,
    },
    /// The node turned the pairing code down: expired, used already, or this
    /// phone was removed there. `renew`: a device that knew this phone
    /// may no longer do so, and [`NurVoiceCore::renew_device`] may be what
    /// helps; the same code still works after it.
    CodeRejected {
        renew: bool,
    },
}

impl std::fmt::Display for MobileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MobileError::InvalidInput { message } => write!(f, "invalid input: {message}"),
            MobileError::NotFound { message } => write!(f, "not found: {message}"),
            MobileError::NotPaired => f.write_str("no node is paired"),
            MobileError::Unreachable { message, .. } => write!(f, "node unreachable: {message}"),
            MobileError::Network { message } => write!(f, "network: {message}"),
            MobileError::Http { status, message } => write!(f, "node answered {status}: {message}"),
            MobileError::Storage { message } => write!(f, "storage: {message}"),
            MobileError::Crypto { message } => write!(f, "encryption: {message}"),
            MobileError::Forbidden { message } => write!(f, "not allowed: {message}"),
            MobileError::Unavailable { message } => write!(f, "not available: {message}"),
            MobileError::Secrets { message } => write!(f, "secret store: {message}"),
            MobileError::CodeRejected { .. } => f.write_str("the node turned the pairing code down"),
        }
    }
}

impl std::error::Error for MobileError {}
