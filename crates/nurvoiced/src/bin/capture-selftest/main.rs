//! End-to-end capture check without a microphone: plays a WAV into a temporary
//! null sink, records that sink via Source::Desktop, then transcribes the result.
//!
//! Usage: capture-selftest <wav> <ggml-model>
//!
//! Linux only (PipeWire); elsewhere the binary just says so.

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("capture-selftest runs on Linux only");
    std::process::exit(1);
}
