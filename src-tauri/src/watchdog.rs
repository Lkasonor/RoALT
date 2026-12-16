use std::sync::Arc;
#[cfg(windows)]
use std::sync::atomic::AtomicU32;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use tauri::{AppHandle, Manager};
#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, HMODULE};
#[cfg(windows)]
use windows::Win32::System::LibraryLoader::{GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW, GetModuleHandleExW};
#[cfg(windows)]
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenThread, PROCESS_SYNCHRONIZE, ResumeThread, SuspendThread, THREAD_GET_CONTEXT, THREAD_SUSPEND_RESUME, TerminateProcess,
    WaitForSingleObject,
};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{GUI_INMENUMODE, GUI_INMOVESIZE, GUI_POPUPMENUMODE, GUI_SYSTEMMENUMODE, GUITHREADINFO, GetGUIThreadInfo};
#[cfg(windows)]
use windows::core::PCWSTR;

const AFTER_ARG: &str = "--after";
pub const TRAY_ARG: &str = "--tray";
const RESTART_LOG: &str = "watchdog.json";
const MAX_RESTARTS: usize = 3;
const RESTART_WINDOW_SECS: u64 = 10 * 60;

const TICK: Duration = Duration::from_secs(5);
const LOG_AFTER: u32 = 6;
const RESTART_AFTER: u32 = 12;

#[cfg(windows)]
static MAIN_THREAD: AtomicU32 = AtomicU32::new(0);
static EXITING: AtomicBool = AtomicBool::new(false);

pub fn exiting() {
    EXITING.store(true, Ordering::Relaxed);
}

pub fn spawn(app: AppHandle) {
    #[cfg(windows)]
    // SAFETY: no arguments.
    MAIN_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
    let started = std::thread::Builder::new().name("watchdog".into()).spawn(move || {
        let answered = Arc::new(AtomicU64::new(0));
        let (mut asked, mut stuck) = (0u64, 0u32);
        loop {
            std::thread::sleep(TICK);
            if EXITING.load(Ordering::Relaxed) {
                return;
            }
            if answered.load(Ordering::Acquire) >= asked {
                if stuck >= LOG_AFTER {
                    log::info!("watchdog: the main thread answers again");
                }
                stuck = 0;
                asked += 1;
                let (answered, n) = (answered.clone(), asked);
                if app.run_on_main_thread(move || answered.store(n, Ordering::Release)).is_err() {
                    return;
                }
                continue;
            }
            if user_holds_it() {
                continue;
            }
            stuck += 1;
            if stuck == LOG_AFTER {
                log::warn!("watchdog: the main thread hasn't answered for {} s; RoALT {} is stuck in: {}", stuck * 5, env!("CARGO_PKG_VERSION"), main_stack());
            } else if stuck == RESTART_AFTER {
                log::error!("watchdog: the main thread hasn't answered for {} s; restarting in the tray (still in: {})", stuck * 5, main_stack());
                if !restart(&app) {
                    return;
                }
            }
        }
    });
    if let Err(e) = started {
        log::warn!("watchdog not running: {e}");
    }
}

// A menu or a move/size drag runs a modal loop on the main thread, which then pumps only that.
#[cfg(windows)]
fn user_holds_it() -> bool {
    let mut gui = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
    // SAFETY: fills a local with cbSize set.
    unsafe { GetGUIThreadInfo(MAIN_THREAD.load(Ordering::Relaxed), &mut gui) }.is_ok()
        && gui.flags.0 & (GUI_INMENUMODE.0 | GUI_POPUPMENUMODE.0 | GUI_SYSTEMMENUMODE.0 | GUI_INMOVESIZE.0) != 0
}

#[cfg(not(windows))]
fn user_holds_it() -> bool {
    false
}

// Read on its own thread with a 2 s limit: the unwinder takes a lock the stuck thread could hold.
#[cfg(windows)]
fn main_stack() -> String {
    let tid = MAIN_THREAD.load(Ordering::Relaxed);
    let suspended = Arc::new(AtomicBool::new(false));
    let flag = suspended.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(read_stack(tid, &flag));
    });
    match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(frames) if !frames.is_empty() => frames.into_iter().map(module_offset).collect::<Vec<_>>().join(" < "),
        Ok(_) => "(stack unreadable)".into(),
        Err(_) => {
            if suspended.swap(false, Ordering::AcqRel) {
                // SAFETY: `read_stack` suspended `tid` and has not resumed it; resume it once.
                unsafe {
                    if let Ok(h) = OpenThread(THREAD_SUSPEND_RESUME, false, tid) {
                        ResumeThread(h);
                        let _ = CloseHandle(h);
                    }
                }
            }
            "(stack reader stuck)".into()
        }
    }
}

#[cfg(not(windows))]
fn main_stack() -> String {
    "(stack unavailable on Linux)".into()
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn is_readable_stack_ptr(addr: u64) -> bool {
    use windows::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE,
        PAGE_WRITECOPY, VirtualQuery,
    };
    if addr == 0 || !addr.is_multiple_of(8) {
        return false;
    }
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: queries virtual memory metadata for `addr` into a local struct.
    let n = unsafe { VirtualQuery(Some(addr as *const _), &mut mbi, size_of::<MEMORY_BASIC_INFORMATION>()) };
    if n == 0 || mbi.State != MEM_COMMIT {
        return false;
    }
    let prot = mbi.Protect.0;
    if prot & (PAGE_GUARD.0 | PAGE_NOACCESS.0) != 0 {
        return false;
    }
    const READABLE: u32 = PAGE_READONLY.0 | PAGE_READWRITE.0 | PAGE_WRITECOPY.0 | PAGE_EXECUTE_READ.0 | PAGE_EXECUTE_READWRITE.0 | PAGE_EXECUTE_WRITECOPY.0;
    if prot & READABLE == 0 {
        return false;
    }
    let region_end = (mbi.BaseAddress as u64).saturating_add(mbi.RegionSize as u64);
    addr.saturating_add(8) <= region_end
}

// Nothing is allocated while the thread is suspended: it may hold the heap's lock.
#[cfg(all(windows, target_arch = "x86_64"))]
fn read_stack(tid: u32, suspended: &AtomicBool) -> Vec<u64> {
    use windows::Win32::System::Diagnostics::Debug::{CONTEXT, CONTEXT_FULL_AMD64, GetThreadContext, RtlLookupFunctionEntry, RtlVirtualUnwind, UNW_FLAG_NHANDLER};
    // GetThreadContext wants it 16-byte aligned.
    #[repr(C, align(16))]
    struct Aligned(CONTEXT);
    let mut frames = [0u64; 48];
    let mut n = 0;
    // SAFETY: a thread of this process, resumed before its handle closes; the unwind reads only its checked stack and the modules' unwind tables.
    unsafe {
        let Ok(h) = OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT, false, tid) else { return Vec::new() };
        if SuspendThread(h) != u32::MAX {
            suspended.store(true, Ordering::Release);
            let mut ctx: Aligned = std::mem::zeroed();
            ctx.0.ContextFlags = CONTEXT_FULL_AMD64;
            if GetThreadContext(h, &mut ctx.0).is_ok() {
                let c = &mut ctx.0;
                while n < frames.len() && c.Rip != 0 && c.Rsp != 0 {
                    frames[n] = c.Rip;
                    n += 1;
                    let mut base = 0u64;
                    let f = RtlLookupFunctionEntry(c.Rip, &mut base, None);
                    if f.is_null() {
                        // A leaf function: its return address is on top of the stack.
                        if !is_readable_stack_ptr(c.Rsp) {
                            break;
                        }
                        c.Rip = *(c.Rsp as *const u64);
                        c.Rsp = c.Rsp.saturating_add(8);
                    } else {
                        let (mut data, mut frame) = (std::ptr::null_mut(), 0u64);
                        RtlVirtualUnwind(UNW_FLAG_NHANDLER, base, c.Rip, f, c, &mut data, &mut frame, None);
                    }
                }
            }
            if suspended.swap(false, Ordering::AcqRel) {
                ResumeThread(h);
            }
        }
        let _ = CloseHandle(h);
    }
    frames[..n].to_vec()
}

#[cfg(all(windows, not(target_arch = "x86_64")))]
fn read_stack(_: u32, _: &AtomicBool) -> Vec<u64> {
    Vec::new()
}

#[cfg(windows)]
fn module_offset(addr: u64) -> String {
    let mut m = HMODULE::default();
    // SAFETY: looks up the module holding an address without keeping it loaded, into a local buffer.
    unsafe {
        if GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, PCWSTR(addr as *const u16), &mut m).is_err() {
            return format!("0x{addr:x}");
        }
        let mut buf = [0u16; 260];
        let len = GetModuleFileNameW(Some(m), &mut buf) as usize;
        let path = String::from_utf16_lossy(&buf[..len]);
        let name = path.rsplit('\\').next().unwrap_or("?");
        format!("{name}+0x{:x}", addr - m.0 as u64)
    }
}

fn record_restart_in_window(times: &[u64], now_secs: u64, window_secs: u64, max_restarts: usize) -> Option<Vec<u64>> {
    let mut recent: Vec<u64> = times.iter().copied().filter(|&t| now_secs.saturating_sub(t) < window_secs).collect();
    if recent.len() >= max_restarts {
        return None;
    }
    recent.push(now_secs);
    Some(recent)
}

fn allow_restart(data_dir: &std::path::Path) -> bool {
    let path = data_dir.join(RESTART_LOG);
    let prev: Vec<u64> = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let now = crate::commands::now_secs();
    let Some(updated) = record_restart_in_window(&prev, now, RESTART_WINDOW_SECS, MAX_RESTARTS) else {
        return false;
    };
    if let Ok(json) = serde_json::to_string(&updated) {
        let _ = std::fs::write(&path, json);
    }
    true
}

fn restart(app: &AppHandle) -> bool {
    if let Some(state) = app.try_state::<crate::App>()
        && !allow_restart(&state.data_dir)
    {
        log::error!("watchdog: already restarted {MAX_RESTARTS} times in {} minutes; not restarting again", RESTART_WINDOW_SECS / 60);
        log::logger().flush();
        return false;
    }
    EXITING.store(true, Ordering::Relaxed);
    crate::instances::tuner::lease_release();
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = app.clone();
    std::thread::spawn(move || {
        crate::commands::clear_copied_cookie(&handle);
        crate::exit_cleanup(&handle);
        let _ = tx.send(());
    });
    if rx.recv_timeout(Duration::from_secs(5)).is_err() {
        log::warn!("watchdog: quitting's clean-up didn't finish in 5 s; restarting anyway");
    }
    match std::env::current_exe() {
        Ok(exe) => {
            if let Err(e) = std::process::Command::new(exe).args([AFTER_ARG, &std::process::id().to_string(), TRAY_ARG]).spawn() {
                log::error!("watchdog: could not start RoALT again: {e}");
            }
        }
        Err(e) => log::error!("watchdog: could not start RoALT again: {e}"),
    }
    remove_tray_icon();
    log::logger().flush();
    #[cfg(windows)]
    // SAFETY: ends this process. Not `exit`: its DLL clean-up could wait on the stuck thread.
    let _ = unsafe { TerminateProcess(GetCurrentProcess(), 1) };
    std::process::abort()
}

// A killed process's tray icon stays until the pointer passes over it; the shell knows it by tray-icon's window and an id counted from 1 per process.
#[cfg(windows)]
fn remove_tray_icon() {
    use windows::Win32::UI::Shell::{NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW};
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowExW, GetWindowThreadProcessId};
    let mut after = None;
    // SAFETY: finds windows by class and asks the shell to drop icons of the ones in this process.
    unsafe {
        while let Ok(hwnd) = FindWindowExW(None, after, windows::core::w!("tray_icon_app"), None) {
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == std::process::id() {
                for id in 1..=8 {
                    let nid = NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: id, ..Default::default() };
                    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                }
            }
            after = Some(hwnd);
        }
    }
}

#[cfg(not(windows))]
fn remove_tray_icon() {}

pub fn wait_for_previous() {
    let mut args = std::env::args().skip_while(|a| a != AFTER_ARG).skip(1);
    let Some(pid) = args.next().and_then(|p| p.parse::<u32>().ok()) else { return };
    #[cfg(windows)]
    // SAFETY: waits on a process handle, closed after.
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            WaitForSingleObject(h, 10_000);
            let _ = CloseHandle(h);
        }
    }
    #[cfg(not(windows))]
    {
        let proc_dir = std::path::PathBuf::from(format!("/proc/{pid}"));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while proc_dir.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn reads_a_blocked_threads_stack() {
        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let t = std::thread::spawn(move || {
            // SAFETY: no arguments.
            tid_tx.send(unsafe { GetCurrentThreadId() }).unwrap();
            let _ = go_rx.recv();
        });
        let tid = tid_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let frames: Vec<String> = read_stack(tid, &AtomicBool::new(false)).into_iter().map(module_offset).collect();
        go_tx.send(()).unwrap();
        t.join().unwrap();
        println!("{}", frames.join(" < "));
        assert!(frames.len() > 3, "{frames:?}");
        assert!(frames[0].starts_with("ntdll.dll+"), "{frames:?}");
        let me = std::env::current_exe().unwrap();
        let me = me.file_name().unwrap().to_string_lossy();
        assert!(frames.iter().any(|f| f.starts_with(&*me)), "{frames:?}");
    }

    #[test]
    fn restart_cap_blocks_fourth_restart_in_window_and_allows_after_expiry() {
        let t0 = 1_700_000_000u64;
        let r1 = record_restart_in_window(&[], t0, 600, 3).unwrap();
        let r2 = record_restart_in_window(&r1, t0 + 65, 600, 3).unwrap();
        let r3 = record_restart_in_window(&r2, t0 + 130, 600, 3).unwrap();
        assert_eq!(r3.len(), 3);
        assert!(record_restart_in_window(&r3, t0 + 200, 600, 3).is_none());
        let r4 = record_restart_in_window(&r3, t0 + 601, 600, 3).unwrap();
        assert_eq!(r4.len(), 3);
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn stack_ptr_check_rejects_null_and_unaligned_and_accepts_stack_local() {
        assert!(!is_readable_stack_ptr(0));
        assert!(!is_readable_stack_ptr(3));
        let local: u64 = 0x1234_5678;
        let ptr = (&local as *const u64) as u64;
        assert!(is_readable_stack_ptr(ptr));
        assert!(!is_readable_stack_ptr(ptr + 1));
    }
}
