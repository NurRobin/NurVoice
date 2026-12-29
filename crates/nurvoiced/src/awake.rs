//! When a recording keeps the screen on and the computer awake.
//!
//! It does so while somebody speaks, pauses included. A hands-free recording
//! that was forgotten must not keep the computer up all night: after
//! [`QUIET`] without a sound the lock goes, and it comes back with the next
//! one. A room that is never quiet (music, a fan) ends at [`LONGEST`]. The
//! recording itself goes on in both cases.

use std::time::{Duration, Instant};

/// Longer than any pause for thought, and with the desktop's own delay on top
/// (ten minutes are common) the screen stays on for about twenty.
const QUIET: Duration = Duration::from_secs(10 * 60);
/// Longer than any meeting.
const LONGEST: Duration = Duration::from_secs(4 * 60 * 60);
/// How often a running recording is asked for its loudest sound.
const LOOK: Duration = Duration::from_secs(30);
/// Peaks above -35 dBFS are somebody. Measured on 40 recordings: speech
/// peaks between -5 and -30 dBFS each second, a quiet room mostly below -45.
const SOUND: f32 = 0.018;

#[derive(Default)]
pub struct Awake {
    /// start of the recording and its last sound
    running: Option<(Instant, Instant)>,
}

impl Awake {
    /// `loudest`: the highest peak since the last call; None: nothing records.
    /// Whether the computer has to stay awake, and when to ask again.
    pub fn look(&mut self, now: Instant, loudest: Option<f32>) -> (bool, Option<Instant>) {
        let Some(loudest) = loudest else {
            self.running = None;
            return (false, None);
        };
        let (start, sound) = self.running.get_or_insert((now, now));
        if now - *start >= LONGEST {
            return (false, None);
        }
        if loudest >= SOUND {
            *sound = now;
        }
        (now - *sound < QUIET, Some(now + LOOK))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: Duration = Duration::from_secs(60);

    #[test]
    fn only_a_running_recording_keeps_the_computer_awake() {
        let (mut a, t) = (Awake::default(), Instant::now());
        assert_eq!(a.look(t, None), (false, None), "idle: nothing held, nothing to wake for");
        assert_eq!(a.look(t, Some(0.0)), (true, Some(t + LOOK)), "from the first moment, before a word");
        assert_eq!(a.look(t + MIN, None), (false, None));
    }

    #[test]
    fn a_forgotten_recording_lets_go_and_the_next_word_takes_hold_again() {
        let (mut a, t) = (Awake::default(), Instant::now());
        a.look(t, Some(0.3));
        assert!(a.look(t + 9 * MIN, Some(0.005)).0, "a long pause");
        let (held, next) = a.look(t + 10 * MIN, Some(0.005));
        assert!(!held && next.is_some());
        assert!(a.look(t + 60 * MIN, Some(0.1)).0);
        assert!(a.look(t + 69 * MIN, Some(0.0)).0, "counts from the last sound");
    }

    #[test]
    fn a_loud_room_ends_at_the_longest_and_a_new_recording_starts_over() {
        let (mut a, t) = (Awake::default(), Instant::now());
        for m in 0..240 {
            assert!(a.look(t + m * MIN, Some(0.5)).0, "minute {m}");
        }
        assert_eq!(a.look(t + LONGEST, Some(0.5)), (false, None));
        a.look(t + LONGEST, None);
        assert!(a.look(t + LONGEST + MIN, Some(0.5)).0);
    }
}
