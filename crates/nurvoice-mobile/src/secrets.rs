//! The core's secrets in a store the app hands in (on iOS the keychain):
//! the iroh key and the device token of each paired node. The database
//! keeps the pairing tickets without their tokens.

use std::sync::Arc;

use nurvoice_proto::sync::DeviceId;

use crate::MobileError;

/// Key of the 32-byte iroh secret.
pub const IROH_KEY: &str = "iroh-secret-key";
/// The X25519 secret of the app's bridge reply key (32 bytes).
pub const REPLY_KEY: &str = "bridge-reply-key";

/// The cloud grant token (UTF-8). Like the iroh key it stays in the app's
/// own keychain service: the share extension hands files to the app (App
/// Group inbox) and never talks to the cloud itself.
pub const CLOUD_GRANT: &str = "cloud-grant";

/// Key of a paired node's device token (UTF-8).
pub fn token_key(device: &DeviceId) -> String {
    format!("node-token/{device}")
}

/// What the app's store reports when it cannot do what was asked.
#[derive(Debug, uniffi::Error)]
pub enum SecretError {
    /// Not readable or writable now (e.g. the keychain before the first
    /// unlock after a restart).
    Unavailable { message: String },
}

impl std::fmt::Display for SecretError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SecretError::Unavailable { message } => f.write_str(message),
        }
    }
}

impl std::error::Error for SecretError {}

impl From<uniffi::UnexpectedUniFFICallbackError> for SecretError {
    fn from(e: uniffi::UnexpectedUniFFICallbackError) -> Self {
        SecretError::Unavailable { message: e.reason }
    }
}

impl From<SecretError> for MobileError {
    fn from(e: SecretError) -> Self {
        MobileError::Secrets {
            message: e.to_string(),
        }
    }
}

/// Small byte values under string keys, implemented by the app.
#[uniffi::export(with_foreign)]
pub trait SecretStore: Send + Sync {
    /// `None` when nothing is stored under `key`.
    fn get(&self, key: String) -> Result<Option<Vec<u8>>, SecretError>;
    /// Stores or replaces.
    fn set(&self, key: String, value: Vec<u8>) -> Result<(), SecretError>;
    /// Nothing stored under `key` is not an error.
    fn delete(&self, key: String) -> Result<(), SecretError>;
}

/// A store that keeps everything in memory, for tests and tools.
#[derive(Default)]
pub struct MemorySecrets {
    map: std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>,
}

impl MemorySecrets {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn map(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, Vec<u8>>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn keys(&self) -> Vec<String> {
        let mut k: Vec<String> = self.map().keys().cloned().collect();
        k.sort();
        k
    }
}

impl SecretStore for MemorySecrets {
    fn get(&self, key: String) -> Result<Option<Vec<u8>>, SecretError> {
        Ok(self.map().get(&key).cloned())
    }

    fn set(&self, key: String, value: Vec<u8>) -> Result<(), SecretError> {
        self.map().insert(key, value);
        Ok(())
    }

    fn delete(&self, key: String) -> Result<(), SecretError> {
        self.map().remove(&key);
        Ok(())
    }
}
