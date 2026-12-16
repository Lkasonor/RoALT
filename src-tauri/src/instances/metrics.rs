use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
use windows::Win32::Foundation::{FILETIME, HANDLE};
#[cfg(windows)]
use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX, PROCESS_MEMORY_COUNTERS_EX2};
#[cfg(windows)]
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
#[cfg(windows)]
use windows::Win32::System::Threading::{
    GetProcessIoCounters, GetProcessTimes, GetSystemTimes, IO_COUNTERS, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

use super::gpu::{Gpu, Usage};
#[cfg(windows)]
use super::process::{open, started};
use super::process::{descendants, start_time};
use crate::model::{CheckLevel, ClientMetrics, Limits, OwnUsage, SystemUsage};

const CACHE: Duration = Duration::from_millis(1900);
const MB: f64 = 1024.0 * 1024.0;
const GPU_CACHE: Duration = Duration::from_secs(10);

fn ttl(read: Duration) -> Duration {
    CACHE.max(read * 3)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reading {
    pub cpu: u64,
    pub memory: u64,
    pub working_set: u64,
    pub private: u64,
    pub read: u64,
    pub write: u64,
}

struct Last {
    at: Instant,
    t0: u64,
    r: Reading,
}

type SystemSample = (Instant, SystemUsage, (u64, u64));
type OwnSample = (Instant, HashMap<(u32, u64), u64>, OwnUsage);

pub struct Sampler {
    last: Mutex<HashMap<String, Last>>,
    cache: Mutex<Option<(Instant, Vec<ClientMetrics>)>>,
    gpu: Mutex<Option<Option<Gpu>>>,
    gpu_read: Mutex<Option<(Instant, Arc<Usage>)>>,
    system: Mutex<Option<SystemSample>>,
    own: Mutex<Option<OwnSample>>,
}

impl Sampler {
    pub fn new() -> Sampler {
        Sampler { last: Mutex::new(HashMap::new()), cache: Mutex::new(None), gpu: Mutex::new(None), gpu_read: Mutex::new(None), system: Mutex::new(None), own: Mutex::new(None) }
    }

    pub fn system(&self) -> Option<SystemUsage> {
        let mut last = self.system.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, usage, _)) = last.as_ref()
            && at.elapsed() < CACHE
        {
            return Some(*usage);
        }
        let times = cpu_times()?;
        let (used, total) = memory()?;
        let usage = SystemUsage { cpu_pct: last.as_ref().and_then(|(_, _, before)| busy_pct(*before, times)), mem_used_mb: used as f64 / MB, mem_total_mb: total as f64 / MB };
        *last = Some((Instant::now(), usage, times));
        Some(usage)
    }

    pub fn own(&self) -> OwnUsage {
        let mut own = self.own.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, _, usage)) = own.as_ref()
            && at.elapsed() < CACHE
        {
            return *usage;
        }
        let root = std::process::id();
        let procs = start_time(root).map(|t0| (root, t0)).into_iter().chain(descendants(root).into_iter().map(|p| (p.pid, p.start_time)));
        let readings: HashMap<(u32, u64), Reading> = procs.filter_map(|(pid, t0)| Some(((pid, t0), read(pid, t0)?))).collect();
        let now = Instant::now();
        let cpu_pct = own.as_ref().and_then(|(at, before, _)| {
            let secs = now.duration_since(*at).as_secs_f64();
            let ticks: u64 = readings.iter().filter_map(|(k, r)| Some(r.cpu.saturating_sub(*before.get(k)?))).sum();
            (secs > 0.0).then(|| (ticks as f64 / 1e7 / secs / cores() * 100.0).min(100.0))
        });
        let usage = OwnUsage {
            cpu_pct,
            memory_mb: readings.values().map(|r| r.memory as f64).sum::<f64>() / MB,
            private_mb: readings.values().map(|r| r.private as f64).sum::<f64>() / MB,
            processes: readings.len() as u32,
        };
        *own = Some((now, readings.into_iter().map(|(k, r)| (k, r.cpu)).collect(), usage));
        usage
    }

    pub fn sample(&self, clients: &[(String, u32, u64, Limits)]) -> Vec<ClientMetrics> {
        if clients.is_empty() {
            return Vec::new();
        }
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((until, m)) = cache.as_ref()
            && Instant::now() < *until
            && m.len() == clients.len()
            && m.iter().zip(clients).all(|(m, c)| m.instance_id == c.0 && m.pid == c.1)
        {
            return m.clone();
        }
        let cores = cores();
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        last.retain(|id, _| clients.iter().any(|c| c.0 == *id));
        let began = Instant::now();
        let known = |u: &Usage| u.pct.as_ref().is_some_and(|m| clients.iter().all(|c| m.contains_key(&c.1)));
        let usage = self.gpu_usage(|u| if known(u) { GPU_CACHE } else { CACHE });
        let now = Instant::now();
        // A process using nothing has no counter instance.
        let of = |m: &Option<HashMap<u32, f64>>, pid: u32| m.as_ref().map(|m| m.get(&pid).copied().unwrap_or(0.0));
        let mut out = Vec::new();
        for (id, pid, t0, _) in clients {
            let Some(r) = read(*pid, *t0) else { continue };
            let fps = super::frames::stats(*pid);
            let prev = last.get(id).filter(|l| l.t0 == *t0);
            let secs = prev.map(|l| now.duration_since(l.at).as_secs_f64()).filter(|&s| s > 0.0);
            let rate = |f: fn(&Reading) -> u64| prev.zip(secs).map(|(l, s)| f(&r).saturating_sub(f(&l.r)) as f64 / s);
            out.push(ClientMetrics {
                instance_id: id.clone(),
                pid: *pid,
                // 100 ns ticks per second of one core: 1e7.
                cpu_pct: rate(|r| r.cpu).map(|t| (t / 1e7 / cores * 100.0).min(100.0)),
                memory_mb: r.memory as f64 / MB,
                private_mb: r.private as f64 / MB,
                read_bps: rate(|r| r.read),
                write_bps: rate(|r| r.write),
                gpu_pct: of(&usage.pct, *pid).map(|p| p.min(100.0)),
                gpu_mem_mb: of(&usage.mem_mb, *pid),
                fps: fps.map(|f| f.avg),
                fps_low: fps.map(|f| f.low),
                frame_why: None,
            });
            last.insert(id.clone(), Last { at: now, t0: *t0, r });
        }
        let read = began.elapsed();
        log::debug!("metrics: {} clients read in {read:?}", clients.len());
        *cache = Some((began + ttl(read), out.clone()));
        out
    }

    /// GPU use from the one shared query, collected again when the last collection is `max_age` old or older.
    pub fn gpu_fresh(&self, max_age: Duration) -> Arc<Usage> {
        self.gpu_usage(|_| max_age)
    }

    fn gpu_usage(&self, max_age: impl Fn(&Usage) -> Duration) -> Arc<Usage> {
        let mut gpu = self.gpu.lock().unwrap_or_else(|e| e.into_inner());
        let gpu = gpu.get_or_insert_with(Gpu::open);
        let mut read = self.gpu_read.lock().unwrap_or_else(|e| e.into_inner());
        match read.as_ref() {
            Some((at, usage)) if at.elapsed() < max_age(usage) => usage.clone(),
            _ => {
                let usage = Arc::new(gpu.as_ref().map(Gpu::read).unwrap_or_default());
                *read = Some((Instant::now(), usage.clone()));
                usage
            }
        }
    }
}

impl Default for Sampler {
    fn default() -> Self {
        Self::new()
    }
}

fn cores() -> f64 {
    std::thread::available_parallelism()
        .inspect_err(|e| log::debug!("metrics: core count unknown, using 1: {e}"))
        .map_or(1, |n| n.get()) as f64
}

#[cfg(windows)]
fn cpu_times() -> Option<(u64, u64)> {
    let (mut idle, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
    // SAFETY: three local FILETIMEs to write to.
    unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }
        .inspect_err(|e| log::debug!("metrics: system times unreadable: {e}"))
        .ok()?;
    Some((ticks(idle), ticks(kernel) + ticks(user)))
}

#[cfg(not(windows))]
fn cpu_times() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/stat").inspect_err(|e| log::debug!("metrics: /proc/stat unreadable: {e}")).ok()?;
    let line = text.lines().find(|line| line.starts_with("cpu "))?;
    let values: Vec<u64> = line.split_whitespace().skip(1).filter_map(|v| v.parse().ok()).collect();
    if values.len() < 4 {
        return None;
    }
    let idle = values[3] + values.get(4).copied().unwrap_or(0);
    let total: u64 = values.iter().take(8).sum();
    Some((idle, total))
}

#[cfg(windows)]
fn memory_status() -> Option<MEMORYSTATUSEX> {
    let mut m = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: a local MEMORYSTATUSEX whose dwLength says its size.
    unsafe { GlobalMemoryStatusEx(&mut m) }
        .inspect_err(|e| log::debug!("metrics: memory status unreadable: {e}"))
        .ok()?;
    Some(m)
}

#[cfg(windows)]
pub(crate) fn memory() -> Option<(u64, u64)> {
    let m = memory_status()?;
    Some((m.ullTotalPhys.saturating_sub(m.ullAvailPhys), m.ullTotalPhys))
}

#[cfg(not(windows))]
struct MemInfo {
    total_kb: u64,
    available_kb: u64,
    committed_kb: u64,
    limit_kb: u64,
}

#[cfg(not(windows))]
fn meminfo() -> Option<MemInfo> {
    let text = std::fs::read_to_string("/proc/meminfo").inspect_err(|e| log::debug!("metrics: /proc/meminfo unreadable: {e}")).ok()?;
    let get = |key: &str| {
        text.lines().find_map(|line| {
            let (name, rest) = line.split_once(':')?;
            if name != key {
                return None;
            }
            rest.split_whitespace().next()?.parse::<u64>().ok()
        })
    };
    let total_kb = get("MemTotal")?;
    let available_kb = get("MemAvailable").unwrap_or_else(|| get("MemFree").unwrap_or(0) + get("Buffers").unwrap_or(0) + get("Cached").unwrap_or(0));
    let swap_total_kb = get("SwapTotal").unwrap_or(0);
    let swap_free_kb = get("SwapFree").unwrap_or(0);
    let committed_kb = get("Committed_AS").unwrap_or(0);
    let limit_kb = get("CommitLimit").unwrap_or_else(|| total_kb.saturating_add(swap_total_kb.saturating_sub(swap_free_kb)));
    Some(MemInfo { total_kb, available_kb, committed_kb, limit_kb })
}

#[cfg(not(windows))]
pub(crate) fn memory() -> Option<(u64, u64)> {
    let m = meminfo()?;
    Some((m.total_kb.saturating_sub(m.available_kb) * 1024, m.total_kb * 1024))
}

pub(crate) struct Pressure {
    pub commit_mb: u64,
    pub limit_mb: u64,
    pub avail_mb: u64,
}

#[cfg(windows)]
pub(crate) fn pressure() -> Option<Pressure> {
    let m = memory_status()?;
    Some(Pressure {
        commit_mb: m.ullTotalPageFile.saturating_sub(m.ullAvailPageFile) >> 20,
        limit_mb: m.ullTotalPageFile >> 20,
        avail_mb: m.ullAvailPhys >> 20,
    })
}

#[cfg(not(windows))]
pub(crate) fn pressure() -> Option<Pressure> {
    let m = meminfo()?;
    Some(Pressure { commit_mb: m.committed_kb >> 10, limit_mb: m.limit_kb >> 10, avail_mb: m.available_kb >> 10 })
}

pub(crate) fn commit_level(used: u64, limit: u64) -> Option<CheckLevel> {
    match used.checked_mul(100)?.checked_div(limit)? {
        95.. => Some(CheckLevel::Fail),
        85.. => Some(CheckLevel::Warn),
        _ => None,
    }
}

fn busy_pct(before: (u64, u64), now: (u64, u64)) -> Option<f64> {
    let total = now.1.checked_sub(before.1).filter(|&t| t > 0)?;
    let idle = now.0.saturating_sub(before.0).min(total);
    Some((total - idle) as f64 / total as f64 * 100.0)
}

#[cfg(windows)]
pub fn read(pid: u32, t0: u64) -> Option<Reading> {
    let h = open(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE)?;
    if started(*h) != Some(t0) {
        return None;
    }
    let cpu = cpu_ticks(*h)?;
    let (ex2, ex) = (size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32, size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32);
    let mut mem = PROCESS_MEMORY_COUNTERS_EX2 { cb: ex2, ..Default::default() };
    let counters = (&raw mut mem).cast::<PROCESS_MEMORY_COUNTERS>();
    let mut io = IO_COUNTERS::default();
    // SAFETY: `h` is live with PROCESS_QUERY_LIMITED_INFORMATION; `mem` is a local EX2 as long as the sizes given, starting with the shorter forms; `io` is a local.
    unsafe {
        // Older Windows only knows the shorter form.
        if !K32GetProcessMemoryInfo(*h, counters, ex2).as_bool() {
            K32GetProcessMemoryInfo(*h, counters, ex)
                .ok()
                .inspect_err(|e| log::debug!("metrics: memory of process {pid} unreadable: {e}"))
                .ok()?;
        }
        GetProcessIoCounters(*h, &mut io).inspect_err(|e| log::debug!("metrics: I/O of process {pid} unreadable: {e}")).ok()?;
    }
    Some(Reading {
        cpu,
        // Zero on older Windows, which only says the whole working set.
        memory: if mem.PrivateWorkingSetSize > 0 { mem.PrivateWorkingSetSize } else { mem.WorkingSetSize } as u64,
        working_set: mem.WorkingSetSize as u64,
        private: mem.PrivateUsage as u64,
        read: io.ReadTransferCount,
        write: io.WriteTransferCount,
    })
}

#[cfg(not(windows))]
pub fn read(pid: u32, t0: u64) -> Option<Reading> {
    let info = super::process::stat_info(pid)?;
    if start_time(pid)? != t0 {
        return None;
    }
    let cpu = info.utime.saturating_add(info.stime).saturating_mul(10_000_000 / super::process::USER_HZ);
    let resident = statm_resident(pid)?.saturating_mul(super::process::page_size());
    let (read, write) = io_bytes(pid);
    Some(Reading { cpu, memory: resident, working_set: resident, private: resident, read, write })
}

#[cfg(not(windows))]
fn statm_resident(pid: u32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
    text.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(not(windows))]
fn io_bytes(pid: u32) -> (u64, u64) {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/io")) else { return (0, 0) };
    let (mut read, mut write, mut rchar, mut wchar) = (None, None, None, None);
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else { continue };
        let value = value.trim().parse::<u64>().ok();
        match key.trim() {
            "read_bytes" => read = value,
            "write_bytes" => write = value,
            "rchar" => rchar = value,
            "wchar" => wchar = value,
            _ => {}
        }
    }
    (read.or(rchar).unwrap_or(0), write.or(wchar).unwrap_or(0))
}

#[cfg(windows)]
fn cpu_ticks(h: HANDLE) -> Option<u64> {
    let (mut created, mut exited, mut kernel, mut user) =
        (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    // SAFETY: `h` is live with PROCESS_QUERY_LIMITED_INFORMATION; the out pointers are locals.
    unsafe { GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user) }
        .inspect_err(|e| log::debug!("metrics: CPU time unreadable: {e}"))
        .ok()?;
    Some(ticks(kernel) + ticks(user))
}

#[cfg(windows)]
fn ticks(f: FILETIME) -> u64 {
    (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime)
}

pub fn mem_strikes(prev: u32, private_mb: u64, limit_mb: u32) -> u32 {
    if limit_mb > 0 && private_mb > u64::from(limit_mb) { prev.saturating_add(1) } else { 0 }
}

pub fn mem_throttled(prev: bool, private_mb: u64, limit_mb: u32) -> bool {
    let limit = u64::from(limit_mb);
    match limit_mb {
        0 => false,
        _ if private_mb > limit => true,
        _ if private_mb * 10 < limit * 9 => false,
        _ => prev,
    }
}

pub const MEM_STRIKES: u32 = 3;

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    use super::*;
    use crate::instances::process::start_time;

    #[cfg(windows)]
    fn sleeper() -> std::process::Child {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        Command::new(std::path::Path::new(&root).join(r"System32\PING.EXE"))
            .args(["-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .creation_flags(0x0800_0000)
            .spawn()
            .unwrap()
    }

    #[cfg(not(windows))]
    fn sleeper() -> std::process::Child {
        Command::new("sleep").arg("30").stdout(Stdio::null()).spawn().unwrap()
    }

    #[test]
    fn commit_warns_at_85_and_fails_at_95() {
        assert_eq!(commit_level(84, 100), None);
        assert_eq!(commit_level(85, 100), Some(CheckLevel::Warn));
        assert_eq!(commit_level(94, 100), Some(CheckLevel::Warn));
        assert_eq!(commit_level(95, 100), Some(CheckLevel::Fail));
        assert_eq!(commit_level(120, 100), Some(CheckLevel::Fail));
        assert_eq!(commit_level(50, 0), None);
    }

    #[test]
    fn reads_a_running_process() {
        let mut child = sleeper();
        let (pid, t0) = (child.id(), start_time(child.id()).unwrap());
        let r = read(pid, t0).unwrap();
        assert!(r.memory > 0 && r.private > 0, "{r:?}");
        assert_eq!(read(pid, t0.saturating_sub(10)), None, "a reused pid is not the client");

        let s = Sampler::new();
        let clients = [("i".to_owned(), pid, t0, Limits::default())];
        let first = s.sample(&clients);
        assert_eq!((first.len(), first[0].cpu_pct, first[0].read_bps), (1, None, None), "no delta yet");
        assert_eq!(s.sample(&clients), first, "cached for 2 s");
        *s.cache.lock().unwrap() = None;
        std::thread::sleep(Duration::from_millis(50));
        let second = s.sample(&clients);
        assert!(second[0].cpu_pct.is_some_and(|c| (0.0..=100.0).contains(&c)), "{second:?}");
        assert!(second[0].memory_mb > 0.0);
        child.kill().unwrap();
        child.wait().unwrap();
        *s.cache.lock().unwrap() = None;
        assert!(s.sample(&clients).is_empty(), "gone");
    }

    #[test]
    fn reads_its_own_cost() {
        let s = Sampler::new();
        let first = s.own();
        assert!(first.memory_mb > 0.0 && first.private_mb > 0.0 && first.processes >= 1, "{first:?}");
        assert_eq!(first.cpu_pct, None, "no delta yet");
        assert_eq!(s.own(), first, "cached");
        s.own.lock().unwrap().as_mut().unwrap().0 -= CACHE;
        let second = s.own();
        assert!(second.cpu_pct.is_some_and(|c| (0.0..=100.0).contains(&c)), "{second:?}");
    }

    #[test]
    fn a_slow_read_is_reused_for_longer() {
        assert_eq!(ttl(Duration::from_millis(10)), CACHE);
        assert_eq!(ttl(Duration::from_secs(2)), Duration::from_secs(6));
    }

    #[test]
    fn the_pc_is_as_busy_as_its_cores_are_not_idle() {
        assert_eq!(busy_pct((100, 1_000), (150, 1_200)), Some(75.0));
        assert_eq!(busy_pct((100, 1_000), (300, 1_200)), Some(0.0));
        assert_eq!(busy_pct((100, 1_000), (100, 1_000)), None, "no time passed");
        assert_eq!(busy_pct((100, 1_000), (100, 900)), None, "a clock can't run back");
        let s = Sampler::new();
        let first = s.system().expect("Windows says how busy it is");
        assert!(first.mem_total_mb > first.mem_used_mb && first.mem_used_mb > 0.0, "{first:?}");
        assert_eq!(first.cpu_pct, None, "nothing to compare with yet");
        assert_eq!(s.system(), Some(first), "cached");
        let p = pressure().expect("Windows says how much is committed");
        #[cfg(windows)]
        assert!(p.limit_mb >= p.commit_mb && p.commit_mb > 0 && p.avail_mb > 0, "{} {} {}", p.commit_mb, p.limit_mb, p.avail_mb);
        #[cfg(not(windows))]
        assert!(p.limit_mb > 0 && p.commit_mb > 0 && p.avail_mb > 0, "{} {} {}", p.commit_mb, p.limit_mb, p.avail_mb);
    }

    #[test]
    fn memory_strikes() {
        assert_eq!(mem_strikes(0, 5_000, 4_096), 1);
        assert_eq!(mem_strikes(2, 5_000, 4_096), MEM_STRIKES);
        assert_eq!(mem_strikes(2, 4_096, 4_096), 0, "at the limit is not over it");
        assert_eq!(mem_strikes(2, 99_999, 0), 0, "off");
        assert_eq!(mem_strikes(u32::MAX, 5_000, 1), u32::MAX);
    }

    #[test]
    fn memory_throttle_has_hysteresis() {
        assert!(mem_throttled(false, 4_097, 4_096), "over");
        assert!(!mem_throttled(false, 4_096, 4_096), "at the limit is not over it");
        assert!(mem_throttled(true, 3_700, 4_096), "between 90 % and the limit: stays");
        assert!(!mem_throttled(false, 3_700, 4_096), "between: stays off");
        assert!(!mem_throttled(true, 3_686, 4_096), "under 90 %: lifted");
        assert!(!mem_throttled(true, 99_999, 0), "off");
    }
}
