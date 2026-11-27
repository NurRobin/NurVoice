//! The key sequence that pastes a schnipsel, from the config value `paste_keys`.
//!
//! The config names the chord as the user sees it on Linux and Windows
//! ("ctrl+v", "ctrl+shift+v", "shift+insert"). The sequence is a list of `Key`s,
//! that is positions on the keyboard, pressed in order and released in reverse;
//! each backend turns them into its own events. macOS pastes with Command, so
//! there Ctrl reads as Command (`Key::KEY_LEFTMETA`, the key beside the space bar
//! that macOS calls Command); "cmd+v" is accepted everywhere and means the
//! platform's own paste.

use crate::keys::Key;

/// What `paste_keys` asks for. Unknown values mean the normal paste.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteKeys {
    /// Ctrl+V, Command+V on macOS. Also "cmd+v".
    Normal,
    /// Ctrl+Shift+V, the paste of Linux terminals; Command+Shift+V on macOS.
    CtrlShiftV,
    /// Shift+Insert; macOS has no Insert key and uses Command+V.
    ShiftInsert,
}

/// The operating systems whose paste chords differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    Windows,
    MacOs,
}

impl Os {
    pub const fn current() -> Os {
        if cfg!(target_os = "macos") {
            Os::MacOs
        } else if cfg!(windows) {
            Os::Windows
        } else {
            Os::Linux
        }
    }
}

impl PasteKeys {
    pub fn parse(name: &str) -> PasteKeys {
        match name.trim().to_ascii_lowercase().replace(' ', "").as_str() {
            "ctrl+shift+v" => PasteKeys::CtrlShiftV,
            "shift+insert" => PasteKeys::ShiftInsert,
            _ => PasteKeys::Normal,
        }
    }

    /// Keys to press in order and release in reverse on `os`.
    pub fn keys(self, os: Os) -> &'static [Key] {
        use Key as K;
        match (os, self) {
            (Os::MacOs, PasteKeys::CtrlShiftV) => &[K::KEY_LEFTMETA, K::KEY_LEFTSHIFT, K::KEY_V],
            (Os::MacOs, _) => &[K::KEY_LEFTMETA, K::KEY_V],
            (_, PasteKeys::CtrlShiftV) => &[K::KEY_LEFTCTRL, K::KEY_LEFTSHIFT, K::KEY_V],
            (_, PasteKeys::ShiftInsert) => &[K::KEY_LEFTSHIFT, K::KEY_INSERT],
            (_, PasteKeys::Normal) => &[K::KEY_LEFTCTRL, K::KEY_V],
        }
    }
}

/// The sequence for `paste_keys` on this system.
pub fn keys(paste_keys: &str) -> &'static [Key] {
    PasteKeys::parse(paste_keys).keys(Os::current())
}

#[cfg(test)]
mod tests {
    use super::*;
    use Key as K;

    #[test]
    fn linux_and_windows_keep_the_chords_the_config_names() {
        for os in [Os::Linux, Os::Windows] {
            let k = |s| PasteKeys::parse(s).keys(os);
            assert_eq!(k("ctrl+v"), &[K::KEY_LEFTCTRL, K::KEY_V]);
            assert_eq!(k(" Ctrl + Shift + V "), &[K::KEY_LEFTCTRL, K::KEY_LEFTSHIFT, K::KEY_V]);
            assert_eq!(k("shift+insert"), &[K::KEY_LEFTSHIFT, K::KEY_INSERT]);
            assert_eq!(k("cmd+v"), &[K::KEY_LEFTCTRL, K::KEY_V]);
            assert_eq!(k("banana"), &[K::KEY_LEFTCTRL, K::KEY_V], "unknown falls back to Ctrl+V");
            assert_eq!(k(""), &[K::KEY_LEFTCTRL, K::KEY_V]);
        }
    }

    #[test]
    fn macos_pastes_with_command() {
        let k = |s| PasteKeys::parse(s).keys(Os::MacOs);
        assert_eq!(k("ctrl+v"), &[K::KEY_LEFTMETA, K::KEY_V]);
        assert_eq!(k("cmd+v"), &[K::KEY_LEFTMETA, K::KEY_V]);
        assert_eq!(k("ctrl+shift+v"), &[K::KEY_LEFTMETA, K::KEY_LEFTSHIFT, K::KEY_V]);
        assert_eq!(k("shift+insert"), &[K::KEY_LEFTMETA, K::KEY_V], "no Insert key on a Mac");
    }

    #[test]
    fn this_system() {
        let expected = if cfg!(target_os = "macos") { K::KEY_LEFTMETA } else { K::KEY_LEFTCTRL };
        assert_eq!(keys("ctrl+v"), &[expected, K::KEY_V]);
    }
}
