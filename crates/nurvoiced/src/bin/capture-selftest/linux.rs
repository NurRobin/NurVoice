use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use nurvoiced::asr::{AsrParams, read_wav_16k_mono};
use nurvoiced::asr_process::{AsrProcess, ChildSpec};
use nurvoice_base::audio::{RATE, Source};
use nurvoice_platform::linux::audio::Audio;

const SINK: &str = "nurvoice_selftest";

struct NullSink(String);

impl Drop for NullSink {
    fn drop(&mut self) {
        let _ = Command::new("pactl").args(["unload-module", &self.0]).status();
    }
}

pub fn main() -> Result<()> {
    env_logger::init();
    let mut args = std::env::args().skip(1);
    let wav = PathBuf::from(args.next().context("wav")?);
    let model = PathBuf::from(args.next().context("model")?);

    let out = Command::new("pactl")
        .args(["load-module", "module-null-sink", &format!("sink_name={SINK}")])
        .output()?;
    ensure!(out.status.success(), "pactl load-module failed");
    let _sink = NullSink(String::from_utf8(out.stdout)?.trim().to_string());
    thread::sleep(Duration::from_millis(300));

    let audio = Audio::spawn()?;
    let t0 = Instant::now();
    let rec = audio.start(Source::Desktop { sink: Some(SINK.into()) })?;
    println!("capture started in {:.0?}", t0.elapsed());
    thread::sleep(Duration::from_millis(300));
    let status = Command::new("pw-play").args(["--target", SINK]).arg(&wav).status()?;
    ensure!(status.success(), "pw-play failed");
    thread::sleep(Duration::from_millis(300));
    audio.stop(&rec)?;
    let samples = rec.take();
    let secs = samples.len() as f32 / RATE as f32;
    let peak = samples.iter().fold(0f32, |m, s| m.max(s.abs()));
    println!("captured {secs:.2} s, peak {peak:.3}");
    ensure!(peak > 0.01, "captured silence");

    let original = read_wav_16k_mono(&wav)?;
    let mut engine = AsrProcess::spawn(&ChildSpec { model, engine: None, use_gpu: true, accel: Default::default(), onnx_gpu: false })?;
    let p = AsrParams::default();
    let a = engine.transcribe(&original, &p, None)?;
    let b = engine.transcribe(&samples, &p, None)?;
    println!("file:     {}", a.text);
    println!("captured: {}", b.text);
    let w = nurvoiced::wer::wer(&a.text, &b.text);
    println!("WER captured vs file: {w:.3}");
    ensure!(w < 0.2, "capture path degrades transcription");
    Ok(())
}
