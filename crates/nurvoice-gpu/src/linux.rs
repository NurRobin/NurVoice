use std::collections::VecDeque;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use nurvoice_base::ports::{GpuInfo, GpuPast, GpuProbe, GpuReading, GpuSample, GpuVendor};
use nvml_wrapper::Nvml;
use nvml_wrapper::enum_wrappers::device::Sampling;
use nvml_wrapper::enums::device::SampleValue;

use crate::own::{MEMORY, OwnLoad};

/// Unix microseconds, as returned by nvmlDeviceGetSamples. Identical timestamps
/// in overlapping driver buffers refer to the same observation. The flag marks
/// samples taken while NurVoice itself used the GPU.
type Sample = (u64, u32, bool);

#[derive(Default)]
struct Ring {
    samples: VecDeque<Sample>,
    // On a clock discontinuity the old timestamps cannot tell us when
    // observed load expires. Keep the peak on a monotonic clock instead.
    reset: Option<(Instant, u32)>,
    clock: Option<(Instant, Duration)>,
    own: OwnLoad,
}

impl Ring {
    fn invalidate(&mut self, now: Instant, incoming: &[Sample]) {
        let foreign = self.samples.iter().chain(incoming).filter(|s| !s.2);
        let peak = foreign.map(|s| s.1).max().unwrap_or(0);
        let previous = self.reset.map_or(0, |(_, pct)| pct);
        self.reset = Some((now, peak.max(previous)));
        self.samples.clear();
    }

    fn append(&mut self, samples: &[Sample], window: Duration, now: Instant) {
        let Some(&(first, ..)) = samples.first() else {
            self.invalidate(now, &[]);
            return;
        };
        if samples.windows(2).any(|w| w[0].0 >= w[1].0) {
            self.invalidate(now, samples);
            return;
        }
        let mut skip = 0;
        if let Some(&(last, ..)) = self.samples.back() {
            // NVML can recalibrate the same sample's epoch timestamp by a
            // fraction of a millisecond. Match one-to-one, never by dropping
            // everything older than the high-water mark. Keep the original
            // timestamps so repeated reads cannot accumulate extra time.
            const SKEW_US: u64 = 5_000;
            let start = first.max(self.samples[0].0).saturating_sub(SKEW_US);
            let old = self.samples.partition_point(|s| s.0 < start);
            let new = samples.partition_point(|s| s.0 < start);
            let end = samples.partition_point(|s| s.0 <= last.saturating_add(SKEW_US));
            let matches = self.samples.len() - old == end - new
                && self
                    .samples
                    .range(old..)
                    .zip(&samples[new..end])
                    .all(|(a, b)| a.0.abs_diff(b.0) <= SKEW_US && a.1 == b.1);
            if samples.last().unwrap().0 < last || !matches {
                self.invalidate(now, samples);
            } else {
                skip = end;
            }
        }
        self.samples.extend(&samples[skip..]);
        // Keep one sample across the boundary to prove the whole interval.
        // Our own runs do not count, so the buffer reaches back beyond them.
        let last = self.samples.back().map_or(0, |s| s.0);
        let mut others = 0;
        for i in (1..self.samples.len()).rev() {
            let (ts, _, own) = self.samples[i - 1];
            if !own {
                others += self.samples[i].0 - ts;
            }
            if u128::from(others) >= window.as_micros() || u128::from(last - ts) >= MEMORY.max(window).as_micros() {
                self.samples.drain(..i - 1);
                break;
            }
        }
    }

    fn history(&self, now: Instant, wall: Duration) -> Vec<GpuPast> {
        let mut history: Vec<_> = self
            .samples
            .iter()
            .rev()
            .filter_map(|&(ts, util_pct, own)| {
                let age = wall.checked_sub(Duration::from_micros(ts))?;
                Some(GpuPast { age, util_pct, own })
            })
            .take_while(|s| self.reset.is_none_or(|(at, _)| s.age <= now.duration_since(at)))
            .collect();
        if let Some((_, peak)) = self.reset {
            // Never fabricate quiet coverage. Attribute uncertain load to
            // the oldest trusted observation, or to now if there is none.
            let age = history.last().map_or(Duration::ZERO, |s| s.age);
            history.push(GpuPast {
                age,
                util_pct: peak,
                own: false,
            });
        }
        history
    }

    /// A sample averages the time since the one before it. Those that can
    /// contain our own load say nothing about others, the next one does.
    fn mark(&self, samples: &mut [Sample], now: Instant, wall: Duration) {
        /// Between the driver's clock, ours and what the child reports.
        const SKEW: Duration = Duration::from_millis(50);
        let (Some(&(first, ..)), Some(&(last, ..))) = (samples.first(), samples.last()) else {
            return;
        };
        let periods = samples.len().max(2) as u64 - 1;
        let period = Duration::from_micros(last.saturating_sub(first) / periods).min(Duration::from_secs(1));
        for (ts, _, own) in samples {
            let age = wall.saturating_sub(Duration::from_micros(*ts));
            *own = now
                .checked_sub(age + period + SKEW)
                .is_some_and(|from| self.own.ran(from, from + period + 2 * SKEW));
        }
    }

    /// The sampler and on-demand reader serialize the fetch as well as the
    /// append, so a slow reader cannot overwrite a more recent observation.
    fn refresh(&mut self, nvml: &Nvml, window: Duration) -> Result<(Instant, Duration, Duration)> {
        let mut samples = buffer(nvml).inspect_err(|_| self.invalidate(Instant::now(), &[]))?;
        let now = Instant::now();
        let wall = SystemTime::now().duration_since(UNIX_EPOCH)?;
        self.mark(&mut samples, now, wall);
        if self.reset.is_some_and(|(at, _)| self.own.others(at, now) >= window) {
            self.reset = None;
        }
        if let Some((at, then)) = self.clock.replace((now, wall))
            && wall
                .checked_sub(then)
                .is_none_or(|dt| dt.abs_diff(now.duration_since(at)) > Duration::from_millis(250))
        {
            self.invalidate(now, &samples);
        }
        let Some(delay) = interval(&samples).filter(|_| {
            let latest = Duration::from_micros(samples.last().unwrap().0);
            wall.checked_sub(latest)
                .is_some_and(|age| age <= Duration::from_secs(2))
        }) else {
            self.invalidate(now, &samples);
            anyhow::bail!("stale or incomplete GPU history");
        };
        self.append(&samples, window, now);
        Ok((now, wall, delay))
    }
}

fn buffer(nvml: &Nvml) -> Result<Vec<Sample>> {
    let dev = nvml.device_by_index(0)?;
    let samples = dev.samples(Sampling::GpuUtilization, None)?;
    Ok(samples
        .into_iter()
        .map(|s| {
            // Invalid utilization must not silently disappear between quiet samples.
            let pct = match s.value {
                SampleValue::U32(pct @ 0..=100) => pct,
                _ => 100,
            };
            (s.timestamp, pct, false)
        })
        .collect())
}

fn interval(samples: &[Sample]) -> Option<Duration> {
    let span = Duration::from_micros(samples.last()?.0.checked_sub(samples.first()?.0)?);
    // Leave room for scheduler jitter and for one sample still being written.
    (span >= Duration::from_secs(2)).then(|| span.mul_f32(0.85))
}

/// The history outlives queue polls and the associated driver handle. The
/// sampler exits on probe drop or if the driver stops providing history.
pub struct GpuWatch {
    nvml: Option<Nvml>,
    ring: Arc<Mutex<Ring>>,
    window: Duration,
    sampler: Option<(mpsc::Sender<()>, std::thread::JoinHandle<()>)>,
    poll_limit: Option<Duration>,
}

impl Default for GpuWatch {
    fn default() -> Self {
        let ring = Ring {
            own: OwnLoad::shared(),
            ..Ring::default()
        };
        Self {
            nvml: None,
            ring: Arc::new(Mutex::new(ring)),
            window: Duration::ZERO,
            sampler: None,
            poll_limit: None,
        }
    }
}

impl GpuWatch {
    fn nvml(&mut self) -> Result<&Nvml> {
        if self.nvml.is_none() {
            self.nvml = Some(Nvml::init()?);
        }
        Ok(self.nvml.as_ref().unwrap())
    }

    fn sampling(&self) -> bool {
        self.sampler.as_ref().is_some_and(|(_, thread)| !thread.is_finished())
    }

    fn needs_sampler(&mut self, delay: Duration) -> bool {
        // Bound queue polls independently of the sampler's health. This
        // also covers a sampler that exits immediately after this check.
        self.poll_limit = Some(delay);
        delay < self.window && !self.sampling()
    }
}

impl GpuProbe for GpuWatch {
    fn start_history(&mut self, window: Duration) {
        self.window = window;
        if !crate::nvidia_driver() || window.is_zero() || self.sampling() {
            return;
        }
        let ring = self.ring.clone();
        let (stop, rx) = mpsc::channel();
        let run = move || {
            // Reinitializing NVML on every tick costs several extra wakeups.
            let Ok(nvml) = Nvml::init() else { return };
            let mut retry = false;
            loop {
                let result = ring.lock().unwrap().refresh(&nvml, window);
                let delay = match result {
                    Ok((_, _, delay)) if delay < window => {
                        retry = true;
                        log::debug!("GPU history refresh; next in {delay:.2?}");
                        delay
                    }
                    // Retry a transient failure once. A later successful
                    // queue read can restart a stopped sampler.
                    Err(_) if retry => {
                        retry = false;
                        Duration::from_secs(2)
                    }
                    _ => return,
                };
                if rx.recv_timeout(delay) != Err(mpsc::RecvTimeoutError::Timeout) {
                    return;
                }
            }
        };
        match std::thread::Builder::new().name("gpu-history".into()).spawn(run) {
            Ok(thread) => self.sampler = Some((stop, thread)),
            Err(e) => log::warn!("cannot start GPU history: {e}"),
        }
    }

    fn poll_limit(&self) -> Option<Duration> {
        self.poll_limit
    }

    fn sample(&mut self) -> Result<Option<GpuSample>> {
        if !crate::nvidia_driver() {
            return Ok(None);
        }
        let dev = self.nvml()?.device_by_index(0)?;
        let util = dev.utilization_rates()?;
        let mem = dev.memory_info()?;
        Ok(Some(GpuSample {
            util_pct: util.gpu,
            mem_used_mb: mem.used >> 20,
            mem_free_mb: mem.free >> 20,
        }))
    }

    fn queue_sample(&mut self) -> Result<GpuReading> {
        let current = match self.sample() {
            Ok(Some(s)) => s,
            Ok(None) => return Ok(GpuReading::Unmetered),
            Err(e) => {
                self.release();
                self.ring.lock().unwrap().invalidate(Instant::now(), &[]);
                return Err(e);
            }
        };
        if self.window.is_zero() {
            return Ok(GpuReading::Current(current));
        }
        let window = self.window;
        let ring = self.ring.clone();
        let mut ring = ring.lock().unwrap();
        let Ok((now, wall, delay)) = ring.refresh(self.nvml()?, window) else {
            // Transfer any unreported peak to the gate before falling back
            // to observations without history. A quiet reading cannot undo it.
            let util_pct = ring.reset.as_mut().map_or(0, |(_, pct)| std::mem::take(pct));
            let peak = GpuPast {
                age: Duration::ZERO,
                util_pct,
                own: false,
            };
            return Ok(GpuReading::History(current, vec![peak]));
        };
        let history = ring.history(now, wall);
        drop(ring);
        if self.needs_sampler(delay) {
            self.start_history(window);
        }
        Ok(GpuReading::History(current, history))
    }

    fn info(&mut self) -> Option<GpuInfo> {
        if crate::nvidia_driver()
            && let Some(i) = self.nvml().ok().and_then(|n| {
                let dev = n.device_by_index(0).ok()?;
                Some(GpuInfo {
                    name: dev.name().ok()?,
                    vram_total_mb: dev.memory_info().ok()?.total / (1024 * 1024),
                    vendor: GpuVendor::Nvidia,
                })
            })
        {
            return Some(i);
        }
        crate::drm::card()
    }

    fn release(&mut self) {
        self.nvml = None;
    }
}

#[cfg(test)]
mod simulation;

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet(start: u64, end: u64) -> Vec<Sample> {
        (start..=end).map(|s| (s * 1_000_000, 0, false)).collect()
    }

    fn check(ring: &Ring, now: Instant, wall: u64) -> crate::Gate {
        let current = GpuSample {
            util_pct: 0,
            mem_free_mb: 4096,
            mem_used_mb: 0,
        };
        let reading = GpuReading::History(current, ring.history(now, Duration::from_secs(wall)));
        let mut gate = crate::Gate::default();
        gate.observe(now, crate::Policy::default(), &reading);
        gate
    }

    #[test]
    fn backwards_timestamps_keep_90_percent_at_99_blocked_at_101() {
        let t = Instant::now();
        let window = Duration::from_secs(60);
        let mut ring = Ring::default();
        ring.append(&quiet(40, 100), window, t);
        assert!(check(&ring, t, 100).next.is_none());
        ring.append(&[(99_000_000, 90, false)], window, t);
        let mut tail = quiet(99, 101);
        tail[0].1 = 90;
        ring.append(&tail, window, t + Duration::from_secs(2));
        let gate = check(&ring, t + Duration::from_secs(2), 101);
        assert!(gate.next.is_some());
        assert_eq!(gate.reason.as_deref(), Some("GPU busy: 90 % in the last 60 s"));
        assert_eq!(gate.idle, Some(Duration::from_secs(2)));
    }

    #[test]
    fn conflicting_overlap_discards_quiet_time_but_keeps_load_in_either_buffer() {
        let t = Instant::now();
        let window = Duration::from_secs(60);
        for (old, new) in [(0, 90), (90, 0), (1, 2)] {
            let mut ring = Ring::default();
            let mut first = quiet(40, 100);
            first[59].1 = old;
            ring.append(&first, window, t);
            let mut second = quiet(95, 101);
            second[4].1 = new;
            ring.append(&second, window, t);
            let gate = check(&ring, t, 101);
            assert_eq!(gate.idle, Some(Duration::ZERO));
            assert!(gate.next.is_some());
            if old.max(new) >= 50 {
                assert!(gate.reason.unwrap().contains("90 %"));
            }
        }
    }

    #[test]
    fn timestamp_recalibration_requires_matching_values_and_no_missing_observations() {
        let t = Instant::now();
        let window = Duration::from_secs(60);
        for (missing, changed) in [(false, false), (true, false), (false, true)] {
            let mut ring = Ring::default();
            ring.append(&quiet(40, 100), window, t);
            let mut next = quiet(95, 101);
            for (i, sample) in next.iter_mut().enumerate() {
                sample.0 += 100 + i as u64 * 10;
            }
            if missing {
                next.remove(2);
            }
            if changed {
                next[2].1 = 80;
            }
            ring.append(&next, window, t);
            assert_eq!(ring.reset.is_some(), missing || changed);
            if !missing && !changed {
                assert_eq!(ring.samples.len(), 61);
                assert!(check(&ring, t, 102).next.is_none());
            }
        }
    }

    #[test]
    fn a_dead_sampler_rearms_and_queue_polls_cover_a_short_driver_buffer() {
        let window = Duration::from_secs(60);
        let (stop, _) = mpsc::channel();
        let worker = std::thread::spawn(|| {});
        while !worker.is_finished() {
            std::thread::yield_now();
        }
        let mut watch = GpuWatch {
            window,
            sampler: Some((stop, worker)),
            ..Default::default()
        };
        let delay = interval(&quiet(0, 14)).unwrap();
        assert!(watch.needs_sampler(delay));
        assert!(watch.poll_limit().unwrap() < Duration::from_secs(14));
        let mut ring = Ring::default();
        let t = Instant::now();
        ring.invalidate(t, &[]);
        for elapsed in (0..=60).step_by(12) {
            let now = t + Duration::from_secs(elapsed);
            ring.append(&quiet(elapsed, elapsed + 14), window, now);
            assert_eq!(check(&ring, now, elapsed + 14).next.is_none(), elapsed == 60);
        }
    }

    #[test]
    fn overlapping_driver_buffers_are_read_before_wrap_and_pruned_at_the_window() {
        let mut ring = Ring::default();
        for start in (0..=60).step_by(12) {
            let samples: Vec<_> = (start..=start + 14)
                .map(|s| (s * 1_000_000, u32::from(s == 20) * 80, false))
                .collect();
            assert_eq!(interval(&samples).unwrap().as_secs(), 11);
            ring.append(&samples, Duration::from_secs(60), Instant::now());
        }
        assert_eq!(ring.samples.len(), 61);
        assert_eq!(ring.samples.front(), Some(&(14_000_000, 0, false)));
        assert!(ring.samples.contains(&(20_000_000, 80, false)));
        assert_eq!(interval(&[]), None);
    }

    /// Appends one buffer of 14 seconds that ends at `end`, with 100 % while
    /// a run was going and `foreign` otherwise. The wall clock starts at `t`.
    fn feed(ring: &mut Ring, t: Instant, end: u64, foreign: u32) -> Instant {
        let now = t + Duration::from_secs(end);
        let mut samples = quiet(end - 14, end);
        for s in &mut samples {
            let at = t + Duration::from_micros(s.0);
            s.1 = if ring.own.ran(at - Duration::from_secs(1), at) {
                100
            } else {
                foreign
            };
        }
        ring.mark(&mut samples, now, Duration::from_secs(end));
        ring.append(&samples, Duration::from_secs(60), now);
        now
    }

    fn admits(ring: &Ring, now: Instant, wall: u64) -> bool {
        let current = GpuSample {
            util_pct: 0,
            mem_free_mb: 4096,
            mem_used_mb: 0,
        };
        let reading = GpuReading::History(current, ring.history(now, Duration::from_secs(wall)));
        let mut gate = crate::Gate::new(ring.own.clone());
        gate.observe(now, crate::Policy::default(), &reading);
        gate.next.is_none()
    }

    #[test]
    fn the_buffer_reaches_back_beyond_our_own_run() {
        let t = Instant::now();
        for foreign_before in [0, 90] {
            let mut ring = Ring::default();
            let mut now = t;
            for end in (14..=86).step_by(12) {
                now = feed(&mut ring, t, end, if end == 86 { foreign_before } else { 0 });
            }
            assert_eq!(admits(&ring, now, 86), foreign_before == 0);
            // Longer than the window, so no other sample is left inside it.
            ring.own.begin_at(now);
            ring.own.end_at(now + Duration::from_secs(120));
            for end in (98..=206).step_by(12) {
                feed(&mut ring, t, end, 0);
            }
            let now = feed(&mut ring, t, 210, 0);
            assert_eq!(
                admits(&ring, now, 210),
                foreign_before == 0,
                "{foreign_before} % before the run"
            );
        }
    }

    #[test]
    fn a_very_long_run_does_not_grow_the_buffer_without_bounds() {
        let t = Instant::now();
        let mut ring = Ring::default();
        ring.own.begin_at(t);
        for end in (14..=2006).step_by(12) {
            feed(&mut ring, t, end, 0);
        }
        assert_eq!(ring.samples.len() as u64, MEMORY.as_secs() + 1);
    }

    #[test]
    fn a_broken_history_remembers_foreign_load_but_not_our_own() {
        let t = Instant::now();
        for foreign in [0, 90] {
            let mut ring = Ring::default();
            ring.own.begin_at(t + Duration::from_secs(20));
            ring.own.end_at(t + Duration::from_secs(22));
            let now = feed(&mut ring, t, 28, foreign);
            ring.invalidate(now, &[]);
            assert_eq!(ring.reset, Some((now, foreign)));
        }
    }
}
