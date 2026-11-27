//! Gespräch with speakers: where the other side comes from, the names on both
//! tracks, what NurVoice remembers of them, and the labelled transcript made
//! from the two tracks.
//!
//! The microphone track is the user, the other track (the whole desktop or
//! one app) is the other side. Several people on the other side share one
//! label ("Anna, Ben") unless the speaker separation (a model run after the
//! transcription, see `separate`) tells their voices apart; then each voice
//! gets a label of its own ("Speaker 2" until the user names it).
//!
//! Texts the UI shows are neutral keys (`ME_KEY`, `OTHER_KEY`, `CONSENT_KEY`)
//! the UI translates. Only the transcript itself needs words in the daemon:
//! `label` has the default names for a few languages and English otherwise.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::asr_proto::Segment;

/// The consent note the meeting window shows; the UI translates the key.
pub const CONSENT_KEY: &str = "meeting.consent";
/// English text of `CONSENT_KEY`, for clients without a translation.
pub const CONSENT_TEXT: &str = "Only record other people with their consent. The rules depend on where you are.";
/// Default name of the user (the microphone), translated by the UI ("Me").
pub const ME_KEY: &str = "meeting.me";
/// Default name of the other side when no name is given ("Other side").
pub const OTHER_KEY: &str = "meeting.other";

/// Longest name kept; more is cut.
const NAME_MAX_CHARS: usize = 60;
/// Most names on the other side of one gespräch.
const NAMES_MAX: usize = 8;
/// Length of the list of recently used names.
const RECENT_MAX: usize = 12;

/// What a gespräch records as the other side.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MeetingSource {
    /// Everything the computer plays.
    #[default]
    Desktop,
    /// Only what one app plays. `id` comes from `ListAudioApps`; `name` is
    /// for display and does not take part in comparisons.
    App {
        id: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        name: String,
    },
}

impl MeetingSource {
    /// Key of the remembered names: "desktop" or "app:<id>".
    pub fn key(&self) -> String {
        match self {
            MeetingSource::Desktop => "desktop".into(),
            MeetingSource::App { id, .. } => format!("app:{id}"),
        }
    }

    /// Same source, whatever the display name says.
    pub fn same(&self, other: &MeetingSource) -> bool {
        self.key() == other.key()
    }
}

/// An app that plays sound right now, as `ListAudioApps` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioApp {
    /// Value for `MeetingSource::App::id`. Linux: the app's name as PipeWire
    /// knows it; Windows: the program file ("Teams.exe").
    pub id: String,
    /// Name to show.
    pub name: String,
    /// Icon name of the desktop's icon theme (Linux), when the app sets one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Program file, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<String>,
    /// Number of sound streams the app has open.
    #[serde(default)]
    pub streams: u32,
}

/// Source and names of one gespräch, stored with the recording.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingInfo {
    pub source: MeetingSource,
    /// The user's name at the time; None: the default (`label(ME_KEY, ..)`).
    #[serde(default)]
    pub me: Option<String>,
    /// The other side; empty: the default (`label(OTHER_KEY, ..)`).
    #[serde(default)]
    pub others: Vec<String>,
    /// The voices the speaker separation told apart on the other track, in
    /// the order they first speak; empty when it did not run or heard only
    /// one voice (then `others` names the whole track).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub voices: Vec<Voice>,
}

/// Most voices the speaker separation tells apart (Sortformer 4spk); with
/// more people on the other side, some share a label.
pub const MAX_VOICES: usize = 4;

/// One voice of the other side, as the speaker separation found it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Voice {
    /// The name the user gave it; None: `voice_label`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// A stretch of the other track where only this voice speaks, to listen
    /// to (milliseconds from the start of the track).
    pub clip_start_ms: i64,
    pub clip_end_ms: i64,
    /// How long it speaks in all.
    pub talk_ms: i64,
}

/// What `MeetingDefaults` answers: what the shortcut would start with and
/// what the meeting window offers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingDefaults {
    /// The source asked about, else the one used last (the shortcut's).
    pub source: MeetingSource,
    /// Names remembered for `source`.
    pub names: Vec<String>,
    /// Recently used names, newest first, to pick from.
    pub recent: Vec<String>,
    /// Every remembered name list by source key, for the privacy page.
    pub remembered: BTreeMap<String, Vec<String>>,
    /// The `my_name` setting; None: the default the UI shows as `my_name_key`.
    pub my_name: Option<String>,
    pub my_name_key: String,
    /// Whether this system can record a single app; without it only the
    /// whole desktop is offered.
    pub app_capture: bool,
    pub consent_key: String,
    pub consent_text: String,
}

/// The running gespräch, in the daemon's status.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MeetingStatus {
    pub source: MeetingSource,
    pub names: Vec<String>,
    /// None: the default name (`ME_KEY`).
    pub my_name: Option<String>,
    /// Unix time the gespräch started.
    pub started_at: i64,
    /// The microphone runs through the system's echo cancellation.
    pub echo_cancel: bool,
    /// The sound comes out of a loudspeaker (true), headphones or a headset
    /// (false); None when the system does not say. With a loudspeaker and no
    /// echo cancellation the window can suggest headphones.
    pub output_speaker: Option<bool>,
    pub consent_key: String,
    pub consent_text: String,
}

/// Live peaks (0..1) of the two tracks of a running gespräch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct MeetingLevels {
    /// The microphone.
    pub mic: f64,
    /// The other side; 0 while its source plays nothing.
    pub other: f64,
}

/// Default names for the transcript by language; English for the rest.
pub fn label(key: &str, lang: Option<&str>) -> &'static str {
    let me = key == ME_KEY;
    match (lang.unwrap_or("en"), me) {
        ("de", true) => "Ich",
        ("de", false) => "Gegenüber",
        ("fr", true) => "Moi",
        ("fr", false) => "Interlocuteur",
        ("es", true) => "Yo",
        ("es", false) => "Interlocutor",
        ("it", true) => "Io",
        ("it", false) => "Interlocutore",
        ("nl", true) => "Ik",
        ("nl", false) => "Gesprekspartner",
        ("pt", true) => "Eu",
        ("pt", false) => "Interlocutor",
        ("pl", true) => "Ja",
        ("pl", false) => "Rozmówca",
        (_, true) => "Me",
        (_, false) => "Other side",
    }
}

/// Default label of voice `i` (from 0) of the other side: "Sprecher 1".
pub fn voice_label(i: usize, lang: Option<&str>) -> String {
    let word = match lang.unwrap_or("en") {
        "de" => "Sprecher",
        "fr" => "Intervenant",
        "es" => "Hablante",
        "it" => "Parlante",
        "nl" => "Spreker",
        "pt" => "Orador",
        "pl" => "Mówca",
        _ => "Speaker",
    };
    format!("{word} {}", i + 1)
}

/// A name as typed: blanks folded, at most 60 characters; None when empty.
pub fn clean_name(name: &str) -> Option<String> {
    let n: String = name.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(NAME_MAX_CHARS).collect();
    (!n.is_empty()).then_some(n)
}

/// Names as typed: trimmed, without empty ones and repeats (case does not
/// count), each at most 60 characters, at most eight.
pub fn clean_names(names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for n in names {
        let n: String = n.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(NAME_MAX_CHARS).collect();
        if n.is_empty() || out.iter().any(|o| o.to_lowercase() == n.to_lowercase()) {
            continue;
        }
        out.push(n);
        if out.len() == NAMES_MAX {
            break;
        }
    }
    out
}

/// Name of the user for a transcript: the setting, else the default.
pub fn my_label(my_name: Option<&str>, lang: Option<&str>) -> String {
    match my_name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => n.chars().take(NAME_MAX_CHARS).collect(),
        None => label(ME_KEY, lang).into(),
    }
}

/// Label of the other track: its names joined, else the default.
pub fn others_label(names: &[String], lang: Option<&str>) -> String {
    let names = clean_names(names);
    if names.is_empty() { label(OTHER_KEY, lang).into() } else { names.join(", ") }
}

/// Names of the other side NurVoice remembers per source, for the next
/// gespräch with the same app. Stored in the archive's meta table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameMemory {
    /// Last names per `MeetingSource::key`.
    #[serde(default)]
    pub by_source: BTreeMap<String, Vec<String>>,
    /// Recently used names, newest first.
    #[serde(default)]
    pub recent: Vec<String>,
    /// The source of the last gespräch; the shortcut starts with it.
    #[serde(default)]
    pub last_source: Option<MeetingSource>,
}

impl NameMemory {
    /// A gespräch ran with these names; an empty list forgets the source's names.
    pub fn remember(&mut self, source: &MeetingSource, names: &[String]) {
        let names = clean_names(names);
        self.last_source = Some(source.clone());
        if names.is_empty() {
            self.by_source.remove(&source.key());
            return;
        }
        for n in names.iter().rev() {
            self.recent.retain(|r| r.to_lowercase() != n.to_lowercase());
            self.recent.insert(0, n.clone());
        }
        self.recent.truncate(RECENT_MAX);
        self.by_source.insert(source.key(), names);
    }

    /// Names given afterwards to a finished gespräch with `source`: they join
    /// the names remembered for it (first, without repeats) and the recent
    /// list. The last source, which the shortcut starts with, stays.
    pub fn add(&mut self, source: &MeetingSource, names: &[String]) {
        let names = clean_names(names);
        if names.is_empty() {
            return;
        }
        let mut kept = self.suggest(source);
        kept.retain(|k| !names.iter().any(|n| n.to_lowercase() == k.to_lowercase()));
        let list = clean_names(&names.iter().cloned().chain(kept).collect::<Vec<_>>());
        for n in names.iter().rev() {
            self.recent.retain(|r| r.to_lowercase() != n.to_lowercase());
            self.recent.insert(0, n.clone());
        }
        self.recent.truncate(RECENT_MAX);
        self.by_source.insert(source.key(), list);
    }

    /// Names remembered for `source`.
    pub fn suggest(&self, source: &MeetingSource) -> Vec<String> {
        self.by_source.get(&source.key()).cloned().unwrap_or_default()
    }

    /// What the shortcut starts with: the last source and its names.
    pub fn last(&self) -> (MeetingSource, Vec<String>) {
        let source = self.last_source.clone().unwrap_or_default();
        let names = self.suggest(&source);
        (source, names)
    }

    /// Forgets the names of one source, or everything (`None`). A forgotten
    /// name leaves the recent list unless another source still has it.
    pub fn forget(&mut self, source: Option<&MeetingSource>) {
        let Some(source) = source else {
            *self = NameMemory::default();
            return;
        };
        let Some(gone) = self.by_source.remove(&source.key()) else { return };
        let kept: Vec<String> = self.by_source.values().flatten().map(|n| n.to_lowercase()).collect();
        self.recent.retain(|r| {
            let r = r.to_lowercase();
            kept.contains(&r) || !gone.iter().any(|g| g.to_lowercase() == r)
        });
    }
}

/// Which track a transcript segment comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    /// The microphone: the user.
    Me,
    /// The desktop or app track.
    Other,
}

/// A segment of a gespräch transcript; stored as the transcript's segments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeakerSegment {
    pub start_ms: i64,
    pub end_ms: i64,
    pub side: Side,
    pub speaker: String,
    pub text: String,
    /// Index into `MeetingInfo::voices` for a segment of the other side
    /// whose voice the speaker separation knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<usize>,
}

/// Longest clip of a voice to listen to.
const CLIP_MAX_MS: i64 = 8000;

/// Tells the voices of the other side apart: each segment of the other side
/// gets the voice that speaks longest during it (`turns`: the speaker
/// separation's segments, `speaker` set, on the same track). Voices are
/// numbered in the order they first speak in the transcript. With fewer than
/// two voices nothing changes and the list is empty: the track keeps its
/// one label. Each voice's clip is its longest stretch without another voice
/// (at most 8 s), else its longest stretch.
pub fn separate(segs: &mut [SpeakerSegment], turns: &[Segment]) -> Vec<Voice> {
    let overlap = |a0: i64, a1: i64, b0: i64, b1: i64| (a1.min(b1) - a0.max(b0)).max(0);
    let mut first: Vec<u32> = Vec::new();
    let mut picks: Vec<(usize, u32)> = Vec::new();
    for (i, s) in segs.iter().enumerate().filter(|(_, s)| s.side == Side::Other) {
        let mut by: BTreeMap<u32, i64> = BTreeMap::new();
        for t in turns {
            if let Some(k) = t.speaker {
                *by.entry(k).or_default() += overlap(s.start_ms, s.end_ms, t.start_ms, t.end_ms);
            }
        }
        // the most time; on a tie the lower number
        let Some((&k, &ms)) = by.iter().max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0))) else { continue };
        if ms > 0 {
            picks.push((i, k));
            if !first.contains(&k) {
                first.push(k);
            }
        }
    }
    if first.len() < 2 {
        return Vec::new();
    }
    for (i, k) in picks {
        segs[i].voice = first.iter().position(|f| *f == k);
    }
    first
        .iter()
        .map(|&k| {
            let own: Vec<&Segment> = turns.iter().filter(|t| t.speaker == Some(k)).collect();
            let alone = |t: &Segment| {
                !turns.iter().any(|o| o.speaker != Some(k) && overlap(t.start_ms, t.end_ms, o.start_ms, o.end_ms) > 0)
            };
            let longest = |only_alone: bool| {
                own.iter().copied().filter(|t| !only_alone || alone(t)).max_by_key(|t| t.end_ms - t.start_ms)
            };
            let clip = longest(true).or_else(|| longest(false));
            Voice {
                name: None,
                clip_start_ms: clip.map_or(0, |c| c.start_ms),
                clip_end_ms: clip.map_or(0, |c| c.end_ms.min(c.start_ms + CLIP_MAX_MS)),
                talk_ms: own.iter().map(|t| t.end_ms - t.start_ms).sum(),
            }
        })
        .collect()
}

/// A stretch of the other track with one voice, to transcribe on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub start_ms: i64,
    pub end_ms: i64,
    pub speaker: u32,
}

/// Resolution of `speaker_runs`.
const RUN_STEP_MS: i64 = 10;
/// Pauses of one voice shorter than this stay in its run.
const RUN_JOIN_MS: i64 = 1000;

/// The other track cut by voice for the transcription: where turns overlap
/// the voice that started last has the floor, a voice's short pauses stay
/// in its run, silence between runs is left out. With fewer than two
/// voices there is nothing to cut: empty. A recognizer's segment may span
/// several turns (Whisper's often do); transcribing each run on its own
/// keeps every sentence with its speaker.
pub fn speaker_runs(turns: &[Segment]) -> Vec<Run> {
    let turns: Vec<&Segment> = turns.iter().filter(|t| t.speaker.is_some() && t.end_ms > t.start_ms).collect();
    let mut voices: Vec<u32> = turns.iter().filter_map(|t| t.speaker).collect();
    voices.sort();
    voices.dedup();
    if voices.len() < 2 {
        return Vec::new();
    }
    let end = turns.iter().map(|t| t.end_ms).max().unwrap_or(0);
    let mut runs: Vec<Run> = Vec::new();
    let mut t = turns.iter().map(|t| t.start_ms).min().unwrap_or(0);
    while t < end {
        let floor = turns.iter().filter(|s| s.start_ms <= t && t < s.end_ms).max_by_key(|s| s.start_ms).and_then(|s| s.speaker);
        if let Some(k) = floor {
            match runs.last_mut() {
                Some(r) if r.speaker == k && t - r.end_ms < RUN_JOIN_MS => r.end_ms = t + RUN_STEP_MS,
                _ => runs.push(Run { start_ms: t, end_ms: t + RUN_STEP_MS, speaker: k }),
            }
        }
        t += RUN_STEP_MS;
    }
    runs
}

/// Numbers the voices of one track's segments 0, 1, … in the order they
/// first speak (the separation's own numbers can start anywhere); segments
/// without a voice stay without.
pub fn number_voices(segs: &mut [Segment]) {
    let mut order: Vec<u32> = Vec::new();
    for s in segs.iter_mut() {
        if let Some(k) = s.speaker {
            let i = order.iter().position(|o| *o == k).unwrap_or_else(|| {
                order.push(k);
                order.len() - 1
            });
            s.speaker = Some(i as u32);
        }
    }
}

/// The label of a segment by side and voice: the user's name, the voice's
/// name or default label, else the other side's names.
pub fn speaker_label(side: Side, voice: Option<usize>, info: &MeetingInfo, lang: Option<&str>) -> String {
    match (side, voice.and_then(|v| info.voices.get(v).map(|x| (v, x)))) {
        (Side::Me, _) => my_label(info.me.as_deref(), lang),
        (Side::Other, Some((v, voice))) => match voice.name.as_deref().and_then(clean_name) {
            Some(n) => n,
            None => voice_label(v, lang),
        },
        (Side::Other, None) => others_label(&info.others, lang),
    }
}

/// Sets every segment's label from `info` (after the names changed).
pub fn relabel(segs: &mut [SpeakerSegment], info: &MeetingInfo, lang: Option<&str>) {
    for s in segs {
        s.speaker = speaker_label(s.side, s.voice, info, lang);
    }
}

/// What changes in written texts when the names of a gespräch go from
/// `old` to `new`: (old label, new label) per speaker whose label changed.
/// Default labels of the user and the other side ("Ich", "Gegenüber") are
/// left out: they are ordinary words in a summary. Longest first, so
/// "Sam Berg" is replaced before "Sam".
pub fn renames(old: &MeetingInfo, new: &MeetingInfo, lang: Option<&str>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut push = |a: String, b: String, default: bool| {
        if a != b && !default && !out.iter().any(|(x, _)| *x == a) {
            out.push((a, b));
        }
    };
    let me_default = old.me.as_deref().and_then(clean_name).is_none();
    push(my_label(old.me.as_deref(), lang), my_label(new.me.as_deref(), lang), me_default);
    push(others_label(&old.others, lang), others_label(&new.others, lang), clean_names(&old.others).is_empty());
    for v in 0..old.voices.len().max(new.voices.len()) {
        let label = |i: &MeetingInfo| speaker_label(Side::Other, Some(v), i, lang);
        if v < old.voices.len() && v < new.voices.len() {
            push(label(old), label(new), false);
        }
    }
    out.sort_by_key(|(a, _)| std::cmp::Reverse(a.chars().count()));
    out
}

/// `text` with every whole occurrence of an old label replaced by its new
/// one (not inside a longer word), in one pass, so swapped names do not
/// chain; at one place the first (longest) label of `renames` wins.
pub fn replace_names(text: &str, renames: &[(String, String)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut before: Option<char> = None;
    'scan: while i < text.len() {
        let rest = &text[i..];
        if !before.is_some_and(char::is_alphanumeric) {
            for (old, new) in renames.iter().filter(|(o, _)| !o.is_empty()) {
                if rest.starts_with(old.as_str()) && !rest[old.len()..].chars().next().is_some_and(char::is_alphanumeric) {
                    out.push_str(new);
                    i += old.len();
                    before = old.chars().next_back();
                    continue 'scan;
                }
            }
        }
        let c = rest.chars().next().unwrap_or_default();
        out.push(c);
        i += c.len_utf8();
        before = Some(c);
    }
    out
}

/// How far apart in time an echo and its original may be: the acoustic way
/// is short, but the two tracks are cut into segments differently.
const ECHO_SLACK_MS: i64 = 2000;
/// Share of a microphone segment's words that must reappear on the other track.
const ECHO_SHARE: f32 = 0.8;

fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
}

/// Length of the longest common subsequence of two word lists.
fn lcs(a: &[String], b: &[String]) -> usize {
    let mut prev = vec![0usize; b.len() + 1];
    let mut cur = vec![0usize; b.len() + 1];
    for x in a {
        for (j, y) in b.iter().enumerate() {
            cur[j + 1] = if x == y { prev[j] + 1 } else { prev[j + 1].max(cur[j]) };
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// The microphone heard the loudspeaker: `mic` says almost word for word
/// what the other track says at the same time. Segments of one or two words
/// count only when they equal one segment of the other track, so a short
/// answer of the user ("ja") is not lost to a longer sentence of the other
/// side that contains it.
pub fn is_echo(mic: &Segment, other: &[Segment]) -> bool {
    let near: Vec<&Segment> = other
        .iter()
        .filter(|o| o.start_ms <= mic.end_ms + ECHO_SLACK_MS && o.end_ms + ECHO_SLACK_MS >= mic.start_ms)
        .collect();
    let said = words(&mic.text);
    if near.is_empty() || said.is_empty() {
        return false;
    }
    if said.len() < 3 {
        return near.iter().any(|o| words(&o.text) == said);
    }
    let heard: Vec<String> = near.iter().flat_map(|o| words(&o.text)).collect();
    lcs(&said, &heard) as f32 >= ECHO_SHARE * said.len() as f32
}

/// The microphone segments without the echoes of the other track, and how
/// many were dropped (second line of defence behind the system's
/// echo cancellation).
pub fn drop_echoes(mic: Vec<Segment>, other: &[Segment]) -> (Vec<Segment>, usize) {
    let before = mic.len();
    let kept: Vec<Segment> = mic.into_iter().filter(|s| !is_echo(s, other)).collect();
    let dropped = before - kept.len();
    (kept, dropped)
}

/// Window for finding where speech starts.
const ONSET_WINDOW_MS: usize = 20;
/// Quietest level that counts as speech, and how far below the loudest
/// window of the segment it may lie.
const ONSET_FLOOR_DB: f32 = -50.0;
const ONSET_BELOW_PEAK_DB: f32 = 30.0;

/// Lines Whisper is known to invent over silence or the fading end of a
/// recording (closing words of subtitled videos), as lowercase words.
/// An entry ending in `*` matches any line that starts with its words.
const MADE_UP: &[&str] = &[
    "vielen dank",
    "danke",
    "danke schön",
    "dankeschön",
    "vielen dank fürs zuschauen",
    "danke fürs zuschauen",
    "vielen dank für ihre aufmerksamkeit",
    "bis zum nächsten mal",
    "tschüss",
    "untertitel *",
    "untertitelung *",
    "copyright *",
    "transcription by *",
    "subtitles by *",
    "thank you",
    "thanks for watching",
    "thank you for watching",
];

/// A made-up line is dropped when its loudest window lies this far below the
/// track's speech level; a real "Vielen Dank" is spoken as loud as the rest.
const MADE_UP_BELOW_SPEECH_DB: f32 = 20.0;

/// Whether `text` is nothing but one of Whisper's stock lines (`MADE_UP`).
pub fn is_stock_line(text: &str) -> bool {
    let said = words(text);
    !said.is_empty()
        && MADE_UP.iter().any(|line| match line.strip_suffix(" *") {
            Some(head) => said.starts_with(&words(head)),
            None => said == words(line),
        })
}

/// Moves each segment's start to where its sound begins, and drops
/// segments nobody can have said: those without any sound, and Whisper's
/// stock lines (`is_stock_line`) far quieter than the speech of the track.
/// Whisper lets the first segment after a silence start at the silence
/// (often 0:00), and over silence it may invent a line ("Transcription by
/// ...", "Vielen Dank." at the end of a memo); in a gespräch one track is
/// quiet whenever the other side talks. `samples` is the track at `rate` Hz;
/// segments too short or outside the track are kept unless they are a stock
/// line over a quiet stretch.
pub fn snap_to_sound(segs: Vec<Segment>, samples: &[f32], rate: u32) -> Vec<Segment> {
    let win = (rate as usize * ONSET_WINDOW_MS / 1000).max(1);
    let at = |ms: i64| (ms.max(0) as usize * rate as usize / 1000).min(samples.len());
    let db = |w: &[f32]| 10.0 * (w.iter().map(|x| x * x).sum::<f32>() / w.len().max(1) as f32).max(1e-12).log10();
    let speech = speech_level(samples, win, db);
    segs.into_iter()
        .filter_map(|mut seg| {
            let (a, b) = (at(seg.start_ms), at(seg.end_ms));
            let levels: Vec<f32> = samples[a..b].chunks(win).map(db).collect();
            let peak = levels.iter().copied().fold(f32::MIN, f32::max);
            if is_stock_line(&seg.text) && speech.is_some_and(|s| peak < s - MADE_UP_BELOW_SPEECH_DB) {
                return None;
            }
            if b <= a + win {
                return Some(seg);
            }
            if peak < ONSET_FLOOR_DB {
                return None;
            }
            let floor = ONSET_FLOOR_DB.max(peak - ONSET_BELOW_PEAK_DB);
            if let Some(i) = levels.iter().position(|l| *l >= floor) {
                seg.start_ms += (i * ONSET_WINDOW_MS) as i64;
            }
            Some(seg)
        })
        .collect()
}

/// The level of the track's speech: the 90th percentile of the windows
/// above the speech floor, None when nothing on the track is that loud.
fn speech_level(samples: &[f32], win: usize, db: impl Fn(&[f32]) -> f32) -> Option<f32> {
    let mut loud: Vec<f32> = samples.chunks(win).map(db).filter(|l| *l >= ONSET_FLOOR_DB).collect();
    if loud.is_empty() {
        return None;
    }
    loud.sort_by(f32::total_cmp);
    Some(loud[(loud.len() - 1) * 9 / 10])
}

/// Both tracks as one transcript in time order; empty segments are left out.
pub fn merge(mic: Vec<Segment>, other: Vec<Segment>, me: &str, others: &str) -> Vec<SpeakerSegment> {
    fn tag(side: Side, speaker: &str) -> impl Fn(Segment) -> SpeakerSegment + '_ {
        move |s| SpeakerSegment {
            start_ms: s.start_ms,
            end_ms: s.end_ms,
            side,
            speaker: speaker.to_string(),
            text: s.text.trim().to_string(),
            voice: None,
        }
    }
    let mut all: Vec<SpeakerSegment> =
        mic.into_iter().map(tag(Side::Me, me)).chain(other.into_iter().map(tag(Side::Other, others))).collect();
    all.retain(|s| !s.text.is_empty());
    // stable: at the same start the microphone comes first
    all.sort_by_key(|s| s.start_ms);
    all
}

/// Minutes and seconds ("03:07"), with hours from one hour on ("1:02:03").
pub fn stamp(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m:02}:{s:02}") }
}

/// The transcript text: one paragraph per turn, "[03:07] Name: text".
/// Consecutive segments of the same speaker form one turn.
pub fn render(segs: &[SpeakerSegment]) -> String {
    let mut turns: Vec<(i64, &str, Vec<&str>)> = Vec::new();
    for s in segs {
        match turns.last_mut() {
            Some((_, who, texts)) if *who == s.speaker => texts.push(&s.text),
            _ => turns.push((s.start_ms, &s.speaker, vec![&s.text])),
        }
    }
    turns
        .iter()
        .map(|(start, who, texts)| format!("[{}] {who}: {}", stamp(*start), texts.join(" ")))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Only the spoken words in order, without names and times (for the
/// title made of the first words).
pub fn plain(segs: &[SpeakerSegment]) -> String {
    segs.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voices_are_numbered_in_the_order_they_first_speak() {
        let seg = |a: i64, k: Option<u32>| Segment { start_ms: a, end_ms: a + 500, text: "x".into(), speaker: k };
        let mut segs = vec![seg(0, Some(2)), seg(1000, None), seg(2000, Some(0)), seg(3000, Some(2)), seg(4000, Some(3))];
        number_voices(&mut segs);
        let got: Vec<Option<u32>> = segs.iter().map(|s| s.speaker).collect();
        assert_eq!(got, vec![Some(0), None, Some(1), Some(0), Some(2)]);
    }

    fn seg(start_ms: i64, end_ms: i64, text: &str) -> Segment {
        Segment::new(start_ms, end_ms, text)
    }

    fn app(id: &str) -> MeetingSource {
        MeetingSource::App { id: id.into(), name: String::new() }
    }

    #[test]
    fn sources_on_the_wire_and_as_keys() {
        assert_eq!(serde_json::to_string(&MeetingSource::Desktop).unwrap(), r#"{"type":"desktop"}"#);
        let a = MeetingSource::App { id: "TestCall".into(), name: "Test Call".into() };
        assert_eq!(serde_json::to_string(&a).unwrap(), r#"{"type":"app","id":"TestCall","name":"Test Call"}"#);
        let back: MeetingSource = serde_json::from_str(r#"{"type":"app","id":"TestCall"}"#).unwrap();
        assert!(back.same(&a), "the display name does not matter");
        assert_eq!(a.key(), "app:TestCall");
        assert_eq!(MeetingSource::Desktop.key(), "desktop");
    }

    #[test]
    fn names_are_cleaned_and_labelled() {
        let typed = ["  Anna ", "", "anna", "Ben  Berg", &"x".repeat(80)].map(String::from);
        let c = clean_names(&typed);
        assert_eq!(c[..2], ["Anna".to_string(), "Ben Berg".to_string()]);
        assert_eq!(c[2].chars().count(), 60);
        assert_eq!(others_label(&["Anna".into(), "Ben".into()], Some("de")), "Anna, Ben");
        assert_eq!(others_label(&[], Some("de")), "Gegenüber");
        assert_eq!(others_label(&[" ".into()], None), "Other side");
        assert_eq!(my_label(None, Some("de")), "Ich");
        assert_eq!(my_label(Some("  "), Some("fr")), "Moi");
        assert_eq!(my_label(Some("Alex"), Some("de")), "Alex");
        assert_eq!(my_label(None, Some("xx")), "Me");
        assert_eq!(clean_names(&(0..20).map(|i| format!("n{i}")).collect::<Vec<_>>()).len(), 8);
    }

    #[test]
    fn names_are_suggested_per_source() {
        let mut m = NameMemory::default();
        assert_eq!(m.last(), (MeetingSource::Desktop, vec![]), "first use: desktop, no names");
        m.remember(&app("Discord"), &["Sam".into(), "Mia".into()]);
        m.remember(&MeetingSource::Desktop, &["Chef".into()]);
        assert_eq!(m.suggest(&app("Discord")), ["Sam", "Mia"]);
        assert_eq!(m.suggest(&MeetingSource::App { id: "Discord".into(), name: "Discord".into() }), ["Sam", "Mia"]);
        assert_eq!(m.suggest(&app("Firefox")), Vec::<String>::new());
        assert_eq!(m.last(), (MeetingSource::Desktop, vec!["Chef".to_string()]), "the shortcut takes the last source");
        assert_eq!(m.recent, ["Chef", "Sam", "Mia"]);
        // the same people again: the recent list has no repeats
        m.remember(&app("Discord"), &["mia".into()]);
        assert_eq!(m.recent, ["mia", "Chef", "Sam"]);
        assert_eq!(m.last(), (app("Discord"), vec!["mia".to_string()]));
        // an empty list forgets the names of that source
        m.remember(&app("Discord"), &[]);
        assert_eq!(m.suggest(&app("Discord")), Vec::<String>::new());
        // stored and read back
        let back: NameMemory = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(back, m);
        let old: NameMemory = serde_json::from_str("{}").unwrap();
        assert_eq!(old, NameMemory::default());
    }

    #[test]
    fn forgetting_names() {
        let mut m = NameMemory::default();
        m.remember(&app("Discord"), &["Sam".into(), "Mia".into()]);
        m.remember(&app("Teams"), &["Mia".into(), "Chef".into()]);
        m.forget(Some(&app("Discord")));
        assert_eq!(m.suggest(&app("Discord")), Vec::<String>::new());
        assert_eq!(m.recent, ["Mia", "Chef"], "Sam is gone, Mia stays for Teams");
        m.forget(Some(&app("Nobody")));
        assert_eq!(m.recent, ["Mia", "Chef"]);
        m.forget(None);
        assert_eq!(m, NameMemory::default());
    }

    #[test]
    fn tracks_merge_in_time_order_with_names() {
        let mic = vec![seg(0, 2000, " Hallo zusammen."), seg(6000, 8000, "Gut, dann machen wir das."), seg(9000, 9100, "  ")];
        let other = vec![seg(2500, 5500, " Hallo! Wir wären so weit."), seg(8500, 12000, "Super, bis Freitag.")];
        let all = merge(mic, other, "Ich", "Sam, Mia");
        let who: Vec<(&str, i64)> = all.iter().map(|s| (s.speaker.as_str(), s.start_ms)).collect();
        assert_eq!(who, [("Ich", 0), ("Sam, Mia", 2500), ("Ich", 6000), ("Sam, Mia", 8500)], "empty segment left out");
        assert_eq!(all[1].side, Side::Other);
        assert_eq!(all[1].text, "Hallo! Wir wären so weit.");
        assert_eq!(
            render(&all),
            "[00:00] Ich: Hallo zusammen.\n\n[00:02] Sam, Mia: Hallo! Wir wären so weit.\n\n\
             [00:06] Ich: Gut, dann machen wir das.\n\n[00:08] Sam, Mia: Super, bis Freitag."
        );
        assert_eq!(plain(&all[..2]), "Hallo zusammen. Hallo! Wir wären so weit.");
        // the same start: the microphone first
        let tie = merge(vec![seg(1000, 2000, "a")], vec![seg(1000, 1500, "b")], "Ich", "Du");
        assert_eq!(tie[0].speaker, "Ich");
    }

    #[test]
    fn a_speaker_keeps_the_turn_over_several_segments() {
        let all = merge(vec![seg(0, 1000, "Eins."), seg(1200, 2000, "Zwei.")], vec![seg(65_000, 66_000, "Drei.")], "Ich", "Du");
        assert_eq!(render(&all), "[00:00] Ich: Eins. Zwei.\n\n[01:05] Du: Drei.");
        assert_eq!(stamp(3_723_000), "1:02:03");
        assert_eq!(stamp(-5), "00:00");
        assert_eq!(render(&[]), "");
    }

    #[test]
    fn echoes_of_the_loudspeaker_are_dropped() {
        let other = vec![
            seg(1000, 4000, "Wir müssen das Release auf Freitag schieben."),
            seg(10_000, 11_000, "Ja."),
            seg(20_000, 24_000, "Kannst du die Zahlen bis morgen schicken?"),
        ];
        let mic = vec![
            // the loudspeaker, a bit later and with one word misheard
            seg(1300, 4200, "wir müssen das Release auf Freitag verschieben"),
            // the user's own sentence at the same time
            seg(2000, 3500, "Moment, ich hole kurz meinen Kalender."),
            // the user's short answer inside a longer sentence of the other side
            seg(21_000, 21_500, "Ja"),
            // the loudspeaker echoing a short word: equal to the other segment
            seg(10_100, 10_900, "ja"),
            // the same words as the other side, but far away in time: no echo
            seg(40_000, 43_000, "Wir müssen das Release auf Freitag schieben."),
        ];
        let (kept, dropped) = drop_echoes(mic, &other);
        assert_eq!(dropped, 2);
        let texts: Vec<&str> = kept.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["Moment, ich hole kurz meinen Kalender.", "Ja", "Wir müssen das Release auf Freitag schieben."]);
        // nothing on the other track: nothing is an echo
        assert!(!is_echo(&seg(0, 1000, "Hallo Welt wie gehts"), &[]));
        assert!(!is_echo(&seg(0, 1000, "..."), &other));
    }

    #[test]
    fn segment_starts_move_to_the_sound() {
        let rate = 16_000;
        // 6 s of silence, 2 s of sound, 1 s of silence
        let mut track = vec![0.0f32; rate as usize * 9];
        for (i, s) in track[rate as usize * 6..rate as usize * 8].iter_mut().enumerate() {
            *s = 0.3 * (i as f32 * 0.07).sin();
        }
        let segs = vec![seg(0, 8000, "a"), seg(8000, 9000, "Transcription by CastingWords"), seg(8990, 8995, "tiny")];
        let segs = snap_to_sound(segs, &track, rate);
        let texts: Vec<&str> = segs.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["a", "tiny"], "a segment over silence is invented and goes");
        assert_eq!(segs[0].start_ms, 6000, "the first segment started at the silence");
        assert_eq!(segs[1].start_ms, 8990, "too short to look at");
        // past the end of the track: nothing breaks
        let late = snap_to_sound(vec![seg(20_000, 21_000, "x")], &track, rate);
        assert_eq!(late[0].start_ms, 20_000);
    }

    #[test]
    fn a_quiet_stock_line_at_the_end_goes() {
        let rate = 16_000;
        let r = rate as usize;
        // 3 s of speech at about -20 dBFS, then a fading tail at about -46 dBFS, then silence
        let mut track = vec![0.0f32; r * 5];
        for (i, s) in track[..r * 3].iter_mut().enumerate() {
            *s = 0.14 * (i as f32 * 0.07).sin();
        }
        for (i, s) in track[r * 3..r * 3 + r / 5].iter_mut().enumerate() {
            *s = 0.007 * (i as f32 * 0.07).sin();
        }
        // what Whisper made of memo 17's end: "Vielen Dank." on the fading tail
        let segs = vec![seg(0, 3000, "fände ich sehr unnötig"), seg(3000, 3160, "Vielen Dank.")];
        let texts: Vec<String> = snap_to_sound(segs, &track, rate).into_iter().map(|s| s.text).collect();
        assert_eq!(texts, ["fände ich sehr unnötig"]);
        // said out loud it stays, also as the only thing on the track
        let segs = vec![seg(0, 2000, "Ja, so machen wir das."), seg(2000, 3000, "Vielen Dank.")];
        assert_eq!(snap_to_sound(segs, &track, rate).len(), 2);
        assert_eq!(snap_to_sound(vec![seg(0, 3000, "Danke")], &track[..r * 3], rate).len(), 1);
        // an ordinary quiet word is not a stock line: only the silence rule applies
        assert_eq!(snap_to_sound(vec![seg(3000, 3160, "Ende")], &track, rate).len(), 1);
    }

    #[test]
    fn stock_lines() {
        assert!(is_stock_line("Vielen Dank."));
        assert!(is_stock_line(" danke! "));
        assert!(is_stock_line("Untertitel im Auftrag des ZDF, 2020"));
        assert!(is_stock_line("Transcription by CastingWords"));
        assert!(!is_stock_line("Vielen Dank für den Hinweis mit dem Server."));
        assert!(!is_stock_line(""));
    }

    fn turn(start_ms: i64, end_ms: i64, k: u32) -> Segment {
        Segment { speaker: Some(k), ..Segment::new(start_ms, end_ms, "") }
    }

    #[test]
    fn voices_of_the_other_side_get_labels_of_their_own() {
        let mic = vec![seg(0, 1500, "Hallo zusammen.")];
        let other = vec![seg(2000, 4000, "Hi, hier Anna."), seg(4200, 6000, "Und Ben."), seg(6100, 9000, "Und Carla."), seg(9100, 9900, "Anna nochmal.")];
        let mut segs = merge(mic, other, "Ich", "Gegenüber");
        // the model's slots are not in speaking order: slot 2 speaks first
        let turns = vec![turn(1900, 4100, 2), turn(4150, 6050, 0), turn(6000, 9050, 3), turn(9050, 9950, 2), turn(5800, 6300, 0)];
        let voices = separate(&mut segs, &turns);
        assert_eq!(voices.len(), 3);
        let v: Vec<Option<usize>> = segs.iter().map(|s| s.voice).collect();
        assert_eq!(v, [None, Some(0), Some(1), Some(2), Some(0)], "numbered as they first speak");
        assert_eq!((voices[0].clip_start_ms, voices[0].clip_end_ms, voices[0].talk_ms), (1900, 4100, 2200 + 900));
        // Ben's longest turn overlaps nobody; the short one with Carla is not the clip
        assert_eq!((voices[1].clip_start_ms, voices[1].clip_end_ms), (4150, 6050));
        let mut info = MeetingInfo { voices, ..Default::default() };
        relabel(&mut segs, &info, Some("de"));
        assert_eq!(
            render(&segs),
            "[00:00] Ich: Hallo zusammen.\n\n[00:02] Sprecher 1: Hi, hier Anna.\n\n[00:04] Sprecher 2: Und Ben.\n\n\
             [00:06] Sprecher 3: Und Carla.\n\n[00:09] Sprecher 1: Anna nochmal."
        );
        info.voices[0].name = Some(" Anna ".into());
        info.me = Some("Alex".into());
        relabel(&mut segs, &info, Some("en"));
        let who: Vec<&str> = segs.iter().map(|s| s.speaker.as_str()).collect();
        assert_eq!(who, ["Alex", "Anna", "Speaker 2", "Speaker 3", "Anna"]);
        // stored and read back; old segments without a voice still read
        let back: Vec<SpeakerSegment> = serde_json::from_str(&serde_json::to_string(&segs).unwrap()).unwrap();
        assert_eq!(back, segs);
        let old: SpeakerSegment = serde_json::from_str(r#"{"start_ms":0,"end_ms":1,"side":"other","speaker":"Sam","text":"x"}"#).unwrap();
        assert_eq!(old.voice, None);
        let info_old: MeetingInfo = serde_json::from_str(r#"{"source":{"type":"desktop"},"me":null,"others":["Sam"]}"#).unwrap();
        assert!(info_old.voices.is_empty());
        assert!(!serde_json::to_string(&info_old).unwrap().contains("voices"), "no voices: the stored form stays as before");
    }

    #[test]
    fn the_track_is_cut_by_voice() {
        let turns = vec![turn(1000, 4000, 0), turn(3500, 6000, 1), turn(6500, 7000, 1), turn(9000, 9500, 1), turn(9400, 12_000, 2)];
        let runs: Vec<(i64, i64, u32)> = speaker_runs(&turns).iter().map(|r| (r.start_ms, r.end_ms, r.speaker)).collect();
        // the overlap goes to the voice that started last; a pause under 1 s stays, a longer one cuts
        assert_eq!(runs, [(1000, 3500, 0), (3500, 7000, 1), (9000, 9400, 1), (9400, 12_000, 2)]);
        assert!(speaker_runs(&[turn(0, 5000, 3), turn(6000, 7000, 3)]).is_empty(), "one voice: nothing to cut");
        assert!(speaker_runs(&[]).is_empty());
    }

    #[test]
    fn one_voice_keeps_the_names_of_the_track() {
        let mut segs = merge(vec![], vec![seg(0, 2000, "Hallo."), seg(2500, 4000, "Wie geht's?")], "Ich", "Sam");
        assert!(separate(&mut segs, &[turn(0, 4000, 1)]).is_empty());
        assert!(separate(&mut segs, &[]).is_empty());
        assert!(segs.iter().all(|s| s.voice.is_none() && s.speaker == "Sam"));
    }

    #[test]
    fn renamed_speakers_in_written_texts() {
        let old = MeetingInfo {
            me: None,
            others: vec!["Sam".into()],
            voices: vec![Voice { name: Some("Anna".into()), ..Default::default() }, Voice::default()],
            ..Default::default()
        };
        let mut new = old.clone();
        new.voices[0].name = Some("Ben".into());
        new.voices[1].name = Some("Anna".into());
        new.me = Some("Alex".into());
        let r = renames(&old, &new, Some("de"));
        assert!(!r.iter().any(|(a, _)| a == "Ich"), "the default word for the user is not replaced: {r:?}");
        let text = "Anna und Sprecher 2 einigen sich; Annas Plan steht. Ich schicke es.";
        assert_eq!(replace_names(text, &r), "Ben und Anna einigen sich; Annas Plan steht. Ich schicke es.", "swapped names do not chain");
        assert_eq!(replace_names("Sprecher 21 und Sprecher 2.", &[("Sprecher 2".into(), "Ben".into())]), "Sprecher 21 und Ben.");
        assert_eq!(replace_names("Grüße an Ölaf", &[("Ölaf".into(), "Olaf".into())]), "Grüße an Olaf");
        assert!(renames(&old, &old, Some("de")).is_empty());
        let named = MeetingInfo { me: Some("Alex".into()), ..Default::default() };
        let r = renames(&named, &MeetingInfo::default(), Some("de"));
        assert_eq!(r, [("Alex".to_string(), "Ich".to_string())], "a given name goes back to the default");
    }

    #[test]
    fn names_given_afterwards_are_remembered_without_changing_the_last_source() {
        let mut m = NameMemory::default();
        m.remember(&app("Discord"), &["Sam".into()]);
        m.remember(&MeetingSource::Desktop, &[]);
        m.add(&app("Discord"), &["Anna".into(), " sam ".into()]);
        assert_eq!(m.suggest(&app("Discord")), ["Anna", "sam"]);
        assert_eq!(m.last().0, MeetingSource::Desktop);
        assert_eq!(m.recent[..2], ["Anna".to_string(), "sam".into()]);
        m.add(&app("Discord"), &[]);
        assert_eq!(m.suggest(&app("Discord")).len(), 2);
        assert_eq!(voice_label(1, Some("de")), "Sprecher 2");
        assert_eq!(voice_label(0, None), "Speaker 1");
        assert_eq!(clean_name("  "), None);
    }

    #[test]
    fn longest_common_subsequence() {
        let w = |s: &str| words(s);
        assert_eq!(lcs(&w("a b c d"), &w("a x c d")), 3);
        assert_eq!(lcs(&w(""), &w("a")), 0);
        assert_eq!(words("Grüß Gott, Frau Müller!"), ["grüß", "gott", "frau", "müller"]);
    }
}
