//! Transcription child process, started and ended by nurvoiced (see
//! nurvoiced::asr_process and nurvoice_base::asr_proto). One process holds one
//! model; it exits when the parent closes stdin, which frees the VRAM.

use anyhow::Result;
use nurvoice_asr::{Args, EngineKind};

fn main() -> Result<()> {
    #[cfg(target_os = "linux")]
    nurvoice_asr::reexec_with_libs()?;
    nurvoice_base::crash::install("nurvoice-asr", nurvoice_base::VERSION);
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(nurvoice_base::logging::DEFAULT_FILTER)).init();
    // whisper.cpp's model and state lines go through the filter above (whisper_rs=warn)
    whisper_rs::install_logging_hooks();
    // nurvoiced blocks SIGTERM/SIGINT in all its threads, and the mask is inherited across exec
    #[cfg(unix)]
    nix::sys::signal::SigSet::all().thread_unblock()?;
    // background work: on the processor builds the engine takes every core
    // it gets, and the daemon's capture must still start at once on a keypress
    #[cfg(unix)]
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
    let args = Args::parse(std::env::args_os().skip(1))?;
    log::info!("nurvoice-asr {} build, {}", nurvoice_asr::VARIANT, if args.use_gpu { "gpu allowed" } else { "cpu only" });
    nurvoice_base::asr_proto::serve(std::io::stdin(), std::io::stdout().lock(), || {
        EngineKind::resolve(&args.model, args.engine.as_deref())?.load_with(&args.model, args.use_gpu, args.require_gpu)
    })
}
