//! What the node knows about its own speed: one [`NodeSpeed`] per model and backend,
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

/// Old readers see only the flat CPU slot. An old writer drops both the
/// GPU slot and the migration marker, making the file legacy again.
#[derive(Debug, Serialize, Deserialize)]
struct StoredSpeed {
    #[serde(flatten)]
    cpu: NodeSpeed,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gpu: Option<NodeSpeed>,
    /// None only for a legacy row. Never changed by a backend switch.
    #[serde(default)]
    first_backend_gpu: Option<bool>,
    #[serde(skip)]
    use_gpu: bool,
}

impl StoredSpeed {
    fn new(model: &str, use_gpu: bool) -> Self {
        Self { cpu: NodeSpeed::new(model), gpu: None, first_backend_gpu: Some(use_gpu), use_gpu }
    }

    fn current(&self) -> Option<&NodeSpeed> {
        if self.use_gpu { self.gpu.as_ref() } else { Some(&self.cpu) }
    }

    fn current_mut(&mut self) -> &mut NodeSpeed {
        if self.use_gpu {
            self.gpu.get_or_insert_with(|| NodeSpeed::new(&self.cpu.model))
        } else {
            &mut self.cpu
        }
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
        self.lock().speeds.get(model)?.current().cloned()
    }

    /// Selection is a property of the running worker, not of the file.
    pub fn select_backend(&self, model: &str, gpu: bool) {
        let mut b = self.lock();
        // The first backend after an upgrade decides the provenance of
        // *all* legacy rows, including models not currently in use. Never
        // infer it from the rate: a slow CPU can have a large fixed cost.
        let mut migrated = false;
        for (name, entry) in &mut b.speeds {
            if entry.first_backend_gpu.is_none() {
                if gpu {
                    entry.cpu = NodeSpeed::new(name);
                }
                entry.first_backend_gpu = Some(gpu);
                migrated = true;
            }
        }
        if migrated {
            // Commit the decision even if this process never runs a job.
            self.save(&mut b, true);
        }
        b.speeds.entry(model.to_string()).or_insert_with(|| StoredSpeed::new(model, gpu)).use_gpu = gpu;
    }

    /// No usable rate for `model` yet: the benchmark is due.
    pub(crate) fn needs_benchmark(&self, model: &str) -> bool {
        self.get(model).is_none_or(|s| !(s.rate.is_finite() && s.rate > 0.0))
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
        let s = b.speeds.entry(model.to_string()).or_insert_with(|| StoredSpeed::new(model, false)).current_mut();
        if let Some(load) = load {
            s.cold_load_s = load.as_secs_f64();
        } else {
            placement::update(s, audio_s, compute.as_secs_f64(), now_ms);
        }
        self.save(&mut b, false);
    }

    /// The benchmark's result (also for a known start value): replaces what
    /// was there with a fresh start value; the smoothing goes on from it.
    pub fn record_benchmark(&self, model: &str, audio_s: f64, compute_s: f64, now_ms: u64) {
        self.benchmark(model, audio_s, compute_s, None, now_ms);
    }

    pub(crate) fn benchmark(&self, model: &str, audio_s: f64, compute_s: f64, load: Option<Duration>, now_ms: u64) {
        let mut b = self.lock();
        let s = b.speeds.entry(model.to_string()).or_insert_with(|| StoredSpeed::new(model, false)).current_mut();
        let cold_load_s = load.map_or(s.cold_load_s, |t| t.as_secs_f64());
        *s = NodeSpeed { cold_load_s, ..NodeSpeed::new(model) };
        placement::update(s, audio_s, compute_s, now_ms);
        self.save(&mut b, false);
    }

    /// `/health` advertises what can take a network job, not the history
    /// of models used for local retranscriptions.
    pub fn report(&self, current: Option<&ModelStatus>, queued_audio_s: f64) -> Vec<NodeSpeed> {
        let Some(m) = current else { return Vec::new() };
        let mut s = self.get(&m.name).unwrap_or_else(|| NodeSpeed::new(&m.name));
        s.loaded = m.loaded;
        s.queued_audio_s = queued_audio_s;
        vec![s]
    }

    /// Writes the file on a blocking thread (callers are async), or right
    /// here outside a runtime. The newest version wins.
    fn save(&self, b: &mut Book, immediate: bool) {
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
            Ok(rt) if !immediate => drop(rt.spawn_blocking(write)),
            _ => write(),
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
    fn gpu_first_upgrade_retires_all_flat_samples_even_for_inactive_models() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("speeds.json");
        let gpu = NodeSpeed {
            rate: 37.9, fixed_s: 58.45, cold_load_s: 256.59, samples: 6, ..NodeSpeed::new("gpu")
        };
        let inactive = NodeSpeed {
            rate: 0.167, fixed_s: 58.29, cold_load_s: 82.42, samples: 2, ..NodeSpeed::new("inactive")
        };
        std::fs::write(&path, serde_json::to_vec(&BTreeMap::from([
            ("gpu", gpu), ("inactive", inactive),
        ])).unwrap()).unwrap();
        let book = SpeedBook::open(&path);
        book.select_backend("gpu", true);
        assert!(book.needs_benchmark("gpu"));
        let next = SpeedBook::open(&path);
        next.select_backend("inactive", false);
        assert_eq!(next.get("inactive"), Some(NodeSpeed::new("inactive")));
        assert_eq!(next.get("gpu"), Some(NodeSpeed::new("gpu")));
        book.record_own("gpu", 15.8, Duration::from_millis(670), Some(Duration::from_millis(500)), 1);
        book.record_benchmark("gpu", 37.9, 1.0, 2);
        book.record_own("gpu", 15.8, Duration::from_millis(670), None, 3);
        let updated = book.get("gpu").unwrap();
        assert_eq!(updated.cold_load_s, 0.5);
        assert!((updated.fixed_s - (0.67 - 15.8 / 37.9)).abs() < 1e-9);
        let old_reader: BTreeMap<String, NodeSpeed> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(old_reader["gpu"].samples, 0);
        let again = SpeedBook::open(&path);
        again.select_backend("gpu", true);
        assert_eq!(again.get("gpu").unwrap().rate, updated.rate);
        assert!(!again.needs_benchmark("gpu"));
        let m = ModelStatus { name: "gpu".into(), loaded: true, backend: None, speakers: false };
        let wire = serde_json::to_value(again.report(Some(&m), 0.0)).unwrap();
        assert!(wire[0].get("gpu").is_none());
        assert!(wire[0].get("first_backend_gpu").is_none());
        assert_eq!(next.lock().speeds["inactive"].first_backend_gpu, Some(true));
    }

    #[test]
    fn switching_back_restores_the_cpu_even_after_a_downgrade_and_failed_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("speeds.json");
        let name = "whisper-medium";
        let cpu = NodeSpeed {
            rate: 0.167, fixed_s: 58.29, cold_load_s: 0.835, samples: 2, ..NodeSpeed::new(name)
        };
        std::fs::write(&path, serde_json::to_vec(&BTreeMap::from([(name, &cpu)])).unwrap()).unwrap();
        // CPU first, no job and a different model active at migration.
        SpeedBook::open(&path).select_backend("another", false);
        let book = SpeedBook::open(&path);
        book.select_backend(name, true);
        assert!(book.needs_benchmark(name));
        book.record_benchmark(name, 37.9, 1.0, 1);
        let back = SpeedBook::open(&path);
        assert_eq!(back.get(name), Some(cpu.clone()));
        assert_eq!(back.lock().speeds[name].first_backend_gpu, Some(false));
        back.select_backend(name, true);
        assert_eq!(back.get(name).unwrap().rate, 37.9);

        // The legacy writer understands only the flat slot. On the next
        // upgrade its numbers must never seed the GPU benchmark.
        let legacy: BTreeMap<String, NodeSpeed> = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(legacy[name], cpu);
        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let upgrade = SpeedBook::open(&path);
        upgrade.select_backend(name, false);
        upgrade.select_backend(name, true);
        assert!(upgrade.needs_benchmark(name));
        std::fs::create_dir(path.with_extension("tmp")).unwrap();
        upgrade.record_benchmark(name, 30.0, 1.0, 2);
        assert_eq!(upgrade.get(name).unwrap().rate, 30.0);
        assert_eq!(SpeedBook::open(&path).get(name), Some(cpu.clone()));
        std::fs::remove_dir(path.with_extension("tmp")).unwrap();
        upgrade.record_own(name, 30.0, Duration::from_secs(1), None, 3);
        let recovered = SpeedBook::open(&path);
        assert_eq!(recovered.get(name), Some(cpu));
        recovered.select_backend(name, true);
        assert_eq!(recovered.get(name).unwrap().samples, 2);

        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        SpeedBook::open(&path).select_backend(name, true);
        assert_eq!(SpeedBook::open(&path).get(name), Some(NodeSpeed::new(name)));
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
