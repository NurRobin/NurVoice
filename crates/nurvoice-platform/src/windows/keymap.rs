//! Windows key positions and `Key`: scancode set 1 (what a low-level hook sees
//! in `KBDLLHOOKSTRUCT.scanCode` plus the extended flag) and virtual-key codes.
//! No FFI, so the tests run on every host.
//!
//! For the main block the set-1 scancode equals the evdev code (space 0x39 = 57),
//! because the Linux keycodes 1–88 were laid out after it. Keys with the E0
//! prefix ("extended") and the few codes above 0x58 come from a table. The
//! values follow the Chromium key table (`dom_code_data.inc`), which lists evdev
//! and Windows codes side by side.

use nurvoice_base::keys::Key;

/// Virtual-key codes used here (winuser.h). Kept as numbers so this module
/// needs no Windows bindings.
pub mod vk {
    pub const CANCEL: u16 = 0x03;
    pub const BACK: u16 = 0x08;
    pub const TAB: u16 = 0x09;
    pub const RETURN: u16 = 0x0D;
    pub const SHIFT: u16 = 0x10;
    pub const CONTROL: u16 = 0x11;
    pub const MENU: u16 = 0x12;
    pub const PAUSE: u16 = 0x13;
    pub const CAPITAL: u16 = 0x14;
    pub const ESCAPE: u16 = 0x1B;
    pub const SPACE: u16 = 0x20;
    pub const PRIOR: u16 = 0x21;
    pub const NEXT: u16 = 0x22;
    pub const END: u16 = 0x23;
    pub const HOME: u16 = 0x24;
    pub const LEFT: u16 = 0x25;
    pub const UP: u16 = 0x26;
    pub const RIGHT: u16 = 0x27;
    pub const DOWN: u16 = 0x28;
    pub const SNAPSHOT: u16 = 0x2C;
    pub const INSERT: u16 = 0x2D;
    pub const DELETE: u16 = 0x2E;
    pub const LWIN: u16 = 0x5B;
    pub const RWIN: u16 = 0x5C;
    pub const APPS: u16 = 0x5D;
    pub const F1: u16 = 0x70;
    pub const NUMLOCK: u16 = 0x90;
    pub const SCROLL: u16 = 0x91;
    pub const LSHIFT: u16 = 0xA0;
    pub const RSHIFT: u16 = 0xA1;
    pub const LCONTROL: u16 = 0xA2;
    pub const RCONTROL: u16 = 0xA3;
    pub const LMENU: u16 = 0xA4;
    pub const RMENU: u16 = 0xA5;
    /// Unassigned; AutoHotkey's masking key (`#MenuMaskKey vkE8`). No program
    /// reacts to it, but Windows counts it as "another key was pressed".
    pub const MASK: u16 = 0xE8;
}

/// Keys with the E0 prefix: (scancode without prefix, key).
const EXTENDED: &[(u16, Key)] = &[
    (0x1C, Key::KEY_KPENTER),
    (0x1D, Key::KEY_RIGHTCTRL),
    (0x35, Key::KEY_KPSLASH),
    (0x37, Key::KEY_SYSRQ),
    (0x38, Key::KEY_RIGHTALT),
    (0x45, Key::KEY_NUMLOCK),
    // Ctrl+Pause (Break)
    (0x46, Key::KEY_PAUSE),
    (0x47, Key::KEY_HOME),
    (0x48, Key::KEY_UP),
    (0x49, Key::KEY_PAGEUP),
    (0x4B, Key::KEY_LEFT),
    (0x4D, Key::KEY_RIGHT),
    (0x4F, Key::KEY_END),
    (0x50, Key::KEY_DOWN),
    (0x51, Key::KEY_PAGEDOWN),
    (0x52, Key::KEY_INSERT),
    (0x53, Key::KEY_DELETE),
    (0x5B, Key::KEY_LEFTMETA),
    (0x5C, Key::KEY_RIGHTMETA),
    (0x5D, Key::KEY_COMPOSE),
    (0x5E, Key::KEY_POWER),
    (0x5F, Key::KEY_SLEEP),
    (0x63, Key::KEY_WAKEUP),
    (0x10, Key::KEY_PREVIOUSSONG),
    (0x19, Key::KEY_NEXTSONG),
    (0x20, Key::KEY_MUTE),
    (0x21, Key::KEY_CALC),
    (0x22, Key::KEY_PLAYPAUSE),
    (0x24, Key::KEY_STOPCD),
    (0x2E, Key::KEY_VOLUMEDOWN),
    (0x30, Key::KEY_VOLUMEUP),
    (0x32, Key::KEY_HOMEPAGE),
    (0x65, Key::KEY_SEARCH),
    (0x66, Key::KEY_BOOKMARKS),
    (0x67, Key::KEY_REFRESH),
    (0x68, Key::KEY_STOP),
    (0x69, Key::KEY_FORWARD),
    (0x6A, Key::KEY_BACK),
    (0x6B, Key::KEY_COMPUTER),
    (0x6C, Key::KEY_MAIL),
    (0x6D, Key::KEY_MEDIA),
];

/// Codes without prefix outside the range where scancode = evdev code.
const PLAIN_HIGH: &[(u16, Key)] = &[
    // Alt+PrintScreen arrives as SysRq
    (0x54, Key::KEY_SYSRQ),
    (0x59, Key::KEY_KPEQUAL),
    (0x64, Key::KEY_F13),
    (0x65, Key::KEY_F14),
    (0x66, Key::KEY_F15),
    (0x67, Key::KEY_F16),
    (0x68, Key::KEY_F17),
    (0x69, Key::KEY_F18),
    (0x6A, Key::KEY_F19),
    (0x6B, Key::KEY_F20),
    (0x6C, Key::KEY_F21),
    (0x6D, Key::KEY_F22),
    (0x6E, Key::KEY_F23),
    (0x76, Key::KEY_F24),
    (0x70, Key::KEY_KATAKANAHIRAGANA),
    (0x71, Key::KEY_HANJA),
    (0x72, Key::KEY_HANGEUL),
    (0x73, Key::KEY_RO),
    (0x79, Key::KEY_HENKAN),
    (0x7B, Key::KEY_MUHENKAN),
    (0x7D, Key::KEY_YEN),
    (0x7E, Key::KEY_KPCOMMA),
    // Korean keyboards send these for Hanja and Han/Yeong
    (0xF1, Key::KEY_HANJA),
    (0xF2, Key::KEY_HANGEUL),
];

/// Where the set-1 scancode is the evdev code.
fn plain_is_evdev(scan: u16) -> bool {
    matches!(scan, 0x01..=0x53 | 0x56..=0x58)
}

/// The key at a scancode. `vk` decides the one code Windows shares between two
/// keys: 0x45 without prefix is Pause (vk PAUSE) and NumLock otherwise. None for
/// codes NurVoice does not know and for the fake Shift (E0 2A, E0 36) that
/// keyboards send around the navigation keys while NumLock is on.
pub fn key_from_scan(scan: u16, extended: bool, vk: u16) -> Option<Key> {
    if extended {
        if matches!(scan, 0x2A | 0x36) {
            return None;
        }
        return EXTENDED.iter().find(|(s, _)| *s == scan).map(|(_, k)| *k);
    }
    if scan == 0x45 {
        return Some(if vk == vk::PAUSE { Key::KEY_PAUSE } else { Key::KEY_NUMLOCK });
    }
    if plain_is_evdev(scan) {
        return Some(Key(scan));
    }
    PLAIN_HIGH.iter().find(|(s, _)| *s == scan).map(|(_, k)| *k)
}

/// The scancode and extended flag that make `key`, for `SendInput`.
pub fn scan_of(key: Key) -> Option<(u16, bool)> {
    if key == Key::KEY_PAUSE {
        return Some((0x45, false));
    }
    if key == Key::KEY_NUMLOCK {
        return Some((0x45, true));
    }
    if key.0 <= 0xFF && plain_is_evdev(key.0) {
        return Some((key.0, false));
    }
    if let Some((s, _)) = EXTENDED.iter().find(|(_, k)| *k == key) {
        return Some((*s, true));
    }
    PLAIN_HIGH.iter().find(|(_, k)| *k == key).map(|(s, _)| (*s, false))
}

/// Virtual keys whose position does not depend on the layout, and the
/// letters and digits by their US position. `Key → vk` takes the first match.
const VK_KEYS: &[(u16, Key)] = &[
    (vk::LSHIFT, Key::KEY_LEFTSHIFT),
    (vk::RSHIFT, Key::KEY_RIGHTSHIFT),
    (vk::LCONTROL, Key::KEY_LEFTCTRL),
    (vk::RCONTROL, Key::KEY_RIGHTCTRL),
    (vk::LMENU, Key::KEY_LEFTALT),
    (vk::RMENU, Key::KEY_RIGHTALT),
    (vk::LWIN, Key::KEY_LEFTMETA),
    (vk::RWIN, Key::KEY_RIGHTMETA),
    // generic modifiers from programs that inject without a side
    (vk::SHIFT, Key::KEY_LEFTSHIFT),
    (vk::CONTROL, Key::KEY_LEFTCTRL),
    (vk::MENU, Key::KEY_LEFTALT),
    (vk::BACK, Key::KEY_BACKSPACE),
    (vk::TAB, Key::KEY_TAB),
    (vk::RETURN, Key::KEY_ENTER),
    (vk::PAUSE, Key::KEY_PAUSE),
    (vk::CANCEL, Key::KEY_PAUSE),
    (vk::CAPITAL, Key::KEY_CAPSLOCK),
    (vk::ESCAPE, Key::KEY_ESC),
    (vk::SPACE, Key::KEY_SPACE),
    (vk::PRIOR, Key::KEY_PAGEUP),
    (vk::NEXT, Key::KEY_PAGEDOWN),
    (vk::END, Key::KEY_END),
    (vk::HOME, Key::KEY_HOME),
    (vk::LEFT, Key::KEY_LEFT),
    (vk::UP, Key::KEY_UP),
    (vk::RIGHT, Key::KEY_RIGHT),
    (vk::DOWN, Key::KEY_DOWN),
    (vk::SNAPSHOT, Key::KEY_SYSRQ),
    (vk::INSERT, Key::KEY_INSERT),
    (vk::DELETE, Key::KEY_DELETE),
    (vk::APPS, Key::KEY_COMPOSE),
    (vk::NUMLOCK, Key::KEY_NUMLOCK),
    (vk::SCROLL, Key::KEY_SCROLLLOCK),
];

const LETTERS: [Key; 26] = [
    Key::KEY_A,
    Key::KEY_B,
    Key::KEY_C,
    Key::KEY_D,
    Key::KEY_E,
    Key::KEY_F,
    Key::KEY_G,
    Key::KEY_H,
    Key::KEY_I,
    Key::KEY_J,
    Key::KEY_K,
    Key::KEY_L,
    Key::KEY_M,
    Key::KEY_N,
    Key::KEY_O,
    Key::KEY_P,
    Key::KEY_Q,
    Key::KEY_R,
    Key::KEY_S,
    Key::KEY_T,
    Key::KEY_U,
    Key::KEY_V,
    Key::KEY_W,
    Key::KEY_X,
    Key::KEY_Y,
    Key::KEY_Z,
];

/// F1–F12 are 59–68, 87, 88 in evdev; F13–F24 are 183–194.
fn f_key(n: u16) -> Key {
    match n {
        1..=10 => Key(58 + n),
        11 | 12 => Key(76 + n),
        _ => Key(170 + n),
    }
}

/// The key for a virtual-key code, for events without a usable scancode
/// (programs that inject keys by vk only). Letters and digits mean their US
/// position, as a config name does.
pub fn key_from_vk(code: u16) -> Option<Key> {
    match code {
        0x30 => Some(Key::KEY_0),
        0x31..=0x39 => Some(Key(code - 0x31 + Key::KEY_1.0)),
        0x41..=0x5A => Some(LETTERS[(code - 0x41) as usize]),
        0x70..=0x87 => Some(f_key(code - vk::F1 + 1)),
        _ => VK_KEYS.iter().find(|(v, _)| *v == code).map(|(_, k)| *k),
    }
}

/// The virtual key for `key`, for `SendInput`. Letters become the vk of that
/// letter, so a pasted Ctrl+V is the V of the active layout, as Windows
/// programs expect for their shortcuts.
pub fn vk_of(key: Key) -> Option<u16> {
    if let Some(i) = LETTERS.iter().position(|k| *k == key) {
        return Some(0x41 + i as u16);
    }
    if key == Key::KEY_0 {
        return Some(0x30);
    }
    if (Key::KEY_1.0..=Key::KEY_9.0).contains(&key.0) {
        return Some(0x31 + key.0 - Key::KEY_1.0);
    }
    if let Some(n) = (1..=24).find(|n| f_key(*n) == key) {
        return Some(vk::F1 + n - 1);
    }
    VK_KEYS.iter().find(|(_, k)| *k == key).map(|(v, _)| *v)
}

/// The left/right virtual key of a modifier, for `GetAsyncKeyState`.
pub fn modifier_vk(key: Key) -> Option<u16> {
    Some(match key {
        Key::KEY_LEFTSHIFT => vk::LSHIFT,
        Key::KEY_RIGHTSHIFT => vk::RSHIFT,
        Key::KEY_LEFTCTRL => vk::LCONTROL,
        Key::KEY_RIGHTCTRL => vk::RCONTROL,
        Key::KEY_LEFTALT => vk::LMENU,
        Key::KEY_RIGHTALT => vk::RMENU,
        Key::KEY_LEFTMETA => vk::LWIN,
        Key::KEY_RIGHTMETA => vk::RWIN,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_block_scancodes_are_evdev_codes() {
        assert_eq!(key_from_scan(0x39, false, vk::SPACE), Some(Key::KEY_SPACE));
        assert_eq!(key_from_scan(0x1D, false, vk::LCONTROL), Some(Key::KEY_LEFTCTRL));
        assert_eq!(key_from_scan(0x38, false, vk::LMENU), Some(Key::KEY_LEFTALT));
        assert_eq!(key_from_scan(0x2A, false, vk::LSHIFT), Some(Key::KEY_LEFTSHIFT));
        assert_eq!(key_from_scan(0x36, false, vk::RSHIFT), Some(Key::KEY_RIGHTSHIFT));
        assert_eq!(key_from_scan(0x2F, false, 0x56), Some(Key::KEY_V));
        assert_eq!(key_from_scan(0x56, false, 0xE2), Some(Key::KEY_102ND), "<> on German keyboards");
        assert_eq!(key_from_scan(0x3A, false, vk::CAPITAL), Some(Key::KEY_CAPSLOCK));
        assert_eq!(key_from_scan(0x57, false, 0x7A), Some(Key::KEY_F11));
        assert_eq!(key_from_scan(0x58, false, 0x7B), Some(Key::KEY_F12));
        assert_eq!(key_from_scan(0x47, false, 0x67), Some(Key::KEY_KP7), "numpad Home is KP7");
    }

    #[test]
    fn extended_keys_have_their_own_codes() {
        assert_eq!(key_from_scan(0x1D, true, vk::RCONTROL), Some(Key::KEY_RIGHTCTRL));
        assert_eq!(key_from_scan(0x38, true, vk::RMENU), Some(Key::KEY_RIGHTALT));
        assert_eq!(key_from_scan(0x5B, true, vk::LWIN), Some(Key::KEY_LEFTMETA));
        assert_eq!(key_from_scan(0x5C, true, vk::RWIN), Some(Key::KEY_RIGHTMETA));
        assert_eq!(key_from_scan(0x5D, true, vk::APPS), Some(Key::KEY_COMPOSE));
        assert_eq!(key_from_scan(0x52, true, vk::INSERT), Some(Key::KEY_INSERT));
        assert_eq!(key_from_scan(0x1C, true, vk::RETURN), Some(Key::KEY_KPENTER));
        assert_eq!(key_from_scan(0x37, true, vk::SNAPSHOT), Some(Key::KEY_SYSRQ));
        assert_eq!(key_from_scan(0x54, false, vk::SNAPSHOT), Some(Key::KEY_SYSRQ), "Alt+PrintScreen");
    }

    #[test]
    fn pause_and_numlock_share_0x45() {
        assert_eq!(key_from_scan(0x45, false, vk::PAUSE), Some(Key::KEY_PAUSE));
        assert_eq!(key_from_scan(0x45, true, vk::NUMLOCK), Some(Key::KEY_NUMLOCK));
        assert_eq!(key_from_scan(0x45, false, vk::NUMLOCK), Some(Key::KEY_NUMLOCK));
        assert_eq!(key_from_scan(0x46, true, vk::CANCEL), Some(Key::KEY_PAUSE), "Ctrl+Pause");
        assert_eq!(key_from_scan(0x46, false, vk::SCROLL), Some(Key::KEY_SCROLLLOCK));
    }

    #[test]
    fn f13_to_f24_work_as_dedicated_hotkeys() {
        let f: Vec<_> = [0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x6B, 0x6C, 0x6D, 0x6E, 0x76]
            .into_iter()
            .map(|s| key_from_scan(s, false, 0).unwrap().config_name())
            .collect();
        let want: Vec<_> = (13..=24).map(|n| format!("f{n}")).collect();
        assert_eq!(f, want);
        for k in [Key::KEY_F13, Key::KEY_F24, Key::KEY_PAUSE, Key::KEY_SCROLLLOCK, Key::KEY_COMPOSE] {
            assert!(nurvoice_base::chord::is_dedicated(k), "{k:?}");
        }
    }

    #[test]
    fn fake_shift_and_unknown_codes_are_none() {
        assert_eq!(key_from_scan(0x2A, true, vk::LSHIFT), None);
        assert_eq!(key_from_scan(0x36, true, vk::RSHIFT), None);
        assert_eq!(key_from_scan(0x00, false, 0), None);
        assert_eq!(key_from_scan(0x55, false, 0), None);
        assert_eq!(key_from_scan(0x7F, true, 0), None);
    }

    #[test]
    fn scan_of_inverts_key_from_scan() {
        let mut n = 0;
        for ext in [false, true] {
            for scan in 0..=0xFFu16 {
                let vk = if scan == 0x45 && !ext { vk::PAUSE } else { 0 };
                if let Some(k) = key_from_scan(scan, ext, vk) {
                    n += 1;
                    let (s, e) = scan_of(k).unwrap_or_else(|| panic!("{k:?}"));
                    assert_eq!(key_from_scan(s, e, vk_of(k).unwrap_or(0)), Some(k), "{scan:#x} {ext}");
                }
            }
        }
        assert!(n > 120, "{n}");
    }

    #[test]
    fn every_table_key_has_a_name() {
        for (_, k) in EXTENDED.iter().chain(PLAIN_HIGH).chain(VK_KEYS) {
            assert!(k.name().is_some(), "{k:?}");
        }
        for s in 0x01..=0x58u16 {
            if plain_is_evdev(s) {
                assert!(Key(s).name().is_some(), "{s:#x}");
            }
        }
    }

    #[test]
    fn virtual_keys() {
        assert_eq!(vk_of(Key::KEY_V), Some(0x56));
        assert_eq!(vk_of(Key::KEY_A), Some(0x41));
        assert_eq!(vk_of(Key::KEY_Z), Some(0x5A));
        assert_eq!(vk_of(Key::KEY_0), Some(0x30));
        assert_eq!(vk_of(Key::KEY_1), Some(0x31));
        assert_eq!(vk_of(Key::KEY_9), Some(0x39));
        assert_eq!(vk_of(Key::KEY_LEFTCTRL), Some(vk::LCONTROL));
        assert_eq!(vk_of(Key::KEY_LEFTSHIFT), Some(vk::LSHIFT));
        assert_eq!(vk_of(Key::KEY_INSERT), Some(vk::INSERT));
        assert_eq!(vk_of(Key::KEY_F1), Some(0x70));
        assert_eq!(vk_of(Key::KEY_F12), Some(0x7B));
        assert_eq!(vk_of(Key::KEY_F13), Some(0x7C));
        assert_eq!(vk_of(Key::KEY_F24), Some(0x87));
        for code in (0x30..=0x39).chain(0x41..=0x5A).chain(0x70..=0x87) {
            let k = key_from_vk(code).unwrap();
            assert_eq!(vk_of(k), Some(code), "{code:#x}");
        }
        assert_eq!(key_from_vk(vk::CONTROL), Some(Key::KEY_LEFTCTRL));
        assert_eq!(key_from_vk(vk::RMENU), Some(Key::KEY_RIGHTALT));
        assert_eq!(key_from_vk(vk::MASK), None);
    }

    #[test]
    fn modifier_vks_are_sided() {
        assert_eq!(modifier_vk(Key::KEY_RIGHTALT), Some(vk::RMENU));
        assert_eq!(modifier_vk(Key::KEY_LEFTMETA), Some(vk::LWIN));
        assert_eq!(modifier_vk(Key::KEY_SPACE), None);
    }
}
