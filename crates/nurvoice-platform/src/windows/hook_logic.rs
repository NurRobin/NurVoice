//! What the low-level keyboard hook decides, without FFI: one call per key
//! event in, "pass", "swallow" or "swallow and mask" out. The FFI layer
//! (`hotkeys.rs`) only copies `KBDLLHOOKSTRUCT` into a `RawKey`, sends the
//! hotkey events and acts on the verdict.
//!
//! On top of `Chord` this handles what Windows does differently from evdev
//! (see the contract at the top of `nurvoice_base::chord`):
//! - Own events: everything NurVoice injects (paste, masking key) carries
//!   `OWN_INPUT` in `dwExtraInfo` and passes untouched. Other injected events
//!   (PowerToys, AutoHotkey remaps) count like real keys, as on Linux behind a key remapper.
//! - AltGr: on layouts with AltGr Windows sends a fake left Ctrl before the
//!   right Alt. It must not count, or AltGr+Space would read as Ctrl+Alt+Space.
//!   The fake Ctrl carries the scancode 0x21D (0x200 = SCANCODE_SIMULATED in
//!   the DDK's kbd.h; undocumented for applications, AutoHotkey and Keyman rely
//!   on it). As a second line, a left Ctrl press directly followed by a right Alt
//!   press with the same timestamp is taken back.
//! - Repeats: the hook reports autorepeat as another press; a press of a key
//!   that is already down becomes value 2.
//! - Masking: when a chord key is swallowed while Win or Alt is down, Windows
//!   saw Win/Alt go down and will see it go up with nothing in between, and opens
//!   the Start menu or the menu bar. The verdict `SwallowAndMask` tells the FFI
//!   layer to inject the unassigned vk 0xE8 (like AutoHotkey's #MenuMaskKey) so
//!   there was "another key".
//! - Lost releases: a release that happens on the secure desktop
//!   (Ctrl+Alt+Del, lock screen, UAC) never reaches the hook. Before a press
//!   is matched, modifiers the chord believes down are checked against the
//!   system's key state, and `reset` drops all state on lock, unlock and resume.

use nurvoice_base::chord::{Bindings, Chord, HotkeyEvent};
use nurvoice_base::keys::Key;

use super::keymap::{key_from_scan, key_from_vk, vk};

/// `dwExtraInfo` of every event NurVoice injects ("NVPI").
pub const OWN_INPUT: usize = 0x4E56_5049;

/// `KBDLLHOOKSTRUCT.flags`
pub const LLKHF_EXTENDED: u32 = 0x01;
pub const LLKHF_UP: u32 = 0x80;
/// Bit in `scanCode` of keys Windows made up itself (AltGr's left Ctrl, the
/// Shift around numpad keys with NumLock on).
pub const SCANCODE_SIMULATED: u32 = 0x200;

/// The fields of `KBDLLHOOKSTRUCT` the decision needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawKey {
    pub vk: u32,
    pub scan: u32,
    pub flags: u32,
    /// milliseconds, `GetTickCount` clock, wraps after 49.7 days
    pub time: u32,
    pub extra: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Swallow,
    /// Swallow, then inject the masking key (`vk::MASK`) down and up.
    SwallowAndMask,
}

const MODIFIERS: [Key; 8] = [
    Key::KEY_LEFTCTRL,
    Key::KEY_RIGHTCTRL,
    Key::KEY_LEFTALT,
    Key::KEY_RIGHTALT,
    Key::KEY_LEFTSHIFT,
    Key::KEY_RIGHTSHIFT,
    Key::KEY_LEFTMETA,
    Key::KEY_RIGHTMETA,
];

/// Releasing these alone opens the Start menu or the menu bar.
const MENU_KEYS: [Key; 4] = [Key::KEY_LEFTMETA, Key::KEY_RIGHTMETA, Key::KEY_LEFTALT, Key::KEY_RIGHTALT];

/// Keys that are down, by evdev code.
#[derive(Debug, Default, Clone)]
struct KeySet([u64; 12]);

impl KeySet {
    fn slot(k: Key) -> Option<(usize, u64)> {
        let i = k.0 as usize;
        (i < 12 * 64).then(|| (i / 64, 1u64 << (i % 64)))
    }
    fn contains(&self, k: Key) -> bool {
        Self::slot(k).is_some_and(|(w, b)| self.0[w] & b != 0)
    }
    /// Returns whether it was newly inserted.
    fn insert(&mut self, k: Key) -> bool {
        let Some((w, b)) = Self::slot(k) else { return true };
        let new = self.0[w] & b == 0;
        self.0[w] |= b;
        new
    }
    fn remove(&mut self, k: Key) {
        if let Some((w, b)) = Self::slot(k) {
            self.0[w] &= !b;
        }
    }
}

/// Extends the 32-bit tick count of the events to a clock that does not wrap.
#[derive(Debug, Default, Clone)]
struct TickClock {
    last: Option<u32>,
    now: u64,
}

impl TickClock {
    fn at(&mut self, t: u32) -> u64 {
        match self.last {
            None => {
                self.last = Some(t);
                self.now = t as u64;
            }
            Some(last) => {
                let d = t.wrapping_sub(last);
                // a timestamp slightly older than the last one keeps the clock where it is
                if d < 0x8000_0000 {
                    self.now += d as u64;
                    self.last = Some(t);
                }
            }
        }
        self.now
    }
}

pub struct HookLogic {
    chord: Chord,
    down: KeySet,
    clock: TickClock,
    /// time of the left Ctrl press that was the last event fed to the chord
    lctrl_just_pressed: Option<u32>,
    /// a left Ctrl press turned out to be AltGr's; its release does not count
    fake_lctrl_down: bool,
}

impl HookLogic {
    pub fn new(bindings: Bindings) -> Self {
        Self {
            chord: Chord::new(bindings),
            down: KeySet::default(),
            clock: TickClock::default(),
            lctrl_just_pressed: None,
            fake_lctrl_down: false,
        }
    }

    /// Decides one hook event; hotkey events go to `out`. `still_down` asks the
    /// system whether a modifier is down (`GetAsyncKeyState`), which inside the
    /// hook still describes the state before this event.
    pub fn on_key(&mut self, raw: RawKey, still_down: impl Fn(Key) -> bool, out: &mut Vec<HotkeyEvent>) -> Verdict {
        if raw.extra == OWN_INPUT {
            return Verdict::Pass;
        }
        if raw.scan & SCANCODE_SIMULATED != 0 {
            // AltGr's left Ctrl and the numpad's fake Shift: the system needs them, the chord must not see them
            return Verdict::Pass;
        }
        let up = raw.flags & LLKHF_UP != 0;
        let extended = raw.flags & LLKHF_EXTENDED != 0;
        let key = match key_from_scan((raw.scan & 0xFF) as u16, extended, raw.vk as u16) {
            Some(k) => Some(k),
            None if raw.scan == 0 => key_from_vk(raw.vk as u16),
            None => None,
        };
        let Some(key) = key else {
            self.lctrl_just_pressed = None;
            return Verdict::Pass;
        };
        let now = self.clock.at(raw.time);

        // AltGr without the simulated bit: take back the left Ctrl right before it
        let lctrl_time = self.lctrl_just_pressed.take();
        if key == Key::KEY_RIGHTALT && !up && lctrl_time == Some(raw.time) && !self.down.contains(Key::KEY_RIGHTALT) {
            self.down.remove(Key::KEY_LEFTCTRL);
            self.chord.on_key(Key::KEY_LEFTCTRL, 0, now);
            self.fake_lctrl_down = true;
        }
        if key == Key::KEY_LEFTCTRL && self.fake_lctrl_down {
            if up {
                self.fake_lctrl_down = false;
            }
            return Verdict::Pass;
        }

        let value = if up {
            self.down.remove(key);
            0
        } else if self.down.insert(key) {
            1
        } else {
            2
        };
        if value == 1 && key == Key::KEY_LEFTCTRL {
            self.lctrl_just_pressed = Some(raw.time);
        }
        if value == 1 && !MODIFIERS.contains(&key) {
            self.forget_lost_releases(&still_down, now);
        }

        let (forward, events) = self.chord.on_key(key, value, now);
        out.extend(events);
        if forward {
            Verdict::Pass
        } else if value == 1 && MENU_KEYS.iter().any(|m| self.down.contains(*m)) {
            Verdict::SwallowAndMask
        } else {
            Verdict::Swallow
        }
    }

    /// Releases modifiers whose release the hook never saw.
    fn forget_lost_releases(&mut self, still_down: &impl Fn(Key) -> bool, now: u64) {
        for m in MODIFIERS {
            if self.down.contains(m) && !still_down(m) {
                self.down.remove(m);
                self.chord.on_key(m, 0, now);
            }
        }
    }

    /// Forgets every key, for lock, unlock, session switch and resume: what
    /// happened in between never reached the hook. Returns Up if a
    /// schnipsel was being held.
    pub fn reset(&mut self) -> Option<HotkeyEvent> {
        self.down = KeySet::default();
        self.lctrl_just_pressed = None;
        self.fake_lctrl_down = false;
        self.chord.abort()
    }
}

/// The masking key, down and up, as (vk, key up) pairs.
pub const MASK_SEQUENCE: [(u16, bool); 2] = [(vk::MASK, false), (vk::MASK, true)];

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_base::chord::{Binding, CTRL, Gesture, Hotkey, Target::*};
    use HotkeyEvent as E;
    use Key as K;
    use Verdict::*;

    use crate::windows::keymap::{scan_of, vk_of};

    /// A keyboard that produces hook events like Windows does.
    struct Kb {
        logic: HookLogic,
        t: u32,
        events: Vec<E>,
        /// what GetAsyncKeyState would say; by default whatever the logic thinks
        lost: Vec<Key>,
    }

    fn raw(k: Key, up: bool, t: u32) -> RawKey {
        let (scan, ext) = scan_of(k).unwrap();
        let mut flags = if ext { LLKHF_EXTENDED } else { 0 };
        if up {
            flags |= LLKHF_UP;
        }
        RawKey { vk: vk_of(k).unwrap_or(0) as u32, scan: scan as u32, flags, time: t, extra: 0 }
    }

    impl Kb {
        fn new(b: Bindings) -> Self {
            Self { logic: HookLogic::new(b), t: 5000, events: vec![], lost: vec![] }
        }
        fn send(&mut self, r: RawKey) -> Verdict {
            let lost = self.lost.clone();
            let down = self.logic.down.clone();
            self.logic.on_key(r, |m| down.contains(m) && !lost.contains(&m), &mut self.events)
        }
        fn down(&mut self, k: Key) -> Verdict {
            self.t += 20;
            self.send(raw(k, false, self.t))
        }
        fn up(&mut self, k: Key) -> Verdict {
            self.t += 20;
            self.send(raw(k, true, self.t))
        }
        fn take(&mut self) -> Vec<E> {
            std::mem::take(&mut self.events)
        }
    }

    fn ctrl_alt_space() -> Bindings {
        Bindings::parse("ctrl+alt+space", "", "").unwrap()
    }

    #[test]
    fn standard_chord_swallows_space_and_masks_win() {
        let mut kb = Kb::new(Bindings::default());
        assert_eq!(kb.down(K::KEY_LEFTCTRL), Pass);
        assert_eq!(kb.down(K::KEY_LEFTMETA), Pass);
        assert_eq!(kb.down(K::KEY_SPACE), SwallowAndMask, "Win is down: mask the Start menu");
        assert_eq!(kb.take(), vec![E::Down(Snippet)]);
        kb.t += 400;
        assert_eq!(kb.up(K::KEY_SPACE), Swallow);
        assert_eq!(kb.take(), vec![E::Up(Snippet)]);
        assert_eq!(kb.up(K::KEY_LEFTMETA), Pass);
        assert_eq!(kb.up(K::KEY_LEFTCTRL), Pass);
    }

    #[test]
    fn alt_chords_mask_the_menu_bar_and_ctrl_only_chords_do_not() {
        let mut kb = Kb::new(ctrl_alt_space());
        kb.down(K::KEY_LEFTCTRL);
        kb.down(K::KEY_LEFTALT);
        assert_eq!(kb.down(K::KEY_SPACE), SwallowAndMask);
        let mut kb = Kb::new(Bindings::parse("ctrl+f9", "", "").unwrap());
        kb.down(K::KEY_LEFTCTRL);
        assert_eq!(kb.down(K::KEY_F9), Swallow);
        let mut kb = Kb::new(Bindings::parse("f13", "", "").unwrap());
        assert_eq!(kb.down(K::KEY_F13), Swallow);
        assert_eq!(kb.take(), vec![E::Down(Snippet)]);
    }

    #[test]
    fn repeats_become_value_2_and_stay_swallowed() {
        let mut kb = Kb::new(ctrl_alt_space());
        kb.down(K::KEY_LEFTCTRL);
        kb.down(K::KEY_LEFTALT);
        assert_eq!(kb.down(K::KEY_SPACE), SwallowAndMask);
        assert_eq!(kb.take(), vec![E::Down(Snippet)]);
        for _ in 0..5 {
            assert_eq!(kb.down(K::KEY_SPACE), Swallow, "a repeat neither masks nor starts again");
        }
        assert_eq!(kb.take(), vec![]);
        // repeats of keys that were passed on reach the system (Windows makes no autorepeat of its own)
        assert_eq!(kb.down(K::KEY_LEFTCTRL), Pass);
        assert_eq!(kb.up(K::KEY_SPACE), Swallow);
        assert_eq!(kb.take(), vec![E::Up(Snippet)]);
        assert_eq!(kb.down(K::KEY_A), Pass);
        assert_eq!(kb.down(K::KEY_A), Pass);
    }

    #[test]
    fn altgr_with_the_simulated_scancode_is_not_ctrl() {
        let mut kb = Kb::new(ctrl_alt_space());
        kb.t += 20;
        let t = kb.t;
        let fake = RawKey { vk: vk::LCONTROL as u32, scan: 0x21D, flags: 0, time: t, extra: 0 };
        assert_eq!(kb.send(fake), Pass);
        assert_eq!(kb.send(raw(K::KEY_RIGHTALT, false, t)), Pass);
        assert_eq!(kb.down(K::KEY_SPACE), Pass, "AltGr+Space is not Ctrl+Alt+Space");
        assert_eq!(kb.take(), vec![]);
        kb.up(K::KEY_SPACE);
        kb.t += 20;
        let t = kb.t;
        assert_eq!(kb.send(RawKey { flags: LLKHF_UP, time: t, ..fake }), Pass);
        assert_eq!(kb.send(raw(K::KEY_RIGHTALT, true, t)), Pass);
        // real Ctrl with real left Alt still works
        kb.down(K::KEY_LEFTCTRL);
        kb.down(K::KEY_LEFTALT);
        assert_eq!(kb.down(K::KEY_SPACE), SwallowAndMask);
        assert_eq!(kb.take(), vec![E::Down(Snippet)]);
    }

    #[test]
    fn altgr_without_the_simulated_bit_is_taken_back_by_its_timestamp() {
        let mut kb = Kb::new(ctrl_alt_space());
        kb.t += 20;
        let t = kb.t;
        assert_eq!(kb.send(raw(K::KEY_LEFTCTRL, false, t)), Pass);
        assert_eq!(kb.send(raw(K::KEY_RIGHTALT, false, t)), Pass);
        assert_eq!(kb.down(K::KEY_SPACE), Pass);
        assert_eq!(kb.take(), vec![]);
        kb.up(K::KEY_SPACE);
        // the release of the fake Ctrl does not disturb the modifier count
        kb.t += 20;
        let t = kb.t;
        assert_eq!(kb.send(raw(K::KEY_LEFTCTRL, true, t)), Pass);
        assert_eq!(kb.send(raw(K::KEY_RIGHTALT, true, t)), Pass);
        // a real Ctrl press later is a Ctrl again
        kb.down(K::KEY_LEFTCTRL);
        kb.down(K::KEY_RIGHTALT);
        assert_eq!(kb.down(K::KEY_SPACE), SwallowAndMask, "Ctrl, then right Alt a moment later: a real chord");
        assert_eq!(kb.take(), vec![E::Down(Snippet)]);
    }

    #[test]
    fn own_injected_keys_pass_without_touching_the_chord() {
        let mut kb = Kb::new(Bindings { snippet: Hotkey { chord: Binding { mods: CTRL, key: K::KEY_V }, gesture: Gesture::Hold }, memo: None, meeting: None });
        for (k, up) in [(K::KEY_LEFTCTRL, false), (K::KEY_V, false), (K::KEY_V, true), (K::KEY_LEFTCTRL, true)] {
            kb.t += 1;
            let r = RawKey { extra: OWN_INPUT, ..raw(k, up, kb.t) };
            assert_eq!(kb.send(r), Pass);
        }
        assert_eq!(kb.take(), vec![], "the pasted Ctrl+V never triggers a hotkey");
        let mask = RawKey { vk: vk::MASK as u32, scan: 0, flags: 0, time: kb.t, extra: OWN_INPUT };
        assert_eq!(kb.send(mask), Pass);
        // injected keys of other programs (remappers) count
        kb.t += 1;
        let other = RawKey { extra: 0x1234, ..raw(K::KEY_LEFTCTRL, false, kb.t) };
        assert_eq!(kb.send(other), Pass);
        assert_eq!(kb.down(K::KEY_V), Swallow);
        assert_eq!(kb.take(), vec![E::Down(Snippet)]);
    }

    #[test]
    fn keys_injected_by_vk_only_still_count() {
        let mut kb = Kb::new(ctrl_alt_space());
        for v in [vk::CONTROL, vk::MENU, vk::SPACE] {
            kb.t += 5;
            let r = RawKey { vk: v as u32, scan: 0, flags: 0x10, time: kb.t, extra: 0 };
            kb.send(r);
        }
        assert_eq!(kb.take(), vec![E::Down(Snippet)]);
    }

    #[test]
    fn a_release_lost_on_the_secure_desktop_does_not_leave_ctrl_stuck() {
        let mut kb = Kb::new(Bindings::default());
        // Ctrl+Alt+Del: the releases happen where the hook does not see them
        kb.down(K::KEY_LEFTCTRL);
        kb.down(K::KEY_LEFTALT);
        kb.down(K::KEY_DELETE);
        kb.lost = vec![K::KEY_LEFTCTRL, K::KEY_LEFTALT, K::KEY_DELETE];
        // back on the desktop the user presses Win+Space: without Ctrl that is no chord
        kb.down(K::KEY_LEFTMETA);
        assert_eq!(kb.down(K::KEY_SPACE), Pass);
        assert_eq!(kb.take(), vec![]);
        kb.lost.clear();
        kb.down(K::KEY_LEFTCTRL);
        kb.up(K::KEY_SPACE);
        assert_eq!(kb.down(K::KEY_SPACE), SwallowAndMask, "Ctrl pressed again: the chord works");
        assert_eq!(kb.take(), vec![E::Down(Snippet)]);
    }

    #[test]
    fn reset_stops_a_held_schnipsel_and_forgets_modifiers() {
        let mut kb = Kb::new(Bindings::default());
        kb.down(K::KEY_LEFTCTRL);
        kb.down(K::KEY_LEFTMETA);
        kb.down(K::KEY_SPACE);
        assert_eq!(kb.take(), vec![E::Down(Snippet)]);
        // Win+L locks the session while the chord is held
        assert_eq!(kb.logic.reset(), Some(E::Up(Snippet)));
        assert_eq!(kb.logic.reset(), None);
        // after unlocking, Space alone is just a space
        assert_eq!(kb.down(K::KEY_SPACE), Pass);
        assert_eq!(kb.take(), vec![]);
    }

    #[test]
    fn unknown_scancodes_pass() {
        let mut kb = Kb::new(Bindings::default());
        let r = RawKey { vk: 0xFF, scan: 0x55, flags: 0, time: 1, extra: 0 };
        assert_eq!(kb.send(r), Pass);
        let fake_shift = RawKey { vk: vk::LSHIFT as u32, scan: 0x2A, flags: LLKHF_EXTENDED, time: 2, extra: 0 };
        assert_eq!(kb.send(fake_shift), Pass);
    }

    #[test]
    fn the_clock_survives_the_tick_count_wrapping() {
        let mut c = TickClock::default();
        let a = c.at(u32::MAX - 100);
        let b = c.at(50);
        assert_eq!(b - a, 151);
        assert_eq!(c.at(40), b, "a slightly older timestamp does not go back");
        assert_eq!(c.at(60), b + 10);
    }

    #[test]
    fn double_tap_works_through_the_hook() {
        let mut kb = Kb::new(Bindings::default());
        kb.down(K::KEY_LEFTCTRL);
        kb.down(K::KEY_LEFTMETA);
        kb.down(K::KEY_SPACE);
        kb.up(K::KEY_SPACE);
        kb.down(K::KEY_SPACE);
        kb.up(K::KEY_SPACE);
        assert_eq!(kb.take(), vec![E::Down(Snippet), E::Tapped(Snippet), E::Toggle(Memo)]);
    }
}
