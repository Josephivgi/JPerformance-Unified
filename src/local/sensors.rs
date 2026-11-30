//! Hardware sensors Windows already exposes without administrator rights.
//!
//! CPU heat comes from the thermal-zone performance counters. They are ACPI thermal
//! zones rather than a per-core CPU sensor, so the page says what they are when no
//! closer sensor exists. GPU use comes from the vendor driver where one is available
//! (NVML for NVIDIA, matching OMEN Gaming Hub), with the Windows GPU-engine counters
//! as the fallback for other adapters.

use std::collections::HashMap;

#[cfg(windows)]
use windows_sys::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA, PdhAddEnglishCounterW, PdhCloseQuery,
    PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};

#[derive(Clone, Debug, serde::Serialize)]
pub struct GpuReading {
    /// Stable while Windows is running: the adapter LUID, or `nvml-N` when no adapter list is available.
    pub key: String,
    pub name: String,
    /// Percent of the GPU in use. Missing means this adapter exposes no counter.
    pub usage: Option<f64>,
    pub temp_c: Option<f64>,
    pub mem_used: u64,
    pub mem_total: u64,
    /// `nvml`, `pdh`, or both. Useful when comparing numbers with another monitor.
    pub source: String,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct HardwareReading {
    pub cpu_temp_c: Option<f64>,
    pub gpus: Vec<GpuReading>,
}

pub struct Sensors {
    #[cfg(windows)]
    pdh: Option<Pdh>,
    adapters: Vec<Adapter>,
    nvml: Option<nvml_wrapper::Nvml>,
}

impl Sensors {
    pub fn new() -> Sensors {
        Sensors {
            #[cfg(windows)]
            pdh: Pdh::new().ok(),
            adapters: video_adapters(),
            nvml: nvml_wrapper::Nvml::init().ok(),
        }
    }

    /// One line for the collector log, so a missing driver API is visible instead of silent.
    pub fn status(&self) -> String {
        #[cfg(windows)]
        let pdh = self.pdh.as_ref().map_or("off".to_string(), |p| {
            format!(
                "on (gpu {}, thermal {})",
                if p.gpu.is_some() { "on" } else { "off" },
                if p.thermal_high.is_some() || p.thermal.is_some() { "on" } else { "off" }
            )
        });
        #[cfg(not(windows))]
        let pdh = "off".to_string();
        format!("pdh {pdh}, adapters {}, nvml {}", self.adapters.len(), if self.nvml.is_some() { "on" } else { "off" })
    }

    pub fn read(&mut self) -> HardwareReading {
        #[cfg(windows)]
        let counters = self.pdh.as_mut().and_then(|p| p.read().ok()).unwrap_or_default();
        #[cfg(not(windows))]
        let counters = CounterData::default();

        let cpu_temp_c = counters.cpu_temp_c();
        let usage = counters.gpu_usage_by_adapter();
        let mut by_key: HashMap<String, GpuReading> = HashMap::new();

        for a in &self.adapters {
            if a.software {
                continue;
            }
            let u = usage.get(&a.key).copied();
            // An adapter with no GPU-engine instances is usually a virtual display adapter.
            // Keep it out unless the vendor API below says it is real.
            if u.is_none() && !a.name.to_ascii_lowercase().contains("nvidia") {
                continue;
            }
            by_key.insert(
                a.key.clone(),
                GpuReading {
                    key: a.key.clone(),
                    name: a.name.clone(),
                    usage: u,
                    temp_c: None,
                    mem_used: 0,
                    mem_total: a.dedicated_memory,
                    source: if u.is_some() { "pdh".into() } else { String::new() },
                },
            );
        }

        // NVIDIA exposes temperature, memory use and the same utilization measure OMEN
        // Gaming Hub uses. Those numbers replace the coarser Windows engine counters.
        if let Some(nvml) = &self.nvml {
            if let Ok(count) = nvml.device_count() {
                let mut nvidia_index = 0u32;
                for i in 0..count {
                    let Ok(d) = nvml.device_by_index(i) else { continue };
                    let name = d.name().unwrap_or_else(|_| format!("NVIDIA GPU {i}"));
                    let usage_nvml = d.utilization_rates().ok().map(|u| u.gpu as f64);
                    let temp = d.temperature(nvml_wrapper::enum_wrappers::device::TemperatureSensor::Gpu).ok().map(|t| t as f64);
                    let mem = d.memory_info().ok();
                    let norm = normalize_gpu_name(&name);
                    let key = self
                        .adapters
                        .iter()
                        .find(|a| normalize_gpu_name(&a.name) == norm)
                        .or_else(|| {
                            self.adapters.iter().filter(|a| a.name.to_ascii_lowercase().contains("nvidia") || a.vendor == 0x10de).nth(nvidia_index as usize)
                        })
                        .map(|a| a.key.clone())
                        .unwrap_or_else(|| format!("nvml-{i}"));
                    nvidia_index += 1;
                    let e = by_key.entry(key.clone()).or_insert_with(|| GpuReading {
                        key,
                        name: name.clone(),
                        usage: None,
                        temp_c: None,
                        mem_used: 0,
                        mem_total: 0,
                        source: String::new(),
                    });
                    e.name = name;
                    if let Some(u) = usage_nvml {
                        e.usage = Some(u);
                    }
                    e.temp_c = temp;
                    if let Some(m) = mem {
                        e.mem_used = m.used;
                        e.mem_total = m.total;
                    }
                    e.source = if e.source.is_empty() { "nvml".into() } else { format!("{},nvml", e.source) };
                }
            }
        }

        let mut gpus: Vec<_> = by_key.into_values().collect();
        // Dedicated memory first, then the busiest adapter. That puts the gaming GPU ahead of the integrated one.
        gpus.sort_by(|a, b| {
            b.mem_total
                .cmp(&a.mem_total)
                .then_with(|| b.usage.unwrap_or(0.0).total_cmp(&a.usage.unwrap_or(0.0)))
                .then_with(|| a.name.cmp(&b.name))
        });
        HardwareReading { cpu_temp_c, gpus }
    }
}

fn normalize_gpu_name(s: &str) -> String {
    s.to_ascii_lowercase().chars().filter(|c| c.is_ascii_alphanumeric()).collect()
}

struct Adapter {
    key: String,
    name: String,
    vendor: u32,
    dedicated_memory: u64,
    software: bool,
}

#[cfg(windows)]
fn video_adapters() -> Vec<Adapter> {
    use winapi::ctypes::c_void;
    use winapi::shared::dxgi::{CreateDXGIFactory1, DXGI_ADAPTER_DESC1, IID_IDXGIFactory1, IDXGIAdapter1, IDXGIFactory1};
    use winapi::um::unknwnbase::IUnknown;

    let mut out = Vec::new();
    unsafe {
        let mut factory: *mut IDXGIFactory1 = std::ptr::null_mut();
        if CreateDXGIFactory1(&IID_IDXGIFactory1, &mut factory as *mut _ as *mut *mut c_void) != 0 || factory.is_null() {
            return out;
        }
        for i in 0..64u32 {
            let mut adapter: *mut IDXGIAdapter1 = std::ptr::null_mut();
            if (*factory).EnumAdapters1(i, &mut adapter) != 0 || adapter.is_null() {
                break;
            }
            let mut desc: DXGI_ADAPTER_DESC1 = std::mem::zeroed();
            if (*adapter).GetDesc1(&mut desc) == 0 {
                let end = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
                let name = String::from_utf16_lossy(&desc.Description[..end]).trim().to_string();
                let high = desc.AdapterLuid.HighPart as u32;
                let low = desc.AdapterLuid.LowPart;
                out.push(Adapter {
                    key: format!("{high:08x}:{low:08x}"),
                    name,
                    vendor: desc.VendorId,
                    dedicated_memory: desc.DedicatedVideoMemory as u64,
                    software: desc.Flags & 2 != 0,
                });
            }
            (*(adapter as *mut IUnknown)).Release();
        }
        (*(factory as *mut IUnknown)).Release();
    }
    out
}

#[cfg(not(windows))]
fn video_adapters() -> Vec<Adapter> {
    Vec::new()
}

#[derive(Default)]
struct CounterData {
    gpu: Vec<(String, f64)>,
    thermal_high: Vec<f64>,
    thermal: Vec<f64>,
}

impl CounterData {
    fn cpu_temp_c(&self) -> Option<f64> {
        let raw = if !self.thermal_high.is_empty() {
            self.thermal_high.iter().copied().map(|v| v / 10.0 - 273.15).fold(f64::NEG_INFINITY, f64::max)
        } else if !self.thermal.is_empty() {
            self.thermal.iter().copied().map(|v| v - 273.15).fold(f64::NEG_INFINITY, f64::max)
        } else {
            return None;
        };
        (-40.0..=140.0).contains(&raw).then_some(raw)
    }

    /// Windows exposes GPU work per process and per engine. First add the processes
    /// sharing one engine, then take the busiest engine on the adapter, the way Task
    /// Manager does (adding different engines together would double-count work that
    /// is spread over copy, 3D, video and compute engines).
    fn gpu_usage_by_adapter(&self) -> HashMap<String, f64> {
        let mut engines: HashMap<(String, String), f64> = HashMap::new();
        for (instance, value) in &self.gpu {
            if let Some((adapter, engine)) = adapter_engine(instance) {
                *engines.entry((adapter, engine)).or_insert(0.0) += value;
            }
        }
        let mut out: HashMap<String, f64> = HashMap::new();
        for ((adapter, _), value) in engines {
            let e = out.entry(adapter).or_insert(0.0);
            *e = e.max(value.min(100.0));
        }
        out
    }
}

fn adapter_engine(instance: &str) -> Option<(String, String)> {
    let adapter = adapter_key(instance)?;
    let engine = instance.split("_eng_").nth(1)?.split('_').next()?;
    Some((adapter, engine.to_string()))
}

fn adapter_key(instance: &str) -> Option<String> {
    let s = instance.strip_prefix("pid_")?;
    let rest = s.strip_prefix(s.split_once("_luid_")?.0)?;
    let rest = rest.strip_prefix("_luid_0x")?;
    let high = &rest.get(..8)?;
    let rest = rest.get(8..)?.strip_prefix("_0x")?;
    let low = rest.get(..8)?;
    Some(format!("{}:{}", high.to_ascii_lowercase(), low.to_ascii_lowercase()))
}

#[cfg(windows)]
struct Pdh {
    query: PDH_HQUERY,
    gpu: Option<PDH_HCOUNTER>,
    thermal_high: Option<PDH_HCOUNTER>,
    thermal: Option<PDH_HCOUNTER>,
}

#[cfg(windows)]
impl Pdh {
    fn new() -> Result<Pdh, u32> {
        unsafe {
            let mut query: PDH_HQUERY = std::ptr::null_mut();
            let status = PdhOpenQueryW(std::ptr::null(), 0, &mut query);
            if status != 0 {
                return Err(status);
            }
            let mut p = Pdh { query, gpu: None, thermal_high: None, thermal: None };
            p.gpu = p.add_counter(r"\GPU Engine(*)\Utilization Percentage");
            p.thermal_high = p.add_counter(r"\Thermal Zone Information(*)\High Precision Temperature");
            p.thermal = p.add_counter(r"\Thermal Zone Information(*)\Temperature");
            // Rate counters need a starting point; the first read after this is meaningful.
            let _ = PdhCollectQueryData(p.query);
            Ok(p)
        }
    }

    unsafe fn add_counter(&self, path: &str) -> Option<PDH_HCOUNTER> {
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let mut counter: PDH_HCOUNTER = std::ptr::null_mut();
        let status = unsafe { PdhAddEnglishCounterW(self.query, wide.as_ptr(), 0, &mut counter) };
        (status == 0 && !counter.is_null()).then_some(counter)
    }

    fn read(&mut self) -> Result<CounterData, u32> {
        unsafe {
            let status = PdhCollectQueryData(self.query);
            if status != 0 {
                return Err(status);
            }
            Ok(CounterData {
                gpu: self.gpu.and_then(|c| self.counter_array(c)).unwrap_or_default(),
                thermal_high: self.thermal_high.and_then(|c| self.counter_array(c)).unwrap_or_default().into_iter().map(|(_, v)| v).collect(),
                thermal: self.thermal.and_then(|c| self.counter_array(c)).unwrap_or_default().into_iter().map(|(_, v)| v).collect(),
            })
        }
    }

    /// Values of a wildcard counter as (instance name, value).
    fn counter_array(&self, counter: PDH_HCOUNTER) -> Option<Vec<(String, f64)>> {
        unsafe {
            let mut size = 0u32;
            let mut count = 0u32;
            let first = PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut size, &mut count, std::ptr::null_mut());
            if first != PDH_MORE_DATA || size == 0 {
                return None;
            }
            // PDH packs the fixed-size items and their instance-name strings into one
            // byte buffer. Allocate the whole byte count (suitably aligned): sizing a
            // vector of items from `size / item_size` is a few bytes short and PDH
            // writes past it.
            let words = (size as usize).div_ceil(std::mem::size_of::<u64>());
            let mut storage = vec![0u64; words.max(1)];
            let mut got = 0u32;
            let status = PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_DOUBLE,
                &mut size,
                &mut got,
                storage.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W,
            );
            if status != 0 {
                return None;
            }
            let items = std::slice::from_raw_parts(storage.as_ptr() as *const PDH_FMT_COUNTERVALUE_ITEM_W, got as usize);
            let mut out = Vec::new();
            for item in items {
                if item.FmtValue.CStatus != 0 || item.szName.is_null() {
                    continue;
                }
                let mut len = 0usize;
                while *item.szName.add(len) != 0 {
                    len += 1;
                }
                let name = String::from_utf16_lossy(std::slice::from_raw_parts(item.szName, len));
                out.push((name, item.FmtValue.Anonymous.doubleValue));
            }
            Some(out)
        }
    }
}

#[cfg(windows)]
impl Drop for Pdh {
    fn drop(&mut self) {
        unsafe {
            let _ = PdhCloseQuery(self.query);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::adapter_key;

    #[test]
    fn reads_the_adapter_from_a_gpu_engine_instance() {
        assert_eq!(
            adapter_key("pid_1234_luid_0x00000000_0x000191a3_phys_0_eng_0_engtype_3d").as_deref(),
            Some("00000000:000191a3")
        );
    }

    #[test]
    fn gpu_use_adds_processes_on_an_engine_then_takes_the_busiest_engine() {
        let data = super::CounterData {
            gpu: vec![
                ("pid_1_luid_0x00000000_0x000191a3_phys_0_eng_0_engtype_3d".into(), 30.0),
                ("pid_2_luid_0x00000000_0x000191a3_phys_0_eng_0_engtype_3d".into(), 25.0),
                ("pid_1_luid_0x00000000_0x000191a3_phys_0_eng_1_engtype_copy".into(), 40.0),
            ],
            ..Default::default()
        };
        assert_eq!(data.gpu_usage_by_adapter().get("00000000:000191a3"), Some(&55.0));
    }
}
