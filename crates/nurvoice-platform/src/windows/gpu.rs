//! GPU load on Windows: NVML from the NVIDIA driver (`nvml.dll`, loaded at
//! runtime), otherwise the performance counters Task Manager reads (PDH).
//! Counter names and how they are combined: `crate::gpu_select`.
//!
//! Both connect on first use, so an idle daemon never touches the driver.
//! PDH needs two collections for a rate; the query stays open and every
//! `sample` measures the time since the previous one (the queue polls every
//! few seconds). A first or long-stale collection only primes the query and
//! reports an error, which the queue counts as busy until the next poll.

use std::ptr::null_mut;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use nurvoice_base::ports::{GpuInfo, GpuProbe, GpuSample, GpuVendor};
use nvml_wrapper::Nvml;
use windows_sys::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA, PdhAddEnglishCounterW,
    PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};

use crate::gpu_select;
use crate::winreg::{self, HKEY_LOCAL_MACHINE};

/// The display adapter device class.
const ADAPTERS: &str = r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";
const ENGINE: &str = r"\GPU Engine(*)\Utilization Percentage";
const MEMORY: &str = r"\GPU Adapter Memory(*)\Dedicated Usage";
/// Older collections than this give a long average, not the current load.
const STALE: Duration = Duration::from_secs(60);

enum Backend {
    Unknown,
    // boxed: the library handle is some 12 kB, the other variants a few bytes
    Nvml(Box<Nvml>),
    Pdh(Option<Pdh>),
}

pub struct WinGpu {
    backend: Backend,
}

impl Default for WinGpu {
    fn default() -> Self {
        Self { backend: Backend::Unknown }
    }
}

impl WinGpu {
    fn backend(&mut self) -> &mut Backend {
        if matches!(self.backend, Backend::Unknown) {
            self.backend = match nvml() {
                Ok(n) => Backend::Nvml(Box::new(n)),
                Err(e) => {
                    log::info!("NVML not available ({e}); GPU load from performance counters");
                    Backend::Pdh(None)
                }
            };
        }
        &mut self.backend
    }
}

/// The Windows system folder (`C:\Windows\System32`), asked from the system
/// and not from an environment variable.
fn system_dir() -> Option<std::path::PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let mut buf = [0u16; 512];
    // SAFETY: the buffer and its length in characters; the call writes at most that many
    let n = unsafe { windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    (n > 0 && n < buf.len()).then(|| std::ffi::OsString::from_wide(&buf[..n]).into())
}

/// NVML from the file the NVIDIA driver installs, by its full path. Loaded
/// by its bare name, Windows would look for `nvml.dll` in the working
/// directory and every folder of PATH on a machine without that driver, and
/// load whatever someone put there into the service.
fn nvml() -> Result<Nvml, String> {
    let dll = system_dir().map(|d| d.join("nvml.dll")).filter(|p| p.is_file()).ok_or("no nvml.dll in the system folder")?;
    Nvml::builder().lib_path(dll.as_os_str()).init().map_err(|e| e.to_string())
}

/// `DriverDesc` and memory of the adapter with the most dedicated memory.
fn registry_adapter() -> Option<(String, u64)> {
    let list: Vec<(String, u64)> = winreg::subkeys(HKEY_LOCAL_MACHINE, ADAPTERS)
        .into_iter()
        .filter(|k| k.bytes().all(|b| b.is_ascii_digit()))
        .filter_map(|k| {
            let key = format!(r"{ADAPTERS}\{k}");
            let name = winreg::read_string(HKEY_LOCAL_MACHINE, &key, "DriverDesc").ok()??;
            let mem = winreg::read_u64(HKEY_LOCAL_MACHINE, &key, "HardwareInformation.qwMemorySize")
                .ok()
                .flatten()
                .or_else(|| winreg::read_u64(HKEY_LOCAL_MACHINE, &key, "HardwareInformation.MemorySize").ok().flatten())
                .unwrap_or(0);
            Some((name, mem))
        })
        .collect();
    gpu_select::pick_adapter(&list)
}

struct Pdh {
    query: PDH_HQUERY,
    engine: PDH_HCOUNTER,
    memory: PDH_HCOUNTER,
    last: Option<Instant>,
    total_bytes: u64,
}

// SAFETY: PDH handles are plain handles; only the control loop uses them.
unsafe impl Send for Pdh {}

impl Drop for Pdh {
    fn drop(&mut self) {
        unsafe { PdhCloseQuery(self.query) };
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn pdh(rc: u32, what: &str) -> Result<()> {
    if rc == 0 { Ok(()) } else { Err(anyhow!("{what}: PDH error 0x{rc:08x}")) }
}

impl Pdh {
    fn open() -> Result<Self> {
        let mut query: PDH_HQUERY = null_mut();
        pdh(unsafe { PdhOpenQueryW(std::ptr::null(), 0, &mut query) }, "open query")?;
        let mut this = Self { query, engine: null_mut(), memory: null_mut(), last: None, total_bytes: 0 };
        // English names: the localized ones differ on a German Windows
        let (e, m) = (wide(ENGINE), wide(MEMORY));
        pdh(unsafe { PdhAddEnglishCounterW(query, e.as_ptr(), 0, &mut this.engine) }, "GPU Engine counter")?;
        pdh(unsafe { PdhAddEnglishCounterW(query, m.as_ptr(), 0, &mut this.memory) }, "GPU Adapter Memory counter")?;
        this.total_bytes = registry_adapter().map(|(_, m)| m).unwrap_or(0);
        Ok(this)
    }

    /// `(instance, value)` of every instance of a wildcard counter. No
    /// instances (no process uses the GPU) gives an empty list.
    fn values(counter: PDH_HCOUNTER) -> Vec<(String, f64)> {
        let (mut bytes, mut count) = (0u32, 0u32);
        let rc = unsafe { PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut bytes, &mut count, null_mut()) };
        if rc != PDH_MORE_DATA || bytes == 0 {
            return Vec::new();
        }
        // u64 keeps the items aligned
        let mut buf = vec![0u64; (bytes as usize).div_ceil(8)];
        let items = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
        if unsafe { PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut bytes, &mut count, items) } != 0 {
            return Vec::new();
        }
        let items = unsafe { std::slice::from_raw_parts(items, count as usize) };
        items
            .iter()
            .filter(|it| it.FmtValue.CStatus == 0 && !it.szName.is_null())
            .map(|it| {
                let name = unsafe {
                    let mut n = 0;
                    while *it.szName.add(n) != 0 {
                        n += 1;
                    }
                    String::from_utf16_lossy(std::slice::from_raw_parts(it.szName, n))
                };
                (name, unsafe { it.FmtValue.Anonymous.doubleValue })
            })
            .collect()
    }

    fn sample(&mut self) -> Result<GpuSample> {
        let primed = self.last.is_some_and(|t| t.elapsed() < STALE);
        pdh(unsafe { PdhCollectQueryData(self.query) }, "collect")?;
        self.last = Some(Instant::now());
        if !primed {
            bail!("GPU counters primed, load follows with the next poll");
        }
        let used = gpu_select::dedicated_used(&Self::values(self.memory));
        Ok(GpuSample {
            util_pct: gpu_select::utilization(&Self::values(self.engine)),
            mem_used_mb: used >> 20,
            mem_free_mb: gpu_select::free_mb(self.total_bytes, used),
        })
    }
}

impl GpuProbe for WinGpu {
    fn sample(&mut self) -> Result<Option<GpuSample>> {
        match self.backend() {
            Backend::Nvml(n) => {
                let dev = n.device_by_index(0)?;
                let util = dev.utilization_rates()?;
                let mem = dev.memory_info()?;
                Ok(Some(GpuSample { util_pct: util.gpu, mem_used_mb: mem.used >> 20, mem_free_mb: mem.free >> 20 }))
            }
            Backend::Pdh(p) => {
                if p.is_none() {
                    *p = Some(Pdh::open()?);
                }
                Ok(Some(p.as_mut().expect("opened above").sample()?))
            }
            Backend::Unknown => unreachable!("backend() decides"),
        }
    }

    fn info(&mut self) -> Option<GpuInfo> {
        match self.backend() {
            Backend::Nvml(n) => {
                let dev = n.device_by_index(0).ok()?;
                Some(GpuInfo {
                    name: dev.name().ok()?,
                    vram_total_mb: dev.memory_info().ok()?.total >> 20,
                    vendor: GpuVendor::Nvidia,
                })
            }
            Backend::Pdh(_) => registry_adapter().map(|(name, mem)| GpuInfo { vendor: GpuVendor::from_name(&name), name, vram_total_mb: mem >> 20 }),
            Backend::Unknown => None,
        }
    }

    fn release(&mut self) {
        // the performance counter query stays: its next sample needs the previous one
        if matches!(self.backend, Backend::Nvml(_)) {
            self.backend = Backend::Unknown;
        }
    }
}
