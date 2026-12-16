// Roblox has no per-client frame cap that can be set without touching the client: a CPU cap is what lowers its load.

use std::collections::HashMap;
#[cfg(windows)]
use std::mem::offset_of;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

static RELEASED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(windows)]
use windows::Win32::Foundation::HANDLE;
#[cfg(windows)]
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_CPU_RATE_CONTROL, JOB_OBJECT_CPU_RATE_CONTROL_ENABLE,
    JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP, JOBOBJECT_CPU_RATE_CONTROL_INFORMATION, JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0,
    JobObjectCpuRateControlInformation, SetInformationJobObject,
};
#[cfg(windows)]
use windows::Win32::System::ProcessStatus::K32EmptyWorkingSet;
#[cfg(windows)]
use windows::Win32::System::SystemInformation::{
    CACHE_RELATIONSHIP, CacheUnified, CpuSetInformation, GROUP_AFFINITY, GetLogicalProcessorInformationEx, GetSystemCpuSetInformation, RelationCache,
    SYSTEM_CPU_SET_INFORMATION, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
};
#[cfg(windows)]
use windows::Win32::System::Threading::{
    ABOVE_NORMAL_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS, GetProcessAffinityMask, MEMORY_PRIORITY_INFORMATION, MEMORY_PRIORITY_NORMAL, MEMORY_PRIORITY_VERY_LOW, SetProcessAffinityMask, NORMAL_PRIORITY_CLASS,
    PROCESS_ACCESS_RIGHTS, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_SET_QUOTA, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    ProcessMemoryPriority, ProcessPowerThrottling, SetPriorityClass, SetProcessInformation,
};
#[cfg(windows)]
use windows::core::{BOOL, Owned, PCWSTR};

#[cfg(windows)]
use super::process::{open, started};
#[cfg(not(windows))]
use super::process::start_time;
use crate::error::{AppError, Result};
use super::tuner::Levels;
use crate::model::{Limits, Settings, TunerMode};

#[cfg(windows)]
#[link(name = "gdi32")]
unsafe extern "system" {
    fn D3DKMTSetProcessSchedulingPriorityClass(process: HANDLE, priority: i32) -> i32;
    #[cfg(test)]
    fn D3DKMTGetProcessSchedulingPriorityClass(process: HANDLE, priority: *mut i32) -> i32;
}
#[cfg(windows)]
const GPU_BELOW_NORMAL: i32 = 1;
#[cfg(windows)]
const GPU_NORMAL: i32 = 2;
#[cfg(windows)]
const GPU_ABOVE_NORMAL: i32 = 3;

#[cfg(windows)]
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtSetInformationProcess(process: HANDLE, class: u32, info: *const std::ffi::c_void, len: u32) -> i32;
}
#[cfg(windows)]
const PROCESS_IO_PRIORITY: u32 = 33;
#[cfg(windows)]
const IO_LOW: u32 = 1;
#[cfg(windows)]
const IO_NORMAL: u32 = 2;

const FIRST_TRIM: Duration = Duration::from_secs(120);
const REBOUND: Duration = Duration::from_secs(60);
const LOOK: Duration = Duration::from_secs(10);
const SETTLE: Duration = Duration::from_secs(60);
const STEADY_MB: u64 = 25;
const TRIM_GAP: Duration = Duration::from_secs(120);
const GROWTH_MB: u64 = 150;
const BUDGET: u32 = 75;
const FLOOR: u32 = 25;
const TRIM_RETRY: Duration = Duration::from_secs(60);
const TRIM_FOLLOW_SECS: [u64; 3] = [10, 60, 300];
const GONE_FOR: Duration = Duration::from_secs(300);

struct TrimFollow {
    why: &'static str,
    pid: u32,
    t0: u64,
    at: Instant,
    done: usize,
}

fn memory_line(r: &super::metrics::Reading) -> String {
    format!("working set {} MB, private working set {} MB, commit {} MB", r.working_set >> 20, r.memory >> 20, r.private >> 20)
}

#[cfg(windows)]
pub(crate) struct Job(Owned<HANDLE>);
// SAFETY: a job handle may be used from any thread; the Limiter's copy is only used under its lock, the Tuner lease's under the lease's.
#[cfg(windows)]
unsafe impl Send for Job {}

#[cfg(windows)]
impl Job {
    fn duplicate(&self) -> Option<Job> {
        use windows::Win32::Foundation::{DUPLICATE_HANDLE_OPTIONS, DuplicateHandle};
        use windows::Win32::System::{SystemServices::JOB_OBJECT_SET_ATTRIBUTES, Threading::GetCurrentProcess};
        let mut copy = HANDLE::default();
        // SAFETY: duplicates RoALT's own live job handle into RoALT; Owned closes the copy on drop.
        unsafe { DuplicateHandle(GetCurrentProcess(), *self.0, GetCurrentProcess(), &mut copy, JOB_OBJECT_SET_ATTRIBUTES, false, DUPLICATE_HANDLE_OPTIONS(0)) }
            .inspect_err(|e| log::debug!("job handle not copied: {e}"))
            .ok()?;
        Some(Job(unsafe { Owned::new(copy) }))
    }
}

#[cfg(not(windows))]
pub(crate) struct Job {
    pid: u32,
}

#[cfg(not(windows))]
impl Job {
    fn duplicate(&self) -> Option<Job> {
        Some(Job { pid: self.pid })
    }
}

struct Applied {
    pid: u32,
    t0: u64,
    job: Option<Job>,
    limits: Limits,
    next_trim: Instant,
    last_trim: Option<Instant>,
    baseline: Option<u64>,
    steady: Option<(Instant, u64)>,
    look_at: Instant,
    gap: Duration,
    regrew: bool,
    failed: Option<Limits>,
    cap_failed: bool,
    changed: Option<Instant>,
    trimmed_at: Option<Instant>,
}

impl Applied {
    fn new(pid: u32, t0: u64) -> Applied {
        let now = Instant::now();
        Applied {
            pid,
            t0,
            job: None,
            limits: Limits::default(),
            next_trim: now,
            last_trim: None,
            baseline: None,
            steady: None,
            look_at: now,
            gap: TRIM_GAP,
            regrew: false,
            failed: None,
            cap_failed: false,
            changed: None,
            trimmed_at: None,
        }
    }

    fn trimmed(&mut self, now: Instant, every: u32) {
        self.next_trim = now + Duration::from_secs(u64::from(every) * 60);
        self.last_trim = Some(now);
        self.look_at = now + REBOUND;
        self.forget_memory();
        self.regrew = false;
    }

    fn forget_memory(&mut self) {
        self.baseline = None;
        self.steady = None;
    }

    #[cfg(windows)]
    fn set_job_cap(&mut self, cap: Option<u8>) -> Result<()> {
        if let Some(job) = &self.job {
            return set_cap(job, cap);
        }
        let (pid, t0) = (self.pid, self.t0);
        let h = client(pid, t0, PROCESS_SET_QUOTA | PROCESS_TERMINATE)?;
        let job = new_job()?;
        set_cap(&job, cap)?;
        // SAFETY: both handles are live; the process handle closes on drop.
        unsafe { AssignProcessToJobObject(*job.0, *h) }.map_err(|e| failed(pid, e))?;
        self.job = Some(job);
        Ok(())
    }

    #[cfg(not(windows))]
    fn set_job_cap(&mut self, cap: Option<u8>) -> Result<()> {
        if let Some(job) = &self.job {
            return set_cap(job, cap);
        }
        client(self.pid, self.t0)?;
        let mut job = new_job()?;
        job.pid = self.pid;
        set_cap(&job, cap)?;
        self.job = Some(job);
        Ok(())
    }
}

pub struct Limiter {
    applied: Mutex<HashMap<String, Applied>>,
    free: Mutex<(Vec<String>, Option<u32>)>,
    follows: Mutex<Vec<TrimFollow>>,
    old_jobs: Mutex<Vec<u32>>,
    gone: Mutex<HashMap<String, (Instant, String)>>,
}

impl Limiter {
    pub fn new() -> Limiter {
        Limiter {
            applied: Mutex::new(HashMap::new()),
            free: Mutex::new((Vec::new(), None)),
            follows: Mutex::new(Vec::new()),
            old_jobs: Mutex::new(Vec::new()),
            gone: Mutex::new(HashMap::new()),
        }
    }

    pub fn mark_old_job(&self, pid: u32) {
        self.old_jobs.lock().unwrap_or_else(|e| e.into_inner()).push(pid);
    }

    pub fn at_end(&self, id: &str, pid: u32) -> String {
        if let Some((_, s)) = self.gone.lock().unwrap_or_else(|e| e.into_inner()).remove(id) {
            return s;
        }
        let map = self.applied.lock().unwrap_or_else(|e| e.into_inner());
        self.summary_of(id, pid, map.get(id), Instant::now())
    }

    fn summary_of(&self, id: &str, pid: u32, a: Option<&Applied>, now: Instant) -> String {
        let old_job = self.old_jobs.lock().unwrap_or_else(|e| e.into_inner()).contains(&pid);
        let free = {
            let f = self.free.lock().unwrap_or_else(|e| e.into_inner());
            f.1 == Some(pid) || f.0.iter().any(|x| x == id)
        };
        summary(a, old_job, free, now)
    }

    pub fn logged_trim(&self, why: &'static str, pid: u32, t0: u64) -> Result<(u64, u64)> {
        let read = || super::metrics::read(pid, t0);
        let before = read();
        trim(pid, t0).inspect_err(|e| log::warn!("trim of client {pid} ({why}) failed: {e}"))?;
        if let Some(a) = self.applied.lock().unwrap_or_else(|e| e.into_inner()).values_mut().find(|a| (a.pid, a.t0) == (pid, t0)) {
            a.trimmed_at = Some(Instant::now());
        }
        let after = read();
        let line = |r: &Option<super::metrics::Reading>| r.as_ref().map_or_else(|| "unreadable".to_owned(), memory_line);
        log::info!("trim of client {pid} ({why}): before: {}; right after: {}", line(&before), line(&after));
        self.follows.lock().unwrap_or_else(|e| e.into_inner()).push(TrimFollow { why, pid, t0, at: Instant::now(), done: 0 });
        let mb = |r: Option<super::metrics::Reading>| r.map_or(0, |r| r.memory >> 20);
        Ok((mb(before), mb(after)))
    }

    fn follow_trims(&self, now: Instant, read: impl Fn(u32, u64) -> Option<super::metrics::Reading>) {
        self.follows.lock().unwrap_or_else(|e| e.into_inner()).retain_mut(|f| {
            let secs = TRIM_FOLLOW_SECS[f.done];
            if now < f.at + Duration::from_secs(secs) {
                return true;
            }
            let Some(r) = read(f.pid, f.t0) else { return false };
            log::info!("trim of client {} ({}): {secs} s later: {}", f.pid, f.why, memory_line(&r));
            f.done += 1;
            f.done < TRIM_FOLLOW_SECS.len()
        });
    }

    fn trim_failed(&self, pid: u32, t0: u64, now: Instant) {
        let mut map = self.applied.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(a) = map.values_mut().find(|a| (a.pid, a.t0) == (pid, t0)) {
            a.next_trim = now + TRIM_RETRY;
        }
    }

    pub fn in_force(&self) -> Vec<(String, Limits)> {
        self.applied.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(id, a)| (id.clone(), a.limits)).collect()
    }

    pub fn apply(&self, id: &str, pid: u32, t0: u64, limits: Limits) -> Result<()> {
        let mut map = self.applied.lock().unwrap_or_else(|e| e.into_inner());
        let a = map.entry(id.to_owned()).or_insert_with(|| Applied::new(pid, t0));
        if (a.pid, a.t0) != (pid, t0) {
            *a = Applied::new(pid, t0);
        }
        let mut r = Ok(());
        if limits.cpu_cap.is_none() {
            a.cap_failed = false;
        }
        if (limits.cpu_cap, limits.eco, limits.boost, limits.affinity) != (a.limits.cpu_cap, a.limits.eco, a.limits.boost, a.limits.affinity) {
            a.changed = Some(Instant::now());
        }
        if limits.cpu_cap != a.limits.cpu_cap {
            let done = a.set_job_cap(limits.cpu_cap);
            a.cap_failed = done.is_err();
            if done.is_ok() {
                a.limits.cpu_cap = limits.cpu_cap;
            }
            r = r.and(done);
        }
        let tier = Tier::of(&limits);
        if tier != Tier::of(&a.limits) {
            let done = set_tier(pid, t0, tier);
            if done.is_ok() {
                (a.limits.eco, a.limits.boost) = (limits.eco, limits.boost);
            }
            r = r.and(done);
        }
        if limits.affinity != a.limits.affinity {
            let done = set_affinity(pid, t0, limits.affinity);
            if done.is_ok() {
                a.limits.affinity = limits.affinity;
            }
            r = r.and(done);
        }
        if limits.trim_every_min != a.limits.trim_every_min {
            let now = Instant::now();
            a.limits.trim_every_min = limits.trim_every_min;
            a.next_trim = next_trim(now, a.last_trim, limits.trim_every_min);
        }
        r
    }

    pub fn uncapped(&self) -> Vec<String> {
        self.applied.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|(_, a)| a.cap_failed).map(|(id, _)| id.clone()).collect()
    }

    fn due_trim(&self, now: Instant) -> Option<(u32, u64)> {
        let mut map = self.applied.lock().unwrap_or_else(|e| e.into_inner());
        map.values_mut().find_map(|a| {
            let m = a.limits.trim_every_min.filter(|&m| m > 0 && now >= a.next_trim)?;
            if !a.regrew {
                a.gap = TRIM_GAP;
            }
            a.trimmed(now, m);
            Some((a.pid, a.t0))
        })
    }

    fn grown_trim(&self, now: Instant, free: impl Fn(&str, u32) -> bool, read: impl Fn(u32, u64) -> Option<u64>) -> Option<(u32, u64)> {
        let mut map = self.applied.lock().unwrap_or_else(|e| e.into_inner());
        for (id, a) in map.iter_mut() {
            let (Some(m), Some(last)) = (a.limits.trim_every_min.filter(|&m| m > 0), a.last_trim) else { continue };
            if free(id, a.pid) {
                a.forget_memory();
                a.look_at = now + FIRST_TRIM;
                continue;
            }
            if now < a.look_at {
                continue;
            }
            a.look_at = now + LOOK;
            let Some(memory) = read(a.pid, a.t0) else { continue };
            let steady = |base: u64| memory.abs_diff(base) <= (base / 20).max(STEADY_MB * 1024 * 1024);
            match a.baseline {
                Some(base) if grew(memory, base) => {
                    if now >= last + a.gap {
                        a.gap = (a.gap * 2).min(Duration::from_secs(u64::from(m) * 60));
                        a.trimmed(now, m);
                        return Some((a.pid, a.t0));
                    }
                    a.regrew = true;
                }
                Some(base) if memory < base && !steady(base) => a.forget_memory(),
                Some(_) => {}
                None => match a.steady {
                    Some((since, from)) if steady(from) => {
                        if now >= since + SETTLE {
                            a.baseline = Some(memory);
                        }
                    }
                    _ => a.steady = Some((now, memory)),
                },
            }
        }
        None
    }

    fn note_free(&self, ids: &[String], front: Option<u32>) {
        *self.free.lock().unwrap_or_else(|e| e.into_inner()) = (ids.to_vec(), front);
    }

    pub fn release_all(&self) {
        RELEASED.store(true, std::sync::atomic::Ordering::Relaxed);
        let applied = std::mem::take(&mut *self.applied.lock().unwrap_or_else(|e| e.into_inner()));
        for (id, a) in applied {
            let mut r = Ok(());
            if let Some(job) = a.job.as_ref().filter(|_| a.limits.cpu_cap.is_some()) {
                r = r.and(set_cap(job, None).inspect_err(|e| log::debug!("instance {id}: CPU cap not taken off: {e}")));
            }
            if Tier::of(&a.limits) != Tier::Normal {
                r = r.and(set_tier(a.pid, a.t0, Tier::Normal).inspect_err(|e| log::debug!("instance {id}: efficiency mode or boost not taken off: {e}")));
            }
            if a.limits.affinity.is_some() {
                r = r.and(set_affinity(a.pid, a.t0, None).inspect_err(|e| log::debug!("instance {id}: cores not given back: {e}")));
            }
            if let Err(e) = r {
                log::warn!("could not take the limits off instance {id}: {e}");
            }
        }
    }

    pub fn lease(&self, bases: &[(String, Option<u8>)]) {
        let map = self.applied.lock().unwrap_or_else(|e| e.into_inner());
        let list = bases.iter().filter_map(|(id, base)| map.get(id).filter(|a| a.job.is_some()).map(|a| (id.clone(), a.pid, a.t0, *base))).collect();
        super::tuner::lease_set(list, |id| map.get(id)?.job.as_ref()?.duplicate());
    }

    fn resync(&self, touched: &[(String, Option<u8>)]) {
        let mut map = self.applied.lock().unwrap_or_else(|e| e.into_inner());
        for (id, base) in touched {
            if let Some(a) = map.get_mut(id) {
                a.limits.cpu_cap = *base;
            }
        }
    }

    pub fn sync(&self, clients: &[(String, u32, u64, Limits)]) {
        if RELEASED.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        self.resync(&super::tuner::take_touched());
        let now = Instant::now();
        {
            let mut map = self.applied.lock().unwrap_or_else(|e| e.into_inner());
            let running = |id: &str| clients.iter().any(|c| c.0 == id);
            let mut gone = self.gone.lock().unwrap_or_else(|e| e.into_inner());
            gone.retain(|_, (at, _)| now.saturating_duration_since(*at) < GONE_FOR);
            for (id, a) in map.iter().filter(|(id, _)| !running(id)) {
                gone.insert(id.clone(), (now, self.summary_of(id, a.pid, Some(a), now)));
            }
            drop(gone);
            map.retain(|id, _| running(id));
        }
        self.old_jobs.lock().unwrap_or_else(|e| e.into_inner()).retain(|pid| clients.iter().any(|c| c.1 == *pid));
        for (id, pid, t0, limits) in clients {
            let failed = {
                let map = self.applied.lock().unwrap_or_else(|e| e.into_inner());
                map.get(id).is_some_and(|a| a.pid == *pid && a.failed == Some(*limits))
            };
            if failed {
                continue;
            }
            let r = self.apply(id, *pid, *t0, *limits);
            if let Err(e) = &r {
                log::warn!("could not apply limits to instance {id}: {e}");
            }
            if let Some(a) = self.applied.lock().unwrap_or_else(|e| e.into_inner()).get_mut(id) {
                a.failed = r.is_err().then_some(*limits);
            }
        }
        let free = self.free.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let is_free = |id: &str, pid: u32| free.1 == Some(pid) || free.0.iter().any(|f| f == id);
        if let Some((pid, t0)) = self.due_trim(now).or_else(|| self.grown_trim(now, is_free, |pid, t0| super::metrics::read(pid, t0).map(|r| r.memory)))
            && self.logged_trim("scheduled", pid, t0).is_err()
        {
            self.trim_failed(pid, t0, now);
        }
        self.follow_trims(now, super::metrics::read);
    }
}

// A cap can't be reset: Windows can't reach a process's job without the handle that went with the old
// RoALT, and being in a job doesn't prove a cap (one taken off leaves its job behind).
#[cfg(windows)]
pub fn reset_followed(pid: u32, t0: u64) -> bool {
    if let Err(e) = set_tier(pid, t0, Tier::Normal).and_then(|()| set_affinity(pid, t0, None)) {
        log::warn!("could not reset the limits of client {pid}: {e}");
    }
    let Ok(h) = client(pid, t0, PROCESS_QUERY_LIMITED_INFORMATION) else { return false };
    let mut inside = BOOL(0);
    // SAFETY: `h` is live; `inside` is a local.
    let inside = unsafe { IsProcessInJob(*h, None, &mut inside) }.is_ok() && inside.as_bool();
    if inside {
        log::info!("client {pid} is already in a job: a CPU cap from before RoALT restarted may stay on until it closes");
    }
    inside
}

#[cfg(not(windows))]
pub fn reset_followed(pid: u32, t0: u64) -> bool {
    if let Err(e) = set_tier(pid, t0, Tier::Normal).and_then(|()| set_affinity(pid, t0, None)) {
        log::warn!("could not reset the limits of client {pid}: {e}");
    }
    false
}

fn summary(a: Option<&Applied>, old_job: bool, free: bool, now: Instant) -> String {
    let ago = |t: Option<Instant>| t.map_or_else(|| "never".to_owned(), |t| format!("{} s before", now.saturating_duration_since(t).as_secs()));
    let l = a.map(|a| a.limits).unwrap_or_default();
    format!(
        "CPU cap {}, efficiency mode {}, boost {}, cores {}, trim every {}; limits last set {}, last trimmed {}; in a job from before a RoALT restart: {old_job}; in front or played: {free}",
        l.cpu_cap.map_or_else(|| "none".to_owned(), |c| format!("{c} %")),
        if l.eco { "on" } else { "off" },
        if l.boost { "on" } else { "off" },
        l.affinity.map_or_else(|| "all".to_owned(), |m| format!("{m:#x}")),
        l.trim_every_min.filter(|&m| m > 0).map_or_else(|| "off".to_owned(), |m| format!("{m} min")),
        ago(a.and_then(|a| a.changed)),
        ago(a.and_then(|a| a.trimmed_at)),
    )
}

pub fn played(s: &crate::App) -> Vec<i64> {
    s.db.full_quality_accounts().unwrap_or_else(|e| {
        log::debug!("could not read the Full quality accounts: {e}");
        Vec::new()
    })
}

pub type Plan = Vec<(String, u32, u64, Limits)>;
pub type Bases = Vec<(String, Option<u8>)>;

/// The limits every client should have now, and, for each alt the Tuner caps, the cap it would have without the Tuner.
/// It only reads the Tuner's last published levels, so any caller may use it.
pub fn plan_now(s: &crate::App, v: &Settings, clients: &[(String, u32, u64, Limits)], throttled: &[String]) -> (Plan, Bases) {
    let full_quality = played(s);
    let free = s.tracker.free(&full_quality, crate::commands::now_ms());
    let front = super::process::foreground_pid();
    s.limiter.note_free(&free, front);
    let profiles = s.db.account_profiles().unwrap_or_else(|e| {
        log::debug!("could not read the accounts' profiles: {e}");
        HashMap::new()
    });
    let rules = s.db.game_rules().unwrap_or_else(|e| {
        log::debug!("could not read the game rules: {e}");
        HashMap::new()
    });
    let own = clients
        .iter()
        .filter_map(|c| {
            let i = s.tracker.get(&c.0)?;
            let (rule, p) = (i.universe_id.and_then(|u| rules.get(&u)).map(|r| &r.profile), profiles.get(&i.account_id));
            (rule.is_some() || p.is_some()).then(|| (c.0.clone(), crate::performance::layered(v, rule, p).into_owned()))
        })
        .collect();
    let now = crate::commands::now_ms();
    let shield = v.load_shield && s.tracker.first_loading(now);
    let first = main_first(s, v, clients, &full_quality, now);
    let (cpu, uncapped) = (Cpu::here(), s.limiter.uncapped());
    let tuned = plan(clients, v, front, cpu, throttled, &free, &uncapped, &own, shield, &first);
    if first.levels.is_empty() {
        return (tuned, Vec::new());
    }
    let base = plan(clients, v, front, cpu, throttled, &free, &uncapped, &own, shield, &MainFirst { levels: Arc::default(), ..first });
    let bases = tuned.iter().zip(&base).filter(|(t, b)| t.3.cpu_cap != b.3.cpu_cap).map(|(t, b)| (t.0.clone(), b.3.cpu_cap)).collect();
    (tuned, bases)
}

#[derive(Default)]
struct MainFirst {
    mains: Vec<String>,
    loading: Vec<String>,
    levels: Arc<Levels>,
}

fn main_first(s: &crate::App, v: &Settings, clients: &[(String, u32, u64, Limits)], full_quality: &[i64], now: i64) -> MainFirst {
    if v.tuner.mode != TunerMode::Auto {
        return MainFirst { levels: s.tuner.levels(), ..MainFirst::default() };
    }
    let main = s.db.main_account().unwrap_or_else(|e| {
        log::debug!("could not read the main account: {e}");
        None
    });
    let account = |id: &str| s.tracker.get(id).filter(|i| !i.held).map(|i| i.account_id);
    let mains: Vec<String> = clients.iter().filter(|c| main.is_some() && account(&c.0) == main).map(|c| c.0.clone()).collect();
    if mains.is_empty() {
        return MainFirst::default();
    }
    let loading = s.tracker.loading(now).into_iter().filter(|id| account(id).is_some_and(|a| !full_quality.contains(&a))).collect();
    MainFirst { mains, loading, levels: s.tuner.levels() }
}

#[derive(Clone, Copy)]
struct Cpu<'a> {
    cores: u32,
    lps: Option<&'a [Lp]>,
}

impl Cpu<'_> {
    fn here() -> Cpu<'static> {
        let cores = crate::commands::cores();
        Cpu { cores, lps: topology().as_deref().filter(|t| t.len() == cores as usize) }
    }

    fn share(&self, i: u32, n: u32, keep_best: bool) -> Option<u64> {
        let Some(t) = self.lps else { return spread(i, n, self.cores) };
        let rest = keep_best.then(|| reserve(t)).flatten().map(|r| without(t, r));
        rest.and_then(|rest| share_on(i, n, &rest)).or_else(|| share_on(i, n, t))
    }

    fn off_best(&self) -> Option<u64> {
        let t = self.lps?;
        let r = reserve(t)?;
        Some(t.iter().fold(0, |m, l| m | 1 << l.index) & !r)
    }
}

#[allow(clippy::too_many_arguments)]
fn plan(
    clients: &[(String, u32, u64, Limits)],
    v: &Settings,
    foreground: Option<u32>,
    cpu: Cpu<'_>,
    throttled: &[String],
    free: &[String],
    uncapped: &[String],
    own: &HashMap<String, Settings>,
    shield: bool,
    main: &MainFirst,
) -> Vec<(String, u32, u64, Limits)> {
    let n = clients.len() as u32;
    let cores = cpu.cores;
    let fair = v.fair_cap.then(|| fair_cap(n, cores));
    let first = !main.mains.is_empty();
    let alts: Vec<&String> = clients.iter().map(|c| &c.0).filter(|id| !main.mains.contains(id)).collect();
    clients
        .iter()
        .enumerate()
        .map(|(i, (id, pid, t0, manual))| {
            if main.mains.contains(id) {
                return (id.clone(), *pid, *t0, Limits { affinity: manual.affinity, boost: true, ..Limits::default() });
            }
            let manual = Limits { boost: false, ..*manual };
            let (i, spread_n) = match first {
                true => (alts.iter().position(|a| *a == id).unwrap_or(0) as u32, alts.len() as u32),
                false => (i as u32, n),
            };
            let share = match v.auto_spread && n > 1 {
                true if uncapped.contains(id) => {
                    let m = pin(i, spread_n, cores);
                    Some(cpu.off_best().filter(|_| first).map(|o| m & o).filter(|&x| x != 0).unwrap_or(m))
                }
                true => cpu.share(i, spread_n, first),
                false if first => cpu.off_best(),
                false => None,
            };
            let is_free = foreground == Some(*pid) || free.contains(id);
            let mut l = effective(manual, is_free, own.get(id).unwrap_or(v), share, fair);
            if main.loading.contains(id) && foreground != Some(*pid) {
                l = Limits { eco: true, affinity: manual.affinity.or(share), ..manual };
            }
            if v.mem_throttle.mb > 0 && throttled.contains(id) {
                l.cpu_cap = Some(throttle_cap(l.cpu_cap, v.mem_throttle.cpu_cap));
            }
            if shield && !is_free && manual.cpu_cap.is_none() {
                l.cpu_cap = Some(throttle_cap(l.cpu_cap, shield_cap(n, cores)));
            }
            if let Some(t) = main.levels.get(id).filter(|t| t.level > 0 && !is_free && manual.cpu_cap.is_none() && manual.affinity.is_none()) {
                l.eco = true;
                if let Some(cap) = t.cap.filter(|_| !uncapped.contains(id)) {
                    l.cpu_cap = Some(throttle_cap(l.cpu_cap, cap));
                }
            }
            (id.clone(), *pid, *t0, l)
        })
        .collect()
}

pub fn effective(manual: Limits, free: bool, v: &Settings, share: Option<u64>, fair: Option<u8>) -> Limits {
    if free {
        return manual;
    }
    let bg = if v.adaptive.enabled { v.adaptive.background } else { Limits::default() };
    let mut l = Limits {
        cpu_cap: manual.cpu_cap.or(bg.cpu_cap),
        eco: manual.eco || bg.eco,
        affinity: manual.affinity.or(bg.affinity),
        trim_every_min: manual.trim_every_min.or(bg.trim_every_min),
        boost: false,
    };
    if l.trim_every_min.is_none() && v.trim_every_min > 0 {
        l.trim_every_min = Some(v.trim_every_min);
    }
    if l.affinity.is_none() {
        l.affinity = share;
    }
    if let Some(f) = fair.filter(|_| manual.cpu_cap.is_none()) {
        l.cpu_cap = Some(throttle_cap(l.cpu_cap, f));
    }
    l
}

pub fn throttle_cap(own: Option<u8>, throttle: u8) -> u8 {
    own.map_or(throttle, |c| c.min(throttle))
}

pub fn fair_cap(n: u32, cores: u32) -> u8 {
    (BUDGET / n.max(1)).max(FLOOR.div_ceil(cores.max(1))).clamp(1, 100) as u8
}

pub fn shield_cap(n: u32, cores: u32) -> u8 {
    fair_cap(n.saturating_mul(2), cores)
}

fn next_trim(now: Instant, last: Option<Instant>, every: Option<u32>) -> Instant {
    let settled = now + FIRST_TRIM;
    match (last, every) {
        (Some(t), Some(m)) => settled.max(t + Duration::from_secs(u64::from(m) * 60)),
        _ => settled,
    }
}

fn grew(memory: u64, base: u64) -> bool {
    memory > base + (base / 4).max(GROWTH_MB * 1024 * 1024)
}

pub fn spread(i: u32, n: u32, cores: u32) -> Option<u64> {
    (n.saturating_mul(2) <= cores.clamp(1, 64)).then(|| pin(i, n, cores))
}

fn pin(i: u32, n: u32, cores: u32) -> u64 {
    let cores = cores.clamp(1, 64);
    if n >= cores {
        return 1 << (i % cores);
    }
    (0..cores).filter(|c| c % n == i % n).fold(0, |m, c| m | 1 << c)
}

#[derive(Clone, Copy)]
struct Lp {
    index: u32,
    core: u8,
    class: u8,
    llc: u8,
    l3: u32,
}

#[cfg(windows)]
fn topology() -> &'static Option<Vec<Lp>> {
    static TOPOLOGY: OnceLock<Option<Vec<Lp>>> = OnceLock::new();
    TOPOLOGY.get_or_init(|| {
        let mut len = 0u32;
        let _ = unsafe { GetSystemCpuSetInformation(None, 0, &mut len, None, None) };
        let mut buf = vec![0u8; len as usize];
        if !unsafe { GetSystemCpuSetInformation(Some(buf.as_mut_ptr().cast()), len, &mut len, None, None) }.as_bool() {
            return None;
        }
        let caches = l3_caches();
        let mut lps = Vec::new();
        let mut off = 0;
        while off + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= (len as usize).min(buf.len()) {
            let e = unsafe { buf.as_ptr().add(off).cast::<SYSTEM_CPU_SET_INFORMATION>().read_unaligned() };
            if e.Size == 0 {
                break;
            }
            off += e.Size as usize;
            let c = unsafe { e.Anonymous.CpuSet };
            if e.Type == CpuSetInformation && c.Group == 0 && c.LogicalProcessorIndex < 64 {
                let index = u32::from(c.LogicalProcessorIndex);
                let l3 = caches.iter().find(|(mask, _)| mask >> index & 1 == 1).map_or(0, |&(_, size)| size);
                lps.push(Lp { index, core: c.CoreIndex, class: c.EfficiencyClass, llc: c.LastLevelCacheIndex, l3 });
            }
        }
        if lps.is_empty() {
            return None;
        }
        let domains = domains(&lps);
        log::info!(
            "CPU layout: {} threads, {} last-level caches{}, best cores {:#x}",
            lps.len(),
            domains.len(),
            if hybrid(&lps) { ", hybrid" } else if cache_domain(&domains).is_some() { ", one with extra cache" } else { "" },
            best_cores(&lps).iter().fold(0, |m, c| m | c),
        );
        Some(lps)
    })
}

#[cfg(not(windows))]
fn topology() -> &'static Option<Vec<Lp>> {
    static TOPOLOGY: OnceLock<Option<Vec<Lp>>> = OnceLock::new();
    TOPOLOGY.get_or_init(|| None)
}

#[cfg(windows)]
fn l3_caches() -> Vec<(u64, u32)> {
    let mut len = 0u32;
    let _ = unsafe { GetLogicalProcessorInformationEx(RelationCache, None, &mut len) };
    let mut buf = vec![0u8; len as usize];
    if unsafe { GetLogicalProcessorInformationEx(RelationCache, Some(buf.as_mut_ptr().cast()), &mut len) }.is_err() {
        return Vec::new();
    }
    let end = (len as usize).min(buf.len());
    let body = offset_of!(SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX, Anonymous);
    let masks = body + offset_of!(CACHE_RELATIONSHIP, Anonymous);
    let mut caches = Vec::new();
    let mut off = 0;
    while off + body + size_of::<CACHE_RELATIONSHIP>() <= end {
        let size = unsafe { buf.as_ptr().add(off + offset_of!(SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX, Size)).cast::<u32>().read_unaligned() } as usize;
        if size == 0 || off + size > end {
            break;
        }
        let c = unsafe { buf.as_ptr().add(off + body).cast::<CACHE_RELATIONSHIP>().read_unaligned() };
        if c.Level == 3 && c.Type == CacheUnified {
            for g in 0..usize::from(c.GroupCount.max(1)) {
                let at = off + masks + g * size_of::<GROUP_AFFINITY>();
                if at + size_of::<GROUP_AFFINITY>() > off + size {
                    break;
                }
                let m = unsafe { buf.as_ptr().add(at).cast::<GROUP_AFFINITY>().read_unaligned() };
                if m.Group == 0 {
                    caches.push((m.Mask as u64, c.CacheSize));
                }
            }
        }
        off += size;
    }
    caches
}

pub fn efficiency_classes() -> Vec<u8> {
    let Some(t) = topology().as_ref().filter(|t| hybrid(t)) else { return Vec::new() };
    let mut classes = vec![0; t.iter().map(|l| l.index as usize + 1).max().unwrap_or(0)];
    for l in t {
        classes[l.index as usize] = l.class;
    }
    classes
}

fn hybrid(lps: &[Lp]) -> bool {
    lps.iter().any(|l| l.class != lps[0].class)
}

fn hybrid_order(lps: &[Lp]) -> (Vec<u32>, usize) {
    let e = lps.iter().map(|l| l.class).min().unwrap_or(0);
    let mut by_index: Vec<&Lp> = lps.iter().collect();
    by_index.sort_by_key(|l| l.index);
    let mut seen = std::collections::HashSet::new();
    let mut ranked: Vec<(u8, u32)> = by_index
        .iter()
        .map(|l| (if l.class == e { 0 } else if seen.insert(l.core) { 1 } else { 2 }, l.index))
        .collect();
    ranked.sort();
    let e_count = ranked.iter().filter(|r| r.0 == 0).count();
    (ranked.into_iter().map(|(_, i)| i).collect(), e_count)
}

fn spread_on(i: u32, n: u32, order: &[u32], e_count: usize) -> Option<u64> {
    let two = n.saturating_mul(2) as usize;
    (two <= order.len()).then(|| {
        order.iter().take(two.max(e_count)).enumerate().filter(|(j, _)| *j as u32 % n == i % n).fold(0, |m, (_, &c)| m | 1 << c)
    })
}

fn core_masks<'a>(lps: impl Iterator<Item = &'a Lp>) -> Vec<u64> {
    let mut by_index: Vec<&Lp> = lps.collect();
    by_index.sort_by_key(|l| l.index);
    let mut cores: Vec<(u8, u64)> = Vec::new();
    for l in by_index {
        match cores.iter_mut().find(|c| c.0 == l.core) {
            Some(c) => c.1 |= 1 << l.index,
            None => cores.push((l.core, 1 << l.index)),
        }
    }
    cores.into_iter().map(|(_, m)| m).collect()
}

struct Domain {
    l3: u32,
    cores: Vec<u64>,
}

fn domains(lps: &[Lp]) -> Vec<Domain> {
    let mut llcs: Vec<u8> = lps.iter().map(|l| l.llc).collect();
    llcs.sort_unstable();
    llcs.dedup();
    llcs.into_iter()
        .map(|llc| {
            let mine = || lps.iter().filter(move |l| l.llc == llc);
            Domain { l3: mine().map(|l| l.l3).max().unwrap_or(0), cores: core_masks(mine()) }
        })
        .collect()
}

fn cache_domain(domains: &[Domain]) -> Option<usize> {
    let mut sizes: Vec<(u32, usize)> = domains.iter().enumerate().map(|(d, x)| (x.l3, d)).collect();
    sizes.sort_unstable_by_key(|s| std::cmp::Reverse(s.0));
    match sizes[..] {
        [(big, d), (next, _), ..] if next > 0 && u64::from(big) * 2 >= u64::from(next) * 3 => Some(d),
        _ => None,
    }
}

fn llc_spread(n: u32, domains: &[Domain]) -> Option<Vec<u64>> {
    let cores = domains.iter().flat_map(|d| &d.cores);
    if n.saturating_mul(2) > cores.clone().map(|c| c.count_ones()).sum() || n as usize > cores.count() {
        return None;
    }
    let mut count = vec![0usize; domains.len()];
    let home: Vec<usize> = (0..n)
        .map(|_| {
            let d = (1..domains.len()).fold(0, |b, d| if domains[d].cores.len() * (count[b] + 1) > domains[b].cores.len() * (count[d] + 1) { d } else { b });
            count[d] += 1;
            d
        })
        .collect();
    let mut placed = vec![0usize; domains.len()];
    Some(
        home.into_iter()
            .map(|d| {
                let (cores, k, j) = (&domains[d].cores, count[d], placed[d]);
                placed[d] += 1;
                let c = cores.len();
                cores[j * c / k..(j + 1) * c / k].iter().fold(0, |m, x| m | x)
            })
            .collect(),
    )
}

fn share_on(i: u32, n: u32, lps: &[Lp]) -> Option<u64> {
    if hybrid(lps) {
        let (order, e_count) = hybrid_order(lps);
        return spread_on(i, n, &order, e_count);
    }
    let mut domains = domains(lps);
    if domains.len() < 2 {
        return round_robin(i, n, lps);
    }
    if let Some(d) = cache_domain(&domains) {
        let cache = domains.remove(d);
        domains.push(cache);
    }
    llc_spread(n, &domains)?.get(i as usize).copied()
}

fn round_robin(i: u32, n: u32, lps: &[Lp]) -> Option<u64> {
    let mut order: Vec<u32> = lps.iter().map(|l| l.index).collect();
    order.sort_unstable();
    spread_on(i, n, &order, order.len())
}

fn best_cores(lps: &[Lp]) -> Vec<u64> {
    if hybrid(lps) {
        let top = lps.iter().map(|l| l.class).max().unwrap_or(0);
        return core_masks(lps.iter().filter(|l| l.class == top));
    }
    let mut domains = domains(lps);
    match cache_domain(&domains) {
        Some(d) => domains.swap_remove(d).cores,
        None => core_masks(lps.iter()),
    }
}

fn reserve(lps: &[Lp]) -> Option<u64> {
    let want = (lps.len() / 4).max(2);
    let mut kept = 0u64;
    for core in best_cores(lps) {
        if kept.count_ones() as usize >= want {
            break;
        }
        kept |= core;
    }
    (lps.len() >= 3 * kept.count_ones() as usize).then_some(kept)
}

fn without(lps: &[Lp], mask: u64) -> Vec<Lp> {
    lps.iter().filter(|l| mask >> l.index & 1 == 0).copied().collect()
}

pub fn clamp_affinity(mask: u64, system: u64) -> Option<u64> {
    Some(mask & system).filter(|&m| m != 0)
}

#[cfg(windows)]
pub fn trim(pid: u32, t0: u64) -> Result<()> {
    let h = client(pid, t0, PROCESS_SET_QUOTA)?;
    // SAFETY: `h` is live with PROCESS_SET_QUOTA | PROCESS_QUERY_LIMITED_INFORMATION.
    unsafe { K32EmptyWorkingSet(*h) }
        .ok()
        .map_err(|e| AppError::Internal(tr!("Could not trim Roblox (process {pid}): {why}", pid = pid, why = e.message())))
}

#[cfg(not(windows))]
pub fn trim(pid: u32, t0: u64) -> Result<()> {
    client(pid, t0)?;
    log::debug!("trim of client {pid}: working set trimming isn't supported on Linux");
    Ok(())
}

#[cfg(not(windows))]
fn run_tool(program: &str, args: &[&str]) -> std::result::Result<(), String> {
    let out = std::process::Command::new(program).args(args).output().map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let status = out.status;
        Err(if err.is_empty() { format!("{program} exited with {status}") } else { err })
    }
}

#[cfg(not(windows))]
fn cpu_list_mask(list: &str) -> Option<u64> {
    let mut mask = 0u64;
    for part in list.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (start, end) = match part.split_once('-') {
            Some((a, b)) => (a.trim().parse::<u32>().ok()?, b.trim().parse::<u32>().ok()?),
            None => {
                let cpu = part.parse::<u32>().ok()?;
                (cpu, cpu)
            }
        };
        if end < start {
            return None;
        }
        for cpu in start..=end.min(63) {
            mask |= 1u64 << cpu;
        }
    }
    (mask != 0).then_some(mask)
}

#[cfg(not(windows))]
fn system_mask() -> u64 {
    if let Ok(text) = std::fs::read_to_string("/proc/self/status")
        && let Some(line) = text.lines().find(|line| line.starts_with("Cpus_allowed_list:"))
        && let Some(mask) = line.split_once(':').and_then(|(_, list)| cpu_list_mask(list.trim()))
    {
        return mask;
    }
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get()).min(64);
    if cores >= 64 { u64::MAX } else { (1u64 << cores) - 1 }
}

#[cfg(windows)]
fn set_affinity(pid: u32, t0: u64, mask: Option<u64>) -> Result<()> {
    let h = client(pid, t0, PROCESS_SET_INFORMATION)?;
    let (mut own, mut system) = (0usize, 0usize);
    // SAFETY: `h` is live with PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION; the out pointers are locals.
    unsafe { GetProcessAffinityMask(*h, &mut own, &mut system) }.map_err(|e| failed(pid, e))?;
    let mask = match mask {
        Some(m) => clamp_affinity(m, system as u64).ok_or_else(|| AppError::Invalid(tr!("None of those CPU cores exist here.")))?,
        None => system as u64,
    };
    // SAFETY: as above; `mask` is a subset of the system mask.
    unsafe { SetProcessAffinityMask(*h, mask as usize) }.map_err(|e| failed(pid, e))
}

#[cfg(not(windows))]
fn set_affinity(pid: u32, t0: u64, mask: Option<u64>) -> Result<()> {
    client(pid, t0)?;
    let system = system_mask();
    let mask = match mask {
        Some(m) => clamp_affinity(m, system).ok_or_else(|| AppError::Invalid(tr!("None of those CPU cores exist here.")))?,
        None => system,
    };
    let pid_s = pid.to_string();
    let mask_s = format!("{mask:#x}");
    run_tool("taskset", &["-p", &mask_s, &pid_s])
        .map_err(|e| AppError::Internal(tr!("Could not limit Roblox (process {pid}): {why}", pid = pid, why = e)))
}

#[cfg(windows)]
pub(crate) fn new_job() -> Result<Job> {
    // SAFETY: default security, no name; Owned closes the handle on drop.
    unsafe { CreateJobObjectW(None, PCWSTR::null()) }.map(|h| Job(unsafe { Owned::new(h) })).map_err(|e| AppError::Internal(e.message()))
}

#[cfg(not(windows))]
pub(crate) fn new_job() -> Result<Job> {
    Ok(Job { pid: 0 })
}

#[cfg(windows)]
pub(crate) fn set_cap(job: &Job, cap: Option<u8>) -> Result<()> {
    let info = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION {
        ControlFlags: match cap {
            Some(_) => JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
            None => JOB_OBJECT_CPU_RATE_CONTROL(0),
        },
        // In 1/100 of a percent of all processors.
        Anonymous: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0 { CpuRate: u32::from(cap.unwrap_or(100)) * 100 },
    };
    // SAFETY: `info` is a local of the size passed.
    unsafe {
        SetInformationJobObject(
            *job.0,
            JobObjectCpuRateControlInformation,
            (&raw const info).cast(),
            size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>() as u32,
        )
    }
    .map_err(|e| AppError::Internal(tr!("Could not set the CPU limit: {why}", why = e.message())))
}

#[cfg(not(windows))]
pub(crate) fn set_cap(job: &Job, cap: Option<u8>) -> Result<()> {
    if let Some(cap) = cap
        && !(1..=100).contains(&cap)
    {
        return Err(AppError::Internal(tr!("Could not set the CPU limit: {why}", why = "the limit must be between 1 and 100 %")));
    }
    if job.pid != 0 {
        let pid = job.pid;
        log::debug!("process {pid}: CPU cap {cap:?} stored; Linux has no per-process job rate control");
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tier {
    Eco,
    Normal,
    Boost,
}

impl Tier {
    fn of(l: &Limits) -> Tier {
        match (l.boost, l.eco) {
            (true, _) => Tier::Boost,
            (false, true) => Tier::Eco,
            (false, false) => Tier::Normal,
        }
    }
}

// A control mask of 0 is the documented way back to what the system manages; a control bit with its state bit
// clear is the documented way to opt out of throttling (HighQoS).
#[cfg(windows)]
fn set_tier(pid: u32, t0: u64, tier: Tier) -> Result<()> {
    let h = client(pid, t0, PROCESS_SET_INFORMATION)?;
    let throttling = |control: u32, state: u32| {
        let state = PROCESS_POWER_THROTTLING_STATE { Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION, ControlMask: control, StateMask: state };
        // SAFETY: `h` is live with PROCESS_SET_INFORMATION; `state` is a local of the size passed.
        unsafe { SetProcessInformation(*h, ProcessPowerThrottling, (&raw const state).cast(), size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32) }
    };
    let eco = tier == Tier::Eco;
    let memory = MEMORY_PRIORITY_INFORMATION { MemoryPriority: if eco { MEMORY_PRIORITY_VERY_LOW } else { MEMORY_PRIORITY_NORMAL } };
    // SAFETY: as above, for `memory`.
    let memory = unsafe { SetProcessInformation(*h, ProcessMemoryPriority, (&raw const memory).cast(), size_of::<MEMORY_PRIORITY_INFORMATION>() as u32) };
    match memory {
        Err(e) if eco => return Err(failed(pid, e)),
        Err(e) => log::warn!("process {pid}: memory priority not put back: {e}"),
        Ok(()) => {}
    }
    // In one call: each replaces both masks of the one before.
    let both = |mask: u32| throttling(mask, mask);
    let done = match tier {
        Tier::Eco => both(PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION).or_else(|e| {
            log::debug!("process {pid}: timer resolution requests not ignored: {e}");
            both(PROCESS_POWER_THROTTLING_EXECUTION_SPEED)
        }),
        Tier::Normal => both(0),
        Tier::Boost => throttling(PROCESS_POWER_THROTTLING_EXECUTION_SPEED, 0),
    };
    done.map_err(|e| failed(pid, e))?;
    let (class, gpu, io) = match tier {
        Tier::Eco => (BELOW_NORMAL_PRIORITY_CLASS, GPU_BELOW_NORMAL, IO_LOW),
        Tier::Normal => (NORMAL_PRIORITY_CLASS, GPU_NORMAL, IO_NORMAL),
        Tier::Boost => (ABOVE_NORMAL_PRIORITY_CLASS, GPU_ABOVE_NORMAL, IO_NORMAL),
    };
    // SAFETY: as above.
    unsafe { SetPriorityClass(*h, class) }.map_err(|e| failed(pid, e))?;
    let st = unsafe { D3DKMTSetProcessSchedulingPriorityClass(*h, gpu) };
    if st < 0 {
        log::debug!("process {pid}: GPU priority not set: {st:#x}");
    }
    let st = set_io_priority(*h, io);
    if st < 0 {
        log::debug!("process {pid}: disk priority not set: {st:#x}");
    }
    Ok(())
}

#[cfg(not(windows))]
fn set_tier(pid: u32, t0: u64, tier: Tier) -> Result<()> {
    client(pid, t0)?;
    let pid_s = pid.to_string();
    let nice = match tier {
        Tier::Eco => "10",
        Tier::Normal => "0",
        Tier::Boost => "-5",
    };
    if let Err(e) = run_tool("renice", &["-n", nice, "-p", &pid_s]) {
        if tier == Tier::Boost {
            log::debug!("process {pid}: boost priority not applied: {e}");
            if let Err(e) = run_tool("renice", &["-n", "0", "-p", &pid_s]) {
                log::debug!("process {pid}: priority not put back to normal: {e}");
            }
        } else {
            return Err(AppError::Internal(tr!("Could not limit Roblox (process {pid}): {why}", pid = pid, why = e)));
        }
    }
    let io = match tier {
        Tier::Eco => run_tool("ionice", &["-c", "3", "-p", &pid_s]),
        Tier::Normal | Tier::Boost => run_tool("ionice", &["-c", "2", "-n", "4", "-p", &pid_s]),
    };
    if let Err(e) = io {
        log::debug!("process {pid}: disk priority not set: {e}");
    }
    Ok(())
}

#[cfg(windows)]
fn set_io_priority(h: HANDLE, priority: u32) -> i32 {
    unsafe { NtSetInformationProcess(h, PROCESS_IO_PRIORITY, (&raw const priority).cast(), size_of::<u32>() as u32) }
}

#[cfg(windows)]
fn client(pid: u32, t0: u64, rights: PROCESS_ACCESS_RIGHTS) -> Result<Owned<HANDLE>> {
    let h = open(pid, rights | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE)
        .ok_or_else(|| AppError::Internal(tr!("Could not reach Roblox (process {pid}).", pid = pid)))?;
    if started(*h) != Some(t0) {
        return Err(AppError::Invalid(tr!("That client has closed.")));
    }
    Ok(h)
}

#[cfg(not(windows))]
fn client(pid: u32, t0: u64) -> Result<()> {
    if start_time(pid) == Some(t0) {
        Ok(())
    } else {
        Err(AppError::Invalid(tr!("That client has closed.")))
    }
}

#[cfg(windows)]
fn failed(pid: u32, e: windows::core::Error) -> AppError {
    AppError::Internal(tr!("Could not limit Roblox (process {pid}): {why}", pid = pid, why = e.message()))
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    #[cfg(windows)]
    use windows::Win32::Foundation::E_INVALIDARG;
    #[cfg(windows)]
    use windows::Win32::System::Threading::{GetPriorityClass, GetProcessInformation, PROCESS_QUERY_INFORMATION};

    use super::*;
    #[cfg(windows)]
    use crate::instances::process::NtQueryInformationProcess;
    use crate::instances::process::start_time;

    #[cfg(windows)]
    fn ping() -> (Child, u32, u64) {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let child = Command::new(std::path::Path::new(&root).join(r"System32\PING.EXE"))
            .args(["-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .creation_flags(0x0800_0000)
            .spawn()
            .unwrap();
        let (pid, t0) = (child.id(), start_time(child.id()).unwrap());
        (child, pid, t0)
    }

    #[cfg(not(windows))]
    fn ping() -> (Child, u32, u64) {
        let child = Command::new("sleep").arg("30").stdout(Stdio::null()).spawn().unwrap();
        let (pid, t0) = (child.id(), start_time(child.id()).unwrap());
        (child, pid, t0)
    }

    #[test]
    fn caps_and_frees_a_process() {
        let (mut child, pid, t0) = ping();
        let l = Limiter::new();
        let capped = Limits { cpu_cap: Some(15), eco: true, ..Limits::default() };
        l.apply("i", pid, t0, capped).unwrap();
        l.apply("i", pid, t0, Limits { cpu_cap: Some(50), ..Limits::default() }).unwrap();
        l.apply("i", pid, t0, Limits { affinity: Some(1), trim_every_min: Some(5), ..Limits::default() }).unwrap();
        assert_eq!(affinity(pid), 1);
        trim(pid, t0).unwrap();
        assert!(trim(pid, t0 - 10).is_err(), "a reused pid must not be trimmed");
        l.apply("i", pid, t0, Limits::default()).unwrap();
        assert_eq!(affinity(pid), system(), "back to every core");
        if system().count_ones() < 64 {
            assert!(set_affinity(pid, t0, Some(1 << 63)).is_err(), "only cores that don't exist");
        }
        assert!(l.apply("j", pid, t0 - 10, capped).is_err(), "a reused pid must not be limited");
        l.sync(&[]);
        assert!(l.applied.lock().unwrap().is_empty());
        l.apply("i", pid, t0, Limits { cpu_cap: Some(15), eco: true, affinity: Some(1), ..Limits::default() }).unwrap();
        l.release_all();
        assert_eq!(affinity(pid), system(), "every core again at exit");
        assert!(l.applied.lock().unwrap().is_empty());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[cfg(windows)]
    fn system() -> u64 {
        let (mut own, mut system) = (0usize, 0usize);
        // SAFETY: the pseudo handle of this process; the out pointers are locals.
        unsafe { GetProcessAffinityMask(windows::Win32::System::Threading::GetCurrentProcess(), &mut own, &mut system) }.unwrap();
        system as u64
    }

    #[cfg(windows)]
    fn affinity(pid: u32) -> u64 {
        let h = open(pid, PROCESS_QUERY_LIMITED_INFORMATION).unwrap();
        let (mut own, mut system) = (0usize, 0usize);
        // SAFETY: `h` is live with PROCESS_QUERY_LIMITED_INFORMATION; the out pointers are locals.
        unsafe { GetProcessAffinityMask(*h, &mut own, &mut system) }.unwrap();
        own as u64
    }

    #[cfg(not(windows))]
    fn parse_cpu_list(list: &str) -> u64 {
        let mut mask = 0u64;
        for part in list.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let (start, end) = match part.split_once('-') {
                Some((a, b)) => (a.trim().parse::<u32>().unwrap(), b.trim().parse::<u32>().unwrap()),
                None => {
                    let cpu = part.parse::<u32>().unwrap();
                    (cpu, cpu)
                }
            };
            for cpu in start..=end.min(63) {
                mask |= 1u64 << cpu;
            }
        }
        mask
    }

    #[cfg(not(windows))]
    fn affinity(pid: u32) -> u64 {
        let text = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        let line = text.lines().find(|line| line.starts_with("Cpus_allowed_list:")).unwrap();
        parse_cpu_list(line.split_once(':').unwrap().1.trim())
    }

    #[cfg(not(windows))]
    fn system() -> u64 {
        affinity(std::process::id())
    }

    // Before Windows 11 these can't be read back, though they are still set.
    #[cfg(windows)]
    fn throttling(pid: u32) -> Option<(u32, u32)> {
        let h = open(pid, PROCESS_QUERY_LIMITED_INFORMATION).unwrap();
        let mut s = PROCESS_POWER_THROTTLING_STATE { Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION, ControlMask: 0, StateMask: 0 };
        // SAFETY: `h` is live with that right; `s` is a local of the size passed.
        match unsafe { GetProcessInformation(*h, ProcessPowerThrottling, (&raw mut s).cast(), size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32) } {
            Err(e) if e.code() == E_INVALIDARG => None,
            r => {
                r.unwrap();
                Some((s.ControlMask, s.StateMask))
            }
        }
    }

    #[cfg(windows)]
    fn io_priority(h: HANDLE) -> u32 {
        let mut priority = u32::MAX;
        let st = unsafe { NtQueryInformationProcess(h, PROCESS_IO_PRIORITY, (&raw mut priority).cast(), size_of::<u32>() as u32, std::ptr::null_mut()) };
        assert!(st >= 0, "{st:#x}");
        priority
    }

    #[cfg(windows)]
    #[test]
    fn disk_priority_goes_low_and_back_to_normal() {
        let own = unsafe { windows::Win32::System::Threading::GetCurrentProcess() };
        assert!(set_io_priority(own, IO_LOW) >= 0);
        assert_eq!(io_priority(own), IO_LOW);
        assert!(set_io_priority(own, IO_NORMAL) >= 0);
        assert_eq!(io_priority(own), IO_NORMAL);
    }

    #[cfg(windows)]
    fn gpu_class(pid: u32) -> Option<i32> {
        let h = open(pid, PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION).unwrap();
        let mut class = -1;
        let st = unsafe { D3DKMTGetProcessSchedulingPriorityClass(*h, &mut class) };
        (st >= 0).then_some(class)
    }

    #[cfg(windows)]
    #[test]
    fn efficiency_mode_holds_and_goes_back_to_the_system() {
        let (mut child, pid, t0) = ping();
        set_tier(pid, t0, Tier::Eco).unwrap();
        let both = PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION;
        if let Some(masks) = throttling(pid) {
            assert_eq!(masks, (both, both));
        }
        assert!(matches!(gpu_class(pid), None | Some(GPU_BELOW_NORMAL)));
        let io = || io_priority(*open(pid, PROCESS_QUERY_INFORMATION).unwrap());
        assert_eq!(io(), IO_LOW);
        set_tier(pid, t0, Tier::Normal).unwrap();
        if let Some(masks) = throttling(pid) {
            assert_eq!(masks, (0, 0));
        }
        assert!(matches!(gpu_class(pid), None | Some(GPU_NORMAL)));
        assert_eq!(io(), IO_NORMAL);
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn boost_raises_a_client_and_a_restart_puts_it_back() {
        let (mut child, pid, t0) = ping();
        let l = Limiter::new();
        let priority = || unsafe { GetPriorityClass(*open(pid, PROCESS_QUERY_LIMITED_INFORMATION).unwrap()) };
        let io = || io_priority(*open(pid, PROCESS_QUERY_INFORMATION).unwrap());
        l.apply("i", pid, t0, Limits { eco: true, ..Limits::default() }).unwrap();
        l.apply("i", pid, t0, Limits { boost: true, ..Limits::default() }).unwrap();
        assert_eq!(l.in_force(), [("i".to_owned(), Limits { boost: true, ..Limits::default() })]);
        assert_eq!(priority(), ABOVE_NORMAL_PRIORITY_CLASS.0);
        if let Some(masks) = throttling(pid) {
            assert_eq!(masks, (PROCESS_POWER_THROTTLING_EXECUTION_SPEED, 0));
        }
        assert!(matches!(gpu_class(pid), None | Some(GPU_ABOVE_NORMAL)));
        assert_eq!(io(), IO_NORMAL);
        l.apply("i", pid, t0, Limits { eco: true, ..Limits::default() }).unwrap();
        assert_eq!(priority(), BELOW_NORMAL_PRIORITY_CLASS.0, "straight to efficiency mode");
        l.apply("i", pid, t0, Limits { boost: true, ..Limits::default() }).unwrap();
        reset_followed(pid, t0);
        assert_eq!(priority(), NORMAL_PRIORITY_CLASS.0);
        if let Some(masks) = throttling(pid) {
            assert_eq!(masks, (0, 0));
        }
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_followed_client_gets_its_efficiency_mode_and_cores_back() {
        let (mut child, pid, t0) = ping();
        Limiter::new().apply("i", pid, t0, Limits { eco: true, affinity: Some(1), ..Limits::default() }).unwrap();
        reset_followed(pid, t0);
        if let Some(masks) = throttling(pid) {
            assert_eq!(masks, (0, 0));
        }
        assert_eq!(affinity(pid), system());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn a_client_back_from_the_front_keeps_its_trim_schedule() {
        let now = Instant::now();
        assert_eq!(next_trim(now, None, Some(15)), now + FIRST_TRIM, "never trimmed");
        let an_hour_ago = now.checked_sub(Duration::from_secs(3600)).unwrap();
        assert_eq!(next_trim(now, Some(an_hour_ago), Some(15)), now + FIRST_TRIM, "overdue, but it settles first");
        assert_eq!(next_trim(now, Some(now), Some(15)), now + Duration::from_secs(15 * 60), "trimmed just now");
        assert_eq!(next_trim(now, Some(now), None), now + FIRST_TRIM);
    }

    #[test]
    fn one_trim_per_sync_and_the_first_after_settling() {
        let l = Limiter::new();
        let every = |m| Limits { trim_every_min: Some(m), ..Limits::default() };
        let now = Instant::now();
        {
            let mut map = l.applied.lock().unwrap();
            for (id, pid, limits) in [("a", 1, every(15)), ("b", 2, every(15)), ("off", 3, every(0)), ("none", 4, Limits::default())] {
                map.insert(id.to_owned(), Applied { limits, next_trim: now, ..Applied::new(pid, 1) });
            }
        }
        let first = l.due_trim(now).unwrap().0;
        let second = l.due_trim(now).unwrap().0;
        assert!(first != second && first <= 2 && second <= 2, "one each, one a call");
        assert_eq!(l.due_trim(now), None, "not again until its interval has passed");
        assert!(l.due_trim(now + Duration::from_secs(15 * 60)).is_some());

        let (mut child, pid, t0) = ping();
        let l = Limiter::new();
        l.apply("i", pid, t0, every(1)).unwrap();
        let now = Instant::now();
        assert_eq!(l.due_trim(now), None);
        assert_eq!(l.due_trim(now + FIRST_TRIM), Some((pid, t0)));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn memory_growth_trims_between_the_scheduled_ones() {
        const MB: u64 = 1024 * 1024;
        assert!(!grew(300 * MB, 200 * MB), "under 150 MB");
        assert!(grew(351 * MB, 200 * MB));
        assert!(!grew(1200 * MB, 1000 * MB), "under a quarter");
        assert!(grew(1251 * MB, 1000 * MB));

        let l = Limiter::new();
        let start = Instant::now();
        let every = Limits { trim_every_min: Some(15), ..Limits::default() };
        l.applied.lock().unwrap().insert("a".to_owned(), Applied { limits: every, next_trim: start + Duration::from_secs(3600), ..Applied::new(1, 1) });
        let at = |s: u64| start + Duration::from_secs(s);
        let busy = |_: &str, _: u32| false;
        let grown = |s: u64, mb: u64| l.grown_trim(at(s), busy, |_, _| Some(mb * MB));
        let settle = |s: u64, mb: u64| {
            assert_eq!(grown(s, mb), None);
            assert_eq!(grown(s + 60, mb), None);
            assert_eq!(l.applied.lock().unwrap()["a"].baseline, Some(mb * MB));
        };

        assert_eq!(grown(0, 900), None, "never trimmed yet: the schedule goes first");
        l.applied.lock().unwrap().get_mut("a").unwrap().trimmed(at(0), 15);
        assert_eq!(l.grown_trim(at(30), busy, |_, _| panic!("read while it gets its memory back")), None);

        for (s, mb) in [(60, 100), (70, 200), (80, 300), (90, 400), (100, 500), (110, 600), (120, 700)] {
            assert_eq!(grown(s, mb), None);
        }
        assert_eq!(l.applied.lock().unwrap()["a"].baseline, None);

        settle(130, 700);
        assert_eq!(l.grown_trim(at(195), busy, |_, _| panic!("read before the next look")), None);
        assert_eq!(grown(200, 850), None, "under a quarter");
        assert_eq!(grown(210, 850), None);
        assert_eq!(grown(220, 50), None);
        assert_eq!(l.applied.lock().unwrap()["a"].baseline, None);
        assert_eq!(grown(230, 900), None, "not growth");

        settle(240, 700);
        assert_eq!(grown(310, 1000), Some((1, 1)), "grown, 2 min after the last");
        assert_eq!(l.applied.lock().unwrap()["a"].gap, Duration::from_secs(240));

        settle(370, 700);
        assert_eq!(grown(440, 1000), None, "4 min, not 2");
        assert!(l.applied.lock().unwrap()["a"].regrew);
        assert_eq!(grown(550, 1000), Some((1, 1)));
        assert_eq!(l.applied.lock().unwrap()["a"].gap, Duration::from_secs(480));
        assert_eq!(l.applied.lock().unwrap()["a"].next_trim, at(550 + 15 * 60), "the schedule starts over");
        assert!(!l.applied.lock().unwrap()["a"].regrew);

        settle(610, 700);
        assert_eq!(grown(680, 1000), None);
        assert_eq!(l.due_trim(at(1450)), Some((1, 1)));
        assert_eq!(l.applied.lock().unwrap()["a"].gap, Duration::from_secs(480));
        assert_eq!(l.due_trim(at(2350)), Some((1, 1)));
        assert_eq!(l.applied.lock().unwrap()["a"].gap, TRIM_GAP);

        settle(2410, 700);
        assert_eq!(l.grown_trim(at(2480), |_, _| true, |_, _| panic!("free")), None);
        assert_eq!(l.applied.lock().unwrap()["a"].baseline, None);
        assert_eq!(l.grown_trim(at(2490), busy, |_, _| panic!("settling after the front")), None);

        l.applied.lock().unwrap().get_mut("a").unwrap().limits.trim_every_min = None;
        assert_eq!(l.grown_trim(at(9000), busy, |_, _| panic!("no trim set")), None);
    }

    #[test]
    fn a_refused_cap_keeps_the_other_limits_and_the_pin() {
        let (mut child, pid, t0) = ping();
        let l = Limiter::new();
        let bad = Limits { cpu_cap: Some(0), affinity: Some(1), trim_every_min: Some(5), eco: true, boost: false };
        assert!(l.apply("i", pid, t0, bad).is_err());
        assert_eq!(l.uncapped(), ["i"]);
        assert_eq!(affinity(pid), 1, "cores set all the same");
        {
            let map = l.applied.lock().unwrap();
            let a = &map["i"];
            assert!(a.limits.eco && a.limits.cpu_cap.is_none() && a.limits.trim_every_min == Some(5));
        }
        l.apply("i", pid, t0, Limits { cpu_cap: None, ..bad }).unwrap();
        assert!(l.uncapped().is_empty());
        assert!(l.apply("i", pid, t0, bad).is_err());
        l.apply("i", pid, t0, Limits { cpu_cap: Some(50), ..bad }).unwrap();
        assert!(l.uncapped().is_empty());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn affinity_masks_are_clamped() {
        assert_eq!(clamp_affinity(0b1111, 0b0011), Some(0b0011));
        assert_eq!(clamp_affinity(0b1100, 0b0011), None, "no such core");
        assert_eq!(clamp_affinity(0, u64::MAX), None);
        assert_eq!(clamp_affinity(u64::MAX, u64::MAX), Some(u64::MAX));
    }

    #[test]
    fn hybrid_spread_fills_e_cores_first() {
        let p = (0..12).map(|i| Lp { index: i, core: (i / 2 * 2) as u8, class: 1, llc: 0, l3: 0 });
        let e = (12..20).map(|i| Lp { index: i, core: i as u8, class: 0, llc: 0, l3: 0 });
        let lps: Vec<Lp> = p.chain(e).collect();
        let (order, e_count) = hybrid_order(&lps);
        assert_eq!(e_count, 8);
        assert_eq!(order, [12, 13, 14, 15, 16, 17, 18, 19, 0, 2, 4, 6, 8, 10, 1, 3, 5, 7, 9, 11]);

        let four: Vec<u64> = (0..4).map(|i| spread_on(i, 4, &order, e_count).unwrap()).collect();
        assert!(four.iter().all(|m| m.count_ones() == 2 && m & 0xFFF == 0), "E-cores only, two each");
        assert_eq!(four.iter().fold(0, |m, s| m | s), 0xFF << 12);
        assert_eq!(spread_on(0, 2, &order, e_count), Some(0b0101_0101 << 12), "two clients share all E-cores");

        let ten: Vec<u64> = (0..10).map(|i| spread_on(i, 10, &order, e_count).unwrap()).collect();
        assert_eq!(ten.iter().fold(0, |m, s| m | s), 0xF_FFFF);
        assert_eq!(ten.iter().map(|s| s.count_ones()).sum::<u32>(), 20, "no core twice");
        assert_eq!(ten[0], 1 << 12 | 1 << 4, "an E-core, then a P-core's first thread");
        assert_eq!(spread_on(0, 11, &order, e_count), None);
    }

    const MB: u32 = 1024 * 1024;

    fn amd(cores: u32, l3: &[u32]) -> Vec<Lp> {
        let per = 2 * cores / l3.len() as u32;
        (0..2 * cores).map(|i| Lp { index: i, core: (i / 2 * 2) as u8, class: 0, llc: (i / per * per) as u8, l3: l3[(i / per) as usize] }).collect()
    }

    fn whole_cores(from: u32, count: u32) -> Vec<u64> {
        (from..from + count).map(|c| 0b11 << (2 * c)).collect()
    }

    fn inside_one(mask: u64, domains: &[u64]) -> bool {
        domains.iter().any(|d| mask & !d == 0)
    }

    #[test]
    fn intel_hybrid_keeps_its_spread_and_names_p_cores_best() {
        let p = (0..16).map(|i| Lp { index: i, core: (i / 2 * 2) as u8, class: 1, llc: 0, l3: 36 * MB });
        let e = (16..32).map(|i| Lp { index: i, core: i as u8, class: 0, llc: 0, l3: 36 * MB });
        let mut lps: Vec<Lp> = p.chain(e).collect();
        assert_eq!(best_cores(&lps), whole_cores(0, 8));
        let (order, e_count) = hybrid_order(&lps);
        let before: Vec<Option<u64>> = (2..=17).flat_map(|n| (0..n).map(move |i| (i, n))).map(|(i, n)| spread_on(i, n, &order, e_count)).collect();
        let now = |lps: &[Lp]| (2..=17).flat_map(|n| (0..n).map(move |i| (i, n))).map(|(i, n)| share_on(i, n, lps)).collect::<Vec<_>>();
        assert_eq!(now(&lps), before);
        for l in lps.iter_mut().filter(|l| l.class == 0) {
            l.llc = 16;
        }
        assert_eq!(now(&lps), before, "an E-core island with its own cache changes nothing");
    }

    #[test]
    fn dual_ccd_x3d_keeps_clients_inside_one_ccd_and_names_the_cache_ccd_best() {
        let lps = amd(16, &[96 * MB, 32 * MB]);
        let (cache, plain) = (0xFFFF, 0xFFFF_0000);
        assert_eq!(cache_domain(&domains(&lps)), Some(0));
        assert_eq!(best_cores(&lps), whole_cores(0, 8));
        assert_eq!(share_on(0, 2, &lps), Some(plain), "the first client goes to the plain CCD");
        assert_eq!(share_on(1, 2, &lps), Some(cache));
        let three: Vec<u64> = (0..3).map(|i| share_on(i, 3, &lps).unwrap()).collect();
        assert_eq!(three, [0xFF << 16, cache, 0xFF << 24], "two of three on the plain CCD, whole cores");
        for n in 2..=16 {
            let all: Vec<u64> = (0..n).map(|i| share_on(i, n, &lps).unwrap()).collect();
            assert!(all.iter().all(|&m| m != 0 && inside_one(m, &[cache, plain])), "{n} clients never straddle");
            assert_eq!(all.iter().map(|m| m.count_ones()).sum::<u32>(), 32, "{n} clients use every thread once");
            assert!(all.iter().all(|m| m.count_ones() % 2 == 0), "{n} clients get whole cores");
        }
        assert_eq!(share_on(0, 17, &lps), None);
    }

    #[test]
    fn dual_ccd_without_extra_cache_splits_by_ccd_and_has_no_cache_ccd() {
        let lps = amd(16, &[32 * MB, 32 * MB]);
        assert_eq!(cache_domain(&domains(&lps)), None);
        assert_eq!(best_cores(&lps), whole_cores(0, 16));
        assert_eq!((share_on(0, 2, &lps), share_on(1, 2, &lps)), (Some(0xFFFF), Some(0xFFFF_0000)));
        let four: Vec<u64> = (0..4).map(|i| share_on(i, 4, &lps).unwrap()).collect();
        assert_eq!(four, [0xFF, 0xFF << 16, 0xFF00, 0xFF << 24]);
        let six: Vec<u64> = (0..6).map(|i| share_on(i, 6, &lps).unwrap()).collect();
        assert!(six.iter().all(|&m| inside_one(m, &[0xFFFF, 0xFFFF_0000])));
        assert_eq!(six.iter().fold(0, |m, s| m | s), u64::from(u32::MAX));
    }

    #[test]
    fn single_ccd_keeps_the_round_robin_and_names_the_first_cores_best() {
        let lps = amd(8, &[96 * MB]);
        assert_eq!(cache_domain(&domains(&lps)), None);
        assert_eq!(best_cores(&lps), whole_cores(0, 8));
        for n in 2..=9 {
            assert!((0..n).all(|i| share_on(i, n, &lps) == spread(i, n, 16)));
        }
    }

    #[test]
    fn a_cache_ccd_needs_to_be_clearly_bigger() {
        let sized = |l3: &[u32]| domains(&amd(16, l3));
        assert_eq!(cache_domain(&sized(&[32 * MB, 96 * MB])), Some(1));
        assert_eq!(cache_domain(&sized(&[32 * MB, 40 * MB])), None);
        assert_eq!(cache_domain(&sized(&[96 * MB, 0])), None, "an unknown size names nothing");
        assert_eq!(cache_domain(&sized(&[96 * MB, 96 * MB])), None);
    }

    #[test]
    fn the_cpu_topology_reads() {
        let n = std::thread::available_parallelism().map_or(1, |n| n.get());
        assert!(topology().as_ref().is_none_or(|t| t.len() <= n));
        assert!(efficiency_classes().len() <= 64);
        #[cfg(windows)]
        assert!(l3_caches().iter().all(|&(mask, size)| mask != 0 && size > 0));
    }

    #[test]
    fn auto_spread_shares_cores_round_robin() {
        assert_eq!(spread(0, 2, 8), Some(0b0101_0101));
        assert_eq!(spread(1, 2, 8), Some(0b1010_1010));
        assert_eq!(spread(0, 3, 6), Some(0b00_1001));
        assert_eq!((spread(2, 3, 4), spread(0, 3, 5), spread(4, 6, 4), spread(0, u32::MAX, 8)), (None, None, None, None));
        assert_eq!(spread(1, 32, 200), Some(0b10 | 1 << 33), "at most 64 cores");
        assert_eq!(spread(1, 33, 200), None);
        let all: Vec<u64> = (0..3).map(|i| spread(i, 3, 12).unwrap()).collect();
        assert_eq!(all.iter().fold(0, |m, s| m | s), 0xFFF);
        assert_eq!(all.iter().map(|s| s.count_ones()).sum::<u32>(), 12);
        assert_eq!(pin(2, 3, 4), 0b0100);
        assert_eq!(pin(0, 3, 4), 0b1001);
        assert_eq!((pin(0, 6, 4), pin(4, 6, 4), pin(5, 6, 4)), (1, 1, 2));
        assert_eq!(pin(63, 100, 200), 1 << 63, "at most 64 cores");
    }

    #[test]
    fn the_summary_says_what_was_done_to_a_client_and_when() {
        let now = Instant::now() + Duration::from_secs(1000);
        assert_eq!(
            summary(None, false, true, now),
            "CPU cap none, efficiency mode off, boost off, cores all, trim every off; limits last set never, last trimmed never; in a job from before a RoALT restart: false; in front or played: true"
        );
        let mut a = Applied::new(7, 9);
        a.limits = Limits { cpu_cap: Some(25), eco: true, affinity: Some(0xF), trim_every_min: Some(10), boost: false };
        (a.changed, a.trimmed_at) = (Some(now - Duration::from_secs(312)), Some(now - Duration::from_secs(4)));
        assert_eq!(
            summary(Some(&a), true, false, now),
            "CPU cap 25 %, efficiency mode on, boost off, cores 0xf, trim every 10 min; limits last set 312 s before, last trimmed 4 s before; in a job from before a RoALT restart: true; in front or played: false"
        );
    }

    #[test]
    fn a_client_sync_forgets_is_summed_up_once_while_the_tracker_waits_to_give_it_up() {
        let l = Limiter::new();
        let mut a = Applied::new(7, 9);
        a.limits.cpu_cap = Some(40);
        l.applied.lock().unwrap().insert("i".into(), a);
        l.mark_old_job(7);
        assert!(l.at_end("i", 7).starts_with("CPU cap 40 %") && l.at_end("i", 7).contains("restart: true"), "still running");
        for _ in 0..3 {
            l.sync(&[]);
        }
        assert!(l.applied.lock().unwrap().is_empty() && l.old_jobs.lock().unwrap().is_empty());
        let end = l.at_end("i", 7);
        assert!(end.starts_with("CPU cap 40 %") && end.contains("restart: true"), "{end}");
        assert!(l.at_end("i", 7).starts_with("CPU cap none"), "taken once");
        l.gone.lock().unwrap().insert("j".into(), (Instant::now() - GONE_FOR, "old".into()));
        l.sync(&[]);
        assert!(l.gone.lock().unwrap().is_empty());
    }

    #[test]
    fn a_failed_trim_comes_again_soon() {
        let limiter = Limiter::new();
        let mut a = Applied::new(7, 9);
        a.limits.trim_every_min = Some(60);
        let now = Instant::now();
        a.next_trim = now;
        limiter.applied.lock().unwrap().insert("i".into(), a);
        assert_eq!(limiter.due_trim(now), Some((7, 9)));
        assert_eq!(limiter.due_trim(now + TRIM_RETRY), None, "the next is an interval away");
        limiter.trim_failed(7, 9, now);
        assert_eq!(limiter.due_trim(now + TRIM_RETRY), Some((7, 9)), "sooner after a failure");
    }

    #[test]
    fn a_trim_is_followed_until_its_last_measurement() {
        let limiter = Limiter::new();
        let at = Instant::now();
        limiter.follows.lock().unwrap().push(TrimFollow { why: "test", pid: 1, t0: 2, at, done: 0 });
        let r = super::super::metrics::Reading { cpu: 0, memory: 2 << 20, working_set: 3 << 20, private: 5 << 20, read: 0, write: 0 };
        assert_eq!(memory_line(&r), "working set 3 MB, private working set 2 MB, commit 5 MB");
        let left = || limiter.follows.lock().unwrap().first().map(|f| f.done);
        limiter.follow_trims(at + Duration::from_secs(9), |_, _| Some(r));
        assert_eq!(left(), Some(0), "not yet");
        for (secs, done) in [(10, Some(1)), (60, Some(2)), (300, None)] {
            limiter.follow_trims(at + Duration::from_secs(secs), |_, _| Some(r));
            assert_eq!(left(), done, "at {secs} s");
        }
        limiter.follows.lock().unwrap().push(TrimFollow { why: "test", pid: 1, t0: 2, at, done: 0 });
        limiter.follow_trims(at + Duration::from_secs(10), |_, _| None);
        assert_eq!(left(), None);
    }

    #[test]
    fn the_fair_cap_divides_the_budget_above_a_floor() {
        assert_eq!(fair_cap(1, 8), 75);
        assert_eq!(fair_cap(3, 8), 25);
        assert_eq!(fair_cap(10, 8), 7);
        assert_eq!(fair_cap(50, 8), 4, "at least a quarter of a core: 3 % of 8 would be less");
        assert_eq!(fair_cap(50, 16), 2);
        assert_eq!(fair_cap(500, 64), 1, "never 0: Windows has no such rate");
        assert_eq!((fair_cap(0, 1), fair_cap(200, 1)), (75, 25));
    }

    #[test]
    fn adaptive_limits_background_clients_and_manual_ones_win() {
        let bg = Limits { cpu_cap: Some(25), eco: true, ..Limits::default() };
        let mut v = Settings { adaptive: crate::model::Adaptive { enabled: true, background: bg }, ..Settings::default() };
        let none = Limits::default();
        let mine = Limits { cpu_cap: Some(50), ..Limits::default() };
        assert_eq!(effective(none, false, &v, None, None), bg, "in the background");
        assert_eq!(effective(none, true, &v, None, None), none, "in front: lifted");
        assert_eq!(effective(mine, false, &v, None, None), Limits { cpu_cap: Some(50), eco: true, ..Limits::default() });
        let cores = Limits { affinity: Some(0b11), ..Limits::default() };
        assert_eq!(effective(cores, false, &v, None, None), Limits { cpu_cap: Some(25), eco: true, affinity: Some(0b11), ..Limits::default() });
        v.adaptive.enabled = false;
        assert_eq!(effective(mine, false, &v, None, None), mine, "adaptive off");
        assert_eq!(effective(none, false, &v, None, None), none, "off");

        v.trim_every_min = 15;
        let filled = effective(none, false, &v, Some(0b11), None);
        assert_eq!((filled.trim_every_min, filled.affinity), (Some(15), Some(0b11)));
        let own = Limits { trim_every_min: Some(0), affinity: Some(0b100), ..Limits::default() };
        assert_eq!(effective(own, false, &v, Some(0b11), None), own, "its own trim (off) and cores");

        assert_eq!(effective(none, true, &v, Some(0b11), Some(5)), none);
        assert_eq!(effective(mine, true, &v, Some(0b11), Some(5)), mine);

        assert_eq!(effective(none, false, &v, None, Some(5)).cpu_cap, Some(5));
        assert_eq!(effective(mine, false, &v, None, Some(5)).cpu_cap, Some(50));
        v.adaptive.enabled = true;
        assert_eq!(effective(none, false, &v, None, Some(5)).cpu_cap, Some(5));
        assert_eq!(effective(none, false, &v, None, Some(60)).cpu_cap, Some(25));

        v.auto_spread = true;
        let c = |id: &str, pid| (id.to_owned(), pid, 1, none);
        let no_own = HashMap::new();
        let lighter = Settings { adaptive: crate::model::Adaptive { enabled: true, background: Limits { cpu_cap: Some(10), ..none } }, ..v.clone() };
        let p = plan(&[c("a", 10), c("b", 20)], &v, None, cpu(4), &[], &[], &[], &HashMap::from([("b".to_owned(), lighter)]), false, &MainFirst::default());
        assert_eq!((p[0].3.cpu_cap, p[1].3.cpu_cap), (Some(25), Some(10)));
        let rule = crate::performance::Profile { adaptive: Some(crate::model::Adaptive { enabled: true, background: Limits { cpu_cap: Some(15), ..none } }), ..Default::default() };
        let ruled = crate::performance::layered(&v, Some(&rule), None).into_owned();
        let p = plan(&[c("a", 10), c("b", 20)], &v, None, cpu(4), &[], &[], &[], &HashMap::from([("a".to_owned(), ruled)]), false, &MainFirst::default());
        assert_eq!((p[0].3.cpu_cap, p[1].3.cpu_cap), (Some(15), Some(25)), "a game rule's background limits");
        let p = plan(&[c("a", 10), c("b", 20)], &v, Some(20), cpu(4), &[], &[], &[], &no_own, false, &MainFirst::default());
        assert_eq!(p[0].3, Limits { trim_every_min: Some(15), affinity: Some(0b0101), ..bg });
        assert_eq!(p[1].3, none);
        assert_eq!(plan(&[c("a", 10)], &v, None, cpu(4), &[], &[], &[], &no_own, false, &MainFirst::default())[0].3.affinity, None);

        v.fair_cap = true;
        let p = plan(&[c("a", 10), c("b", 20), c("c", 30)], &v, None, cpu(6), &[], &["b".to_owned()], &[], &no_own, false, &MainFirst::default());
        assert_eq!(p[0].3.cpu_cap, Some(25));
        assert_eq!(p[1].3, none);
        v.fair_cap = false;

        let three = [c("a", 10), c("b", 20), c("c", 30)];
        assert_eq!(plan(&three, &v, None, cpu(4), &[], &[], &[], &no_own, false, &MainFirst::default())[0].3.affinity, None);
        assert_eq!(plan(&three, &v, None, cpu(4), &[], &[], &["a".to_owned()], &no_own, false, &MainFirst::default())[0].3.affinity, Some(0b1001));

        v.mem_throttle = crate::model::MemThrottle { mb: 4_096, cpu_cap: 10 };
        let held = ["b".to_owned()];
        let p = plan(&[c("a", 10), c("b", 20)], &v, Some(20), cpu(4), &held, &[], &[], &no_own, false, &MainFirst::default());
        assert_eq!((p[0].3.cpu_cap, p[1].3.cpu_cap), (Some(25), Some(10)));
        let tight = Limits { cpu_cap: Some(5), ..none };
        assert_eq!(plan(&[("b".to_owned(), 20, 1, tight)], &v, None, cpu(4), &held, &[], &[], &no_own, false, &MainFirst::default())[0].3.cpu_cap, Some(5), "its own tighter cap");
        v.mem_throttle.mb = 0;
        assert_eq!(plan(&[c("b", 20)], &v, Some(20), cpu(4), &held, &[], &[], &no_own, false, &MainFirst::default())[0].3.cpu_cap, None, "off");
    }

    #[test]
    fn the_load_shield_tightens_only_the_clients_that_are_not_free() {
        for (n, cores) in [(1, 1), (1, 4), (2, 4), (7, 4), (7, 16), (40, 64), (u32::MAX, 2)] {
            let s = shield_cap(n, cores);
            assert!(s <= fair_cap(n, cores) && (1..=100).contains(&s));
            assert!(u32::from(s) >= FLOOR.div_ceil(cores).min(100));
        }
        let v = Settings::default();
        let none = Limits::default();
        let own = Limits { cpu_cap: Some(80), ..none };
        let clients = [("a".to_owned(), 10, 1, none), ("front".to_owned(), 20, 1, none), ("free".to_owned(), 30, 1, none), ("own".to_owned(), 40, 1, own)];
        let free = ["free".to_owned()];
        let off = plan(&clients, &v, Some(20), cpu(4), &[], &free, &[], &HashMap::new(), false, &MainFirst::default());
        let on = plan(&clients, &v, Some(20), cpu(4), &[], &free, &[], &HashMap::new(), true, &MainFirst::default());
        assert_eq!(off[0].3.cpu_cap, None);
        assert_eq!(on[0].3.cpu_cap, Some(shield_cap(4, 4)));
        assert_eq!(on[1..], off[1..], "front, free and own caps as they were");
        let mut fair = v.clone();
        fair.fair_cap = true;
        assert_eq!(plan(&clients, &fair, None, cpu(4), &[], &free, &[], &HashMap::new(), true, &MainFirst::default())[0].3.cpu_cap, Some(shield_cap(4, 4)), "tighter than the fair cap");
    }

    fn cpu(cores: u32) -> Cpu<'static> {
        Cpu { cores, lps: None }
    }

    fn c(id: &str, pid: u32) -> (String, u32, u64, Limits) {
        (id.to_owned(), pid, 1, Limits::default())
    }

    fn main_first(levels: &[(&str, u8, Option<u8>)]) -> MainFirst {
        let levels = levels.iter().map(|(id, level, cap)| ((*id).to_owned(), super::super::tuner::Lv { level: *level, cap: *cap })).collect();
        MainFirst { mains: vec!["main".to_owned()], loading: Vec::new(), levels: Arc::new(levels) }
    }

    #[test]
    fn the_main_runs_free_and_boosted_whatever_holds_the_others() {
        let bg = Limits { cpu_cap: Some(25), eco: true, ..Limits::default() };
        let v = Settings {
            fair_cap: true,
            adaptive: crate::model::Adaptive { enabled: true, background: bg },
            mem_throttle: crate::model::MemThrottle { mb: 4_096, cpu_cap: 10 },
            ..Settings::default()
        };
        let own = Limits { cpu_cap: Some(40), eco: true, trim_every_min: Some(5), affinity: Some(0b11), boost: false };
        let clients = [("main".to_owned(), 10, 1, own), c("alt", 20), c("front", 30)];
        let throttled = ["main".to_owned(), "alt".to_owned()];
        let p = plan(&clients, &v, Some(30), cpu(4), &throttled, &[], &[], &HashMap::new(), true, &main_first(&[]));
        assert_eq!(p[0].3, Limits { affinity: Some(0b11), boost: true, ..Limits::default() }, "its own cores, nothing else");
        assert_eq!(p[1].3.cpu_cap, Some(10));
        assert!(p.iter().skip(1).all(|x| !x.3.boost));
        let off = plan(&clients, &v, Some(30), cpu(4), &throttled, &[], &[], &HashMap::new(), true, &MainFirst::default());
        assert_eq!((off[0].3.cpu_cap, off[0].3.boost), (Some(10), false), "without Main first it is held like any other");
        let asked = [("alt".to_owned(), 20, 1, Limits { boost: true, ..Limits::default() })];
        assert!(!plan(&asked, &v, Some(20), cpu(4), &[], &[], &[], &HashMap::new(), false, &MainFirst::default())[0].3.boost, "only the main is boosted");
    }

    #[test]
    fn the_best_cores_are_kept_for_the_main_only_while_the_alts_have_room() {
        assert_eq!(reserve(&amd(8, &[32 * MB])), Some(0xF), "2 of 8 cores");
        assert_eq!(reserve(&amd(4, &[16 * MB])), Some(0b11));
        assert_eq!(reserve(&amd(2, &[8 * MB])), None, "too few to share");
        assert_eq!(reserve(&amd(16, &[96 * MB, 32 * MB])), Some(0xFF), "on the cache CCD");
        let p = (0..16).map(|i| Lp { index: i, core: (i / 2 * 2) as u8, class: 1, llc: 0, l3: 36 * MB });
        let e = (16..32).map(|i| Lp { index: i, core: i as u8, class: 0, llc: 0, l3: 36 * MB });
        let hybrid: Vec<Lp> = p.chain(e).collect();
        assert_eq!(reserve(&hybrid), Some(0xFF), "4 P-cores");
        for lps in [&amd(16, &[96 * MB, 32 * MB]), &hybrid] {
            let cpu = Cpu { cores: 32, lps: Some(lps) };
            for n in 1..=12 {
                let all: Vec<u64> = (0..n).map(|i| cpu.share(i, n, true).unwrap()).collect();
                assert!(all.iter().all(|&m| m != 0 && m & 0xFF == 0), "{n} alts off the best cores");
            }
        }
        let x3d = amd(16, &[96 * MB, 32 * MB]);
        assert!((0..6).all(|i| inside_one(Cpu { cores: 32, lps: Some(&x3d) }.share(i, 6, true).unwrap(), &[0xFFFF, 0xFFFF_0000])));

        let lps = amd(8, &[32 * MB]);
        let here = Cpu { cores: 16, lps: Some(&lps) };
        let mut v = Settings { auto_spread: true, ..Settings::default() };
        let fleet = |alts: u32| std::iter::once(c("main", 1)).chain((0..alts).map(|k| c(&format!("alt{k}"), 10 + k))).collect::<Vec<_>>();
        let four = fleet(4);
        let p = plan(&four, &v, None, here, &[], &[], &[], &HashMap::new(), false, &main_first(&[]));
        assert_eq!(p[0].3.affinity, None, "the main keeps every core");
        let alts: Vec<u64> = p[1..].iter().map(|x| x.3.affinity.unwrap()).collect();
        assert!(alts.iter().all(|m| m & 0xF == 0));
        assert_eq!(alts.iter().fold(0, |m, a| m | a), 0xFFF0);
        let p = plan(&fleet(7), &v, None, here, &[], &[], &[], &HashMap::new(), false, &main_first(&[]));
        assert_eq!(p[1].3.affinity, share_on(0, 7, &lps), "7 alts don't fit in 12 threads: the usual spread");
        let p = plan(&four, &v, None, here, &[], &[], &[], &HashMap::new(), false, &MainFirst::default());
        assert!(p.iter().any(|x| x.3.affinity.unwrap() & 0xF != 0), "nothing kept without a main");
        let uncapped = ["alt0".to_owned()];
        let p = plan(&four, &v, None, here, &[], &[], &uncapped, &HashMap::new(), false, &main_first(&[]));
        assert_eq!(p[1].3.affinity, Some(pin(0, 4, 16) & 0xFFF0), "a refused cap is pinned off the best cores too");
        v.auto_spread = false;
        let p = plan(&four, &v, None, here, &[], &[], &[], &HashMap::new(), false, &main_first(&[]));
        assert!(p[1..].iter().all(|x| x.3.affinity == Some(0xFFF0)), "no spread: every alt gets all the rest");
        assert!(plan(&four, &v, None, here, &[], &[], &[], &HashMap::new(), false, &MainFirst::default()).iter().all(|x| x.3.affinity.is_none()));
    }

    #[test]
    fn tuner_levels_hold_back_only_eligible_alts_and_compose_as_a_min() {
        let none = Limits::default();
        let mut v = Settings { auto_spread: true, ..Settings::default() };
        let own = |cpu_cap, affinity| Limits { cpu_cap, affinity, ..none };
        let clients = [
            c("main", 10),
            c("alt", 20),
            c("front", 30),
            c("free", 40),
            ("cap".to_owned(), 50, 1, own(Some(80), None)),
            ("cores".to_owned(), 60, 1, own(None, Some(0b1))),
            c("eco", 70),
            c("refused", 80),
        ];
        let free = ["free".to_owned()];
        let refused = ["refused".to_owned()];
        let mut levels: Vec<(&str, u8, Option<u8>)> = ["alt", "front", "free", "cap", "cores", "refused"].iter().map(|id| (*id, 2, Some(8))).collect();
        levels.push(("eco", 1, None));
        let calm = plan(&clients, &v, Some(30), cpu(16), &[], &free, &refused, &HashMap::new(), false, &main_first(&[]));
        let held = plan(&clients, &v, Some(30), cpu(16), &[], &free, &refused, &HashMap::new(), false, &main_first(&levels));
        assert_eq!(held[0], calm[0], "MAIN is never held back");
        assert_eq!(held[1].3, Limits { cpu_cap: Some(8), eco: true, ..calm[1].3 });
        assert!(calm[1].3.affinity.is_some() && held[6].3.affinity == calm[6].3.affinity, "eco leaves the cores as they were");
        assert_eq!(held[2..6], calm[2..6], "in front, free, its own cap, its own cores: left alone");
        assert_eq!(held[6].3, Limits { eco: true, ..calm[6].3 });
        assert_eq!(held[7].3, Limits { eco: true, ..calm[7].3 }, "a refused cap stays at eco");

        let alt = |v: &Settings, throttled: &[String], shield| plan(&clients, v, Some(30), cpu(16), throttled, &free, &refused, &HashMap::new(), shield, &main_first(&levels))[1].3.cpu_cap;
        v.mem_throttle = crate::model::MemThrottle { mb: 4_096, cpu_cap: 5 };
        assert_eq!(alt(&v, &["alt".to_owned()], false), Some(5), "the memory throttle is tighter");
        v.mem_throttle.mb = 0;
        v.fair_cap = true;
        assert_eq!((fair_cap(8, 16), alt(&v, &[], false)), (9, Some(8)), "tighter than the fair cap");
        assert_eq!((shield_cap(8, 16), alt(&v, &[], true)), (4, Some(4)), "the load shield is tighter");
    }

    #[cfg(windows)]
    #[test]
    fn the_lease_puts_base_caps_back_and_the_next_sync_reapplies() {
        use windows::Win32::System::JobObjects::QueryInformationJobObject;
        let rate = |l: &Limiter| {
            let map = l.applied.lock().unwrap();
            let mut info = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION::default();
            // SAFETY: `info` is a local of the size passed; the job is live.
            unsafe { QueryInformationJobObject(Some(*map["i"].job.as_ref().unwrap().0), JobObjectCpuRateControlInformation, (&raw mut info).cast(), size_of_val(&info) as u32, None) }.unwrap();
            let rate = unsafe { info.Anonymous.CpuRate };
            rate / 100
        };
        let (mut child, pid, t0) = ping();
        let l = Limiter::new();
        l.apply("i", pid, t0, Limits { cpu_cap: Some(10), ..Limits::default() }).unwrap();
        l.lease(&[("i".to_owned(), Some(30))]);
        let touched = super::super::tuner::restore_leased();
        assert_eq!(rate(&l), 30, "back on its base cap");
        assert_eq!(touched, [("i".to_owned(), Some(30))]);
        l.resync(&touched);
        l.apply("i", pid, t0, Limits { cpu_cap: Some(10), ..Limits::default() }).unwrap();
        assert_eq!(rate(&l), 10, "the Limiter knew the lease moved it, so the Tuner cap is set again");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn loading_alts_get_efficiency_mode_but_no_cap_while_a_main_runs() {
        let v = Settings { fair_cap: true, ..Settings::default() };
        let clients = [c("main", 10), c("loading", 20), c("front", 30)];
        let loading = ["loading".to_owned(), "front".to_owned()];
        let first = MainFirst { loading: loading.to_vec(), ..main_first(&[]) };
        let p = plan(&clients, &v, Some(30), cpu(4), &[], &loading, &[], &HashMap::new(), true, &first);
        assert_eq!(p[1].3, Limits { eco: true, ..Limits::default() });
        assert_eq!(p[2].3, Limits::default(), "in front: free");
        let before = plan(&clients, &v, Some(30), cpu(4), &[], &loading, &[], &HashMap::new(), true, &MainFirst::default());
        assert_eq!(before[1].3, Limits::default(), "free while it loads without a main");
    }

    #[test]
    fn throttle_cap_only_tightens() {
        assert_eq!((throttle_cap(None, 10), throttle_cap(Some(50), 10), throttle_cap(Some(5), 10)), (10, 10, 5));
    }
}
