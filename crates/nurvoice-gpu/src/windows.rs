//! GPU load on Windows: NVML from the NVIDIA driver (`nvml.dll`, loaded at
//! runtime), otherwise the performance counters Task Manager reads (PDH).
//! Counter names and how they are combined: `crate::gpu_select`.
//!
//! Both connect on first use, so an idle daemon never touches the driver.
//! PDH needs two collections for a rate; the query stays open and every
//! `sample` measures the time since the previous one. The queue uses its own
//! short interval so diagnostic requests cannot reset its baseline.

use std::ptr::null_mut;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use nurvoice_base::ports::{GpuInfo, GpuProbe, GpuReading, GpuSample, GpuVendor};
use nvml_wrapper::Nvml;
use windows_sys::Win32::System::Performance::{
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_NO_INSTANCE, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE,
    PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA, PDH_NO_DATA, PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
    PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};

use crate::gpu_select;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1};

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
    queue: Option<Pdh>,
}

impl Default for WinGpu {
    fn default() -> Self {
        Self {
            backend: Backend::Unknown,
            queue: None,
        }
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
    let n = unsafe {
        windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32)
    } as usize;
    (n > 0 && n < buf.len()).then(|| std::ffi::OsString::from_wide(&buf[..n]).into())
}

/// NVML from the file the NVIDIA driver installs, by its full path. Loaded
/// by its bare name, Windows would look for `nvml.dll` in the working
/// directory and every folder of PATH on a machine without that driver, and
/// load whatever someone put there into the service.
fn nvml() -> Result<Nvml, String> {
    let dll = system_dir()
        .map(|d| d.join("nvml.dll"))
        .filter(|p| p.is_file())
        .ok_or("no nvml.dll in the system folder")?;
    Nvml::builder()
        .lib_path(dll.as_os_str())
        .init()
        .map_err(|e| e.to_string())
}

fn adapter(nvidia: Option<&str>) -> Option<gpu_select::Adapter> {
    // SAFETY: the windows crate owns the factory and adapter COM references;
    // the descriptions are copied out before releasing them on this thread.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    let mut list = Vec::new();
    for index in 0.. {
        let Ok(device) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        let Ok(d) = (unsafe { device.GetDesc1() }) else {
            continue;
        };
        if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let name = String::from_utf16_lossy(&d.Description);
        list.push(gpu_select::Adapter {
            name: name.trim_end_matches('\0').into(),
            luid: format!("luid_0x{:08X}_0x{:08X}", d.AdapterLuid.HighPart, d.AdapterLuid.LowPart),
            total_bytes: d.DedicatedVideoMemory as u64,
        });
    }
    gpu_select::pick_adapter(list, nvidia)
}

struct Pdh {
    query: PDH_HQUERY,
    engine: PDH_HCOUNTER,
    memory: PDH_HCOUNTER,
    last: Option<Instant>,
    adapter: gpu_select::Adapter,
    /// Open a new query for the next queue.
    failed: bool,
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
    if rc == 0 {
        Ok(())
    } else {
        Err(anyhow!("{what}: PDH error 0x{rc:08x}"))
    }
}

impl Pdh {
    fn open(nvidia: Option<&str>) -> Result<Self> {
        let adapter = adapter(nvidia).ok_or_else(|| anyhow!("no matching DXGI adapter"))?;
        let mut query: PDH_HQUERY = null_mut();
        pdh(unsafe { PdhOpenQueryW(std::ptr::null(), 0, &mut query) }, "open query")?;
        let mut this = Self {
            query,
            engine: null_mut(),
            memory: null_mut(),
            last: None,
            adapter,
            failed: false,
        };
        // English names: the localized ones differ on a German Windows
        let (e, m) = (wide(ENGINE), wide(MEMORY));
        pdh(
            unsafe { PdhAddEnglishCounterW(query, e.as_ptr(), 0, &mut this.engine) },
            "GPU Engine counter",
        )?;
        pdh(
            unsafe { PdhAddEnglishCounterW(query, m.as_ptr(), 0, &mut this.memory) },
            "GPU Adapter Memory counter",
        )?;
        Ok(this)
    }

    /// `(instance, value)` of every instance of a wildcard counter. No
    /// instances (no process uses the GPU) gives an empty list.
    fn values(counter: PDH_HCOUNTER) -> Result<Vec<(String, f64)>> {
        let (mut bytes, mut count) = (0u32, 0u32);
        let rc = unsafe { PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut bytes, &mut count, null_mut()) };
        if matches!(rc, PDH_NO_DATA | PDH_CSTATUS_NO_INSTANCE) || (rc == 0 && bytes == 0) {
            return Ok(Vec::new());
        }
        if rc != PDH_MORE_DATA || bytes == 0 {
            bail!("counter size: PDH error 0x{rc:08x}");
        }
        // u64 keeps the items aligned
        let mut buf = vec![0u64; (bytes as usize).div_ceil(8)];
        let items = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
        pdh(
            unsafe { PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut bytes, &mut count, items) },
            "counter values",
        )?;
        let items = unsafe { std::slice::from_raw_parts(items, count as usize) };
        Ok(items
            .iter()
            .filter(|it| {
                matches!(it.FmtValue.CStatus, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA) && !it.szName.is_null()
            })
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
            .collect())
    }

    fn sample(&mut self) -> Result<GpuReading> {
        pdh(unsafe { PdhCollectQueryData(self.query) }, "collect")?;
        let now = Instant::now();
        let Some(last) = self.last.replace(now) else {
            return Ok(GpuReading::Priming);
        };
        let interval = now.duration_since(last);
        if interval >= STALE {
            return Ok(GpuReading::Stale);
        }
        let total = self.adapter.total_bytes;
        let used = match self.adapter.dedicated_used(&Self::values(self.memory)?) {
            Some(used) => used,
            None if total == 0 => 0,
            None => bail!("no memory counter for the selected GPU"),
        };
        let sample = GpuSample {
            util_pct: self.adapter.utilization(&Self::values(self.engine)?),
            mem_used_mb: used >> 20,
            mem_free_mb: gpu_select::free_mb(total, used),
        };
        Ok(GpuReading::Counter(sample, interval))
    }
}

impl GpuProbe for WinGpu {
    fn sample(&mut self) -> Result<Option<GpuSample>> {
        match self.backend() {
            Backend::Nvml(n) => {
                let dev = n.device_by_index(0)?;
                let util = dev.utilization_rates()?;
                let mem = dev.memory_info()?;
                Ok(Some(GpuSample {
                    util_pct: util.gpu,
                    mem_used_mb: mem.used >> 20,
                    mem_free_mb: mem.free >> 20,
                }))
            }
            Backend::Pdh(p) => {
                if p.is_none() {
                    *p = Some(Pdh::open(None)?);
                }
                match p.as_mut().expect("opened above").sample()? {
                    GpuReading::Counter(s, _) => Ok(Some(s)),
                    _ => bail!("GPU counters primed, load follows with the next poll"),
                }
            }
            Backend::Unknown => unreachable!("backend() decides"),
        }
    }

    fn queue_sample(&mut self) -> Result<GpuReading> {
        if self.queue.is_none() {
            let name = match self.backend() {
                Backend::Nvml(n) => Some(n.device_by_index(0)?.name()?),
                _ => None,
            };
            self.queue = Pdh::open(name.as_deref()).ok();
        }
        if let Some(p) = &mut self.queue {
            if p.last.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
                return Ok(GpuReading::Priming);
            }
            match p.sample() {
                Ok(reading) => return Ok(reading),
                Err(e) => {
                    log::warn!("GPU counters: {e}");
                    p.failed = true;
                }
            }
        }
        Ok(self.sample()?.map_or(GpuReading::Unmetered, GpuReading::Current))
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
            Backend::Pdh(_) => adapter(None).map(|a| GpuInfo {
                vendor: GpuVendor::from_name(&a.name),
                name: a.name,
                vram_total_mb: a.total_bytes >> 20,
            }),
            Backend::Unknown => None,
        }
    }

    fn release(&mut self) {
        // The performance counter queries stay. They measure nothing until the
        // next sample, which covers the time since the previous one.
        self.queue.take_if(|p| p.failed);
        if matches!(self.backend, Backend::Nvml(_)) {
            self.backend = Backend::Unknown;
        }
    }
}
