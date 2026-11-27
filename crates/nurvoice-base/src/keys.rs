//! Keys by position on the keyboard. A `Key` holds the Linux evdev code, on every
//! platform; backends translate their scancodes into it. Names are the evdev
//! names (`KEY_SPACE`), which the config uses lowercased and without `KEY_`.

#[path = "keys_table.rs"]
mod table;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Key(pub u16);

impl Key {
    /// Full evdev name such as "KEY_SPACE" or "BTN_LEFT"; None for unnamed codes.
    pub fn name(self) -> Option<&'static str> {
        table::NAMES.iter().find(|(_, c)| *c == self.0).map(|(n, _)| *n)
    }

    /// Looks up a full evdev name ("KEY_SPACE"), aliases included.
    pub fn from_name(name: &str) -> Option<Key> {
        table::NAMES.iter().find(|(n, _)| *n == name).map(|(_, c)| Key(*c))
    }

    /// Config spelling: "space", "f9", "leftctrl".
    pub fn parse_config(name: &str) -> Option<Key> {
        Key::from_name(&format!("KEY_{}", name.to_ascii_uppercase()))
    }

    /// Inverse of `parse_config`. Codes outside the KEY_ range keep their prefix
    /// ("btn_left"), unnamed codes read "unknown key: N", as evdev prints them.
    pub fn config_name(self) -> String {
        let name = match self.name() {
            Some(n) => n.to_string(),
            None => format!("unknown key: {}", self.0),
        };
        name.strip_prefix("KEY_").unwrap_or(&name).to_ascii_lowercase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_names_round_trip() {
        assert_eq!(Key::parse_config("space"), Some(Key::KEY_SPACE));
        assert_eq!(Key::parse_config("F9"), Some(Key(67)));
        assert_eq!(Key::KEY_LEFTCTRL.config_name(), "leftctrl");
        assert_eq!(Key(0x110).config_name(), "btn_left");
        assert_eq!(Key(0x2ff).config_name(), "unknown key: 767");
        assert_eq!(Key::parse_config("banana"), None);
        assert_eq!(Key::parse_config("btn_left"), None, "only KEY_ names are keys");
    }

    /// Existing configs stay valid: every name evdev parses means the same code
    /// here, and every code prints the same name.
    #[cfg(target_os = "linux")]
    #[test]
    fn matches_the_evdev_crate() {
        use std::str::FromStr;
        for (name, code) in table::NAMES {
            assert_eq!(evdev::KeyCode::from_str(name).map(|k| k.0), Ok(code), "{name}");
        }
        let mut named = 0;
        for code in 0..0x300u16 {
            let theirs = format!("{:?}", evdev::KeyCode(code));
            if theirs.starts_with("unknown key") {
                assert_eq!(Key(code).name(), None, "{code}");
                continue;
            }
            named += 1;
            assert_eq!(Key(code).name(), Some(theirs.as_str()), "{code}");
            if let Some(short) = theirs.strip_prefix("KEY_") {
                assert_eq!(Key::parse_config(&short.to_ascii_lowercase()), Some(Key(code)));
            }
        }
        assert!(named > 400, "{named}");
    }
}
