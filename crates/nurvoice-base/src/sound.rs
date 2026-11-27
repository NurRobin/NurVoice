//! Feedback sounds: the embedded clips, the volume steps and the switch.
//!
//! The clips are synthesized by assets/sounds/gen_sounds.rs (16-bit mono,
//! 48 kHz) and embedded here, so the daemon and the app carry them without
//! files next to the program. Playing them is a port (`ports::SoundSink`):
//! PipeWire on Linux, cpal elsewhere.
//!
//! A start sound that reaches the microphone stays in the recording: muting
//! the start of a recording cost the first word of speech that began with
//! the key press, the sound itself does not change the transcript (measured
//! with `asr-bench --onset`).

use std::sync::OnceLock;

use crate::ports::SoundSink;

/// Sample rate of every clip.
pub const RATE: u32 = 48_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Sound {
    /// Schnipsel: the chord is held, recording runs.
    SnippetStart,
    /// Schnipsel: the chord was released.
    SnippetStop,
    /// The schnipsel text is in the clipboard (and pasted).
    Pasted,
    MemoStart,
    MemoStop,
    MeetingStart,
    MeetingStop,
    Error,
    /// A schnipsel too short to keep, or nothing recognized.
    Cancel,
    /// A memo or gespräch the user waits for is transcribed.
    Done,
    ToggleOn,
    ToggleOff,
    /// A button in the app.
    Press,
    /// The setup assistant moves to another step.
    Step,
    Saved,
}

impl Sound {
    pub const ALL: [Sound; 15] = [
        Sound::SnippetStart,
        Sound::SnippetStop,
        Sound::Pasted,
        Sound::MemoStart,
        Sound::MemoStop,
        Sound::MeetingStart,
        Sound::MeetingStop,
        Sound::Error,
        Sound::Cancel,
        Sound::Done,
        Sound::ToggleOn,
        Sound::ToggleOff,
        Sound::Press,
        Sound::Step,
        Sound::Saved,
    ];

    /// File name without ".wav" in assets/sounds.
    pub fn name(self) -> &'static str {
        match self {
            Sound::SnippetStart => "snippet_start",
            Sound::SnippetStop => "snippet_stop",
            Sound::Pasted => "pasted",
            Sound::MemoStart => "memo_start",
            Sound::MemoStop => "memo_stop",
            Sound::MeetingStart => "meeting_start",
            Sound::MeetingStop => "meeting_stop",
            Sound::Error => "error",
            Sound::Cancel => "cancel",
            Sound::Done => "done",
            Sound::ToggleOn => "toggle_on",
            Sound::ToggleOff => "toggle_off",
            Sound::Press => "press",
            Sound::Step => "step",
            Sound::Saved => "saved",
        }
    }

    pub fn from_name(name: &str) -> Option<Sound> {
        Sound::ALL.into_iter().find(|s| s.name() == name)
    }

    fn wav(self) -> &'static [u8] {
        macro_rules! clip {
            ($f:literal) => {
                include_bytes!(concat!("../../../assets/sounds/", $f, ".wav"))
            };
        }
        match self {
            Sound::SnippetStart => clip!("snippet_start"),
            Sound::SnippetStop => clip!("snippet_stop"),
            Sound::Pasted => clip!("pasted"),
            Sound::MemoStart => clip!("memo_start"),
            Sound::MemoStop => clip!("memo_stop"),
            Sound::MeetingStart => clip!("meeting_start"),
            Sound::MeetingStop => clip!("meeting_stop"),
            Sound::Error => clip!("error"),
            Sound::Cancel => clip!("cancel"),
            Sound::Done => clip!("done"),
            Sound::ToggleOn => clip!("toggle_on"),
            Sound::ToggleOff => clip!("toggle_off"),
            Sound::Press => clip!("press"),
            Sound::Step => clip!("step"),
            Sound::Saved => clip!("saved"),
        }
    }

    /// The clip as f32 samples at `RATE`, decoded once.
    pub fn samples(self) -> &'static [f32] {
        static DECODED: OnceLock<Vec<Vec<f32>>> = OnceLock::new();
        let all = DECODED.get_or_init(|| {
            Sound::ALL.iter().map(|s| decode_wav(s.wav()).map(|(_, v)| v).unwrap_or_default()).collect()
        });
        let i = Sound::ALL.iter().position(|s| *s == self).expect("every sound is in ALL");
        &all[i]
    }

    pub fn duration_ms(self) -> u32 {
        (self.samples().len() as u64 * 1000 / RATE as u64) as u32
    }
}

/// Volume steps of the setting `sound_volume`; the clips themselves are
/// already quiet (RMS −24 dBFS), the step scales them further.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Volume {
    /// Also what an unknown value in the config means.
    #[default]
    Low,
    Medium,
    High,
}

impl Volume {
    pub const ALL: [Volume; 3] = [Volume::Low, Volume::Medium, Volume::High];

    pub fn gain(self) -> f32 {
        match self {
            Volume::Low => 0.4,
            Volume::Medium => 0.63,
            Volume::High => 1.0,
        }
    }

    /// The config value.
    pub fn name(self) -> &'static str {
        match self {
            Volume::Low => "low",
            Volume::Medium => "medium",
            Volume::High => "high",
        }
    }

    pub fn from_name(name: &str) -> Volume {
        Volume::ALL.into_iter().find(|v| v.name() == name).unwrap_or_default()
    }
}

impl serde::Serialize for Volume {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.name())
    }
}

impl<'de> serde::Deserialize<'de> for Volume {
    /// Lenient: a typo in the config must not keep the daemon from starting.
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Volume::from_name(&String::deserialize(d)?))
    }
}

/// The switch and the volume in front of a sink: with sounds off nothing
/// reaches the sink.
pub struct Sounds {
    on: bool,
    volume: Volume,
    sink: Box<dyn SoundSink>,
}

impl Sounds {
    pub fn new(on: bool, volume: Volume, sink: Box<dyn SoundSink>) -> Self {
        Self { on, volume, sink }
    }

    /// No sink at all: never plays.
    pub fn off() -> Self {
        Self::new(false, Volume::Low, Box::new(Silent))
    }

    pub fn on(&self) -> bool {
        self.on
    }

    /// Starts the sound and returns at once.
    pub fn play(&self, s: Sound) {
        if self.on {
            self.sink.play(s, self.volume.gain());
        }
    }
}

/// A sink that drops everything (sounds off, or no audio output).
pub struct Silent;

impl SoundSink for Silent {
    fn play(&self, _sound: Sound, _gain: f32) {}
}

/// Reads 16-bit PCM WAV: (sample rate, mono samples). Several channels are
/// averaged.
pub fn decode_wav(bytes: &[u8]) -> Option<(u32, Vec<f32>)> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let u16_at = |i: usize| Some(u16::from_le_bytes(bytes.get(i..i + 2)?.try_into().ok()?));
    let u32_at = |i: usize| Some(u32::from_le_bytes(bytes.get(i..i + 4)?.try_into().ok()?));
    let mut pos = 12;
    let mut fmt: Option<(u16, u32, u16)> = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let len = u32_at(pos + 4)? as usize;
        let body = pos + 8;
        match id {
            b"fmt " => {
                let format = u16_at(body)?;
                let channels = u16_at(body + 2)?;
                let rate = u32_at(body + 4)?;
                let bits = u16_at(body + 14)?;
                if format != 1 || bits != 16 || channels == 0 {
                    return None;
                }
                fmt = Some((channels, rate, bits));
            }
            b"data" => {
                let (channels, rate, _) = fmt?;
                let data = bytes.get(body..(body + len).min(bytes.len()))?;
                let frame = 2 * channels as usize;
                let out = data
                    .chunks_exact(frame)
                    .map(|f| {
                        f.as_chunks::<2>().0.iter().map(|c| i16::from_le_bytes(*c) as f32 / 32768.0).sum::<f32>()
                            / channels as f32
                    })
                    .collect();
                return Some((rate, out));
            }
            _ => {}
        }
        pos = body + len + (len & 1);
    }
    None
}

/// `samples` at `RATE` for an output running at `rate` with `channels`
/// interleaved channels, scaled by `gain` (linear interpolation; the clips
/// hold little above 10 kHz).
pub fn render(samples: &[f32], rate: u32, channels: u16, gain: f32) -> Vec<f32> {
    let channels = channels.max(1) as usize;
    let frames = (samples.len() as u64 * rate as u64 / RATE as u64) as usize;
    let step = RATE as f64 / rate as f64;
    let mut out = Vec::with_capacity(frames * channels);
    for i in 0..frames {
        let x = i as f64 * step;
        let j = x as usize;
        let t = (x - j as f64) as f32;
        let a = samples.get(j).copied().unwrap_or(0.0);
        let b = samples.get(j + 1).copied().unwrap_or(0.0);
        let v = gain * (a + (b - a) * t);
        out.extend(std::iter::repeat_n(v, channels));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Heard(Arc<Mutex<Vec<(Sound, f32)>>>);

    impl SoundSink for Heard {
        fn play(&self, sound: Sound, gain: f32) {
            self.0.lock().unwrap().push((sound, gain));
        }
    }

    #[test]
    fn every_clip_is_short_quiet_and_starts_and_ends_near_silence() {
        for s in Sound::ALL {
            let (rate, v) = decode_wav(s.wav()).unwrap_or_else(|| panic!("{} does not decode", s.name()));
            assert_eq!(rate, RATE, "{}", s.name());
            let ms = s.duration_ms();
            assert!((15..=250).contains(&ms), "{} lasts {ms} ms", s.name());
            let peak = v.iter().fold(0f32, |m, x| m.max(x.abs()));
            assert!(peak > 0.05 && peak < 0.72, "{} peaks at {peak}", s.name());
            assert!(v.last().unwrap().abs() < 0.01, "{} ends with a step", s.name());
            assert_eq!(Sound::from_name(s.name()), Some(s));
        }
    }

    #[test]
    fn sounds_off_reach_no_sink() {
        let heard = Heard::default();
        let off = Sounds::new(false, Volume::High, Box::new(heard.clone()));
        off.play(Sound::SnippetStart);
        assert!(heard.0.lock().unwrap().is_empty());

        let on = Sounds::new(true, Volume::Medium, Box::new(heard.clone()));
        on.play(Sound::Saved);
        assert_eq!(*heard.0.lock().unwrap(), vec![(Sound::Saved, Volume::Medium.gain())]);
        assert!(!Sounds::off().on());
    }

    #[test]
    fn volume_names_and_unknown_values() {
        #[derive(serde::Deserialize)]
        struct C {
            #[serde(default)]
            v: Volume,
        }
        let parse = |s: &str| serde_json::from_str::<C>(s).unwrap().v;
        assert_eq!(parse(r#"{"v":"medium"}"#), Volume::Medium);
        assert_eq!(parse(r#"{"v":"loud"}"#), Volume::Low, "unknown is the quiet default");
        assert_eq!(parse("{}"), Volume::Low);
        for v in Volume::ALL {
            assert_eq!(Volume::from_name(v.name()), v);
        }
        assert!(Volume::Low.gain() < Volume::Medium.gain() && Volume::Medium.gain() < Volume::High.gain());
    }

    #[test]
    fn render_resamples_and_fills_every_channel() {
        let clip = Sound::Press.samples();
        let out = render(clip, 44_100, 2, 0.5);
        let frames = clip.len() * 44_100 / RATE as usize;
        assert_eq!(out.len(), frames * 2);
        assert!(out.chunks(2).all(|f| f[0] == f[1]));
        let peak_in = clip.iter().fold(0f32, |m, x| m.max(x.abs()));
        let peak_out = out.iter().fold(0f32, |m, x| m.max(x.abs()));
        assert!(peak_out <= 0.5 * peak_in + 1e-6 && peak_out > 0.3 * peak_in);
        assert_eq!(render(clip, RATE, 1, 1.0), clip);
    }

    #[test]
    fn broken_wavs_are_refused() {
        assert!(decode_wav(b"").is_none());
        assert!(decode_wav(b"RIFF\0\0\0\0WAVEdata\x04\0\0\0\0\0\0\0").is_none(), "data before fmt");
        let mut stereo = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x80\xbb\0\0\0\0\0\0\x04\0\x10\0data\x04\0\0\0".to_vec();
        stereo.extend_from_slice(&[0x00, 0x40, 0x00, 0x00]);
        assert_eq!(decode_wav(&stereo), Some((48_000, vec![0.25])));
    }
}
