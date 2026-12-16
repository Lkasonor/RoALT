// Handles stay short-lived and limited: Roblox's anti-cheat has flagged long-held full handles. Not sysinfo:
// it opens every process with PROCESS_VM_READ and keeps those handles.

#[cfg(windows)]
use std::collections::HashMap;
#[cfg(windows)]
use std::ops::ControlFlow;
#[cfg(windows)]
use std::sync::Mutex;
use std::thread::sleep;
use std::time::{Duration, Instant};

#[cfg(not(windows))]
use std::process::{Command, Stdio};

#[cfg(windows)]
use windows::Win32::Foundation::{E_ACCESSDENIED, FILETIME, HANDLE, HWND, LPARAM, RECT, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM};
#[cfg(windows)]
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
#[cfg(windows)]
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_ACCESS_RIGHTS, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetForegroundWindow, GetWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowThreadProcessId, IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible, PostMessageW, WM_CLOSE,
    WS_CAPTION, WS_EX_TOOLWINDOW,
};
#[cfg(windows)]
use windows::core::{BOOL, Owned};

#[cfg(windows)]
use super::multi::UnicodeString;
use crate::error::{AppError, Result};

#[cfg(not(windows))]
pub type WindowHandle = u64;

#[cfg(windows)]
const CLIENT_EXE: &str = "RobloxPlayerBeta.exe";
#[cfg(windows)]
const STUDIO_EXE: &str = "RobloxStudioBeta.exe";
#[cfg(windows)]
const INSTALLER_EXE: &str = "RobloxPlayerInstaller.exe";
const TRAY_ARG: &str = "--launch-to-tray";
#[cfg(windows)]
const PROCESS_COMMAND_LINE_INFORMATION: u32 = 60;

#[cfg(windows)]
#[link(name = "ntdll")]
unsafe extern "system" {
    pub(super) fn NtQueryInformationProcess(process: HANDLE, class: u32, info: *mut std::ffi::c_void, len: u32, ret_len: *mut u32) -> i32;
}
// 1601-01-01 (FILETIME's epoch) to 1970-01-01, in 100 ns ticks.
#[cfg(windows)]
const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;

pub const UNREAD_START: u64 = 0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcInfo {
    pub pid: u32,
    pub start_time: u64,
}

#[cfg(windows)]
pub fn roblox_processes() -> Vec<ProcInfo> {
    named(CLIENT_EXE)
}

#[cfg(not(windows))]
pub fn roblox_processes() -> Vec<ProcInfo> {
    let me = std::process::id();
    let mut out = Vec::new();
    for pid in proc_pids() {
        if pid == me || !is_roblox_process(pid) {
            continue;
        }
        match start_time(pid) {
            Some(start_time) => out.push(ProcInfo { pid, start_time }),
            None => log::debug!("sober/roblox process {pid} can't be read; left out"),
        }
    }
    out
}

#[cfg(windows)]
pub fn roblox_and_studio_pids() -> Option<std::collections::HashSet<u32>> {
    let mut out = std::collections::HashSet::new();
    each_process(|e| {
        if is_named(&e.szExeFile, CLIENT_EXE) || is_named(&e.szExeFile, STUDIO_EXE) {
            out.insert(e.th32ProcessID);
        }
        ControlFlow::Continue(())
    })
    .ok()?;
    Some(out)
}

#[cfg(not(windows))]
pub fn roblox_and_studio_pids() -> Option<std::collections::HashSet<u32>> {
    Some(roblox_processes().iter().map(|p| p.pid).collect())
}

#[cfg(windows)]
pub fn unreadable_roblox_pids() -> Vec<u32> {
    let mut out = Vec::new();
    let _ = each_process(|e| {
        if is_named(&e.szExeFile, CLIENT_EXE) && start_time(e.th32ProcessID).is_none() && unreadable_client(e.th32ProcessID) {
            out.push(e.th32ProcessID);
        }
        ControlFlow::Continue(())
    });
    out
}

#[cfg(not(windows))]
pub fn unreadable_roblox_pids() -> Vec<u32> {
    Vec::new()
}

// These can inherit or hold `ROBLOX_singletonEvent` after `RobloxPlayerBeta.exe` has exited.
pub fn is_roblox_helper(exe: &str) -> bool {
    exe.eq_ignore_ascii_case("RobloxCrashHandler.exe") || exe.eq_ignore_ascii_case("RobloxPlayerLauncher.exe")
}

#[cfg(windows)]
pub fn installer_running() -> bool {
    !named(INSTALLER_EXE).is_empty() || !named("RobloxPlayerLauncher.exe").is_empty()
}

#[cfg(not(windows))]
pub fn installer_running() -> bool {
    false
}

// Roblox's idle `--launch-to-tray` copies show no window; the next launch hands its game to one and exits.
pub fn idle_tray_copies() -> Vec<ProcInfo> {
    roblox_processes().into_iter().filter(|p| main_window(p.pid).is_none() && command_line_has(p.pid, TRAY_ARG)).collect()
}

#[cfg(windows)]
// A client's command line carries its sign-in ticket: the copy read is wiped.
fn command_line_has(pid: u32, needle: &str) -> bool {
    let Some(h) = open(pid, PROCESS_QUERY_LIMITED_INFORMATION) else { return false };
    let mut len = 0u32;
    // SAFETY: a size query without a buffer; `len` is a local.
    unsafe { NtQueryInformationProcess(*h, PROCESS_COMMAND_LINE_INFORMATION, std::ptr::null_mut(), 0, &mut len) };
    if (len as usize) < size_of::<UnicodeString>() {
        return false;
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    let needle: Vec<u16> = needle.encode_utf16().collect();
    // SAFETY: `buf` is 8-aligned and at least `len` bytes; on success it starts with a UNICODE_STRING inside `buf`.
    let found = unsafe {
        NtQueryInformationProcess(*h, PROCESS_COMMAND_LINE_INFORMATION, buf.as_mut_ptr().cast(), len, &mut len) >= 0 && {
            let s = &*buf.as_ptr().cast::<UnicodeString>();
            !s.buffer.is_null() && std::slice::from_raw_parts(s.buffer, usize::from(s.length) / 2).windows(needle.len()).any(|w| w == needle)
        }
    };
    buf.fill(0);
    found
}

#[cfg(not(windows))]
fn command_line_has(pid: u32, needle: &str) -> bool {
    let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else { return false };
    String::from_utf8_lossy(&raw).replace('\0', " ").contains(needle)
}

#[cfg(windows)]
fn named(exe: &str) -> Vec<ProcInfo> {
    let mut out = Vec::new();
    let listed = each_process(|e| {
        if is_named(&e.szExeFile, exe) {
            match start_time(e.th32ProcessID) {
                Some(start_time) => out.push(ProcInfo { pid: e.th32ProcessID, start_time }),
                None => log::debug!("{exe} process {} can't be opened; left out", e.th32ProcessID),
            }
        }
        ControlFlow::Continue(())
    });
    if let Err(e) = listed {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| log::warn!("could not list processes: {e}"));
    }
    out
}

#[cfg(windows)]
fn each_process(mut visit: impl FnMut(&PROCESSENTRY32W) -> ControlFlow<()>) -> windows::core::Result<()> {
    // SAFETY: the snapshot handle is closed on drop; `e` is a zeroed PROCESSENTRY32W with dwSize set.
    unsafe {
        let snap = Owned::new(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?);
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(*snap, &mut e).is_ok();
        while more && visit(&e).is_continue() {
            more = Process32NextW(*snap, &mut e).is_ok();
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn descendants(root: u32) -> Vec<ProcInfo> {
    let Some(t0) = start_time(root) else { return Vec::new() };
    let mut pairs = Vec::new();
    let _ = each_process(|e| {
        if is_named(&e.szExeFile, "msedgewebview2.exe") {
            pairs.push((e.th32ProcessID, e.th32ParentProcessID));
        }
        ControlFlow::Continue(())
    });
    tree(&pairs, root)
        .into_iter()
        .filter_map(|pid| Some(ProcInfo { pid, start_time: start_time(pid).filter(|&t| t >= t0)? }))
        .collect()
}

#[cfg(not(windows))]
pub fn descendants(root: u32) -> Vec<ProcInfo> {
    let Some(t0) = start_time(root) else { return Vec::new() };
    let pairs: Vec<(u32, u32)> = proc_pids().into_iter().filter_map(|pid| Some((pid, stat_info(pid)?.ppid))).collect();
    tree(&pairs, root)
        .into_iter()
        .filter_map(|pid| Some(ProcInfo { pid, start_time: start_time(pid).filter(|&t| t >= t0)? }))
        .collect()
}

fn tree(pairs: &[(u32, u32)], root: u32) -> Vec<u32> {
    let mut seen = std::collections::HashSet::from([root]);
    let mut out = Vec::new();
    let mut next = vec![root];
    while let Some(parent) = next.pop() {
        for &(pid, _) in pairs.iter().filter(|&&(_, p)| p == parent) {
            if seen.insert(pid) {
                out.push(pid);
                next.push(pid);
            }
        }
    }
    out
}

#[cfg(windows)]
pub fn start_time(pid: u32) -> Option<u64> {
    started(*open(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE)?)
}

#[cfg(not(windows))]
pub(super) const USER_HZ: u64 = 100;

#[cfg(not(windows))]
#[derive(Clone, Copy, Debug)]
pub(super) struct StatInfo {
    pub(super) state: char,
    pub(super) ppid: u32,
    pub(super) utime: u64,
    pub(super) stime: u64,
    pub(super) start_ticks: u64,
}

#[cfg(not(windows))]
pub(super) fn stat_info(pid: u32) -> Option<StatInfo> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = text.rfind(')')?;
    let fields: Vec<&str> = text.get(close + 1..)?.split_whitespace().collect();
    Some(StatInfo {
        state: fields.first()?.chars().next()?,
        ppid: fields.get(1)?.parse().ok()?,
        utime: fields.get(11)?.parse().ok()?,
        stime: fields.get(12)?.parse().ok()?,
        start_ticks: fields.get(19)?.parse().ok()?,
    })
}

#[cfg(not(windows))]
fn boot_time() -> Option<u64> {
    static BOOT: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *BOOT.get_or_init(|| {
        let text = std::fs::read_to_string("/proc/stat").ok()?;
        text.lines().find_map(|line| line.strip_prefix("btime ").and_then(|v| v.trim().parse().ok()))
    })
}

#[cfg(not(windows))]
fn live_state(state: char) -> bool {
    !matches!(state, 'Z' | 'X' | 'x')
}

#[cfg(not(windows))]
pub fn start_time(pid: u32) -> Option<u64> {
    let info = stat_info(pid)?;
    if !live_state(info.state) {
        return None;
    }
    boot_time().map(|boot| boot + info.start_ticks / USER_HZ)
}

#[cfg(not(windows))]
pub fn is_alive(pid: u32) -> bool {
    if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
        return false;
    }
    stat_info(pid).is_none_or(|info| live_state(info.state))
}

#[cfg(not(windows))]
fn proc_pids() -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else { return Vec::new() };
    entries.flatten().filter_map(|e| e.file_name().to_string_lossy().parse::<u32>().ok()).collect()
}

#[cfg(not(windows))]
pub(super) fn page_size() -> u64 {
    static PAGE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *PAGE.get_or_init(|| {
        let Ok(bytes) = std::fs::read("/proc/self/auxv") else { return 4096 };
        let word = size_of::<usize>();
        let read = |b: &[u8]| -> usize {
            let mut buf = [0u8; size_of::<usize>()];
            buf.copy_from_slice(&b[..word]);
            usize::from_ne_bytes(buf)
        };
        for chunk in bytes.chunks_exact(word * 2) {
            if read(chunk) == 6 {
                let value = read(&chunk[word..]);
                if value > 0 {
                    return value as u64;
                }
            }
        }
        4096
    })
}

#[cfg(not(windows))]
fn has_roblox_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("sober") || lower.contains("roblox")
}

#[cfg(not(windows))]
fn is_roblox_process(pid: u32) -> bool {
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    if has_roblox_name(comm.trim()) {
        return true;
    }
    let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else { return false };
    for (i, arg) in raw.split(|&b| b == 0).enumerate() {
        let lower = String::from_utf8_lossy(arg).to_ascii_lowercase();
        if lower.is_empty() {
            continue;
        }
        let base = lower.rsplit('/').next().unwrap_or(&lower);
        if base.contains("sober") {
            return true;
        }
        if base.contains("roblox") && (i == 0 || base.ends_with(".exe") || base.starts_with("roblox")) {
            return true;
        }
    }
    false
}

#[cfg(windows)]
pub fn exe_path(pid: u32) -> Option<std::path::PathBuf> {
    let h = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `h` is a live handle with PROCESS_QUERY_LIMITED_INFORMATION; `buf` holds `len` u16s.
    unsafe { QueryFullProcessImageNameW(*h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len) }.ok()?;
    Some(String::from_utf16_lossy(&buf[..len as usize]).into())
}

#[cfg(not(windows))]
pub fn exe_path(pid: u32) -> Option<std::path::PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

#[cfg(windows)]
pub fn unreadable_client(pid: u32) -> bool {
    // SAFETY: `h` is a live handle with PROCESS_SYNCHRONIZE.
    if open(pid, PROCESS_SYNCHRONIZE).is_some_and(|h| unsafe { WaitForSingleObject(*h, 0) } == WAIT_OBJECT_0) {
        return false;
    }
    exe_name(pid).is_some_and(|n| n.eq_ignore_ascii_case(CLIENT_EXE))
}

#[cfg(not(windows))]
pub fn unreadable_client(_pid: u32) -> bool {
    false
}

#[cfg(windows)]
pub fn exe_name(pid: u32) -> Option<String> {
    let mut found = None;
    let _ = each_process(|e| {
        if e.th32ProcessID != pid {
            return ControlFlow::Continue(());
        }
        let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
        found = Some(String::from_utf16_lossy(&e.szExeFile[..len]));
        ControlFlow::Break(())
    });
    found
}

#[cfg(not(windows))]
pub fn exe_name(pid: u32) -> Option<String> {
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let comm = comm.trim();
    if !comm.is_empty() {
        return Some(comm.to_owned());
    }
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let first = raw.split(|&b| b == 0).find(|arg| !arg.is_empty())?;
    let text = String::from_utf8_lossy(first);
    std::path::Path::new(text.as_ref()).file_name().map(|n| n.to_string_lossy().into_owned())
}

#[cfg(windows)]
// WM_CLOSE goes again after ~400 ms: Roblox may show a leave prompt.
pub fn close(pid: u32, expected: Option<u64>, force: bool, grace: Duration) -> Result<()> {
    let seen = start_time(pid);
    if seen.is_none() && unreadable_client(pid) {
        post_close(pid);
        return Err(AppError::Internal(tr!("Could not close Roblox (process {pid}): {why}", pid = pid, why = tr!("access denied"))));
    }
    let Some(t0) = seen.filter(|t| expected.is_none_or(|e| e == *t)) else { return Ok(()) };
    let alive = || start_time(pid) == Some(t0);
    if !force {
        let deadline = Instant::now() + grace;
        post_close(pid);
        sleep(Duration::from_millis(400));
        if alive() {
            post_close(pid);
        }
        while alive() && Instant::now() < deadline {
            sleep(Duration::from_millis(100));
        }
        if !alive() {
            return Ok(());
        }
    }
    terminate(pid, t0)
}

#[cfg(not(windows))]
pub fn close(pid: u32, expected: Option<u64>, force: bool, grace: Duration) -> Result<()> {
    let Some(t0) = start_time(pid).filter(|t| expected.is_none_or(|e| e == *t)) else { return Ok(()) };
    let alive = || start_time(pid) == Some(t0);
    if !force {
        let _ = send_signal(pid, "TERM");
        let deadline = Instant::now() + grace;
        while alive() && Instant::now() < deadline {
            sleep(Duration::from_millis(100));
        }
        if !alive() {
            return Ok(());
        }
    }
    terminate(pid, t0)
}

#[cfg(windows)]
fn terminate(pid: u32, t0: u64) -> Result<()> {
    let failed = |e: String| AppError::Internal(tr!("Could not close Roblox (process {pid}): {why}", pid = pid, why = e));
    let Some(h) = open(pid, PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE) else {
        return if start_time(pid) == Some(t0) { Err(failed(tr!("access denied"))) } else { Ok(()) };
    };
    if started(*h) != Some(t0) {
        return Ok(());
    }
    // SAFETY: `h` is a live handle with PROCESS_TERMINATE | SYNCHRONIZE, closed on drop.
    unsafe {
        if let Err(e) = TerminateProcess(*h, 1)
            && started(*h).is_some()
            // Access is denied also for a process already on its way out.
            && WaitForSingleObject(*h, 3_000) == WAIT_TIMEOUT
        {
            return Err(failed(e.message()));
        }
        // Termination is asynchronous: wait until its objects (Roblox's event among them) are gone.
        if WaitForSingleObject(*h, 3_000) == WAIT_TIMEOUT {
            log::debug!("process {pid} still not gone 3 s after TerminateProcess");
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn terminate(pid: u32, t0: u64) -> Result<()> {
    let failed = |e: String| AppError::Internal(tr!("Could not close Roblox (process {pid}): {why}", pid = pid, why = e));
    if start_time(pid) != Some(t0) {
        return Ok(());
    }
    if let Err(e) = send_signal(pid, "KILL") {
        if start_time(pid) == Some(t0) {
            return Err(failed(e));
        }
        return Ok(());
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while start_time(pid) == Some(t0) && Instant::now() < deadline {
        sleep(Duration::from_millis(50));
    }
    if start_time(pid) == Some(t0) {
        log::debug!("process {pid} still not gone 3 s after SIGKILL");
    }
    Ok(())
}

#[cfg(not(windows))]
fn send_signal(pid: u32, signal: &str) -> std::result::Result<(), String> {
    let out = Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let status = out.status;
        Err(if err.is_empty() { format!("kill exited with {status}") } else { err })
    }
}

#[cfg(windows)]
fn post_close(pid: u32) {
    unsafe extern "system" fn each(hwnd: HWND, pid: LPARAM) -> BOOL {
        let mut owner = 0u32;
        // SAFETY: `hwnd` comes from EnumWindows; PostMessageW only queues a message.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&raw mut owner));
            if owner as isize == pid.0 {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        true.into()
    }
    // SAFETY: `each` has the WNDENUMPROC signature and only uses its arguments.
    let _ = unsafe { EnumWindows(Some(each), LPARAM(pid as isize)) };
}

#[cfg(windows)]
struct Windows {
    at: Instant,
    by_pid: HashMap<u32, Vec<isize>>,
}

#[cfg(windows)]
static WINDOWS: Mutex<Option<Windows>> = Mutex::new(None);
#[cfg(windows)]
const WINDOWS_FRESH: Duration = Duration::from_millis(500);
#[cfg(windows)]
const WINDOWS_RETRY: Duration = Duration::from_millis(100);

#[cfg(windows)]
fn top_windows(pid: u32) -> Vec<HWND> {
    let mut w = WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
    let stale = w.as_ref().is_none_or(|w| {
        let age = w.at.elapsed();
        age >= WINDOWS_FRESH
            || match w.by_pid.get(&pid) {
                // SAFETY: asks whether a handle still names a window.
                Some(list) => list.iter().any(|&h| !unsafe { IsWindow(Some(HWND(h as _))) }.as_bool()),
                None => age >= WINDOWS_RETRY,
            }
    });
    if stale {
        *w = Some(Windows { at: Instant::now(), by_pid: all_windows() });
    }
    w.as_ref().and_then(|w| w.by_pid.get(&pid)).map_or_else(Vec::new, |l| l.iter().map(|&h| HWND(h as _)).collect())
}

#[cfg(windows)]
fn all_windows() -> HashMap<u32, Vec<isize>> {
    unsafe extern "system" fn each(hwnd: HWND, data: LPARAM) -> BOOL {
        // SAFETY: `data` is the map passed to EnumWindows below, alive for the whole call.
        let map = unsafe { &mut *(data.0 as *mut HashMap<u32, Vec<isize>>) };
        let mut owner = 0u32;
        // SAFETY: `hwnd` comes from EnumWindows; this only reads which process owns it.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut owner)) };
        map.entry(owner).or_default().push(hwnd.0 as isize);
        true.into()
    }
    let mut map = HashMap::new();
    // SAFETY: `each` has the WNDENUMPROC signature; `map` outlives the call.
    let _ = unsafe { EnumWindows(Some(each), LPARAM(&raw mut map as isize)) };
    map
}

#[cfg(windows)]
pub fn hung(pid: u32) -> bool {
    // SAFETY: reads windows' state; a stale handle answers false.
    top_windows(pid).into_iter().any(|h| unsafe { IsWindowVisible(h).as_bool() && IsHungAppWindow(h).as_bool() })
}

#[cfg(not(windows))]
pub fn hung(_pid: u32) -> bool {
    false
}

#[cfg(windows)]
pub fn main_window(pid: u32) -> Option<(HWND, bool)> {
    let mut best: Option<(HWND, bool, (bool, i64))> = None;
    for h in top_windows(pid) {
        // SAFETY: reads one window's state and style; a stale handle answers false / 0.
        let (visible, unowned, ex_style, style, iconic) = unsafe {
            (
                IsWindowVisible(h).as_bool(),
                GetWindow(h, GW_OWNER).is_err(),
                GetWindowLongPtrW(h, GWL_EXSTYLE) as u32,
                GetWindowLongPtrW(h, GWL_STYLE) as u32,
                IsIconic(h).as_bool(),
            )
        };
        if !visible || !unowned || ex_style & WS_EX_TOOLWINDOW.0 != 0 {
            continue;
        }
        let area = if iconic {
            1
        } else {
            let mut r = RECT::default();
            // SAFETY: reads one window's rectangle into a local.
            if unsafe { GetWindowRect(h, &mut r) }.is_err() {
                continue;
            }
            let (w, ht) = (i64::from(r.right - r.left), i64::from(r.bottom - r.top));
            if w <= 0 || ht <= 0 {
                continue;
            }
            w * ht
        };
        let key = (style & WS_CAPTION.0 != 0, area);
        if best.is_none_or(|(_, _, prev)| key > prev) {
            best = Some((h, iconic, key));
        }
    }
    best.map(|(h, iconic, _)| (h, iconic))
}

#[cfg(not(windows))]
pub fn main_window(pid: u32) -> Option<(WindowHandle, bool)> {
    is_alive(pid).then_some((u64::from(pid), false))
}

#[cfg(windows)]
pub fn foreground_pid() -> Option<u32> {
    let mut pid = 0u32;
    // SAFETY: reads which window is in front and its owner into a local; no handle is opened.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return None;
        }
        GetWindowThreadProcessId(hwnd, Some(&raw mut pid));
    }
    (pid != 0).then_some(pid)
}

#[cfg(not(windows))]
pub fn foreground_pid() -> Option<u32> {
    let out = Command::new("xdotool").args(["getactivewindow", "getwindowpid"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

#[cfg(windows)]
pub(super) fn open(pid: u32, rights: PROCESS_ACCESS_RIGHTS) -> Option<Owned<HANDLE>> {
    // SAFETY: on success the handle is ours; Owned closes it on drop.
    match unsafe { OpenProcess(rights, false, pid) } {
        // SAFETY: as above.
        Ok(h) => Some(unsafe { Owned::new(h) }),
        Err(e) => {
            if e.code() == E_ACCESSDENIED {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| log::warn!("process {pid}: access denied (is Roblox running as administrator?)"));
            }
            log::debug!("could not open process {pid}: {e}");
            None
        }
    }
}

#[cfg(windows)]
pub(super) fn started(h: HANDLE) -> Option<u64> {
    let (mut created, mut exited, mut kernel, mut user) =
        (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    // SAFETY: `h` is live with PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE; the out pointers are locals.
    unsafe {
        let wait = WaitForSingleObject(h, 0);
        if wait != WAIT_TIMEOUT {
            if wait != WAIT_OBJECT_0 {
                log::debug!("process wait failed: {wait:?}");
            }
            return None;
        }
        GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user)
            .inspect_err(|e| log::debug!("process times unreadable: {e}"))
            .ok()?;
    }
    let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    Some(ticks.saturating_sub(UNIX_EPOCH_TICKS) / 10_000_000)
}

#[cfg(windows)]
fn is_named(exe: &[u16], name: &str) -> bool {
    let len = exe.iter().position(|&c| c == 0).unwrap_or(exe.len());
    String::from_utf16_lossy(&exe[..len]).eq_ignore_ascii_case(name)
}

#[cfg(test)]
mod tests {
    use std::process::{Child, Command, Stdio};
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    #[cfg(windows)]
    use std::path::PathBuf;

    #[cfg(windows)]
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    #[cfg(windows)]
    fn spawn(exe: &str, args: &[&str]) -> Child {
        let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
        Command::new(root.join("System32").join(exe))
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap()
    }

    #[cfg(windows)]
    fn sleeper() -> Child {
        spawn("PING.EXE", &["-n", "30", "127.0.0.1"])
    }

    #[cfg(not(windows))]
    fn sleeper() -> Child {
        Command::new("sleep").arg("30").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()
    }

    #[cfg(windows)]
    fn exited_child() -> Child {
        spawn("cmd.exe", &["/c", "exit", "0"])
    }

    #[cfg(not(windows))]
    fn exited_child() -> Child {
        Command::new("true").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()
    }

    #[test]
    fn a_process_tree_follows_parents_once() {
        let sorted = |mut v: Vec<u32>| {
            v.sort_unstable();
            v
        };
        assert_eq!(sorted(tree(&[(2, 1), (3, 2), (4, 3)], 1)), [2, 3, 4], "a chain");
        assert_eq!(sorted(tree(&[(2, 1), (3, 1), (4, 2), (9, 8)], 1)), [2, 3, 4], "siblings; others left out");
        assert_eq!(sorted(tree(&[(2, 1), (1, 2), (3, 2)], 1)), [2, 3], "a cycle back to the root");
        assert_eq!(sorted(tree(&[(5, 6), (6, 5), (2, 1), (5, 2)], 1)), [2, 5, 6], "a cycle below the root");
        assert!(tree(&[(9, 8), (1, 0)], 1).is_empty(), "no children");
    }

    #[cfg(windows)]
    #[test]
    fn descendants_leave_out_a_started_non_webview_child() {
        let mut child = sleeper();
        let own = descendants(std::process::id());
        assert!(own.iter().all(|p| p.pid != child.id() && p.pid != std::process::id()), "{own:?}");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn reads_another_process_command_line() {
        let mut child = sleeper();
        let pid = child.id();
        assert!(command_line_has(pid, "-n 30 127.0.0.1"));
        assert!(!command_line_has(pid, TRAY_ARG));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!command_line_has(pid, "PING"), "a gone process has none");
        assert!(idle_tray_copies().iter().all(|p| p.pid != pid));
    }

    #[cfg(not(windows))]
    #[test]
    fn reads_another_process_command_line() {
        let mut child = sleeper();
        let pid = child.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while !command_line_has(pid, "30") && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(command_line_has(pid, "30"));
        assert!(!command_line_has(pid, TRAY_ARG));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!command_line_has(pid, "sleep"), "a gone process has none");
        assert!(idle_tray_copies().iter().all(|p| p.pid != pid));
    }

    #[test]
    fn start_time_of_live_and_dead_processes() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let own = start_time(std::process::id()).unwrap();
        assert!(own <= now && own > now - 3600, "{own} vs {now}");
        assert_eq!(start_time(u32::MAX), None);
        let mut done = exited_child();
        done.wait().unwrap();
        assert_eq!(start_time(done.id()), None);
    }

    #[test]
    fn force_close_terminates() {
        let mut child = sleeper();
        let pid = child.id();
        let t0 = start_time(pid);
        assert!(t0.is_some());
        close(pid, t0, true, Duration::from_secs(5)).unwrap();
        #[cfg(windows)]
        assert_eq!(child.try_wait().unwrap().and_then(|s| s.code()), Some(1));
        #[cfg(not(windows))]
        assert!(child.try_wait().unwrap().is_some());
        close(pid, t0, true, Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn a_process_started_at_another_time_is_left_alone() {
        let mut child = sleeper();
        let pid = child.id();
        let other = start_time(pid).map(|t| t.saturating_sub(10));
        close(pid, other, true, Duration::from_secs(5)).unwrap();
        assert!(child.try_wait().unwrap().is_none(), "a reused pid must not be closed");
        close(pid, None, true, Duration::from_secs(5)).unwrap();
        child.wait().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn graceful_close_without_windows_terminates_after_grace() {
        let mut child = sleeper();
        let begun = Instant::now();
        close(child.id(), None, false, Duration::from_millis(200)).unwrap();
        assert!(begun.elapsed() >= Duration::from_millis(400));
        assert_eq!(child.try_wait().unwrap().and_then(|s| s.code()), Some(1));
    }

    #[cfg(not(windows))]
    #[test]
    fn graceful_close_terminates_on_sigterm() {
        let mut child = sleeper();
        let begun = Instant::now();
        close(child.id(), None, false, Duration::from_secs(5)).unwrap();
        assert!(begun.elapsed() < Duration::from_secs(5));
        assert!(child.try_wait().unwrap().is_some());
    }

    #[cfg(windows)]
    #[test]
    fn windowless_and_missing_processes_are_not_hung() {
        let mut child = sleeper();
        assert!(!hung(child.id()));
        assert!(!hung(std::process::id()));
        assert!(!hung(u32::MAX));
        assert_eq!(main_window(child.id()), None);
        assert_eq!(main_window(u32::MAX), None);
        close(child.id(), None, true, Duration::from_secs(5)).unwrap();
        child.wait().unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn windowless_and_missing_processes_are_not_hung() {
        let mut child = sleeper();
        assert!(!hung(child.id()));
        assert!(!hung(std::process::id()));
        assert!(!hung(u32::MAX));
        assert!(is_alive(child.id()));
        assert_eq!(main_window(child.id()).map(|(h, _)| h), Some(u64::from(child.id())));
        assert_eq!(main_window(u32::MAX), None);
        close(child.id(), None, true, Duration::from_secs(5)).unwrap();
        child.wait().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_closed_window_is_looked_up_afresh() {
        use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, RegisterClassW, WINDOW_EX_STYLE, WNDCLASSW, WS_OVERLAPPEDWINDOW, DefWindowProcW};
        use windows::core::w;
        unsafe extern "system" fn plain(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> windows::Win32::Foundation::LRESULT {
            // SAFETY: the default for every message.
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        let pid = std::process::id();
        // SAFETY: private hidden windows of this thread, destroyed here.
        unsafe {
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(plain), lpszClassName: w!("roalt-test-windows"), ..Default::default() });
            let make = || CreateWindowExW(WINDOW_EX_STYLE(0), w!("roalt-test-windows"), w!("t"), WS_OVERLAPPEDWINDOW, 0, 0, 10, 10, None, None, None, None).unwrap();
            let first = make();
            std::thread::sleep(WINDOWS_FRESH);
            assert!(top_windows(pid).contains(&first));
            DestroyWindow(first).unwrap();
            let second = make();
            let now = top_windows(pid);
            assert!(!now.contains(&first) && now.contains(&second), "a window gone: the list is made again at once");
            DestroyWindow(second).unwrap();
        }
    }

    #[test]
    fn roblox_processes_does_not_panic() {
        let _ = roblox_processes();
        #[cfg(windows)]
        {
            let utf16 = |s: &str| s.encode_utf16().collect::<Vec<_>>();
            assert!(is_named(&utf16("robloxplayerbeta.EXE\0junk"), CLIENT_EXE));
            assert!(!is_named(&utf16("RobloxPlayerBeta.exe.bak"), CLIENT_EXE));
            assert!(is_named(&utf16("RobloxPlayerInstaller.exe\0"), INSTALLER_EXE));
        }
        #[cfg(not(windows))]
        {
            assert!(has_roblox_name("sober"));
            assert!(has_roblox_name("RobloxPlayerBeta"));
            assert!(!has_roblox_name("bash"));
        }
        let _ = installer_running();
    }
}
