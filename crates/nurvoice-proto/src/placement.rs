//! Where a recording is transcribed: the shared rating of nodes by their
//! measured speed. No I/O, no clock, no timer; callers pass the time in.
//! The mobile core, nurvoiced and the router all choose with [`choose`].
//!
//! The rule: the best model class first (a fast small model must not beat
//! a large one), then the earliest expected finish, whether the instance
//! is the user's own device or the cloud. A cloud that is switched off is
//! never a candidate.

use serde::{Deserialize, Serialize};

/// A node is measured again when it has fewer samples than this.
pub const MIN_SAMPLES: u32 = 3;
/// ... or when its newest sample is older than this many days.
pub const MAX_AGE_DAYS: u64 = 14;
/// Jobs of at least this many audio seconds teach the rate; shorter ones
/// teach the fixed time.
pub const RATE_MIN_AUDIO_S: f64 = 20.0;
/// Audio seconds assumed for an upload whose size is not known.
pub const UNKNOWN_AUDIO_S: f64 = 60.0;
/// Bytes of an upload per audio second until measured (a 128 kbit/s file).
pub const BYTES_PER_AUDIO_S: f64 = 16_000.0;
/// Weight of a new sample in the smoothed values.
const ALPHA: f64 = 0.3;

/// How good a model's transcripts are, as an ordering (see
/// [`ModelClass::rank`]). Only the order matters; a node on a better class
/// always goes first.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelClass {
    WhisperSmall,
    Parakeet,
    WhisperMedium,
    /// Canary, Cohere.
    Canary,
    /// Whisper large and turbo, also what the cloud runs.
    WhisperLarge,
    /// Not known, tiny or base models; the lowest.
    #[default]
    #[serde(other)]
    Unknown,
}

impl ModelClass {
    fn rank(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::WhisperSmall => 1,
            Self::Parakeet => 2,
            Self::WhisperMedium => 3,
            Self::Canary => 4,
            Self::WhisperLarge => 5,
        }
    }
}

impl PartialOrd for ModelClass {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ModelClass {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.rank().cmp(&other.rank())
    }
}

impl ModelClass {
    /// The class of a catalog model name (`whisper-turbo-q8`,
    /// `parakeet-v3-int8`) or an API model name (`whisper-large-v3-turbo`).
    pub fn of(model: &str) -> Self {
        let m = model.to_ascii_lowercase();
        if m.contains("parakeet") {
            Self::Parakeet
        } else if m.contains("canary") || m.contains("cohere") {
            Self::Canary
        } else if m.contains("large") || m.contains("turbo") || m == "whisper-1" {
            Self::WhisperLarge
        } else if m.contains("medium") {
            Self::WhisperMedium
        } else if m.contains("small") {
            Self::WhisperSmall
        } else {
            Self::Unknown
        }
    }
}

/// The largest rate (audio seconds per compute second) taken from a node's
/// report; a faster claim is capped, so no node can outbid every other by
/// sending a huge number.
pub const MAX_RATE: f64 = 500.0;

/// What a node reports about one of its models (`/health`, `speeds`).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct NodeSpeed {
    pub model: String,
    #[serde(default)]
    pub model_class: ModelClass,
    /// Audio seconds per compute second; 0: not measured yet.
    #[serde(default)]
    pub rate: f64,
    /// Seconds a job costs whatever its length (decode, start).
    #[serde(default)]
    pub fixed_s: f64,
    /// Seconds to load the model when it is not in memory.
    #[serde(default)]
    pub cold_load_s: f64,
    /// In memory now.
    #[serde(default)]
    pub loaded: bool,
    /// Audio seconds waiting or running on the node (an estimate).
    #[serde(default)]
    pub queued_audio_s: f64,
    /// Measurements behind the numbers.
    #[serde(default)]
    pub samples: u32,
    /// Unix ms of the newest measurement; 0: never.
    #[serde(default)]
    pub measured_at: u64,
}

impl NodeSpeed {
    /// An unmeasured model: [`NodeSpeed::rate`] is 0 and the node is not a
    /// candidate until a measurement or [`NodeSpeed::assumed`] gives it one.
    pub fn new(model: impl Into<String>) -> Self {
        let model = model.into();
        Self { model_class: ModelClass::of(&model), model, ..Self::default() }
    }

    /// A stand-in for a node that reports no speeds (an older version): a
    /// slow guess, so measured nodes go first and this one still counts.
    pub fn assumed(model: impl Into<String>, loaded: bool) -> Self {
        Self { rate: 3.0, loaded, ..Self::new(model) }
    }

    fn usable(&self) -> bool {
        self.rate.is_finite() && self.rate > 0.0
    }

    /// A speed as a node reported it, fit to rate it by. What the node says
    /// of the class of its model is ignored: it is derived from the name
    /// here, so a node cannot claim a better class. The rate is capped at
    /// [`MAX_RATE`] and numbers that are not finite and positive count as
    /// zero. A rate of zero (the node has not measured this model yet, no job
    /// and no benchmark) counts as the assumed slow guess, [`NodeSpeed::assumed`],
    /// so such a node is still a candidate; its `samples` stay 0 and so it
    /// shows as not measured.
    pub fn from_report(&self) -> NodeSpeed {
        let pos = |v: f64| if v.is_finite() && v > 0.0 { v } else { 0.0 };
        let rate = pos(self.rate).min(MAX_RATE);
        let live = NodeSpeed {
            model: self.model.clone(),
            model_class: ModelClass::of(&self.model),
            rate,
            fixed_s: pos(self.fixed_s),
            cold_load_s: pos(self.cold_load_s),
            loaded: self.loaded,
            queued_audio_s: pos(self.queued_audio_s),
            samples: self.samples,
            measured_at: self.measured_at,
        };
        if rate > 0.0 {
            live
        } else {
            NodeSpeed { samples: 0, measured_at: 0, ..NodeSpeed { rate: NodeSpeed::assumed("", false).rate, ..live } }
        }
    }

    /// Seconds until a job of `audio_s` is done on this model, without the
    /// way to the node: wait, load (when cold), fixed time, compute.
    pub fn compute_finish_s(&self, audio_s: f64) -> Option<f64> {
        if !self.usable() {
            return None;
        }
        let load = if self.loaded { 0.0 } else { self.cold_load_s.max(0.0) };
        Some(
            (self.queued_audio_s.max(0.0) + audio_s.max(0.0)) / self.rate
                + load
                + self.fixed_s.max(0.0),
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    /// A device of the user.
    Own,
    /// The rented cloud.
    Cloud,
    /// A node of someone else the phone is paired with as a client (a tester
    /// or review node). It is not the user's machine: the caller lists it
    /// only while its own switch is on.
    Foreign,
}

/// One place a job could go, as the submitting device sees it.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Candidate {
    pub id: String,
    pub kind: CandidateKind,
    pub reachable: bool,
    /// The way there: upload time plus latency for this recording, measured
    /// by the submitting device.
    pub path_s: f64,
    pub speeds: Vec<NodeSpeed>,
}

impl Candidate {
    /// Its best model (class first, then finish) and the expected finish on
    /// it; models below `wanted_class` do not count.
    pub fn best(&self, audio_s: f64, wanted_class: Option<ModelClass>) -> Option<(ModelClass, f64)> {
        if !self.reachable {
            return None;
        }
        let path = self.path_s.max(0.0);
        self.speeds
            .iter()
            .filter(|s| wanted_class.is_none_or(|w| s.model_class >= w))
            .filter_map(|s| Some((s.model_class, s.compute_finish_s(audio_s)? + path)))
            .min_by(|a, b| b.0.cmp(&a.0).then(a.1.total_cmp(&b.1)))
    }
}

/// Seconds until `audio_s` of audio is transcribed at the candidate: wait,
/// plus load (when not loaded), plus fixed time, plus audio / rate, plus the
/// way. `None` when it cannot be reached or has no usable model of at least
/// `wanted_class`.
pub fn expected_finish(
    candidate: &Candidate,
    audio_s: f64,
    wanted_class: Option<ModelClass>,
) -> Option<f64> {
    candidate.best(audio_s, wanted_class).map(|b| b.1)
}

/// The candidate to send a job to and its expected finish in seconds: the
/// best model class available, then the earliest finish; on a tie the user's
/// own device. `wanted_class` is a floor (`None`: any). A cloud or foreign
/// candidate counts only with `cloud_enabled`.
pub fn choose(
    candidates: &[Candidate],
    audio_s: f64,
    wanted_class: Option<ModelClass>,
    cloud_enabled: bool,
) -> Option<(&str, f64)> {
    candidates
        .iter()
        // a foreign machine is a candidate only when the caller listed it (its own switch is on)
        .filter(|c| cloud_enabled || c.kind != CandidateKind::Cloud)
        .filter_map(|c| c.best(audio_s, wanted_class).map(|(class, t)| (c, class, t)))
        .min_by(|a, b| {
            b.1.cmp(&a.1)
                .then(a.2.total_cmp(&b.2))
                .then((a.0.kind != CandidateKind::Own).cmp(&(b.0.kind != CandidateKind::Own)))
        })
        .map(|(c, _, t)| (c.id.as_str(), t))
}

/// The numbers are too thin or too old to trust: ask the node again (or
/// run the benchmark).
pub fn needs_probe(speed: &NodeSpeed, now_ms: u64) -> bool {
    speed.samples < MIN_SAMPLES
        || !speed.usable()
        || now_ms.saturating_sub(speed.measured_at) > MAX_AGE_DAYS * 86_400_000
}

fn smooth(old: f64, new: f64, first: bool) -> f64 {
    if first { new } else { old + ALPHA * (new - old) }
}

/// Folds one finished job into the smoothed numbers. `compute_s` is pure
/// compute time (no waiting, no model load). A job of
/// [`RATE_MIN_AUDIO_S`] or more teaches the rate, a shorter one the fixed
/// time (once a rate is known). Nonsense (zero or negative times) is ignored.
pub fn update(speed: &mut NodeSpeed, audio_s: f64, compute_s: f64, now_ms: u64) {
    if !(audio_s.is_finite() && compute_s.is_finite() && audio_s > 0.0 && compute_s > 0.0) {
        return;
    }
    let first_rate = !speed.usable();
    if first_rate && audio_s < RATE_MIN_AUDIO_S {
        // a short job says little about the rate; without one the fixed
        // time cannot be told from the compute time either
        return;
    }
    if audio_s >= RATE_MIN_AUDIO_S {
        // the fixed time is part of what was measured
        let net = (compute_s - speed.fixed_s).max(compute_s * 0.1);
        speed.rate = smooth(speed.rate, audio_s / net, first_rate);
    } else {
        let fixed = (compute_s - audio_s / speed.rate).max(0.0);
        speed.fixed_s = smooth(speed.fixed_s, fixed, speed.samples == 0 || speed.fixed_s == 0.0);
    }
    speed.samples = speed.samples.saturating_add(1);
    speed.measured_at = now_ms;
}

/// Folds a measured model load into the cold-load time.
pub fn update_cold_load(speed: &mut NodeSpeed, load_s: f64) {
    if load_s.is_finite() && load_s >= 0.0 {
        speed.cold_load_s = smooth(speed.cold_load_s, load_s, speed.cold_load_s == 0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speed(model: &str, rate: f64) -> NodeSpeed {
        NodeSpeed { rate, loaded: true, samples: 5, measured_at: 1, ..NodeSpeed::new(model) }
    }

    fn cand(id: &str, kind: CandidateKind, path_s: f64, speeds: Vec<NodeSpeed>) -> Candidate {
        Candidate { id: id.into(), kind, reachable: true, path_s, speeds }
    }

    /// Work PC 3x, home PC 70x, cloud 50x with a 4 s way (the plan's example).
    fn field(home: bool) -> Vec<Candidate> {
        let mut v = vec![
            cand("work", CandidateKind::Own, 0.0, vec![speed("whisper-turbo-q8", 3.0)]),
            cand("cloud", CandidateKind::Cloud, 4.0, vec![speed("whisper-large-v3-turbo", 50.0)]),
        ];
        if home {
            v.insert(1, cand("home", CandidateKind::Own, 0.0, vec![speed("whisper-turbo", 70.0)]));
        }
        v
    }

    fn pick(c: &[Candidate], audio_s: f64, cloud: bool) -> &str {
        choose(c, audio_s, None, cloud).unwrap().0
    }

    #[test]
    fn the_plans_example_with_the_home_pc_on() {
        for audio in [10.0, 300.0, 3600.0] {
            assert_eq!(pick(&field(true), audio, true), "home", "{audio} s");
        }
    }

    #[test]
    fn the_plans_example_without_the_home_pc() {
        let f = field(false);
        assert_eq!(pick(&f, 10.0, true), "work");
        assert_eq!(pick(&f, 300.0, true), "cloud");
        assert_eq!(pick(&f, 3600.0, true), "cloud");
        let (_, t) = choose(&f, 3600.0, None, true).unwrap();
        assert!((t - 76.0).abs() < 0.5, "{t}");
    }

    #[test]
    fn a_cloud_that_is_off_is_never_chosen() {
        let f = field(false);
        for audio in [10.0, 300.0, 3600.0] {
            assert_eq!(pick(&f, audio, false), "work");
        }
        let only_cloud = [f[1].clone()];
        assert_eq!(choose(&only_cloud, 10.0, None, false), None);
    }

    #[test]
    fn an_unreachable_candidate_drops_out() {
        let mut f = field(true);
        f[1].reachable = false;
        assert_eq!(expected_finish(&f[1], 10.0, None), None);
        assert_eq!(pick(&f, 300.0, true), "cloud");
        f.iter_mut().for_each(|c| c.reachable = false);
        assert_eq!(choose(&f, 10.0, None, true), None);
    }

    #[test]
    fn the_model_class_beats_the_speed() {
        let gpu_whisper = cand("gpu", CandidateKind::Own, 0.0, vec![speed("whisper-turbo", 20.0)]);
        let cpu_parakeet = cand("cpu", CandidateKind::Own, 0.0, vec![speed("parakeet-v3-int8", 90.0)]);
        let both = [cpu_parakeet.clone(), gpu_whisper.clone()];
        assert_eq!(pick(&both, 300.0, true), "gpu");
        // asked for explicitly, the faster class is not even considered
        assert_eq!(choose(&[cpu_parakeet], 300.0, Some(ModelClass::WhisperLarge), true), None);
        // a node with both models is rated on the better one
        let mixed = cand(
            "mixed",
            CandidateKind::Own,
            0.0,
            vec![speed("parakeet-v3-int8", 90.0), speed("whisper-turbo", 20.0)],
        );
        let (class, t) = mixed.best(300.0, None).unwrap();
        assert_eq!(class, ModelClass::WhisperLarge);
        assert!((t - 15.0).abs() < 1e-9);
    }

    #[test]
    fn wait_load_and_fixed_time_count() {
        let mut s = speed("whisper-turbo", 10.0);
        s.fixed_s = 1.0;
        s.queued_audio_s = 50.0;
        s.loaded = false;
        s.cold_load_s = 8.0;
        let c = cand("n", CandidateKind::Own, 2.0, vec![s]);
        // (50 + 100) / 10 + 8 + 1 + 2
        assert!((expected_finish(&c, 100.0, None).unwrap() - 26.0).abs() < 1e-9);
    }

    #[test]
    fn an_own_device_wins_a_tie() {
        let c = [
            cand("cloud", CandidateKind::Cloud, 0.0, vec![speed("whisper-turbo", 10.0)]),
            cand("own", CandidateKind::Own, 0.0, vec![speed("whisper-turbo", 10.0)]),
        ];
        assert_eq!(pick(&c, 60.0, true), "own");
    }

    #[test]
    fn a_report_is_fit_to_rate_by_what_the_node_says_of_itself_only_as_far_as_it_may() {
        // the class comes from the model name, whatever the node claims
        let lie = NodeSpeed { model_class: ModelClass::WhisperLarge, ..speed("parakeet-v3-int8", 90.0) };
        assert_eq!(lie.from_report().model_class, ModelClass::of("parakeet-v3-int8"));
        assert_ne!(lie.from_report().model_class, ModelClass::WhisperLarge);
        // an absurd rate is capped, nonsense is zero
        assert_eq!(speed("whisper-turbo", 1e9).from_report().rate, MAX_RATE);
        let nan = NodeSpeed { queued_audio_s: f64::NAN, fixed_s: -3.0, ..speed("whisper-turbo", 10.0) };
        let fit = nan.from_report();
        assert_eq!((fit.queued_audio_s, fit.fixed_s), (0.0, 0.0));
        // a node that has measured nothing yet counts as the slow guess and is still a candidate
        let unmeasured = NodeSpeed { loaded: true, ..NodeSpeed::new("whisper-turbo") };
        let fit = unmeasured.from_report();
        assert_eq!((fit.rate, fit.samples, fit.measured_at), (3.0, 0, 0));
        let c = cand("n", CandidateKind::Own, 0.0, vec![fit]);
        assert!(choose(&[c], 30.0, None, false).is_some());
        // a measured one is left as it is
        assert_eq!(speed("whisper-turbo", 20.0).from_report().rate, 20.0);
    }

    #[test]
    fn an_unmeasured_node_is_no_candidate_until_assumed() {
        let c = cand("n", CandidateKind::Own, 0.0, vec![NodeSpeed::new("whisper-turbo")]);
        assert_eq!(expected_finish(&c, 10.0, None), None);
        let c = cand("n", CandidateKind::Own, 0.0, vec![NodeSpeed::assumed("whisper-turbo", true)]);
        assert!(expected_finish(&c, 30.0, None).is_some());
    }

    #[test]
    fn probing_wants_three_samples_and_fresh_numbers() {
        let day = 86_400_000;
        let mut s = speed("whisper-turbo", 10.0);
        s.samples = 2;
        s.measured_at = 100 * day;
        assert!(needs_probe(&s, 100 * day));
        s.samples = 3;
        assert!(!needs_probe(&s, 100 * day + 1));
        assert!(!needs_probe(&s, (100 + MAX_AGE_DAYS) * day));
        assert!(needs_probe(&s, (101 + MAX_AGE_DAYS) * day));
        assert!(needs_probe(&NodeSpeed::new("x"), 0));
    }

    #[test]
    fn long_jobs_teach_the_rate_short_ones_the_fixed_time() {
        let mut s = NodeSpeed::new("whisper-turbo");
        // 60 s of audio in 1 s of compute: 60x
        update(&mut s, 60.0, 1.0, 10);
        assert!((s.rate - 60.0).abs() < 1e-9);
        assert_eq!(s.samples, 1);
        // a 2 s clip taking 0.5 s: 2/60 s of it is compute, the rest fixed
        update(&mut s, 2.0, 0.5, 20);
        assert!((s.fixed_s - (0.5 - 2.0 / 60.0)).abs() < 1e-9);
        assert!((s.rate - 60.0).abs() < 1e-9, "a short job leaves the rate alone");
        // a slower long job moves the rate part of the way
        let fixed = s.fixed_s;
        update(&mut s, 100.0, 100.0 / 30.0 + fixed, 30);
        assert!(s.rate < 60.0 && s.rate > 30.0, "{}", s.rate);
        assert_eq!((s.samples, s.measured_at), (3, 30));
        // nonsense changes nothing
        let before = s.clone();
        update(&mut s, 0.0, 1.0, 40);
        let mut fresh = NodeSpeed::new("x");
        update(&mut fresh, 3.0, 1.0, 40);
        assert_eq!(fresh, NodeSpeed::new("x"), "a short job alone gives no rate");
        update(&mut s, 10.0, f64::NAN, 40);
        update(&mut s, 10.0, -1.0, 40);
        assert_eq!(s, before);
    }

    #[test]
    fn classes_of_the_known_models() {
        use ModelClass::*;
        for (name, class) in [
            ("whisper-turbo-q8", WhisperLarge),
            ("whisper-turbo", WhisperLarge),
            ("whisper-large-v3-turbo", WhisperLarge),
            ("large-v3", WhisperLarge),
            ("canary-1b-v2-int8", Canary),
            ("cohere-transcribe-int8", Canary),
            ("whisper-medium", WhisperMedium),
            ("parakeet-v3-int8", Parakeet),
            ("whisper-small", WhisperSmall),
            ("tiny", Unknown),
        ] {
            assert_eq!(ModelClass::of(name), class, "{name}");
        }
        assert!(WhisperLarge > Canary && Canary > WhisperMedium && WhisperMedium > Parakeet);
    }

    #[test]
    fn json_is_forgiving() {
        let s: NodeSpeed = serde_json::from_str(r#"{"model":"parakeet-v3-int8"}"#).unwrap();
        assert_eq!(s.rate, 0.0);
        let s: NodeSpeed =
            serde_json::from_str(r#"{"model":"x","model_class":"from_the_future"}"#).unwrap();
        assert_eq!(s.model_class, ModelClass::Unknown);
    }
}
