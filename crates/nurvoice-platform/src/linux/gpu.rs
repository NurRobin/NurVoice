use anyhow::Result;
use nurvoice_base::ports::{GpuInfo, GpuProbe, GpuSample, GpuVendor};
use nvml_wrapper::Nvml;

/// GPU utilisation via NVML. Initialised lazily, so a daemon with an empty
/// queue never touches the driver. Without the NVIDIA driver nothing is
/// measured (the queue counts the GPU as free) and `info` names the card from
/// sysfs (amdgpu, i915, xe).
#[derive(Default)]
pub struct GpuWatch {
    nvml: Option<Nvml>,
}

impl GpuWatch {
    fn nvml(&mut self) -> Result<&Nvml> {
        if self.nvml.is_none() {
            self.nvml = Some(Nvml::init()?);
        }
        Ok(self.nvml.as_ref().unwrap())
    }
}

impl GpuProbe for GpuWatch {
    fn sample(&mut self) -> Result<Option<GpuSample>> {
        // the transcription then runs on the CPU or through Vulkan; there is no
        // NVIDIA load to wait for
        if !crate::nvidia_driver() {
            return Ok(None);
        }
        let dev = self.nvml()?.device_by_index(0)?;
        let util = dev.utilization_rates()?;
        let mem = dev.memory_info()?;
        Ok(Some(GpuSample { util_pct: util.gpu, mem_used_mb: mem.used / (1024 * 1024), mem_free_mb: mem.free / (1024 * 1024) }))
    }

    fn info(&mut self) -> Option<GpuInfo> {
        if crate::nvidia_driver()
            && let Some(i) = self.nvml().ok().and_then(|n| {
                let dev = n.device_by_index(0).ok()?;
                Some(GpuInfo { name: dev.name().ok()?, vram_total_mb: dev.memory_info().ok()?.total / (1024 * 1024), vendor: GpuVendor::Nvidia })
            })
        {
            return Some(i);
        }
        crate::drm::card()
    }

    fn release(&mut self) {
        // dropping Nvml shuts NVML down and unloads libnvidia-ml
        self.nvml = None;
    }
}
