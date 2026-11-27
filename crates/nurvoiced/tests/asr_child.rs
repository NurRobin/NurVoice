//! The parent side of the transcription child against the protocol stub
//! (tests/support/asr_stub.rs): no model, no GPU.

use std::path::Path;
use std::sync::mpsc::channel;
use std::time::Duration;

use nurvoiced::asr::{Aborted, AsrParams};
use nurvoiced::asr_process::{AbortSignal, Accel, AsrProcess, BIN_ENV, ChildSpec, VARIANT_ENV, Variant};

const STUB: &str = env!("CARGO_BIN_EXE_asr-stub");

fn spec(model: &str) -> ChildSpec {
    ChildSpec { model: model.into(), engine: None, use_gpu: false, accel: Accel::Auto, onnx_gpu: false }
}

fn hold() -> AsrParams {
    AsrParams { initial_prompt: Some("hold".into()), ..AsrParams::default() }
}

#[test]
fn preload_reports_caps_and_transcribe_returns_text() {
    let mut p = AsrProcess::spawn_at(Path::new(STUB), &spec("/m/ggml-x.bin")).unwrap();
    assert!(p.caps().is_none());
    assert!(p.preload().unwrap().is_some(), "first preload loads");
    assert!(p.preload().unwrap().is_none(), "second preload finds the model loaded");
    let caps = p.caps().unwrap();
    assert!(!caps.prompt && caps.timestamps && caps.max_secs == Some(1440));
    let t = p.transcribe(&vec![0.0; 16_000], &AsrParams::default(), None).unwrap();
    assert_eq!(t.text, "stub: 16000 samples");
    assert_eq!(t.segments[0].end_ms, 1000);
}

#[test]
fn load_error_reaches_the_parent() {
    let mut p = AsrProcess::spawn_at(Path::new(STUB), &spec("/m/fail-load.bin")).unwrap();
    let e = p.preload().unwrap_err().to_string();
    assert!(e.contains("failed to load"), "{e}");
}

#[test]
fn dictation_aborts_a_long_job_and_the_child_stays_usable() {
    let abort = AbortSignal::default();
    assert!(!abort.request(), "nothing to abort while idle");
    let (tx, rx) = channel();
    let a = abort.clone();
    let worker = std::thread::spawn(move || {
        let mut p = AsrProcess::spawn_at(Path::new(STUB), &spec("m")).unwrap();
        a.begin();
        let r = p.transcribe(&[0.1; 160], &hold(), Some(&a));
        a.end();
        tx.send(r.map(|t| t.text).map_err(|e| e.is::<Aborted>())).unwrap();
        // the same child takes the next job
        p.transcribe(&[0.1; 160], &AsrParams::default(), None).unwrap().text
    });
    std::thread::sleep(Duration::from_millis(200));
    assert!(rx.try_recv().is_err(), "the long job holds until aborted");
    assert!(abort.request());
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), Err(true));
    assert_eq!(worker.join().unwrap(), "stub: 160 samples");
}

#[test]
fn abort_before_the_job_reaches_the_child_skips_it() {
    let abort = AbortSignal::default();
    let mut p = AsrProcess::spawn_at(Path::new(STUB), &spec("m")).unwrap();
    // the worker is still spawning or loading when the dictation comes in
    abort.begin();
    assert!(abort.request());
    let e = p.transcribe(&[0.1; 160], &hold(), Some(&abort)).unwrap_err();
    assert!(e.is::<Aborted>());
    abort.end();
    // a short job is never affected
    assert!(!abort.request());
    assert_eq!(p.transcribe(&[0.1; 16], &AsrParams::default(), None).unwrap().text, "stub: 16 samples");
}

#[test]
fn child_path_honours_the_override() {
    // the only test that touches the environment
    unsafe { std::env::set_var(BIN_ENV, STUB) };
    let only_vulkan = ChildSpec { accel: Accel::Only(Variant::Vulkan), ..spec("m") };
    assert_eq!(AsrProcess::child_path(&only_vulkan).unwrap(), Path::new(STUB), "the override beats everything");
    let mut p = AsrProcess::spawn(&spec("m")).unwrap();
    assert_eq!(p.transcribe(&[0.0; 4], &AsrParams::default(), None).unwrap().text, "stub: 4 samples");
    unsafe { std::env::remove_var(BIN_ENV) };
    // no child build lies next to the test binary: the error names what was looked for
    let e = AsrProcess::child_path(&spec("m")).unwrap_err().to_string();
    let plain = format!("nurvoice-asr{})", std::env::consts::EXE_SUFFIX);
    assert!(e.contains("nurvoice-asr-cpu") && e.ends_with(&plain), "{e}");
    unsafe { std::env::set_var(VARIANT_ENV, "vulkan") };
    let e = AsrProcess::child_path(&spec("m")).unwrap_err().to_string();
    assert!(e.contains("nurvoice-asr-vulkan") && !e.contains("nurvoice-asr-cpu"), "forced build only: {e}");
    let cpu = ChildSpec { accel: Accel::Only(Variant::Cpu), ..spec("m") };
    let e = AsrProcess::child_path(&cpu).unwrap_err().to_string();
    assert!(e.contains("nurvoice-asr-cpu"), "a build the spec names wins over the variable: {e}");
    unsafe { std::env::set_var(VARIANT_ENV, "rocm") };
    assert!(AsrProcess::child_path(&spec("m")).unwrap_err().to_string().contains("expected cpu, cuda or vulkan"));
    unsafe { std::env::remove_var(VARIANT_ENV) };
}
