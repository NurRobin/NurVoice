//! The shortcut rows of the settings and the setup assistant: presets, what
//! the rows show (key caps and gesture), and the check of a captured or
//! changed hotkey before it is written to the config.
//!
//! The config keeps one line per recording, `hotkey_snippet`, `hotkey_memo`
//! and `hotkey_meeting`, each a chord with an optional gesture word
//! (`nurvoice_base::chord::Hotkey`). Older configs and the standard preset
//! write `hotkey_memo = "double"`, the schnipsel chord tapped twice; it reads
//! as that and stays so until the memo row itself changes or the schnipsel
//! chord moves away from it.

use nurvoice_base::i18n::{tr, trf};
use nurvoice_base::chord::{Bindings, Conflict, Gesture, Hotkey, MEMO_DOUBLE, PRESET_STANDARD, Preset, Target};

use crate::settings::{self, Settings};

/// Order of the preset buttons; the last one, "EIGENE", has no preset.
pub const VORLAGEN: [Preset; 1] = [PRESET_STANDARD];
pub const EIGENE: i32 = VORLAGEN.len() as i32;

/// The order of the gesture choice under a row: HALTEN · TIPP · 2× TIPP.
pub const GESTEN: [Gesture; 3] = [Gesture::Hold, Gesture::Tap, Gesture::Double];

/// The row a callback names ("snippet", "memo", "meeting").
pub fn ziel(welches: &str) -> Option<Target> {
    Some(match welches {
        "snippet" => Target::Snippet,
        "memo" => Target::Memo,
        "meeting" => Target::Meeting,
        _ => return None,
    })
}

fn name(t: Target) -> &'static str {
    match t {
        Target::Snippet => tr("snippet"),
        Target::Memo => tr("memo"),
        Target::Meeting => tr("conversation"),
    }
}

fn geste_name(g: Gesture) -> &'static str {
    match g {
        Gesture::Hold => tr("hold"),
        Gesture::Tap => tr("tap"),
        Gesture::Double => tr("2× tap"),
    }
}

fn roh(c: &Settings, t: Target) -> String {
    match t {
        Target::Snippet => c.hotkey_snippet(),
        Target::Memo => c.hotkey_memo(),
        Target::Meeting => c.hotkey_meeting(),
    }
}

fn aus(s: &str) -> bool {
    matches!(s.trim(), "" | "off")
}

/// A config line read against a given schnipsel hotkey (for "double").
fn lesen(t: Target, s: &str, snippet: Option<Hotkey>) -> Option<Hotkey> {
    if aus(s) && t != Target::Snippet {
        return None;
    }
    if t == Target::Memo && s.trim().eq_ignore_ascii_case(MEMO_DOUBLE) {
        return snippet.map(|h| Hotkey { chord: h.chord, gesture: Gesture::Double });
    }
    Hotkey::parse(s, t.default_gesture()).ok()
}

/// The hotkey of a row as the config has it; None when it is off or unreadable.
pub fn hotkey(c: &Settings, t: Target) -> Option<Hotkey> {
    let snippet = lesen(Target::Snippet, &c.hotkey_snippet(), None);
    if t == Target::Snippet { snippet } else { lesen(t, &roh(c, t), snippet) }
}

fn alle(c: &Settings) -> [Option<Hotkey>; 3] {
    Target::ALL.map(|t| hotkey(c, t))
}

/// Index of the preset the config matches, else `EIGENE`.
pub fn vorlage(c: &Settings) -> i32 {
    let jetzt = alle(c);
    VORLAGEN
        .iter()
        .position(|p| Bindings::parse(p.snippet, p.memo, p.meeting).is_ok_and(|b| [Some(b.snippet), b.memo, b.meeting] == jetzt))
        .map_or(EIGENE, |i| i as i32)
}

pub fn anwenden(c: &mut Settings, p: &Preset) {
    c.set_str("hotkey_snippet", p.snippet);
    c.set_str("hotkey_memo", p.memo);
    c.set_str("hotkey_meeting", p.meeting);
}

/// Key caps of a row; empty when it has no shortcut.
pub fn kappen(c: &Settings, t: Target) -> Vec<String> {
    match hotkey(c, t) {
        Some(h) => settings::keycaps(&h.chord.to_string()),
        None if aus(&roh(c, t)) => vec![],
        // unreadable: show what is written
        None => settings::keycaps(&roh(c, t)),
    }
}

/// The gesture of each row as an index into `GESTEN`; -1 without a shortcut.
pub fn gesten(c: &Settings) -> [i32; 3] {
    alle(c).map(|h| h.and_then(|h| GESTEN.iter().position(|g| *g == h.gesture)).map_or(-1, |i| i as i32))
}

/// For the summary: "ctrl + meta + space 2×".
pub fn text(c: &Settings, t: Target) -> String {
    let k = kappen(c, t);
    if k.is_empty() {
        return tr("off").into();
    }
    let zusatz = match hotkey(c, t).map(|h| h.gesture) {
        Some(Gesture::Double) => " 2×".to_string(),
        Some(g) if Some(g) != Some(t.default_gesture()) => match g {
            Gesture::Hold => format!(" {}", tr("hold")),
            _ => format!(" {}", tr("tap")),
        },
        _ => String::new(),
    };
    format!("{}{zusatz}", k.join(" + ").to_lowercase())
}

fn konflikt_text(k: Conflict, t: Target, h: &[Option<Hotkey>; 3]) -> String {
    let andere = |a: Target, b: Target| if a == t { b } else { a };
    match k {
        Conflict::Same(a, b) => trf("that is already the shortcut for {name}.", &[("name", &name(andere(a, b)))]),
        Conflict::TapAndDouble(a, b) => {
            let o = andere(a, b);
            let g = h[o as usize].map_or(Gesture::Tap, |h| h.gesture);
            trf("{name} already uses this key with {gesture}. tap and 2× tap cannot share it.",
                &[("name", &name(o)), ("gesture", &geste_name(g))],
            )
        }
        Conflict::MeetingHoldShared => tr("a held conversation needs a key of its own.").into(),
    }
}

/// The config line of row `t` for hotkey `h`, with `snippet` as the
/// schnipsel's hotkey.
fn zeile_wert(t: Target, h: Option<Hotkey>, snippet: Hotkey) -> String {
    match h {
        None => String::new(),
        Some(h) if t == Target::Memo && h == (Hotkey { chord: snippet.chord, gesture: Gesture::Double }) => MEMO_DOUBLE.into(),
        Some(h) => h.to_config(t.default_gesture()),
    }
}

/// Puts `neu` on row `t` (None: no shortcut) if it works with the other two;
/// else the reason in plain words and the config stays as it was. Rows that
/// read the same as before keep their spelling.
pub fn setzen(c: &mut Settings, t: Target, neu: Option<Hotkey>) -> Result<(), String> {
    let mut h = alle(c);
    h[t as usize] = neu;
    let snippet = h[0].ok_or_else(|| {
        if t == Target::Snippet { tr("the snippet needs a shortcut.") } else { tr("set the snippet shortcut first.") }.to_string()
    })?;
    let b = Bindings { snippet, memo: h[1], meeting: h[2] };
    if let Some(k) = b.conflict() {
        return Err(konflikt_text(k, t, &h));
    }
    for x in Target::ALL {
        // what the line says once the schnipsel hotkey is the new one
        if lesen(x, &roh(c, x), Some(snippet)) != h[x as usize] {
            c.set_str(x.config_key(), &zeile_wert(x, h[x as usize], snippet));
        }
    }
    Ok(())
}

/// A captured hotkey ("hold ctrl+y"; an older service sends only the chord,
/// which then gets the row's usual gesture) on row `t`.
pub fn fangen(c: &mut Settings, t: Target, wert: &str) -> Result<(), String> {
    let h = Hotkey::parse(wert, t.default_gesture()).map_err(|_| {
        trf("not possible: needs ctrl, alt, shift or {super} plus a key. on their own only f13 to f24, pause, scroll lock and menu work. caps lock never.",
            &[("super", &nurvoice_base::chord::super_name().to_lowercase())],
        )
    })?;
    setzen(c, t, Some(h))
}

/// The gesture choice under a row: index into `GESTEN`.
pub fn geste(c: &mut Settings, t: Target, i: i32) -> Result<(), String> {
    let g = *GESTEN.get(usize::try_from(i).map_err(|_| tr("unknown gesture"))?).ok_or(tr("unknown gesture"))?;
    let h = hotkey(c, t).ok_or_else(|| trf("{name} has no shortcut yet.", &[("name", &name(t))]))?;
    if h.gesture == g {
        return Ok(());
    }
    setzen(c, t, Some(Hotkey { gesture: g, ..h }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_base::chord::Binding;

    /// Whether two chords are the same, however they are spelled.
    fn gleich(a: &str, b: &str) -> bool {
        Binding::parse(a).ok() == Binding::parse(b).ok()
    }

    fn cfg(toml: &str) -> Settings {
        Settings::from_str(toml)
    }

    #[test]
    fn presets_are_recognised_in_any_spelling() {
        assert_eq!(vorlage(&cfg("")), 0, "no hotkey lines: the standard family");
        let c = cfg("hotkey_snippet = \"super+ctrl+space\"\nhotkey_memo = \"double\"\nhotkey_meeting = \"meta+alt+ctrl+space\"\n");
        assert_eq!(vorlage(&c), 0);
        assert_eq!(gesten(&c), [0, 2, 1]);
        let meta = nurvoice_base::chord::super_name().to_uppercase();
        assert_eq!(kappen(&c, Target::Memo), ["CTRL", meta.as_str(), "SPACE"]);
        assert_eq!(kappen(&c, Target::Meeting), ["CTRL", "ALT", meta.as_str(), "SPACE"]);
        assert_eq!(text(&c, Target::Memo), format!("ctrl + {} + space 2×", meta.to_lowercase()));
        // the memo spelled out is the same family
        let c = cfg("hotkey_memo = \"double ctrl+super+space\"\n");
        assert_eq!(vorlage(&c), 0);
        let alt = cfg("hotkey_snippet = \"ctrl+alt+space\"\nhotkey_memo = \"ctrl+alt+shift+space\"\nhotkey_meeting = \"\"\n");
        assert_eq!(vorlage(&alt), EIGENE, "old hotkeys are no preset");
        assert!(kappen(&alt, Target::Meeting).is_empty());
        assert_eq!(gesten(&alt), [0, 1, -1]);
        let mut c = alt;
        anwenden(&mut c, &VORLAGEN[0]);
        assert_eq!(vorlage(&c), 0);
        assert!(gleich(&c.hotkey_snippet(), "super+ctrl+space"));
    }

    #[test]
    fn captured_hotkeys_are_checked() {
        let mut c = cfg("");
        assert!(fangen(&mut c.clone(), Target::Snippet, "hold f13").is_ok());
        assert!(fangen(&mut c.clone(), Target::Snippet, "ctrl+alt+space").is_ok(), "an older service sends no gesture");
        // a tap of the standard chord is the double-tapped memo's
        assert_eq!(
            fangen(&mut c, Target::Meeting, "tap ctrl+super+space").unwrap_err(),
            "memo already uses this key with 2× tap. tap and 2× tap cannot share it."
        );
        assert_eq!(fangen(&mut c, Target::Snippet, "tap ctrl+alt+super+space").unwrap_err(), "that is already the shortcut for conversation.");
        assert_eq!(fangen(&mut c, Target::Memo, "hold ctrl+super+space").unwrap_err(), "that is already the shortcut for snippet.");
        assert_eq!(fangen(&mut c, Target::Meeting, "hold ctrl+super+space").unwrap_err(), "that is already the shortcut for snippet.");
        assert!(["hotkey_snippet", "hotkey_memo", "hotkey_meeting"].iter().all(|k| !c.doc_has(k)), "nothing written");
        let mut f13 = c.clone();
        fangen(&mut f13, Target::Snippet, "hold f13").unwrap();
        assert_eq!(
            fangen(&mut f13, Target::Meeting, "hold ctrl+super+space").unwrap_err(),
            "a held conversation needs a key of its own.",
            "the memo taps it twice"
        );
        for bad in ["space", "capslock", "ctrl+capslock", "shift+capslock", "capslock+space", "hold space"] {
            assert!(fangen(&mut c, Target::Snippet, bad).unwrap_err().starts_with("not possible"), "{bad}");
            assert!(fangen(&mut c, Target::Meeting, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn hold_and_double_tap_may_share_a_chord_and_any_gesture_fits_any_row() {
        let mut c = cfg("");
        fangen(&mut c, Target::Snippet, "hold ctrl+alt+y").unwrap();
        // the memo stays where it was: the old schnipsel chord, tapped twice
        assert!(gleich(&c.hotkey_snippet(), "ctrl+alt+y"));
        assert_eq!(Hotkey::parse(&c.hotkey_memo(), Gesture::Tap).unwrap(), hotkey(&cfg(""), Target::Memo).unwrap());
        assert_eq!(gesten(&c), [0, 2, 1]);
        fangen(&mut c, Target::Memo, "double ctrl+alt+y").unwrap();
        assert_eq!(c.hotkey_memo(), "double", "the schnipsel chord tapped twice reads as before");
        fangen(&mut c, Target::Meeting, "hold f13").unwrap();
        assert_eq!(c.hotkey_meeting(), "hold f13");
        assert_eq!(gesten(&c), [0, 2, 0]);
        let b = Bindings::parse(&c.hotkey_snippet(), &c.hotkey_memo(), &c.hotkey_meeting()).unwrap();
        assert_eq!(b.meeting.unwrap().gesture, Gesture::Hold, "the service reads what the settings wrote");
    }

    #[test]
    fn the_gesture_choice_changes_only_the_gesture() {
        let mut c = cfg("");
        // memo from 2× tipp to tipp on the schnipsel chord: hold and tap share it
        geste(&mut c, Target::Memo, 1).unwrap();
        assert!(gleich(&c.hotkey_memo(), "ctrl+super+space"));
        assert_eq!(gesten(&c), [0, 1, 1]);
        // the schnipsel to tipp now clashes with that memo
        assert_eq!(geste(&mut c, Target::Snippet, 1).unwrap_err(), "that is already the shortcut for memo.");
        assert_eq!(
            geste(&mut c, Target::Snippet, 2).unwrap_err(),
            "memo already uses this key with tap. tap and 2× tap cannot share it."
        );
        geste(&mut c, Target::Memo, 2).unwrap();
        assert_eq!(c.hotkey_memo(), "double", "back to the standard spelling");
        assert_eq!(vorlage(&c), 0);
        geste(&mut c, Target::Meeting, 2).unwrap();
        assert_eq!(c.hotkey_meeting(), "double ctrl+alt+super+space");
        let meta = nurvoice_base::chord::super_name().to_lowercase();
        assert_eq!(text(&c, Target::Meeting), format!("ctrl + alt + {meta} + space 2×"));
        assert!(geste(&mut c, Target::Snippet, 7).is_err());
        let mut aus = cfg("hotkey_meeting = \"\"\n");
        assert_eq!(geste(&mut aus, Target::Meeting, 0).unwrap_err(), "conversation has no shortcut yet.");
    }

    #[test]
    fn an_old_double_memo_is_kept_when_the_schnipsel_moves() {
        let mut c = cfg("hotkey_snippet = \"ctrl+alt+space\"\nhotkey_memo = \"double\"\nhotkey_meeting = \"\"\n");
        assert_eq!(gesten(&c), [0, 2, -1]);
        fangen(&mut c, Target::Snippet, "hold f13").unwrap();
        assert_eq!(c.hotkey_memo(), "double ctrl+alt+space", "the memo row does not move with the schnipsel");
        // switching the gespräch off writes the empty line
        let mut c = cfg("");
        setzen(&mut c, Target::Meeting, None).unwrap();
        assert_eq!(c.hotkey_meeting(), "");
        assert!(kappen(&c, Target::Meeting).is_empty());
    }
}
