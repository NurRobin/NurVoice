//! sherpa-onnx offline diarization (pyannote segmentation, speaker embeddings,
//! fast clustering) over one 16 kHz mono WAV; prints an `EngineRun` as JSON.
//!
//!   diar-sherpa --segmentation model.onnx --embedding emb.onnx [--threads N]
//!               [--thresholds 0.5,0.6] <track.wav>
//!
//! The speaker count is not given: clustering stops at the distance threshold.
//! Each threshold is one variant; time and memory are those of the first one.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use nurvoice_diar::{EngineRun, Segment, peak_rss_kb, read_wav_16k_mono};
use sherpa_onnx::{
    FastClusteringConfig, OfflineSpeakerDiarization, OfflineSpeakerDiarizationConfig, OfflineSpeakerSegmentationModelConfig,
    OfflineSpeakerSegmentationPyannoteModelConfig, SpeakerEmbeddingExtractorConfig,
};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1));
    let segmentation = opt("--segmentation").context("--segmentation <model.onnx>")?;
    let embedding = opt("--embedding").context("--embedding <model.onnx>")?;
    let threads: i32 = opt("--threads").map_or(Ok(4), |v| v.parse())?;
    let thresholds: Vec<f32> = opt("--thresholds").map_or("0.5", String::as_str).split(',').map(str::parse).collect::<Result<_, _>>()?;
    let wav = PathBuf::from(args.last().context("track.wav")?);

    let audio = read_wav_16k_mono(&wav)?;
    let audio_s = audio.len() as f64 / 16_000.0;
    let config = |threshold: f32| OfflineSpeakerDiarizationConfig {
        segmentation: OfflineSpeakerSegmentationModelConfig {
            pyannote: OfflineSpeakerSegmentationPyannoteModelConfig { model: Some(segmentation.clone()), ..Default::default() },
            num_threads: threads,
            ..Default::default()
        },
        embedding: SpeakerEmbeddingExtractorConfig { model: Some(embedding.clone()), num_threads: threads, ..Default::default() },
        clustering: FastClusteringConfig { num_clusters: -1, threshold, ..Default::default() },
        ..Default::default()
    };

    let t0 = Instant::now();
    let sd = OfflineSpeakerDiarization::create(&config(thresholds[0])).ok_or_else(|| anyhow!("sherpa-onnx refused the config"))?;
    let load_ms = t0.elapsed().as_secs_f64() * 1e3;
    let mut variants = BTreeMap::new();
    let mut process_ms = 0.0;
    let mut peak = 0;
    for (i, &th) in thresholds.iter().enumerate() {
        if i > 0 {
            sd.set_config(&config(th));
        }
        let t1 = Instant::now();
        let result = sd.process(&audio).ok_or_else(|| anyhow!("sherpa-onnx diarization failed"))?;
        if i == 0 {
            process_ms = t1.elapsed().as_secs_f64() * 1e3;
            peak = peak_rss_kb();
        }
        let segs = result
            .sort_by_start_time()
            .into_iter()
            .map(|s| Segment { start: s.start as f64, end: s.end as f64, speaker: format!("spk{}", s.speaker) })
            .collect();
        variants.insert(format!("t{th}"), segs);
    }

    let run = EngineRun { engine: "sherpa-onnx".into(), audio_s, load_ms, process_ms, peak_rss_kb: peak, variants };
    println!("{}", serde_json::to_string(&run)?);
    Ok(())
}
