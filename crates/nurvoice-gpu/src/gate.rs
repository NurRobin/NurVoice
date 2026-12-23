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
/// After our own work the GPU has to be quiet without a break for this long
/// before anything known from before counts again. The load of a game drops
/// below the threshold every now and then, but rarely for so long.
const FRESH: Duration = Duration::from_millis(1200);
/// A momentary value can still show load that ended this long ago.
const MOMENTARY: Duration = Duration::from_secs(1);

/// Quiet time proven up to now, and the part of it since our own last work.
#[derive(Clone, Copy, Debug, Default)]
struct Quiet {
    total: Duration,
    fresh: Duration,
}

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
    /// Without driver history: the last quiet reading and what it proved.
    seen: Option<(Instant, Quiet)>,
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
        let age = self.own.others(at, now);
        if age >= window {
            self.last_busy = None;
            return None;
        }
        Some((age, pct))
    }

    /// Whether others must have caused a reading above the threshold, even if
    /// our own work took all of the GPU while it ran.
    fn foreign(&self, now: Instant, pct: u32, span: Duration, threshold: u32) -> bool {
        if span.is_zero() {
            return !self.own.ran(now.checked_sub(MOMENTARY).unwrap_or(now), now);
        }
        let others = self.own.others(now.checked_sub(span).unwrap_or(now), now);
        let rest = span.as_secs_f64() * f64::from(pct) - (span - others).as_secs_f64() * 100.0;
        rest > 0.0 && rest >= others.as_secs_f64() * f64::from(threshold)
    }

    /// What a quiet reading without driver history adds. `span` is what a rate
    /// counter measured, zero for a momentary value.
    fn extend(&mut self, now: Instant, pct: u32, span: Duration, p: Policy) -> Quiet {
        let regular = p.poll + JITTER;
        // Such a reading is an average, and that of a changing load is often
        // just below the threshold. It takes more of those to be sure.
        let weight = if pct < p.threshold / 2 { 1 } else { 4 };
        let clean = span <= regular && !self.own.ran(now.checked_sub(span).unwrap_or(now), now);
        let mut quiet = Quiet {
            total: span,
            fresh: if clean { span / weight } else { Duration::ZERO },
        };
        if let Some((at, before)) = self.seen {
            let gap = now.saturating_duration_since(at);
            let others = self.own.others(at, now);
            let ran = self.own.ran(at, now);
            let (joined, measured) = if span.is_zero() {
                (gap <= regular, others)
            } else {
                (gap.abs_diff(span) <= JITTER, span)
            };
            if joined {
                quiet.total = before.total + measured;
                if clean && !ran {
                    quiet.fresh = before.fresh + measured / weight;
                }
            } else if ran && gap <= MEMORY && others <= MAX_GAP {
                quiet.total = before.total + span;
            }
        }
        self.seen = Some((now, quiet));
        quiet
    }

    pub(crate) fn observe(&mut self, now: Instant, mut p: Policy, reading: &GpuReading) {
        // Keep PDH intervals below the one-minute staleness limit even for
        // large user-configured poll intervals.
        p.poll = p.poll.min(MAX_GAP);
        let seconds = p.window.as_secs_f64().ceil() as u64;
        let busy = |pct| format!("GPU busy: {pct} % in the last {seconds} s");
        let (s, span, past) = match reading {
            GpuReading::Unmetered => {
                self.pause();
                self.seen = None;
                // Losing the device cannot revoke an already observed block.
                if let Some((_, pct)) = self.recent_load(now, p.window) {
                    self.next = Some(now + p.poll);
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
        self.next = Some(now + p.poll);
        self.busy_pct = None;
        self.reason = None;
        if let Some(load) = past.iter().find(|l| !l.own && l.util_pct >= p.threshold) {
            let at = now.checked_sub(load.age).unwrap_or(now);
            if self.last_busy.is_none_or(|(last, _)| at > last) {
                self.last_busy = Some((at, load.util_pct));
            }
        }
        let high = s.util_pct >= p.threshold;
        if high && self.foreign(now, s.util_pct, span, p.threshold) {
            self.last_busy = Some((now, s.util_pct));
            self.seen = None;
            self.idle = None;
            self.busy_pct = Some(s.util_pct);
            self.reason = Some(busy(s.util_pct));
            return;
        }
        let quiet = if past.len() > 1 {
            self.seen = None;
            coverage(past, p.threshold)
        } else if high {
            // Keep what was known until our own load has left the readings.
            let total = self.seen.map_or(Duration::ZERO, |(_, quiet)| quiet.total);
            Quiet {
                total,
                fresh: Duration::ZERO,
            }
        } else {
            self.extend(now, s.util_pct, span, p)
        };
        let mut idle = quiet.total;
        if let Some((age, pct)) = self.recent_load(now, p.window) {
            idle = idle.min(age);
            self.busy_pct = Some(pct);
            self.reason = Some(busy(pct));
        }
        self.idle = Some(idle);
        let fresh = FRESH.min(p.window);
        if s.mem_free_mb < p.min_free_mb {
            self.busy_pct = None;
            self.reason = Some(format!(
                "GPU memory: {} MiB free, {} MiB needed",
                s.mem_free_mb, p.min_free_mb
            ));
        } else if idle < p.window {
            self.reason
                .get_or_insert_with(|| format!("Checking GPU idle time ({seconds} s)"));
            self.next = Some(now + p.poll.min((p.window - idle).max(Duration::from_secs(1))));
        } else if quiet.fresh < fresh {
            self.reason = Some("Measuring GPU load".into());
            // A counter measures from one poll to the next. The other readings
            // have to be looked at often enough to see the load change.
            let step = if span.is_zero() {
                Duration::from_millis(200)
            } else {
                FRESH
            };
            self.next = Some(now + step);
        } else {
            self.pause();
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
fn coverage(past: &[GpuPast], threshold: u32) -> Quiet {
    // Estimate cadence from the driver, not the age of the newest sample.
    // Missing a 200 ms sample must also break coverage on fast cards.
    let mut periods: Vec<_> = past.windows(2).map(|w| w[1].age.saturating_sub(w[0].age)).collect();
    if periods.is_empty() {
        return Quiet::default();
    }
    let mid = periods.len() / 2;
    let cadence = (*periods.select_nth_unstable(mid).1).min(Duration::from_secs(1));
    let gap = cadence + cadence / 2;
    let (mut end, mut total, mut fresh) = (Duration::ZERO, Duration::ZERO, None);
    for s in past {
        let step = s.age.saturating_sub(end);
        if step > gap {
            break;
        }
        if s.own && s.util_pct >= threshold {
            fresh = fresh.or(Some(total));
        } else {
            total += step;
        }
        end = s.age;
    }
    Quiet {
        total,
        fresh: fresh.unwrap_or(total),
    }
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
        assert_eq!(coverage(&[past(secs(5), 1)], 50).total, Duration::ZERO);
        assert_eq!(coverage(&[], 50).total, Duration::ZERO);
        let fast: Vec<_> = (0..100)
            .filter(|i| *i != 8)
            .map(|i| past(Duration::from_millis(i * 200), 0))
            .collect();
        assert_eq!(coverage(&fast, 50).total, Duration::from_millis(1400));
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
                own: ours,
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
        for (ms, busy) in [(7000, None), (7900, None), (8000, Some(90))] {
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

    /// Observes until a job is admitted; how long it waited, at most 100 s.
    fn wait(g: &mut Gate, start: Instant, reading: impl Fn(Duration) -> GpuReading) -> Option<Duration> {
        let mut now = start;
        let mut last = start;
        while now < start + secs(100) {
            g.observe(now, Policy::default(), &reading(now - last));
            last = now;
            match g.next {
                Some(next) => now = next,
                None => return Some(now - start),
            }
        }
        None
    }

    #[test]
    fn without_history_a_quiet_minute_survives_our_own_run() {
        let t = Instant::now() + secs(1000);
        for (gap, short) in [(0, true), (3, true), (13, true), (45, false)] {
            let own = OwnLoad::default();
            let mut g = admitted(&own, t, || GpuReading::Current(sample(5)));
            run(&own, t, t + secs(100));
            let waited = wait(&mut g, t + secs(100 + gap), |_| GpuReading::Current(sample(5))).unwrap();
            assert_eq!(waited <= Duration::from_millis(1500), short, "{gap}: {waited:?}");
        }
        // Without a run in between the gap stays a gap.
        let mut g = admitted(&OwnLoad::default(), t, || GpuReading::Current(sample(5)));
        assert!(wait(&mut g, t + secs(13), |_| GpuReading::Current(sample(5))).unwrap() >= secs(60));
        // Foreign load ends the credit.
        let own = OwnLoad::default();
        let mut g = admitted(&own, t, || GpuReading::Current(sample(5)));
        run(&own, t, t + secs(5));
        g.observe(t + secs(10), Policy::default(), &GpuReading::Current(sample(90)));
        assert_eq!(g.busy_pct, Some(90));
        assert!(wait(&mut g, t + secs(20), |_| GpuReading::Current(sample(5))).unwrap() >= secs(50));
    }

    #[test]
    fn rate_counters_subtract_no_more_than_we_can_have_caused() {
        let t = Instant::now() + secs(1000);
        let quiet = || GpuReading::Counter(sample(5), secs(1));
        // Length of the run, when the next job arrives, the average since the
        // run began, what others show afterwards, and whether it is blocked
        // at once, soon or not at all.
        for (length, arrives, average, then, busy) in [
            (1, 9, Some(15), 5, None),
            (1, 40, Some(7), 5, None),
            (9, 13, Some(75), 5, None),
            (100, 113, None, 5, None),
            // 2 of 15 seconds cannot explain 85 %, 9 of 13 can explain 80 %.
            (2, 15, Some(85), 20, Some((0, 85))),
            (9, 13, Some(80), 90, Some((1200, 90))),
            (1, 40, Some(40), 90, Some((1200, 90))),
            (100, 113, None, 90, Some((1000, 90))),
        ] {
            let own = OwnLoad::default();
            let mut g = admitted(&own, t, quiet);
            run(&own, t, t + secs(length));
            let start = t + secs(arrives);
            let mut blocked = None;
            let waited = wait(&mut g, start, |span| match average {
                Some(pct) if span.is_zero() => GpuReading::Counter(sample(pct), secs(arrives)),
                None if span.is_zero() => GpuReading::Stale,
                _ => GpuReading::Counter(sample(then), span),
            });
            if busy.is_some() {
                let mut again = admitted(&own, t, quiet);
                let first = average.map_or(GpuReading::Stale, |pct| GpuReading::Counter(sample(pct), secs(arrives)));
                again.observe(start, Policy::default(), &first);
                let mut ms = 0;
                if again.busy_pct.is_none() {
                    let next = again.next.unwrap();
                    again.observe(
                        next,
                        Policy::default(),
                        &GpuReading::Counter(sample(then), next - start),
                    );
                    ms = (next - start).as_millis();
                }
                blocked = again.busy_pct.map(|pct| (ms, pct));
            }
            assert_eq!(blocked, busy, "{length} {arrives}");
            let short = waited.is_some_and(|w| w <= Duration::from_millis(2300));
            assert_eq!(short, busy.is_none(), "{length} {arrives}: {waited:?}");
        }
    }

    #[test]
    fn a_middling_average_has_to_last_longer_than_a_low_one() {
        let t = Instant::now() + secs(1000);
        for (pct, limits) in [(20, 1000..=1500), (40, 4000..=5000)] {
            let own = OwnLoad::default();
            let mut g = admitted(&own, t, || GpuReading::Counter(sample(5), secs(1)));
            run(&own, t, t + secs(5));
            let waited = wait(&mut g, t + secs(6), |span| match span.is_zero() {
                true => GpuReading::Counter(sample(90), secs(6)),
                false => GpuReading::Counter(sample(pct), span),
            });
            assert!(limits.contains(&waited.unwrap().as_millis()), "{pct} %: {waited:?}");
        }
    }
}
