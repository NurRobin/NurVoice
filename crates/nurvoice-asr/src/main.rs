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
        if libc::setpriority(libc::PRIO_PROCESS, 0, 10) != 0 {
            log::warn!("lowering CPU priority: {}", std::io::Error::last_os_error());
        }
        #[cfg(target_os = "linux")]
        {
            // ioprio_set(IOPRIO_WHO_PROCESS, self, best-effort level 7).
            // Set before the engine creates threads so they inherit it.
            const LOW_IO: libc::c_int = (2 << 13) | 7;
            if libc::syscall(libc::SYS_ioprio_set, 1, 0, LOW_IO) != 0 {
                log::warn!("lowering I/O priority: {}", std::io::Error::last_os_error());
            }
        }
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, PROCESS_MODE_BACKGROUND_BEGIN, SetPriorityClass};
        // Background mode covers both CPU and I/O scheduling.
        if SetPriorityClass(GetCurrentProcess(), PROCESS_MODE_BACKGROUND_BEGIN) == 0 {
            log::warn!("setting background mode: {}", std::io::Error::last_os_error());
        }
    }
    let args = Args::parse(std::env::args_os().skip(1))?;
    log::info!("nurvoice-asr {} build, {}", nurvoice_asr::VARIANT, if args.use_gpu { "gpu allowed" } else { "cpu only" });
    nurvoice_base::asr_proto::serve(std::io::stdin(), std::io::stdout().lock(), || {
        EngineKind::resolve(&args.model, args.engine.as_deref())?.load_with(&args.model, args.use_gpu, args.require_gpu)
    })
}
