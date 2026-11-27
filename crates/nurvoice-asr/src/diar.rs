//! Who speaks when on the other side of a gespräch: NVIDIA Streaming
//! Sortformer v2 (nurvoice_diar::sortformer) as an engine of the child. It
//! answers a `Transcribe` with segments that carry a speaker number and no
//! text; nurvoiced starts a child of its own for it after the transcription
//! and ends it right afterwards. Always on the processor (0.9 s per minute of
//! audio with four threads), so no GPU provider is involved.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, anyhow};
use nurvoice_base::asr_proto::{Aborted, AsrParams, Caps, Engine, Raw, Segment, cpu_threads};
use nurvoice_diar::sortformer::{PostProcess, Sortformer, segments};

/// Threads for the model: it runs in the background after a gespräch,
/// next to whatever the user does; four was the setting of the measurement.
const MAX_THREADS: u32 = 4;

pub struct Diar {
    model: Sortformer,
}

/// The ONNX file of a model: the path itself, or the first `.onnx` in a
/// catalog model's directory.
pub fn onnx_file(model: &Path) -> Result<PathBuf> {
    if model.is_file() {
        return Ok(model.to_path_buf());
    }
    let mut found: Vec<PathBuf> = std::fs::read_dir(model)
        .map_err(|e| anyhow!("{}: {e}", model.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "onnx"))
        .collect();
    found.sort();
    found.into_iter().next().ok_or_else(|| anyhow!("no .onnx file in {}", model.display()))
}

impl Diar {
    pub fn load(model: &Path) -> Result<Self> {
        let file = onnx_file(model)?;
        let threads = cpu_threads().min(MAX_THREADS) as usize;
        log::info!("speaker separation {} on {threads} threads", file.display());
        Ok(Self { model: Sortformer::new(&file, threads)? })
    }
}

/// Speaker segments of the post-processing in milliseconds, numbered as the
/// model's output slots ("spk2" -> 2).
pub fn to_segments(segs: Vec<nurvoice_diar::Segment>) -> Vec<Segment> {
    segs.into_iter()
        .map(|s| Segment {
            start_ms: (s.start * 1000.0).round() as i64,
            end_ms: (s.end * 1000.0).round() as i64,
            text: String::new(),
            speaker: s.speaker.trim_start_matches("spk").parse().ok(),
        })
        .collect()
}

impl Engine for Diar {
    fn transcribe(&mut self, samples: &[f32], _: &AsrParams, abort: &AtomicBool) -> Result<Raw> {
        let preds = self.model.predict_until(samples, &|| abort.load(Ordering::Relaxed))?.ok_or(Aborted)?;
        let secs = samples.len() as f64 / 16_000.0;
        // NeMo's callhome configuration, the primary setting of the measurement
        let segments = to_segments(segments(&preds, &PostProcess::CALLHOME, secs));
        Ok(Raw { text: String::new(), segments })
    }

    fn caps(&self) -> Caps {
        Caps { language_select: false, prompt: false, beam: false, timestamps: true, translate: false, max_secs: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_slots_become_numbers() {
        let s = to_segments(vec![
            nurvoice_diar::Segment { start: 0.24, end: 1.5, speaker: "spk0".into() },
            nurvoice_diar::Segment { start: 1.6, end: 2.0004, speaker: "spk3".into() },
        ]);
        assert_eq!((s[0].start_ms, s[0].end_ms, s[0].speaker), (240, 1500, Some(0)));
        assert_eq!((s[1].end_ms, s[1].speaker, s[1].text.as_str()), (2000, Some(3), ""));
    }

    #[test]
    fn the_onnx_file_of_a_catalog_directory() {
        let d = std::env::temp_dir().join(format!("nv-diar-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert!(onnx_file(&d).unwrap_err().to_string().contains("no .onnx"));
        std::fs::write(d.join("LICENSE.txt"), b"x").unwrap();
        std::fs::write(d.join("diar.onnx"), b"x").unwrap();
        assert_eq!(onnx_file(&d).unwrap(), d.join("diar.onnx"));
        assert_eq!(onnx_file(&d.join("diar.onnx")).unwrap(), d.join("diar.onnx"));
        std::fs::remove_dir_all(d).unwrap();
    }
}
