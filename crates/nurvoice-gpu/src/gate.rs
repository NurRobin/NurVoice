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

/// One admission attempt. No deadline means the job may start.
#[derive(Default, Debug)]
pub struct Gate {
    pub idle_since: Option<Instant>,
    pub reason: Option<String>,
    pub next: Option<Instant>,
    observed: bool,
}

impl Gate {
    fn wait(next: Instant, reason: String) -> Self {
        Self {
            idle_since: None,
            reason: Some(reason),
            next: Some(next),
            observed: true,
        }
    }

    /// Only the initial decision can take a shortcut. Never forget observed
    /// load just because it fell out of a short driver ring.
    fn decide(&self, now: Instant, policy: Policy, reading: &GpuReading) -> Self {
        let seconds = policy.window.as_secs_f64().ceil() as u64;
        let busy = |pct| format!("GPU busy: {pct} % in the last {seconds} s");
        let s = match reading {
            GpuReading::Unmetered => return Self::default(),
            GpuReading::Priming => {
                return Self {
                    observed: self.observed,
                    ..Self::wait(now + Duration::from_secs(1), "Measuring GPU load".into())
                };
            }
            GpuReading::Current(s) | GpuReading::History(s, _) | GpuReading::Counter(s) => s,
        };
        if s.util_pct >= policy.threshold {
            return Self::wait(now + policy.poll, busy(s.util_pct));
        }
        if s.mem_free_mb < policy.min_free_mb {
            let reason = format!(
                "GPU memory: {} MiB free, {} MiB needed",
                s.mem_free_mb, policy.min_free_mb
            );
            return Self::wait(now + policy.poll, reason);
        }

        let mut since = self.idle_since.unwrap_or(now);
        let mut reason = self.reason.as_ref().filter(|_| self.idle_since.is_some()).cloned();
        match reading {
            GpuReading::History(_, samples) => {
                // Convert the age of the last busy sample into a monotonic
                // deadline, rather than starting a fresh wait at each poll.
                let latest = samples
                    .iter()
                    .filter(|(age, pct)| *age < policy.window && *pct >= policy.threshold)
                    .min_by_key(|(age, _)| *age);
                if let Some(&(age, pct)) = latest {
                    let last_busy = now.checked_sub(age).unwrap_or(now);
                    if !self.observed || last_busy > since {
                        since = last_busy;
                        reason = Some(busy(pct));
                    }
                } else if !self.observed && fresh_history(samples, policy.window) {
                    return Self::default();
                }
            }
            // PDH has no history; use the first short rate interval.
            GpuReading::Counter(_) if !self.observed => return Self::default(),
            _ => {}
        }
        let left = policy.window.saturating_sub(now.duration_since(since));
        if left.is_zero() {
            return Self::default();
        }
        let reason = reason.unwrap_or_else(|| format!("Checking GPU idle time ({seconds} s)"));
        Self {
            idle_since: Some(since),
            ..Self::wait(now + policy.poll.min(left), reason)
        }
    }

    pub fn poll(&mut self, probe: &mut dyn GpuProbe, policy: Policy) -> Option<GpuSample> {
        match probe.queue_sample() {
            Ok(reading) => {
                *self = self.decide(Instant::now(), policy, &reading);
                match reading {
                    GpuReading::Current(s) | GpuReading::History(s, _) | GpuReading::Counter(s) => Some(s),
                    _ => None,
                }
            }
            Err(e) => {
                log::warn!("GPU probe: {e}; treating GPU as busy");
                *self = Self::wait(Instant::now() + policy.poll, "GPU measurement unavailable".into());
                None
            }
        }
    }
}

/// Some drivers retain only a few seconds. Use that continuous tail, but
/// never promote a single reading or a stale buffer to an idle interval.
fn fresh_history(samples: &[(Duration, u32)], window: Duration) -> bool {
    let mut ages: Vec<_> = samples
        .iter()
        .map(|&(age, _)| age)
        .filter(|age| *age <= window)
        .collect();
    ages.sort_unstable();
    let gap = Duration::from_secs(2);
    let (Some(first), Some(last)) = (ages.first(), ages.last()) else {
        return false;
    };
    *first <= gap && *last - *first >= Duration::from_secs(1) && ages.windows(2).all(|pair| pair[1] - pair[0] <= gap)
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

    fn history() -> GpuReading {
        GpuReading::History(sample(20), (0..=14).map(|age| (secs(age), 49)).collect())
    }

    #[test]
    fn idle_driver_history_starts_now_and_ignores_old_spikes() {
        let mut idle = history();
        if let GpuReading::History(_, samples) = &mut idle {
            samples.push((secs(61), 99));
        }
        assert!(
            Gate::default()
                .decide(Instant::now(), Policy::default(), &idle)
                .next
                .is_none()
        );
    }

    #[test]
    fn last_busy_sample_sets_the_deadline_even_after_it_leaves_the_ring() {
        let now = Instant::now();
        let policy = Policy::default();
        let load = GpuReading::History(sample(5), vec![(secs(12), 99), (secs(7), 72), (secs(0), 5)]);
        let waiting = Gate::default().decide(now, policy, &load);
        assert_eq!(waiting.reason.as_deref(), Some("GPU busy: 72 % in the last 60 s"));
        let waiting = waiting.decide(now + secs(52), policy, &history());
        assert_eq!(waiting.next, Some(now + secs(53)));
        assert!(waiting.decide(now + secs(53), policy, &history()).next.is_none());
    }

    #[test]
    fn current_load_vram_and_new_spikes_override_idle_history() {
        let p = Policy::default();
        let now = Instant::now();
        for s in [
            sample(50),
            GpuSample {
                mem_free_mb: 2559,
                ..sample(5)
            },
        ] {
            let denied = Gate::default().decide(now, p, &GpuReading::History(s, vec![(secs(0), 0), (secs(1), 0)]));
            assert_eq!(denied.next, Some(now + p.poll));
            let checking = denied.decide(now + secs(10), p, &history());
            assert_eq!(checking.idle_since, Some(now + secs(10)));
            let spike = GpuReading::History(sample(0), vec![(secs(2), 50)]);
            assert_eq!(
                checking.decide(now + secs(20), p, &spike).idle_since,
                Some(now + secs(18))
            );
        }
    }

    #[test]
    fn no_probe_is_free_but_missing_or_stale_history_uses_the_old_timer() {
        let now = Instant::now();
        let p = Policy::default();
        assert!(Gate::default().decide(now, p, &GpuReading::Unmetered).next.is_none());
        for reading in [
            GpuReading::Current(sample(10)),
            GpuReading::History(sample(10), vec![]),
            GpuReading::History(sample(10), vec![(secs(0), 0)]),
            GpuReading::History(sample(10), vec![(secs(5), 1), (secs(6), 0)]),
            GpuReading::History(sample(10), vec![(secs(0), 1), (secs(15), 0)]),
        ] {
            let checking = Gate::default().decide(now, p, &reading);
            assert_eq!(checking.idle_since, Some(now));
            assert!(checking.decide(now + secs(59), p, &reading).next.is_some());
            assert!(checking.decide(now + secs(60), p, &reading).next.is_none());
        }
    }

    #[test]
    fn counters_prime_then_check_a_short_interval_but_do_not_forget_load() {
        let now = Instant::now();
        let p = Policy::default();
        let primed = Gate::default().decide(now, p, &GpuReading::Priming);
        assert_eq!(primed.next, Some(now + secs(1)));
        let idle = GpuReading::Counter(sample(10));
        assert!(primed.decide(now + secs(1), p, &idle).next.is_none());
        let busy = primed.decide(now + secs(1), p, &GpuReading::Counter(sample(50)));
        assert!(busy.decide(now + secs(11), p, &idle).next.is_some());
    }

    #[test]
    fn only_forced_batch_and_never_bypass_the_probe() {
        assert!(!GpuWait::default().bypass(false, false));
        assert!(GpuWait::Idle.bypass(true, false));
        assert!(GpuWait::Idle.bypass(false, true));
        assert!(GpuWait::Never.bypass(false, false));
    }
}
