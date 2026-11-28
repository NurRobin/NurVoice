//! Recording indicator, drawing and pacing only: a small pill in the app's
//! colours (ink, the one orange, the yellow, the green) with square corners
//! like the app's keys. While recording an orange dot and a level meter whose
//! bars have the shape of the app's level track and player; a memo or
//! gespräch adds its running time. While a dictation is transcribed a yellow
//! dot stands next to three walking dots (no word), and when its text has
//! arrived the pill says PASTED (or COPIED) for a moment. The window that shows it is
//! platform code; both platforms pace it with [`Anim`].
//!
//! There is no frame rate: the pill is drawn again only when what it shows
//! changes (a bar height, a second of the clock, a step of the LEDs).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crate::i18n::tr;

/// Logical size of the pill.
pub const WIDTH: u32 = 132;
pub const HEIGHT: u32 = 36;
/// Distance from the bottom edge of the screen, logical pixels.
pub const MARGIN_BOTTOM: i32 = 56;
/// The level is read this often while recording; the meter moves one bar
/// per reading, so 14 bars show the last 0.84 s. About 16 readings a second
/// is what makes the meter follow speech smoothly; at 4 a second it crawls
/// and jumps. A reading that changes no bar draws nothing. A memo or
/// gespräch whose meter is all silence reads only with its clock, once a
/// second: an hour of quiet costs one wakeup a second, and speech shows
/// within that second.
pub const LEVEL_STEP: Duration = Duration::from_millis(60);
/// One step of the walking dots while transcribing (the app's LED timer).
pub const STEP: Duration = Duration::from_millis(300);
/// How long PASTED or COPIED stays.
pub const DONE_FOR: Duration = Duration::from_millis(700);
/// The transcribing state hides by itself if the result never arrives.
pub const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(60);
pub const BARS: usize = 14;
/// Bars next to the running time of a memo or gespräch.
const CLOCK_BARS: usize = 8;
/// Steps of a bar's height.
const LEVELS: f32 = 24.0;

#[derive(Clone)]
pub enum State {
    Hidden,
    /// `level` is the peak of the last capture buffer as f32 bits (audio::Recording).
    /// `memo`: a toggled recording (memo, gespräch); it shows its running time.
    Recording { level: Arc<AtomicU32>, memo: bool },
    Transcribing,
    /// A dictation's text arrived: pasted into the focused app, or only put
    /// in the clipboard. Hides by itself after [`DONE_FOR`].
    Done { pasted: bool },
}

impl State {
    /// For logs and tests.
    pub fn name(&self) -> &'static str {
        match self {
            State::Hidden => "hidden",
            State::Recording { memo: false, .. } => "recording",
            State::Recording { memo: true, .. } => "memo",
            State::Transcribing => "transcribing",
            State::Done { pasted: true } => "pasted",
            State::Done { pasted: false } => "copied",
        }
    }

    pub fn same(&self, other: &State) -> bool {
        match (self, other) {
            (State::Hidden, State::Hidden) | (State::Transcribing, State::Transcribing) => true,
            (State::Recording { level: a, memo: n }, State::Recording { level: b, memo: m }) => {
                Arc::ptr_eq(a, b) && n == m
            }
            (State::Done { pasted: a }, State::Done { pasted: b }) => a == b,
            _ => false,
        }
    }
}

/// Peak amplitude → 0..1 on a -50..0 dBFS scale.
pub fn meter(peak: f32) -> f32 {
    if peak <= 0.0 {
        return 0.0;
    }
    ((20.0 * peak.log10() + 50.0) / 50.0).clamp(0.0, 1.0)
}

/// "weniger bewegung": the walking LEDs stand (the middle one lit).
static STILL: AtomicBool = AtomicBool::new(false);

pub fn set_still(still: bool) {
    STILL.store(still, Ordering::Relaxed);
}

/// What one picture of the pill shows; two equal frames look the same.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub look: Look,
    /// bar heights in steps of 1/24, oldest first
    pub bars: [u8; BARS],
    /// running time of a memo or gespräch
    pub secs: u32,
    /// the lit dot while transcribing (0..3)
    pub step: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    Recording,
    Memo,
    Transcribing,
    Pasted,
    Copied,
}

/// The pill's state over time: the level history, the clock, the walking
/// LEDs, and when it next has to look again. The overlay thread sleeps on its
/// channel for [`Anim::wait`] and draws [`Anim::frame`] when that returns one.
pub struct Anim {
    pub state: State,
    levels: [u8; BARS],
    /// start of the recording (its clock) or of the state
    since: Instant,
    next_level: Instant,
    drawn: Option<Frame>,
}

impl Anim {
    pub fn new(state: State, now: Instant) -> Self {
        Self { state, levels: [0; BARS], since: now, next_level: now, drawn: None }
    }

    /// A new state from the control loop. Another recording keeps the clock
    /// (a tapped dictation that becomes a memo); leaving the recording clears
    /// the meter. Hidden does not cut PASTED short: it stays its moment.
    pub fn set(&mut self, next: State, now: Instant) {
        if matches!(next, State::Hidden) && matches!(self.state, State::Done { .. }) {
            return;
        }
        if !matches!((&self.state, &next), (State::Recording { .. }, State::Recording { .. })) {
            self.since = now;
            self.next_level = now;
        }
        if !matches!(next, State::Recording { .. }) {
            self.levels = [0; BARS];
        }
        self.state = next;
    }

    /// Whether the pill should go: Hidden, PASTED over, or no result in time.
    pub fn over(&self, now: Instant) -> bool {
        let lasted = now.saturating_duration_since(self.since);
        match self.state {
            State::Hidden => true,
            State::Done { .. } => lasted >= DONE_FOR,
            State::Transcribing => lasted > TRANSCRIBE_TIMEOUT,
            State::Recording { .. } => false,
        }
    }

    /// Reads the level when it is due and returns the frame to draw, or None
    /// when the pill already shows exactly this.
    pub fn frame(&mut self, now: Instant) -> Option<Frame> {
        if let State::Recording { level, .. } = &self.state
            && now >= self.next_level
        {
            self.levels.rotate_left(1);
            self.levels[BARS - 1] = (meter(f32::from_bits(level.load(Ordering::Relaxed))) * LEVELS).round() as u8;
            // one bar per reading; a late wake does not catch up
            self.next_level = (self.next_level + LEVEL_STEP).max(now + LEVEL_STEP / 2);
            if matches!(self.state, State::Recording { memo: true, .. }) && self.levels.iter().all(|&l| l == 0) {
                // silence: the next reading comes with the clock's next second
                let lasted = now.saturating_duration_since(self.since).as_millis() as u64;
                self.next_level = self.since + Duration::from_millis((lasted / 1000 + 1) * 1000);
            }
        }
        let lasted = now.saturating_duration_since(self.since);
        let look = match self.state {
            State::Recording { memo: false, .. } | State::Hidden => Look::Recording,
            State::Recording { memo: true, .. } => Look::Memo,
            State::Transcribing => Look::Transcribing,
            State::Done { pasted: true } => Look::Pasted,
            State::Done { pasted: false } => Look::Copied,
        };
        let f = Frame {
            look,
            bars: if matches!(look, Look::Recording | Look::Memo) { self.levels } else { [0; BARS] },
            secs: if look == Look::Memo { lasted.as_secs() as u32 } else { 0 },
            step: match look {
                Look::Transcribing if STILL.load(Ordering::Relaxed) => 1,
                Look::Transcribing => (lasted.as_millis() / STEP.as_millis() % 3) as u8,
                _ => 0,
            },
        };
        if self.drawn.as_ref() == Some(&f) {
            return None;
        }
        self.drawn = Some(f.clone());
        Some(f)
    }

    /// The pill was drawn on a new surface: the next frame is drawn anyway.
    pub fn redraw(&mut self) {
        self.drawn = None;
    }

    /// How long the overlay thread may sleep before something can change.
    pub fn wait(&self, now: Instant) -> Duration {
        let lasted = now.saturating_duration_since(self.since);
        let to_next = |every: Duration| every - Duration::from_nanos((lasted.as_nanos() % every.as_nanos()) as u64);
        match self.state {
            State::Recording { memo, .. } => {
                let level = self.next_level.saturating_duration_since(now);
                if memo { level.min(to_next(Duration::from_secs(1))) } else { level }
            }
            State::Transcribing if STILL.load(Ordering::Relaxed) => TRANSCRIBE_TIMEOUT.saturating_sub(lasted) + Duration::from_millis(1),
            State::Transcribing => to_next(STEP).min(TRANSCRIBE_TIMEOUT.saturating_sub(lasted) + Duration::from_millis(1)),
            State::Done { .. } => DONE_FOR.saturating_sub(lasted),
            State::Hidden => Duration::ZERO,
        }
    }
}

#[derive(Clone, Copy)]
struct Rgba(f32, f32, f32, f32);

/// The app's colours (T in the UI): ink #121212, signal #ff5500, gelb
/// #ffc300, gruen #00a35c, the dark mode's ink #ededea for bars and text.
const BG: Rgba = Rgba(0.071, 0.071, 0.071, 0.94);
const RED: Rgba = Rgba(1.0, 0.333, 0.0, 1.0);
const AMBER: Rgba = Rgba(1.0, 0.765, 0.0, 1.0);
const GREEN: Rgba = Rgba(0.0, 0.639, 0.361, 1.0);
const INK: Rgba = Rgba(0.929, 0.929, 0.918, 0.95);
const BAR_IDLE: Rgba = Rgba(0.929, 0.929, 0.918, 0.28);
/// Corner radius in logical pixels, like the app's keys and cards.
const CORNER: f32 = 3.0;
/// The bars: 4 px wide, 2 px apart, 1 px corners, at least 2 px high,
/// centred on the middle line (the app's level track and player).
pub const BAR_W: f32 = 4.0;
pub const BAR_GAP: f32 = 2.0;
const BARS_X: f32 = 34.0;
const BAR_MAX: f32 = 22.0;

/// Signed distance to a rounded rectangle centred at (cx, cy).
fn sd_round_rect(px: f32, py: f32, cx: f32, cy: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hw - r);
    let qy = (py - cy).abs() - (hh - r);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    outside + qx.max(qy).min(0.0) - r
}

fn cover(d: f32) -> f32 {
    (0.5 - d).clamp(0.0, 1.0)
}

/// Premultiplied source-over into an ARGB8888 (little endian: B G R A) pixel.
fn blend(px: &mut [u8], c: Rgba, a: f32) {
    let a = c.3 * a;
    if a <= 0.0 {
        return;
    }
    let inv = 1.0 - a;
    for (i, v) in [c.2, c.1, c.0].into_iter().enumerate() {
        px[i] = (v * a * 255.0 + px[i] as f32 * inv).round() as u8;
    }
    px[3] = (a * 255.0 + px[3] as f32 * inv).round() as u8;
}

/// A 5×7 dot matrix in the manner of the app's Doto: rows top to bottom, bit
/// 4 the left column. Narrow signs say their width.
fn glyph(c: char) -> Option<(u8, [u8; 7])> {
    let g = |r: [u8; 7]| Some((5, r));
    match c {
        'A' => g([0x0e, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11]),
        'B' => g([0x1e, 0x11, 0x11, 0x1e, 0x11, 0x11, 0x1e]),
        'C' => g([0x0e, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0e]),
        'D' => g([0x1e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1e]),
        'E' => g([0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x1f]),
        'F' => g([0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x10]),
        'G' => g([0x0e, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0f]),
        'H' => g([0x11, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11]),
        'I' => g([0x0e, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0e]),
        'J' => g([0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0c]),
        'K' => g([0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11]),
        'L' => g([0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1f]),
        'M' => g([0x11, 0x1b, 0x15, 0x15, 0x11, 0x11, 0x11]),
        'N' => g([0x11, 0x11, 0x19, 0x15, 0x13, 0x11, 0x11]),
        'O' => g([0x0e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e]),
        'P' => g([0x1e, 0x11, 0x11, 0x1e, 0x10, 0x10, 0x10]),
        'Q' => g([0x0e, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0d]),
        'R' => g([0x1e, 0x11, 0x11, 0x1e, 0x14, 0x12, 0x11]),
        'S' => g([0x0f, 0x10, 0x10, 0x0e, 0x01, 0x01, 0x1e]),
        'T' => g([0x1f, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04]),
        'U' => g([0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e]),
        'V' => g([0x11, 0x11, 0x11, 0x11, 0x11, 0x0a, 0x04]),
        'W' => g([0x11, 0x11, 0x11, 0x15, 0x15, 0x15, 0x0a]),
        'X' => g([0x11, 0x11, 0x0a, 0x04, 0x0a, 0x11, 0x11]),
        'Y' => g([0x11, 0x11, 0x11, 0x0a, 0x04, 0x04, 0x04]),
        'Z' => g([0x1f, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1f]),
        'Ä' => g([0x0a, 0x00, 0x0e, 0x11, 0x1f, 0x11, 0x11]),
        'Ö' => g([0x0a, 0x00, 0x0e, 0x11, 0x11, 0x11, 0x0e]),
        'Ü' => g([0x0a, 0x00, 0x11, 0x11, 0x11, 0x11, 0x0e]),
        '0' => g([0x0e, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0e]),
        '1' => g([0x04, 0x0c, 0x04, 0x04, 0x04, 0x04, 0x0e]),
        '2' => g([0x0e, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1f]),
        '3' => g([0x1f, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0e]),
        '4' => g([0x02, 0x06, 0x0a, 0x12, 0x1f, 0x02, 0x02]),
        '5' => g([0x1f, 0x10, 0x1e, 0x01, 0x01, 0x11, 0x0e]),
        '6' => g([0x06, 0x08, 0x10, 0x1e, 0x11, 0x11, 0x0e]),
        '7' => g([0x1f, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08]),
        '8' => g([0x0e, 0x11, 0x11, 0x0e, 0x11, 0x11, 0x0e]),
        '9' => g([0x0e, 0x11, 0x11, 0x0f, 0x01, 0x02, 0x0c]),
        ':' => Some((1, [0, 0, 1, 0, 1, 0, 0])),
        '.' => Some((1, [0, 0, 0, 0, 0, 0, 1])),
        ' ' => Some((3, [0; 7])),
        _ => None,
    }
}

/// Width of `text` in dot columns: glyphs one column apart.
fn columns(text: &str) -> u32 {
    let w: u32 = text.chars().filter_map(glyph).map(|(w, _)| w as u32 + 1).sum();
    w.saturating_sub(1)
}

/// Upper case, and only the signs the dot matrix has.
pub fn drawable(text: &str) -> String {
    text.to_uppercase().chars().filter(|c| glyph(*c).is_some()).collect()
}

/// Dots of `text` with their left edge at `x` and vertical centre `cy`,
/// `pitch` pixels apart, into a list of dot centres.
fn dots(text: &str, x: f32, cy: f32, pitch: f32, out: &mut Vec<(f32, f32)>) {
    let mut col = 0u32;
    let top = cy - 3.0 * pitch;
    for (w, rows) in text.chars().filter_map(glyph) {
        for (r, bits) in rows.iter().enumerate() {
            for c in 0..w {
                if bits & (1 << (w - 1 - c)) != 0 {
                    out.push((x + (col + c as u32) as f32 * pitch + pitch / 2.0, top + r as f32 * pitch));
                }
            }
        }
        col += w as u32 + 1;
    }
}

/// The word a frame shows, untranslated (the test checks every language).
#[cfg(test)]
fn msgid(look: Look) -> Option<&'static str> {
    match look {
        Look::Pasted => Some("PASTED"),
        Look::Copied => Some("COPIED"),
        Look::Recording | Look::Memo | Look::Transcribing => None,
    }
}

/// The word a frame shows, in the daemon's language. Transcribing has none:
/// the walking dots say it.
fn word(look: Look) -> Option<String> {
    let w = match look {
        Look::Pasted => tr("PASTED"),
        Look::Copied => tr("COPIED"),
        Look::Recording | Look::Memo | Look::Transcribing => return None,
    };
    Some(drawable(w))
}

/// Draws one frame into premultiplied BGRA. Coordinates are in buffer pixels;
/// `scale` is buffer pixels per logical pixel (w = WIDTH * scale).
pub fn paint(canvas: &mut [u8], w: u32, h: u32, scale: f32, f: &Frame) {
    canvas.fill(0);
    let s = scale;
    let (wf, hf) = (w as f32, h as f32);
    let cy = hf / 2.0;
    // the round dot on the left; while transcribing three more walk in the
    // middle, the lit one trailed by the one before it
    let mut leds: Vec<(f32, f32, Rgba)> = match f.look {
        Look::Recording | Look::Memo => vec![(18.0 * s, 5.0 * s, RED)],
        Look::Pasted | Look::Copied => vec![(18.0 * s, 5.0 * s, GREEN)],
        Look::Transcribing => vec![(18.0 * s, 5.0 * s, AMBER)],
    };
    if f.look == Look::Transcribing {
        leds.extend((0..3u8).map(|k| {
            let a = match (f.step + 3 - k) % 3 {
                0 => INK.3,
                1 => 0.5,
                _ => 0.22,
            };
            ((61.0 + 18.0 * k as f32) * s, 3.5 * s, Rgba(INK.0, INK.1, INK.2, a))
        }));
    }
    let bars = match f.look {
        Look::Recording => BARS,
        Look::Memo => CLOCK_BARS,
        _ => 0,
    };
    let (bar_w, pitch_x) = (BAR_W * s, (BAR_W + BAR_GAP) * s);
    for y in 0..h {
        let py = y as f32 + 0.5;
        for x in 0..w {
            let px = x as f32 + 0.5;
            let i = ((y * w + x) * 4) as usize;
            let p = &mut canvas[i..i + 4];
            let bg = cover(sd_round_rect(px, py, wf / 2.0, cy, wf / 2.0 - s, hf / 2.0 - s, CORNER * s));
            if bg <= 0.0 {
                continue;
            }
            blend(p, BG, bg);
            for &(lx, r, c) in &leds {
                let d = ((px - lx).powi(2) + (py - cy).powi(2)).sqrt() - r;
                blend(p, c, cover(d));
            }
            let rel = px - BARS_X * s;
            if bars == 0 || rel < 0.0 {
                continue;
            }
            let k = (rel / pitch_x) as usize;
            if k >= bars {
                continue;
            }
            // the newest bars; a memo shows fewer of them
            let lv = f.bars[BARS - bars + k] as f32 / LEVELS;
            let bh = (2.0 * s).max(lv * BAR_MAX * s);
            let bx = BARS_X * s + k as f32 * pitch_x + bar_w / 2.0;
            let d = sd_round_rect(px, py, bx, cy, bar_w / 2.0, bh / 2.0, s);
            blend(p, if lv > 0.02 { INK } else { BAR_IDLE }, cover(d));
        }
    }
    // text as round dots: the running time, or the word
    let mut ds = Vec::new();
    let pitch;
    if f.look == Look::Memo {
        let t = format!("{}:{:02}", f.secs / 60, f.secs % 60);
        pitch = 1.5 * s;
        dots(&t, wf - 10.0 * s - columns(&t) as f32 * pitch, cy, pitch, &mut ds);
    } else if let Some(t) = word(f.look) {
        let x0 = 34.0 * s;
        let room = wf - x0 - 8.0 * s;
        // a long word (TRANSCRIBING …) gets smaller dots
        pitch = (1.5 * s).min(room / columns(&t).max(1) as f32);
        dots(&t, x0, cy, pitch, &mut ds);
    } else {
        return;
    }
    // nearly touching: readable at 100 % scale, still dots at 200 %
    let r = pitch * 0.47;
    for (dx, dy) in ds {
        let (x0, x1) = ((dx - r - 1.0).floor().max(0.0) as u32, ((dx + r + 1.0).ceil() as u32).min(w));
        let (y0, y1) = ((dy - r - 1.0).floor().max(0.0) as u32, ((dy + r + 1.0).ceil() as u32).min(h));
        for y in y0..y1 {
            for x in x0..x1 {
                let d = ((x as f32 + 0.5 - dx).powi(2) + (y as f32 + 0.5 - dy).powi(2)).sqrt() - r;
                let i = ((y * w + x) * 4) as usize;
                blend(&mut canvas[i..i + 4], INK, cover(d));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(look: Look) -> Frame {
        Frame { look, bars: [12; BARS], secs: 0, step: 0 }
    }

    fn painted(f: &Frame) -> (Vec<u8>, u32, u32) {
        const SCALE: u32 = 2;
        let (w, h) = (WIDTH * SCALE, HEIGHT * SCALE);
        let mut c = vec![0u8; (w * h * 4) as usize];
        paint(&mut c, w, h, SCALE as f32, f);
        (c, w, h)
    }

    #[test]
    fn meter_maps_dbfs() {
        assert_eq!(meter(0.0), 0.0);
        assert!((meter(1.0) - 1.0).abs() < 1e-6);
        assert!((meter(0.1) - 0.6).abs() < 1e-3); // -20 dBFS
        assert_eq!(meter(1e-4), 0.0); // -80 dBFS
    }

    #[test]
    fn paints_inside_the_pill_only() {
        let (c, w, h) = painted(&frame(Look::Recording));
        assert_eq!(&c[0..4], &[0, 0, 0, 0], "corner stays transparent");
        let mid = (((h / 2) * w + 18 * 2) * 4) as usize;
        assert!(c[mid + 2] > 200 && c[mid + 3] == 255, "orange dot in the middle-left");
    }

    #[test]
    fn square_corners_in_the_apps_colours() {
        let (c, w, h) = painted(&frame(Look::Transcribing));
        let px = |x: u32, y: u32| &c[((y * w + x) * 4) as usize..((y * w + x) * 4 + 4) as usize];
        // 3 px in from both edges of the corner is inside a 3 px radius, outside a round end
        assert!(px(8, 6)[3] > 200, "corner filled: {:?}", px(8, 6));
        let bg = px(w / 2, 6);
        assert!(bg[0].abs_diff(bg[2]) <= 1, "neutral background: {bg:?}");
        // the dot is the app's yellow: red full, blue none
        let led = px(36, h / 2);
        assert!(led[2] > 240 && led[0] < 20, "yellow dot: {led:?}");
        // the lit one of the walking dots is bright, the others dim
        let (lit, dim) = (px(2 * 61, h / 2)[1], px(2 * 79, h / 2)[1]);
        assert!(lit > 200 && dim < 100, "walking dots: lit {lit}, dim {dim}");
        // pasted: a green dot
        let (c, w, h) = painted(&frame(Look::Pasted));
        let dot = &c[(((h / 2) * w + 36) * 4) as usize..][..4];
        assert!(dot[1] > 150 && dot[2] < 20, "green dot: {dot:?}");
    }

    #[test]
    fn every_word_fits_the_pill() {
        for lang in 0..crate::i18n::CATALOGS.len() {
            for look in [Look::Pasted, Look::Copied] {
                let t = drawable(crate::i18n::translate(lang, msgid(look).unwrap()));
                assert!(!t.is_empty() && t.chars().count() == columns_of_signs(&t), "{lang}: {t}");
                assert!(lang == 0 || !t.is_ascii() || t != msgid(look).unwrap(), "{t} not translated");
                // at least 1.25 px dots from x 34 to 8 px before the edge
                assert!(columns(&t) as f32 * 1.25 <= (WIDTH - 42) as f32, "{lang}: {t} is too long");
            }
        }
        assert_eq!(drawable("eingefügt"), "EINGEFÜGT");
        assert_eq!(columns("0:42"), 5 + 1 + 1 + 1 + 5 + 1 + 5);
    }

    fn columns_of_signs(t: &str) -> usize {
        t.chars().filter(|c| glyph(*c).is_some()).count()
    }

    #[test]
    fn the_clock_and_the_word_are_drawn() {
        let lit = |c: &[u8], w: u32, x0: u32, x1: u32| {
            (0..HEIGHT * 2).flat_map(|y| (x0..x1).map(move |x| (y * w + x) as usize)).filter(|&i| c[i * 4 + 1] > 150).count()
        };
        let (c, w, _) = painted(&Frame { look: Look::Memo, bars: [0; BARS], secs: 83, step: 0 });
        assert!(lit(&c, w, 2 * 90, 2 * 124) > 40, "running time on the right");
        let (c, w, _) = painted(&frame(Look::Pasted));
        assert!(lit(&c, w, 2 * 34, 2 * 124) > 60, "word after the dot");
        let (c, w, _) = painted(&frame(Look::Transcribing));
        assert!(lit(&c, w, 2 * 104, 2 * 124) == 0, "no word while transcribing");
    }

    #[test]
    fn draws_only_what_changed() {
        let t0 = Instant::now();
        let level = Arc::new(AtomicU32::new(0));
        let mut a = Anim::new(State::Recording { level: level.clone(), memo: true }, t0);
        let f = a.frame(t0).expect("first frame");
        assert_eq!((f.look, f.secs), (Look::Memo, 0));
        // silence: the level is read with the clock only, once a second
        assert_eq!(a.wait(t0), Duration::from_secs(1));
        assert!(a.frame(t0 + LEVEL_STEP).is_none(), "nothing read, nothing drawn");
        let f = a.frame(t0 + Duration::from_secs(1)).expect("the clock moved");
        assert_eq!((f.secs, f.bars), (1, [0; BARS]));
        assert_eq!(a.wait(t0 + Duration::from_secs(1)), Duration::from_secs(1));
        // a sound moves a bar, and the meter is read often again
        level.store(0.5f32.to_bits(), Ordering::Relaxed);
        let f = a.frame(t0 + Duration::from_secs(2)).expect("level changed");
        assert!(f.bars[BARS - 1] > 0);
        assert_eq!(a.wait(t0 + Duration::from_secs(2)), LEVEL_STEP);
        // the clock ticks on the second; the wait ends there at the latest
        assert!(a.wait(t0 + Duration::from_millis(900)) <= Duration::from_millis(100));
        level.store(0, Ordering::Relaxed);
        let (mut n, mut wakes) = (0, 0);
        let mut now = t0 + Duration::from_secs(2);
        while now < t0 + Duration::from_secs(12) {
            now += a.wait(now);
            wakes += 1;
            n += a.frame(now).is_some() as u32;
        }
        // 14 bars to clear in 0.84 s, then the clock alone, once a second:
        // not the 160 wakeups of reading every step for 10 s
        assert!(wakes <= 14 + 11, "{wakes} wakeups");
        assert!((14..=wakes).contains(&n), "{n} frames");
        a.redraw();
        assert!(a.frame(now).is_some(), "a new surface draws again");
    }

    #[test]
    fn meter_moves_about_16_times_a_second_while_speech_plays() {
        let t0 = Instant::now();
        let level = Arc::new(AtomicU32::new(0));
        for memo in [false, true] {
            let mut a = Anim::new(State::Recording { level: level.clone(), memo }, t0);
            let (mut now, mut frames, mut k) = (t0, 0, 0u32);
            while now < t0 + Duration::from_secs(2) {
                // speech: a level that changes from one capture buffer to the next
                level.store((0.05 + 0.9 * ((k * 7) % 11) as f32 / 10.0).to_bits(), Ordering::Relaxed);
                k += 1;
                frames += a.frame(now).is_some() as u32;
                now += a.wait(now);
            }
            // at 4 readings a second (250 ms) the meter crawls and jumps
            assert!(frames >= 2 * 14, "memo {memo}: {frames} frames in 2 s");
        }
    }

    #[test]
    fn meter_scrolls_while_recording_and_clears_afterwards() {
        let t0 = Instant::now();
        let level = Arc::new(AtomicU32::new(1.0f32.to_bits()));
        let mut a = Anim::new(State::Recording { level: level.clone(), memo: false }, t0);
        assert_eq!(a.frame(t0).unwrap().bars[BARS - 1], 24);
        level.store(0.0f32.to_bits(), Ordering::Relaxed);
        let f = a.frame(t0 + LEVEL_STEP).unwrap();
        assert_eq!((f.bars[BARS - 2], f.bars[BARS - 1]), (24, 0));
        a.set(State::Transcribing, t0 + Duration::from_secs(5));
        let f = a.frame(t0 + Duration::from_secs(5)).unwrap();
        assert_eq!(f.bars, [0; BARS], "no meter while transcribing");
        assert_eq!(f.step, 0);
        assert_eq!(a.frame(t0 + Duration::from_secs(5) + STEP).unwrap().step, 1, "the dots walk");
        assert!(a.frame(t0 + Duration::from_secs(5) + STEP + STEP / 2).is_none());
        assert!(!a.over(t0 + Duration::from_secs(5) + TRANSCRIBE_TIMEOUT));
        assert!(a.over(t0 + Duration::from_secs(6) + TRANSCRIBE_TIMEOUT));
    }

    #[test]
    fn pasted_stays_its_moment() {
        let t0 = Instant::now();
        let mut a = Anim::new(State::Transcribing, t0);
        a.set(State::Done { pasted: true }, t0 + Duration::from_secs(1));
        a.set(State::Hidden, t0 + Duration::from_secs(1));
        assert_eq!(a.frame(t0 + Duration::from_secs(1)).unwrap().look, Look::Pasted);
        assert!(!a.over(t0 + Duration::from_millis(1600)));
        assert_eq!(a.wait(t0 + Duration::from_millis(1600)), Duration::from_millis(100));
        assert!(a.over(t0 + Duration::from_millis(1700)));
        // a new dictation does not wait for it
        a.set(State::Recording { level: Default::default(), memo: false }, t0 + Duration::from_millis(1200));
        assert!(!a.over(t0 + Duration::from_secs(3)));
    }

    #[test]
    fn a_memo_after_a_schnipsel_keeps_the_clock() {
        let t0 = Instant::now();
        let mut a = Anim::new(State::Recording { level: Default::default(), memo: false }, t0);
        a.frame(t0);
        a.set(State::Recording { level: Default::default(), memo: true }, t0 + Duration::from_secs(2));
        assert_eq!(a.frame(t0 + Duration::from_secs(3)).unwrap().secs, 3);
    }
}
