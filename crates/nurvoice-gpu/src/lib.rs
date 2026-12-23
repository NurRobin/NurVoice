//! GPU probes and rolling history shared by the daemon and the headless worker.

#[cfg(target_os = "linux")]
pub mod drm;
#[cfg(all(feature = "probe", target_os = "linux"))]
pub mod linux;
#[cfg(all(feature = "probe", windows))]
pub mod windows;
#[cfg(feature = "probe")]
pub mod gpu_select;
// The settings editor needs the queue policy, but no GPU driver.
mod gate;
mod own;
pub use gate::*;
pub use own::{OwnLoad, OwnRun};

/// The selected executable can be a CPU fallback despite GPU preferences.
pub fn cpu_only(path: &std::path::Path) -> bool {
    let target = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    target.file_stem().is_some_and(|s| s == "nurvoice-asr-cpu")
}

/// A lazy queue probe without any desktop dependencies.
#[cfg(feature = "probe")]
pub fn probe() -> Option<Box<dyn nurvoice_base::ports::GpuProbe>> {
    #[cfg(target_os = "linux")]
    return Some(Box::<linux::GpuWatch>::default());
    #[cfg(windows)]
    return Some(Box::<windows::WinGpu>::default());
    #[cfg(not(any(target_os = "linux", windows)))]
    return None;
}

/// Whether the NVIDIA driver is installed and loaded, checked without loading
/// any of its libraries: it decides whether the CUDA build of the
/// transcription child can run.
pub fn nvidia_driver() -> bool {
    #[cfg(target_os = "linux")]
    return std::path::Path::new("/proc/driver/nvidia/version").exists();
    #[cfg(windows)]
    return std::env::var_os("SystemRoot")
        .is_some_and(|r| std::path::Path::new(&r).join("System32").join("nvcuda.dll").exists());
    #[cfg(not(any(target_os = "linux", windows)))]
    return false;
}
