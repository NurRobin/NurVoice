//! Cutting long recordings into pieces at speech pauses, for engines that take
//! only a limited length at once. Pure logic over per-frame scores, so it is
//! tested without a model.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use nurvoice_base::asr_proto::{Aborted, Raw, Segment};

const RATE: usize = 16_000;

/// Samples per VAD frame: 30 ms at 16 kHz, what Silero v4 takes.
pub const FRAME: usize = 480;
/// A frame with a score below this counts as pause.
pub const PAUSE_BELOW: f32 = 0.4;

/// Splits `n` samples into consecutive pieces of at most `max` samples.
/// `score[i]` is the speech probability (or a stand-in such as normalised
/// energy) of frame `i` (`FRAME` samples each). A cut goes into the middle of
/// the longest pause between `min` and `max` samples after the piece start;
/// without any pause there, at the quietest frame in the last third.
pub fn pieces(n: usize, score: &[f32], max: usize, min: usize) -> Vec<Range<usize>> {
    let max = max.max(FRAME);
    let min = min.min(max - FRAME);
    let mut out = vec![];
    let mut start = 0;
    while n - start > max {
        let (lo, hi) = ((start + min).div_ceil(FRAME), (start + max) / FRAME);
        let cut = longest_pause(score, lo, hi)
            .map(|r| (r.start + r.end) / 2 * FRAME)
            .or_else(|| {
                let from = lo.max(hi - (hi - lo) / 3);
                (from..hi.min(score.len()))
                    .min_by(|a, b| score[*a].total_cmp(&score[*b]))
                    .map(|f| f * FRAME)
            })
            .filter(|c| *c > start && *c <= start + max)
            .unwrap_or(start + max);
        out.push(start..cut);
        start = cut;
    }
    if start < n || out.is_empty() {
        out.push(start..n);
    }
    out
}

/// Longest run of pause frames inside `lo..hi` (later one on a tie).
fn longest_pause(score: &[f32], lo: usize, hi: usize) -> Option<Range<usize>> {
    let hi = hi.min(score.len());
    let mut best: Option<Range<usize>> = None;
    let mut f = lo;
    while f < hi {
        if score[f] >= PAUSE_BELOW {
            f += 1;
            continue;
        }
        let s = f;
        while f < hi && score[f] < PAUSE_BELOW {
            f += 1;
        }
        if best.as_ref().is_none_or(|b| f - s >= b.len()) {
            best = Some(s..f);
        }
    }
    best
}

/// Whether any frame of `range` (in samples) holds speech.
pub fn has_speech(score: &[f32], range: &Range<usize>) -> bool {
    let (lo, hi) = (range.start / FRAME, range.end.div_ceil(FRAME).min(score.len()));
    score.get(lo..hi).is_none_or(|s| s.is_empty() || s.iter().any(|v| *v >= PAUSE_BELOW))
}

/// Stand-in scores when no VAD model is installed: frame RMS relative to the
/// loudest frame, so the quietest stretches become the cuts.
pub fn energy_scores(samples: &[f32]) -> Vec<f32> {
    let rms: Vec<f32> = samples.chunks(FRAME).map(|c| (c.iter().map(|s| s * s).sum::<f32>() / c.len() as f32).sqrt()).collect();
    let loud = rms.iter().cloned().fold(1e-6f32, f32::max);
    // a fixed share of the loudest frame; below 5 % counts as pause
    rms.iter().map(|r| (r / loud / 0.05 * PAUSE_BELOW).min(1.0)).collect()
}

/// What an engine made of one piece: its text and, if it has them, segments
/// as (start, end, text) with seconds from the start of the piece.
#[derive(Debug, Default)]
pub struct PieceText {
    pub text: String,
    pub segments: Option<Vec<(f32, f32, String)>>,
}

/// Runs `run` on each of `ranges` of `samples` in turn and joins the results
/// into one transcript with absolute segment times. `abort` is checked before
/// every piece and at the end, since a running piece cannot be stopped. With
/// `speech` (VAD scores per frame) pieces without any speech are skipped.
pub fn transcribe_pieces(
    samples: &[f32],
    ranges: &[Range<usize>],
    speech: Option<&[f32]>,
    abort: &AtomicBool,
    mut run: impl FnMut(&[f32]) -> Result<PieceText>,
) -> Result<Raw> {
    let mut texts = vec![];
    let mut segments = vec![];
    for r in ranges {
        if abort.load(Ordering::Relaxed) {
            return Err(Aborted.into());
        }
        // a piece without any speech would only invite made-up text
        if speech.is_some_and(|s| !has_speech(s, r)) {
            continue;
        }
        let res = run(&samples[r.clone()]).with_context(|| format!("piece at {:.1} s", r.start as f32 / RATE as f32))?;
        let off = (r.start * 1000 / RATE) as i64;
        let text = res.text.trim().to_string();
        match res.segments.filter(|s| !s.is_empty()) {
            Some(segs) => segments.extend(segs.into_iter().map(|(start, end, t)| Segment {
                start_ms: off + (start * 1000.0) as i64,
                end_ms: off + (end * 1000.0) as i64,
                text: t.trim().to_string(),
                speaker: None,
            })),
            None if !text.is_empty() => segments.push(Segment::new(off, (r.end * 1000 / RATE) as i64, text.clone())),
            None => {}
        }
        if !text.is_empty() {
            texts.push(text);
        }
    }
    if abort.load(Ordering::Relaxed) {
        return Err(Aborted.into());
    }
    if ranges.len() > 1 {
        log::info!("{} pieces, {} with speech", ranges.len(), texts.len());
    }
    Ok(Raw { text: texts.join(" "), segments })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: usize = 16_000;

    /// Scores for `secs` seconds: speech everywhere except the given pauses (seconds).
    fn scores(secs: f32, pauses: &[(f32, f32)]) -> Vec<f32> {
        let frames = (secs * SEC as f32) as usize / FRAME;
        (0..frames)
            .map(|f| {
                let t = (f * FRAME) as f32 / SEC as f32;
                if pauses.iter().any(|(a, b)| t >= *a && t < *b) { 0.05 } else { 0.9 }
            })
            .collect()
    }

    #[test]
    fn short_audio_is_one_piece() {
        assert_eq!(pieces(10 * SEC, &scores(10.0, &[]), 30 * SEC, 7 * SEC), vec![0..10 * SEC]);
        assert_eq!(pieces(0, &[], 30 * SEC, 7 * SEC), vec![0..0]);
    }

    #[test]
    fn cuts_in_the_longest_pause_within_the_limit() {
        // 70 s with a short pause at 12 s, a long one at 25-26 s and one at 50 s
        let s = scores(70.0, &[(12.0, 12.2), (25.0, 26.0), (50.0, 50.6)]);
        let p = pieces(70 * SEC, &s, 30 * SEC, 7 * SEC);
        assert_eq!(p.len(), 3, "{p:?}");
        let secs = |x: usize| x as f32 / SEC as f32;
        assert!((secs(p[0].end) - 25.5).abs() < 0.1, "{p:?}");
        assert!((secs(p[1].end) - 50.3).abs() < 0.1, "{p:?}");
        assert_eq!(p[2].end, 70 * SEC);
        for w in p.windows(2) {
            assert_eq!(w[0].end, w[1].start, "pieces are consecutive");
        }
        assert!(p.iter().all(|r| r.len() <= 30 * SEC));
    }

    #[test]
    fn without_a_pause_it_cuts_at_the_quietest_frame_or_hard() {
        let mut s = scores(65.0, &[]);
        // a slightly quieter frame at 27 s, still speech
        s[27 * SEC / FRAME] = 0.5;
        let p = pieces(65 * SEC, &s, 30 * SEC, 7 * SEC);
        assert_eq!(p[0].end, 27 * SEC / FRAME * FRAME, "{p:?}");
        assert!(p.iter().all(|r| r.len() <= 30 * SEC), "{p:?}");
        assert_eq!(p.last().unwrap().end, 65 * SEC);
        // scores shorter than the audio: hard cuts at the limit
        let p = pieces(65 * SEC, &[], 30 * SEC, 7 * SEC);
        assert_eq!(p, vec![0..30 * SEC, 30 * SEC..60 * SEC, 60 * SEC..65 * SEC]);
    }

    #[test]
    fn silent_pieces_are_recognised() {
        let s = scores(60.0, &[(20.0, 45.0)]);
        assert!(has_speech(&s, &(0..20 * SEC)));
        assert!(!has_speech(&s, &(21 * SEC..44 * SEC)));
        assert!(has_speech(&[], &(0..SEC)), "without scores everything counts");
    }

    #[test]
    fn energy_marks_quiet_frames_as_pause() {
        let mut a = vec![0.3f32; 2 * SEC];
        a[SEC..SEC + 4 * FRAME].iter_mut().for_each(|x| *x = 0.001);
        let e = energy_scores(&a);
        assert!(e[SEC / FRAME + 1] < PAUSE_BELOW && e[0] >= PAUSE_BELOW);
    }

    #[test]
    fn pieces_are_joined_with_absolute_times() {
        let audio = vec![0.0f32; 90 * SEC];
        let ranges = [0..30 * SEC, 30 * SEC..50 * SEC, 50 * SEC..70 * SEC, 70 * SEC..90 * SEC];
        // the silent piece keeps its place on the time line but never reaches the engine
        let speech = scores(90.0, &[(30.0, 50.0)]);
        let mut calls = vec![];
        let raw = transcribe_pieces(&audio, &ranges, Some(&speech), &AtomicBool::new(false), |p| {
            calls.push(p.len());
            Ok(match calls.len() {
                1 => PieceText { text: " eins ".into(), segments: Some(vec![(1.0, 2.5, "eins".into())]) },
                2 => PieceText { text: "zwei".into(), segments: Some(vec![(0.5, 1.25, "zwei".into())]) },
                _ => PieceText { text: "drei".into(), segments: None },
            })
        })
        .unwrap();
        assert_eq!(calls, vec![30 * SEC, 20 * SEC, 20 * SEC]);
        assert_eq!(raw.text, "eins zwei drei");
        let t: Vec<_> = raw.segments.iter().map(|s| (s.start_ms, s.end_ms, s.text.as_str())).collect();
        assert_eq!(t, vec![(1000, 2500, "eins"), (50_500, 51_250, "zwei"), (70_000, 90_000, "drei")]);
    }

    #[test]
    fn abort_stops_between_pieces() {
        let audio = vec![0.0f32; 90 * SEC];
        let ranges = [0..30 * SEC, 30 * SEC..60 * SEC, 60 * SEC..90 * SEC];
        let abort = AtomicBool::new(false);
        let mut calls = 0;
        let r = transcribe_pieces(&audio, &ranges, None, &abort, |_| {
            calls += 1;
            // the request arrives while the first piece runs
            abort.store(true, Ordering::Relaxed);
            Ok(PieceText { text: "x".into(), segments: None })
        });
        assert!(r.unwrap_err().is::<Aborted>());
        assert_eq!(calls, 1, "no piece after the abort");
        // an abort during the last piece still discards the result
        abort.store(false, Ordering::Relaxed);
        let r = transcribe_pieces(&audio, &ranges[..1], None, &abort, |_| {
            abort.store(true, Ordering::Relaxed);
            Ok(PieceText::default())
        });
        assert!(r.unwrap_err().is::<Aborted>());
    }
}
