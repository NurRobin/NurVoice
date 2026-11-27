//! The paste on Windows without FFI: which key strokes `SendInput` gets, and
//! when Windows would drop them.
//!
//! `SendInput` into a window of a process with a higher integrity level (an
//! elevated program, Task Manager, a UAC-started console) is blocked by UIPI,
//! and neither the return value nor `GetLastError` says so. So the paster
//! compares integrity levels first and reports `PasteBlocked` instead of
//! pretending to have pasted.

use anyhow::{Result, anyhow};
use nurvoice_base::keys::Key;

use super::keymap::{scan_of, vk_of};

/// One key event for `SendInput` (`KEYBDINPUT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stroke {
    pub vk: u16,
    pub scan: u16,
    pub extended: bool,
    pub up: bool,
}

/// Presses `keys` in order and releases them in reverse. Letters go as the
/// virtual key of that letter (V of the active layout); the scancode is sent
/// along for programs that read it.
pub fn strokes(keys: &[Key]) -> Result<Vec<Stroke>> {
    let mut down = Vec::with_capacity(keys.len());
    for &k in keys {
        let vk = vk_of(k).ok_or_else(|| anyhow!("no virtual key for {}", k.config_name()))?;
        let (scan, extended) = scan_of(k).unwrap_or((0, false));
        down.push(Stroke { vk, scan, extended, up: false });
    }
    let up: Vec<Stroke> = down.iter().rev().map(|s| Stroke { up: true, ..*s }).collect();
    down.extend(up);
    Ok(down)
}

/// Mandatory integrity levels (the last sub-authority of the label SID).
pub mod level {
    pub const LOW: u32 = 0x1000;
    pub const MEDIUM: u32 = 0x2000;
    pub const HIGH: u32 = 0x3000;
    pub const SYSTEM: u32 = 0x4000;
}

/// What could be learned about the process behind the foreground window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// Its integrity level.
    Level(u32),
    /// Opening it or its token was refused: an elevated program, another
    /// user's process or a protected one. All of them are out of reach.
    Denied,
    /// No foreground window, or it went away while looking.
    Unknown,
}

/// Whether Windows would drop synthetic keys from a process at `own` into `target`.
/// When nothing is known the paste is tried.
pub fn blocked(own: Option<u32>, target: Target) -> bool {
    match (own, target) {
        (_, Target::Denied) => true,
        (Some(own), Target::Level(t)) => t > own,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::keymap::vk;
    use Key as K;

    fn s(vk: u16, scan: u16, extended: bool, up: bool) -> Stroke {
        Stroke { vk, scan, extended, up }
    }

    #[test]
    fn ctrl_v_presses_in_order_and_releases_in_reverse() {
        let keys = nurvoice_base::paste::PasteKeys::parse("ctrl+v").keys(nurvoice_base::paste::Os::Windows);
        assert_eq!(
            strokes(keys).unwrap(),
            vec![
                s(vk::LCONTROL, 0x1D, false, false),
                s(0x56, 0x2F, false, false),
                s(0x56, 0x2F, false, true),
                s(vk::LCONTROL, 0x1D, false, true),
            ]
        );
    }

    #[test]
    fn ctrl_shift_v_and_shift_insert() {
        let st = strokes(&[K::KEY_LEFTCTRL, K::KEY_LEFTSHIFT, K::KEY_V]).unwrap();
        let order: Vec<_> = st.iter().map(|s| (s.vk, s.up)).collect();
        assert_eq!(
            order,
            vec![
                (vk::LCONTROL, false),
                (vk::LSHIFT, false),
                (0x56, false),
                (0x56, true),
                (vk::LSHIFT, true),
                (vk::LCONTROL, true)
            ]
        );
        let st = strokes(&[K::KEY_LEFTSHIFT, K::KEY_INSERT]).unwrap();
        assert_eq!(st[1], s(vk::INSERT, 0x52, true, false), "Insert is an extended key");
        assert_eq!(st.len(), 4);
    }

    #[test]
    fn keys_without_a_virtual_key_are_an_error() {
        assert!(strokes(&[K::KEY_LEFTCTRL, K::KEY_KPENTER]).is_err());
    }

    #[test]
    fn uipi_blocks_only_upwards() {
        use level::*;
        assert!(!blocked(Some(MEDIUM), Target::Level(MEDIUM)));
        assert!(!blocked(Some(MEDIUM), Target::Level(LOW)));
        assert!(blocked(Some(MEDIUM), Target::Level(HIGH)), "elevated window");
        assert!(blocked(Some(MEDIUM), Target::Level(SYSTEM)));
        assert!(!blocked(Some(HIGH), Target::Level(HIGH)), "NurVoice itself elevated");
        assert!(blocked(Some(MEDIUM), Target::Denied));
        assert!(!blocked(Some(MEDIUM), Target::Unknown));
        assert!(!blocked(None, Target::Level(HIGH)), "own level unknown: try");
    }
}
