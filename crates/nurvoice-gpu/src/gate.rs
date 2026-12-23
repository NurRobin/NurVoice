use std::time::{Duration, Instant};

use nurvoice_base::ports::{GpuPast, GpuProbe, GpuReading, GpuSample};
use serde::{Deserialize, Serialize};

use crate::own::{MEMORY, OwnLoad};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuWait {
    #[default]
    Idle,
    Never,
}

impl GpuWait {
    pub fn bypass(self, forced: bool, batch: bool) -> bool {
        forced || batch || self == Self::Never
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Policy {
    pub threshold: u32,
    pub min_free_mb: u64,
    pub window: Duration,
    pub poll: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            threshold: 50,
            min_free_mb: 2560,
            window: Duration::from_secs(60),
            poll: Duration::from_secs(10),
        }
    }
}

impl Policy {
    /// A memory shortage may pass, but a limit above capacity never will.
    pub fn check_capacity(self, sample: GpuSample) -> anyhow::Result<()> {
        let total = sample.mem_free_mb.saturating_add(sample.mem_used_mb);
        anyhow::ensure!(
            total >= self.min_free_mb,
            "gpu_min_free_vram_mb is {} MiB, but the GPU only has {total} MiB",
            self.min_free_mb
        );
        Ok(())
    }
}

/// Longest unobserved time around our own work that still joins the
/// observations on both sides, the same as the longest poll interval.
const MAX_GAP: Duration = Duration::from_secs(30);
/// Allow ordinary wake-up jitter, not a missed observation.
const JITTER: Duration = Duration::from_millis(250);

/// The polling deadline belongs to the queue. A busy observation belongs to
/// the GPU and survives interruptions, empty queues and driver release.
///
/// The time of our own work ([`OwnLoad`]) is cut out of the lookback: what
/// was known before a run still counts after it, load as well as quiet.
#[derive(Default, Debug)]
pub struct Gate {
    pub idle: Option<Duration>,
    pub reason: Option<String>,
    /// Numeric evidence for the current busy reason, including a sample
    /// from the lookback window rather than just the latest reading.
    pub busy_pct: Option<u32>,
    pub next: Option<Instant>,
    last_busy: Option<(Instant, u32)>,
    /// Without driver history: the last quiet reading and the quiet time
    /// proven up to it.
    seen: Option<(Instant, Duration)>,
    own: OwnLoad,
}

impl Gate {
    pub fn new(own: OwnLoad) -> Self {
        Self { own, ..Self::default() }
    }

    pub fn pause(&mut self) {
        self.next = None;
        self.reason = None;
        self.busy_pct = None;
        self.idle = None;
    }

    /// Foreign load within the window and how long ago it was.
    fn recent_load(&mut self, now: Instant, window: Duration) -> Option<(Duration, u32)> {
        let (at, pct) = self.last_busy?;
        let age = self.own.others_since(at, now);
        if age >= window {
            self.last_busy = None;
            return None;
        }
        Some((age, pct))
    }

    /// Quiet time proven by a quiet reading without driver history. `span` is
    /// what a rate counter measured, zero for a momentary value.
    fn extend(&mut self, now: Instant, span: Duration, poll: Duration) -> Duration {
        let quiet = self.seen.map_or(span, |(at, quiet)| {
            let gap = now.saturating_duration_since(at);
            let others = self.own.others_since(at, now);
            if span.is_zero() && gap <= poll + JITTER {
                quiet + others
            } else if !span.is_zero() && gap.abs_diff(span) <= JITTER {
                quiet + span
            } else if self.own.ran(at, now) && gap <= MEMORY && others <= MAX_GAP {
                quiet + span.min(gap)
            } else {
                span
            }
        });
        self.seen = Some((now, quiet));
        quiet
    }

    pub(crate) fn observe(&mut self, now: Instant, p: Policy, reading: &GpuReading) {
        // Keep PDH intervals below the one-minute staleness limit even for
        // large user-configured poll intervals.
        let poll = p.poll.min(MAX_GAP);
        let seconds = p.window.as_secs_f64().ceil() as u64;
        let busy = |pct| format!("GPU busy: {pct} % in the last {seconds} s");
        let (s, span, past) = match reading {
            GpuReading::Unmetered => {
                self.pause();
                self.seen = None;
                // Losing the device cannot revoke an already observed block.
                if let Some((_, pct)) = self.recent_load(now, p.window) {
                    self.next = Some(now + poll);
                    self.busy_pct = Some(pct);
                    self.reason = Some(busy(pct));
                }
                return;
            }
            GpuReading::Priming | GpuReading::Stale => {
                if matches!(reading, GpuReading::Stale) {
                    self.idle = None;
                }
                self.busy_pct = None;
                self.next = Some(now + Duration::from_secs(1));
                self.reason = Some("Measuring GPU load".into());
                return;
            }
            GpuReading::Current(s) => (s, Duration::ZERO, &[][..]),
            GpuReading::Counter(s, span) => (s, *span, &[][..]),
            GpuReading::History(s, past) => (s, Duration::ZERO, &past[..]),
        };
        self.next = Some(now + poll);
        self.busy_pct = None;
        self.reason = None;
        if let Some(load) = past.iter().find(|l| !l.own && l.util_pct >= p.threshold) {
            let at = now.checked_sub(load.age).unwrap_or(now);
            if self.last_busy.is_none_or(|(last, _)| at > last) {
                self.last_busy = Some((at, load.util_pct));
            }
        }
        // When to measure again because this reading cannot decide.
        let mut retry = None;
        if s.util_pct >= p.threshold {
            // A counter measures from one poll to the next, so the next one is
            // free of our load. A momentary value shows it a while longer.
            retry = if span.is_zero() {
                self.own
                    .clear_at(now)
                    .map(|clear| clear.min(now + Duration::from_millis(500)))
            } else {
                let from = now.checked_sub(span).unwrap_or(now);
                self.own.ran(from, now).then(|| now + Duration::from_secs(1))
            };
            if retry.is_none() {
                self.last_busy = Some((now, s.util_pct));
                self.seen = None;
                self.idle = None;
                self.busy_pct = Some(s.util_pct);
                self.reason = Some(busy(s.util_pct));
                return;
            }
        }
        let mut quiet = if past.len() > 1 {
            self.seen = None;
            coverage(past, p.threshold)
        } else if retry.is_some() {
            Duration::ZERO
        } else {
            self.extend(now, span, poll)
        };
        if span > poll + JITTER {
            // The average over a long interval can hide load that just began.
            retry = Some(now + Duration::from_secs(1));
        }
        if let Some((age, pct)) = self.recent_load(now, p.window) {
            quiet = quiet.min(age);
            self.busy_pct = Some(pct);
            self.reason = Some(busy(pct));
        }
        self.idle = Some(quiet);
        if s.mem_free_mb < p.min_free_mb {
            self.busy_pct = None;
            self.reason = Some(format!(
                "GPU memory: {} MiB free, {} MiB needed",
                s.mem_free_mb, p.min_free_mb
            ));
        } else if quiet >= p.window && retry.is_none() {
            self.pause();
        } else {
            let regular = now + poll.min(p.window.saturating_sub(quiet).max(Duration::from_secs(1)));
            self.next = retry.filter(|_| self.reason.is_none()).or(Some(regular));
            self.reason
                .get_or_insert_with(|| format!("Checking GPU idle time ({seconds} s)"));
        }
    }

    pub fn poll(&mut self, probe: &mut dyn GpuProbe, policy: Policy) -> anyhow::Result<Option<GpuSample>> {
        let reading = probe.queue_sample().inspect_err(|_| self.pause())?;
        let mut policy = policy;
        if let Some(limit) = probe.poll_limit() {
            policy.poll = policy.poll.min(limit);
        }
        self.observe(Instant::now(), policy, &reading);
        Ok(match reading {
            GpuReading::Current(s) | GpuReading::History(s, _) | GpuReading::Counter(s, _) => Some(s),
            _ => None,
        })
    }
}

/// Ages are ordered newest first. Only the uninterrupted tail counts. A
/// delayed poll or suspend must not turn missing samples into quiet time.
/// Samples showing our own load keep the tail together without adding to it.
fn coverage(past: &[GpuPast], threshold: u32) -> Duration {
    // Estimate cadence from the driver, not the age of the newest sample.
    // Missing a 200 ms sample must also break coverage on fast cards.
    let mut periods: Vec<_> = past.windows(2).map(|w| w[1].age.saturating_sub(w[0].age)).collect();
    if periods.is_empty() {
        return Duration::ZERO;
    }
    let mid = periods.len() / 2;
    let cadence = (*periods.select_nth_unstable(mid).1).min(Duration::from_secs(1));
    let gap = cadence + cadence / 2;
    let (mut end, mut quiet) = (Duration::ZERO, Duration::ZERO);
    for s in past {
        let step = s.age.saturating_sub(end);
        if step > gap {
            break;
        }
        if !s.own || s.util_pct < threshold {
            quiet += step;
        }
        end = s.age;
    }
    quiet
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }
    fn sample(util_pct: u32) -> GpuSample {
        GpuSample {
            util_pct,
            mem_used_mb: 0,
            mem_free_mb: 2560,
        }
    }
    fn past(age: Duration, util_pct: u32) -> GpuPast {
        GpuPast {
            age,
            util_pct,
            own: false,
        }
    }
    fn history(seconds: u64) -> GpuReading {
        GpuReading::History(sample(20), (0..=seconds).map(|age| past(secs(age), 49)).collect())
    }

    #[test]
    fn cold_start_credits_only_the_continuous_tail() {
        let now = Instant::now();
        let mut g = Gate::default();
        let p = Policy::default();
        for age in [14, 26, 38, 50, 59, 60] {
            g.observe(now + secs(age), p, &history(age));
            assert_eq!(g.next.is_none(), age == 60);
            if age == 14 {
                assert_eq!(g.idle, Some(secs(14)));
            }
        }
        let mut gap = history(60);
        if let GpuReading::History(_, samples) = &mut gap {
            samples.remove(9);
        }
        g.observe(now, p, &gap);
        assert_eq!(g.idle, Some(secs(8)));
        assert_eq!(coverage(&[past(secs(5), 1)], 50), Duration::ZERO);
        assert_eq!(coverage(&[], 50), Duration::ZERO);
        let fast: Vec<_> = (0..100)
            .filter(|i| *i != 8)
            .map(|i| past(Duration::from_millis(i * 200), 0))
            .collect();
        assert_eq!(coverage(&fast, 50), Duration::from_millis(1400));
    }

    #[test]
    fn a_dictation_or_driver_release_does_not_forget_load() {
        let now = Instant::now();
        let p = Policy::default();
        let mut g = Gate::default();
        let mut load = history(60);
        if let GpuReading::History(_, samples) = &mut load {
            samples[20].util_pct = 72;
            samples[50].util_pct = 99;
        }
        g.observe(now, p, &load);
        assert_eq!(g.reason.as_deref(), Some("GPU busy: 72 % in the last 60 s"));
        assert_eq!(g.busy_pct, Some(72));
        g.pause();
        assert!(g.next.is_none());
        g.observe(now + secs(39), p, &history(60));
        assert_eq!(g.next, Some(now + secs(40)));
        g.observe(now + secs(40), p, &history(60));
        assert!(g.next.is_none());
        let mut restarted = Gate::default();
        restarted.observe(now + secs(20), p, &history(14));
        assert!(restarted.next.is_some());
    }

    #[test]
    fn current_load_and_vram_override_idle_history() {
        for s in [
            sample(50),
            GpuSample {
                mem_free_mb: 2559,
                ..sample(5)
            },
        ] {
            let mut g = Gate::default();
            let mut h = history(61);
            if let GpuReading::History(current, _) = &mut h {
                *current = s;
            }
            g.observe(Instant::now(), Policy::default(), &h);
            assert!(g.next.is_some());
        }
    }

    #[test]
    fn without_history_only_current_observations_count() {
        let now = Instant::now();
        let mut g = Gate::default();
        let p = Policy::default();
        g.observe(now, p, &GpuReading::Unmetered);
        assert!(g.next.is_none());
        for n in (0..=60).step_by(10) {
            g.observe(now + secs(n), p, &GpuReading::Current(sample(10)));
            assert_eq!(g.next.is_none(), n == 60);
        }
    }

    #[test]
    fn two_current_readings_75_seconds_apart_do_not_prove_a_minute() {
        let now = Instant::now();
        let p = Policy::default();
        let mut g = Gate::default();
        for n in [0, 75] {
            g.observe(now + secs(n), p, &GpuReading::Current(sample(5)));
            assert_eq!(g.idle, Some(Duration::ZERO));
            assert!(g.next.is_some());
        }
        for n in (85..=135).step_by(10) {
            g.observe(now + secs(n), p, &GpuReading::Current(sample(5)));
            assert_eq!(g.next.is_none(), n == 135);
        }
    }

    #[test]
    fn stale_counters_do_not_join_50_and_10_seconds_across_an_80_second_gap() {
        let now = Instant::now();
        let p = Policy {
            poll: secs(120),
            ..Policy::default()
        };
        let mut g = Gate::default();
        g.observe(now, p, &GpuReading::Priming);
        g.observe(now + secs(1), p, &GpuReading::Counter(sample(10), secs(1)));
        assert_eq!(g.next, Some(now + secs(31)));
        g.observe(now + secs(31), p, &GpuReading::Counter(sample(10), secs(30)));
        g.observe(now + secs(50), p, &GpuReading::Counter(sample(10), secs(19)));
        assert_eq!(g.idle, Some(secs(50)));
        g.observe(now + secs(50), p, &GpuReading::Priming);
        assert_eq!(g.idle, Some(secs(50)));
        g.observe(now + secs(130), p, &GpuReading::Stale);
        assert_eq!(g.idle, None);
        g.observe(now + secs(140), p, &GpuReading::Counter(sample(10), secs(10)));
        assert_eq!(g.idle, Some(secs(10)));
        assert!(g.next.is_some());
    }

    #[test]
    fn an_impossible_vram_limit_is_not_a_temporary_shortage() {
        let p = Policy::default();
        let mut s = GpuSample {
            mem_free_mb: 1024,
            mem_used_mb: 1024,
            ..sample(0)
        };
        assert!(p.check_capacity(s).unwrap_err().to_string().contains("2048"));
        s.mem_used_mb = 1536;
        assert!(p.check_capacity(s).is_ok());
    }

    #[test]
    fn only_forced_batch_and_never_bypass_the_probe() {
        assert!(!GpuWait::default().bypass(false, false));
        assert!(GpuWait::Idle.bypass(true, false));
        assert!(GpuWait::Idle.bypass(false, true));
        assert!(GpuWait::Never.bypass(false, false));
    }

    /// Driver history at `now`, one sample per second for `len` seconds.
    /// `foreign` gives the load of others by age, our own runs add 100 %.
    fn mixed(own: &OwnLoad, now: Instant, len: u64, foreign: impl Fn(u64) -> u32) -> GpuReading {
        let load = |age| {
            let at = now - secs(age);
            let ours = own.ran(at - secs(1), at);
            GpuPast {
                age: secs(age),
                util_pct: if ours { 100 } else { foreign(age) },
                own: own.covers(at),
            }
        };
        let samples: Vec<_> = (0..=len).map(load).collect();
        GpuReading::History(sample(samples[0].util_pct), samples)
    }

    fn run(own: &OwnLoad, from: Instant, to: Instant) {
        own.begin_at(from);
        own.end_at(to);
    }

    #[test]
    fn our_own_run_does_not_delay_the_next_job() {
        let t = Instant::now() + secs(1000);
        let p = Policy::default();
        let own = OwnLoad::default();
        let mut g = Gate::new(own.clone());
        run(&own, t, t + secs(5));
        // Right after the run the card still shows it.
        let mut now = t + secs(5);
        loop {
            g.observe(now, p, &mixed(&own, now, 80, |_| 5));
            assert_eq!(g.busy_pct, None);
            let Some(next) = g.next else { break };
            now = next;
            assert!(now <= t + secs(8), "waited {:?}", now - t - secs(5));
        }
        // Any later there is nothing to wait for.
        for later in [8, 18, 40, 100] {
            let mut g = Gate::new(own.clone());
            g.observe(t + secs(later), p, &mixed(&own, t + secs(later), 80, |_| 5));
            assert!(g.next.is_none(), "{later}: {:?}", g.reason);
        }
    }

    #[test]
    fn foreign_load_around_our_own_run_still_blocks() {
        let t = Instant::now() + secs(1000);
        let p = Policy::default();
        let now = t + secs(20);
        // The run lasts from 20 to 13 seconds ago.
        type Load = fn(u64) -> u32;
        let cases: [(&str, Load, bool); 5] = [
            ("none", |_| 5, false),
            ("before", |age| if (25..40).contains(&age) { 90 } else { 5 }, true),
            ("before and still there", |age| if age < 40 { 90 } else { 5 }, true),
            ("since the run", |age| if age < 17 { 90 } else { 5 }, true),
            ("after", |age| if (4..7).contains(&age) { 90 } else { 5 }, true),
        ];
        for (name, load, blocked) in cases {
            let own = OwnLoad::default();
            run(&own, t, t + secs(7));
            let mut g = Gate::new(own.clone());
            g.observe(now, p, &mixed(&own, now, 80, load));
            assert_eq!(g.next.is_some(), blocked, "{name}");
            assert_eq!(g.busy_pct, blocked.then_some(90), "{name}");
        }
        // Load that began during the run and goes on counts once the last
        // reading that may contain ours has passed.
        let own = OwnLoad::default();
        run(&own, t, t + secs(7));
        let mut g = Gate::new(own.clone());
        for (ms, busy) in [(7000, None), (8000, None), (9250, Some(90))] {
            let now = t + Duration::from_millis(ms);
            g.observe(now, p, &GpuReading::History(sample(90), vec![]));
            assert_eq!(g.busy_pct, busy);
            assert!(g.next.is_some());
        }
    }

    #[test]
    fn a_long_run_neither_erases_what_was_known_nor_counts_as_quiet() {
        let t = Instant::now() + secs(10_000);
        let p = Policy::default();
        for (length, load_before, waits) in [(300, 5, false), (300, 90, true), (660, 5, true)] {
            let own = OwnLoad::default();
            run(&own, t - secs(length), t);
            let mut g = Gate::new(own.clone());
            let mut waited = 0;
            loop {
                let now = t + secs(4 + waited);
                // The ring keeps at most ten minutes.
                let len = (length + 64 + waited).min(600);
                g.observe(
                    now,
                    p,
                    &mixed(&own, now, len, |age| if age > waited + 4 { load_before } else { 5 }),
                );
                if g.next.is_none() {
                    break;
                }
                waited += 1;
            }
            assert_eq!(waited > 0, waits, "{length} s, {load_before} % before: {waited} s");
            assert!(waited <= 60, "{waited}");
        }
    }

    #[test]
    fn frequent_dictations_do_not_restart_the_wait() {
        let t = Instant::now() + secs(1000);
        let p = Policy {
            poll: secs(5),
            ..Policy::default()
        };
        let own = OwnLoad::default();
        let mut g = Gate::new(own.clone());
        // No driver history, and a dictation of one second every ten seconds.
        for n in 0..12 {
            let start = t + secs(10 * n);
            g.observe(start, p, &GpuReading::Current(sample(5)));
            g.observe(start + secs(5), p, &GpuReading::Current(sample(5)));
            if g.next.is_none() {
                assert!((6..=11).contains(&n), "{n}");
                return;
            }
            g.pause();
            run(&own, start + secs(6), start + secs(7));
        }
        panic!("never admitted: {:?}", g.reason);
    }

    /// Proves a quiet minute with the readings of one kind, as a first job does.
    fn admitted(own: &OwnLoad, t: Instant, reading: impl Fn() -> GpuReading) -> Gate {
        let mut g = Gate::new(own.clone());
        for n in 0..=60 {
            g.observe(
                t - secs(60 - n),
                Policy {
                    poll: secs(1),
                    ..Policy::default()
                },
                &reading(),
            );
        }
        assert!(g.next.is_none());
        g
    }

    #[test]
    fn without_history_a_quiet_minute_survives_our_own_run() {
        let t = Instant::now() + secs(1000);
        let p = Policy::default();
        // (seconds from the run to the next job, admitted at once)
        for (gap, at_once) in [(3, true), (13, true), (45, false)] {
            let own = OwnLoad::default();
            let mut g = admitted(&own, t, || GpuReading::Current(sample(5)));
            run(&own, t, t + secs(100));
            let now = t + secs(100 + gap);
            g.observe(now, p, &GpuReading::Current(sample(5)));
            assert_eq!(g.next.is_none(), at_once, "{gap}");
        }
        // Without a run in between the gap stays a gap.
        let mut g = admitted(&OwnLoad::default(), t, || GpuReading::Current(sample(5)));
        g.observe(t + secs(13), p, &GpuReading::Current(sample(5)));
        assert!(g.next.is_some());
        // Foreign load ends the credit.
        let own = OwnLoad::default();
        let mut g = admitted(&own, t, || GpuReading::Current(sample(5)));
        run(&own, t, t + secs(5));
        g.observe(t + secs(10), p, &GpuReading::Current(sample(90)));
        assert_eq!(g.busy_pct, Some(90));
        g.observe(t + secs(20), p, &GpuReading::Current(sample(5)));
        assert!(g.next.is_some());
    }

    #[test]
    fn rate_counters_do_not_blame_others_for_our_own_run() {
        let t = Instant::now() + secs(1000);
        let p = Policy::default();
        let quiet = || GpuReading::Counter(sample(5), secs(1));
        // Length of the run, then the reading that spans it when the next job
        // arrives, and whether others still load the card afterwards.
        for (length, arrives, first, then) in [
            (1, 9, GpuReading::Counter(sample(15), secs(9)), 5),
            (1, 40, GpuReading::Counter(sample(7), secs(40)), 5),
            (9, 13, GpuReading::Counter(sample(75), secs(13)), 5),
            (100, 113, GpuReading::Stale, 5),
            (9, 13, GpuReading::Counter(sample(99), secs(13)), 90),
            (1, 40, GpuReading::Counter(sample(40), secs(40)), 90),
            (100, 113, GpuReading::Stale, 90),
        ] {
            let own = OwnLoad::default();
            let mut g = admitted(&own, t, quiet);
            run(&own, t, t + secs(length));
            let now = t + secs(arrives);
            g.observe(now, p, &first);
            if let Some(next) = g.next {
                assert_eq!(next, now + secs(1), "one short measurement decides");
                assert_eq!(g.busy_pct, None);
                g.observe(next, p, &GpuReading::Counter(sample(then), secs(1)));
            }
            assert_eq!(g.busy_pct, (then == 90).then_some(90));
            assert_eq!(g.next.is_some(), then == 90, "{length} {arrives} {:?}", g.reason);
        }
    }
}
