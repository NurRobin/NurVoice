//! Placeholder backends for operating systems that NurVoice does not support yet.

use anyhow::Result;
#[cfg(not(windows))]
use anyhow::bail;
use nurvoice_base::ports::KeyboardInfo;
#[cfg(not(windows))]
use nurvoice_base::ports::{Options, Platform};

#[cfg(not(windows))]
const UNSUPPORTED: &str = "NurVoice does not support this operating system yet";

#[cfg(not(windows))]
pub fn native(_opts: &Options) -> Result<Platform> {
    bail!(UNSUPPORTED)
}

/// Keyboard selection only exists on Linux; elsewhere the hook sees every keyboard.
pub fn list_keyboards(_filter: &[String]) -> Result<Vec<KeyboardInfo>> {
    Ok(Vec::new())
}

#[cfg(not(windows))]
pub struct ShutdownSignals;

#[cfg(not(windows))]
pub fn block_shutdown_signals() -> Result<ShutdownSignals> {
    bail!(UNSUPPORTED)
}

#[cfg(not(windows))]
impl ShutdownSignals {
    pub fn on_signal(self, _f: impl FnOnce() + Send + 'static) -> Result<()> {
        bail!(UNSUPPORTED)
    }
}
