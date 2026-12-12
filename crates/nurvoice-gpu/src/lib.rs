//! On-demand GPU probes shared by the daemon and the headless worker.

#[cfg(target_os = "linux")]
pub mod drm;
#[cfg(windows)]
pub mod winreg;
#[cfg(all(feature = "probe", target_os = "linux"))]
pub mod linux;
#[cfg(all(feature = "probe", windows))]
pub mod windows;
#[cfg(feature = "probe")]
pub mod gpu_select;
#[cfg(feature = "probe")]
mod gate;
#[cfg(feature = "probe")]
pub use gate::*;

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
