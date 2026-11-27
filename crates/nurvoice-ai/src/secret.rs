//! API keys in the system keyring: Secret Service on Linux (GNOME Keyring,
//! KWallet), the Credential Manager on Windows, the Keychain on macOS. The
//! config only holds the entry's name (`AiConfig::api_key_ref`); the entry is
//! service `nurvoice`, user = that name.
//!
//! A store is opened per call and dropped afterwards, so an idle daemon holds
//! no connection to the keyring.

use std::sync::{Arc, Mutex};

use keyring_core::{CredentialStore, Entry};
use nurvoice_base::ai::KEYRING_SERVICE;
use nurvoice_base::i18n::{tr, trf};

use crate::{Error, Result};

/// Tests swap the system keyring for an in-memory one.
static OVERRIDE: Mutex<Option<Arc<CredentialStore>>> = Mutex::new(None);

/// Replaces the system keyring with keyring-core's in-memory mock for this
/// process (tests; nothing touches the real keyring afterwards).
pub fn use_mock_store() {
    let store = keyring_core::mock::Store::new().expect("mock store");
    *OVERRIDE.lock().unwrap() = Some(store);
}

fn store() -> Result<Arc<CredentialStore>> {
    if let Some(s) = OVERRIDE.lock().unwrap().clone() {
        return Ok(s);
    }
    native().map_err(|e| Error::Key(trf("the keyring is not reachable: {error}", &[("error", &e)])))
}

#[cfg(target_os = "linux")]
fn native() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(dbus_secret_service_keyring_store::Store::new()?)
}

#[cfg(windows)]
fn native() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(windows_native_keyring_store::Store::new()?)
}

#[cfg(target_os = "macos")]
fn native() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(apple_native_keyring_store::keychain::Store::new()?)
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn native() -> keyring_core::Result<Arc<CredentialStore>> {
    Err(keyring_core::Error::NoDefaultStore)
}

fn entry(name: &str) -> Result<Entry> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::Key(tr("no name for the entry").into()));
    }
    store()?.build(KEYRING_SERVICE, name, None).map_err(|e| Error::Key(e.to_string()))
}

/// The key stored under `name`.
pub fn get(name: &str) -> Result<String> {
    match entry(name)?.get_password() {
        Ok(k) => Ok(k),
        Err(keyring_core::Error::NoEntry) => {
            Err(Error::Key(trf("no entry \"{name}\" (service {service}) in the keyring", &[("name", &name), ("service", &KEYRING_SERVICE)])))
        }
        Err(e) => Err(Error::Key(e.to_string())),
    }
}

/// Stores `key` under `name`, replacing an older one.
pub fn set(name: &str, key: &str) -> Result<()> {
    entry(name)?.set_password(key.trim()).map_err(|e| Error::Key(e.to_string()))
}

/// Removes the entry; a missing one is fine.
pub fn delete(name: &str) -> Result<()> {
    match entry(name)?.delete_credential() {
        Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
        Err(e) => Err(Error::Key(e.to_string())),
    }
}
