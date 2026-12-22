//! What the node knows about its own speed: one [`NodeSpeed`] per model,
//! smoothed from the compute time of finished jobs and kept in a small file
//! so a restart does not forget it. `/health` reports these; a submitting
//! device rates the node with [`nurvoice_proto::placement`].
//!
//! Nothing here runs on a timer: the numbers change when a job ends or when
//! the one-off benchmark ([`BENCH_WAV`]) has run.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use nurvoice_proto::api::ModelStatus;
use nurvoice_proto::placement::{self, NodeSpeed};
use serde::{Deserialize, Serialize};

/// About thirty seconds of synthetic English speech (the first five clips of
/// `tests/voice`, Kokoro-82M, Apache-2.0; see `tests/voice/SOURCE.txt`),
/// 16 kHz mono 16 bit. Long enough to count as a rate sample.
pub const BENCH_WAV: &[u8] = include_bytes!("../assets/bench.wav");
/// Its length in seconds (44-byte header, 32000 bytes a second).
pub const BENCH_SECONDS: f64 = (BENCH_WAV.len() - 44) as f64 / 32_000.0;

/// Compressed audio is far smaller than its samples; until jobs tell, assume
/// this many bytes per audio second.
const DEFAULT_BYTES_PER_S: f64 = placement::BYTES_PER_AUDIO_S;

/// The marker is local to the file. Older readers ignore it, and an older
/// writer drops it when it may have mixed waits back into the numbers.
#[derive(Debug, Serialize, Deserialize)]
struct StoredSpeed {
    #[serde(flatten)]
    speed: NodeSpeed,
    #[serde(default)]
    engine_timed: bool,
}

impl StoredSpeed {
    fn new(model: &str) -> Self {
        Self { speed: NodeSpeed::new(model), engine_timed: true }
    }
}

#[derive(Debug, Default)]
struct Book {
    speeds: BTreeMap<String, StoredSpeed>,
    version: u64,
    bytes_per_s: f64,
}

/// The measured speeds of a node. Share it as `Arc<SpeedBook>`.
#[derive(Debug, Default)]
pub struct SpeedBook {
    path: Option<PathBuf>,
    book: Mutex<Book>,
    written: Arc<Mutex<u64>>,
}

impl SpeedBook {
    /// Numbers that are gone with the process.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// The numbers kept at `path`. A missing or unreadable file starts empty
    /// (the benchmark then measures again).
    pub fn open(path: &Path) -> Self {
        let speeds = match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                log::warn!("speeds: {} is not readable ({e}); measuring anew", path.display());
                BTreeMap::new()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => {
                log::warn!("speeds: {}: {e}; measuring anew", path.display());
                BTreeMap::new()
            }
        };
        Self {
            path: Some(path.to_path_buf()),
            book: Mutex::new(Book { speeds, ..Book::default() }),
            written: Arc::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The stored numbers of `model`.
    pub fn get(&self, model: &str) -> Option<NodeSpeed> {
        self.lock().speeds.get(model).map(|s| s.speed.clone())
    }

    /// Only invalidate the configured GPU model. Legacy rates (including
    /// the benchmark) can contain admission waits of arbitrary length;
    /// magnitudes alone cannot distinguish them from slow CPUs.
    pub(crate) fn prepare_gpu(&self, model: &str) {
        let mut b = self.lock();
        if b.speeds.get(model).is_some_and(|s| !s.engine_timed) {
            b.speeds.remove(model);
            self.save(&mut b);
        }
    }

    /// No usable rate for `model` yet: the benchmark is due.
    pub(crate) fn needs_benchmark(&self, model: &str) -> bool {
        self.lock().speeds.get(model).is_none_or(|s| !(s.speed.rate.is_finite() && s.speed.rate > 0.0))
    }

    /// Audio seconds the upload of `bytes` probably holds.
    pub(crate) fn estimate_audio_s(&self, bytes: usize) -> f64 {
        let per_s = match self.lock().bytes_per_s {
            v if v > 0.0 => v,
            _ => DEFAULT_BYTES_PER_S,
        };
        bytes as f64 / per_s
    }

    /// Learns how many bytes an audio second takes in this node's uploads.
    pub(crate) fn note_size(&self, bytes: usize, audio_s: f64) {
        if audio_s < 1.0 || bytes == 0 {
            return;
        }
        let mut b = self.lock();
        let now = bytes as f64 / audio_s;
        b.bytes_per_s = if b.bytes_per_s > 0.0 { b.bytes_per_s + 0.2 * (now - b.bytes_per_s) } else { now };
    }

    /// A cold run teaches only the measured preload. Never infer a load
    /// from the difference between a job's duration and its prediction.
    pub fn record_own(&self, model: &str, audio_s: f64, compute: Duration, load: Option<Duration>, now_ms: u64) {
        let mut b = self.lock();
        let s = &mut b.speeds.entry(model.to_string()).or_insert_with(|| StoredSpeed::new(model)).speed;
        if let Some(load) = load {
            s.cold_load_s = load.as_secs_f64();
        } else {
            placement::update(s, audio_s, compute.as_secs_f64(), now_ms);
        }
        self.save(&mut b);
    }

    /// The benchmark's result (also for a known start value): replaces what
    /// was there with a fresh start value; the smoothing goes on from it.
    pub fn record_benchmark(&self, model: &str, audio_s: f64, compute_s: f64, now_ms: u64) {
        self.benchmark(model, audio_s, compute_s, None, now_ms);
    }

    pub(crate) fn benchmark(&self, model: &str, audio_s: f64, compute_s: f64, load: Option<Duration>, now_ms: u64) {
        let mut b = self.lock();
        let mut s = StoredSpeed::new(model);
        s.speed.cold_load_s = load.map(|t| t.as_secs_f64())
            .or_else(|| b.speeds.get(model).map(|s| s.speed.cold_load_s)).unwrap_or_default();
        placement::update(&mut s.speed, audio_s, compute_s, now_ms);
        b.speeds.insert(model.to_string(), s);
        self.save(&mut b);
    }

    /// The numbers for `/health`: what is stored, with the live fields (in
    /// memory now, audio waiting) filled in. The model that runs now is
    /// always in the list, measured or not.
    pub fn report(&self, current: Option<&ModelStatus>, queued_audio_s: f64) -> Vec<NodeSpeed> {
        let mut speeds: BTreeMap<_, _> = self.lock().speeds.iter()
            .map(|(name, entry)| (name.clone(), entry.speed.clone())).collect();
        if let Some(m) = current {
            speeds.entry(m.name.clone()).or_insert_with(|| NodeSpeed::new(&m.name));
        }
        speeds
            .into_values()
            .map(|mut s| {
                s.loaded = current.is_some_and(|m| m.loaded && m.name == s.model);
                s.queued_audio_s = queued_audio_s;
                s
            })
            .collect()
    }

    /// Writes the file on a blocking thread (callers are async), or right
    /// here outside a runtime. The newest version wins.
    fn save(&self, b: &mut Book) {
        let Some(path) = self.path.clone() else { return };
        b.version += 1;
        let version = b.version;
        let text = match serde_json::to_vec_pretty(&b.speeds) {
            Ok(t) => t,
            Err(e) => return log::warn!("speeds: {e}"),
        };
        let written = self.written.clone();
        let write = move || {
            let mut on_disk = written.lock().unwrap_or_else(|p| p.into_inner());
            if *on_disk >= version {
                return;
            }
            let put = || -> std::io::Result<()> {
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                let tmp = path.with_extension("tmp");
                std::fs::write(&tmp, &text)?;
                std::fs::rename(tmp, &path)
            };
            match put() {
                Ok(()) => *on_disk = version,
                Err(e) => log::warn!("speeds: {}: {e}", path.display()),
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => drop(rt.spawn_blocking(write)),
            Err(_) => write(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("speeds.json");
        let book = SpeedBook::open(&path);
        assert!(book.needs_benchmark("whisper-turbo"));
        book.record_benchmark("whisper-turbo", 30.0, 0.5, 1000);
        assert!(!book.needs_benchmark("whisper-turbo"));
        book.record_own("whisper-turbo", 60.0, Duration::from_secs(1), None, 2000);
        let before = book.get("whisper-turbo").unwrap();
        assert_eq!(before.samples, 2);
        let again = SpeedBook::open(&path);
        assert_eq!(again.get("whisper-turbo"), Some(before));
    }

    #[test]
    fn a_cold_job_teaches_the_load_not_the_speed() {
        let book = SpeedBook::in_memory();
        book.record_benchmark("m", 30.0, 1.0, 1);
        let rate = book.get("m").unwrap().rate;
        // A slow transcript is not evidence of a slow preload.
        book.record_own("m", 10.0, Duration::from_secs(5), Some(Duration::from_millis(500)), 2);
        let s = book.get("m").unwrap();
        assert_eq!(s.rate, rate);
        assert_eq!(s.cold_load_s, 0.5);
        assert_eq!(s.samples, 1);
    }

    #[test]
    fn old_gpu_samples_are_retired_once_without_invalidating_cpu_measurements() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("speeds.json");
        let gpu = NodeSpeed {
            rate: 37.9, fixed_s: 58.45, cold_load_s: 256.59, samples: 6, ..NodeSpeed::new("gpu")
        };
        let cpu = NodeSpeed {
            rate: 0.167, fixed_s: 58.29, cold_load_s: 82.42, samples: 2, ..NodeSpeed::new("cpu")
        };
        std::fs::write(&path, serde_json::to_vec(&BTreeMap::from([
            ("gpu", gpu), ("cpu", cpu.clone()),
        ])).unwrap()).unwrap();
        let book = SpeedBook::open(&path);
        book.prepare_gpu("gpu");
        assert!(book.needs_benchmark("gpu"));
        assert_eq!(book.get("cpu"), Some(cpu.clone()));
        book.record_own("gpu", 15.8, Duration::from_millis(670), Some(Duration::from_millis(500)), 1);
        book.record_benchmark("gpu", 37.9, 1.0, 2);
        book.record_own("gpu", 15.8, Duration::from_millis(670), None, 3);
        let updated = book.get("gpu").unwrap();
        assert_eq!(updated.cold_load_s, 0.5);
        assert!((updated.fixed_s - (0.67 - 15.8 / 37.9)).abs() < 1e-9);
        let old_reader: BTreeMap<String, NodeSpeed> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(old_reader["cpu"], cpu);
        let again = SpeedBook::open(&path);
        again.prepare_gpu("gpu");
        assert_eq!(again.get("gpu"), Some(old_reader["gpu"].clone()));
        assert!(!again.needs_benchmark("gpu"));
        assert!(!serde_json::to_string(&again.report(None, 0.0)).unwrap().contains("engine_timed"));
    }

    #[test]
    fn the_running_model_is_reported_even_unmeasured() {
        let book = SpeedBook::in_memory();
        let m = ModelStatus { name: "parakeet-v3-int8".into(), loaded: true, backend: None, speakers: false };
        let r = book.report(Some(&m), 12.0);
        assert_eq!(r.len(), 1);
        assert!(r[0].loaded && r[0].rate == 0.0 && r[0].queued_audio_s == 12.0);
        assert!(book.report(None, 0.0).is_empty());
    }

    #[test]
    fn upload_size_turns_into_audio_seconds() {
        let book = SpeedBook::in_memory();
        assert!((book.estimate_audio_s(160_000) - 10.0).abs() < 1e-9);
        book.note_size(64_000, 2.0);
        assert!((book.estimate_audio_s(64_000) - 2.0).abs() < 1e-9);
    }
}
