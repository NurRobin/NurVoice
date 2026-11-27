//! Windows toasts through notify-rust (WinRT). The AppUserModelID and its
//! fallback are explained in `crate::toast`.

use std::path::PathBuf;
use std::thread;

use nurvoice_base::ports::Notifier;

use crate::toast;

pub struct Toast {
    app_id: Option<&'static str>,
}

impl Toast {
    /// Looks for the Start menu shortcut once, at daemon start.
    pub fn new() -> Self {
        let exists = std::env::var_os("APPDATA").is_some_and(|a| toast::shortcut(&PathBuf::from(a)).exists());
        if !exists {
            log::info!("no Start menu shortcut with AppUserModelID {}: toasts appear as Windows PowerShell", toast::APP_ID);
        }
        Self { app_id: toast::app_id(exists) }
    }
}

impl Default for Toast {
    fn default() -> Self {
        Self::new()
    }
}

impl Notifier for Toast {
    fn notify(&self, summary: &str, body: &str) {
        let mut n = notify_rust::Notification::new();
        n.summary(summary).body(body);
        if let Some(id) = self.app_id {
            n.app_id(id);
        }
        // WinRT activation can take a moment; the control loop never waits
        let spawned = thread::Builder::new().name("toast".into()).spawn(move || {
            if let Err(e) = n.show() {
                log::warn!("toast: {e}");
            }
        });
        if let Err(e) = spawned {
            log::warn!("toast thread: {e}");
        }
    }
}
