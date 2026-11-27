//! Labels for a chord as printed on the keys of the active layout, e.g.
//! "ctrl+alt+y" on a German layout gives ["STRG", "ALT", "Z"] with a German
//! interface, ["CTRL", "ALT", "Z"] with an English one. Config names
//! mean a position on the keyboard (`nurvoice_base::keys`); what that
//! position prints comes from the layout. Linux asks xkbcommon for the
//! layout KDE, GNOME or localectl names (US without any); Windows asks the
//! active keyboard layout
//! (`ToUnicodeEx`, else `GetKeyNameTextW`); macOS (UCKeyTranslate) is not
//! written yet and shows the config name.

use nurvoice_base::chord::Binding;
use nurvoice_base::i18n::tr;
use nurvoice_base::keys::Key;

pub fn keycaps(chord: &str) -> Vec<String> {
    // modifiers in a fixed order, however the config spells them
    let chord = Binding::parse(chord).map_or_else(|_| chord.to_string(), |b| b.to_string());
    let layout = imp::Layout::current();
    chord
        .split('+')
        .map(|p| match p.trim() {
            "ctrl" => tr("CTRL").to_string(),
            "alt" => "ALT".into(),
            "shift" => tr("SHIFT").into(),
            "super" => imp::super_cap(),
            k => key_label(k, &layout),
        })
        .collect()
}

fn key_label(k: &str, layout: &imp::Layout) -> String {
    let named = match k {
        "space" => Some(tr("SPACE")),
        "enter" => Some("ENTER"),
        "tab" => Some("TAB"),
        "esc" => Some("ESC"),
        "backspace" => Some(tr("BACKSPACE")),
        "insert" => Some(tr("INSERT")),
        "delete" => Some(tr("DELETE")),
        "home" => Some(tr("HOME")),
        "end" => Some(tr("END")),
        "pageup" => Some(tr("PG UP")),
        "pagedown" => Some(tr("PG DN")),
        "up" => Some("↑"),
        "down" => Some("↓"),
        "left" => Some("←"),
        "right" => Some("→"),
        "scrolllock" => Some(tr("SCROLL LOCK")),
        "compose" | "menu" => Some(tr("MENU")),
        "sysrq" => Some(tr("PRINT")),
        "pause" => Some("PAUSE"),
        _ => None,
    };
    if let Some(n) = named {
        return n.into();
    }
    if k.starts_with('f') && k[1..].parse::<u32>().is_ok() {
        return k.to_uppercase();
    }
    Key::parse_config(k).and_then(|key| layout.printed(key)).unwrap_or_else(|| k.to_uppercase())
}

#[cfg(target_os = "linux")]
mod imp {
    use std::path::PathBuf;
    use std::process::Command;

    use nurvoice_base::keys::Key;
    use xkbcommon::xkb;

    pub fn super_cap() -> String {
        nurvoice_base::chord::super_name().to_uppercase()
    }

    /// The compiled system layout; None when xkbcommon cannot build it.
    pub struct Layout(Option<xkb::State>);

    impl Layout {
        pub fn current() -> Self {
            let (layout, variant) = system_layout();
            let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
            let km = xkb::Keymap::new_from_names(&ctx, "", "", &layout, &variant, None, xkb::KEYMAP_COMPILE_NO_FLAGS);
            Self(km.map(|km| xkb::State::new(&km)))
        }

        /// What the key at this position prints, uppercased; None for keys
        /// that print nothing or a control character.
        pub fn printed(&self, key: Key) -> Option<String> {
            super::clean(&self.0.as_ref()?.key_get_utf8(xkb::Keycode::new(u32::from(key.0) + 8)))
        }
    }

    /// (layout, variant): the desktop's own setting (KDE, GNOME) wins over
    /// the system default.
    pub fn system_layout() -> (String, String) {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let kde = std::fs::read_to_string(home.join(".config/kxkbrc")).unwrap_or_default();
        let field = |text: &str, key: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(key).map(|v| v.split(',').next().unwrap_or("").trim().to_string()))
                .filter(|v| !v.is_empty())
        };
        if let Some(l) = field(&kde, "LayoutList=") {
            return (l, field(&kde, "VariantList=").unwrap_or_default());
        }
        if std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.to_ascii_uppercase().contains("GNOME")) {
            let out = Command::new("gsettings")
                .args(["get", "org.gnome.desktop.input-sources", "sources"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();
            if let Some(lv) = super::gnome_layout(&out) {
                return lv;
            }
        }
        let out = Command::new("localectl")
            .arg("status")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let lc = |key: &str| out.lines().find_map(|l| l.trim().strip_prefix(key).map(|v| v.trim().to_string()));
        (lc("X11 Layout:").unwrap_or_else(|| "us".into()), lc("X11 Variant:").unwrap_or_default())
    }
}

/// What the keys of the main block print on the active layout, uppercased;
/// empty where the layout cannot be read.
pub fn printed_keys() -> Vec<(Key, String)> {
    let layout = imp::Layout::current();
    (1..=86u16).map(Key).filter(|k| printable_scancode(*k).is_some()).filter_map(|k| Some((k, layout.printed(k)?))).collect()
}

/// A paste chord, given in US positions (Ctrl+V is the key at the US "V"),
/// for a layout whose keys print `printed`: a letter moves to the key that
/// prints it there (Dvorak's V sits on the US "."), and a layout without that
/// letter pastes with Shift+Insert. Without a table the chord stays.
pub fn paste_for_layout(keys: &[Key], printed: &[(Key, String)]) -> Vec<Key> {
    if printed.is_empty() {
        return keys.to_vec();
    }
    let mut out = Vec::with_capacity(keys.len());
    for &k in keys {
        let letter = k.name().and_then(|n| n.strip_prefix("KEY_")).filter(|l| l.len() == 1 && l.as_bytes()[0].is_ascii_uppercase());
        let Some(letter) = letter else {
            out.push(k);
            continue;
        };
        match printed.iter().find(|(_, p)| p == letter) {
            Some((at, _)) => out.push(*at),
            None => return vec![Key::KEY_LEFTSHIFT, Key::KEY_INSERT],
        }
    }
    out
}

/// The Windows scancode of a key that prints a character: the main block,
/// where scancode set 1 and the evdev code agree (`1` … `=`, `Q` … `]`,
/// `A` … `#`, `<` … `-` and the 102nd key `<>`). Everything else has a name.
pub fn printable_scancode(key: Key) -> Option<u32> {
    let c = u32::from(key.0);
    matches!(c, 2..=13 | 16..=27 | 30..=41 | 43..=53 | 86).then_some(c)
}

/// The first keyboard layout in GNOME's input sources, as
/// `gsettings get org.gnome.desktop.input-sources sources` prints them:
/// "[('xkb', 'de+nodeadkeys'), ('ibus', 'anthy')]" gives ("de", "nodeadkeys").
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn gnome_layout(sources: &str) -> Option<(String, String)> {
    let rest = &sources[sources.find("'xkb'")? + 5..];
    let start = rest.find('\'')? + 1;
    let end = start + rest[start..].find('\'')?;
    let (layout, variant) = rest[start..end].split_once('+').unwrap_or((&rest[start..end], ""));
    (!layout.is_empty()).then(|| (layout.to_string(), variant.to_string()))
}

/// Uppercased text a key prints; None for nothing or control characters.
/// Shared by the layout backends.
pub fn clean(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty() && !s.chars().any(char::is_control)).then(|| s.to_uppercase())
}

#[cfg(windows)]
mod imp {
    use nurvoice_base::keys::Key;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyNameTextW, GetKeyboardLayout, HKL, MAPVK_VSC_TO_VK, MapVirtualKeyExW, ToUnicodeEx,
    };

    pub fn super_cap() -> String {
        "WIN".into()
    }

    /// ToUnicodeEx flag: leave the keyboard state alone (Windows 10 1607+),
    /// so asking about a dead key does not change the next real key press.
    const KEEP_STATE: u32 = 0x4;

    /// The input layout of this (the UI's) thread, which follows the
    /// language the user switched to.
    pub struct Layout(HKL);

    impl Layout {
        pub fn current() -> Self {
            Self(unsafe { GetKeyboardLayout(0) })
        }

        pub fn printed(&self, key: Key) -> Option<String> {
            let sc = super::printable_scancode(key)?;
            let vk = unsafe { MapVirtualKeyExW(sc, MAPVK_VSC_TO_VK, self.0) };
            if vk != 0 {
                let state = [0u8; 256];
                let mut buf = [0u16; 8];
                let n = unsafe { ToUnicodeEx(vk, sc, state.as_ptr(), buf.as_mut_ptr(), buf.len() as i32, KEEP_STATE, self.0) };
                // negative: a dead key (^, ´), whose own character is in the buffer
                let len = n.unsigned_abs().min(buf.len() as u32) as usize;
                if let Some(s) = super::clean(&String::from_utf16_lossy(&buf[..len])) {
                    return Some(s);
                }
            }
            let mut name = [0u16; 32];
            let n = unsafe { GetKeyNameTextW((sc << 16) as i32, name.as_mut_ptr(), name.len() as i32) };
            super::clean(&String::from_utf16_lossy(&name[..n.max(0) as usize]))
        }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod imp {
    use nurvoice_base::keys::Key;

    // macOS shows the symbol in menus and its shortcut settings
    pub fn super_cap() -> String {
        "⌘".into()
    }

    pub struct Layout;

    impl Layout {
        pub fn current() -> Self {
            Layout
        }
        pub fn printed(&self, _key: Key) -> Option<String> {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keycaps_follow_the_layout() {
        assert_eq!(keycaps("ctrl+alt+space"), ["CTRL", "ALT", "SPACE"]);
        #[cfg(target_os = "linux")]
        {
            let meta = nurvoice_base::chord::super_name().to_uppercase();
            assert_eq!(keycaps("shift+super+f9"), ["SHIFT", meta.as_str(), "F9"]);
            let (layout, _) = imp::system_layout();
            if layout == "de" {
                // the key at the QWERTY "y" position is labelled Z on a German keyboard
                assert_eq!(keycaps("ctrl+y"), ["CTRL", "Z"]);
                assert_eq!(keycaps("ctrl+semicolon"), ["CTRL", "Ö"]);
            }
        }
    }

    #[test]
    fn paste_keys_follow_the_layout() {
        let k = |n: &str| Key::parse_config(n).unwrap();
        let ctrl_v = [Key::KEY_LEFTCTRL, Key::KEY_V];
        let qwertz: Vec<(Key, String)> = vec![(k("y"), "Z".into()), (k("z"), "Y".into()), (Key::KEY_V, "V".into())];
        assert_eq!(paste_for_layout(&ctrl_v, &qwertz), ctrl_v, "German: V stays where it is");
        // Dvorak prints V on the US "." key and K on the US "v"
        let dvorak: Vec<(Key, String)> = vec![(Key::KEY_V, "K".into()), (Key::KEY_DOT, "V".into())];
        assert_eq!(paste_for_layout(&ctrl_v, &dvorak), [Key::KEY_LEFTCTRL, Key::KEY_DOT]);
        let terminal = [Key::KEY_LEFTCTRL, Key::KEY_LEFTSHIFT, Key::KEY_V];
        assert_eq!(paste_for_layout(&terminal, &dvorak), [Key::KEY_LEFTCTRL, Key::KEY_LEFTSHIFT, Key::KEY_DOT]);
        // Cyrillic has no V at all
        let russian: Vec<(Key, String)> = vec![(Key::KEY_V, "М".into())];
        assert_eq!(paste_for_layout(&ctrl_v, &russian), [Key::KEY_LEFTSHIFT, Key::KEY_INSERT]);
        assert_eq!(paste_for_layout(&ctrl_v, &[]), ctrl_v, "no layout: unchanged");
        let shift_insert = [Key::KEY_LEFTSHIFT, Key::KEY_INSERT];
        assert_eq!(paste_for_layout(&shift_insert, &russian), shift_insert);
    }

    #[test]
    fn gnome_names_its_first_xkb_layout() {
        let lv = |s: &str| gnome_layout(s).map(|(l, v)| format!("{l}/{v}"));
        assert_eq!(lv("[('xkb', 'de+nodeadkeys'), ('xkb', 'us')]\n").as_deref(), Some("de/nodeadkeys"));
        assert_eq!(lv("[('ibus', 'anthy'), ('xkb', 'fr')]").as_deref(), Some("fr/"));
        assert_eq!(lv("@a(ss) []"), None);
        assert_eq!(lv(""), None);
    }

    #[test]
    fn printable_keys_have_their_scancode() {
        let sc = |n: &str| printable_scancode(Key::parse_config(n).unwrap());
        // scancode set 1: Q = 0x10, Y = 0x15, A = 0x1E, 1 = 0x02, <> = 0x56
        assert_eq!(sc("q"), Some(0x10));
        assert_eq!(sc("y"), Some(0x15));
        assert_eq!(sc("a"), Some(0x1e));
        assert_eq!(sc("1"), Some(0x02));
        assert_eq!(sc("102nd"), Some(0x56));
        for named in ["space", "enter", "leftctrl", "kp1", "f1", "esc", "tab"] {
            assert_eq!(sc(named), None, "{named}");
        }
        assert_eq!(clean(" ä "), Some("Ä".into()));
        assert_eq!(clean("\r"), None);
        assert_eq!(clean(""), None);
    }

    #[test]
    fn unknown_names_stay_readable() {
        assert_eq!(keycaps("ctrl+nosuchkey"), ["CTRL", "NOSUCHKEY"]);
    }
}
