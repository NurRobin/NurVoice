use std::time::{Duration, Instant};

use nurvoice_base::ports::{GpuProbe, GpuReading, GpuSample};
use serde::{Deserialize, Serialize};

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

/// The polling deadline belongs to the queue. A busy observation belongs to
/// the GPU and survives interruptions, empty queues and driver release.
#[derive(Default, Debug)]
pub struct Gate {
    pub idle: Option<Duration>,
    pub reason: Option<String>,
    /// Numeric evidence for the current busy reason, including a sample
    /// from the lookback window rather than just the latest reading.
    pub busy_pct: Option<u32>,
    pub next: Option<Instant>,
    last_busy: Option<(Instant, u32)>,
    current_since: Option<Instant>,
    counter_end: Option<Instant>,
}

impl Gate {
    pub fn pause(&mut self) {
        self.next = None;
        self.reason = None;
        self.busy_pct = None;
        self.idle = None;
        self.current_since = None;
        self.counter_end = None;
    }

    pub(crate) fn observe(&mut self, now: Instant, p: Policy, reading: &GpuReading) {
        // Keep PDH intervals below the one-minute staleness limit even for
        // large user-configured poll intervals.
        let poll = p.poll.min(Duration::from_secs(30));
        // Allow ordinary wake-up jitter, not a missed observation. The
        // polling deadline is independent of any previous busy sample.
        let jitter = Duration::from_millis(250);
        if self.next.is_some_and(|due| now.saturating_duration_since(due) > jitter)
            || matches!(reading, GpuReading::Stale)
        {
            self.pause();
        }
        self.next = Some(now + poll);
        self.busy_pct = None;
        let s = match reading {
            GpuReading::Unmetered => {
                self.pause();
                // Losing the device cannot revoke an already observed block.
                if let Some((at, pct)) = self.last_busy
                    && now.duration_since(at) < p.window
                {
                    self.next = Some(now + poll);
                    self.busy_pct = Some(pct);
                    self.reason = Some(format!(
                        "GPU busy: {pct} % in the last {} s",
                        p.window.as_secs_f64().ceil()
                    ));
                    return;
                }
                return;
            }
            GpuReading::Priming | GpuReading::Stale => {
                self.current_since = None;
                self.next = Some(now + Duration::from_secs(1));
                self.reason = Some("Measuring GPU load".into());
                return;
            }
            GpuReading::Current(s) | GpuReading::History(s, _) | GpuReading::Counter(s, _) => s,
        };
        if let GpuReading::History(_, samples) = reading
            && let Some(&(age, pct)) = samples
                .iter()
                .filter(|(age, pct)| *age < p.window && *pct >= p.threshold)
                .min_by_key(|s| s.0)
        {
            let at = now.checked_sub(age).unwrap_or(now);
            if self.last_busy.is_none_or(|(last, _)| at > last) {
                self.last_busy = Some((at, pct));
            }
        }
        let seconds = p.window.as_secs_f64().ceil() as u64;
        let busy = |pct| format!("GPU busy: {pct} % in the last {seconds} s");
        if s.util_pct >= p.threshold {
            self.last_busy = Some((now, s.util_pct));
            self.idle = None;
            self.current_since = None;
            self.counter_end = None;
            self.busy_pct = Some(s.util_pct);
            self.reason = Some(busy(s.util_pct));
            return;
        }
        let mut quiet = match reading {
            GpuReading::History(_, samples) => {
                self.current_since = None;
                self.counter_end = None;
                coverage(samples)
            }
            GpuReading::Counter(_, interval) => {
                self.current_since = None;
                let prior = self
                    .counter_end
                    .replace(now)
                    .filter(|&end| now.saturating_duration_since(end).abs_diff(*interval) <= jitter)
                    .and(self.idle)
                    .unwrap_or_default();
                prior.saturating_add(*interval)
            }
            GpuReading::Current(_) => {
                self.counter_end = None;
                now.duration_since(*self.current_since.get_or_insert(now))
            }
            _ => unreachable!(),
        };
        self.reason = None;
        if let Some((at, pct)) = self.last_busy {
            let age = now.duration_since(at);
            if age < p.window {
                quiet = quiet.min(age);
                self.busy_pct = Some(pct);
                self.reason = Some(busy(pct));
            } else {
                self.last_busy = None;
            }
        }
        self.idle = Some(quiet);
        if s.mem_free_mb < p.min_free_mb {
            self.busy_pct = None;
            self.reason = Some(format!(
                "GPU memory: {} MiB free, {} MiB needed",
                s.mem_free_mb, p.min_free_mb
            ));
        } else if quiet >= p.window {
            self.pause();
        } else {
            self.reason
                .get_or_insert_with(|| format!("Checking GPU idle time ({seconds} s)"));
            self.next = Some(now + poll.min((p.window - quiet).max(Duration::from_secs(1))));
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
fn coverage(samples: &[(Duration, u32)]) -> Duration {
    // Estimate cadence from the driver, not the age of the newest sample.
    // Missing a 200 ms sample must also break coverage on fast cards.
    let mut periods: Vec<_> = samples.windows(2).map(|w| w[1].0.saturating_sub(w[0].0)).collect();
    if periods.is_empty() {
        return Duration::ZERO;
    }
    let mid = periods.len() / 2;
    let cadence = (*periods.select_nth_unstable(mid).1).min(Duration::from_secs(1));
    let gap = cadence + cadence / 2;
    let mut end = Duration::ZERO;
    for &(age, _) in samples {
        if age.saturating_sub(end) > gap {
            break;
        }
        end = age;
    }
    end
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
    fn history(seconds: u64) -> GpuReading {
        GpuReading::History(sample(20), (0..=seconds).map(|age| (secs(age), 49)).collect())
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
        assert_eq!(coverage(&[(secs(5), 1)]), Duration::ZERO);
        assert_eq!(coverage(&[]), Duration::ZERO);
        let fast: Vec<_> = (0..100)
            .filter(|i| *i != 8)
            .map(|i| (Duration::from_millis(i * 200), 0))
            .collect();
        assert_eq!(coverage(&fast), Duration::from_millis(1400));
    }

    #[test]
    fn a_dictation_or_driver_release_does_not_forget_load() {
        let now = Instant::now();
        let p = Policy::default();
        let mut g = Gate::default();
        let mut load = history(60);
        if let GpuReading::History(_, samples) = &mut load {
            samples[20].1 = 72;
            samples[50].1 = 99;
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
}
