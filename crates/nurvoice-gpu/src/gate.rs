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

/// The polling deadline belongs to the queue. A busy observation belongs to
/// the GPU and survives interruptions, empty queues and driver release.
#[derive(Default, Debug)]
pub struct Gate {
    pub idle: Option<Duration>,
    pub reason: Option<String>,
    pub next: Option<Instant>,
    last_busy: Option<(Instant, u32)>,
    current_since: Option<Instant>,
}

impl Gate {
    pub fn pause(&mut self) {
        self.next = None;
        self.reason = None;
        self.idle = None;
        self.current_since = None;
    }

    fn observe(&mut self, now: Instant, p: Policy, reading: &GpuReading) {
        // Keep PDH intervals below the one-minute staleness limit even for
        // large user-configured poll intervals.
        let poll = p.poll.min(Duration::from_secs(30));
        self.next = Some(now + poll);
        let s = match reading {
            GpuReading::Unmetered => {
                // Losing the device cannot revoke an already observed block.
                if let Some((at, pct)) = self.last_busy
                    && now.duration_since(at) < p.window
                {
                    self.reason = Some(format!(
                        "GPU busy: {pct} % in the last {} s",
                        p.window.as_secs_f64().ceil()
                    ));
                    return;
                }
                return self.pause();
            }
            GpuReading::Priming => {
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
            self.reason = Some(busy(s.util_pct));
            return;
        }
        let mut quiet = match reading {
            GpuReading::History(_, samples) => {
                self.current_since = None;
                coverage(samples)
            }
            GpuReading::Counter(_, interval) => self.idle.unwrap_or_default().saturating_add(*interval),
            GpuReading::Current(_) => now.duration_since(*self.current_since.get_or_insert(now)),
            _ => unreachable!(),
        };
        self.reason = None;
        if let Some((at, pct)) = self.last_busy {
            let age = now.duration_since(at);
            if age < p.window {
                quiet = quiet.min(age);
                self.reason = Some(busy(pct));
            } else {
                self.last_busy = None;
            }
        }
        self.idle = Some(quiet);
        if s.mem_free_mb < p.min_free_mb {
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
        let reading = probe.queue_sample()?;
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
        for n in [0, 59, 60] {
            g.observe(now + secs(n), p, &GpuReading::Current(sample(10)));
            assert_eq!(g.next.is_none(), n == 60);
        }
    }

    #[test]
    fn counters_credit_only_measured_intervals_and_survive_repriming() {
        let now = Instant::now();
        let p = Policy {
            poll: secs(120),
            ..Policy::default()
        };
        let mut g = Gate::default();
        g.observe(now, p, &GpuReading::Priming);
        g.observe(now + secs(1), p, &GpuReading::Counter(sample(10), secs(1)));
        assert_eq!(g.next, Some(now + secs(31)));
        g.observe(now + secs(81), p, &GpuReading::Priming);
        assert_eq!(g.idle, Some(secs(1)));
        g.observe(now + secs(82), p, &GpuReading::Counter(sample(10), secs(1)));
        assert_eq!(g.idle, Some(secs(2)));
        g.observe(now + secs(112), p, &GpuReading::Counter(sample(10), secs(30)));
        g.observe(now + secs(140), p, &GpuReading::Counter(sample(10), secs(28)));
        assert!(g.next.is_none());
    }

    #[test]
    fn only_forced_batch_and_never_bypass_the_probe() {
        assert!(!GpuWait::default().bypass(false, false));
        assert!(GpuWait::Idle.bypass(true, false));
        assert!(GpuWait::Idle.bypass(false, true));
        assert!(GpuWait::Never.bypass(false, false));
    }
}
