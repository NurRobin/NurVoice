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
use nurvoice_node::{BackendStatus, BoxFuture, CancelToken, TranscribeJob, Transcriber};
use nurvoice_proto::api::{ApiError, ErrorCode, ModelStatus, Segment, TranscriptionVerbose};

use crate::decode;

#[derive(Clone, Debug)]
pub struct WorkerConfig {
    /// The `nurvoice-asr-<variant>` binary.
    pub asr_exe: PathBuf,
    pub model: PathBuf,
    /// Engine name (`whisper`, `parakeet`, ...); `None`: from the model.
    pub engine: Option<String>,
    pub gpu: bool,
    pub gpu_wait: nurvoice_gpu::GpuWait,
    /// Shown in `/health` and in results.
    pub model_name: String,
    pub unload_after: Duration,
    /// For formats other than WAV and Ogg/Opus.
    pub ffmpeg: Option<PathBuf>,
    pub beam_size: u32,
    /// 0: the engine picks.
    pub threads: u32,
    pub vad_model: Option<String>,
    /// Language when the request names none; `None`: detect.
    pub language: Option<String>,
}

struct Proc {
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    stdout: BufReader<ChildStdout>,
}

impl Proc {
    fn spawn(cfg: &WorkerConfig) -> std::io::Result<Self> {
        let mut cmd = Command::new(&cfg.asr_exe);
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

pub struct AsrWorker {
    cfg: WorkerConfig,
    /// `None` while no model is loaded. Held for the whole job.
    proc: Arc<tokio::sync::Mutex<Option<Proc>>>,
    loaded: Arc<AtomicBool>,
    /// Counts jobs, so an unload timer knows whether one came meanwhile.
    generation: Arc<AtomicU64>,
}

impl AsrWorker {
    pub fn new(cfg: WorkerConfig) -> Self {
        Self {
            cfg,
            proc: Arc::default(),
            loaded: Arc::default(),
            generation: Arc::default(),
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

    /// Do not hold the model lock while waiting: its unload timer may be
    /// exactly what frees enough VRAM. Dropping the probe releases NVML.
    async fn wait_for_gpu(&self, job: &TranscribeJob, cancel: &CancelToken) -> Result<(), ApiError> {
        use nurvoice_proto::api::JobClass;
        if !self.cfg.gpu || self.cfg.gpu_wait.bypass(job.class <= JobClass::Urgent, false) {
            return Ok(());
        }
        let Some(mut probe) = nurvoice_gpu::probe() else { return Ok(()) };
        let mut gate = nurvoice_gpu::Gate::default();
        loop {
            (probe, gate) = tokio::task::spawn_blocking(move || {
                gate.poll(&mut *probe, nurvoice_gpu::Policy::default());
                (probe, gate)
            })
            .await
            .map_err(|e| ApiError::new(ErrorCode::Internal, e.to_string()))?;
            job.progress.set_gpu_wait(gate.reason.clone());
            let Some(next) = gate.next else { return Ok(()) };
            tokio::select! {
                _ = cancel.cancelled() => return Err(ApiError::new(ErrorCode::Cancelled, "cancelled")),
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
        let samples =
            tokio::task::spawn_blocking(move || decode::to_16k_mono(&bytes, ffmpeg.as_deref()))
                .await
                .map_err(|e| ApiError::new(ErrorCode::Internal, format!("decoding: {e}")))??;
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
        if cancel.is_cancelled() {
            return Err(ApiError::new(ErrorCode::Cancelled, "cancelled"));
        }
        let mut slot = self.proc.lock().await;
        self.generation.fetch_add(1, Ordering::SeqCst);
        let proc = match slot.take() {
            Some(p) => p,
            None => {
                let cfg = self.cfg.clone();
                tokio::task::spawn_blocking(move || Proc::spawn(&cfg))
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
        let stdin = proc.stdin.clone();
        let talk = tokio::task::spawn_blocking(move || {
            let mut proc = proc;
            let r = converse(&mut proc, params, samples);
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
