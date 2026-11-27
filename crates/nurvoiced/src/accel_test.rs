//! Self-test of a GPU build of the transcription child (Request::AccelTest):
//! the built-in sentence (assets/accel-test.wav, synthetic speech) through
//! that build, compared word by word with the known text. Whisper through
//! Vulkan writes wrong text on some cards and drivers without any error, so
//! the settings switch it on only when this passes. The ONNX models are timed
//! against the processor as well ([`compare`]): on a fast processor they are
//! slower on the card, which is why they run on the processor by default.

use std::time::Instant;

use anyhow::{Context, Result, bail};
use nurvoice_base::ipc::AccelTestResult;

use crate::asr::AsrParams;
use crate::asr_process::{AsrProcess, ChildSpec};
use crate::wer;

/// What assets/accel-test.wav says.
pub const SENTENCE: &str = "Please remind me to call the dentist tomorrow morning and buy fresh bread on the way home.";
pub const LANGUAGE: &str = "en";
/// Highest word error rate that passes: two of the 17 words. A working build
/// gets every word right; the failures reported for Vulkan are whole
/// sentences of wrong words or random capitals.
pub const MAX_WER: f64 = 0.15;

const WAV: &[u8] = include_bytes!("../assets/accel-test.wav");

/// The test sentence as 16 kHz mono samples.
pub fn samples() -> Result<Vec<f32>> {
    let mut r = hound::WavReader::new(WAV).context("built-in test sentence")?;
    let spec = r.spec();
    if spec.sample_rate != 16_000 || spec.channels != 1 || spec.bits_per_sample != 16 {
        bail!("built-in test sentence is not 16 kHz mono 16 bit");
    }
    Ok(r.samples::<i16>().map(|s| s.map(|v| f32::from(v) / 32768.0)).collect::<Result<_, _>>()?)
}

/// Words compared with their case, so random capitals count as errors; only
/// the first letter of the sentence may differ.
fn cased_words(s: &str) -> Vec<String> {
    let mut w = wer::words(s);
    if let Some(first) = w.first_mut() {
        *first = first.to_lowercase();
    }
    w
}

/// Scores what the child heard.
pub fn score(heard: &str, elapsed_ms: u64) -> AccelTestResult {
    let (r, h) = (cased_words(SENTENCE), cased_words(heard));
    let errors = wer::distance(&r, &h);
    let rate = errors as f64 / r.len() as f64;
    AccelTestResult {
        passed: rate <= MAX_WER,
        wer: rate,
        errors: errors as u32,
        words: r.len() as u32,
        heard: heard.trim().to_string(),
        expected: SENTENCE.to_string(),
        elapsed_ms,
        cpu_ms: None,
    }
}

/// The card passes when it heard the sentence and was faster than the processor.
pub fn verdict(heard: &str, gpu_ms: u64, cpu_ms: u64) -> AccelTestResult {
    let mut r = score(heard, gpu_ms);
    r.passed &= gpu_ms < cpu_ms;
    r.cpu_ms = Some(cpu_ms);
    r
}

/// The sentence through an ONNX model on the card (`gpu`) and on the
/// processor (`cpu`). Each child loads the model and transcribes once to warm
/// up; the faster of two further runs counts.
pub fn compare(gpu: &ChildSpec, cpu: &ChildSpec, base: &AsrParams) -> Result<AccelTestResult> {
    let samples = samples()?;
    let params = AsrParams { language: Some(LANGUAGE.into()), initial_prompt: None, vad_model: None, ..base.clone() };
    let timed = |spec: &ChildSpec| -> Result<(String, u64)> {
        let mut child = AsrProcess::spawn(spec)?;
        child.preload().context("loading the model")?;
        let mut text = child.transcribe(&samples, &params, None).context("transcribing the test sentence")?.text;
        let mut best = u64::MAX;
        for _ in 0..2 {
            let t = Instant::now();
            text = child.transcribe(&samples, &params, None).context("transcribing the test sentence")?.text;
            best = best.min(t.elapsed().as_millis() as u64);
        }
        Ok((text, best))
    };
    let (heard, gpu_ms) = timed(gpu).context("on the graphics card")?;
    let (_, cpu_ms) = timed(cpu).context("on the processor")?;
    Ok(verdict(&heard, gpu_ms, cpu_ms))
}

/// Starts the child for `spec`, loads its model and transcribes the
/// sentence. `base` gives beam size and threads; language and VAD are fixed.
pub fn run(spec: &ChildSpec, base: &AsrParams) -> Result<AccelTestResult> {
    let samples = samples()?;
    let params = AsrParams { language: Some(LANGUAGE.into()), initial_prompt: None, vad_model: None, ..base.clone() };
    let t = Instant::now();
    let mut child = AsrProcess::spawn(spec)?;
    child.preload().context("loading the model")?;
    let text = child.transcribe(&samples, &params, None).context("transcribing the test sentence")?.text;
    Ok(score(&text, t.elapsed().as_millis() as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sentence_is_built_in() {
        let s = samples().unwrap();
        let secs = s.len() as f32 / 16_000.0;
        assert!((4.0..8.0).contains(&secs), "{secs} s");
        assert!(s.iter().any(|v| v.abs() > 0.1), "not silent");
    }

    #[test]
    fn scoring() {
        let ok = score("Please remind me to call the dentist tomorrow morning and buy fresh bread on the way home.", 5);
        assert!(ok.passed && ok.errors == 0 && ok.words == 17, "{ok:?}");
        let ok = score(" please remind me to call the dentist tomorrow morning, and buy fresh bread on the way home", 5);
        assert!(ok.passed && ok.errors == 0, "first letter and punctuation do not count: {ok:?}");
        let near = score("Please remind me to call the dentist tomorrow morning and buy fresh bread on my way.", 5);
        assert!(near.passed && near.errors == 2, "{near:?}");
        let caps = score("Please reMind me To call The dentist Tomorrow morning and buy fresh bread on the way home.", 5);
        assert!(!caps.passed && caps.errors == 4, "random capitals fail: {caps:?}");
        let junk = score("[BLANK_AUDIO]", 5);
        assert!(!junk.passed && junk.wer > 0.9, "{junk:?}");
        assert!(!score("", 5).passed);
    }

    #[test]
    fn the_card_must_be_right_and_faster() {
        let right = "Please remind me to call the dentist tomorrow morning and buy fresh bread on the way home.";
        let r = verdict(right, 120, 300);
        assert!(r.passed && r.cpu_ms == Some(300) && r.elapsed_ms == 120, "{r:?}");
        let slower = verdict(right, 426, 171);
        assert!(!slower.passed && slower.errors == 0, "right but slower stays on the processor: {slower:?}");
        assert!(!verdict("[BLANK_AUDIO]", 50, 300).passed, "fast but wrong");
    }
}
