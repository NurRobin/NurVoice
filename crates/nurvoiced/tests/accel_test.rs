//! The acceleration self-test with a real child build and model. Ignored by
//! default (needs the build next to nurvoiced and a Whisper model); run it as
//!   NV_ACCEL_VARIANT=vulkan NV_ACCEL_MODEL=~/.local/share/nurvoice/models/ggml-large-v3-turbo-q8_0.bin \
//!     cargo test --release -p nurvoiced --test accel_test -- --ignored --nocapture
//! with target/release/nurvoice-asr-<variant> from scripts/build-asr.sh. For
//! the integrated AMD card on a machine that also has an NVIDIA one, add
//! GGML_VK_VISIBLE_DEVICES=1.

use std::path::PathBuf;

use nurvoiced::accel_test;
use nurvoiced::asr::AsrParams;
use nurvoiced::asr_process::{Accel, BIN_ENV, ChildSpec, Variant};

#[test]
#[ignore]
fn real_child_hears_the_test_sentence() {
    let variant = Variant::parse(&std::env::var("NV_ACCEL_VARIANT").unwrap_or_else(|_| "cpu".into())).expect("cpu, cuda or vulkan");
    let model = PathBuf::from(std::env::var("NV_ACCEL_MODEL").expect("NV_ACCEL_MODEL: a ggml Whisper model"));
    let bin = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/release").join(variant.file_name());
    assert!(bin.exists(), "{} missing; scripts/build-asr.sh {}", bin.display(), variant.name());
    // the test binary does not lie next to the child builds
    unsafe { std::env::set_var(BIN_ENV, &bin) };
    let spec = ChildSpec { model, engine: Some("whisper".into()), use_gpu: true, accel: Accel::Only(variant), onnx_gpu: false };
    let r = accel_test::run(&spec, &AsrParams { beam_size: 5, threads: 4, ..Default::default() }).unwrap();
    println!("{}: {} of {} wrong, {} ms: {:?}", variant.name(), r.errors, r.words, r.elapsed_ms, r.heard);
    assert!(r.passed, "{r:?}");
}
