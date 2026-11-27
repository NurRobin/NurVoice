//! The chord state machine behind the global hotkeys. A backend feeds it every
//! key event as (key, value, time) with value 0 release, 1 press, 2 repeat and
//! the time in milliseconds on any monotonic clock; it answers whether to pass
//! the event on and which hotkey events it triggered. Only chord keys are
//! swallowed; modifiers always pass, and CapsLock is never touched.
//!
//! The model: each of the three recordings (schnipsel, memo, gespräch) has a
//! chord and a gesture: held (records while the key is down), tapped (starts,
//! the next press stops) or tapped twice (starts, one press stops). Two
//! recordings may share a chord when their gestures differ, as long as a tap
//! can be told apart without waiting: held plus tapped, or held plus tapped
//! twice (the standard: hold for a schnipsel, tap twice for a memo). A tap of
//! a shared chord first starts what the hold starts; `Dispatch` turns that
//! capture into the tapped recording, so nothing of the first press is lost.
//!
//! What a backend has to do on its side:
//! - Repeats: the chord swallows the repeats of the keys it swallowed and
//!   passes all others. A backend whose system makes its own autorepeat (Linux
//!   compositors) drops value-2 events itself; a backend whose hook reports a
//!   repeat as another press (Windows low-level hook) turns a press of a key
//!   that is already down into value 2 before calling `on_key`.
//! - Meta: the chord passes the Meta/Win key and swallows only the chord key.
//!   On Windows, releasing Win when the system saw no other key while it was
//!   down opens the Start menu (Alt alone opens the menu bar), so that backend
//!   injects a masking key right after it swallowed a chord key under Win or
//!   Alt, while the modifier is still down.

use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::Sender;

use anyhow::{Context, Result};

use crate::i18n::{tr, trf};
use crate::keys::Key;

/// What a hotkey records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Target {
    Snippet,
    Memo,
    Meeting,
}

impl Target {
    pub const ALL: [Target; 3] = [Target::Snippet, Target::Memo, Target::Meeting];

    /// The gesture a config line without one means.
    pub fn default_gesture(self) -> Gesture {
        match self {
            Target::Snippet => Gesture::Hold,
            Target::Memo | Target::Meeting => Gesture::Tap,
        }
    }

    pub fn config_key(self) -> &'static str {
        match self {
            Target::Snippet => "hotkey_snippet",
            Target::Memo => "hotkey_memo",
            Target::Meeting => "hotkey_meeting",
        }
    }
}

/// How a chord is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Gesture {
    /// records while the chord is held
    Hold,
    /// one tap starts, the next press stops
    Tap,
    /// two quick taps start, one press stops
    Double,
}

impl Gesture {
    pub const ALL: [Gesture; 3] = [Gesture::Hold, Gesture::Tap, Gesture::Double];

    /// The word in the config and in a captured hotkey.
    pub fn word(self) -> &'static str {
        match self {
            Gesture::Hold => "hold",
            Gesture::Tap => "tap",
            Gesture::Double => "double",
        }
    }

    fn from_word(w: &str) -> Option<Self> {
        Gesture::ALL.into_iter().find(|g| w.eq_ignore_ascii_case(g.word()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyEvent {
    /// The chord of a held recording went down; it records while held.
    Down(Target),
    /// That chord was released after a hold (or after any press when no
    /// tap shares the chord).
    Up(Target),
    /// That chord was only tapped and a tap gesture shares it: what `Down`
    /// started is the start of the tapped recording if `Toggle` follows (at
    /// once for a tap, with the second press for a double tap), else it is
    /// discarded after DOUBLE_TAP_GAP_MS.
    Tapped(Target),
    /// A tap or a double tap: start or stop the recording.
    Toggle(Target),
    /// The first press of a chord that only starts something by a double
    /// tap: it stops that recording if it runs.
    Press(Target),
    /// A press of a chord right after its double tap (a third tap, a
    /// bouncing key), swallowed; reported for the log only.
    Ignored,
}

/// A press of a chord shorter than this is a tap, not a hold.
/// A deliberate tap with modifiers held lasts 60 to 200 ms; a schnipsel this
/// short would be dropped by the daemon anyway (`min_snippet_ms`).
pub const TAP_MAX_MS: u64 = 300;
/// A second press within this time after a tap is a double tap.
/// A press within the same time after the second tap's release still belongs
/// to the double tap (a triple tap, a bouncing key) and is swallowed: it must
/// not stop the memo that just started, nor start a schnipsel after a stop.
pub const DOUBLE_TAP_GAP_MS: u64 = 400;

/// Modifier groups, one bit each; left and right count the same.
pub const CTRL: u8 = 1;
pub const ALT: u8 = 2;
pub const SHIFT: u8 = 4;
pub const META: u8 = 8;

/// Keys that have no typing job, so they may be a hotkey without a modifier.
/// Letters, space and the like always need a modifier; CapsLock is never a
/// hotkey.
pub fn is_dedicated(k: Key) -> bool {
    matches!(k, Key::KEY_PAUSE | Key::KEY_SCROLLLOCK | Key::KEY_COMPOSE | Key::KEY_MENU)
        || (Key::KEY_F13.0..=Key::KEY_F24.0).contains(&k.0)
}

/// A chord: exactly these modifiers held, then `key` pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Binding {
    pub mods: u8,
    pub key: Key,
}

impl Binding {
    /// "ctrl+alt+space", "super+shift+f9", "f13"; key names are evdev names
    /// without KEY_.
    pub fn parse(s: &str) -> Result<Self> {
        let mut mods = 0;
        let mut key = None;
        for part in s.split('+').map(|p| p.trim().to_ascii_lowercase()) {
            match part.as_str() {
                "ctrl" | "control" | "strg" => mods |= CTRL,
                "alt" => mods |= ALT,
                "shift" => mods |= SHIFT,
                "super" | "meta" | "win" => mods |= META,
                "" => anyhow::bail!("empty part in hotkey {s:?}"),
                k => {
                    let code = Key::parse_config(k).ok_or_else(|| anyhow::anyhow!("unknown key {k:?} in hotkey {s:?}"))?;
                    anyhow::ensure!(modifier_bit(code).is_none(), "hotkey {s:?} has no key besides modifiers");
                    anyhow::ensure!(
                        key.replace(code).is_none(),
                        "hotkey {s:?} names two keys: holding one key while tapping another (such as \"capslock+space\") \
                         is no longer supported; a hotkey is ctrl, alt, shift or super plus one key"
                    );
                }
            }
        }
        let key = key.ok_or_else(|| anyhow::anyhow!("hotkey {s:?} has no key"))?;
        anyhow::ensure!(
            key != Key::KEY_CAPSLOCK,
            "hotkey {s:?}: capslock cannot be a hotkey, it always reaches the system as the real caps lock"
        );
        anyhow::ensure!(
            mods != 0 || is_dedicated(key),
            "hotkey {s:?} needs a modifier (only f13-f24, pause, scrolllock and the menu key work alone)"
        );
        Ok(Self { mods, key })
    }

    /// For messages to the user: "Ctrl+Alt+Shift+Space" ("Strg+Alt+Shift+Leertaste").
    pub fn label(&self) -> String {
        let mut parts: Vec<String> = [(CTRL, tr("Ctrl")), (ALT, "Alt"), (SHIFT, "Shift"), (META, super_name())]
            .into_iter()
            .filter(|(bit, _)| self.mods & bit != 0)
            .map(|(_, name)| name.to_string())
            .collect();
        parts.push(key_label(self.key));
        parts.join("+")
    }
}

/// The Meta/Win key under the name the system itself uses for it in its
/// shortcut settings: "Win" on Windows, "Cmd" on macOS; on Linux "Meta" in
/// KDE Plasma and "Super" elsewhere (GNOME, Xfce, Cinnamon, Sway).
pub fn super_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "Win"
    } else if cfg!(target_os = "macos") {
        "Cmd"
    } else {
        linux_super_name(std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref())
    }
}

/// `XDG_CURRENT_DESKTOP` is a colon-separated list, e.g. "KDE" or "ubuntu:GNOME".
pub fn linux_super_name(desktop: Option<&str>) -> &'static str {
    match desktop {
        Some(d) if d.split(':').any(|p| p.trim().eq_ignore_ascii_case("kde")) => "Meta",
        _ => "Super",
    }
}

/// Key name as printed on most keyboards of the interface language;
/// layout-dependent letters keep their evdev (US) name.
fn key_label(k: Key) -> String {
    let name = k.config_name();
    let named = match name.as_str() {
        "space" => tr("Space"),
        "enter" => "Enter",
        "tab" => "Tab",
        "esc" => "Esc",
        "backspace" => tr("Backspace"),
        "insert" => tr("Insert"),
        "delete" => tr("Delete"),
        "home" => tr("Home"),
        "end" => tr("End"),
        "pageup" => tr("PgUp"),
        "pagedown" => tr("PgDn"),
        "scrolllock" => tr("Scroll Lock"),
        "compose" | "menu" => tr("Menu"),
        "sysrq" => tr("Print"),
        "pause" => "Pause",
        _ => return name.to_uppercase(),
    };
    named.to_string()
}

impl std::fmt::Display for Binding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        format_chord(self.mods, self.key, f)
    }
}

fn format_chord(mods: u8, key: Key, f: &mut impl std::fmt::Write) -> std::fmt::Result {
    for (bit, name) in [(CTRL, "ctrl"), (ALT, "alt"), (SHIFT, "shift"), (META, "super")] {
        if mods & bit != 0 {
            write!(f, "{name}+")?;
        }
    }
    write!(f, "{}", key.config_name())
}

/// A chord with its gesture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Hotkey {
    pub chord: Binding,
    pub gesture: Gesture,
}

impl Hotkey {
    /// "ctrl+super+space", "double ctrl+super+space", "hold f13"; without a
    /// gesture word the gesture is `default`.
    pub fn parse(s: &str, default: Gesture) -> Result<Self> {
        let s = s.trim();
        let (gesture, chord) = match s.split_once(char::is_whitespace) {
            Some((w, rest)) if Gesture::from_word(w).is_some() => (Gesture::from_word(w).expect("checked"), rest),
            _ => (default, s),
        };
        Ok(Self { chord: Binding::parse(chord)?, gesture })
    }

    /// The config value: the gesture word only when it is not `default`.
    pub fn to_config(&self, default: Gesture) -> String {
        if self.gesture == default { self.chord.to_string() } else { self.to_string() }
    }
}

/// "double ctrl+super+space": the form a capture reports.
impl std::fmt::Display for Hotkey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.gesture.word(), self.chord)
    }
}

/// Two hotkeys that cannot work side by side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    /// the same chord with the same gesture
    Same(Target, Target),
    /// one chord tapped once for one and twice for the other: a tap would have
    /// to wait for a second one
    TapAndDouble(Target, Target),
    /// a held gespräch on a chord that a tap shares: a tap cannot become a
    /// gespräch after it started as something else
    MeetingHoldShared,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bindings {
    pub snippet: Hotkey,
    /// None: no memo hotkey
    pub memo: Option<Hotkey>,
    /// None: no gespräch hotkey
    pub meeting: Option<Hotkey>,
}

/// The standard family (`PRESET_STANDARD`).
impl Default for Bindings {
    fn default() -> Self {
        let space = |mods| Binding { mods, key: Key::KEY_SPACE };
        Self {
            snippet: Hotkey { chord: space(CTRL | META), gesture: Gesture::Hold },
            memo: Some(Hotkey { chord: space(CTRL | META), gesture: Gesture::Double }),
            meeting: Some(Hotkey { chord: space(CTRL | ALT | META), gesture: Gesture::Tap }),
        }
    }
}

/// Config value of `hotkey_memo` that means "double tap the snippet chord"
/// (older configs and the standard preset).
pub const MEMO_DOUBLE: &str = "double";

/// Which recording each gesture of one chord starts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Group {
    hold: Option<Target>,
    tap: Option<Target>,
    double: Option<Target>,
}

impl Bindings {
    /// From the config strings `hotkey_snippet`, `hotkey_memo` and
    /// `hotkey_meeting`: a chord with an optional gesture word before it
    /// ("double ctrl+super+space"), or "" for none (not for the schnipsel).
    /// `hotkey_memo` may also be "double": the schnipsel chord tapped twice.
    pub fn parse(snippet: &str, memo: &str, meeting: &str) -> Result<Self> {
        let snippet = Hotkey::parse(snippet, Gesture::Hold).context("hotkey_snippet")?;
        let memo = match memo.trim() {
            "" | "off" => None,
            m if m.eq_ignore_ascii_case(MEMO_DOUBLE) => Some(Hotkey { chord: snippet.chord, gesture: Gesture::Double }),
            m => Some(Hotkey::parse(m, Gesture::Tap).context("hotkey_memo")?),
        };
        let meeting = match meeting.trim() {
            "" | "off" => None,
            m => Some(Hotkey::parse(m, Gesture::Tap).context("hotkey_meeting")?),
        };
        let b = Self { snippet, memo, meeting };
        if let Some(c) = b.conflict() {
            anyhow::bail!("{}", conflict_text(c));
        }
        Ok(b)
    }

    pub fn get(&self, t: Target) -> Option<Hotkey> {
        match t {
            Target::Snippet => Some(self.snippet),
            Target::Memo => self.memo,
            Target::Meeting => self.meeting,
        }
    }

    fn all(&self) -> impl Iterator<Item = (Target, Hotkey)> + '_ {
        Target::ALL.into_iter().filter_map(|t| self.get(t).map(|h| (t, h)))
    }

    fn group(&self, chord: Binding) -> Group {
        let mut g = Group::default();
        for (t, h) in self.all().filter(|(_, h)| h.chord == chord) {
            match h.gesture {
                Gesture::Hold => g.hold = Some(t),
                Gesture::Tap => g.tap = Some(t),
                Gesture::Double => g.double = Some(t),
            }
        }
        g
    }

    /// The first pair of hotkeys that cannot work side by side.
    pub fn conflict(&self) -> Option<Conflict> {
        let all: Vec<(Target, Hotkey)> = self.all().collect();
        for (i, (a, x)) in all.iter().enumerate() {
            for (b, y) in &all[i + 1..] {
                if x.chord != y.chord {
                    continue;
                }
                if x.gesture == y.gesture {
                    return Some(Conflict::Same(*a, *b));
                }
                if matches!((x.gesture, y.gesture), (Gesture::Tap, Gesture::Double) | (Gesture::Double, Gesture::Tap)) {
                    return Some(Conflict::TapAndDouble(*a, *b));
                }
                if (*a == Target::Meeting && x.gesture == Gesture::Hold) || (*b == Target::Meeting && y.gesture == Gesture::Hold) {
                    return Some(Conflict::MeetingHoldShared);
                }
            }
        }
        None
    }

    /// For the "läuft" message of a recording: how to stop it; None without
    /// a hotkey for it.
    pub fn stop_hint(&self, t: Target) -> Option<String> {
        let h = self.get(t)?;
        Some(match h.gesture {
            Gesture::Hold => tr("release to stop.").to_string(),
            Gesture::Tap => trf("{chord} stops it.", &[("chord", &h.chord.label())]),
            Gesture::Double => trf("tap {chord} to stop.", &[("chord", &h.chord.label())]),
        })
    }

    pub fn memo_stop_hint(&self) -> Option<String> {
        self.stop_hint(Target::Memo)
    }

    pub fn meeting_stop_hint(&self) -> Option<String> {
        self.stop_hint(Target::Meeting)
    }
}

fn conflict_text(c: Conflict) -> String {
    match c {
        Conflict::Same(a, b) => format!("{} and {} are the same chord with the same gesture", a.config_key(), b.config_key()),
        Conflict::TapAndDouble(a, b) => {
            format!("{} and {} tap the same chord once and twice; use hold for one of them", a.config_key(), b.config_key())
        }
        Conflict::MeetingHoldShared => "a held hotkey_meeting needs a chord of its own".to_string(),
    }
}

/// Ready-made families for the settings; the strings are what the config holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    pub snippet: &'static str,
    pub memo: &'static str,
    pub meeting: &'static str,
}

/// The default for every config without its own hotkeys: Ctrl+Meta+Space held
/// for a schnipsel, tapped twice for a memo, and with Alt for a gespräch.
pub const PRESET_STANDARD: Preset =
    Preset { snippet: "ctrl+super+space", memo: MEMO_DOUBLE, meeting: "ctrl+alt+super+space" };

/// Number of modifier keys held on all keyboards; paste waits for 0
/// so the pasted Ctrl+V does not become Ctrl+Alt+V.
pub static MODIFIERS_HELD: AtomicI32 = AtomicI32::new(0);

/// A pending `CaptureHotkey` call: the next chord on any keyboard is
/// reported here instead of being acted on, as a `Hotkey` ("hold ctrl+y").
/// A tap is reported at its release as "tap …"; if the same chord goes down
/// again within DOUBLE_TAP_GAP_MS, "double …" follows, so the receiver waits
/// that long after a tap. "" means Escape cancelled.
pub static CAPTURE: Capture = Mutex::new(None);

pub type Capture = Mutex<Option<Sender<String>>>;

/// What a swallowed key did when it went down; decides what its release does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Consumed {
    /// started the held recording of `chord` at this time
    Short { since: u64, chord: Binding, target: Target },
    /// first press of a chord that only has a double tap
    Tap { since: u64, chord: Binding },
    /// toggled something; the release does nothing
    Toggle,
    /// the second press of a double tap; its release opens the guard
    DoubleTap { chord: Binding },
    /// a chord the capture waits for the release of
    Captured { since: u64, chord: Binding },
    /// the capture is done with this key
    Captured2,
}

/// Pure chord state machine, one per device.
#[derive(Debug)]
pub struct Chord {
    bindings: Bindings,
    /// per modifier group: which sides are down (bit 1 left, bit 2 right)
    sides: [u8; 4],
    /// chord keys that are down and swallowed, with what they did
    held: Vec<(Key, Consumed)>,
    /// the chord last tapped and its release time (double-tap detection)
    last_tap: Option<(Binding, u64)>,
    /// presses of this chord after its double tap are swallowed until then
    guard: Option<(Binding, u64)>,
    /// a tap the capture reported, which a second press makes a double tap
    capture_tap: Option<(Binding, u64)>,
    capture: &'static Capture,
}

impl Default for Chord {
    fn default() -> Self {
        Self::new(Bindings::default())
    }
}

fn modifier_bit(code: Key) -> Option<(usize, u8)> {
    // (modifier group, side bit)
    Some(match code {
        Key::KEY_LEFTCTRL => (0, 1),
        Key::KEY_RIGHTCTRL => (0, 2),
        Key::KEY_LEFTALT => (1, 1),
        Key::KEY_RIGHTALT => (1, 2),
        Key::KEY_LEFTSHIFT => (2, 1),
        Key::KEY_RIGHTSHIFT => (2, 2),
        Key::KEY_LEFTMETA => (3, 1),
        Key::KEY_RIGHTMETA => (3, 2),
        _ => return None,
    })
}

type Out = (bool, Vec<HotkeyEvent>);

impl Chord {
    pub fn new(bindings: Bindings) -> Self {
        Self {
            bindings,
            sides: [0; 4],
            held: Vec::new(),
            last_tap: None,
            guard: None,
            capture_tap: None,
            capture: &CAPTURE,
        }
    }

    fn mods(&self) -> u8 {
        self.sides.iter().enumerate().fold(0, |m, (i, s)| if *s != 0 { m | 1 << i } else { m })
    }

    /// Returns whether to forward the key event and the hotkey events it
    /// triggered. `now_ms` only has to be monotonic.
    pub fn on_key(&mut self, code: Key, value: i32, now_ms: u64) -> Out {
        if let Some((group, b)) = modifier_bit(code) {
            let before = self.sides[group] & b != 0;
            match value {
                0 => self.sides[group] &= !b,
                1 => self.sides[group] |= b,
                _ => {}
            }
            let after = self.sides[group] & b != 0;
            if before != after {
                MODIFIERS_HELD.fetch_add(if after { 1 } else { -1 }, Ordering::Relaxed);
            }
            return (true, vec![]);
        }
        if let Some(i) = self.held.iter().position(|(k, _)| *k == code) {
            if value != 0 {
                return (false, vec![]);
            }
            let (_, c) = self.held.remove(i);
            return (false, self.released(c, now_ms));
        }
        if value != 1 {
            // a repeat or release of a key that was passed on
            return (true, vec![]);
        }
        // CapsLock, also with Ctrl or Shift, always goes to the system
        if self.held.is_empty() && code != Key::KEY_CAPSLOCK {
            let mods = self.mods();
            if let Some(out) = self.capture(code, mods, now_ms) {
                return out;
            }
            if let Some(out) = self.chord(Binding { mods, key: code }, now_ms) {
                return out;
            }
        }
        self.last_tap = None;
        (true, vec![])
    }

    fn released(&mut self, c: Consumed, now_ms: u64) -> Vec<HotkeyEvent> {
        let quick = |since: u64| now_ms.saturating_sub(since) < TAP_MAX_MS;
        match c {
            Consumed::Short { since, chord, target } if quick(since) => {
                let g = self.bindings.group(chord);
                if g.double.is_some() {
                    self.last_tap = Some((chord, now_ms));
                    vec![HotkeyEvent::Tapped(target)]
                } else if let Some(t) = g.tap {
                    vec![HotkeyEvent::Tapped(target), HotkeyEvent::Toggle(t)]
                } else {
                    vec![HotkeyEvent::Up(target)]
                }
            }
            Consumed::Short { target, .. } => vec![HotkeyEvent::Up(target)],
            Consumed::Tap { since, chord } => {
                if quick(since) {
                    self.last_tap = Some((chord, now_ms));
                }
                vec![]
            }
            Consumed::DoubleTap { chord } => {
                self.guard = Some((chord, now_ms + DOUBLE_TAP_GAP_MS));
                vec![]
            }
            Consumed::Captured { since, chord } => {
                let mut slot = self.capture.lock().unwrap();
                if let Some(tx) = slot.as_ref() {
                    if quick(since) {
                        // the receiver waits for a possible second press
                        let _ = tx.send(Hotkey { chord, gesture: Gesture::Tap }.to_string());
                        self.capture_tap = Some((chord, now_ms));
                    } else {
                        let _ = tx.send(Hotkey { chord, gesture: Gesture::Hold }.to_string());
                        slot.take();
                    }
                }
                vec![]
            }
            Consumed::Toggle | Consumed::Captured2 => vec![],
        }
    }

    fn capture(&mut self, code: Key, mods: u8, now_ms: u64) -> Option<Out> {
        let mut slot = self.capture.lock().unwrap();
        slot.as_ref()?;
        if mods == 0 && code == Key::KEY_ESC {
            // Escape alone cancels a capture
            let _ = slot.take()?.send(String::new());
            self.held.push((code, Consumed::Captured2));
            return Some((false, vec![]));
        }
        if mods == 0 && !is_dedicated(code) {
            return None;
        }
        let chord = Binding { mods, key: code };
        if self.capture_tap.take().is_some_and(|(c, t)| c == chord && now_ms.saturating_sub(t) <= DOUBLE_TAP_GAP_MS) {
            let _ = slot.take()?.send(Hotkey { chord, gesture: Gesture::Double }.to_string());
            self.held.push((code, Consumed::Captured2));
        } else {
            self.held.push((code, Consumed::Captured { since: now_ms, chord }));
        }
        Some((false, vec![]))
    }

    fn chord(&mut self, chord: Binding, now_ms: u64) -> Option<Out> {
        let g = self.bindings.group(chord);
        if g == Group::default() {
            return None;
        }
        let key = chord.key;
        let tap = self.last_tap.take();
        if let Some(d) = g.double
            && tap.is_some_and(|(c, t)| c == chord && now_ms.saturating_sub(t) <= DOUBLE_TAP_GAP_MS)
        {
            self.held.push((key, Consumed::DoubleTap { chord }));
            return Some((false, vec![HotkeyEvent::Toggle(d)]));
        }
        if self.guard.is_some_and(|(c, _)| c == chord)
            && self.guard.take().is_some_and(|(_, until)| now_ms <= until)
        {
            // part of the double tap; the guard opens again on this release
            self.held.push((key, Consumed::DoubleTap { chord }));
            return Some((false, vec![HotkeyEvent::Ignored]));
        }
        if let Some(h) = g.hold {
            self.held.push((key, Consumed::Short { since: now_ms, chord, target: h }));
            return Some((false, vec![HotkeyEvent::Down(h)]));
        }
        if let Some(t) = g.tap {
            self.held.push((key, Consumed::Toggle));
            return Some((false, vec![HotkeyEvent::Toggle(t)]));
        }
        let d = g.double.expect("a group has a gesture");
        self.held.push((key, Consumed::Tap { since: now_ms, chord }));
        Some((false, vec![HotkeyEvent::Press(d)]))
    }

    /// Called when the device goes away mid-chord.
    pub fn abort(&mut self) -> Option<HotkeyEvent> {
        let held = self.sides.iter().map(|s| s.count_ones() as i32).sum::<i32>();
        MODIFIERS_HELD.fetch_sub(held, Ordering::Relaxed);
        self.sides = [0; 4];
        self.last_tap = None;
        self.guard = None;
        self.capture_tap = None;
        let short = self.held.iter().find_map(|(_, c)| match c {
            Consumed::Short { target, .. } => Some(*target),
            _ => None,
        });
        self.held.clear();
        short.map(HotkeyEvent::Up)
    }
}

/// What the daemon does on a hotkey event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Start(Target),
    Stop(Target),
    /// The held recording was a tap: it keeps running for DOUBLE_TAP_GAP_MS
    /// and is discarded unless `Convert` follows.
    Keep(Target),
    /// The tap that `Keep` holds is the start of another recording: it goes
    /// on as that one, from the first press on, without a restart.
    Convert(Target, Target),
    Nothing,
}

/// Turns hotkey events into actions, given what is recording. Kept apart from
/// `Chord` because the daemon owns the recording state (one `Chord` per
/// keyboard, one `Dispatch` per daemon).
#[derive(Debug)]
pub struct Dispatch {
    bindings: Bindings,
    /// the last press of this chord stopped something, so the tap or double
    /// tap that follows belongs to the stop and must not start anything
    stopped_by_press: Option<Binding>,
    /// that press started no held recording, so its release stops nothing
    suppressed: bool,
    /// the last event was a tap whose held recording still runs
    tap_pending: Option<Target>,
}

impl Default for Dispatch {
    fn default() -> Self {
        Self::new(Bindings::default())
    }
}

impl Dispatch {
    pub fn new(bindings: Bindings) -> Self {
        Self { bindings, stopped_by_press: None, suppressed: false, tap_pending: None }
    }

    fn chord(&self, t: Target) -> Option<Binding> {
        self.bindings.get(t).map(|h| h.chord)
    }

    /// A running recording that a tap or double tap of `chord` started.
    fn latched(&self, chord: Binding, running: &impl Fn(Target) -> bool) -> Option<Target> {
        self.bindings
            .all()
            .find(|(t, h)| h.chord == chord && h.gesture != Gesture::Hold && running(*t))
            .map(|(t, _)| t)
    }

    /// `running` tells whether a recording runs.
    pub fn action(&mut self, ev: HotkeyEvent, running: impl Fn(Target) -> bool) -> Action {
        if ev == HotkeyEvent::Ignored {
            return Action::Nothing;
        }
        let tap_pending = std::mem::take(&mut self.tap_pending);
        match ev {
            HotkeyEvent::Down(h) => {
                // the chord's next press ends what its tap started
                let chord = self.chord(h);
                match chord.and_then(|c| self.latched(c, &running)) {
                    Some(x) => {
                        self.stopped_by_press = chord;
                        self.suppressed = true;
                        Action::Stop(x)
                    }
                    None => {
                        self.stopped_by_press = None;
                        self.suppressed = false;
                        Action::Start(h)
                    }
                }
            }
            HotkeyEvent::Up(_) | HotkeyEvent::Tapped(_) if std::mem::take(&mut self.suppressed) => Action::Nothing,
            HotkeyEvent::Up(h) => Action::Stop(h),
            HotkeyEvent::Tapped(h) => {
                self.tap_pending = Some(h);
                Action::Keep(h)
            }
            HotkeyEvent::Press(d) => {
                if running(d) {
                    self.stopped_by_press = self.chord(d);
                    Action::Stop(d)
                } else {
                    self.stopped_by_press = None;
                    Action::Nothing
                }
            }
            HotkeyEvent::Toggle(t) => {
                let chord = self.chord(t);
                if chord.is_some() && self.stopped_by_press == chord {
                    self.stopped_by_press = None;
                    Action::Nothing
                } else if running(t) {
                    Action::Stop(t)
                } else if let Some(h) = tap_pending.filter(|h| *h != t && self.chord(*h) == chord) {
                    Action::Convert(h, t)
                } else {
                    Action::Start(t)
                }
            }
            HotkeyEvent::Ignored => Action::Nothing,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use HotkeyEvent as E;
    use Key as K;
    use Target::{Meeting as G, Memo as M, Snippet as S};

    const PASS: Out = (true, vec![]);
    const EAT: Out = (false, vec![]);
    fn eat(e: E) -> Out {
        (false, vec![e])
    }

    /// Feeds key events with a synthetic clock.
    struct Kb {
        c: Chord,
        t: u64,
    }

    impl Kb {
        fn new(b: Bindings) -> Self {
            Self { c: Chord::new(b), t: 1000 }
        }
        fn with(c: Chord) -> Self {
            Self { c, t: 1000 }
        }
        fn wait(&mut self, ms: u64) -> &mut Self {
            self.t += ms;
            self
        }
        fn down(&mut self, k: Key) -> Out {
            self.c.on_key(k, 1, self.t)
        }
        fn up(&mut self, k: Key) -> Out {
            self.c.on_key(k, 0, self.t)
        }
        fn repeat(&mut self, k: Key) -> Out {
            self.c.on_key(k, 2, self.t)
        }
        /// press, hold for `ms`, release; returns the events of both
        fn tap(&mut self, k: Key, ms: u64) -> Vec<E> {
            let mut a = self.down(k).1;
            self.t += ms;
            a.extend(self.up(k).1);
            a
        }
    }

    /// The standard family, the default without hotkeys in the config.
    fn standard() -> Bindings {
        Bindings::default()
    }
    /// What older configs spell out: ctrl+alt+space held, a memo chord, no gespräch.
    fn legacy() -> Bindings {
        Bindings::parse("ctrl+alt+space", "ctrl+alt+shift+space", "").unwrap()
    }

    #[test]
    fn the_default_is_the_standard_preset() {
        let p = Bindings::parse(PRESET_STANDARD.snippet, PRESET_STANDARD.memo, PRESET_STANDARD.meeting).unwrap();
        assert_eq!(p, Bindings::default());
        assert_eq!(p.snippet.chord.mods, CTRL | META);
        assert_eq!(p.memo.unwrap(), Hotkey { chord: p.snippet.chord, gesture: Gesture::Double });
        assert_eq!(p.meeting.unwrap().chord.mods, CTRL | ALT | META);
        assert_eq!(p.meeting.unwrap().gesture, Gesture::Tap);
    }

    #[test]
    fn short_dictation_can_release_modifiers_first() {
        let mut k = Kb::new(legacy());
        assert_eq!(k.down(K::KEY_LEFTCTRL), PASS);
        assert_eq!(k.down(K::KEY_LEFTALT), PASS);
        assert_eq!(k.down(K::KEY_SPACE), eat(E::Down(S)));
        assert_eq!(k.up(K::KEY_LEFTCTRL), PASS);
        assert_eq!(k.up(K::KEY_LEFTALT), PASS);
        assert_eq!(k.repeat(K::KEY_SPACE), EAT);
        assert_eq!(k.up(K::KEY_SPACE), eat(E::Up(S)));
        assert_eq!(k.down(K::KEY_SPACE), PASS);
        assert_eq!(k.up(K::KEY_SPACE), PASS);
    }

    #[test]
    fn repeats_of_keys_that_were_passed_on_pass_too() {
        let mut k = Kb::new(standard());
        assert_eq!(k.down(K::KEY_A), PASS);
        assert_eq!(k.repeat(K::KEY_A), PASS);
        assert_eq!(k.up(K::KEY_A), PASS);
        assert_eq!(k.down(K::KEY_LEFTCTRL), PASS);
        assert_eq!(k.repeat(K::KEY_LEFTCTRL), PASS);
    }

    #[test]
    fn legacy_tap_still_ends_as_short_stop() {
        // without double tap the daemon's min_snippet_ms drops it
        let mut k = Kb::new(legacy());
        k.down(K::KEY_LEFTCTRL);
        k.down(K::KEY_LEFTALT);
        assert_eq!(k.tap(K::KEY_SPACE, 40), [E::Down(S), E::Up(S)]);
        assert_eq!(k.wait(50).tap(K::KEY_SPACE, 40), [E::Down(S), E::Up(S)]);
    }

    #[test]
    fn legacy_memo_chord_with_shift() {
        let mut k = Kb::new(legacy());
        k.down(K::KEY_RIGHTCTRL);
        k.down(K::KEY_LEFTALT);
        k.down(K::KEY_LEFTSHIFT);
        assert_eq!(k.down(K::KEY_SPACE), eat(E::Toggle(M)));
        assert_eq!(k.up(K::KEY_SPACE), EAT);
    }

    #[test]
    fn legacy_chords_are_not_taken_by_the_standard() {
        let mut k = Kb::new(standard());
        k.down(K::KEY_LEFTCTRL);
        k.down(K::KEY_LEFTALT);
        assert_eq!(k.down(K::KEY_SPACE), PASS, "ctrl+alt+space");
        k.up(K::KEY_SPACE);
        k.down(K::KEY_LEFTSHIFT);
        assert_eq!(k.down(K::KEY_SPACE), PASS, "ctrl+alt+shift+space");
    }

    #[test]
    fn plain_space_and_ctrl_space_pass() {
        for b in [standard(), legacy()] {
            let mut k = Kb::new(b);
            assert_eq!(k.down(K::KEY_SPACE), PASS);
            assert_eq!(k.up(K::KEY_SPACE), PASS);
            k.down(K::KEY_LEFTCTRL);
            assert_eq!(k.down(K::KEY_SPACE), PASS);
        }
    }

    #[test]
    fn standard_leaves_neighbouring_shortcuts_alone() {
        let mut k = Kb::new(standard());
        for mods in [
            &[K::KEY_LEFTMETA][..],
            &[K::KEY_LEFTCTRL],
            &[K::KEY_LEFTALT],
            &[K::KEY_LEFTCTRL, K::KEY_LEFTALT],
            &[K::KEY_LEFTMETA, K::KEY_LEFTSHIFT],
            &[K::KEY_LEFTCTRL, K::KEY_LEFTMETA, K::KEY_LEFTSHIFT],
        ] {
            for m in mods {
                k.down(*m);
            }
            assert_eq!(k.down(K::KEY_SPACE), PASS, "{mods:?}+space");
            assert_eq!(k.up(K::KEY_SPACE), PASS);
            for m in mods {
                k.up(*m);
            }
        }
    }

    #[test]
    fn custom_bindings_need_exact_modifiers() {
        let b = Bindings::parse("super+y", "ctrl+alt+f9", "").unwrap();
        let mut k = Kb::new(b);
        k.down(K::KEY_LEFTMETA);
        assert_eq!(k.down(K::KEY_Y), eat(E::Down(S)));
        assert_eq!(k.up(K::KEY_Y), eat(E::Up(S)));
        k.down(K::KEY_LEFTSHIFT);
        assert_eq!(k.down(K::KEY_Y), PASS, "super+shift+y is not super+y");
        k.up(K::KEY_Y);
        k.up(K::KEY_LEFTSHIFT);
        k.up(K::KEY_LEFTMETA);
        k.down(K::KEY_LEFTCTRL);
        k.down(K::KEY_RIGHTALT);
        assert_eq!(k.down(K::KEY_F9), eat(E::Toggle(M)));
        assert_eq!(k.up(K::KEY_F9), EAT);
    }

    #[test]
    fn a_dedicated_key_works_alone() {
        let mut k = Kb::new(Bindings::parse("f13", "double", "").unwrap());
        assert_eq!(k.down(K::KEY_F13), eat(E::Down(S)));
        k.wait(1000);
        assert_eq!(k.up(K::KEY_F13), eat(E::Up(S)));
    }

    #[test]
    fn holding_the_standard_chord_dictates_a_schnipsel() {
        let mut k = Kb::new(standard());
        k.down(K::KEY_LEFTCTRL);
        k.down(K::KEY_LEFTMETA);
        assert_eq!(k.down(K::KEY_SPACE), eat(E::Down(S)));
        assert_eq!(k.repeat(K::KEY_SPACE), EAT);
        k.wait(TAP_MAX_MS);
        assert_eq!(k.up(K::KEY_SPACE), eat(E::Up(S)), "exactly TAP_MAX_MS is a hold");
    }

    #[test]
    fn short_tap_cancels_and_a_late_second_press_is_a_new_schnipsel() {
        let mut k = Kb::new(standard());
        k.down(K::KEY_LEFTCTRL);
        k.down(K::KEY_LEFTMETA);
        assert_eq!(k.tap(K::KEY_SPACE, TAP_MAX_MS - 1), [E::Down(S), E::Tapped(S)]);
        k.wait(DOUBLE_TAP_GAP_MS + 1);
        assert_eq!(k.down(K::KEY_SPACE), eat(E::Down(S)));
    }

    #[test]
    fn double_tap_toggles_the_memo_at_the_edge_of_the_gap() {
        let mut k = Kb::new(standard());
        k.down(K::KEY_LEFTCTRL);
        k.down(K::KEY_LEFTMETA);
        assert_eq!(k.tap(K::KEY_SPACE, 80), [E::Down(S), E::Tapped(S)]);
        k.wait(DOUBLE_TAP_GAP_MS);
        assert_eq!(k.down(K::KEY_SPACE), eat(E::Toggle(M)));
        k.wait(2000);
        assert_eq!(k.up(K::KEY_SPACE), EAT, "holding the second press changes nothing");
        // a third quick tap belongs to the double tap and neither stops nor chains
        assert_eq!(k.wait(50).tap(K::KEY_SPACE, 50), [E::Ignored]);
        assert_eq!(k.wait(DOUBLE_TAP_GAP_MS + 1).tap(K::KEY_SPACE, 50), [E::Down(S), E::Tapped(S)]);
    }

    #[test]
    fn double_tap_with_modifiers_released_and_pressed_again_in_any_order() {
        let mut k = Kb::new(standard());
        k.down(K::KEY_LEFTMETA);
        k.down(K::KEY_RIGHTCTRL);
        assert_eq!(k.down(K::KEY_SPACE), eat(E::Down(S)));
        k.up(K::KEY_LEFTMETA);
        k.wait(60);
        assert_eq!(k.up(K::KEY_SPACE), eat(E::Tapped(S)));
        k.up(K::KEY_RIGHTCTRL);
        k.wait(100);
        k.down(K::KEY_LEFTCTRL);
        k.down(K::KEY_RIGHTMETA);
        k.wait(100);
        assert_eq!(k.down(K::KEY_SPACE), eat(E::Toggle(M)));
    }

    #[test]
    fn another_key_between_the_taps_breaks_the_double_tap() {
        let mut k = Kb::new(standard());
        k.down(K::KEY_LEFTCTRL);
        k.down(K::KEY_LEFTMETA);
        k.tap(K::KEY_SPACE, 50);
        assert_eq!(k.down(K::KEY_A), PASS);
        k.up(K::KEY_A);
        assert_eq!(k.down(K::KEY_SPACE), eat(E::Down(S)));
    }

    #[test]
    fn a_tap_with_other_modifiers_in_between_is_not_the_chord() {
        let mut k = Kb::new(standard());
        k.down(K::KEY_LEFTCTRL);
        k.down(K::KEY_LEFTMETA);
        k.tap(K::KEY_SPACE, 50);
        k.down(K::KEY_LEFTALT);
        // ctrl+alt+meta+space is the meeting chord, and it resets the tap
        assert_eq!(k.down(K::KEY_SPACE), eat(E::Toggle(G)));
        k.up(K::KEY_SPACE);
        k.up(K::KEY_LEFTALT);
        assert_eq!(k.down(K::KEY_SPACE), eat(E::Down(S)));
    }

    #[test]
    fn meeting_chord_toggles_on_each_press() {
        let mut k = Kb::new(standard());
        k.down(K::KEY_LEFTCTRL);
        k.down(K::KEY_LEFTALT);
        k.down(K::KEY_LEFTMETA);
        assert_eq!(k.tap(K::KEY_SPACE, 30), [E::Toggle(G)]);
        assert_eq!(k.wait(100).tap(K::KEY_SPACE, 30), [E::Toggle(G)]);
        // holding it long changes nothing
        assert_eq!(k.wait(100).tap(K::KEY_SPACE, 3000), [E::Toggle(G)]);
    }

    #[test]
    fn capslock_is_never_taken() {
        let caps = |k: &mut Kb, what: &str| {
            assert_eq!(k.down(K::KEY_CAPSLOCK), PASS, "{what}");
            assert_eq!(k.repeat(K::KEY_CAPSLOCK), PASS, "{what}");
            assert_eq!(k.up(K::KEY_CAPSLOCK), PASS, "{what}");
        };
        for b in [standard(), legacy(), Bindings::parse("f13", "double", "pause").unwrap()] {
            let mut k = Kb::new(b);
            caps(&mut k, "alone");
            for m in [K::KEY_LEFTCTRL, K::KEY_RIGHTCTRL, K::KEY_LEFTSHIFT, K::KEY_LEFTMETA] {
                k.down(m);
                caps(&mut k, &format!("{m:?}"));
                k.up(m);
            }
            // nor while a schnipsel is held
            k.down(K::KEY_LEFTCTRL);
            k.down(K::KEY_LEFTMETA);
            k.down(K::KEY_LEFTALT);
            k.down(K::KEY_SPACE);
            caps(&mut k, "during a chord");
        }
    }

    #[test]
    fn binding_round_trip_labels_and_errors() {
        let b = Binding::parse("Ctrl+Alt+Space").unwrap();
        assert_eq!(b, legacy().snippet.chord);
        assert_eq!(b.to_string(), "ctrl+alt+space");
        assert_eq!(Binding::parse("super+shift+f9").unwrap().to_string(), "shift+super+f9");
        assert_eq!(Binding::parse("meta+ctrl+alt+space").unwrap().to_string(), PRESET_STANDARD.meeting);
        assert_eq!(Binding::parse("win+strg+space").unwrap().to_string(), PRESET_STANDARD.snippet);
        for ok in ["f13", "f24", "pause", "scrolllock", "compose", "menu"] {
            assert!(Binding::parse(ok).is_ok(), "{ok}");
        }
        for bad in [
            "space", "a", "f12", "ctrl+alt", "ctrl+banana", "a+space", "ctrl+a+b", "capslock", "ctrl+capslock",
            "shift+capslock", "capslock+space", "capslock+f13", "",
        ] {
            assert!(Binding::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(Binding::parse("ctrl+alt+shift+space").unwrap().label(), "Ctrl+Alt+Shift+Space");
        assert_eq!(Binding::parse("ctrl+y").unwrap().label(), "Ctrl+Y");
        assert_eq!(Binding::parse("scrolllock").unwrap().label(), "Scroll Lock");
        let meta = Binding::parse("super+f9").unwrap().label();
        assert_eq!(meta, format!("{}+F9", super_name()));
        assert_eq!(linux_super_name(Some("KDE")), "Meta");
        assert_eq!(linux_super_name(Some("ubuntu:GNOME")), "Super");
        assert_eq!(linux_super_name(None), "Super");
    }

    #[test]
    fn stop_hints_come_from_the_bindings() {
        let l = legacy();
        assert_eq!(l.memo_stop_hint().unwrap(), "Ctrl+Alt+Shift+Space stops it.");
        assert_eq!(l.meeting_stop_hint(), None);
        let s = standard();
        let hint = s.memo_stop_hint().unwrap();
        assert!(hint.starts_with("tap Ctrl+") && hint.ends_with("+Space to stop."), "{hint}");
        let hint = s.meeting_stop_hint().unwrap();
        assert!(hint.starts_with("Ctrl+Alt+") && hint.ends_with("+Space stops it."), "{hint}");
        assert_eq!(Bindings::parse("f13", "", "").unwrap().memo_stop_hint(), None);
    }

    #[test]
    fn old_lead_and_capslock_configs_fail_with_a_clear_message() {
        let err = |s: &str, m: &str, g: &str| format!("{:#}", Bindings::parse(s, m, g).unwrap_err());
        let e = err("capslock", "double", "capslock+space");
        assert!(e.contains("hotkey_snippet") && e.contains("capslock cannot be a hotkey"), "{e}");
        let e = err("ctrl+super+space", "double", "capslock+space");
        assert!(e.contains("hotkey_meeting") && e.contains("no longer supported"), "{e}");
        let e = err("ctrl+super+space", "double", "f13+space");
        assert!(e.contains("no longer supported"), "{e}");
    }

    #[test]
    fn bindings_parse_and_validate() {
        let l = legacy();
        let chord = |s: &str| Binding::parse(s).unwrap();
        assert_eq!(l.snippet, Hotkey { chord: chord("ctrl+alt+space"), gesture: Gesture::Hold });
        assert_eq!(l.memo, Some(Hotkey { chord: chord("ctrl+alt+shift+space"), gesture: Gesture::Tap }));
        assert_eq!(l.meeting, None);
        assert_eq!(Bindings::parse("f13", "", "").unwrap().memo, None);
        // the same gesture on one chord twice
        assert!(Bindings::parse("ctrl+alt+space", "hold ctrl+alt+space", "").is_err());
        assert!(Bindings::parse("ctrl+alt+space", "ctrl+alt+f9", "ctrl+alt+f9").is_err());
        assert!(Bindings::parse("ctrl+alt+space", "double", "double ctrl+alt+space").is_err());
        // a tap and a double tap of one chord cannot be told apart in time
        let e = Bindings::parse("ctrl+alt+space", "double", "ctrl+alt+space").unwrap_err().to_string();
        assert!(e.contains("once and twice"), "{e}");
        // a held gespräch keeps its chord to itself
        assert!(Bindings::parse("ctrl+alt+space", "ctrl+alt+space", "hold ctrl+alt+space").is_err());
        assert!(Bindings::parse("tap ctrl+f9", "", "hold ctrl+f9").is_err());
        assert!(Bindings::parse("ctrl+f9", "", "hold ctrl+f10").is_ok());
        // hold and tap, hold and double tap may share a chord
        assert!(Bindings::parse("ctrl+alt+space", "ctrl+alt+space", "").is_ok());
        assert!(Bindings::parse("ctrl+alt+space", "double ctrl+alt+space", "ctrl+alt+shift+space").is_ok());
        assert!(Bindings::parse("ctrl+alt+space", "ctrl+alt+shift+space", "ctrl+super+space").is_ok());
        // any gesture on any chord
        let b = Bindings::parse("tap f13", "hold ctrl+m", "double pause").unwrap();
        assert_eq!(b.snippet.gesture, Gesture::Tap);
        assert_eq!(b.memo.unwrap().gesture, Gesture::Hold);
        assert_eq!(b.meeting.unwrap(), Hotkey { chord: chord("pause"), gesture: Gesture::Double });
        assert_eq!(Bindings::parse("ctrl+super+space", "double ctrl+super+space", PRESET_STANDARD.meeting).unwrap(), Bindings::default());
    }

    /// A chord with a capture slot of its own; the receiver's half.
    fn capturing() -> (Kb, std::sync::mpsc::Receiver<String>, &'static Capture) {
        let slot: &'static Capture = Box::leak(Box::new(Mutex::new(None)));
        let (tx, rx) = std::sync::mpsc::channel();
        *slot.lock().unwrap() = Some(tx);
        (Kb::with(Chord { capture: slot, ..Chord::default() }), rx, slot)
    }

    #[test]
    fn capture_reports_a_held_chord_at_its_release_and_swallows_it() {
        let (mut k, rx, slot) = capturing();
        k.down(K::KEY_LEFTCTRL);
        assert_eq!(k.down(K::KEY_Y), EAT);
        assert!(rx.try_recv().is_err(), "nothing until the gesture is known");
        k.wait(TAP_MAX_MS);
        assert_eq!(k.up(K::KEY_Y), EAT);
        assert_eq!(rx.try_recv().unwrap(), "hold ctrl+y");
        assert!(slot.lock().unwrap().is_none(), "a hold ends the capture");
        // the standard chord works again
        k.down(K::KEY_LEFTMETA);
        assert_eq!(k.down(K::KEY_SPACE), eat(E::Down(S)));
    }

    #[test]
    fn capture_tells_a_tap_from_a_double_tap() {
        let (mut k, rx, slot) = capturing();
        k.down(K::KEY_LEFTCTRL);
        assert!(k.tap(K::KEY_Y, TAP_MAX_MS - 1).is_empty());
        assert_eq!(rx.try_recv().unwrap(), "tap ctrl+y");
        assert!(slot.lock().unwrap().is_some(), "a second press may still come");
        assert_eq!(k.wait(DOUBLE_TAP_GAP_MS).down(K::KEY_Y), EAT);
        assert_eq!(rx.try_recv().unwrap(), "double ctrl+y");
        assert!(slot.lock().unwrap().is_none());
        assert_eq!(k.up(K::KEY_Y), EAT, "the second release is swallowed too");
        // a second press after the window is no double tap; the receiver
        // keeps the tap and clears the slot itself
        let (mut k, rx, slot) = capturing();
        k.down(K::KEY_LEFTCTRL);
        k.tap(K::KEY_Y, 80);
        k.wait(DOUBLE_TAP_GAP_MS + 1).tap(K::KEY_Y, 80);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), ["tap ctrl+y", "tap ctrl+y"]);
        slot.lock().unwrap().take();
        // another chord in between neither
        let (mut k, rx, _) = capturing();
        k.down(K::KEY_LEFTCTRL);
        k.tap(K::KEY_Y, 80);
        k.wait(50).tap(K::KEY_X, 80);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), ["tap ctrl+y", "tap ctrl+x"]);
    }

    #[test]
    fn capture_takes_a_dedicated_key_alone() {
        let (mut k, rx, _) = capturing();
        assert_eq!(k.down(K::KEY_A), PASS, "a plain letter is no hotkey");
        k.up(K::KEY_A);
        assert_eq!(k.down(K::KEY_F13), EAT);
        assert_eq!(k.repeat(K::KEY_F13), EAT);
        k.wait(1000);
        assert_eq!(k.up(K::KEY_F13), EAT);
        assert_eq!(rx.try_recv().unwrap(), "hold f13");
        assert_eq!(k.down(K::KEY_F13), PASS, "capture over, f13 is no binding here");
    }

    #[test]
    fn capture_lets_capslock_through_and_keeps_waiting() {
        let (mut k, rx, _) = capturing();
        assert_eq!(k.down(K::KEY_CAPSLOCK), PASS);
        assert_eq!(k.up(K::KEY_CAPSLOCK), PASS);
        k.down(K::KEY_LEFTCTRL);
        assert_eq!(k.down(K::KEY_CAPSLOCK), PASS, "ctrl+capslock");
        assert_eq!(k.up(K::KEY_CAPSLOCK), PASS);
        assert!(rx.try_recv().is_err());
        assert_eq!(k.tap(K::KEY_F9, 40), []);
        assert_eq!(rx.try_recv().unwrap(), "tap ctrl+f9");
    }

    #[test]
    fn a_captured_hotkey_reads_back_as_it_was_reported() {
        for (s, default, want) in [
            ("hold ctrl+y", Gesture::Hold, "ctrl+y"),
            ("tap ctrl+y", Gesture::Hold, "tap ctrl+y"),
            ("double super+ctrl+space", Gesture::Tap, "double ctrl+super+space"),
            ("ctrl+alt+space", Gesture::Tap, "ctrl+alt+space"),
            ("  Double   f13 ", Gesture::Tap, "double f13"),
        ] {
            let h = Hotkey::parse(s, default).unwrap();
            assert_eq!(h.to_config(default), want, "{s}");
            assert_eq!(Hotkey::parse(&h.to_string(), Gesture::Hold).unwrap(), h, "{s}");
        }
        assert!(Hotkey::parse("double", Gesture::Tap).is_err(), "a gesture alone is no hotkey");
        assert!(Hotkey::parse("twice ctrl+y", Gesture::Tap).is_err());
    }

    #[test]
    fn escape_cancels_a_capture() {
        static SLOT: Capture = Mutex::new(None);
        let (tx, rx) = std::sync::mpsc::channel();
        *SLOT.lock().unwrap() = Some(tx);
        let mut k = Kb::with(Chord { capture: &SLOT, ..Chord::default() });
        assert_eq!(k.down(K::KEY_ESC), EAT);
        assert_eq!(k.up(K::KEY_ESC), EAT);
        assert_eq!(rx.try_recv().unwrap(), "");
    }

    #[test]
    fn abort_ends_short() {
        let mut k = Kb::new(standard());
        k.down(K::KEY_LEFTCTRL);
        k.down(K::KEY_LEFTMETA);
        k.down(K::KEY_SPACE);
        assert_eq!(k.c.abort(), Some(E::Up(S)));
        assert_eq!(k.c.abort(), None);
    }

    /// Runs key taps through Chord and Dispatch like the daemon does, with
    /// numbered recordings standing in for the microphone captures: a tap's
    /// capture keeps running until the double-tap window ends.
    struct Daemon {
        kb: Kb,
        d: Dispatch,
        memo: bool,
        meeting: bool,
        snippet: bool,
        log: Vec<Action>,
        /// capture of the schnipsel, the tap waiting for its second press, the memo
        snippet_rec: Option<u32>,
        tapped: Option<(u32, u64)>,
        memo_rec: Option<u32>,
        meeting_rec: Option<u32>,
        /// every capture opened, and the ones discarded or saved
        opened: u32,
        discarded: Vec<u32>,
        saved: Vec<u32>,
    }

    impl Daemon {
        fn new(b: Bindings) -> Self {
            Self {
                kb: Kb::new(b),
                d: Dispatch::new(b),
                memo: false,
                meeting: false,
                snippet: false,
                log: vec![],
                snippet_rec: None,
                tapped: None,
                memo_rec: None,
                meeting_rec: None,
                opened: 0,
                discarded: vec![],
                saved: vec![],
            }
        }
        fn slot(&mut self, t: Target) -> &mut Option<u32> {
            match t {
                S => &mut self.snippet_rec,
                M => &mut self.memo_rec,
                G => &mut self.meeting_rec,
            }
        }
        fn open(&mut self) -> u32 {
            self.opened += 1;
            self.opened
        }
        /// the daemon's timer: a tap's capture ends with its window
        fn settle(&mut self) {
            if self.tapped.is_some_and(|(_, until)| self.kb.t > until) {
                self.discarded.push(self.tapped.take().unwrap().0);
            }
        }
        fn feed(&mut self, evs: Vec<E>) {
            self.settle();
            for e in evs {
                let (s, m, g) = (self.snippet, self.memo, self.meeting);
                let a = self.d.action(e, |t| match t {
                    S => s,
                    M => m,
                    G => g,
                });
                if !matches!(a, Action::Keep(_) | Action::Convert(..) | Action::Nothing)
                    && let Some((r, _)) = self.tapped.take()
                {
                    self.discarded.push(r);
                }
                match a {
                    Action::Start(t) => {
                        let r = self.open();
                        *self.slot(t) = Some(r);
                    }
                    Action::Stop(t) => {
                        let r = self.slot(t).take();
                        self.saved.extend(r);
                    }
                    Action::Keep(t) => {
                        let until = self.kb.t + DOUBLE_TAP_GAP_MS;
                        self.tapped = self.slot(t).take().map(|r| (r, until));
                    }
                    Action::Convert(_, t) => {
                        let r = match self.tapped.take() {
                            Some((r, _)) => r,
                            None => self.open(),
                        };
                        *self.slot(t) = Some(r);
                    }
                    Action::Nothing => {}
                }
                self.meeting = self.meeting_rec.is_some();
                self.snippet = self.snippet_rec.is_some();
                self.memo = self.memo_rec.is_some();
                self.log.push(a);
            }
        }
        fn tap(&mut self, k: Key, ms: u64, gap: u64) {
            let e = self.kb.down(k).1;
            self.feed(e);
            self.kb.wait(ms);
            let e = self.kb.up(k).1;
            self.feed(e);
            self.kb.wait(gap);
        }
        fn hold(&mut self, keys: &[Key]) {
            for k in keys {
                let e = self.kb.down(*k).1;
                self.feed(e);
            }
        }
        fn release(&mut self, keys: &[Key]) {
            for k in keys {
                let e = self.kb.up(*k).1;
                self.feed(e);
            }
        }
    }

    #[test]
    fn standard_hold_is_a_schnipsel() {
        let mut d = Daemon::new(standard());
        d.hold(&[K::KEY_LEFTCTRL, K::KEY_LEFTMETA, K::KEY_SPACE]);
        assert!(d.snippet);
        d.kb.wait(4000);
        d.release(&[K::KEY_SPACE, K::KEY_LEFTMETA, K::KEY_LEFTCTRL]);
        assert!(!d.snippet && !d.memo && !d.meeting);
        assert_eq!(d.log, [Action::Start(S), Action::Stop(S)]);
    }

    #[test]
    fn standard_double_tap_starts_a_memo_and_one_tap_stops_it() {
        let mut d = Daemon::new(standard());
        d.hold(&[K::KEY_LEFTCTRL, K::KEY_LEFTMETA]);
        d.tap(K::KEY_SPACE, 60, 100);
        d.tap(K::KEY_SPACE, 60, 4000);
        assert!(d.memo && !d.snippet);
        d.tap(K::KEY_SPACE, 60, 1000);
        assert!(!d.memo && !d.snippet);
        assert_eq!(
            d.log,
            [Action::Start(S), Action::Keep(S), Action::Convert(S, M), Action::Stop(M), Action::Nothing]
        );
    }

    #[test]
    fn a_double_tap_to_stop_does_not_start_the_next_memo() {
        let mut d = Daemon::new(standard());
        d.hold(&[K::KEY_LEFTCTRL, K::KEY_LEFTMETA]);
        d.tap(K::KEY_SPACE, 60, 100);
        d.tap(K::KEY_SPACE, 60, 3000);
        assert!(d.memo);
        d.tap(K::KEY_SPACE, 60, 100);
        d.tap(K::KEY_SPACE, 60, 1000);
        assert!(!d.memo && !d.snippet, "{:?}", d.log);
        // later a hold is a plain schnipsel again
        let e = d.kb.down(K::KEY_SPACE).1;
        d.feed(e);
        assert!(d.snippet);
    }

    /// A double tap seen in a real daemon log: memo started, then
    /// stopped about 100 ms later by one more press (a third tap or a bounce).
    /// Every release order and timing a human produces must leave the memo
    /// running until the next deliberate tap.
    #[test]
    fn a_double_tap_starts_a_memo_that_runs_until_the_next_tap() {
        const CTRL: Key = K::KEY_LEFTCTRL;
        const META: Key = K::KEY_LEFTMETA;
        #[derive(Clone, Copy, Debug)]
        enum Order {
            /// ctrl+meta held across both taps
            Held,
            /// all keys released after each tap, space last
            SpaceLast,
            /// all keys released after each tap, modifiers last
            ModsLast,
        }
        let press = |d: &mut Daemon, o: Order| {
            if !matches!(o, Order::Held) {
                d.hold(&[CTRL, META]);
                d.kb.wait(30);
            }
            d.hold(&[K::KEY_SPACE]);
        };
        let release = |d: &mut Daemon, o: Order| match o {
            Order::Held => d.release(&[K::KEY_SPACE]),
            Order::SpaceLast => {
                d.release(&[META, CTRL]);
                d.kb.wait(10);
                d.release(&[K::KEY_SPACE]);
            }
            Order::ModsLast => {
                d.release(&[K::KEY_SPACE]);
                d.kb.wait(10);
                d.release(&[META, CTRL]);
            }
        };
        for order in [Order::Held, Order::SpaceLast, Order::ModsLast] {
            for tap_ms in [30, 80, 150, 250] {
                for gap_ms in [20, 100, 250, 330] {
                    for extra_ms in [None, Some(15), Some(80), Some(250)] {
                        let ctx = format!("{order:?} tap {tap_ms} gap {gap_ms} extra press {extra_ms:?}");
                        let mut d = Daemon::new(standard());
                        if matches!(order, Order::Held) {
                            d.hold(&[CTRL, META]);
                        }
                        press(&mut d, order);
                        d.kb.wait(tap_ms);
                        release(&mut d, order);
                        d.kb.wait(gap_ms);
                        press(&mut d, order);
                        assert!(d.memo, "{ctx}: no memo, {:?}", d.log);
                        d.kb.wait(tap_ms);
                        release(&mut d, order);
                        if let Some(ms) = extra_ms {
                            // one more press right after, as in the log
                            d.kb.wait(ms);
                            press(&mut d, order);
                            d.kb.wait(40);
                            release(&mut d, order);
                        }
                        d.kb.wait(1500);
                        assert!(d.memo && !d.snippet, "{ctx}: memo ended early, {:?}", d.log);
                        press(&mut d, order);
                        d.kb.wait(tap_ms);
                        release(&mut d, order);
                        assert!(!d.memo && !d.snippet, "{ctx}: the next tap did not stop it, {:?}", d.log);
                        assert_eq!(d.log.iter().filter(|a| **a == Action::Convert(S, M)).count(), 1, "{ctx}");
                        assert_eq!(d.saved.first(), Some(&1), "{ctx}: the memo is the capture of the first press");
                        assert_eq!(d.log.iter().filter(|a| **a == Action::Stop(M)).count(), 1, "{ctx}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_slow_tap_still_counts_and_a_hold_does_not() {
        let mut d = Daemon::new(standard());
        d.hold(&[K::KEY_LEFTCTRL, K::KEY_LEFTMETA]);
        d.tap(K::KEY_SPACE, TAP_MAX_MS - 1, 100);
        d.tap(K::KEY_SPACE, 60, 2000);
        assert!(d.memo, "{:?}", d.log);
        let mut d = Daemon::new(standard());
        d.hold(&[K::KEY_LEFTCTRL, K::KEY_LEFTMETA]);
        d.tap(K::KEY_SPACE, TAP_MAX_MS, 100);
        assert_eq!(d.log, [Action::Start(S), Action::Stop(S)], "held long enough: a schnipsel");
        d.tap(K::KEY_SPACE, 60, 2000);
        assert!(!d.memo);
    }

    #[test]
    fn the_guard_after_a_double_tap_ends() {
        let mut k = Kb::new(standard());
        k.down(K::KEY_LEFTCTRL);
        k.down(K::KEY_LEFTMETA);
        k.tap(K::KEY_SPACE, 60);
        k.wait(100);
        assert_eq!(k.tap(K::KEY_SPACE, 60), [E::Toggle(M)]);
        assert_eq!(k.wait(DOUBLE_TAP_GAP_MS).tap(K::KEY_SPACE, 40), [E::Ignored], "inside the guard");
        assert_eq!(k.wait(DOUBLE_TAP_GAP_MS).tap(K::KEY_SPACE, 40), [E::Ignored], "bouncing on: still inside");
        assert_eq!(k.wait(DOUBLE_TAP_GAP_MS + 1).tap(K::KEY_SPACE, 40), [E::Down(S), E::Tapped(S)], "after it");
        assert_eq!(k.c.abort(), None);
    }

    #[test]
    fn a_tap_without_a_second_press_is_discarded_when_its_window_ends() {
        let mut d = Daemon::new(standard());
        d.hold(&[K::KEY_LEFTCTRL, K::KEY_LEFTMETA]);
        d.tap(K::KEY_SPACE, 80, DOUBLE_TAP_GAP_MS);
        assert_eq!(d.tapped.map(|(r, _)| r), Some(1), "still recording while a second press may come");
        d.kb.wait(1);
        d.settle();
        assert_eq!((d.discarded.as_slice(), d.saved.as_slice()), (&[1][..], &[][..]));
        assert!(!d.memo && !d.snippet);
        assert_eq!(d.log, [Action::Start(S), Action::Keep(S)]);
    }

    #[test]
    fn a_double_tap_turns_the_running_capture_into_the_memo() {
        let mut d = Daemon::new(standard());
        d.hold(&[K::KEY_LEFTCTRL, K::KEY_LEFTMETA]);
        d.tap(K::KEY_SPACE, 80, 120);
        d.tap(K::KEY_SPACE, 80, 3000);
        assert_eq!(d.memo_rec, Some(1), "no restart: the capture of the first press goes on");
        assert_eq!(d.opened, 1);
        d.tap(K::KEY_SPACE, 80, 1000);
        assert_eq!((d.saved.as_slice(), d.discarded.as_slice()), (&[1][..], &[][..]));
    }

    #[test]
    fn a_double_tap_with_the_modifiers_released_first() {
        let mut d = Daemon::new(standard());
        for _ in 0..2 {
            d.hold(&[K::KEY_LEFTCTRL, K::KEY_LEFTMETA, K::KEY_SPACE]);
            d.kb.wait(90);
            d.release(&[K::KEY_LEFTMETA, K::KEY_LEFTCTRL]);
            d.kb.wait(20);
            d.release(&[K::KEY_SPACE]);
            d.kb.wait(150);
        }
        assert_eq!(d.log, [Action::Start(S), Action::Keep(S), Action::Convert(S, M)]);
        assert_eq!(d.memo_rec, Some(1));
        d.kb.wait(2000);
        assert!(d.memo && d.discarded.is_empty());
    }

    #[test]
    fn holding_is_a_schnipsel_and_leaves_no_tap_behind() {
        let mut d = Daemon::new(standard());
        d.hold(&[K::KEY_LEFTCTRL, K::KEY_LEFTMETA]);
        d.tap(K::KEY_SPACE, 1500, 100);
        assert_eq!(d.log, [Action::Start(S), Action::Stop(S)]);
        assert_eq!(d.saved, [1]);
        assert!(d.tapped.is_none());
        // a press right after the schnipsel is a new one, not a memo
        d.tap(K::KEY_SPACE, 80, 100);
        assert_eq!(d.log[2..], [Action::Start(S), Action::Keep(S)]);
        assert!(!d.memo);
    }

    #[test]
    fn standard_meeting_chord_starts_and_stops_a_gespraech() {
        let mut d = Daemon::new(standard());
        d.hold(&[K::KEY_LEFTCTRL, K::KEY_LEFTMETA, K::KEY_LEFTALT]);
        d.tap(K::KEY_SPACE, 40, 2000);
        assert!(d.meeting && !d.snippet && !d.memo);
        d.tap(K::KEY_SPACE, 40, 100);
        assert!(!d.meeting);
        assert_eq!(d.log, [Action::Start(G), Action::Stop(G)]);
    }

    #[test]
    fn with_a_memo_chord_a_schnipsel_may_run_during_the_memo() {
        let mut d = Daemon::new(legacy());
        d.feed(vec![E::Toggle(M)]);
        d.feed(vec![E::Down(S)]);
        assert!(d.memo && d.snippet);
        d.feed(vec![E::Up(S), E::Toggle(M)]);
        assert!(!d.memo && !d.snippet);
    }

    fn hk(b: &str) -> Binding {
        Binding::parse(b).unwrap()
    }

    #[test]
    fn a_double_tap_on_a_chord_of_its_own() {
        let b = Bindings::parse("ctrl+f9", "double ctrl+f10", "").unwrap();
        let mut d = Daemon::new(b);
        d.hold(&[K::KEY_LEFTCTRL]);
        d.tap(K::KEY_F10, 60, 1000);
        assert!(!d.memo && !d.snippet, "one tap starts nothing: {:?}", d.log);
        d.tap(K::KEY_F10, 900, 100);
        assert!(!d.memo, "a hold neither");
        d.tap(K::KEY_F10, 60, 120);
        d.tap(K::KEY_F10, 60, 2000);
        assert!(d.memo && !d.snippet, "{:?}", d.log);
        // a third quick press belongs to the double tap
        assert!(d.memo);
        d.tap(K::KEY_F10, 60, 1000);
        assert!(!d.memo, "one press stops it: {:?}", d.log);
        assert_eq!(d.saved, [1]);
        // a quick double tap to stop starts no new memo
        d.tap(K::KEY_F10, 60, 120);
        d.tap(K::KEY_F10, 60, 2000);
        assert!(d.memo);
        d.tap(K::KEY_F10, 60, 120);
        d.tap(K::KEY_F10, 60, 2000);
        assert!(!d.memo, "{:?}", d.log);
        // the schnipsel chord is untouched by all this
        d.tap(K::KEY_F9, 800, 100);
        assert_eq!(d.log.iter().filter(|a| **a == Action::Start(S)).count(), 1);
    }

    #[test]
    fn a_tapped_schnipsel_and_a_held_memo() {
        let b = Bindings::parse("tap f13", "hold ctrl+m", "double pause").unwrap();
        let mut d = Daemon::new(b);
        d.tap(K::KEY_F13, 40, 3000);
        assert!(d.snippet && !d.memo);
        d.tap(K::KEY_F13, 40, 100);
        assert!(!d.snippet);
        assert_eq!(d.saved, [1]);
        d.hold(&[K::KEY_LEFTCTRL]);
        d.tap(K::KEY_M, 4000, 100);
        assert!(!d.memo);
        assert_eq!(d.saved, [1, 2], "the memo ran while the chord was held");
        d.release(&[K::KEY_LEFTCTRL]);
        d.tap(K::KEY_PAUSE, 50, 100);
        d.tap(K::KEY_PAUSE, 50, 3000);
        assert!(d.meeting);
        d.tap(K::KEY_PAUSE, 50, 100);
        assert!(!d.meeting, "{:?}", d.log);
    }

    #[test]
    fn hold_and_tap_share_a_chord() {
        let b = Bindings::parse("ctrl+alt+space", "ctrl+alt+space", "").unwrap();
        assert_eq!(b.memo.unwrap(), Hotkey { chord: hk("ctrl+alt+space"), gesture: Gesture::Tap });
        let mut d = Daemon::new(b);
        d.hold(&[K::KEY_LEFTCTRL, K::KEY_LEFTALT]);
        d.tap(K::KEY_SPACE, 1200, 100);
        assert_eq!(d.saved, [1], "held: a schnipsel");
        d.tap(K::KEY_SPACE, 60, 2000);
        assert!(d.memo && !d.snippet, "tapped: a memo, at once: {:?}", d.log);
        assert_eq!(d.memo_rec, Some(2), "from the first press on, no restart");
        d.tap(K::KEY_SPACE, 60, 100);
        assert!(!d.memo && !d.snippet, "the next press stops it: {:?}", d.log);
        d.tap(K::KEY_SPACE, 900, 100);
        assert!(!d.memo && !d.snippet, "and a held press is a schnipsel again");
        assert_eq!(d.saved, [1, 2, 3]);
        assert_eq!(d.discarded, [] as [u32; 0]);
    }

    #[test]
    fn a_hold_stops_what_the_shared_tap_started() {
        let b = Bindings::parse("ctrl+alt+space", "ctrl+alt+space", "").unwrap();
        let mut d = Daemon::new(b);
        d.hold(&[K::KEY_LEFTCTRL, K::KEY_LEFTALT]);
        d.tap(K::KEY_SPACE, 60, 2000);
        assert!(d.memo);
        d.tap(K::KEY_SPACE, 2000, 100);
        assert!(!d.memo && !d.snippet, "{:?}", d.log);
        assert_eq!(d.log.last(), Some(&Action::Nothing), "its release stops nothing more");
    }

    #[test]
    fn gestures_on_any_chord_reach_the_events() {
        let mut k = Kb::new(Bindings::parse("hold f14", "tap f15", "double f16").unwrap());
        assert_eq!(k.tap(K::KEY_F14, 40), [E::Down(S), E::Up(S)], "no tap shares it: a short hold");
        assert_eq!(k.tap(K::KEY_F15, 40), [E::Toggle(M)]);
        assert_eq!(k.wait(50).tap(K::KEY_F16, 40), [E::Press(G)]);
        assert_eq!(k.wait(DOUBLE_TAP_GAP_MS).tap(K::KEY_F16, 40), [E::Toggle(G)]);
        assert_eq!(k.wait(50).tap(K::KEY_F16, 40), [E::Ignored]);
        assert_eq!(k.wait(DOUBLE_TAP_GAP_MS + 1).tap(K::KEY_F16, 40), [E::Press(G)]);
        let mut k = Kb::new(Bindings::parse("f17", "f17", "").unwrap());
        assert_eq!(k.tap(K::KEY_F17, 40), [E::Down(S), E::Tapped(S), E::Toggle(M)]);
        assert_eq!(k.tap(K::KEY_F17, TAP_MAX_MS), [E::Down(S), E::Up(S)]);
    }

    #[test]
    fn stop_hints_follow_the_gesture() {
        let b = Bindings::parse("ctrl+y", "hold ctrl+m", "double f13").unwrap();
        assert_eq!(b.stop_hint(S).unwrap(), "release to stop.");
        assert_eq!(b.memo_stop_hint().unwrap(), "release to stop.");
        assert_eq!(b.meeting_stop_hint().unwrap(), "tap F13 to stop.");
        let b = Bindings::parse("tap ctrl+y", "", "").unwrap();
        assert_eq!(b.stop_hint(S).unwrap(), "Ctrl+Y stops it.");
    }
}
