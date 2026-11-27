//! Streaming Sortformer v2 over one 16 kHz mono WAV; prints an `EngineRun` as JSON.
//!
//!   diar-sortformer --model diar_streaming_sortformer_4spk-v2.onnx [--threads N] <track.wav>
//!
//! Variants: the post-processing of NeMo's published v2 configurations
//! (`callhome`, `dihard3`) over the same frame probabilities.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result};
use nurvoice_diar::sortformer::{PostProcess, Sortformer, segments};
use nurvoice_diar::{EngineRun, peak_rss_kb, read_wav_16k_mono};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1));
    let model = PathBuf::from(opt("--model").context("--model <onnx>")?);
    let threads: usize = opt("--threads").map_or(Ok(4), |v| v.parse())?;
    let wav = PathBuf::from(args.last().context("track.wav")?);

    let audio = read_wav_16k_mono(&wav)?;
    let audio_s = audio.len() as f64 / 16_000.0;
    let t0 = Instant::now();
    let mut model = Sortformer::new(&model, threads)?;
    let load_ms = t0.elapsed().as_secs_f64() * 1e3;
    let t1 = Instant::now();
    let preds = model.predict(&audio)?;
    let mut variants = BTreeMap::new();
    variants.insert("callhome".to_string(), segments(&preds, &PostProcess::CALLHOME, audio_s));
    variants.insert("dihard3".to_string(), segments(&preds, &PostProcess::DIHARD3, audio_s));
    let process_ms = t1.elapsed().as_secs_f64() * 1e3;

    let run = EngineRun { engine: "sortformer-v2".into(), audio_s, load_ms, process_ms, peak_rss_kb: peak_rss_kb(), variants };
    println!("{}", serde_json::to_string(&run)?);
    Ok(())
}
