//! Which AppUserModelID a Windows toast uses.
//!
//! A program that is not an MSIX package only gets toasts under its own
//! name and icon when a Start menu shortcut carries its AppUserModelID; the
//! installer creates `NurVoice.lnk` with [`APP_ID`].
//! Without that shortcut Windows drops toasts of an unknown id silently, so
//! the fallback is PowerShell's registered id: the toast appears, but under
//! "Windows PowerShell" with its icon.

use std::path::{Path, PathBuf};

/// The AppUserModelID on NurVoice's Start menu shortcut.
pub const APP_ID: &str = "NurRobin.NurVoice";

/// `%APPDATA%\Microsoft\Windows\Start Menu\Programs\NurVoice.lnk`.
pub fn shortcut(appdata: &Path) -> PathBuf {
    ["Microsoft", "Windows", "Start Menu", "Programs", "NurVoice.lnk"].iter().fold(appdata.to_path_buf(), |p, c| p.join(c))
}

/// Our id when the shortcut exists, otherwise None for notify-rust's
/// PowerShell fallback.
pub fn app_id(shortcut_exists: bool) -> Option<&'static str> {
    shortcut_exists.then_some(APP_ID)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn falls_back_without_the_shortcut() {
        assert_eq!(app_id(true), Some(APP_ID));
        assert_eq!(app_id(false), None);
        assert!(shortcut(Path::new("/appdata")).ends_with("Start Menu/Programs/NurVoice.lnk"));
    }
}
