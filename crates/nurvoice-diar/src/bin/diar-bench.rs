//! Runs the diarization candidates over a conversation set and scores them.
//!
//!   diar-bench <set-dir> [--models DIR] [--out DIR] [--threads N] [--engines a,b]
//!
//! <set-dir> is what scripts/dialog-set.py writes: manifest.json, one WAV and
//! one reference RTTM per conversation. --models defaults to
//! ~/.cache/nurvoice-diar/models (layout in tests/voice/SOURCE.txt).
//! Every engine runs as its own child process per conversation (diar-sherpa,
//! diar-sortformer next to this binary), so load time, run time and peak
//! memory are those of one engine on one recording. Writes runs.jsonl, the
//! hypotheses as RTTM and summary.md / summary.json into --out
//! (default <set-dir>/results). Run it under `flock /tmp/ml-heavy.lock`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use nurvoice_diar::{Der, EngineRun, der, read_rttm, to_rttm};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
struct Conversation {
    id: String,
    lang: String,
    speakers: usize,
    overlap: bool,
    wav: String,
    rttm: String,
}

struct Engine {
    name: &'static str,
    bin: &'static str,
    args: Vec<String>,
    /// the variant the engine comparison uses, fixed before the run
    primary: &'static str,
    download_bytes: u64,
    license: &'static str,
}

#[derive(Serialize)]
struct Row {
    engine: String,
    variant: String,
    conversation: String,
    lang: String,
    speakers: usize,
    overlap: bool,
    estimated_speakers: usize,
    der: f64,
    der_no_collar: f64,
    missed: f64,
    false_alarm: f64,
    confusion: f64,
    audio_s: f64,
    load_ms: f64,
    process_ms: f64,
    peak_rss_kb: u64,
}

/// One scored run: the row and its DER with and without collar.
type Scored = (Row, Der, Der);

fn file_size(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

fn engines(models: &Path, threads: usize) -> Vec<Engine> {
    let seg = models.join("sherpa/sherpa-onnx-pyannote-segmentation-3-0/model.onnx");
    let sherpa = |name, emb: &str, license| {
        let emb = models.join("sherpa").join(emb);
        Engine {
            name,
            bin: "diar-sherpa",
            download_bytes: file_size(&seg) + file_size(&emb),
            args: vec![
                "--segmentation".into(),
                seg.display().to_string(),
                "--embedding".into(),
                emb.display().to_string(),
                "--threads".into(),
                threads.to_string(),
                "--thresholds".into(),
                "0.5,0.6,0.7,0.8".into(),
            ],
            primary: "t0.5",
            license,
        }
    };
    let sortformer = models.join("sortformer/diar_streaming_sortformer_4spk-v2.onnx");
    let int8 = models.join("sortformer-int8/sortformer-dyn.int8.onnx");
    let mut list = vec![
        sherpa(
            "sherpa-eres2net",
            "3dspeaker_speech_eres2net_base_sv_zh-cn_3dspeaker_16k.onnx",
            "pyannote-segmentation-3.0 MIT; 3D-Speaker ERes2Net Apache-2.0; sherpa-onnx Apache-2.0",
        ),
        sherpa(
            "sherpa-campplus",
            "3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx",
            "pyannote-segmentation-3.0 MIT; 3D-Speaker CAM++ Apache-2.0; sherpa-onnx Apache-2.0",
        ),
        Engine {
            name: "sortformer-v2",
            bin: "diar-sortformer",
            download_bytes: file_size(&sortformer),
            args: vec!["--model".into(), sortformer.display().to_string(), "--threads".into(), threads.to_string()],
            primary: "callhome",
            license: "diar_streaming_sortformer_4spk-v2 CC-BY-4.0 (NVIDIA); ONNX export parakeet-rs, mirrored with licence file by Recogment/sortformer-4spk-v2-onnx",
        },
    ];
    // the 8-bit fassung, only when it was downloaded
    if int8.exists() {
        list.push(Engine {
            name: "sortformer-v2-int8",
            bin: "diar-sortformer",
            download_bytes: file_size(&int8),
            args: vec!["--model".into(), int8.display().to_string(), "--threads".into(), threads.to_string()],
            primary: "callhome",
            license: "diar_streaming_sortformer_4spk-v2 CC-BY-4.0 (NVIDIA); 8-bit export Huggman9000/visor-sortformer-4spk-v2-onnx-int8",
        });
    }
    list
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1));
    let set = PathBuf::from(args.first().filter(|a| !a.starts_with("--")).context("set dir")?);
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let models = opt("--models").map_or_else(|| home.join(".cache/nurvoice-diar/models"), PathBuf::from);
    let out = opt("--out").map_or_else(|| set.join("results"), PathBuf::from);
    let threads: usize = opt("--threads").map_or(Ok(4), |v| v.parse())?;
    let only: Option<Vec<&str>> = opt("--engines").map(|s| s.split(',').collect());
    let bin_dir = std::env::current_exe()?.parent().context("binary dir")?.to_path_buf();

    let manifest: Vec<Conversation> = serde_json::from_str(&std::fs::read_to_string(set.join("manifest.json")).context("manifest.json")?)?;
    std::fs::create_dir_all(out.join("hyp"))?;
    let mut rows = Vec::new();
    let engines: Vec<Engine> = engines(&models, threads)
        .into_iter()
        .filter(|e| only.as_ref().is_none_or(|o| o.contains(&e.name)))
        .collect();

    for c in &manifest {
        let reference = read_rttm(&set.join(&c.rttm))?;
        for e in &engines {
            let output = Command::new(bin_dir.join(e.bin))
                .args(&e.args)
                .arg(set.join(&c.wav))
                .output()
                .with_context(|| format!("start {}", e.bin))?;
            if !output.status.success() {
                bail!("{} on {}: {}\n{}", e.name, c.id, output.status, String::from_utf8_lossy(&output.stderr));
            }
            let run: EngineRun = serde_json::from_slice(&output.stdout).with_context(|| format!("{} output", e.name))?;
            for (variant, hyp) in &run.variants {
                let d = der(&reference, hyp, 0.25);
                let d0 = der(&reference, hyp, 0.0);
                std::fs::write(out.join("hyp").join(format!("{}.{}.{variant}.rttm", c.id, e.name)), to_rttm(&c.id, hyp))?;
                let row = Row {
                    engine: e.name.to_string(),
                    variant: variant.clone(),
                    conversation: c.id.clone(),
                    lang: c.lang.clone(),
                    speakers: c.speakers,
                    overlap: c.overlap,
                    estimated_speakers: d.hyp_speakers,
                    der: d.rate(),
                    der_no_collar: d0.rate(),
                    missed: d.missed,
                    false_alarm: d.false_alarm,
                    confusion: d.confusion,
                    audio_s: run.audio_s,
                    load_ms: run.load_ms,
                    process_ms: run.process_ms,
                    peak_rss_kb: run.peak_rss_kb,
                };
                eprintln!(
                    "{:<16} {:<16} {:<9} DER {:5.1} %  speakers {}/{}  {:.0} ms",
                    c.id,
                    e.name,
                    variant,
                    row.der * 100.0,
                    row.estimated_speakers,
                    c.speakers,
                    run.process_ms
                );
                rows.push((row, d, d0));
            }
        }
    }

    let jsonl: String = rows.iter().map(|(r, _, _)| serde_json::to_string(r).map(|s| s + "\n")).collect::<Result<_, _>>()?;
    std::fs::write(out.join("runs.jsonl"), jsonl)?;
    let summary = summarize(&engines, &rows);
    std::fs::write(out.join("summary.md"), &summary)?;
    print!("{summary}");
    Ok(())
}

/// Pooled DER (time weighted over the conversations) of the rows that pass `keep`.
fn pooled(rows: &[&Scored], keep: impl Fn(&Row) -> bool) -> (Der, Der, usize) {
    let mut d = Der::default();
    let mut d0 = Der::default();
    let mut n = 0;
    for (r, a, b) in rows.iter().copied() {
        if keep(r) {
            d.add(a);
            d0.add(b);
            n += 1;
        }
    }
    (d, d0, n)
}

fn pct(d: &Der, n: usize) -> String {
    if n == 0 { "–".into() } else { format!("{:.1}", d.rate() * 100.0) }
}

fn summarize(engines: &[Engine], rows: &[Scored]) -> String {
    let mut s = String::new();
    let mut groups: BTreeMap<(String, String), Vec<&Scored>> = BTreeMap::new();
    for r in rows {
        groups.entry((r.0.engine.clone(), r.0.variant.clone())).or_default().push(r);
    }
    s += "DER in % (collar 0.25 s, overlap scored; pooled over the conversations)\n\n";
    s += "| engine | variant | 2 | 3 | 4 | 5 | ≤4 | ≤4 no collar | ≤4 overlap | ≤4 no overlap | de ≤4 | en ≤4 | speakers right | miss/fa/conf ≤4 |\n";
    s += "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|\n";
    for ((engine, variant), g) in &groups {
        let primary = engines.iter().any(|e| e.name == engine && e.primary == variant);
        let by = |k: usize| {
            let (d, _, n) = pooled(g, |r| r.speakers == k);
            pct(&d, n)
        };
        let (le4, le4_0, n4) = pooled(g, |r| r.speakers <= 4);
        let (ov, _, nov) = pooled(g, |r| r.speakers <= 4 && r.overlap);
        let (nov_d, _, nnov) = pooled(g, |r| r.speakers <= 4 && !r.overlap);
        let (de, _, nde) = pooled(g, |r| r.speakers <= 4 && r.lang == "de");
        let (en, _, nen) = pooled(g, |r| r.speakers <= 4 && r.lang == "en");
        let right = g.iter().filter(|r| r.0.estimated_speakers == r.0.speakers).count();
        s += &format!(
            "| {engine} | {variant}{} | {} | {} | {} | {} | **{}** | {} | {} | {} | {} | {} | {}/{} | {:.1}/{:.1}/{:.1} |\n",
            if primary { " (primary)" } else { "" },
            by(2),
            by(3),
            by(4),
            by(5),
            pct(&le4, n4),
            pct(&le4_0, n4),
            pct(&ov, nov),
            pct(&nov_d, nnov),
            pct(&de, nde),
            pct(&en, nen),
            right,
            g.len(),
            le4.missed / le4.total.max(1e-9) * 100.0,
            le4.false_alarm / le4.total.max(1e-9) * 100.0,
            le4.confusion / le4.total.max(1e-9) * 100.0,
        );
    }

    s += "\nEstimated against true speaker count (primary variants)\n\n| engine | conversation | true | estimated |\n|---|---|---|---|\n";
    for e in engines {
        for (r, _, _) in rows.iter().filter(|r| r.0.engine == e.name && r.0.variant == e.primary) {
            s += &format!("| {} | {} | {} | {} |\n", e.name, r.conversation, r.speakers, r.estimated_speakers);
        }
    }

    s += "\nCost (one process per conversation; CPU)\n\n| engine | s per minute of audio | load ms (median) | peak RSS MiB (max) | download MB | licence |\n|---|---|---|---|---|---|\n";
    for e in engines {
        let runs: Vec<&Row> = rows.iter().map(|r| &r.0).filter(|r| r.engine == e.name && r.variant == e.primary).collect();
        if runs.is_empty() {
            continue;
        }
        let audio: f64 = runs.iter().map(|r| r.audio_s).sum();
        let proc_ms: f64 = runs.iter().map(|r| r.process_ms).sum();
        let mut loads: Vec<f64> = runs.iter().map(|r| r.load_ms).collect();
        loads.sort_by(f64::total_cmp);
        let rss = runs.iter().map(|r| r.peak_rss_kb).max().unwrap_or(0);
        s += &format!(
            "| {} | {:.2} | {:.0} | {:.0} | {:.1} | {} |\n",
            e.name,
            proc_ms / 1e3 / audio * 60.0,
            loads[loads.len() / 2],
            rss as f64 / 1024.0,
            e.download_bytes as f64 / 1e6,
            e.license
        );
    }
    s
}
