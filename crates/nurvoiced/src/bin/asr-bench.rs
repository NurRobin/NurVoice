//! Voice-test benchmark over a voice set: wav/sNN.wav with the references in
//! sentences.json, such as the synthetic set in tests/voice or own recordings.
//! Transcribes through the nurvoice-asr child like the daemon.
//!
//! Usage:
//!   asr-bench <voice-dir> <ggml-model> [vad-model]
//!       whisper variants against the transformers baseline in result.json
//!   asr-bench <voice-dir> --models ID[,ID...] [--cpu] [--long | --check-long] [--summary-only]
//!       catalog models side by side: load time, time per sentence, WER (plain
//!       and with replacements), WER of the concatenated clips and peak VRAM.
//!       --long adds a 3–5 minute recording; --check-long also exits nonzero
//!       for lost sentences or >2 percentage points extra WER in either join.
//!       Use --summary-only to omit transcript text for private recordings.
//!       Language and replacements come from the config; for tests/voice set
//!       language = "en" (NURVOICE_CONFIG).
//!   asr-bench <voice-dir> --openai-endpoint URL [--model M] [--api-key-file F] [--provider groq|openai-compatible] [--language L] [--timeout S] [--summary-only]
//!       a processor behind an OpenAI-compatible /v1/audio/transcriptions
//!       (the endpoint without that path, e.g. https://api.groq.com/openai):
//!       the same sentences sent as WAV files, per sentence the time to the
//!       text and the WER (plain and with replacements), so Groq, Mistral
//!       and others can be compared with the local models. The key is read
//!       from F, never given on the command line. Every call is billed by
//!       the processor (Groq: at least 10 s each).
//!   asr-bench <voice-dir> --onset ID[,ID...] [--cpu] [--start SOUND] [--sounds A.wav,B.wav] [--cases a),K]
//!       word onset with the start sound: every sentence starts its first
//!       word right at the capture start (or 90 ms later), then the start
//!       sound is mixed in and/or the start muted or ducked as the daemon
//!       might do it; counts per variant the transcripts that lost their
//!       first word, gained words in front or changed elsewhere, against the
//!       same audio without sound. The language comes from the set's e2e.env
//!       (ASR_LANGUAGE, default de); --start picks the built-in start sound
//!       (default snippet_start), --sounds adds candidates (16-bit WAV, 48 kHz),
//!       --cases keeps the variants whose name starts with one of the prefixes.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use nurvoiced::asr::{AsrParams, read_wav_16k_mono};
use nurvoiced::asr_process::{AsrProcess, ChildSpec};
use nurvoiced::config::{Config, ConfigExt};
use nurvoiced::replace::Replacer;
use nurvoiced::wer::{normalize, wer};

#[path = "asr_bench/long.rs"]
mod long;

struct CatalogOptions {
    use_gpu: bool,
    long: bool,
    check: bool,
    summary_only: bool,
}

struct Mode {
    name: &'static str,
    params: AsrParams,
    replace: bool,
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = PathBuf::from(args.first().context("voice dir (e.g. tests/voice)")?);
    match args.get(1).map(String::as_str) {
        Some("--models") => {
            let ids = args.get(2).context("--models ID[,ID...]")?;
            let has = |flag: &str| args[3..].iter().any(|a| a == flag);
            let check = has("--check-long");
            catalog_bench(&dir, &ids.split(',').map(str::trim).collect::<Vec<_>>(), CatalogOptions {
                use_gpu: !has("--cpu"),
                long: has("--long") || check,
                check,
                summary_only: has("--summary-only"),
            })
        }
        Some("--openai-endpoint") => processor_bench(&dir, &args[1..]),
        Some("--onset") => {
            let ids = args.get(2).context("--onset ID[,ID...]")?;
            let cpu = args.iter().any(|a| a == "--cpu");
            let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1));
            let extra: Vec<PathBuf> = opt("--sounds").map(|s| s.split(',').map(PathBuf::from).collect()).unwrap_or_default();
            let start = opt("--start").map_or("snippet_start", String::as_str);
            let start = nurvoice_base::sound::Sound::from_name(start).with_context(|| format!("no sound {start}"))?;
            let filter: Vec<String> = opt("--cases").map(|s| s.split(',').map(str::to_string).collect()).unwrap_or_default();
            onset_bench(&dir, &ids.split(',').map(str::trim).collect::<Vec<_>>(), !cpu, start, &extra, &filter)
        }
        Some(model) => whisper_bench(&dir, PathBuf::from(model), args.get(2).cloned()),
        None => Err(anyhow!("usage: asr-bench DIR (MODEL [VAD] | --openai-endpoint URL [--model M] [--api-key-file F] [--provider P] [--language L] [--timeout S] [--summary-only] | --models ID,... [--cpu] [--long | --check-long] [--summary-only] | --onset ID,... [--cpu] [--start SOUND] [--sounds A.wav,...] [--cases P,...])")),
    }
}

/// The value after `name` in `args`.
fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(String::as_str)
}

/// A processor behind an OpenAI-compatible endpoint, on the voice set: the
/// WAV file of each sentence goes out as it is, the text and the time until
/// it is back are measured.
fn processor_bench(dir: &Path, args: &[String]) -> Result<()> {
    use nurvoice_processor::{Client, Provider, Request, Settings};
    let defaults = Settings::default();
    let endpoint = flag(args, "--openai-endpoint").context("--openai-endpoint URL")?.to_string();
    let provider = match flag(args, "--provider") {
        None => if endpoint.contains("api.groq.com") { Provider::Groq } else { Provider::OpenAiCompatible },
        Some("groq") => Provider::Groq,
        Some("openai-compatible") => Provider::OpenAiCompatible,
        Some(other) => anyhow::bail!("--provider groq or openai-compatible, not {other:?}"),
    };
    let settings = Settings {
        provider,
        endpoint,
        model: flag(args, "--model").unwrap_or(&defaults.model).to_string(),
        api_key_file: flag(args, "--api-key-file").map(PathBuf::from),
        timeout_secs: flag(args, "--timeout").map_or(Ok(defaults.timeout_secs), str::parse).context("--timeout seconds")?,
    };
    let client = Client::new(&settings).map_err(|e| anyhow!("{e}"))?;
    let summary_only = args.iter().any(|a| a == "--summary-only");
    let sents = sentences(dir)?;
    let refs: Vec<_> = sents.iter().map(|(_, r)| normalize(r)).collect();
    anyhow::ensure!(!refs.is_empty() && refs.iter().all(|r| !r.is_empty()), "no recorded sentences or empty references");
    let words: usize = refs.iter().map(Vec::len).sum();
    let cfg = Config::load()?;
    let language = flag(args, "--language").map(str::to_string).or(cfg.asr_params().language);
    let replacer = Replacer::new(&cfg.replacements)?;
    let (mut err_plain, mut err_repl, mut secs, mut audio_secs) = (0.0, 0.0, 0.0, 0.0);
    for (i, (path, reference)) in sents.iter().enumerate() {
        let audio = std::fs::read(path)?;
        audio_secs += read_wav_16k_mono(path)?.len() as f64 / 16_000.0;
        let t0 = Instant::now();
        let tr = client
            .transcribe(&Request {
                audio: &audio,
                file_name: &format!("s{i:02}.wav"),
                content_type: "audio/wav",
                language: language.as_deref(),
                prompt: None,
            })
            .map_err(|e| anyhow!("s{i:02}: {e}"))?;
        let elapsed = t0.elapsed().as_secs_f64();
        let score = wer(reference, &replacer.apply(&tr.text));
        err_plain += wer(reference, &tr.text) * refs[i].len() as f64;
        err_repl += score * refs[i].len() as f64;
        secs += elapsed;
        if !summary_only {
            eprintln!("s{i:02} {score:.3} {elapsed:.2}s {}", tr.text);
        }
    }
    println!(
        "{} Sätze, {words} Wörter, {audio_secs:.0} s Audio; Sprache {language:?}, Endpunkt {}, ohne Vorverarbeitung\n",
        sents.len(),
        settings.endpoint
    );
    println!("| Anbieter | Modell | Zeit bis Text/Satz | Tempo | WER | WER+Ersetzung |");
    println!("|---|---|---|---|---|---|");
    println!(
        "| {} | {} | {:.2} s | ×{:.0} | {:.3} | {:.3} |",
        settings.provider.as_str(),
        settings.model,
        secs / sents.len() as f64,
        audio_secs / secs.max(1e-9),
        err_plain / words as f64,
        err_repl / words as f64,
    );
    Ok(())
}

/// Reference sentences that have a recording (wav/sNN.wav).
fn sentences(dir: &Path) -> Result<Vec<(PathBuf, String)>> {
    let refs: Vec<String> = serde_json::from_reader(std::fs::File::open(dir.join("sentences.json"))?)?;
    Ok(refs
        .into_iter()
        .enumerate()
        .map(|(i, r)| (dir.join(format!("wav/s{i:02}.wav")), r))
        .take_while(|(p, _)| p.exists())
        .collect())
}

/// Peak memory nvidia-smi reports for `pid`, sampled until `stop`.
fn watch_vram(pid: u32, stop: Arc<AtomicBool>, peak: Arc<AtomicU64>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            if let Ok(out) = std::process::Command::new("nvidia-smi")
                .args(["--query-compute-apps=pid,used_memory", "--format=csv,noheader,nounits"])
                .output()
            {
                for line in String::from_utf8_lossy(&out.stdout).lines() {
                    let mut f = line.split(',').map(str::trim);
                    if f.next().and_then(|p| p.parse::<u32>().ok()) == Some(pid)
                        && let Some(mb) = f.next().and_then(|m| m.parse::<u64>().ok())
                    {
                        peak.fetch_max(mb, Ordering::Relaxed);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    })
}

fn catalog_bench(dir: &Path, ids: &[&str], opts: CatalogOptions) -> Result<()> {
    let use_gpu = opts.use_gpu;
    let sents = sentences(dir)?;
    let refs: Vec<_> = sents.iter().map(|(_, r)| normalize(r)).collect();
    anyhow::ensure!(!refs.is_empty() && refs.iter().all(|r| !r.is_empty()), "no recorded sentences or empty references");
    let words: usize = refs.iter().map(Vec::len).sum();
    let (catalog, _) = nurvoice_models::Catalog::load();
    let models_dir = nurvoice_models::models_dir();
    // language and replacement table as in the user's config
    let cfg = Config::load()?;
    let params = cfg.asr_params();
    let replacer = Replacer::new(&cfg.replacements)?;
    let audio: Vec<Vec<f32>> = sents.iter().map(|(p, _)| read_wav_16k_mono(p)).collect::<Result<_>>()?;
    let audio_secs: f64 = audio.iter().map(|a| a.len() as f64 / 16_000.0).sum();
    let mut recordings = vec![long::Recording::once(&audio)];
    if opts.long {
        recordings.push(long::Recording::minutes(&audio)?);
    }

    let mut rows = vec![];
    let mut regressions = vec![];
    for id in ids {
        // the bench compares processor and card on purpose: --cpu decides for ONNX too
        let spec = ChildSpec::for_model(&catalog, &models_dir, id, None, use_gpu, Default::default()).map_err(|e| anyhow!("{id}: {e}"))?;
        let spec = ChildSpec { onnx_gpu: use_gpu, ..spec };
        let mut child = AsrProcess::spawn(&spec)?;
        let (stop, peak) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicU64::new(0)));
        let watcher = use_gpu.then(|| watch_vram(child.pid(), stop.clone(), peak.clone()));
        let t0 = Instant::now();
        child.preload()?;
        let load = t0.elapsed();
        let caps = child.caps();
        // warm-up: the first run carries CUDA and graph initialisation
        child.transcribe(&audio[0], &params, None)?;
        let (mut err_plain, mut err_repl, mut secs) = (0.0, 0.0, 0.0);
        let mut short_wer = vec![];
        for (i, ((_, reference), samples)) in sents.iter().zip(&audio).enumerate() {
            let tr = child.transcribe(samples, &params, None)?;
            let n = refs[i].len() as f64;
            let score = wer(reference, &replacer.apply(&tr.text));
            short_wer.push(score);
            err_plain += wer(reference, &tr.text) * n;
            err_repl += score * n;
            secs += tr.elapsed.as_secs_f64();
            if !opts.summary_only {
                eprintln!("{id:<24} {score:.3} {:.2}s {}", tr.elapsed.as_secs_f64(), tr.text);
            }
        }
        let mut long_cells = String::new();
        for recording in &recordings {
            let tr = child.transcribe(&recording.samples, &params, None)?;
            let joined = recording.order.iter().map(|&i| sents[i].1.as_str()).collect::<Vec<_>>().join(" ");
            let text = replacer.apply(&tr.text);
            let long_wer = wer(&joined, &text);
            let lost = long::lost_sentences(&recording.order, &refs, &short_wer, &normalize(&text));
            let duration = recording.seconds();
            let baseline = recording.order.iter().map(|&i| short_wer[i] * refs[i].len() as f64).sum::<f64>()
                / recording.order.iter().map(|&i| refs[i].len()).sum::<usize>() as f64;
            let delta = long_wer - baseline;
            if opts.check && (lost > 0 || delta > long::MAX_WER_INCREASE + 1e-9) {
                regressions.push(format!("{id} ({duration:.0} s): ΔWER {delta:+.3}, {lost} verlorene Sätze"));
            }
            let detail = if opts.summary_only { "" } else { tr.text.as_str() };
            eprintln!("{id:<24} lang {duration:.0} s: {long_wer:.3} (Δ {delta:+.3}, {lost} verloren), {:.2}s {detail}", tr.elapsed.as_secs_f64());
            long_cells += &format!(" {long_wer:.3} | {lost} |");
        }
        drop(child);
        stop.store(true, Ordering::Relaxed);
        if let Some(w) = watcher {
            w.join().ok();
        }
        let vram = peak.load(Ordering::Relaxed);
        rows.push(format!(
            "| {id} | {} | {:.2} s | {:.2} s | ×{:.0} | {:.3} | {:.3} |{long_cells} {} |",
            spec.engine.as_deref().unwrap_or("?"),
            load.as_secs_f64(),
            secs / sents.len() as f64,
            audio_secs / secs.max(1e-9),
            err_plain / words as f64,
            err_repl / words as f64,
            if !use_gpu { "cpu".to_string() } else if vram == 0 { "0 (cpu)".to_string() } else { format!("{vram} MiB") },
        ));
        eprintln!("{id}: caps {caps:?}");
    }
    println!(
        "{} Sätze, {words} Wörter, {:.0} s Audio; Parameter wie der Dienst (Sprache {:?}, Whisper beam {}, VAD {})\n",
        sents.len(),
        audio_secs,
        params.language,
        params.beam_size,
        if params.vad_model.is_some() { "an" } else { "aus" }
    );
    print!("| Modell | Engine | Laden | Zeit/Satz | Tempo | WER | WER+Ersetzung |");
    for recording in &recordings {
        print!(" WER {:.0} s | Sätze verloren |", recording.seconds());
    }
    println!(" VRAM-Spitze |");
    println!("|{}", "---|".repeat(8 + 2 * recordings.len()));
    for r in rows {
        println!("{r}");
    }
    anyhow::ensure!(regressions.is_empty(), "Langaufnahme-Regression: {}", regressions.join("; "));
    Ok(())
}

/// Compares whisper-rs variants against the transformers voice test in result.json.
fn whisper_bench(dir: &Path, model: PathBuf, vad: Option<String>) -> Result<()> {
    let sents = sentences(dir)?;
    let baseline: Vec<serde_json::Value> = serde_json::from_reader(std::fs::File::open(dir.join("result.json"))?)?;

    let mut engine = AsrProcess::spawn(&ChildSpec { model, engine: None, use_gpu: true, accel: Default::default(), onnx_gpu: true })?;
    let load_time = engine.preload()?.unwrap_or_default();
    eprintln!("model load: {load_time:.2?}");

    let de = AsrParams::default();
    let mut modes = vec![
        Mode { name: "rs de", params: de.clone(), replace: false },
        Mode { name: "rs de+ers", params: de.clone(), replace: true },
        Mode { name: "rs de beam5+ers", params: AsrParams { beam_size: 5, ..de.clone() }, replace: true },
        Mode { name: "rs auto", params: AsrParams { language: None, ..de.clone() }, replace: false },
    ];
    if let Some(v) = &vad {
        modes.push(Mode {
            name: "rs de+vad+ers",
            params: AsrParams { vad_model: Some(v.clone()), ..de.clone() },
            replace: true,
        });
    }
    let replacer = Replacer::new(&Config::load()?.replacements)?;

    // warm-up so the first clip does not carry CUDA initialisation
    let first = read_wav_16k_mono(&dir.join("wav/s00.wav"))?;
    engine.transcribe(&first, &de, None)?;

    let base_cols = ["auto", "de", "de+prompt"];
    let mut sums = vec![0.0f64; base_cols.len() + modes.len()];
    let mut times = vec![0.0f64; modes.len()];
    let mut rows = Vec::new();
    for (i, (wav, reference)) in sents.iter().enumerate() {
        let samples = read_wav_16k_mono(wav)?;
        let b = baseline.get(i).cloned().unwrap_or_default();
        let mut row = serde_json::json!({ "file": wav.file_name().unwrap().to_string_lossy(), "ref": reference });
        for (k, col) in base_cols.iter().enumerate() {
            let t = b[col].as_str().unwrap_or_default();
            sums[k] += wer(reference, t);
        }
        for (m, mode) in modes.iter().enumerate() {
            let tr = engine.transcribe(&samples, &mode.params, None)?;
            let text = if mode.replace { replacer.apply(&tr.text) } else { tr.text.clone() };
            let w = wer(reference, &text);
            sums[base_cols.len() + m] += w;
            times[m] += tr.elapsed.as_secs_f64();
            row[mode.name] = serde_json::json!({ "text": text, "wer": w, "s": tr.elapsed.as_secs_f64() });
            eprintln!("s{i:02} {:<16} {:.3} {text}", mode.name, w);
        }
        rows.push(row);
    }

    // baseline with the replacement table, for the like-for-like comparison
    let mut tf_de_ers = 0.0;
    for (i, (_, reference)) in sents.iter().enumerate() {
        tf_de_ers += wer(reference, &replacer.apply(baseline.get(i).and_then(|b| b["de"].as_str()).unwrap_or_default()));
    }

    let n = sents.len() as f64;
    println!("| Variante | mittlere WER | Zeit/Satz |");
    println!("|---|---|---|");
    for (k, col) in base_cols.iter().enumerate() {
        println!("| transformers {col} | {:.3} | – |", sums[k] / n);
    }
    println!("| transformers de+ers | {:.3} | – |", tf_de_ers / n);
    for (m, mode) in modes.iter().enumerate() {
        println!("| {} | {:.3} | {:.2} s |", mode.name, sums[base_cols.len() + m] / n, times[m] / n);
    }
    println!("\nModell laden: {load_time:.2?}");
    std::fs::write(dir.join("result-rs.json"), serde_json::to_string_pretty(&rows)?)?;
    Ok(())
}

/// One way the start of a schnipsel can reach the engine: the start sound
/// mixed in where it would arrive through the speakers, then the start
/// covered as the daemon would do it.
struct Onset {
    name: String,
    /// sound index, gain (the volume step), delay after the capture start in ms
    sound: Option<(usize, f32, u32)>,
    cover_ms: u32,
    /// level over the covered span: 0 mutes, 0.1 ducks by 20 dB
    cover_gain: f32,
    /// extra lead before the speech: the control rows shift it a little
    shift_ms: u32,
}

const KHZ: usize = 16;

/// The margin after the start sound the daemon once muted (variant a).
const START_MARGIN_MS: u32 = 150;

/// The capture of `speech` whose first word begins `lead_ms` after the start.
fn onset_capture(speech: &[f32], lead_ms: u32, case: &Onset, sounds: &[Vec<f32>]) -> Vec<f32> {
    let mut v = vec![0.0f32; (lead_ms + case.shift_ms) as usize * KHZ];
    v.extend_from_slice(speech);
    if let Some((k, gain, delay)) = case.sound {
        for (i, x) in sounds[k].iter().enumerate() {
            if let Some(s) = v.get_mut(delay as usize * KHZ + i) {
                *s += gain * x;
            }
        }
    }
    let n = (case.cover_ms as usize * KHZ).min(v.len());
    // the covered span at `cover_gain`, then a 5 ms fade back to full level
    let fade = (5 * KHZ).min(v.len() - n);
    v[..n].iter_mut().for_each(|s| *s *= case.cover_gain);
    for (i, s) in v[n..n + fade].iter_mut().enumerate() {
        *s *= case.cover_gain + (1.0 - case.cover_gain) * i as f32 / fade as f32;
    }
    v
}

/// How a transcript can differ from the one without sound, by its first words.
const ONSET_CHANGES: [&str; 4] = ["first word lost", "first word replaced", "words in front", "changed later"];

/// Index into [`ONSET_CHANGES`]; `None` when both are the same.
fn onset_change(base: &[String], got: &[String]) -> Option<usize> {
    if got == base {
        return None;
    }
    let words = |v: &[String], from: usize| v.iter().skip(from).take(3).cloned().collect::<Vec<_>>();
    let rest = words(base, 1);
    Some(if got.first() == base.first() {
        3
    } else if words(got, 0) == rest {
        0
    } else if words(got, 1) == rest {
        1
    } else if words(got, 1) == words(base, 0) || words(got, 2) == words(base, 0) {
        2
    } else {
        3
    })
}

/// A 48 kHz sound at 16 kHz through the capture front end (as the daemon resamples).
fn sound_16k(samples48: &[f32]) -> Result<Vec<f32>> {
    let mut fe = nurvoice_base::dsp::FrontEnd::new(nurvoice_base::sound::RATE, 1, 16_000)?;
    let mut padded = samples48.to_vec();
    padded.resize(samples48.len() + 4_800, 0.0);
    let mut out = Vec::new();
    fe.push(&padded, &mut out);
    out.truncate(samples48.len() / 3);
    Ok(out)
}

/// The sentence from its first word on: 10 ms before the first 10 ms window above −40 dBFS.
fn from_first_word(samples: &[f32]) -> Vec<f32> {
    let win = 160;
    let on = (0..samples.len().saturating_sub(win))
        .step_by(win)
        .find(|&i| (samples[i..i + win].iter().map(|x| x * x).sum::<f32>() / win as f32).sqrt() > 0.01)
        .unwrap_or(0);
    samples[on.saturating_sub(win)..].to_vec()
}

fn onset_bench(
    dir: &Path,
    ids: &[&str],
    use_gpu: bool,
    start: nurvoice_base::sound::Sound,
    extra: &[PathBuf],
    filter: &[String],
) -> Result<()> {
    let sents = sentences(dir)?;
    let lang = std::fs::read_to_string(dir.join("e2e.env"))
        .ok()
        .and_then(|e| e.lines().find_map(|l| l.strip_prefix("ASR_LANGUAGE=").map(|v| v.trim().to_string())))
        .unwrap_or_else(|| "de".into());
    let cfg = Config::default();
    let params = AsrParams { language: Some(lang.clone()), ..cfg.asr_params() };
    let speech: Vec<Vec<f32>> = sents.iter().map(|(p, _)| read_wav_16k_mono(p).map(|s| from_first_word(&s))).collect::<Result<_>>()?;

    // the built-in start sound first, then the candidates
    let mut sound_names = vec![start.name().to_string()];
    let mut sounds = vec![sound_16k(start.samples())?];
    let start_ms = start.duration_ms();
    for p in extra {
        let (rate, s) =
            nurvoice_base::sound::decode_wav(&std::fs::read(p)?).with_context(|| format!("{} is no 16-bit WAV", p.display()))?;
        anyhow::ensure!(rate == nurvoice_base::sound::RATE, "{}: {rate} Hz, want 48000", p.display());
        sound_names.push(p.file_stem().unwrap_or_default().to_string_lossy().into_owned());
        sounds.push(sound_16k(&s)?);
    }
    let rms = |s: &[f32]| 20.0 * (s.iter().map(|x| x * x).sum::<f32>() / s.len().max(1) as f32).sqrt().log10();
    let peak = |s: &[f32]| 20.0 * s.iter().fold(0f32, |m, x| m.max(x.abs())).log10();
    let all: Vec<f32> = speech.iter().flatten().copied().filter(|x| x.abs() > 0.003).collect();
    eprintln!("speech: RMS {:.1} dBFS (samples above −50 dBFS), peak {:.1} dBFS", rms(&all), peak(&all));
    for (n, s) in sound_names.iter().zip(&sounds) {
        eprintln!("sound {n}: {} ms, RMS {:.1} dBFS, peak {:.1} dBFS (×1)", s.len() / KHZ, rms(s), peak(s));
    }

    let levels = [("leise", 0.4f32), ("laut", 1.0)];
    let delays = [0u32, 45, 90];
    let mut cases = vec![Onset { name: "ohne Klang (Bezug, 2. Lauf)".into(), sound: None, cover_ms: 0, cover_gain: 1.0, shift_ms: 0 }];
    cases.push(Onset {
        name: format!("a) stumm {} ms (Klang + {START_MARGIN_MS})", start_ms + START_MARGIN_MS),
        sound: Some((0, 1.0, 90)),
        cover_ms: start_ms + START_MARGIN_MS,
        cover_gain: 0.0,
        shift_ms: 0,
    });
    for (k, sname) in sound_names.iter().enumerate() {
        for (lname, g) in levels {
            for d in delays {
                let tag = if k == 0 { "b)" } else { "c)" };
                cases.push(Onset {
                    name: format!("{tag} {sname} {lname}, +{d} ms"),
                    sound: Some((k, g, d)),
                    cover_ms: 0,
                    cover_gain: 1.0,
                    shift_ms: 0,
                });
            }
        }
    }
    for (lname, g) in levels {
        for d in delays {
            cases.push(Onset {
                name: format!("d) stumm {start_ms} ms, Klang {lname} +{d} ms"),
                sound: Some((0, g, d)),
                cover_ms: start_ms,
                cover_gain: 0.0,
                shift_ms: 0,
            });
        }
    }
    for (lname, g) in levels {
        for d in [0u32, 90] {
            cases.push(Onset {
                name: format!("e) −20 dB {} ms, Klang {lname} +{d} ms", start_ms + START_MARGIN_MS),
                sound: Some((0, g, d)),
                cover_ms: start_ms + START_MARGIN_MS,
                cover_gain: 0.1,
                shift_ms: 0,
            });
        }
    }
    // controls: the same speech a little later, without sound. What changes
    // here is how much the engine moves on any small change of the input.
    for shift in [10u32, 20] {
        cases.push(Onset {
            name: format!("Kontrolle: {shift} ms später, ohne Klang"),
            sound: None,
            cover_ms: 0,
            cover_gain: 1.0,
            shift_ms: shift,
        });
    }
    if !filter.is_empty() {
        cases.retain(|c| filter.iter().any(|f| c.name.starts_with(f.as_str())));
    }
    let leads = [0u32, 90];
    let none = Onset { name: String::new(), sound: None, cover_ms: 0, cover_gain: 1.0, shift_ms: 0 };

    let (catalog, _) = nurvoice_models::Catalog::load();
    let models_dir = nurvoice_models::models_dir();
    let mut out = String::new();
    for id in ids {
        // the bench compares processor and card on purpose: --cpu decides for ONNX too
        let spec = ChildSpec::for_model(&catalog, &models_dir, id, None, use_gpu, Default::default()).map_err(|e| anyhow!("{id}: {e}"))?;
        let spec = ChildSpec { onnx_gpu: use_gpu, ..spec };
        let p = spec.fit_language(&params);
        let mut child = AsrProcess::spawn(&spec)?;
        child.preload()?;
        child.transcribe(&speech[0], &p, None)?;
        // per case and lead: how many transcripts changed, by ONSET_CHANGES
        let mut counts = vec![[[0usize; 4]; 2]; cases.len()];
        let mut ref_ok = [0usize; 2];
        for (si, ((_, reference), sp)) in sents.iter().zip(&speech).enumerate() {
            for (li, &lead) in leads.iter().enumerate() {
                let base = nurvoiced::wer::normalize(&child.transcribe(&onset_capture(sp, lead, &none, &sounds), &p, None)?.text);
                let want = nurvoiced::wer::normalize(reference);
                if base.first() == want.first() {
                    ref_ok[li] += 1;
                }
                if base.is_empty() {
                    continue;
                }
                for (ci, case) in cases.iter().enumerate() {
                    let text = child.transcribe(&onset_capture(sp, lead, case, &sounds), &p, None)?.text;
                    let got = nurvoiced::wer::normalize(&text);
                    let kind = onset_change(&base, &got);
                    if let Some(k) = kind {
                        counts[ci][li][k] += 1;
                        let what = ONSET_CHANGES[k];
                        eprintln!("{id} s{si:02} +{lead} ms | {} | {what}: {text:?} (without: {:?})", case.name, base.join(" "));
                    }
                }
            }
        }
        drop(child);
        out += &format!(
            "\n### {id}, {} ({lang}), {} Sätze\n\nerstes Wort wie Referenz ohne Klang: {}/{n} bei +0 ms, {}/{n} bei +90 ms\n\n",
            dir.display(),
            sents.len(),
            ref_ok[0],
            ref_ok[1],
            n = sents.len()
        );
        out += "| Variante | Sprache ab 0 ms: weg / ersetzt / vorne / anders | ab 90 ms: weg / ersetzt / vorne / anders |\n|---|---|---|\n";
        for (case, c) in cases.iter().zip(&counts) {
            let f = |c: &[usize; 4]| c.map(|n| n.to_string()).join(" / ");
            out += &format!("| {} | {} | {} |\n", case.name, f(&c[0]), f(&c[1]));
        }
    }
    println!("{out}");
    Ok(())
}
