//! Scores one hypothesis against its reference and prints the result as JSON.
//!
//!   diar-score <reference.rttm> <hypothesis.rttm> [--collar S] [--search S]
//!
//! For the end-to-end test of a gespräch (tests/e2e-meeting.sh): the track
//! the daemon recorded does not start where the conversation's WAV starts,
//! so the hypothesis is shifted by up to --search seconds (default 3) in
//! both directions and the shift with the lowest DER is reported.
//! Collar default 0.25 s, as in the measurement report.

use std::path::PathBuf;

use anyhow::{Context, Result};
use nurvoice_diar::{Der, Segment, der, read_rttm};

fn shifted(hyp: &[Segment], by: f64) -> Vec<Segment> {
    hyp.iter()
        .filter_map(|s| {
            let (start, end) = ((s.start + by).max(0.0), s.end + by);
            (end > start).then(|| Segment { start, end, speaker: s.speaker.clone() })
        })
        .collect()
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(|v| v.parse::<f64>());
    let files: Vec<&String> = args.iter().take_while(|a| !a.starts_with("--")).collect();
    let [reference, hyp] = files[..] else { anyhow::bail!("usage: diar-score <reference.rttm> <hypothesis.rttm> [--collar S] [--search S]") };
    let collar = opt("--collar").transpose()?.unwrap_or(0.25);
    let search = opt("--search").transpose()?.unwrap_or(3.0);
    let reference = read_rttm(&PathBuf::from(reference)).context("reference")?;
    let hyp = read_rttm(&PathBuf::from(hyp)).context("hypothesis")?;

    let score = |by: f64| -> (f64, Der) { (by, der(&reference, &shifted(&hyp, by), collar)) };
    let steps = (search / 0.05).round() as i64;
    let coarse = (-steps..=steps).map(|i| score(i as f64 * 0.05)).min_by(|a, b| a.1.rate().total_cmp(&b.1.rate())).context("no shift")?;
    let (by, d) = (-5..=5).map(|i| score(coarse.0 + i as f64 * 0.01)).min_by(|a, b| a.1.rate().total_cmp(&b.1.rate())).context("no shift")?;
    println!(
        "{}",
        serde_json::json!({
            "der": d.rate(),
            "shift_s": (by * 100.0).round() / 100.0,
            "missed": d.missed,
            "false_alarm": d.false_alarm,
            "confusion": d.confusion,
            "total": d.total,
            "ref_speakers": d.ref_speakers,
            "hyp_speakers": d.hyp_speakers,
        })
    );
    Ok(())
}
