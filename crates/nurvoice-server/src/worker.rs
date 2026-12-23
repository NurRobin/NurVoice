//! The worker role: transcription in the `nurvoice-asr` child process,
//! the same child nurvoiced uses (protocol in
//! [`nurvoice_base::asr_proto`]).
//!
//! The child holds the model. It is started for the first job and ended
//! (stdin closed, which frees all its memory, VRAM included) once no job
//! came for [`WorkerConfig::unload_after`]; that one-shot timer is armed
//! after a job, never while idle. The node runs one job at a time
//! (`concurrency = 1`), so the child never sees two.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nurvoice_base::asr_proto::{self, AsrParams, Request, Response};
use nurvoice_base::ports::GpuProbe;
use nurvoice_gpu::{Gate, GpuWait, OwnLoad, Policy};
use nurvoice_node::{BackendStatus, BoxFuture, CancelToken, TranscribeJob, Transcriber};
use nurvoice_proto::api::{ApiError, ErrorCode, JobClass, ModelStatus, Segment, TranscriptionVerbose};

use crate::decode;

#[derive(Clone, Debug)]
pub struct WorkerConfig {
    /// The `nurvoice-asr-<variant>` binary.
    pub asr_exe: PathBuf,
    pub model: PathBuf,
    /// Engine name (`whisper`, `parakeet`, ...); `None`: from the model.
    pub engine: Option<String>,
    pub gpu: bool,
    pub gpu_wait: GpuWait,
    pub gpu_min_free_vram_mb: u64,
    /// Shown in `/health` and in results.
    pub model_name: String,
    pub unload_after: Duration,
    /// Optional fallback for containers or codecs the shared decoder does not recognize.
    pub ffmpeg: Option<PathBuf>,
    pub beam_size: u32,
    /// 0: the engine picks.
    pub threads: u32,
    pub vad_model: Option<String>,
    /// Language when the request names none; `None`: detect.
    pub language: Option<String>,
}

impl WorkerConfig {
    fn on_gpu(&self) -> bool {
        self.gpu && !nurvoice_gpu::cpu_only(&self.asr_exe)
    }
}

struct Proc {
    child: Child,
    background: bool,
    stdin: Arc<Mutex<ChildStdin>>,
    stdout: BufReader<ChildStdout>,
}

impl Proc {
    fn spawn(cfg: &WorkerConfig, background: bool) -> std::io::Result<Self> {
        let mut cmd = Command::new(&cfg.asr_exe);
        cmd.env(asr_proto::BACKGROUND_ENV, if background { "1" } else { "0" });
        cmd.arg("--model").arg(&cfg.model);
        if let Some(e) = &cfg.engine {
            cmd.arg("--engine").arg(e);
        }
        if !cfg.gpu {
            cmd.arg("--cpu");
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdin = child.stdin.take().expect("piped");
        let stdout = BufReader::new(child.stdout.take().expect("piped"));
        log::info!(
            "started {} for {}",
            cfg.asr_exe.display(),
            cfg.model.display()
        );
        Ok(Self {
            child,
            background,
            stdin: Arc::new(Mutex::new(stdin)),
            stdout,
        })
    }

    /// Ends the child by closing its stdin, which unloads the model.
    fn end(mut self) {
        drop(self.stdin);
        match self.child.wait() {
            Ok(s) => log::info!("transcription child ended ({s})"),
            Err(e) => log::warn!("transcription child: {e}"),
        }
    }

    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One probe and admission decision per worker. Only the queue can extend
/// the current batch, so an upload after an empty queue is checked anew.
struct Admission {
    probe: Box<dyn GpuProbe>,
    policy: Policy,
    gate: Gate,
    admitted: Option<u64>,
}

impl Admission {
    fn new(cfg: &WorkerConfig) -> Option<Self> {
        if !cfg.on_gpu() || cfg.gpu_wait == GpuWait::Never {
            return None;
        }
        let policy = Policy { min_free_mb: cfg.gpu_min_free_vram_mb, ..Policy::default() };
        let mut probe = nurvoice_gpu::probe()?;
        probe.start_history(policy.window);
        Some(Self { probe, policy, gate: Gate::new(OwnLoad::shared()), admitted: None })
    }

    fn pause(&mut self) {
        self.gate.pause();
        self.probe.release();
    }

    fn poll(&mut self, batch: u64) -> anyhow::Result<Option<(std::time::Instant, String, nurvoice_proto::timeline::Station)>> {
        if self.admitted == Some(batch) {
            return Ok(None);
        }
        if let Some(sample) = self.gate.poll(&mut *self.probe, self.policy)? {
            self.policy.check_capacity(sample)?;
        }
        if let Some(next) = self.gate.next {
            let station = nurvoice_proto::timeline::Station::gpu_wait(self.gate.busy_pct, self.policy.window);
            return Ok(Some((next, self.gate.reason.clone().unwrap_or_default(), station)));
        }
        self.admitted = Some(batch);
        self.pause();
        Ok(None)
    }
}

pub struct AsrWorker {
    cfg: WorkerConfig,
    admission: Option<Arc<Mutex<Admission>>>,
    /// `None` while no model is loaded. Held for the whole job.
    proc: Arc<tokio::sync::Mutex<Option<Proc>>>,
    loaded: Arc<AtomicBool>,
    /// Counts jobs, so an unload timer knows whether one came meanwhile.
    generation: Arc<AtomicU64>,
    own: OwnLoad,
}

impl AsrWorker {
    pub fn new(cfg: WorkerConfig) -> Self {
        Self {
            admission: Admission::new(&cfg).map(|a| Arc::new(Mutex::new(a))),
            cfg,
            proc: Arc::default(),
            loaded: Arc::default(),
            generation: Arc::default(),
            own: OwnLoad::shared(),
        }
    }

    fn backend(&self) -> Option<String> {
        let name = self.cfg.asr_exe.file_name()?.to_string_lossy().into_owned();
        Some(
            name.strip_prefix("nurvoice-asr-")
                .unwrap_or(if self.cfg.gpu { "gpu" } else { "cpu" })
                .to_string(),
        )
    }

    fn params(&self, job: &TranscribeJob) -> AsrParams {
        let language = job
            .request
            .language
            .clone()
            .or_else(|| self.cfg.language.clone())
            .filter(|l| !l.is_empty() && l != "auto");
        AsrParams {
            language,
            beam_size: self.cfg.beam_size.max(1),
            initial_prompt: job.request.prompt.clone().filter(|p| !p.is_empty()),
            vad_model: self.cfg.vad_model.clone(),
            threads: self.cfg.threads,
        }
    }

    /// Ends the child after `unload_after` unless another job came.
    fn arm_unload(&self) {
        let gen_now = self.generation.load(Ordering::SeqCst);
        let (proc, generation, loaded) = (
            self.proc.clone(),
            self.generation.clone(),
            self.loaded.clone(),
        );
        let after = self.cfg.unload_after;
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            if generation.load(Ordering::SeqCst) != gen_now {
                return;
            }
            let Ok(mut slot) = proc.try_lock() else {
                return;
            };
            if let Some(p) = slot.take() {
                loaded.store(false, Ordering::SeqCst);
                tokio::task::spawn_blocking(move || p.end());
            }
        });
    }

    /// The unload timer may be exactly what frees enough VRAM. Keep the
    /// model lock free and do not hold the probe lock across an await.
    async fn wait_for_gpu(&self, job: &TranscribeJob, cancel: &CancelToken) -> Result<(), ApiError> {
        let Some(admission) = &self.admission else { return Ok(()) };
        if job.class == JobClass::Dictation {
            admission.lock().unwrap_or_else(|e| e.into_inner()).admitted = None;
            return Ok(());
        }
        if job.class == JobClass::Urgent {
            return Ok(());
        }
        let batch = job.batch;
        loop {
            let shared = admission.clone();
            let result = tokio::task::spawn_blocking(move || {
                let mut a = shared.lock().unwrap_or_else(|e| e.into_inner());
                let result = a.poll(batch);
                if result.is_err() { a.pause(); }
                result
            })
            .await
            .map_err(|e| ApiError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|e| ApiError::new(ErrorCode::ModelUnavailable, format!("GPU admission failed: {e}")))?;
            let Some((next, reason, station)) = result else {
                job.progress.set_gpu_wait(None);
                return Ok(());
            };
            job.progress.set_gpu_wait(Some(reason));
            job.progress.station(station);
            tokio::select! {
                _ = cancel.cancelled() => {
                    admission.lock().unwrap_or_else(|e| e.into_inner()).pause();
                    return Err(ApiError::new(ErrorCode::Cancelled, "cancelled"));
                }
                _ = tokio::time::sleep_until(next.into()) => {}
            }
        }
    }

    async fn run(
        &self,
        job: &TranscribeJob,
        cancel: CancelToken,
    ) -> Result<TranscriptionVerbose, ApiError> {
        let bytes = job.audio.bytes.clone();
        let ffmpeg = self.cfg.ffmpeg.clone();
        // A few megabytes can hold hours, and hours decoded are more than
        // the process may hold: a client with a daily limit is decoded no
        // further than what is left of its day.
        let (max, daily) = sample_budget(job.audio_left_ms());
        let decoded = tokio::task::spawn_blocking(move || {
            decode::to_16k_mono_within(&bytes, ffmpeg.as_deref(), max)
        })
        .await
        .map_err(|e| ApiError::new(ErrorCode::Internal, format!("decoding: {e}")))?;
        let samples = match decoded {
            Err(e) if daily && e.code == ErrorCode::PayloadTooLarge => {
                return Err(job.audio_refused().unwrap_or(e));
            }
            other => other?,
        };
        if samples.is_empty() {
            return Err(
                ApiError::new(ErrorCode::BadRequest, "the upload holds no audio")
                    .with_param("file"),
            );
        }
        let duration = samples.len() as f64 / decode::RATE as f64;
        let params = self.params(job);
        let language = params.language.clone();

        self.wait_for_gpu(job, &cancel).await?;
        let mut slot = self.proc.lock().await;
        if cancel.is_cancelled() {
            return Err(ApiError::new(ErrorCode::Cancelled, "cancelled"));
        }
        // Waiting for admission costs no quota. Once computation starts,
        // even a late cancellation must count against the daily allowance.
        job.charge_audio(duration)?;
        self.generation.fetch_add(1, Ordering::SeqCst);
        let background = job.class != JobClass::Dictation;
        if slot.as_ref().is_some_and(|p| p.background != background) {
            self.loaded.store(false, Ordering::SeqCst);
            let old = slot.take().expect("checked above");
            tokio::task::spawn_blocking(move || old.end()).await
                .map_err(|e| ApiError::new(ErrorCode::Internal, e.to_string()))?;
        }
        let cold = slot.is_none();
        let proc = match slot.take() {
            Some(p) => p,
            None => {
                job.progress.mark(nurvoice_proto::timeline::Reason::Loading);
                let cfg = self.cfg.clone();
                tokio::task::spawn_blocking(move || Proc::spawn(&cfg, background))
                    .await
                    .map_err(|e| ApiError::new(ErrorCode::Internal, e.to_string()))?
                    .map_err(|e| {
                        log::error!("cannot start {}: {e}", self.cfg.asr_exe.display());
                        ApiError::new(
                            ErrorCode::ModelUnavailable,
                            "the transcription engine does not start",
                        )
                    })?
            }
        };
        let progress = job.progress.clone();
        let stop = cancel.clone();
        let stdin = proc.stdin.clone();
        let own = self.cfg.on_gpu().then(|| self.own.clone());
        let talk = tokio::task::spawn_blocking(move || {
            // Loading and transcribing, even if the caller is gone meanwhile.
            let _run = own.as_ref().map(OwnLoad::begin);
            let mut proc = proc;
            let r = (|| -> anyhow::Result<Response> {
                if cold {
                    let mut w = proc.stdin.lock().unwrap_or_else(|p| p.into_inner());
                    asr_proto::write_msg(&mut *w, &Request::Preload)?;
                    w.flush()?;
                    drop(w);
                    match read_response(&mut proc)? {
                        Response::Loaded { load_ms, .. } => progress.model_loaded(Duration::from_millis(load_ms)),
                        other => return Ok(other),
                    }
                }
                if stop.is_cancelled() {
                    return Ok(Response::Aborted);
                }
                progress.mark(nurvoice_proto::timeline::Reason::Transcribing);
                let response = converse(&mut proc, params, samples)?;
                if let Response::Done { elapsed_ms, .. } = &response {
                    progress.computed(Duration::from_millis(*elapsed_ms));
                }
                Ok(response)
            })();
            (proc, r)
        });
        tokio::pin!(talk);
        let joined = tokio::select! {
            j = &mut talk => j,
            _ = cancel.cancelled() => {
                let _ = tokio::task::spawn_blocking(move || {
                    let mut w = stdin.lock().unwrap_or_else(|p| p.into_inner());
                    asr_proto::write_msg(&mut *w, &Request::Abort).and_then(|_| Ok(w.flush()?))
                }).await;
                talk.await
            }
        };
        let (proc, resp) = joined.map_err(|e| ApiError::new(ErrorCode::Internal, e.to_string()))?;
        let resp = match resp {
            Ok(r) => {
                *slot = Some(proc);
                self.loaded.store(true, Ordering::SeqCst);
                r
            }
            Err(e) => {
                log::warn!("transcription child failed: {e:#}");
                self.loaded.store(false, Ordering::SeqCst);
                tokio::task::spawn_blocking(move || proc.kill());
                drop(slot);
                return Err(ApiError::new(
                    ErrorCode::ModelUnavailable,
                    "the transcription engine stopped",
                ));
            }
        };
        drop(slot);
        self.arm_unload();
        match resp {
            Response::Done { text, segments, .. } => Ok(TranscriptionVerbose {
                task: "transcribe".into(),
                language: language.unwrap_or_default(),
                duration,
                text: text.trim().to_string(),
                segments: segments
                    .into_iter()
                    .enumerate()
                    .map(|(i, s)| Segment {
                        id: i as u32,
                        seek: 0,
                        start: s.start_ms as f64 / 1000.0,
                        end: s.end_ms as f64 / 1000.0,
                        text: s.text,
                        tokens: Vec::new(),
                        temperature: 0.0,
                        avg_logprob: 0.0,
                        compression_ratio: 0.0,
                        no_speech_prob: 0.0,
                        speaker: s.speaker,
                    })
                    .collect(),
                words: None,
                model: Some(self.cfg.model_name.clone()),
                job_id: Some(job.id),
                recording: None,
            }),
            Response::Aborted => Err(ApiError::new(ErrorCode::Cancelled, "cancelled")),
            Response::Error(e) => {
                log::warn!("transcription failed: {e}");
                Err(ApiError::new(ErrorCode::ModelUnavailable, e))
            }
            Response::Loaded { .. } => Err(ApiError::new(ErrorCode::Internal, "unexpected answer")),
        }
    }
}

/// How many samples to decode at most for a job whose client has `left_ms`
/// of its day left (`None`: no daily limit), and whether that is less than
/// the longest audio taken anyway ([`decode::MAX_SAMPLES`]).
pub(crate) fn sample_budget(left_ms: Option<u64>) -> (usize, bool) {
    let per_ms = u64::from(decode::RATE / 1000);
    match left_ms.map(|ms| ms.saturating_mul(per_ms)) {
        Some(left) if left < decode::MAX_SAMPLES as u64 => (left as usize, true),
        _ => (decode::MAX_SAMPLES, false),
    }
}

/// One transcription over the child's pipes. An `Err` means the child is
/// unusable (it died or spoke nonsense).
fn converse(proc: &mut Proc, params: AsrParams, samples: Vec<f32>) -> anyhow::Result<Response> {
    {
        let mut w = proc.stdin.lock().unwrap_or_else(|p| p.into_inner());
        asr_proto::write_msg(
            &mut *w,
            &Request::Transcribe {
                params,
                n_samples: samples.len(),
            },
        )?;
        asr_proto::write_samples(&mut *w, &samples)?;
        w.flush()?;
    }
    drop(samples);
    read_response(proc)
}

fn read_response(proc: &mut Proc) -> anyhow::Result<Response> {
    let mut line = String::new();
    if proc.stdout.read_line(&mut line)? == 0 {
        anyhow::bail!("the child closed its output");
    }
    Ok(serde_json::from_str(&line)?)
}

impl Transcriber for AsrWorker {
    fn transcribe<'a>(
        &'a self,
        job: &'a TranscribeJob,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Box::pin(self.run(job, cancel))
    }

    fn speed_backend(&self) -> Option<(&str, bool)> {
        Some((&self.cfg.model_name, self.cfg.on_gpu()))
    }

    fn status(&self) -> BackendStatus {
        BackendStatus {
            model: Some(ModelStatus {
                name: self.cfg.model_name.clone(),
                loaded: self.loaded.load(Ordering::SeqCst),
                backend: self.backend(),
                speakers: false,
            }),
            // Health requests must not wake the GPU or open a driver connection.
            vram: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_base::ports::{GpuInfo, GpuSample};

    struct Probe { total: u64, calls: u32 }

    impl GpuProbe for Probe {
        fn sample(&mut self) -> anyhow::Result<Option<GpuSample>> {
            self.calls += 1;
            anyhow::ensure!(self.total != 0, "driver unavailable");
            Ok(Some(GpuSample {
                util_pct: if self.calls == 1 { 0 } else { 90 },
                mem_free_mb: self.total,
                mem_used_mb: 0,
            }))
        }
        fn info(&mut self) -> Option<GpuInfo> { None }
    }

    fn admission(total: u64) -> Admission {
        Admission {
            probe: Box::new(Probe { total, calls: 0 }),
            policy: Policy { window: Duration::ZERO, ..Policy::default() },
            admitted: None,
            gate: Gate::default(),
        }
    }

    fn wav(frames: u32) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: decode::RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::new(&mut out, spec).unwrap();
        for _ in 0..frames {
            w.write_sample(0i16).unwrap();
        }
        w.finalize().unwrap();
        out.into_inner()
    }

    #[tokio::test]
    async fn cancelling_during_gpu_admission_spends_no_audio_quota() {
        use nurvoice_node::{Audio, AudioUsage, Caller, ClientInfo, Node, NodeConfig, Submission};
        use nurvoice_proto::api::{JobState, Roles};
        use nurvoice_proto::sync::DeviceId;

        let mut busy = admission(4096);
        busy.probe = Box::new(Probe { total: 4096, calls: 1 });
        let mut worker = AsrWorker::new(WorkerConfig {
            asr_exe: "unused".into(), model: "unused".into(), engine: None, gpu: false,
            gpu_wait: GpuWait::Idle, gpu_min_free_vram_mb: 2560, model_name: "test".into(),
            unload_after: Duration::ZERO, ffmpeg: None, beam_size: 1, threads: 0,
            vad_model: None, language: None,
        });
        worker.admission = Some(Arc::new(Mutex::new(busy)));
        let usage = Arc::new(AudioUsage::in_memory());
        let node = Node::builder(NodeConfig::new(DeviceId::new(), "worker", Roles::COMPUTE))
            .usage(usage.clone()).transcriber(Arc::new(worker)).build();
        let mut client = ClientInfo::foreign("gateway");
        client.limits.max_audio_secs_per_day = Some(10);
        let key = client.quota_key();
        let (job, _) = node.submit(Submission::from_caller(
            &Caller::Client(client), Default::default(), Audio::new(wav(16_000).into(), None, None),
        )).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while node.health().gpu_wait_since_ms.is_none() {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        node.cancel(&job.id).unwrap();
        assert_eq!(node.wait(&job.id).await.unwrap().state, JobState::Cancelled);
        assert_eq!(usage.used_ms(&key, nurvoice_sync::now_ms()), 0);
    }

    #[test]
    fn a_daily_limit_bounds_what_is_decoded() {
        // no daily limit, or more left than any upload may hold
        assert_eq!(sample_budget(None), (decode::MAX_SAMPLES, false));
        assert_eq!(sample_budget(Some(u64::MAX)), (decode::MAX_SAMPLES, false));
        assert_eq!(sample_budget(Some(7 * 3600 * 1000)), (decode::MAX_SAMPLES, false));
        // an hour left: 16000 samples a second, not the 1.4 GB of six hours
        assert_eq!(sample_budget(Some(3600 * 1000)), (57_600_000, true));
        assert_eq!(sample_budget(Some(1)), (16, true));
        assert_eq!(sample_budget(Some(0)), (0, true));
        // audio that is exactly what is left passes, a sample more does not
        let (max, daily) = sample_budget(Some(1000));
        assert!(daily);
        assert_eq!(decode::to_16k_mono_within(&wav(16_000), None, max).unwrap().len(), 16_000);
        let e = decode::to_16k_mono_within(&wav(16_001), None, max).unwrap_err();
        assert_eq!(e.code, ErrorCode::PayloadTooLarge);
    }

    #[test]
    fn impossible_vram_and_driver_errors_do_not_leave_jobs_waiting() {
        let mut small = admission(2048);
        assert!(small.poll(1).unwrap_err().to_string().contains("gpu_min_free_vram_mb"));
        let mut configured = admission(2048);
        configured.policy.min_free_mb = 512;
        assert!(configured.poll(1).unwrap().is_none());
        assert!(admission(0).poll(1).is_err());
    }

    #[test]
    fn only_a_continuous_batch_can_ignore_the_first_jobs_load() {
        let mut a = admission(4096);
        assert!(a.poll(1).unwrap().is_none());
        assert!(a.poll(1).unwrap().is_none());
        let (_, reason, event) = a.poll(2).unwrap().unwrap();
        assert_eq!(reason, "GPU busy: 90 % in the last 0 s");
        assert_eq!(event.gpu_pct, Some(90));
        assert_eq!(event.window_s, Some(0));
    }

    #[tokio::test]
    async fn real_job_takes_over_admission_from_the_benchmark() {
        use nurvoice_node::{Audio, Caller, Node, NodeConfig, SpeedBook, Submission};
        use nurvoice_proto::{api::{Roles, JobState}, sync::DeviceId};
        let mut worker = AsrWorker::new(WorkerConfig {
            asr_exe: "unused".into(), model: "unused".into(), engine: None, gpu: true,
            gpu_wait: GpuWait::Never, gpu_min_free_vram_mb: 2560, model_name: "test".into(),
            unload_after: Duration::from_secs(60), ffmpeg: None, beam_size: 1, threads: 0,
            vad_model: None, language: None,
        });
        // A warm model, but every admission check now reports 90% usage.
        // No real child or driver is needed to exercise the wait path.
        worker.loaded.store(true, Ordering::SeqCst);
        let mut busy = admission(4096);
        busy.probe = Box::new(Probe { total: 4096, calls: 1 });
        let a = Arc::new(Mutex::new(busy));
        worker.admission = Some(a.clone());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("speeds.json");
        std::fs::write(&path, r#"{"test":{"model":"test","rate":37.9,"samples":6}}"#).unwrap();
        let node = Node::builder(NodeConfig::new(DeviceId::new(), "worker", Roles::COMPUTE))
            .speeds(Arc::new(SpeedBook::open(&path))).transcriber(Arc::new(worker)).benchmark(true).build();
        node.model_ready();
        tokio::time::timeout(Duration::from_secs(3), async {
            while a.lock().unwrap().gate.busy_pct != Some(90) { tokio::task::yield_now().await; }
            let (job, _) = node.submit(Submission::from_caller(&Caller::Local, Default::default(),
                Audio::new(wav(16_000).into(), None, None))).unwrap();
            while !node.health().waiting_for_gpu() { tokio::task::yield_now().await; }
            let running = node.job(&job.id).unwrap();
            assert_eq!(running.state, JobState::Running);
            assert!(running.gpu_wait_ms.is_some());
            node.cancel(&job.id).unwrap();
        }).await.unwrap();
    }

    /// A card without driver history that shows the load of the last run for
    /// a moment longer, and whatever `foreign` puts on it.
    #[cfg(unix)]
    struct Card { ran: PathBuf, foreign: Arc<AtomicU64> }

    #[cfg(unix)]
    impl GpuProbe for Card {
        fn sample(&mut self) -> anyhow::Result<Option<GpuSample>> {
            let own = std::fs::metadata(&self.ran).and_then(|m| m.modified()).ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age < Duration::from_millis(400));
            let foreign = self.foreign.load(Ordering::SeqCst) as u32;
            Ok(Some(GpuSample { util_pct: if own { 100 } else { foreign }, mem_free_mb: 4096, mem_used_mb: 0 }))
        }
        fn info(&mut self) -> Option<GpuInfo> { None }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_next_job_does_not_wait_for_the_load_of_the_last_one() {
        use std::os::unix::fs::PermissionsExt;
        use nurvoice_node::{Audio, Caller, Node, NodeConfig, Submission};
        use nurvoice_proto::{api::{JobState, Roles}, sync::DeviceId};

        let dir = tempfile::tempdir().unwrap();
        let (exe, ran) = (dir.path().join("child"), dir.path().join("ran"));
        // Speaks just enough of the protocol: 16000 samples of four bytes.
        std::fs::write(&exe, format!(r#"#!/bin/sh
while read -r line; do
  case "$line" in
    *Preload*) echo '{{"Loaded":{{"load_ms":1,"caps":{{"language_select":false,"prompt":false,"beam":false,"timestamps":false,"translate":false,"max_secs":null}}}}}}' ;;
    *) head -c 64000 >/dev/null; sleep 0.2; touch '{}'
       echo '{{"Done":{{"text":"ok","segments":[],"elapsed_ms":200}}}}' ;;
  esac
done
"#, ran.display())).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut worker = AsrWorker::new(WorkerConfig {
            asr_exe: exe, model: "unused".into(), engine: None, gpu: true,
            gpu_wait: GpuWait::Never, gpu_min_free_vram_mb: 2560, model_name: "test".into(),
            unload_after: Duration::from_secs(60), ffmpeg: None, beam_size: 1, threads: 0,
            vad_model: None, language: None,
        });
        let window = Duration::from_secs(3);
        let foreign = Arc::new(AtomicU64::new(0));
        let mut a = admission(4096);
        a.probe = Box::new(Card { ran, foreign: foreign.clone() });
        a.policy = Policy { window, ..Policy::default() };
        worker.own = OwnLoad::default();
        a.gate = Gate::new(worker.own.clone());
        worker.admission = Some(Arc::new(Mutex::new(a)));
        let node = Node::builder(NodeConfig::new(DeviceId::new(), "worker", Roles::COMPUTE))
            .transcriber(Arc::new(worker)).build();
        let submit = || node.submit(Submission::from_caller(&Caller::Local, Default::default(),
            Audio::new(wav(16_000).into(), None, None))).unwrap().0;
        let run = async || {
            let start = std::time::Instant::now();
            let job = node.wait(&submit().id).await.unwrap();
            assert_eq!(job.state, JobState::Done, "{:?}", job.error);
            start.elapsed()
        };
        assert!(run().await >= window, "nothing is known about the card yet");
        for _ in 0..2 {
            let took = run().await;
            assert!(took < window / 2, "waited {took:?} for its own load");
        }
        // Somebody else took the card while the last job ran.
        foreign.store(90, Ordering::SeqCst);
        let blocked = submit();
        tokio::time::sleep(window + Duration::from_secs(1)).await;
        assert!(node.job(&blocked.id).unwrap().gpu_wait_ms.is_some(), "foreign load must block");
        node.cancel(&blocked.id).unwrap();
    }
}
