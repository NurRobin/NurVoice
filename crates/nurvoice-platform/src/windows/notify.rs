//! Windows toasts through notify-rust (WinRT). The AppUserModelID and its
//! fallback are explained in `crate::toast`.

use std::path::PathBuf;
use std::thread;

use notify_rust::NotificationResponse;
use nurvoice_base::ports::{Notice, NoticeClick, Notifier, OnNoticeClick};

use crate::toast;

pub struct Toast {
    app_id: Option<&'static str>,
    on_click: Option<OnNoticeClick>,
}

impl Toast {
    /// Looks for the Start menu shortcut once, at daemon start.
    pub fn new() -> Self {
        let exists = std::env::var_os("APPDATA").is_some_and(|a| toast::shortcut(&PathBuf::from(a)).exists());
        if !exists {
            log::info!("no Start menu shortcut with AppUserModelID {}: toasts appear as Windows PowerShell", toast::APP_ID);
        }
        Self { app_id: toast::app_id(exists), on_click: None }
    }
}

impl Default for Toast {
    fn default() -> Self {
        Self::new()
    }
}

impl Notifier for Toast {
    fn notify(&self, notice: Notice<'_>) {
        let mut n = notify_rust::Notification::new();
        n.summary(notice.summary).body(notice.body);
        if let Some(id) = self.app_id {
            n.app_id(id);
        }
        let (recording, on_click) = (notice.recording, self.on_click.clone());
        // WinRT activation can take a moment; the control loop never waits.
        // The thread stays until the toast is clicked or gone.
        let spawned = thread::Builder::new().name("toast".into()).spawn(move || {
            let shown = n.show().and_then(|h| {
                h.wait_for_response(|r: &NotificationResponse| {
                    if let (NotificationResponse::Default, Some(f)) = (r, &on_click) {
                        f(NoticeClick { recording, token: None });
                    }
                })
            });
            if let Err(e) = shown {
                log::warn!("toast: {e}");
            }
        });
        if let Err(e) = spawned {
            log::warn!("toast thread: {e}");
        }
    }
    fn on_click(&mut self, f: OnNoticeClick) {
        self.on_click = Some(f);
    }
}
