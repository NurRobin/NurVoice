//! Speaker diarization: who spoke when, as segments, scored against a
//! reference with the diarization error rate (DER).
//!
//! The engines live behind features (`sherpa`, `sortformer`). For the
//! measurement each runs as its own binary and `diar-bench` scores
//! them over a synthetic conversation set. The packages use only
//! `sortformer`, inside the transcription child `nurvoice-asr`;
//! `diar-score` scores what a gespräch got in the end-to-end test.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[cfg(feature = "sortformer")]
pub mod sortformer;

/// One stretch of speech by one speaker, in seconds from the start of the track.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub start: f64,
    pub end: f64,
    pub speaker: String,
}

/// What an engine binary prints on stdout for one track.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineRun {
    pub engine: String,
    pub audio_s: f64,
    pub load_ms: f64,
    pub process_ms: f64,
    /// VmHWM of the engine process after the run, in KiB (0 where unknown)
    pub peak_rss_kb: u64,
    /// post-processing variant name -> segments
    pub variants: BTreeMap<String, Vec<Segment>>,
}

/// Reads RTTM (`SPEAKER <file> 1 <start> <dur> <NA> <NA> <speaker> <NA> <NA>`).
pub fn read_rttm(path: &Path) -> Result<Vec<Segment>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    parse_rttm(&text)
}

pub fn parse_rttm(text: &str) -> Result<Vec<Segment>> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.is_empty() || f[0] != "SPEAKER" {
            continue;
        }
        if f.len() < 8 {
            bail!("RTTM line {} has {} fields", n + 1, f.len());
        }
        let start: f64 = f[3].parse().with_context(|| format!("RTTM line {} start", n + 1))?;
        let dur: f64 = f[4].parse().with_context(|| format!("RTTM line {} duration", n + 1))?;
        out.push(Segment { start, end: start + dur, speaker: f[7].to_string() });
    }
    Ok(out)
}

pub fn to_rttm(file_id: &str, segments: &[Segment]) -> String {
    segments
        .iter()
        .map(|s| format!("SPEAKER {file_id} 1 {:.3} {:.3} <NA> <NA> {} <NA> <NA>\n", s.start, s.end - s.start, s.speaker))
        .collect()
}

/// Reads a 16 kHz mono WAV (16-bit integer or 32-bit float) as samples in -1..1.
pub fn read_wav_16k_mono(path: &Path) -> Result<Vec<f32>> {
    let mut r = hound::WavReader::open(path).with_context(|| format!("open {}", path.display()))?;
    let spec = r.spec();
    if spec.sample_rate != 16_000 || spec.channels != 1 {
        bail!("{}: want 16 kHz mono, got {} Hz with {} channels", path.display(), spec.sample_rate, spec.channels);
    }
    Ok(match spec.sample_format {
        hound::SampleFormat::Int => {
            let scale = (1i64 << (spec.bits_per_sample - 1)) as f32;
            r.samples::<i32>().map(|s| s.map(|v| v as f32 / scale)).collect::<Result<_, _>>()?
        }
        hound::SampleFormat::Float => r.samples::<f32>().collect::<Result<_, _>>()?,
    })
}

/// Peak resident set size of this process in KiB (VmHWM); 0 where unknown.
pub fn peak_rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmHWM:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        })
        .unwrap_or(0)
}

/// Diarization error rate with its parts, all in seconds of scored time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Der {
    /// reference speech time (the denominator)
    pub total: f64,
    pub missed: f64,
    pub false_alarm: f64,
    pub confusion: f64,
    pub ref_speakers: usize,
    pub hyp_speakers: usize,
}

impl Der {
    pub fn rate(&self) -> f64 {
        if self.total > 0.0 { (self.missed + self.false_alarm + self.confusion) / self.total } else { 0.0 }
    }

    /// Sums the parts of several tracks (time weighted, as md-eval does).
    pub fn add(&mut self, o: &Der) {
        self.total += o.total;
        self.missed += o.missed;
        self.false_alarm += o.false_alarm;
        self.confusion += o.confusion;
    }
}

/// Scoring resolution: 10 ms frames.
const FRAME: f64 = 0.01;

/// DER of `hyp` against `reference` with the usual rules: overlapping speech
/// counts, the hypothesis speakers are mapped one to one onto the reference
/// speakers so that their common time is largest, and `collar` seconds around
/// every reference boundary are not scored.
pub fn der(reference: &[Segment], hyp: &[Segment], collar: f64) -> Der {
    let end = reference.iter().chain(hyp).map(|s| s.end).fold(0.0, f64::max);
    let n = (end / FRAME).ceil() as usize + 1;
    let (ref_ids, ref_act) = activity(reference, n);
    let (hyp_ids, hyp_act) = activity(hyp, n);

    let mut scored = vec![true; n];
    if collar > 0.0 {
        for s in reference {
            for b in [s.start, s.end] {
                let lo = ((b - collar) / FRAME).round().max(0.0) as usize;
                let hi = (((b + collar) / FRAME).round() as usize).min(n);
                scored[lo..hi].iter_mut().for_each(|x| *x = false);
            }
        }
    }

    // common scored time of every reference / hypothesis speaker pair
    let mut overlap = vec![vec![0usize; hyp_ids.len()]; ref_ids.len()];
    for t in (0..n).filter(|&t| scored[t]) {
        for (r, ra) in ref_act.iter().enumerate() {
            if ra[t] {
                for (h, ha) in hyp_act.iter().enumerate() {
                    if ha[t] {
                        overlap[r][h] += 1;
                    }
                }
            }
        }
    }
    let map = best_mapping(&overlap);

    let mut d = Der { ref_speakers: ref_ids.len(), hyp_speakers: hyp_ids.len(), ..Der::default() };
    for t in (0..n).filter(|&t| scored[t]) {
        let nr = ref_act.iter().filter(|a| a[t]).count();
        let nh = hyp_act.iter().filter(|a| a[t]).count();
        let correct = map
            .iter()
            .enumerate()
            .filter(|&(r, h)| h.is_some_and(|h| ref_act[r][t] && hyp_act[h][t]))
            .count();
        d.total += nr as f64;
        d.missed += nr.saturating_sub(nh) as f64;
        d.false_alarm += nh.saturating_sub(nr) as f64;
        d.confusion += (nr.min(nh) - correct) as f64;
    }
    for v in [&mut d.total, &mut d.missed, &mut d.false_alarm, &mut d.confusion] {
        *v *= FRAME;
    }
    d
}

fn activity(segments: &[Segment], n: usize) -> (Vec<String>, Vec<Vec<bool>>) {
    let mut ids: Vec<String> = segments.iter().map(|s| s.speaker.clone()).collect();
    ids.sort();
    ids.dedup();
    let mut act = vec![vec![false; n]; ids.len()];
    for s in segments {
        let i = ids.binary_search(&s.speaker).expect("speaker listed");
        let lo = ((s.start / FRAME).round().max(0.0) as usize).min(n);
        let hi = ((s.end / FRAME).round().max(0.0) as usize).min(n);
        act[i][lo..hi.max(lo)].iter_mut().for_each(|x| *x = true);
    }
    (ids, act)
}

/// One-to-one assignment of reference rows to hypothesis columns with the
/// largest summed overlap (dynamic programme over the used columns; the
/// hypothesis is cut to its 16 most active speakers, the rest stay unmapped).
fn best_mapping(overlap: &[Vec<usize>]) -> Vec<Option<usize>> {
    let rows = overlap.len();
    let cols_all = overlap.first().map_or(0, Vec::len);
    let mut cols: Vec<usize> = (0..cols_all).collect();
    cols.sort_by_key(|&c| std::cmp::Reverse((0..rows).map(|r| overlap[r][c]).sum::<usize>()));
    cols.truncate(16);
    let k = cols.len();
    // best[r][mask]: largest overlap for rows r.. with the columns in mask already used
    let mut best = vec![vec![0usize; 1 << k]; rows + 1];
    let mut choice = vec![vec![None; 1 << k]; rows];
    for r in (0..rows).rev() {
        for mask in 0..(1usize << k) {
            let mut b = best[r + 1][mask];
            let mut c = None;
            for (j, &col) in cols.iter().enumerate() {
                if mask & (1 << j) == 0 {
                    let v = overlap[r][col] + best[r + 1][mask | (1 << j)];
                    if v > b {
                        b = v;
                        c = Some(j);
                    }
                }
            }
            best[r][mask] = b;
            choice[r][mask] = c;
        }
    }
    let mut mask = 0usize;
    (0..rows)
        .map(|r| {
            choice[r][mask].map(|j| {
                mask |= 1 << j;
                cols[j]
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(start: f64, end: f64, speaker: &str) -> Segment {
        Segment { start, end, speaker: speaker.into() }
    }

    #[test]
    fn perfect_hypothesis_with_other_labels_scores_zero() {
        let r = [seg(0.0, 2.0, "A"), seg(2.5, 4.0, "B"), seg(4.0, 5.0, "A")];
        let h = [seg(0.0, 2.0, "x"), seg(2.5, 4.0, "y"), seg(4.0, 5.0, "x")];
        let d = der(&r, &h, 0.0);
        assert!(d.rate().abs() < 1e-9, "{d:?}");
        assert!((d.total - 4.5).abs() < 1e-6);
        assert_eq!((d.ref_speakers, d.hyp_speakers), (2, 2));
    }

    #[test]
    fn one_speaker_for_everything_is_confusion() {
        let r = [seg(0.0, 2.0, "A"), seg(2.0, 4.0, "B")];
        let h = [seg(0.0, 4.0, "x")];
        let d = der(&r, &h, 0.0);
        assert!((d.confusion - 2.0).abs() < 1e-6, "{d:?}");
        assert!((d.rate() - 0.5).abs() < 1e-6);
    }

    #[test]
    fn missed_false_alarm_and_overlap() {
        // A and B overlap from 1 to 2; the hypothesis has only A there and
        // talks on in the pause from 3 to 4.
        let r = [seg(0.0, 2.0, "A"), seg(1.0, 3.0, "B")];
        let h = [seg(0.0, 2.0, "1"), seg(2.0, 4.0, "2")];
        let d = der(&r, &h, 0.0);
        assert!((d.total - 4.0).abs() < 1e-6);
        assert!((d.missed - 1.0).abs() < 1e-6, "{d:?}");
        assert!((d.false_alarm - 1.0).abs() < 1e-6, "{d:?}");
        assert!(d.confusion.abs() < 1e-6, "{d:?}");
    }

    #[test]
    fn collar_hides_boundaries() {
        let r = [seg(0.0, 2.0, "A"), seg(2.0, 4.0, "B")];
        let h = [seg(0.0, 2.2, "x"), seg(2.2, 4.0, "y")];
        assert!(der(&r, &h, 0.0).rate() > 0.04);
        assert!(der(&r, &h, 0.25).rate() < 1e-9);
    }

    #[test]
    fn extra_hypothesis_speakers_stay_unmapped() {
        let r = [seg(0.0, 3.0, "A")];
        let h = [seg(0.0, 1.0, "x"), seg(1.0, 3.0, "y")];
        let d = der(&r, &h, 0.0);
        assert!((d.confusion - 1.0).abs() < 1e-6, "{d:?}");
        assert_eq!(d.hyp_speakers, 2);
    }

    #[test]
    fn rttm_round_trip() {
        let s = vec![seg(0.5, 1.75, "spk1"), seg(2.0, 3.0, "spk2")];
        assert_eq!(parse_rttm(&to_rttm("f", &s)).unwrap(), s);
    }
}
