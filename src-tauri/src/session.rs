use std::sync::OnceLock;
#[cfg(windows)]
use std::sync::atomic::{AtomicI64, AtomicUsize};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::time::Duration;

#[cfg(windows)]
use tauri::Manager;
use tauri::AppHandle;
#[cfg(windows)]
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
#[cfg(windows)]
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW,
    WTSRegisterSessionNotification, WTSSessionInfoEx,
};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_POWERBROADCAST, WM_WTSSESSION_CHANGE, WNDCLASSW, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};
#[cfg(windows)]
use windows::core::{PWSTR, w};

#[cfg(windows)]
use crate::App;
#[cfg(any(windows, test))]
use crate::model::VaultMode;

static LOCKED: AtomicBool = AtomicBool::new(false);
static APP: OnceLock<AppHandle> = OnceLock::new();
#[cfg(windows)]
static SUSPENDED_AT: AtomicI64 = AtomicI64::new(0);
#[cfg(windows)]
static CLIENTS_AT_SUSPEND: AtomicUsize = AtomicUsize::new(0);

pub fn locked() -> bool {
    LOCKED.load(Ordering::Relaxed)
}

#[cfg(windows)]
pub fn spawn(app: AppHandle) {
    let _ = APP.set(app);
    let started = std::thread::Builder::new().name("session".into()).spawn(|| {
        if let Err(e) = run() {
            log::warn!("Windows locking and sleep not followed: {e}");
        }
    });
    if let Err(e) = started {
        log::warn!("Windows locking and sleep not followed: {e}");
    }
}

#[cfg(not(windows))]
pub fn spawn(app: AppHandle) {
    let _ = APP.set(app);
}

#[cfg(windows)]
fn run() -> windows::core::Result<()> {
    // A message-only window gets no power broadcasts, so this one is hidden.
    // SAFETY: a hidden window of this thread, kept for the app's lifetime; the loop is its pump.
    unsafe {
        let class = WNDCLASSW { lpfnWndProc: Some(on_message), lpszClassName: w!("roalt-session"), ..Default::default() };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("roalt-session"), w!(""), WINDOW_STYLE(0), 0, 0, 0, 0, None, None, None, None)?;
        WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION)?;
        LOCKED.store(locked_now(), Ordering::Relaxed);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

#[cfg(windows)]
fn locked_now() -> bool {
    let mut buf = PWSTR::null();
    let mut len = 0;
    // SAFETY: Windows allocates `buf` (a WTSINFOEXW) for this call; it's read, then freed.
    unsafe {
        if WTSQuerySessionInformationW(None, WTS_CURRENT_SESSION, WTSSessionInfoEx, &mut buf, &mut len).is_err() || buf.is_null() {
            return false;
        }
        let info = &*(buf.0 as *const WTSINFOEXW);
        let locked = info.Level == 1 && info.Data.WTSInfoExLevel1.SessionFlags == WTS_SESSIONSTATE_LOCK as i32;
        WTSFreeMemory(buf.0 as _);
        locked
    }
}

#[cfg(windows)]
unsafe extern "system" fn on_message(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let what = w.0 as u32;
    match msg {
        WM_WTSSESSION_CHANGE if what == WTS_SESSION_LOCK => {
            LOCKED.store(true, Ordering::Relaxed);
            crate::instances::remote_input::release_all();
            went_away(false);
            crate::activity::went_away(crate::commands::now_ms());
            if let Some(app) = APP.get() {
                app.state::<App>().remote.notify_lock_state_changed();
            }
        }
        WM_WTSSESSION_CHANGE if what == WTS_SESSION_UNLOCK => {
            LOCKED.store(false, Ordering::Relaxed);
            if let Some(app) = APP.get() {
                app.state::<App>().remote.notify_lock_state_changed();
                if crate::main_shown() {
                    crate::activity::came_back(app, crate::commands::now_ms());
                }
            }
        }
        WM_POWERBROADCAST if what == PBT_APMSUSPEND => went_away(true),
        WM_POWERBROADCAST if what == PBT_APMRESUMEAUTOMATIC => woke(),
        _ => {}
    }
    // SAFETY: the default for every message (TRUE for a power broadcast).
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

#[cfg(any(windows, test))]
fn should_lock(mode: VaultMode, setting: bool, already: bool, held_open: bool) -> bool {
    mode == VaultMode::Master && setting && !already && !held_open
}

#[cfg(windows)]
fn went_away(asleep: bool) {
    let Some(app) = APP.get() else { return };
    let s = app.state::<App>();
    if asleep {
        crate::instances::rejoin::sleeping();
        SUSPENDED_AT.store(crate::commands::now_ms(), Ordering::Relaxed);
        CLIENTS_AT_SUSPEND.store(s.tracker.clients().len(), Ordering::Relaxed);
    }
    let v = s.db.settings().unwrap_or_else(|e| {
        log::warn!("Windows {}: settings unreadable, using the defaults: {e}", if asleep { "sleeps" } else { "locked" });
        crate::model::Settings::default()
    });
    if should_lock(s.vault.mode(), v.lock_on_session_lock, s.vault.is_locked(), crate::vault_held_open(app)) {
        log::info!("vault locked: Windows {}", if asleep { "goes to sleep" } else { "was locked" });
        crate::commands::lock_vault_now(app);
    }
    if !asleep && v.anti_afk.enabled && !s.tracker.afk_clients().is_empty() {
        crate::activity::record(app, None, None, crate::model::ActivityKind::AfkBlocked, None);
        crate::discord::afk_blocked(app);
    }
}

#[cfg(any(windows, test))]
fn slept_min(suspended_at: i64, now: i64) -> Option<u32> {
    let min = (now - suspended_at) / 60_000;
    (suspended_at > 0 && min >= 1).then(|| u32::try_from(min).unwrap_or(u32::MAX))
}

#[cfg(windows)]
fn woke() {
    let Some(app) = APP.get() else { return };
    let slept = slept_min(SUSPENDED_AT.swap(0, Ordering::Relaxed), crate::commands::now_ms());
    let clients = CLIENTS_AT_SUSPEND.swap(0, Ordering::Relaxed);
    log::info!("Windows woke after {} min of sleep with {clients} clients running: relaunches try again", slept.unwrap_or_default());
    crate::instances::rejoin::woke();
    if let Some(min) = slept {
        crate::activity::record(app, None, None, crate::model::ActivityKind::Woke, Some(&format!("{min} min")));
    }
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        crate::instances::rejoin::retry_now();
        tokio::time::sleep(Duration::from_secs(30)).await;
        if let Some(slept_min) = slept.filter(|_| clients > 0) {
            let relaunching = app.state::<App>().tracker.list().iter().filter(|i| i.relaunching).count();
            crate::discord::notify(app, crate::discord::Event::Woke { slept_min, clients, relaunching });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_unneeded_master_vault_locks() {
        assert!(should_lock(VaultMode::Master, true, false, false));
        assert!(!should_lock(VaultMode::Dpapi, true, false, false), "DPAPI has nothing to lock");
        assert!(!should_lock(VaultMode::Master, false, false, false), "turned off");
        assert!(!should_lock(VaultMode::Master, true, true, false), "already locked");
        assert!(!should_lock(VaultMode::Master, true, false, true), "running clients need it");
    }

    #[test]
    fn counts_whole_minutes_slept() {
        assert_eq!(slept_min(0, 1_000_000_000), None, "never went to sleep");
        assert_eq!(slept_min(1_000_000, 1_059_999), None, "under a minute");
        assert_eq!(slept_min(1_000_000, 1_000_000 + 5 * 3_600_000), Some(300));
    }
}
