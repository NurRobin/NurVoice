//! The ONNX model families (Parakeet, Canary, Cohere) through transcribe-rs and
//! ONNX Runtime. Long audio is cut at speech pauses (Silero VAD as ONNX, see
//! [`crate::pieces`]); the abort flag is checked between the pieces, since a
//! running ONNX session cannot be stopped.
//!
//! ONNX Runtime itself is linked statically (ort's prebuilt binaries); the
//! CUDA execution provider is a shared library ORT loads at runtime from the
//! folder of the executable (`libonnxruntime_providers_cuda.so` with
//! `libonnxruntime_providers_shared.so`, on Windows the matching DLLs). It
//! needs CUDA and cuDNN 9; when it cannot load, ORT runs on the CPU.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, anyhow, bail};
use nurvoice_base::asr_proto::{Aborted, AsrParams, Caps, Engine, Raw};
use nurvoice_models::{Catalog, Engine as Family};
use transcribe_rs::onnx::Quantization;
use transcribe_rs::onnx::canary::{CanaryModel, CanaryParams};
use transcribe_rs::onnx::cohere::{CohereModel, CohereParams};
use transcribe_rs::onnx::parakeet::{ParakeetModel, ParakeetParams, TimestampGranularity};
use transcribe_rs::vad::{SileroVad, Vad};
use transcribe_rs::{OrtAccelerator, TranscriptionResult, set_ort_accelerator};

use crate::pieces::{self, FRAME, PieceText};

/// Catalog id of the Silero VAD in ONNX form.
pub const VAD_ID: &str = "silero-vad-onnx";
const RATE: usize = 16_000;

enum Model {
    Parakeet(ParakeetModel),
    Canary(CanaryModel),
    Cohere(CohereModel),
}

pub struct Onnx {
    model: Model,
    family: Family,
    caps: Caps,
    /// Silero; `None` when it is not installed: pieces are then cut at the quietest stretches.
    vad: Option<SileroVad>,
}

/// Picks CUDA when asked and usable, else the CPU, for every session created
/// afterwards. Returns what is used, for the log; with `require` a GPU that
/// cannot run is an error instead.
fn choose_accelerator(use_gpu: bool, require: bool) -> Result<&'static str> {
    if !use_gpu {
        set_ort_accelerator(OrtAccelerator::CpuOnly);
        return Ok("cpu (use_gpu = false)");
    }
    #[cfg(feature = "ort-cuda")]
    {
        use ort::ep::ExecutionProvider;
        // registering on a throwaway builder fails if the provider library or
        // one of its dependencies (cuDNN) is missing; ORT would otherwise fall
        // back to the CPU without saying so
        let probe = ort::session::Session::builder()
            .map_err(|e| e.to_string())
            .and_then(|mut b| ort::ep::CUDA::default().register(&mut b).map_err(|e| e.to_string()));
        match probe {
            Ok(()) => {
                set_ort_accelerator(OrtAccelerator::Cuda);
                Ok("cuda")
            }
            Err(e) if require => bail!("CUDA not usable for onnx: {e}"),
            Err(e) => {
                log::warn!("onnx: CUDA not usable, running on the CPU: {e}");
                set_ort_accelerator(OrtAccelerator::CpuOnly);
                Ok("cpu (cuda not usable)")
            }
        }
    }
    #[cfg(not(feature = "ort-cuda"))]
    {
        if require {
            bail!("this build runs onnx models on the processor only");
        }
        set_ort_accelerator(OrtAccelerator::CpuOnly);
        Ok("cpu (built without a gpu provider)")
    }
}

/// The ONNX VAD from the catalog, if it is installed.
pub fn vad_path(catalog: &Catalog, models_dir: &Path) -> Option<PathBuf> {
    let m = catalog.get(VAD_ID)?;
    (nurvoice_models::state(m, models_dir) == nurvoice_models::State::Installed).then(|| m.path_in(models_dir))
}

impl Onnx {
    pub fn load(family: Family, dir: &Path, use_gpu: bool, require_gpu: bool, vad: Option<&Path>) -> Result<Self> {
        if !dir.is_dir() {
            bail!("{} model {} is not a directory", family.name(), dir.display());
        }
        let caps = family.caps().ok_or_else(|| anyhow!("{} is not an onnx speech model", family.name()))?;
        let accel = choose_accelerator(use_gpu, require_gpu)?;
        let q = Quantization::Int8;
        let err = |e: transcribe_rs::TranscribeError| anyhow!("loading {} model {}: {e}", family.name(), dir.display());
        let model = match family {
            Family::Parakeet => Model::Parakeet(ParakeetModel::load(dir, &q).map_err(err)?),
            Family::Canary => Model::Canary(CanaryModel::load(dir, &q).map_err(err)?),
            Family::Cohere => Model::Cohere(CohereModel::load(dir, &q).map_err(err)?),
            _ => bail!("{} is not an onnx speech model", family.name()),
        };
        let vad = match vad {
            Some(p) => Some(SileroVad::new(p, pieces::PAUSE_BELOW).map_err(|e| anyhow!("loading vad {}: {e}", p.display()))?),
            None => {
                log::warn!("onnx: no {VAD_ID} installed, long recordings are cut at the quietest stretches");
                None
            }
        };
        log::info!("onnx: {} from {} on {accel}, vad {}", family.name(), dir.display(), if vad.is_some() { "silero" } else { "energy" });
        Ok(Self { model, family, caps, vad })
    }

    /// Speech probability per frame; checks `abort` now and then.
    fn scores(&mut self, samples: &[f32], abort: &AtomicBool) -> Result<Vec<f32>> {
        let Some(vad) = self.vad.as_mut() else { return Ok(pieces::energy_scores(samples)) };
        vad.reset();
        let mut out = Vec::with_capacity(samples.len() / FRAME);
        for (i, frame) in samples.as_chunks::<FRAME>().0.iter().enumerate() {
            if i % 2000 == 0 && abort.load(Ordering::Relaxed) {
                return Err(Aborted.into());
            }
            out.push(vad.speech_probability(frame).map_err(|e| anyhow!("vad: {e}"))?);
        }
        Ok(out)
    }

    fn run(&mut self, samples: &[f32], p: &AsrParams) -> Result<TranscriptionResult> {
        let secs = samples.len() as f32 / RATE as f32;
        let budget = token_budget(secs);
        let r = match &mut self.model {
            Model::Parakeet(m) => m.transcribe_with(
                samples,
                &ParakeetParams { language: None, timestamp_granularity: Some(TimestampGranularity::Segment) },
            ),
            // without a language both decode as English; the settings default to the system language
            Model::Canary(m) => {
                let mut params = CanaryParams {
                    language: p.language.clone(),
                    target_language: p.language.clone(),
                    max_sequence_length: budget,
                    ..Default::default()
                };
                let first = m.transcribe_with(samples, &params);
                match first {
                    Ok(r) if runaway(&r.text, secs) => {
                        // seen on German speech with an English start: the
                        // decoder counts "1. 2. 3. 5. 5. ..." until the limit;
                        // without number normalisation it transcribes normally
                        log::warn!("canary: runaway output on {secs:.1} s, again without itn");
                        params.use_itn = false;
                        m.transcribe_with(samples, &params)
                    }
                    r => r,
                }
            }
            Model::Cohere(m) => m.transcribe_with(
                samples,
                &CohereParams { language: p.language.clone(), translate: false, max_new_tokens: Some(budget) },
            ),
        };
        r.map_err(|e| anyhow!("{}: {e}", self.family.name()))
    }
}

/// Most tokens a decoder may emit for `secs` of audio: fast speech is about
/// four words, a dozen tokens a second; more is a decoder that runs away.
fn token_budget(secs: f32) -> usize {
    (secs * 16.0) as usize + 32
}

/// Text that cannot have been spoken in `secs`: far more words than anyone
/// says in that time, or one word making up half of a longer text.
fn runaway(text: &str, secs: f32) -> bool {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() as f32 > secs * 6.0 + 4.0 {
        return true;
    }
    if words.len() < 12 {
        return false;
    }
    let mut counts = std::collections::HashMap::new();
    for w in &words {
        *counts.entry(*w).or_insert(0usize) += 1;
    }
    counts.values().any(|c| c * 2 > words.len())
}

impl Engine for Onnx {
    fn caps(&self) -> Caps {
        self.caps
    }

    fn transcribe(&mut self, samples: &[f32], p: &AsrParams, abort: &AtomicBool) -> Result<Raw> {
        let max = self.caps.max_secs.map_or(usize::MAX, |s| s as usize * RATE);
        let (ranges, scores) = if samples.len() > max {
            let scores = self.scores(samples, abort)?;
            (pieces::pieces(samples.len(), &scores, max, max / 4), Some(scores))
        } else {
            // one piece: the whole recording
            let whole = 0..samples.len();
            (vec![whole], None)
        };
        let speech = scores.as_deref().filter(|_| self.vad.is_some());
        pieces::transcribe_pieces(samples, &ranges, speech, abort, |piece| {
            let res = self.run(piece, p)?;
            let segments = res.segments.map(|segs| segs.into_iter().map(|s| (s.start, s.end, s.text)).collect());
            Ok(PieceText { text: res.text, segments })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runaway_output_is_recognised() {
        let s05 = "1. 2. 3. 4. 4. 5. 5. 5. 5. 5. 5. 5. 5. 5. 5. 5. 5. 5. 5. 5.";
        assert!(runaway(s05, 6.0), "one token half of the text");
        assert!(runaway(&"eins zwei drei ".repeat(20), 6.0), "too many words for 6 s");
        let ok = "Perpetual müssen wir noch das Onboarding fixen, the second screen is basically empty.";
        assert!(!runaway(ok, 6.0));
        assert!(!runaway("ja ja ja", 1.0), "short answers are fine");
        assert_eq!(token_budget(30.0), 512);
    }
}
