//! NVIDIA Streaming Sortformer v2 (diar_streaming_sortformer_4spk-v2, up to
//! four speakers) on ONNX Runtime: NeMo's log-mel features, the streaming loop
//! with FIFO and speaker cache, and the post-processing of the published v2
//! configurations. The model sees the whole recording chunk by chunk, as
//! NeMo's `forward_streaming` does.
//!
//! Adapted from parakeet-rs (`src/sortformer.rs` and `src/audio.rs` at commit
//! cd5888be, Copyright (c) 2025 Enes Altun, MIT OR Apache-2.0), which follows
//! NeMo's `SortformerEncLabelModel.forward_streaming` and
//! `SortformerModules.streaming_update`. The graph is the parakeet-rs export
//! (`scripts/export_diar_sortformer.py`) with the inputs chunk, chunk_lengths,
//! spkcache, spkcache_lengths, fifo, fifo_lengths.

use std::f32::consts::PI;
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use ndarray::{Array1, Array2, Array3, Axis, s};
use ort::session::Session;
use realfft::RealFftPlanner;

use crate::Segment;

const N_FFT: usize = 512;
const WIN_LENGTH: usize = 400;
const HOP_LENGTH: usize = 160;
const N_MELS: usize = 128;
const PREEMPH: f32 = 0.97;
const LOG_ZERO_GUARD: f32 = 5.960_464_5e-8;
const SAMPLE_RATE: usize = 16_000;

// streaming defaults of the v2 export, overridden by the graph's metadata
const CHUNK_LEN: usize = 124;
const FIFO_LEN: usize = 124;
const SPKCACHE_LEN: usize = 188;
const RIGHT_CONTEXT: usize = 1;
const SUBSAMPLING: usize = 8;
const EMB_DIM: usize = 512;
pub const NUM_SPEAKERS: usize = 4;
const FRAME_DURATION: f64 = 0.08;

// speaker cache compression, from NeMo
const SPKCACHE_SIL_FRAMES_PER_SPK: usize = 3;
const PRED_SCORE_THRESHOLD: f32 = 0.25;
const STRONG_BOOST_RATE: f32 = 0.75;
const WEAK_BOOST_RATE: f32 = 1.5;
const MIN_POS_SCORES_RATE: f32 = 0.5;
const SIL_THRESHOLD: f32 = 0.2;
const MAX_INDEX: usize = 99_999;

/// Post-processing of the frame probabilities into segments.
#[derive(Debug, Clone, Copy)]
pub struct PostProcess {
    pub onset: f32,
    pub offset: f32,
    pub pad_onset: f64,
    pub pad_offset: f64,
    pub min_duration_on: f64,
    pub min_duration_off: f64,
    pub median_window: usize,
}

impl PostProcess {
    /// NeMo `diar_streaming_sortformer_4spk-v2_callhome-part1.yaml`
    pub const CALLHOME: Self = Self {
        onset: 0.641,
        offset: 0.561,
        pad_onset: 0.229,
        pad_offset: 0.079,
        min_duration_on: 0.511,
        min_duration_off: 0.296,
        median_window: 11,
    };
    /// NeMo `diar_streaming_sortformer_4spk-v2_dihard3-dev.yaml`
    pub const DIHARD3: Self = Self {
        onset: 0.56,
        offset: 1.0,
        pad_onset: 0.063,
        pad_offset: 0.002,
        min_duration_on: 0.007,
        min_duration_off: 0.151,
        median_window: 11,
    };
}

pub struct Sortformer {
    session: Session,
    chunk_len: usize,
    fifo_len: usize,
    spkcache_len: usize,
    right_context: usize,
    mel_basis: Array2<f32>,
    // streaming state, reset per recording
    spkcache: Array3<f32>,
    spkcache_preds: Option<Array3<f32>>,
    fifo: Array3<f32>,
    fifo_preds: Array3<f32>,
    mean_sil_emb: Array1<f32>,
    n_sil_frames: usize,
}

impl Sortformer {
    pub fn new(model: &Path, threads: usize) -> Result<Self> {
        let session = Session::builder()
            .map_err(|e| anyhow!("ONNX session: {e}"))?
            .with_intra_threads(threads)
            .map_err(|e| anyhow!("ONNX session options: {e}"))?
            .commit_from_file(model)
            .with_context(|| format!("load {}", model.display()))?;
        let meta = |key: &str, default: usize| -> usize {
            session
                .metadata()
                .ok()
                .and_then(|m| m.custom(key))
                .and_then(|v| v.parse().ok())
                .unwrap_or(default)
        };
        let chunk_len = meta("chunk_len", CHUNK_LEN);
        let fifo_len = meta("fifo_len", FIFO_LEN);
        let spkcache_len = meta("spkcache_len", SPKCACHE_LEN);
        let right_context = meta("right_context", RIGHT_CONTEXT);
        Ok(Self {
            session,
            chunk_len,
            fifo_len,
            spkcache_len,
            right_context,
            mel_basis: mel_filterbank(),
            spkcache: Array3::zeros((1, 0, EMB_DIM)),
            spkcache_preds: None,
            fifo: Array3::zeros((1, 0, EMB_DIM)),
            fifo_preds: Array3::zeros((1, 0, NUM_SPEAKERS)),
            mean_sil_emb: Array1::zeros(EMB_DIM),
            n_sil_frames: 0,
        })
    }

    fn reset(&mut self) {
        self.spkcache = Array3::zeros((1, 0, EMB_DIM));
        self.spkcache_preds = None;
        self.fifo = Array3::zeros((1, 0, EMB_DIM));
        self.fifo_preds = Array3::zeros((1, 0, NUM_SPEAKERS));
        self.mean_sil_emb = Array1::zeros(EMB_DIM);
        self.n_sil_frames = 0;
    }

    /// Speaker probabilities per 80 ms frame, shape (frames, 4), for a whole
    /// 16 kHz mono recording.
    pub fn predict(&mut self, audio: &[f32]) -> Result<Array2<f32>> {
        Ok(self.predict_until(audio, &|| false)?.unwrap_or_else(|| Array2::zeros((0, NUM_SPEAKERS))))
    }

    /// [`Sortformer::predict`] that asks `stop` before each chunk (about 10 s
    /// of audio) and gives `None` once it says yes; a running ONNX session
    /// cannot be interrupted.
    pub fn predict_until(&mut self, audio: &[f32], stop: &dyn Fn() -> bool) -> Result<Option<Array2<f32>>> {
        self.reset();
        let features = self.mel_features(audio);
        let total = features.shape()[1];
        let stride = self.chunk_len * SUBSAMPLING;
        let feed = (self.chunk_len + self.right_context) * SUBSAMPLING;
        let mut parts = Vec::new();
        for start in (0..total).step_by(stride.max(1)) {
            if stop() {
                return Ok(None);
            }
            let end = (start + feed).min(total);
            let len = end - start;
            let mut chunk = Array3::zeros((1, feed, N_MELS));
            chunk.slice_mut(s![.., ..len, ..]).assign(&features.slice(s![.., start..end, ..]));
            parts.push(self.streaming_update(&chunk, len)?);
        }
        if parts.is_empty() {
            return Ok(Some(Array2::zeros((0, NUM_SPEAKERS))));
        }
        let views: Vec<_> = parts.iter().map(|p| p.view()).collect();
        Ok(Some(ndarray::concatenate(Axis(0), &views)?))
    }

    fn streaming_update(&mut self, chunk: &Array3<f32>, current_len: usize) -> Result<Array2<f32>> {
        let cache_len = self.spkcache.shape()[1];
        let fifo_len = self.fifo.shape()[1];
        let (preds, embs) = {
            let outputs = self.session.run(ort::inputs!(
                "chunk" => ort::value::TensorRef::<f32>::from_array_view(chunk.view())?,
                "chunk_lengths" => ort::value::Value::from_array(Array1::from_vec(vec![current_len as i64]))?,
                "spkcache" => ort::value::TensorRef::<f32>::from_array_view(self.spkcache.view())?,
                "spkcache_lengths" => ort::value::Value::from_array(Array1::from_vec(vec![cache_len as i64]))?,
                "fifo" => ort::value::TensorRef::<f32>::from_array_view(self.fifo.view())?,
                "fifo_lengths" => ort::value::Value::from_array(Array1::from_vec(vec![fifo_len as i64]))?
            ))?;
            let to3 = |name: &str| -> Result<Array3<f32>> {
                let (shape, data) = outputs[name].try_extract_tensor::<f32>()?;
                let d: Vec<usize> = shape.iter().map(|&x| x as usize).collect();
                Ok(Array3::from_shape_vec((d[0], d[1], d[2]), data.to_vec())?)
            };
            (to3("spkcache_fifo_chunk_preds")?, to3("chunk_pre_encode_embs")?)
        };
        let valid = current_len.div_ceil(SUBSAMPLING);

        let fifo_preds = preds.slice(s![0, cache_len..cache_len + fifo_len, ..]).to_owned();
        // the right-context frames only gave look-ahead; they are dropped here
        let keep = self.chunk_len.min(valid);
        let chunk_preds = preds.slice(s![0, cache_len + fifo_len..cache_len + fifo_len + keep, ..]).to_owned();
        let chunk_embs = embs.slice(s![.., ..keep, ..]).to_owned();

        self.fifo = cat1(&self.fifo, &chunk_embs);
        self.fifo_preds = ndarray::concatenate(Axis(0), &[fifo_preds.view(), chunk_preds.view()])?.insert_axis(Axis(0));

        let fifo_after = self.fifo.shape()[1];
        if fifo_after > self.fifo_len {
            let pop = self
                .chunk_len
                .max(valid.saturating_sub(self.fifo_len) + fifo_len)
                .min(fifo_after);
            let pop_embs = self.fifo.slice(s![.., ..pop, ..]).to_owned();
            let pop_preds = self.fifo_preds.slice(s![.., ..pop, ..]).to_owned();
            self.update_silence_profile(&pop_embs, &pop_preds);
            self.fifo = self.fifo.slice(s![.., pop.., ..]).to_owned();
            self.fifo_preds = self.fifo_preds.slice(s![.., pop.., ..]).to_owned();
            self.spkcache = cat1(&self.spkcache, &pop_embs);
            if let Some(p) = &self.spkcache_preds {
                self.spkcache_preds = Some(cat1(p, &pop_preds));
            }
            if self.spkcache.shape()[1] > self.spkcache_len {
                if self.spkcache_preds.is_none() {
                    let initial = preds.slice(s![.., ..cache_len, ..]).to_owned();
                    self.spkcache_preds = Some(cat1(&initial, &pop_preds));
                }
                self.compress_spkcache();
            }
        }
        Ok(chunk_preds)
    }

    fn update_silence_profile(&mut self, embs: &Array3<f32>, preds: &Array3<f32>) {
        for t in 0..preds.shape()[1] {
            let sum: f32 = (0..NUM_SPEAKERS).map(|k| preds[[0, t, k]]).sum();
            if sum < SIL_THRESHOLD {
                let n = self.n_sil_frames as f32;
                self.n_sil_frames += 1;
                let m = self.n_sil_frames as f32;
                for i in 0..EMB_DIM {
                    self.mean_sil_emb[i] = (self.mean_sil_emb[i] * n + embs[[0, t, i]]) / m;
                }
            }
        }
    }

    fn compress_spkcache(&mut self) {
        let Some(cache_preds) = self.spkcache_preds.clone() else { return };
        let n_frames = self.spkcache.shape()[1];
        let per_spk = self.spkcache_len / NUM_SPEAKERS;
        if per_spk <= SPKCACHE_SIL_FRAMES_PER_SPK {
            self.spkcache = self.spkcache.slice(s![.., ..self.spkcache_len, ..]).to_owned();
            self.spkcache_preds = Some(cache_preds.slice(s![.., ..self.spkcache_len, ..]).to_owned());
            return;
        }
        let len_per_spk = per_spk - SPKCACHE_SIL_FRAMES_PER_SPK;
        let strong = (len_per_spk as f32 * STRONG_BOOST_RATE) as usize;
        let weak = (len_per_spk as f32 * WEAK_BOOST_RATE) as usize;
        let min_pos = (len_per_spk as f32 * MIN_POS_SCORES_RATE) as usize;

        let preds = cache_preds.slice(s![0, .., ..]).to_owned();
        let mut scores = log_pred_scores(&preds);
        disable_low_scores(&preds, &mut scores, min_pos);
        boost_topk(&mut scores, strong, 2.0);
        boost_topk(&mut scores, weak, 1.0);
        let mut padded = Array2::from_elem((n_frames + SPKCACHE_SIL_FRAMES_PER_SPK, NUM_SPEAKERS), f32::INFINITY);
        padded.slice_mut(s![..n_frames, ..]).assign(&scores);

        let (indices, disabled) = self.topk_indices(&padded, n_frames);
        let mut new_embs = Array3::zeros((1, self.spkcache_len, EMB_DIM));
        let mut new_preds = Array3::zeros((1, self.spkcache_len, NUM_SPEAKERS));
        for (i, (&idx, &off)) in indices.iter().zip(&disabled).enumerate() {
            if off {
                new_embs.slice_mut(s![0, i, ..]).assign(&self.mean_sil_emb);
            } else if idx < n_frames {
                new_embs.slice_mut(s![0, i, ..]).assign(&self.spkcache.slice(s![0, idx, ..]));
                new_preds.slice_mut(s![0, i, ..]).assign(&cache_preds.slice(s![0, idx, ..]));
            }
        }
        self.spkcache = new_embs;
        self.spkcache_preds = Some(new_preds);
    }

    fn topk_indices(&self, scores: &Array2<f32>, n_frames_no_sil: usize) -> (Vec<usize>, Vec<bool>) {
        let n = scores.shape()[0];
        let mut flat: Vec<(usize, f32)> = (0..NUM_SPEAKERS)
            .flat_map(|k| (0..n).map(move |t| (k * n + t, k, t)))
            .map(|(i, k, t)| (i, scores[[t, k]]))
            .collect();
        flat.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let mut top: Vec<usize> = flat
            .iter()
            .take(self.spkcache_len)
            .map(|&(i, v)| if v == f32::NEG_INFINITY { MAX_INDEX } else { i })
            .collect();
        top.sort_unstable();
        let mut idx = vec![0usize; self.spkcache_len];
        let mut off = vec![false; self.spkcache_len];
        for (i, &f) in top.iter().enumerate() {
            let frame = f % n;
            if f == MAX_INDEX || frame >= n_frames_no_sil {
                off[i] = true;
            } else {
                idx[i] = frame;
            }
        }
        (idx, off)
    }

    fn mel_features(&self, audio: &[f32]) -> Array3<f32> {
        let mut pre = Vec::with_capacity(audio.len());
        if let Some(&first) = audio.first() {
            pre.push(first);
            pre.extend(audio.windows(2).map(|w| w[1] - PREEMPH * w[0]));
        }
        let spec = power_spectrogram(&pre);
        let mel = self.mel_basis.dot(&spec).mapv(|x| (x + LOG_ZERO_GUARD).ln());
        // (mels, frames) -> (1, frames, mels)
        mel.t().as_standard_layout().to_owned().insert_axis(Axis(0))
    }
}

fn cat1(a: &Array3<f32>, b: &Array3<f32>) -> Array3<f32> {
    if a.shape()[1] == 0 {
        return b.clone();
    }
    if b.shape()[1] == 0 {
        return a.clone();
    }
    ndarray::concatenate(Axis(1), &[a.view(), b.view()]).expect("same batch and width")
}

fn log_pred_scores(preds: &Array2<f32>) -> Array2<f32> {
    let mut scores = Array2::zeros(preds.dim());
    for t in 0..preds.shape()[0] {
        let log1 = |k: usize| (1.0 - preds[[t, k]].max(PRED_SCORE_THRESHOLD)).max(PRED_SCORE_THRESHOLD).ln();
        let sum: f32 = (0..NUM_SPEAKERS).map(log1).sum();
        for k in 0..NUM_SPEAKERS {
            let p = preds[[t, k]].max(PRED_SCORE_THRESHOLD);
            scores[[t, k]] = p.ln() - log1(k) + sum - 0.5f32.ln();
        }
    }
    scores
}

fn disable_low_scores(preds: &Array2<f32>, scores: &mut Array2<f32>, min_pos: usize) {
    let mut pos = [0usize; NUM_SPEAKERS];
    for t in 0..scores.shape()[0] {
        for (k, c) in pos.iter_mut().enumerate() {
            if scores[[t, k]] > 0.0 {
                *c += 1;
            }
        }
    }
    for t in 0..preds.shape()[0] {
        for k in 0..NUM_SPEAKERS {
            if preds[[t, k]] <= 0.5 || (scores[[t, k]] <= 0.0 && pos[k] >= min_pos) {
                scores[[t, k]] = f32::NEG_INFINITY;
            }
        }
    }
}

fn boost_topk(scores: &mut Array2<f32>, n: usize, scale: f32) {
    for k in 0..NUM_SPEAKERS {
        let mut col: Vec<(usize, f32)> = (0..scores.shape()[0]).map(|t| (t, scores[[t, k]])).collect();
        col.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        for &(t, _) in col.iter().take(n) {
            if scores[[t, k]] != f32::NEG_INFINITY {
                scores[[t, k]] -= scale * 0.5f32.ln();
            }
        }
    }
}

/// Segments from frame probabilities: median filter, hysteresis thresholds,
/// padding, short segments dropped and short gaps closed.
pub fn segments(preds: &Array2<f32>, pp: &PostProcess, audio_s: f64) -> Vec<Segment> {
    let n = preds.shape()[0];
    let half = pp.median_window / 2;
    let mut out = Vec::new();
    for k in 0..NUM_SPEAKERS {
        let p: Vec<f32> = (0..n)
            .map(|t| {
                if pp.median_window <= 1 {
                    return preds[[t, k]];
                }
                let mut w: Vec<f32> = (t.saturating_sub(half)..(t + half + 1).min(n)).map(|i| preds[[i, k]]).collect();
                w.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                w[w.len() / 2]
            })
            .collect();
        let mut raw: Vec<(f64, f64)> = Vec::new();
        let mut start = None;
        for (t, &v) in p.iter().enumerate() {
            match start {
                None if v >= pp.onset => start = Some(t),
                Some(s0) if v < pp.offset => {
                    raw.push((s0 as f64 * FRAME_DURATION, t as f64 * FRAME_DURATION));
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(s0) = start {
            raw.push((s0 as f64 * FRAME_DURATION, n as f64 * FRAME_DURATION));
        }
        let mut merged: Vec<(f64, f64)> = Vec::new();
        for (a, b) in raw {
            let (a, b) = ((a - pp.pad_onset).max(0.0), (b + pp.pad_offset).min(audio_s));
            if b - a < pp.min_duration_on {
                continue;
            }
            match merged.last_mut() {
                Some(last) if a - last.1 < pp.min_duration_off => last.1 = last.1.max(b),
                _ => merged.push((a, b)),
            }
        }
        out.extend(merged.into_iter().map(|(start, end)| Segment { start, end, speaker: format!("spk{k}") }));
    }
    out.sort_by(|a, b| a.start.total_cmp(&b.start));
    out
}

fn hann(n: usize) -> Vec<f32> {
    (0..n).map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / n as f32).cos()).collect()
}

/// |STFT|² with a centred, zero-padded 400-sample Hann window (librosa/torch, center=True).
fn power_spectrogram(audio: &[f32]) -> Array2<f32> {
    let fft = RealFftPlanner::<f32>::new().plan_fft_forward(N_FFT);
    let mut window = vec![0.0f32; N_FFT];
    let off = (N_FFT - WIN_LENGTH) / 2;
    window[off..off + WIN_LENGTH].copy_from_slice(&hann(WIN_LENGTH));
    let pad = N_FFT / 2;
    let mut padded = vec![0.0f32; pad];
    padded.extend_from_slice(audio);
    padded.extend(std::iter::repeat_n(0.0, pad));
    let frames = (padded.len() - N_FFT) / HOP_LENGTH + 1;
    let bins = N_FFT / 2 + 1;
    let mut spec = Array2::zeros((bins, frames));
    let mut input = vec![0.0f32; N_FFT];
    let mut output = fft.make_output_vec();
    for f in 0..frames {
        let s0 = f * HOP_LENGTH;
        for i in 0..N_FFT {
            input[i] = padded[s0 + i] * window[i];
        }
        fft.process(&mut input, &mut output).expect("buffer sizes from the plan");
        for k in 0..bins {
            spec[[k, f]] = output[k].norm_sqr();
        }
    }
    spec
}

/// Slaney mel filterbank (librosa defaults with norm="slaney"), (mels, bins).
fn mel_filterbank() -> Array2<f32> {
    const F_SP: f64 = 200.0 / 3.0;
    const MIN_LOG_HZ: f64 = 1000.0;
    const MIN_LOG_MEL: f64 = MIN_LOG_HZ / F_SP;
    const LOG_STEP: f64 = 0.068_751_777_420_949_12;
    let to_mel = |hz: f64| if hz < MIN_LOG_HZ { hz / F_SP } else { MIN_LOG_MEL + (hz / MIN_LOG_HZ).ln() / LOG_STEP };
    let to_hz = |mel: f64| if mel < MIN_LOG_MEL { mel * F_SP } else { MIN_LOG_HZ * ((mel - MIN_LOG_MEL) * LOG_STEP).exp() };
    let bins = N_FFT / 2 + 1;
    let (lo, hi) = (to_mel(0.0), to_mel(SAMPLE_RATE as f64 / 2.0));
    let points: Vec<f64> = (0..N_MELS + 2).map(|i| to_hz(lo + (hi - lo) * i as f64 / (N_MELS + 1) as f64)).collect();
    let mut fb = Array2::zeros((N_MELS, bins));
    for m in 0..N_MELS {
        let enorm = 2.0 / (points[m + 2] - points[m]);
        for k in 0..bins {
            let f = k as f64 * SAMPLE_RATE as f64 / N_FFT as f64;
            let up = (f - points[m]) / (points[m + 1] - points[m]);
            let down = (points[m + 2] - f) / (points[m + 2] - points[m + 1]);
            fb[[m, k]] = (up.min(down).max(0.0) * enorm) as f32;
        }
    }
    fb
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spectrogram_peaks_at_the_tone() {
        let tone: Vec<f32> = (0..16_000).map(|i| (2.0 * PI * 1000.0 * i as f32 / 16_000.0).sin()).collect();
        let spec = power_spectrogram(&tone);
        assert_eq!(spec.shape(), &[257, 101]);
        let col = spec.column(50);
        let peak = (0..257).max_by(|&a, &b| col[a].total_cmp(&col[b])).unwrap();
        assert_eq!(peak, 32); // 1000 Hz * 512 / 16000
    }

    #[test]
    fn filterbank_rows_cover_the_spectrum() {
        let fb = mel_filterbank();
        assert_eq!(fb.shape(), &[N_MELS, N_FFT / 2 + 1]);
        assert!(fb.rows().into_iter().all(|r| r.sum() > 0.0));
    }

    #[test]
    fn segments_merge_short_gaps_and_drop_blips() {
        let mut p = Array2::zeros((50, NUM_SPEAKERS));
        for t in (5..20).chain(22..40) {
            p[[t, 1]] = 0.9;
        }
        p[[45, 2]] = 0.9; // 80 ms blip
        let pp = PostProcess { median_window: 1, ..PostProcess::CALLHOME };
        let segs = segments(&p, &pp, 4.0);
        assert_eq!(segs.len(), 1, "{segs:?}");
        assert_eq!(segs[0].speaker, "spk1");
    }
}
