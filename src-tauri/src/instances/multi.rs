// A new client creates the event `ROBLOX_singletonEvent` and closes the running one. Holding a mutex of
// exactly that name (no prefix, not owned) before it starts makes that creation fail.

#[cfg(windows)]
use std::collections::{BTreeSet, HashMap};
#[cfg(windows)]
use std::ffi::c_void;
#[cfg(windows)]
use std::fs::{File, OpenOptions};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
#[cfg(windows)]
use std::path::PathBuf;
#[cfg(not(windows))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
#[cfg(windows)]
use std::sync::MutexGuard;
#[cfg(windows)]
use std::time::{Duration, Instant};

#[cfg(windows)]
use windows::Win32::Foundation::{
    CompareObjectHandles, DUPLICATE_CLOSE_SOURCE, DUPLICATE_HANDLE_OPTIONS, DuplicateHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_HANDLE,
    GENERIC_READ, HANDLE, STATUS_INFO_LENGTH_MISMATCH,
};
#[cfg(windows)]
use windows::Win32::System::Memory::{FILE_MAP_READ, OpenFileMappingW};
#[cfg(windows)]
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, OpenEventW, OpenMutexW, OpenProcess, OpenSemaphoreW, OpenWaitableTimerW, PROCESS_DUP_HANDLE,
    SYNCHRONIZATION_SYNCHRONIZE,
};
#[cfg(windows)]
use windows::core::{HSTRING, Owned};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use super::{Transition, process, replaced};
#[cfg(windows)]
use crate::error::AppError;
use crate::error::Result;
use crate::model::{InstanceState, MultiHealth, MultiInstanceStatus};

pub const SINGLETON_NAME: &str = "ROBLOX_singletonEvent";

fn running() -> String {
    tr!("Roblox is already running. Close it (including its tray icon) or take it over so a new launch doesn't replace it.")
}

#[cfg(windows)]
fn elevated() -> String {
    tr!("Roblox's lock belongs to a program running as administrator (often Roblox started by a bootstrapper set to run as administrator). Close it, or turn that off.")
}

#[cfg(windows)]
const HOLDERS_FOR: Duration = Duration::from_secs(30);

#[cfg(windows)]
type Holders = std::result::Result<Vec<(u32, String)>, String>;

pub struct Multi {
    #[cfg(windows)]
    inner: Mutex<Option<Held>>,
    #[cfg(windows)]
    why: Mutex<Option<String>>,
    #[cfg(windows)]
    holders: Mutex<Option<(Instant, Holders)>>,
    #[cfg(not(windows))]
    enabled: AtomicBool,
    #[cfg(not(windows))]
    survivors: Mutex<Vec<(u32, u64)>>,
    launches: AtomicUsize,
}

#[cfg(windows)]
struct Held {
    _mutex: Singleton,
    files: Vec<File>,
    survivors: Vec<(u32, u64)>,
}

pub struct Launching<'a>(&'a Multi);

impl Drop for Launching<'_> {
    fn drop(&mut self) {
        self.0.launches.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(windows)]
struct Singleton {
    _handle: Owned<HANDLE>,
}

// SAFETY: a kernel handle is valid on any thread; it is only closed on drop, from any thread.
#[cfg(windows)]
unsafe impl Send for Singleton {}
// SAFETY: as above; `&Singleton` gives no access to the handle.
#[cfg(windows)]
unsafe impl Sync for Singleton {}

#[cfg(windows)]
impl Multi {
    pub fn new() -> Multi {
        Multi { inner: Mutex::new(None), launches: AtomicUsize::new(0), why: Mutex::new(None), holders: Mutex::new(None) }
    }

    pub fn enable(&self) -> Result<()> {
        self.take(SINGLETON_NAME)
    }

    pub fn take_over(&self) -> Result<()> {
        let mut pids: BTreeSet<u32> = process::roblox_processes().iter().map(|p| p.pid).collect();
        self.clear_holders_cache();
        if let Ok(extra) = find_holders(SINGLETON_NAME) {
            pids.extend(extra.into_iter().map(|(pid, _)| pid));
        }
        let pids: Vec<u32> = pids.into_iter().collect();
        self.take_over_at(SINGLETON_NAME, &pids)
    }

    pub fn clear_holders_cache(&self) {
        *self.holders.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn roblox_helper_holders(&self) -> Vec<(u32, Option<u64>)> {
        find_holders(SINGLETON_NAME)
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, exe)| process::is_roblox_helper(exe))
            .map(|(pid, _)| (pid, process::start_time(pid)))
            .collect()
    }

    pub fn disable(&self) {
        *self.held() = None;
        self.clear_holders_cache();
    }

    pub fn is_active(&self) -> bool {
        self.held().is_some()
    }

    pub fn lock_shared(&self) {
        self.lock_shared_at(&shared_files());
    }

    pub fn release_shared(&self) {
        if let Some(h) = self.held().as_mut() {
            h.files.clear();
        }
    }

    pub fn launching(&self, protect: bool) -> Launching<'_> {
        self.launching_at(protect, &shared_files())
    }

    pub fn release_if(&self, idle: impl FnOnce() -> bool) {
        if let Some(h) = self.held().as_mut()
            && !h.files.is_empty()
            && !self.in_flight()
            && !survivors_alive(h)
            && idle()
        {
            h.files.clear();
        }
    }

    pub fn in_flight(&self) -> bool {
        self.launches.load(Ordering::SeqCst) > 0
    }

    pub fn adopt(&self, clients: &[(u32, u64)]) {
        if let Some(h) = self.held().as_mut() {
            h.survivors.retain(|s| !clients.contains(s));
        }
    }

    pub fn has_survivors(&self) -> bool {
        self.held().as_mut().is_some_and(survivors_alive)
    }

    fn launching_at(&self, protect: bool, paths: &[PathBuf]) -> Launching<'_> {
        self.launches.fetch_add(1, Ordering::SeqCst);
        if protect && let Some(h) = self.held().as_mut() {
            relock(h, paths);
        }
        Launching(self)
    }

    fn lock_shared_at(&self, paths: &[PathBuf]) {
        if let Some(h) = self.held().as_mut() {
            relock(h, paths);
        }
    }

    pub fn status(&self, enabled: bool, protect_shared_login: bool) -> MultiInstanceStatus {
        self.status_at(SINGLETON_NAME, enabled, protect_shared_login)
    }

    fn status_at(&self, name: &str, enabled: bool, protect_shared_login: bool) -> MultiInstanceStatus {
        let active = self.is_active();
        let mut blocked_by: Vec<u32> =
            if active { Vec::new() } else { process::roblox_processes().iter().map(|p| p.pid).collect() };
        let message = if !enabled || active {
            None
        } else if !blocked_by.is_empty() {
            Some(running())
        } else {
            match self.holders(name) {
                Ok(h) if !h.is_empty() => {
                    blocked_by = h.iter().map(|(pid, _)| *pid).collect();
                    let names: Vec<String> = h.into_iter().map(|(pid, exe)| format!("{exe} ({pid})")).collect();
                    Some(tr!("Roblox's lock is held by {names}. Close it, or take it over.", names = names.join(", ")))
                }
                Err(why) => Some(why),
                Ok(_) => Some(self.why().clone().unwrap_or_else(|| tr!("Multi-instance isn't active yet."))),
            }
        };
        MultiInstanceStatus { enabled, active, protect_shared_login, blocked_by, message }
    }

    fn take(&self, name: &str) -> Result<()> {
        let mut held = self.held();
        if held.is_none() {
            let survivors = process::roblox_processes().iter().map(|p| (p.pid, p.start_time)).collect();
            let mutex = create_mutex(name);
            *self.why() = mutex.as_ref().err().map(AppError::message);
            *held = Some(Held { _mutex: mutex?, files: Vec::new(), survivors });
            self.clear_holders_cache();
        }
        Ok(())
    }

    fn holders(&self, name: &str) -> Holders {
        let mut cache = self.holders.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, h)) = cache.as_ref()
            && at.elapsed() < HOLDERS_FOR
        {
            return h.clone();
        }
        let h = find_holders(name);
        match &h {
            Ok(list) if !list.is_empty() => log::info!("multi-instance: Roblox's lock is held by {list:?}"),
            Err(e) => log::info!("multi-instance: who holds Roblox's lock can't be found: {e}"),
            Ok(_) => {}
        }
        if !matches!(&h, Ok(list) if list.is_empty()) {
            *cache = Some((Instant::now(), h.clone()));
        } else {
            *cache = None;
        }
        h
    }

    fn why(&self) -> MutexGuard<'_, Option<String>> {
        self.why.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn take_over_at(&self, name: &str, pids: &[u32]) -> Result<()> {
        if self.is_active() {
            return Ok(());
        }
        let suffix = format!("\\{name}");
        let table: Vec<Handle> = handle_table()?.into_iter().filter(|h| pids.contains(&h.pid)).collect();
        let mut failed = None;
        for &pid in pids {
            match close_in(pid, &table, &suffix) {
                Ok(n) => log::info!("multi-instance take-over: closed {n} singleton handle(s) in process {pid}"),
                Err(e) => {
                    log::warn!("multi-instance take-over: process {pid}: {e}");
                    failed.get_or_insert(e);
                }
            }
        }
        self.take(name).map_err(|e| match (e, failed) {
            (e, Some(f)) => {
                log::debug!("multi-instance take-over: {name} still taken: {e}");
                f
            }
            (AppError::Invalid(_), None) => AppError::Invalid(still_running()),
            (e, None) => e,
        })
    }

    fn held(&self) -> MutexGuard<'_, Option<Held>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(not(windows))]
impl Multi {
    pub fn new() -> Multi {
        Multi { enabled: AtomicBool::new(false), survivors: Mutex::new(Vec::new()), launches: AtomicUsize::new(0) }
    }

    // Sober gives every account its own profile directory, so there is no singleton object to hold.
    pub fn enable(&self) -> Result<()> {
        self.enabled.store(true, Ordering::SeqCst);
        let survivors = process::roblox_processes().iter().map(|p| (p.pid, p.start_time)).collect();
        *self.survivors.lock().unwrap_or_else(|e| e.into_inner()) = survivors;
        Ok(())
    }

    pub fn take_over(&self) -> Result<()> {
        self.enable()
    }

    pub fn clear_holders_cache(&self) {}

    pub fn roblox_helper_holders(&self) -> Vec<(u32, Option<u64>)> {
        Vec::new()
    }

    pub fn disable(&self) {
        self.enabled.store(false, Ordering::SeqCst);
        self.survivors.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub fn is_active(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    pub fn lock_shared(&self) {}

    pub fn release_shared(&self) {}

    pub fn launching(&self, _protect: bool) -> Launching<'_> {
        self.launches.fetch_add(1, Ordering::SeqCst);
        Launching(self)
    }

    pub fn release_if(&self, _idle: impl FnOnce() -> bool) {}

    pub fn in_flight(&self) -> bool {
        self.launches.load(Ordering::SeqCst) > 0
    }

    pub fn adopt(&self, clients: &[(u32, u64)]) {
        let mut survivors = self.survivors.lock().unwrap_or_else(|e| e.into_inner());
        survivors.retain(|s| !clients.contains(s));
    }

    pub fn has_survivors(&self) -> bool {
        let mut survivors = self.survivors.lock().unwrap_or_else(|e| e.into_inner());
        survivors.retain(|&(pid, t)| process::start_time(pid) == Some(t));
        !survivors.is_empty()
    }

    pub fn status(&self, enabled: bool, protect_shared_login: bool) -> MultiInstanceStatus {
        let active = self.is_active();
        let blocked_by: Vec<u32> = if active || !enabled {
            Vec::new()
        } else {
            process::roblox_processes().iter().map(|p| p.pid).collect()
        };
        let message = if !enabled || active {
            None
        } else if blocked_by.is_empty() {
            Some(tr!("Multi-instance isn't active yet."))
        } else {
            Some(running())
        };
        MultiInstanceStatus { enabled, active, protect_shared_login, blocked_by, message }
    }
}

impl Default for Multi {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(windows)]
fn relock(h: &mut Held, paths: &[PathBuf]) {
    if h.files.len() < paths.len() {
        h.files.clear();
        h.files = lock_files(paths);
    }
}

#[cfg(windows)]
fn survivors_alive(h: &mut Held) -> bool {
    h.survivors.retain(|&(pid, t)| process::start_time(pid) == Some(t));
    !h.survivors.is_empty()
}

// ERROR_ALREADY_EXISTS: another tool's mutex, which blocks clients too. ERROR_INVALID_HANDLE: another object
// type holds the name; a semaphore, timer or file mapping blocks Roblox's CreateEventW like a mutex, an Event
// is Roblox's (Windows reports this before checking access, so also an elevated one's). ERROR_ACCESS_DENIED:
// its creator runs as administrator.
#[cfg(windows)]
fn create_mutex(name: &str) -> Result<Singleton> {
    let hname = HSTRING::from(name);
    // SAFETY: CreateMutexW and Open*W only read the name; on success the handle is ours to close.
    let h = match unsafe { CreateMutexW(None, false, &hname) } {
        Ok(h) => h,
        Err(e) if e.code() == ERROR_INVALID_HANDLE.to_hresult() => {
            if let Some(h) = open_blocking_non_event(&hname) {
                log::info!("multi-instance: another program's non-event object holds {name}; it blocks clients the same way");
                h
            } else {
                // SAFETY: OpenEventW only reads the name; closed immediately if opened.
                return match unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &hname) } {
                    Ok(ev) => {
                        let _ = unsafe { Owned::new(ev) };
                        Err(AppError::Invalid(running()))
                    }
                    Err(ev_err) if ev_err.code() == ERROR_ACCESS_DENIED.to_hresult() => Err(AppError::Invalid(elevated())),
                    Err(ev_err) => {
                        log::info!("multi-instance: {name} is neither a mutex nor an openable event ({ev_err})");
                        Err(AppError::Invalid(running()))
                    }
                };
            }
        }
        // SAFETY: as above.
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, &hname) }
            .inspect(|_| log::info!("multi-instance: another program's mutex holds the name; it blocks clients the same way"))
            .map_err(|_| AppError::Invalid(elevated()))?,
        Err(e) => return Err(AppError::Internal(tr!("Could not take the multi-instance lock: {why}", why = e.message()))),
    };
    // SAFETY: as above.
    Ok(Singleton { _handle: unsafe { Owned::new(h) } })
}

#[cfg(windows)]
fn open_blocking_non_event(name: &HSTRING) -> Option<HANDLE> {
    // SAFETY: each Open*W only reads `name`; on success the returned handle is ours to close.
    unsafe {
        OpenSemaphoreW(SYNCHRONIZATION_SYNCHRONIZE, false, name)
            .or_else(|_| OpenWaitableTimerW(SYNCHRONIZATION_SYNCHRONIZE, false, name))
            .or_else(|_| OpenFileMappingW(FILE_MAP_READ.0, false, name))
            .ok()
    }
}

#[cfg(windows)]
fn still_running() -> String {
    tr!("Roblox's lock is still there after the take-over (a client may have just started). Close Roblox instead.")
}

// SystemExtendedHandleInformation, ObjectNameInformation, ObjectTypeInformation.
#[cfg(windows)]
const SYSTEM_EXTENDED_HANDLE_INFORMATION: u32 = 64;
#[cfg(windows)]
const OBJECT_NAME_INFORMATION: u32 = 1;
#[cfg(windows)]
const OBJECT_TYPE_INFORMATION: u32 = 2;

#[cfg(windows)]
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(class: u32, info: *mut c_void, len: u32, ret_len: *mut u32) -> i32;
    fn NtQueryObject(handle: HANDLE, class: u32, info: *mut c_void, len: u32, ret_len: *mut u32) -> i32;
}

// SYSTEM_HANDLE_TABLE_ENTRY_INFO_EX.
#[cfg(windows)]
#[repr(C)]
#[allow(dead_code)]
struct HandleEntry {
    object: *mut c_void,
    pid: usize,
    handle: usize,
    access: u32,
    backtrace: u16,
    type_index: u16,
    attributes: u32,
    reserved: u32,
}

// UNICODE_STRING (heads OBJECT_NAME_INFORMATION and OBJECT_TYPE_INFORMATION).
#[cfg(windows)]
#[repr(C)]
#[allow(dead_code)]
pub(super) struct UnicodeString {
    pub(super) length: u16,
    max: u16,
    pub(super) buffer: *const u16,
}

// `object` reads 0 where Windows hides kernel addresses from callers without admin rights (Windows 11 24H2).
#[cfg(windows)]
#[derive(Clone, Copy, Debug)]
struct Handle {
    pid: u32,
    value: usize,
    object: usize,
    type_index: u16,
}

#[cfg(windows)]
fn handle_table() -> Result<Vec<Handle>> {
    let mut size = 1usize << 20;
    loop {
        // u64s: SYSTEM_HANDLE_INFORMATION_EX needs pointer alignment.
        let mut buf = vec![0u64; size / 8];
        let mut need = 0u32;
        // SAFETY: `buf` is writable for the length given; `need` is a local.
        let st = unsafe {
            NtQuerySystemInformation(SYSTEM_EXTENDED_HANDLE_INFORMATION, buf.as_mut_ptr().cast(), size as u32, &mut need)
        };
        if st == STATUS_INFO_LENGTH_MISMATCH.0 {
            // The table grows between calls.
            size = (need as usize + (1 << 16)).max(size * 2);
            if size > 1 << 30 {
                return Err(AppError::Internal(tr!("The system's handle table is too large to read.")));
            }
            continue;
        }
        if st < 0 {
            return Err(AppError::Internal(tr!("Could not read the system's handle table (NTSTATUS {status}).", status = format!("{st:#x}"))));
        }
        // NumberOfHandles, Reserved, then the entries.
        let count = buf[0] as usize;
        if count.saturating_mul(size_of::<HandleEntry>()).saturating_add(16) > size {
            return Err(AppError::Internal(tr!("The system's handle table came back truncated.")));
        }
        // SAFETY: the kernel wrote `count` entries after the two-word header, inside `buf`; HandleEntry has its layout.
        let entries = unsafe { std::slice::from_raw_parts(buf.as_ptr().add(2).cast::<HandleEntry>(), count) };
        return Ok(entries
            .iter()
            .filter_map(|e| {
                let pid = u32::try_from(e.pid).ok()?;
                Some(Handle { pid, value: e.handle, object: e.object as usize, type_index: e.type_index })
            })
            .collect());
    }
}

// Only events and mutants are asked their name: asking a pipe or file can hang.
#[cfg(windows)]
fn close_in(pid: u32, table: &[Handle], suffix: &str) -> Result<usize> {
    // SAFETY: opens the process with the one right DuplicateHandle needs; closed on drop.
    let proc = unsafe { OpenProcess(PROCESS_DUP_HANDLE, false, pid) }
        // SAFETY: as above.
        .map(|h| unsafe { Owned::new(h) })
        .map_err(|e| {
            if e.code() == ERROR_ACCESS_DENIED.to_hresult() {
                AppError::Invalid(elevated())
            } else {
                AppError::Invalid(tr!("Windows wouldn't let RoALT into Roblox (process {pid}): {why}", pid = pid, why = e.message()))
            }
        })?;
    let mut closed = 0;
    for h in table.iter().filter(|h| h.pid == pid) {
        let source = HANDLE(h.value as *mut c_void);
        let Some(copy) = dup(*proc, h.value) else { continue };
        if !matches!(object_string(*copy, OBJECT_TYPE_INFORMATION).as_deref(), Some("Event" | "Mutant")) {
            continue;
        }
        if !object_string(*copy, OBJECT_NAME_INFORMATION).is_some_and(|n| n.ends_with(suffix)) {
            continue;
        }
        // The client may have closed `source` and reused its value: close it only while it names the object checked.
        let Some(again) = dup(*proc, h.value) else { continue };
        // SAFETY: both are our own handles.
        if !unsafe { CompareObjectHandles(*copy, *again) }.as_bool() {
            continue;
        }
        // SAFETY: closes `source` inside `proc` (DUPLICATE_CLOSE_SOURCE, no copy); no memory of the process is touched.
        let r = unsafe { DuplicateHandle(*proc, source, HANDLE::default(), std::ptr::null_mut(), 0, false, DUPLICATE_CLOSE_SOURCE) };
        match r {
            Ok(()) => closed += 1,
            Err(e) => log::warn!("multi-instance take-over: could not close a handle in process {pid}: {e}"),
        }
    }
    Ok(closed)
}

#[cfg(windows)]
fn dup(proc: HANDLE, value: usize) -> Option<Owned<HANDLE>> {
    let mut copy = HANDLE::default();
    // SAFETY: `proc` has PROCESS_DUP_HANDLE; a closed `value` just fails; the copy is ours, closed on drop.
    unsafe { DuplicateHandle(proc, HANDLE(value as *mut c_void), GetCurrentProcess(), &mut copy, 0, false, DUPLICATE_HANDLE_OPTIONS(0)) }.ok()?;
    // SAFETY: as above.
    Some(unsafe { Owned::new(copy) })
}

#[cfg(windows)]
fn find_holders(name: &str) -> Holders {
    let hname = HSTRING::from(name);
    // SAFETY: OpenEventW only reads the name; the handle is ours, closed on drop.
    let ours = match unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &hname) } {
        // SAFETY: as above.
        Ok(h) => unsafe { Owned::new(h) },
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => return Err(elevated()),
        Err(e) => {
            log::debug!("multi-instance: OpenEventW({name}) while finding holders: {e}");
            return Ok(Vec::new());
        }
    };
    let table = handle_table().map_err(|e| e.message())?;
    let Some(mine) = table.iter().find(|h| h.pid == std::process::id() && h.value == ours.0 as usize).copied() else {
        return Ok(Vec::new());
    };
    let pids = holding(&table, mine, *ours, mine.object != 0);
    if pids.is_empty() {
        // Still there: held by a process Windows won't let us inspect (elevated, protected, or addresses hidden on 24H2).
        drop(ours);
        // SAFETY: as above.
        return match unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &hname) } {
            Ok(h) => {
                let _ = unsafe { Owned::new(h) };
                let hidden = process::unreadable_roblox_pids();
                if !hidden.is_empty() {
                    log::info!("multi-instance: {name} is held by unreadable Roblox process(es) {hidden:?}");
                } else {
                    log::info!("multi-instance: {name} exists, but no accessible process holds it (elevated or protected)");
                }
                Err(elevated())
            }
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => Err(elevated()),
            Err(_) => Ok(Vec::new()),
        };
    }
    Ok(pids.into_iter().map(|pid| (pid, process::exe_name(pid).unwrap_or_else(|| tr!("process {pid}", pid = pid)))).collect())
}

#[cfg(windows)]
fn holding(table: &[Handle], mine: Handle, ours: HANDLE, by_address: bool) -> BTreeSet<u32> {
    let others = table.iter().filter(|h| !(h.pid == mine.pid && h.value == mine.value));
    if by_address {
        return others.filter(|h| h.object == mine.object).map(|h| h.pid).collect();
    }
    let mut procs: HashMap<u32, Option<Owned<HANDLE>>> = HashMap::new();
    let mut pids = BTreeSet::new();
    for h in others.filter(|h| h.type_index == mine.type_index) {
        if pids.contains(&h.pid) {
            continue;
        }
        // SAFETY: opens the process with the one right DuplicateHandle needs; closed on drop.
        let proc = procs.entry(h.pid).or_insert_with(|| unsafe { OpenProcess(PROCESS_DUP_HANDLE, false, h.pid) }.ok().map(|p| unsafe { Owned::new(p) }));
        // SAFETY: both are our own handles.
        if let Some(proc) = proc
            && dup(**proc, h.value).is_some_and(|copy| unsafe { CompareObjectHandles(ours, *copy) }.as_bool())
        {
            pids.insert(h.pid);
        }
    }
    pids
}

#[cfg(windows)]
fn object_string(h: HANDLE, class: u32) -> Option<String> {
    let mut buf = vec![0u64; 512];
    let mut len = 0u32;
    // SAFETY: `h` is our own handle; `buf` is writable and pointer-aligned for the length given.
    let st = unsafe { NtQueryObject(h, class, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut len) };
    if st < 0 {
        return None;
    }
    // SAFETY: on success both classes start with a UNICODE_STRING whose buffer points into `buf`, alive here.
    unsafe {
        let us = &*buf.as_ptr().cast::<UnicodeString>();
        if us.buffer.is_null() {
            return Some(String::new());
        }
        Some(String::from_utf16_lossy(std::slice::from_raw_parts(us.buffer, usize::from(us.length) / 2)))
    }
}

// OPEN_ALWAYS through std: `write` lets it create the file, `access_mode` keeps it read-only, nothing is truncated.
#[cfg(windows)]
fn lock_files(paths: &[PathBuf]) -> Vec<File> {
    paths
        .iter()
        .filter_map(|p| {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            match OpenOptions::new().write(true).create(true).access_mode(GENERIC_READ.0).share_mode(0).open(p) {
                Ok(f) => Some(f),
                Err(e) => {
                    log::warn!("could not lock {}: {e}", p.display());
                    None
                }
            }
        })
        .collect()
}

#[cfg(windows)]
fn shared_files() -> Vec<PathBuf> {
    let Some(base) = std::env::var_os("LOCALAPPDATA") else {
        log::warn!("LOCALAPPDATA not set: shared Roblox login files not locked");
        return Vec::new();
    };
    let dir = PathBuf::from(base).join("Roblox").join("LocalStorage");
    vec![dir.join("RobloxCookies.dat"), dir.join("appStorage.json")]
}

const BUILDS_KEY: &str = "multi_builds";
const BUILDS_KEPT: usize = 5;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct BuildRec {
    version: String,
    ok: u32,
    replaced: u32,
    last_ok: bool,
    at: i64,
}

enum Obs {
    Ok(u32),
    Replaced,
}

fn merged(mut recs: Vec<BuildRec>, version: &str, obs: Obs, now: i64) -> Vec<BuildRec> {
    let i = recs.iter().position(|r| r.version == version).unwrap_or_else(|| {
        recs.push(BuildRec { version: version.to_owned(), ok: 0, replaced: 0, last_ok: false, at: now });
        recs.len() - 1
    });
    let r = &mut recs[i];
    r.at = now;
    match obs {
        Obs::Ok(n) => (r.ok, r.last_ok) = (r.ok.max(n), true),
        Obs::Replaced => (r.replaced, r.last_ok) = (r.replaced + 1, false),
    }
    recs.sort_by_key(|r| std::cmp::Reverse(r.at));
    recs.truncate(BUILDS_KEPT);
    recs
}

fn health_of(recs: &[BuildRec], version: Option<&str>) -> MultiHealth {
    match version.and_then(|v| recs.iter().find(|r| r.version == v)) {
        Some(r) if r.replaced > 0 && !r.last_ok => MultiHealth::Broken,
        Some(r) if r.ok >= 2 && r.last_ok => MultiHealth::Ok { clients: r.ok },
        _ => MultiHealth::Untested,
    }
}

fn builds(db: &crate::storage::Db) -> Vec<BuildRec> {
    db.setting_value(BUILDS_KEY).ok().flatten().and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_default()
}

pub fn health(db: &crate::storage::Db, version: Option<&str>) -> MultiHealth {
    health_of(&builds(db), version)
}

fn version_of(pid: u32) -> Option<String> {
    process::exe_path(pid).and_then(|e| crate::launcher::update::installed_version(&e))
}

pub fn note(app: &AppHandle, moved: &[Transition]) {
    let s = app.state::<crate::App>();
    if moved.is_empty() || !s.multi.is_active() {
        return;
    }
    for t in moved {
        let (b, a) = (&t.before, &t.after);
        let seen = if a.state == InstanceState::InGame && b.state != InstanceState::InGame {
            let together = s.tracker.list().iter().filter(|i| i.state == InstanceState::InGame).count() as u32;
            if together < 2 {
                continue;
            }
            version_of(a.pid).map(|v| (v, Obs::Ok(together)))
        } else if a.state == InstanceState::Exited && b.state != InstanceState::Exited && a.note.as_deref() == Some(replaced().as_str()) {
            let newest = s.tracker.list().into_iter().filter(|i| i.state != InstanceState::Exited).max_by_key(|i| i.started_at);
            newest
                .and_then(|i| version_of(i.pid))
                .or_else(|| crate::launcher::update::installed_version(&crate::launcher::client::find().ok()?.path))
                .map(|v| (v, Obs::Replaced))
        } else {
            None
        };
        let Some((version, obs)) = seen else { continue };
        let recs = builds(&s.db);
        let before = health_of(&recs, Some(&version));
        let recs = merged(recs, &version, obs, crate::commands::now_ms());
        let after = health_of(&recs, Some(&version));
        if after == before {
            continue;
        }
        let saved = serde_json::to_string(&recs).map_err(|e| e.to_string()).and_then(|raw| s.db.set_setting_value(BUILDS_KEY, Some(&raw)).map_err(|e| e.to_string()));
        if let Err(e) = saved {
            log::warn!("could not record multi-instance on {version}: {e}");
            continue;
        }
        log::info!("multi-instance on {version}: {after:?}");
        crate::launcher::update::publish(app);
        if after == MultiHealth::Broken && recs.iter().any(|r| r.version == version && r.replaced == 1) {
            crate::discord::notify(app, crate::discord::Event::MultiBroken { version });
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use windows::Win32::Foundation::ERROR_SHARING_VIOLATION;
    #[cfg(windows)]
    use windows::Win32::System::Threading::{CreateEventW, CreateSemaphoreW, CreateWaitableTimerW};

    use super::*;

    #[cfg(windows)]
    fn test_name() -> String {
        format!("RoALT_test_singleton_{}", uuid::Uuid::new_v4())
    }

    #[cfg(windows)]
    fn event(name: &str) -> windows::core::Result<Owned<HANDLE>> {
        // SAFETY: CreateEventW only reads the name; the handle is closed on drop.
        unsafe { CreateEventW(None, false, false, &HSTRING::from(name)).map(|h| Owned::new(h)) }
    }

    #[cfg(windows)]
    #[test]
    fn holds_and_releases_the_name() {
        let name = test_name();
        let (a, b) = (Multi::new(), Multi::new());
        assert!(!a.status(false, false).active && a.status(false, false).message.is_none());
        a.take(&name).unwrap();
        assert!(a.is_active());
        let s = a.status(true, true);
        assert!(s.active && s.blocked_by.is_empty() && s.message.is_none() && s.protect_shared_login);
        assert_eq!(event(&name).unwrap_err().code(), ERROR_INVALID_HANDLE.to_hresult());
        b.take(&name).unwrap();
        assert!(b.is_active());
        a.disable();
        b.disable();
        assert!(!a.is_active() && !b.is_active());
        event(&name).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn an_existing_event_means_roblox_runs() {
        let name = test_name();
        let _roblox = event(&name).unwrap();
        let m = Multi::new();
        let err = m.take(&name).unwrap_err();
        assert!(matches!(err, AppError::Invalid(ref s) if *s == running()), "{err}");
        assert!(!m.is_active());
    }

    #[cfg(windows)]
    #[test]
    fn an_existing_semaphore_or_timer_counts_as_held() {
        let sem_name = test_name();
        // SAFETY: CreateSemaphoreW only reads the name; handle closed on drop.
        let sem = unsafe { Owned::new(CreateSemaphoreW(None, 1, 1, &HSTRING::from(&sem_name)).unwrap()) };
        let m = Multi::new();
        m.take(&sem_name).unwrap();
        assert!(m.is_active());
        drop(sem);
        assert_eq!(event(&sem_name).unwrap_err().code(), ERROR_INVALID_HANDLE.to_hresult());
        m.disable();
        event(&sem_name).unwrap();

        let timer_name = test_name();
        // SAFETY: CreateWaitableTimerW only reads the name; handle closed on drop.
        let timer = unsafe { Owned::new(CreateWaitableTimerW(None, false, &HSTRING::from(&timer_name)).unwrap()) };
        let m2 = Multi::new();
        m2.take(&timer_name).unwrap();
        assert!(m2.is_active());
        drop(timer);
        assert_eq!(event(&timer_name).unwrap_err().code(), ERROR_INVALID_HANDLE.to_hresult());
        m2.disable();
        event(&timer_name).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn empty_holders_lookup_is_not_cached() {
        let name = test_name();
        let m = Multi::new();
        assert!(m.holders(&name).unwrap().is_empty());
        let _roblox = event(&name).unwrap();
        let found = m.holders(&name).unwrap();
        assert_eq!(found.iter().map(|h| h.0).collect::<Vec<_>>(), [std::process::id()]);
    }

    #[cfg(windows)]
    #[test]
    fn says_why_the_lock_was_not_taken() {
        let name = test_name();
        let roblox = event(&name).unwrap();
        let m = Multi::new();
        assert!(m.take(&name).is_err());
        assert_eq!(m.why().as_deref(), Some(&*running()));
        drop(roblox);
        m.take(&name).unwrap();
        assert!(m.why().is_none(), "held: no reason left");
        m.disable();
    }

    #[cfg(windows)]
    #[test]
    fn finds_who_holds_the_event() {
        let name = test_name();
        let _roblox = event(&name).unwrap();
        let me = std::process::id();
        let found = find_holders(&name).unwrap();
        assert_eq!(found.iter().map(|h| h.0).collect::<Vec<_>>(), [me]);
        assert!(found[0].1.to_ascii_lowercase().ends_with(".exe"), "{found:?}");

        // SAFETY: as in `find_holders`.
        let ours = unsafe { Owned::new(OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &HSTRING::from(&name)).unwrap()) };
        let table = handle_table().unwrap();
        let mine = *table.iter().find(|h| h.pid == me && h.value == ours.0 as usize).unwrap();
        assert_eq!(holding(&table, mine, *ours, false), BTreeSet::from([me]));
        if mine.object != 0 {
            assert_eq!(holding(&table, mine, *ours, true), BTreeSet::from([me]));
        }

        assert!(find_holders(&test_name()).unwrap().is_empty());
        let other = test_name();
        let tool = Multi::new();
        tool.take(&other).unwrap();
        assert!(find_holders(&other).unwrap().is_empty());
        tool.disable();

        let m = Multi::new();
        assert!(m.take(&name).is_err());
        let s = m.status_at(&name, true, false);
        if process::roblox_processes().is_empty() {
            assert_eq!(s.blocked_by, [me]);
            assert!(s.message.as_deref().is_some_and(|t| t.contains(&found[0].1)), "{s:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn take_over_closes_the_event_in_its_owner_only() {
        let (name, other) = (test_name(), test_name());
        // The take-over closes this handle inside our own process.
        std::mem::forget(event(&name).unwrap());
        let _kept = event(&other).unwrap();
        let m = Multi::new();
        assert!(m.take(&name).is_err());
        m.take_over_at(&name, &[std::process::id()]).unwrap();
        assert!(m.is_active());
        assert!(matches!(create_mutex(&other), Err(AppError::Invalid(ref s)) if *s == running()));
        m.disable();
        let _roblox = event(&name).unwrap();
        let err = Multi::new().take_over_at(&name, &[]).unwrap_err();
        assert!(matches!(err, AppError::Invalid(ref s) if *s == still_running()), "{err}");
    }

    #[cfg(windows)]
    #[test]
    fn survivors_count_only_while_they_run() {
        let m = Multi::new();
        m.take(&test_name()).unwrap();
        let mut child = std::process::Command::new("PING.EXE")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let t = process::start_time(child.id()).unwrap();
        m.held().as_mut().unwrap().survivors = vec![(child.id(), t), (child.id(), t - 5)];
        assert!(m.has_survivors());
        assert_eq!(m.held().as_ref().unwrap().survivors.len(), 1);
        m.adopt(&[(child.id(), t)]);
        assert!(!m.has_survivors(), "followed again: RoALT's own");
        m.held().as_mut().unwrap().survivors = vec![(child.id(), t)];
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!m.has_survivors());
        m.disable();
    }

    #[cfg(windows)]
    #[test]
    fn locks_shared_files_while_held_and_creates_missing_ones() {
        let dir = std::env::temp_dir().join(format!("roalt-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("RobloxCookies.dat");
        std::fs::write(&file, b"{}").unwrap();
        let missing = dir.join("LocalStorage").join("appStorage.json");
        let files = [file.clone(), missing.clone()];
        let locked = |p: &PathBuf| File::open(p).unwrap_err().raw_os_error() == Some(ERROR_SHARING_VIOLATION.0 as i32);

        let m = Multi::new();
        m.lock_shared_at(&files);
        File::open(&file).unwrap();
        let name = test_name();
        m.take(&name).unwrap();
        m.held().as_mut().unwrap().survivors.clear();
        m.lock_shared_at(&files);
        assert!(locked(&file) && locked(&missing));
        m.lock_shared_at(&files);
        assert!(locked(&file) && locked(&missing));
        let other = Multi::new();
        other.take(&test_name()).unwrap();
        other.lock_shared_at(&files);
        assert!(other.is_active());

        let launch = m.launching_at(true, &files);
        m.release_if(|| true);
        assert!(locked(&file));
        drop(launch);
        m.release_if(|| false);
        assert!(locked(&file));
        m.release_if(|| true);
        File::open(&file).unwrap();
        let launch = m.launching_at(false, &files);
        m.disable();
        m.take(&name).unwrap();
        m.held().as_mut().unwrap().survivors.clear();
        assert!(m.in_flight());
        drop(launch);
        assert!(!m.in_flight());
        m.lock_shared_at(&files);

        m.release_shared();
        assert_eq!(std::fs::read(&file).unwrap(), b"{}");
        assert!(m.is_active());
        m.lock_shared_at(&files);
        assert!(locked(&file));
        m.disable();
        File::open(&file).unwrap();
        other.disable();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn enables_immediately_and_reports_healthy() {
        let m = Multi::new();
        assert!(!m.is_active());
        m.enable().unwrap();
        assert!(m.is_active());
        let s = m.status(true, true);
        assert!(s.enabled && s.active && s.protect_shared_login && s.blocked_by.is_empty() && s.message.is_none());
        let launch = m.launching(true);
        assert!(m.in_flight());
        drop(launch);
        assert!(!m.in_flight());
        m.disable();
        assert!(!m.is_active());
        let off = m.status(false, false);
        assert!(!off.enabled && !off.active && off.message.is_none());
    }

    fn rec(version: &str, ok: u32, replaced: u32, last_ok: bool, at: i64) -> BuildRec {
        BuildRec { version: version.into(), ok, replaced, last_ok, at }
    }

    #[test]
    fn merged_keeps_the_most_seen_together_and_the_last_outcome() {
        let recs = merged(Vec::new(), "version-a", Obs::Ok(4), 1);
        assert_eq!(recs, vec![rec("version-a", 4, 0, true, 1)]);
        let recs = merged(recs, "version-a", Obs::Ok(2), 2);
        assert_eq!(recs, vec![rec("version-a", 4, 0, true, 2)], "never lowered");
        let recs = merged(recs, "version-a", Obs::Replaced, 3);
        assert_eq!(recs, vec![rec("version-a", 4, 1, false, 3)]);
        let recs = merged(vec![rec("version-a", 4, 1, false, 3), rec("version-b", 2, 0, true, 1)], "version-a", Obs::Ok(3), 4);
        assert_eq!(recs[1], rec("version-b", 2, 0, true, 1), "another build untouched");
        let many: Vec<BuildRec> = (0..5).map(|i| rec(&format!("version-{i}"), 2, 0, true, i)).collect();
        let recs = merged(many, "version-new", Obs::Ok(2), 10);
        assert_eq!(recs.len(), 5);
        assert_eq!(recs[0].version, "version-new");
        assert!(recs.iter().all(|r| r.version != "version-0"), "the oldest goes");
    }

    #[test]
    fn health_reads_the_build_asked_for() {
        assert_eq!(health_of(&[], Some("version-a")), MultiHealth::Untested);
        let one = merged(Vec::new(), "version-a", Obs::Ok(1), 1);
        assert_eq!(health_of(&one, Some("version-a")), MultiHealth::Untested);
        let two = merged(Vec::new(), "version-a", Obs::Ok(2), 1);
        assert_eq!(health_of(&two, None), MultiHealth::Untested);
        assert_eq!(health_of(&two, Some("version-b")), MultiHealth::Untested);
        assert_eq!(health_of(&two, Some("version-a")), MultiHealth::Ok { clients: 2 });
        let broken = merged(two, "version-a", Obs::Replaced, 2);
        assert_eq!(health_of(&broken, Some("version-a")), MultiHealth::Broken);
        let back = merged(broken, "version-a", Obs::Ok(3), 3);
        assert_eq!(health_of(&back, Some("version-a")), MultiHealth::Ok { clients: 3 });
        let again = merged(back, "version-a", Obs::Replaced, 4);
        assert_eq!(health_of(&again, Some("version-a")), MultiHealth::Broken);
        assert_eq!(again[0].replaced, 2, "only the first Broken alerts Discord");
        let replaced_first = merged(Vec::new(), "version-c", Obs::Replaced, 1);
        assert_eq!(health_of(&replaced_first, Some("version-c")), MultiHealth::Broken);
    }
}
