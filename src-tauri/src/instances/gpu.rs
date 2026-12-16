// English counter names work on any Windows language. Utilization is a rate: it has values from the second collection on.
// On Linux the adapter is read from DRM sysfs and `lspci`; per-process GPU counters aren't available.

use std::collections::HashMap;
use std::time::Duration;

fn pid_of(instance: &str) -> Option<u32> {
    instance.strip_prefix("pid_")?.split('_').next()?.parse().ok()
}

fn luid_of(instance: &str) -> Option<u64> {
    let mut parts = instance.split_once("luid_")?.1.split('_');
    let mut half = || u32::from_str_radix(parts.next()?.strip_prefix("0x")?, 16).ok();
    let (high, low) = (half()?, half()?);
    Some(u64::from(high) << 32 | u64::from(low))
}

fn by_pid<'a>(items: impl Iterator<Item = (&'a str, f64)>) -> HashMap<u32, f64> {
    let mut out = HashMap::new();
    for (name, value) in items {
        if let Some(pid) = pid_of(name) {
            *out.entry(pid).or_insert(0.0) += value;
        }
    }
    out
}

// Task Manager's rule as Microsoft states it: the busiest engine of any type. An engine can be listed
// more than once under one name: those add up first.
fn busiest_engine<'a>(items: impl Iterator<Item = (&'a str, f64)>) -> HashMap<u32, f64> {
    let mut engines = HashMap::new();
    for (name, value) in items {
        *engines.entry(name).or_insert(0.0) += value;
    }
    let mut out = HashMap::new();
    for (name, value) in engines {
        if let Some(pid) = pid_of(name) {
            let busiest: &mut f64 = out.entry(pid).or_insert(0.0);
            *busiest = busiest.max(value);
        }
    }
    out
}

/// One adapter's use: `pct` is its busiest engine summed over every process, as Task Manager shows it; `by_pid` is each process's busiest engine on it.
#[derive(Debug, Default, PartialEq)]
pub struct AdapterUse {
    pub pct: f64,
    pub by_pid: HashMap<u32, f64>,
}

fn by_adapter<'a>(items: impl Iterator<Item = (&'a str, f64)>) -> HashMap<u64, AdapterUse> {
    let mut engines = HashMap::new();
    for (name, value) in items {
        *engines.entry(name).or_insert(0.0) += value;
    }
    let mut totals: HashMap<&str, f64> = HashMap::new();
    let mut out: HashMap<u64, AdapterUse> = HashMap::new();
    for (name, value) in engines {
        let (Some(pid), Some(luid), Some(at)) = (pid_of(name), luid_of(name), name.find("luid_")) else { continue };
        *totals.entry(&name[at..]).or_insert(0.0) += value;
        let busiest = out.entry(luid).or_default().by_pid.entry(pid).or_insert(0.0);
        *busiest = busiest.max(value);
    }
    for (engine, total) in totals {
        if let Some(a) = luid_of(engine).and_then(|l| out.get_mut(&l)) {
            a.pct = a.pct.max(total.min(100.0));
        }
    }
    out
}

/// GPU use from one collection. `adapters` is keyed by adapter LUID; `collect` is how long the collection itself took.
#[derive(Debug, Default)]
pub struct Usage {
    pub pct: Option<HashMap<u32, f64>>,
    pub mem_mb: Option<HashMap<u32, f64>>,
    pub adapters: Option<HashMap<u64, AdapterUse>>,
    pub collect: Duration,
}

#[cfg(windows)]
mod win {
use std::time::Instant;

use windows::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA, PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
    PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};
use windows::core::{PCWSTR, w};

use super::{Usage, busiest_engine, by_adapter, by_pid};
use crate::model::GpuAdapter;

const OK: u32 = 0;
const MB: f64 = 1024.0 * 1024.0;

pub(super) fn luid_key(l: windows::Win32::Foundation::LUID) -> u64 {
    u64::from(l.HighPart.cast_unsigned()) << 32 | u64::from(l.LowPart)
}

pub struct Gpu {
    query: PDH_HQUERY,
    engine: PDH_HCOUNTER,
    memory: PDH_HCOUNTER,
}

// SAFETY: PDH handles aren't tied to a thread; `Sampler` keeps this behind a mutex.
unsafe impl Send for Gpu {}

impl Drop for Gpu {
    fn drop(&mut self) {
        // SAFETY: the query is ours; closing it closes its counters.
        unsafe { PdhCloseQuery(self.query) };
    }
}

impl Gpu {
    pub fn open() -> Option<Gpu> {
        let (mut query, mut engine, mut memory) = (PDH_HQUERY::default(), PDH_HCOUNTER::default(), PDH_HCOUNTER::default());
        // SAFETY: the out-pointers are locals; the paths are NUL-terminated literals.
        let status = unsafe {
            let mut s = PdhOpenQueryW(PCWSTR::null(), 0, &mut query);
            if s == OK {
                s = PdhAddEnglishCounterW(query, w!(r"\GPU Engine(*)\Utilization Percentage"), 0, &mut engine);
            }
            if s == OK {
                s = PdhAddEnglishCounterW(query, w!(r"\GPU Process Memory(*)\Dedicated Usage"), 0, &mut memory);
            }
            s
        };
        if status != OK {
            log::info!("GPU use per client isn't available here (PDH {status:#x})");
            if !query.is_invalid() {
                // SAFETY: opened above.
                unsafe { PdhCloseQuery(query) };
            }
            return None;
        }
        Some(Gpu { query, engine, memory })
    }

    pub fn read(&self) -> Usage {
        let began = Instant::now();
        // SAFETY: the query is ours and open.
        let collected = unsafe { PdhCollectQueryData(self.query) };
        let collect = began.elapsed();
        if collected != OK {
            log::debug!("GPU counters not collected (PDH {collected:#x})");
            return Usage { collect, ..Usage::default() };
        }
        let (pct, adapters) = values(self.engine, |items| {
            let items: Vec<(&str, f64)> = items.collect();
            (busiest_engine(items.iter().copied()), by_adapter(items.into_iter()))
        })
        .unzip();
        Usage { pct, mem_mb: values(self.memory, |items| by_pid(items.map(|(n, v)| (n, v / MB)))), adapters, collect }
    }
}

pub fn adapter() -> Option<(String, f64)> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    // SAFETY: plain COM calls on interfaces this function owns; the loop ends at the first index Windows refuses.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().inspect_err(|e| log::debug!("no DXGI factory: {e}")).ok()?;
        (0..)
            .map_while(|i| factory.EnumAdapters1(i).ok())
            .filter_map(|a| a.GetDesc1().ok())
            .filter(is_hardware)
            .max_by_key(|d| d.DedicatedVideoMemory)
            .map(|d| (name_of(&d), d.DedicatedVideoMemory as f64 / MB))
    }
}

fn is_hardware(d: &windows::Win32::Graphics::Dxgi::DXGI_ADAPTER_DESC1) -> bool {
    d.Flags & windows::Win32::Graphics::Dxgi::DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0
}

fn name_of(d: &windows::Win32::Graphics::Dxgi::DXGI_ADAPTER_DESC1) -> String {
    let len = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
    String::from_utf16_lossy(&d.Description[..len]).trim().to_owned()
}

/// The power-saving and the high-performance GPU, when Windows has two to choose from.
pub fn pair() -> Option<&'static [GpuAdapter; 2]> {
    static PAIR: std::sync::OnceLock<Option<[GpuAdapter; 2]>> = std::sync::OnceLock::new();
    PAIR.get_or_init(|| {
        let pair = find_pair();
        log::info!("GPUs to choose from: {pair:?}");
        pair
    })
    .as_ref()
}

fn find_pair() -> Option<[GpuAdapter; 2]> {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_GPU_PREFERENCE, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE, DXGI_GPU_PREFERENCE_MINIMUM_POWER, IDXGIAdapter1, IDXGIFactory6,
    };
    // SAFETY: plain COM calls on interfaces this function owns; each loop ends at the first index Windows refuses.
    unsafe {
        let factory: IDXGIFactory6 = CreateDXGIFactory1().inspect_err(|e| log::debug!("no DXGI 1.6 factory: {e}")).ok()?;
        let first = |pref: DXGI_GPU_PREFERENCE| {
            (0..).map_while(|i| factory.EnumAdapterByGpuPreference::<IDXGIAdapter1>(i, pref).ok()).filter_map(|a| a.GetDesc1().ok()).find(is_hardware)
        };
        let (low, high) = (first(DXGI_GPU_PREFERENCE_MINIMUM_POWER)?, first(DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE)?);
        (low.AdapterLuid != high.AdapterLuid).then(|| {
            [
                GpuAdapter { name: name_of(&low), kind: crate::model::Gpu::PowerSaving, luid: luid_key(low.AdapterLuid) },
                GpuAdapter { name: name_of(&high), kind: crate::model::Gpu::HighPerformance, luid: luid_key(high.AdapterLuid) },
            ]
        })
    }
}

fn values<T>(counter: PDH_HCOUNTER, f: impl FnOnce(&mut dyn Iterator<Item = (&str, f64)>) -> T) -> Option<T> {
    let (mut bytes, mut count) = (0u32, 0u32);
    // SAFETY: asks for the size only: no buffer is passed.
    let asked = unsafe { PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut bytes, &mut count, None) };
    if asked != PDH_MORE_DATA {
        log::debug!("GPU counter has no values yet (PDH {asked:#x})");
        return None;
    }
    // u64s: the buffer holds items with pointers and doubles, then their names.
    let mut buf = vec![0u64; (bytes as usize).div_ceil(8)];
    let items = buf.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
    // SAFETY: `buf` has the `bytes` the call asked for and is aligned for its items.
    let got = unsafe { PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut bytes, &mut count, Some(items)) };
    if got != OK {
        log::debug!("GPU counter not read (PDH {got:#x})");
        return None;
    }
    // SAFETY: the call wrote `count` items into `buf`; their name pointers stay inside it.
    let named: Vec<(String, f64)> = unsafe {
        std::slice::from_raw_parts(items, count as usize)
            .iter()
            .filter(|i| i.FmtValue.CStatus <= 1)
            .filter_map(|i| Some((i.szName.to_string().ok()?, i.FmtValue.Anonymous.doubleValue)))
            .collect()
    };
    // Empty is a first read with nothing to compare yet, not every process using 0.
    if named.is_empty() {
        return None;
    }
    Some(f(&mut named.iter().map(|(n, v)| (n.as_str(), *v))))
}
}

#[cfg(windows)]
pub use win::{Gpu, adapter, pair};

#[cfg(not(windows))]
#[allow(dead_code, clippy::unnecessary_wraps)]
mod linux {
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use super::Usage;
    use crate::model::GpuAdapter;

    const MB: f64 = 1024.0 * 1024.0;

    pub struct Gpu;

    impl Gpu {
        pub fn open() -> Option<Gpu> {
            log::debug!("GPU use per client isn't available on Linux (no per-process counters)");
            None
        }

        pub fn read(&self) -> Usage {
            Usage { collect: Duration::ZERO, ..Usage::default() }
        }
    }

    fn read_hex(path: &Path) -> Option<u32> {
        let raw = std::fs::read_to_string(path).ok()?;
        let text = raw.trim();
        let text = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")).unwrap_or(text);
        u32::from_str_radix(text, 16).ok()
    }

    fn read_num(path: &Path) -> Option<u64> {
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    }

    fn lspci_gpus() -> Vec<(String, String)> {
        let Ok(out) = Command::new("lspci").arg("-D").stdin(Stdio::null()).stderr(Stdio::null()).output() else {
            return Vec::new();
        };
        if !out.status.success() {
            return Vec::new();
        }
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| {
                let (bdf, rest) = line.split_once(' ')?;
                if !(rest.contains("VGA compatible controller") || rest.contains("3D controller") || rest.contains("Display controller")) {
                    return None;
                }
                let (_class, name) = rest.split_once(':')?;
                let name = name.split(" (rev ").next().unwrap_or(name).trim();
                (!name.is_empty()).then(|| (bdf.to_ascii_lowercase(), name.to_owned()))
            })
            .collect()
    }

    fn vendor_name(vendor: u32, device: u32) -> String {
        match vendor {
            0x8086 => "Intel Graphics".to_owned(),
            0x1002 => "AMD Radeon Graphics".to_owned(),
            0x10de => "NVIDIA Graphics".to_owned(),
            0x1af4 => "Virtio GPU".to_owned(),
            _ => format!("GPU {vendor:04x}:{device:04x}"),
        }
    }

    pub fn adapter() -> Option<(String, f64)> {
        let names = lspci_gpus();
        let mut cards: Vec<std::path::PathBuf> = std::fs::read_dir("/sys/class/drm")
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    n.strip_prefix("card").is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
                })
            })
            .collect();
        cards.sort();
        let mut best: Option<(String, f64)> = None;
        for card in cards {
            let device = card.join("device");
            let vendor = read_hex(&device.join("vendor")).unwrap_or(0);
            let dev = read_hex(&device.join("device")).unwrap_or(0);
            if vendor == 0 && dev == 0 {
                continue;
            }
            let bdf = std::fs::canonicalize(&device)
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()))
                .unwrap_or_default();
            let name = names
                .iter()
                .find(|entry| entry.0.as_str() == bdf.as_str())
                .map(|(_, n)| n.clone())
                .unwrap_or_else(|| vendor_name(vendor, dev));
            let vram_mb = read_num(&device.join("mem_info_vram_total")).unwrap_or(0) as f64 / MB;
            if best.as_ref().is_none_or(|(_, b)| vram_mb > *b) {
                best = Some((name, vram_mb));
            }
        }
        if best.is_none() {
            best = names.into_iter().next().map(|(_, name)| (name, 0.0));
        }
        best
    }

    pub fn pair() -> Option<&'static [GpuAdapter; 2]> {
        None
    }
}

#[cfg(not(windows))]
pub use linux::{Gpu, adapter, pair};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_a_process_over_its_instances() {
        let items = [
            ("pid_10_luid_0x0_0x1_phys_0", 5.0),
            ("pid_10_luid_0x0_0x2_phys_0", 2.0),
            ("pid_11_luid_0x0_0x1_phys_0", 1.0),
            ("not_a_process", 9.0),
        ];
        let m = by_pid(items.into_iter());
        assert_eq!(m.get(&10), Some(&7.0));
        assert_eq!(m.get(&11), Some(&1.0));
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn a_process_is_as_busy_as_its_busiest_engine() {
        let items = [
            ("pid_10_luid_0x0_0x1_phys_0_eng_0_engtype_3D", 30.0),
            ("pid_10_luid_0x0_0x1_phys_0_eng_0_engtype_3D", 15.0),
            ("pid_10_luid_0x0_0x1_phys_0_eng_1_engtype_3D", 40.0),
            ("pid_10_luid_0x0_0x1_phys_0_eng_2_engtype_Copy", 10.0),
            ("pid_11_luid_0x0_0x1_phys_0_eng_3_engtype_VideoDecode", 60.0),
            ("pid_11_luid_0x0_0x1_phys_0_eng_0_engtype_3D", 5.0),
            ("not_a_process", 99.0),
        ];
        let m = busiest_engine(items.into_iter());
        assert_eq!(m.get(&10), Some(&45.0), "a repeated engine adds up; engines don't");
        assert_eq!(m.get(&11), Some(&60.0), "any engine type counts");
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn splits_use_per_adapter_by_the_luid_in_the_name() {
        let items = [
            ("pid_10_luid_0x00000000_0x0000D1E5_phys_0_eng_0_engtype_3D", 30.0),
            ("pid_10_luid_0x00000000_0x0000D1E5_phys_0_eng_0_engtype_3D", 15.0),
            ("pid_10_luid_0x00000000_0x0000D1E5_phys_0_eng_2_engtype_Copy", 10.0),
            ("pid_11_luid_0x00000000_0x0000D1E5_phys_0_eng_0_engtype_3D", 20.0),
            ("pid_11_luid_0x00000001_0x0000A0B2_phys_0_eng_0_engtype_3D", 70.0),
            ("pid_12_luid_0x00000001_0x0000A0B2_phys_0_eng_0_engtype_3D", 50.0),
            ("pid_12_luid_0x00000001_0x0000A0B2_phys_0_eng_5_engtype_VideoDecode", 8.0),
            ("pid_13_luid_0xZZ_0x1_phys_0_eng_0_engtype_3D", 9.0),
            ("not_a_process", 99.0),
        ];
        let m = by_adapter(items.into_iter());
        let (igpu, dgpu) = (0xD1E5, 1 << 32 | 0xA0B2);
        assert_eq!(m.len(), 2, "{m:?}");
        assert_eq!(m[&igpu].by_pid, HashMap::from([(10, 45.0), (11, 20.0)]));
        assert_eq!(m[&igpu].pct, 65.0, "the busiest engine summed over processes");
        assert_eq!(m[&dgpu].by_pid, HashMap::from([(11, 70.0), (12, 50.0)]));
        assert_eq!(m[&dgpu].pct, 100.0, "a total stops at 100");
    }

    #[test]
    fn reads_the_luid_both_halves() {
        assert_eq!(luid_of("pid_1_luid_0x00000002_0x0001F00D_phys_0"), Some(2 << 32 | 0x1F00D));
        assert_eq!(luid_of("luid_0x0_0xff_phys_0_eng_0"), Some(0xFF));
        assert_eq!(luid_of("pid_1_phys_0"), None);
        assert_eq!(luid_of("pid_1_luid_0x1"), None);
        #[cfg(windows)]
        {
            let l = windows::Win32::Foundation::LUID { LowPart: 0x1F00D, HighPart: 2 };
            assert_eq!(super::win::luid_key(l), luid_of("luid_0x00000002_0x0001F00D").unwrap(), "DXGI and PDH name an adapter alike");
        }
    }

    #[test]
    #[ignore]
    fn finds_the_real_adapter() {
        let (name, vram) = adapter().expect("an adapter");
        println!("GPU {name}: {vram:.0} MB");
        assert!(!name.is_empty());
    }

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn reads_real_counters() {
        let g = Gpu::open().expect("counters");
        g.read();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let u = g.read();
        let mem = u.mem_mb.expect("memory values");
        let pct = u.pct.expect("engine values");
        println!("GPU processes: {} with memory, {} with engine use", mem.len(), pct.len());
        for (pid, mb) in mem.iter().take(5) {
            println!("GPUMEM pid {pid}: {mb:.0} MB, busiest engine {:.1}%", pct.get(pid).copied().unwrap_or(0.0));
        }
        assert!(!mem.is_empty());
        let adapters = u.adapters.expect("adapter values");
        println!("PDH collect {:?}, adapters {:?}", u.collect, adapters.iter().map(|(luid, a)| (format!("{luid:#x}"), a.pct, a.by_pid.len())).collect::<Vec<_>>());
        assert!(!adapters.is_empty());
    }
}
