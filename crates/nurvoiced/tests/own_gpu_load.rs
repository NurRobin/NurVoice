//! The work of a transcription child on the graphics card is noted as our own
//! load. A test binary of its own, since the record belongs to the process.

use std::path::Path;

use nurvoice_base::ports::{GpuReading, GpuSample};
use nurvoiced::asr::AsrParams;
use nurvoiced::asr_process::{Accel, AsrProcess, ChildSpec};

/// Whether the queue takes a busy card for foreign load right now.
fn blames_others() -> bool {
    struct Busy;
    impl nurvoice_base::ports::GpuProbe for Busy {
        fn sample(&mut self) -> anyhow::Result<Option<GpuSample>> {
            unreachable!()
        }
        fn queue_sample(&mut self) -> anyhow::Result<GpuReading> {
            Ok(GpuReading::Current(GpuSample { util_pct: 100, mem_used_mb: 0, mem_free_mb: 8192 }))
        }
        fn info(&mut self) -> Option<nurvoice_base::ports::GpuInfo> {
            None
        }
    }
    let mut gate = nurvoice_gpu::Gate::new(nurvoice_gpu::OwnLoad::shared());
    gate.poll(&mut Busy, Default::default()).unwrap();
    assert!(gate.next.is_some(), "a busy card never admits a job");
    gate.busy_pct == Some(100)
}

#[test]
fn only_a_child_on_the_card_counts_as_our_own_load() {
    let run = |use_gpu| {
        let engine = Some("whisper".into());
        let spec = ChildSpec { model: "m".into(), engine, use_gpu, accel: Accel::Auto, onnx_gpu: false };
        let mut child = AsrProcess::spawn_at(Path::new(env!("CARGO_BIN_EXE_asr-stub")), &spec).unwrap();
        child.preload().unwrap();
        child.transcribe(&[0.0; 160], &AsrParams::default(), None).unwrap();
    };
    run(false);
    assert!(blames_others());
    run(true);
    assert!(!blames_others());
}
