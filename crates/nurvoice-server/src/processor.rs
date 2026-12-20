//! The worker role without a local model: the audio goes to a processor
//! behind an OpenAI-compatible `/v1/audio/transcriptions`
//! (`nurvoice-processor`; Groq by default) and the text comes back.
//!
//! The server decodes the upload itself and sends the processor what it
//! decoded (16 kHz mono 16 bit WAV, named `audio.wav`), never the client's
//! bytes: what is billed and what is processed are the same samples, so two
//! parsers cannot disagree about the length. That length (at least the
//! processor's minimum billing) is counted against the client's allowance
//! before the audio leaves, and is taken back when no transcript comes, so
//! a busy or failing processor costs the
//! client nothing and the job waits (`429`, `Retry-After`, `param`
//! [`WAIT_PROCESSOR`]) instead of failing. A job is never handed to another
//! processor or to a local model behind the client's back.
//!
//! The WAV is about 1.9 MB per minute. When it exceeds
//! [`ProcessorConfig::max_request_bytes`] (default 24 MB, just under Groq's
//! 25 MB free-tier limit, about 12.5 minutes) the job is refused with `413`
//! and nothing is counted; there is no FLAC encoder in the workspace, so
//! there is no compressed fallback. Nothing of the
//! audio or the text touches the disk or the log.

use std::path::PathBuf;
use std::sync::Arc;

use nurvoice_node::cloud::WAIT_PROCESSOR;
use nurvoice_node::{BackendStatus, BoxFuture, CancelToken, TranscribeJob, Transcriber};
use nurvoice_processor::{Client, Error as ProcessorError, Request, Settings};
use nurvoice_proto::api::{ApiError, ErrorCode, ModelStatus, Segment, TranscriptionVerbose};

use crate::decode;
use crate::worker::sample_budget;

#[derive(Clone, Debug)]
pub struct ProcessorConfig {
    pub settings: Settings,
    /// Optional fallback for formats the built-in decoder cannot read.
    pub ffmpeg: Option<PathBuf>,
    /// Language when the request names none; `None`: the processor detects.
    pub language: Option<String>,
    /// Largest request body (the WAV) sent to the processor; larger jobs are
    /// refused with 413 and not counted.
    pub max_request_bytes: usize,
}

/// Default for [`ProcessorConfig::max_request_bytes`].
pub const DEFAULT_MAX_REQUEST_BYTES: usize = 24 * 1024 * 1024;

const WAV_HEADER_BYTES: usize = 44;

/// Most samples decoded for a request of at most `max_request_bytes`: one
/// more than the WAV holds, so that longer audio is seen to be too long.
pub fn decode_limit(max_request_bytes: usize) -> usize {
    max_request_bytes / 2 + 1
}

/// 16 kHz mono 16 bit WAV of `samples`.
fn encode_wav(samples: &[f32]) -> Vec<u8> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: decode::RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut out = std::io::Cursor::new(Vec::with_capacity(WAV_HEADER_BYTES + samples.len() * 2));
    {
        let mut w = hound::WavWriter::new(&mut out, spec).expect("in-memory WAV header");
        for &s in samples {
            w.write_sample((s.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16).expect("in-memory WAV sample");
        }
        w.finalize().expect("in-memory WAV end");
    }
    out.into_inner()
}

fn too_long_for_processor() -> ApiError {
    ApiError::new(ErrorCode::PayloadTooLarge, "the audio is too long for the processor").with_param("file")
}

pub struct ProcessorWorker {
    cfg: ProcessorConfig,
    client: Arc<Client>,
}

impl ProcessorWorker {
    pub fn new(cfg: ProcessorConfig) -> Result<Self, ProcessorError> {
        let client = Arc::new(Client::new(&cfg.settings)?);
        Ok(Self { cfg, client })
    }

    async fn run(&self, job: &TranscribeJob, cancel: CancelToken) -> Result<TranscriptionVerbose, ApiError> {
        let bytes = job.audio.bytes.clone();
        let ffmpeg = self.cfg.ffmpeg.clone();
        // as in the local worker: a small upload can hold hours, so it is
        // decoded no further than what is left of the client's allowance
        let (budget, daily) = sample_budget(job.audio_left_ms());
        let max_bytes = self.cfg.max_request_bytes;
        // and no further than what the WAV may hold: longer audio is found
        // out while decoding, not after it filled memory
        let cap = decode_limit(max_bytes);
        let max = budget.min(cap);
        let budget_binds = budget < cap;
        let decoded = tokio::task::spawn_blocking(move || {
            let samples = decode::to_16k_mono_within(&bytes, ffmpeg.as_deref(), max)?;
            // encoded only when it fits; the length is known either way
            let wav = (WAV_HEADER_BYTES + samples.len() * 2 <= max_bytes).then(|| encode_wav(&samples));
            Ok::<_, ApiError>((samples.len(), wav))
        })
        .await
            .map_err(|e| ApiError::new(ErrorCode::Internal, format!("decoding: {e}")))?;
        let (frames, wav) = match decoded {
            Err(e) if daily && budget_binds && e.code == ErrorCode::PayloadTooLarge => {
                return Err(job.audio_refused().unwrap_or(e));
            }
            Err(e) if e.code == ErrorCode::PayloadTooLarge && cap < decode::MAX_SAMPLES => {
                return Err(too_long_for_processor());
            }
            other => other?,
        };
        if frames == 0 {
            return Err(ApiError::new(ErrorCode::BadRequest, "the upload holds no audio").with_param("file"));
        }
        // refused before anything is counted
        let Some(audio) = wav else {
            return Err(too_long_for_processor());
        };
        let duration = frames as f64 / f64::from(decode::RATE);
        // counted before the audio leaves; given back below if no text comes
        job.charge_audio(duration)?;
        if cancel.is_cancelled() {
            return Err(ApiError::new(ErrorCode::Cancelled, "cancelled"));
        }

        let language = job
            .request
            .language
            .clone()
            .or_else(|| self.cfg.language.clone())
            .filter(|l| !l.is_empty() && l != "auto");
        let prompt = job.request.prompt.clone().filter(|p| !p.is_empty());
        let client = self.client.clone();
        // the name and type are ours, not the client's
        let (name, content_type) = ("audio.wav", "audio/wav");
        let lang = language.clone();
        let call = tokio::task::spawn_blocking(move || {
            client.transcribe(&Request {
                audio: &audio,
                file_name: name,
                content_type,
                language: lang.as_deref(),
                prompt: prompt.as_deref(),
            })
        });
        job.progress.mark(nurvoice_proto::timeline::Reason::Transcribing);
        let answer = tokio::select! {
            a = call => a.map_err(|e| ApiError::new(ErrorCode::Internal, e.to_string()))?,
            // the call runs on until its timeout; its audio stays counted
            _ = cancel.cancelled() => return Err(ApiError::new(ErrorCode::Cancelled, "cancelled")),
        };
        match answer {
            Ok(t) => Ok(TranscriptionVerbose {
                task: "transcribe".into(),
                language: t.language.or(language).unwrap_or_default(),
                duration: t.duration.unwrap_or(duration),
                text: t.text,
                segments: t
                    .segments
                    .into_iter()
                    .enumerate()
                    .map(|(i, s)| Segment {
                        id: i as u32,
                        seek: 0,
                        start: s.start,
                        end: s.end,
                        text: s.text,
                        tokens: Vec::new(),
                        temperature: 0.0,
                        avg_logprob: 0.0,
                        compression_ratio: 0.0,
                        no_speech_prob: 0.0,
                        speaker: None,
                    })
                    .collect(),
                words: None,
                model: Some(self.cfg.settings.model.clone()),
                job_id: Some(job.id),
                recording: None,
            }),
            Err(e) => {
                // no transcript was delivered: nothing is charged. A
                // timeout or an answer that is no transcript may have been
                // billed all the same, so one job id gets its count back
                // only twice; then it fails for good.
                let unsure = matches!(e, ProcessorError::Busy { status: None, .. } | ProcessorError::BadAnswer);
                if unsure && !job.refund_audio_limited() {
                    log::warn!("processor: job {} failed {} times without a transcript; not repeated", job.id, nurvoice_node::usage::MAX_GIVEN_BACK + 1);
                    return Err(ApiError::new(
                        ErrorCode::ModelUnavailable,
                        "the processor gave no transcript for this audio again; the job is not repeated",
                    ));
                }
                if !unsure {
                    job.refund_audio();
                }
                Err(api_error(&e))
            }
        }
    }
}

/// What the client is told. Never the processor's own words: they could
/// carry anything.
fn api_error(e: &ProcessorError) -> ApiError {
    match e {
        ProcessorError::Busy { retry_after_s, .. } => ApiError::new(
            ErrorCode::RateLimited,
            "the processor is busy; the job waits and runs again later",
        )
        .with_retry(u32::try_from(*retry_after_s).unwrap_or(u32::MAX))
        .with_param(WAIT_PROCESSOR),
        ProcessorError::Unauthorized { .. } => {
            log::error!("the processor refuses this server's key; the operator has to fix it");
            ApiError::new(ErrorCode::ModelUnavailable, "the processor is not available")
        }
        ProcessorError::Rejected { status: 413 } => {
            ApiError::new(ErrorCode::PayloadTooLarge, "the processor takes no audio this large").with_param("file")
        }
        ProcessorError::Rejected { status: 400 | 415 | 422 } => {
            ApiError::new(ErrorCode::BadRequest, "the processor could not read this audio").with_param("file")
        }
        ProcessorError::Rejected { .. } | ProcessorError::BadAnswer => {
            ApiError::new(ErrorCode::ModelUnavailable, "the processor gave no transcript")
        }
        ProcessorError::Setup(m) => {
            log::error!("{m}");
            ApiError::new(ErrorCode::ModelUnavailable, "the processor is not set up")
        }
    }
}

impl Transcriber for ProcessorWorker {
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
                name: self.cfg.settings.model.clone(),
                // nothing to load here
                loaded: true,
                backend: Some(self.cfg.settings.provider.as_str().to_string()),
                speakers: false,
            }),
            vram: None,
        }
    }
}
