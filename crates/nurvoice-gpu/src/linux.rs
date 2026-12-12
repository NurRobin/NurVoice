use std::collections::VecDeque;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use nurvoice_base::ports::{GpuInfo, GpuProbe, GpuReading, GpuSample, GpuVendor};
use nvml_wrapper::Nvml;
use nvml_wrapper::enum_wrappers::device::Sampling;
use nvml_wrapper::enums::device::SampleValue;

/// Unix microseconds, as returned by nvmlDeviceGetSamples. Identical timestamps
/// in overlapping driver buffers refer to the same observation.
type Sample = (u64, u32);

#[derive(Default)]
struct Ring {
    samples: VecDeque<Sample>,
}

impl Ring {
    fn append(&mut self, samples: &[Sample], window: Duration) {
        for &(ts, pct) in samples {
            if self.samples.back().is_none_or(|&(last, _)| ts > last) {
                self.samples.push_back((ts, pct));
            }
        }
        // Keep one sample across the boundary to prove the whole interval.
        if let Some(&(last, _)) = self.samples.back() {
            while self
                .samples
                .get(1)
                .is_some_and(|&(ts, _)| u128::from(last - ts) >= window.as_micros())
            {
                self.samples.pop_front();
            }
        }
    }
}

fn buffer(nvml: &Nvml) -> Result<Vec<Sample>> {
    let dev = nvml.device_by_index(0)?;
    let mut samples: Vec<_> = dev
        .samples(Sampling::GpuUtilization, None)?
        .into_iter()
        .filter_map(|s| {
            let SampleValue::U32(pct @ 0..=100) = s.value else {
                return None;
            };
            Some((s.timestamp, pct))
        })
        .collect();
    samples.sort_unstable_by_key(|s| s.0);
    Ok(samples)
}

fn interval(samples: &[Sample]) -> Option<Duration> {
    let span = Duration::from_micros(samples.last()?.0.checked_sub(samples.first()?.0)?);
    // Leave room for scheduler jitter and for one sample still being written.
    (span >= Duration::from_secs(2)).then(|| span.mul_f32(0.85))
}

/// The history outlives queue polls and the associated driver handle. The
/// sampler exits on probe drop or if the driver stops providing history.
#[derive(Default)]
pub struct GpuWatch {
    nvml: Option<Nvml>,
    ring: Arc<Mutex<Ring>>,
    window: Duration,
    stop: Option<mpsc::Sender<()>>,
}

impl GpuWatch {
    fn nvml(&mut self) -> Result<&Nvml> {
        if self.nvml.is_none() {
            self.nvml = Some(Nvml::init()?);
        }
        Ok(self.nvml.as_ref().unwrap())
    }
}

impl GpuProbe for GpuWatch {
    fn start_history(&mut self, window: Duration) {
        self.window = window;
        if !crate::nvidia_driver() || window.is_zero() || self.stop.is_some() {
            return;
        }
        let ring = self.ring.clone();
        let (stop, rx) = mpsc::channel();
        let run = move || {
            // Reinitializing NVML on every tick costs several extra wakeups.
            let Ok(nvml) = Nvml::init() else { return };
            let mut last = None;
            while let Ok(samples) = buffer(&nvml) {
                let Some(delay) = interval(&samples) else { break };
                if samples.last().copied() == last {
                    break;
                }
                last = samples.last().copied();
                log::debug!("GPU history refresh; next in {delay:.2?}");
                ring.lock().unwrap().append(&samples, window);
                if delay >= window || rx.recv_timeout(delay) != Err(mpsc::RecvTimeoutError::Timeout) {
                    break;
                }
            }
        };
        match std::thread::Builder::new().name("gpu-history".into()).spawn(run) {
            Ok(_) => self.stop = Some(stop),
            Err(e) => log::warn!("cannot start GPU history: {e}"),
        }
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
        let Some(current) = self.sample()? else {
            return Ok(GpuReading::Unmetered);
        };
        if self.window.is_zero() {
            return Ok(GpuReading::Current(current));
        }
        let Ok(samples) = buffer(self.nvml()?) else {
            return Ok(GpuReading::Current(current));
        };
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
        if interval(&samples).is_none()
            || samples
                .last()
                .is_none_or(|&(ts, _)| now.abs_diff(Duration::from_micros(ts)) > Duration::from_secs(2))
        {
            return Ok(GpuReading::Current(current));
        }
        let mut ring = self.ring.lock().unwrap();
        ring.append(&samples, self.window);
        let history = ring
            .samples
            .iter()
            .rev()
            .filter_map(|&(ts, pct)| Some((now.checked_sub(Duration::from_micros(ts))?, pct)))
            .collect();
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
mod tests {
    use super::*;

    #[test]
    fn overlapping_driver_buffers_are_read_before_wrap_and_pruned_at_the_window() {
        let mut ring = Ring::default();
        for start in (0..=60).step_by(12) {
            let samples: Vec<_> = (start..=start + 14)
                .map(|s| (s * 1_000_000, u32::from(s == 20) * 80))
                .collect();
            assert_eq!(interval(&samples).unwrap().as_secs(), 11);
            ring.append(&samples, Duration::from_secs(60));
        }
        assert_eq!(ring.samples.len(), 61);
        assert_eq!(ring.samples.front(), Some(&(14_000_000, 0)));
        assert!(ring.samples.contains(&(20_000_000, 80)));
        assert_eq!(interval(&[]), None);
    }
}
