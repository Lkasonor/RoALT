// Roblox kicks a client after 20 minutes without input (reason 278). Keys posted to its window
// (WM_KEYDOWN, with or without WM_ACTIVATE) and focus alone don't count; a real SendInput key does
// (measured 2026-11-02).

#[cfg(windows)]
mod windows {
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetLastInputInfo, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_SCANCODE, LASTINPUTINFO, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, SetForegroundWindow};

use crate::instances::{process, window};
use crate::App;
use crate::commands::{instances_changed, now_ms};
use crate::model::Settings;

const IDLE_MS: u32 = 5_000;
const TICK: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_secs(30);
const SETTLE: Duration = Duration::from_millis(500);
const BETWEEN: Duration = Duration::from_millis(100);
const F13: u16 = 0x64;
const RESTORED: Duration = Duration::from_millis(300);

#[derive(Clone, Debug, PartialEq)]
pub struct AfkClient {
    pub id: String,
    pub pid: u32,
    pub since: i64,
}

#[derive(Debug, PartialEq)]
pub enum Plan {
    Wait,
    Busy,
    Press(Vec<String>),
}

pub fn due_at(since: i64, interval_min: u32) -> i64 {
    let every = i64::from(interval_min) * 60_000;
    since + every - since.rem_euclid(every / 5 + 1)
}

pub fn plan(clients: &[AfkClient], now: i64, interval_min: u32, idle_ms: u32) -> Plan {
    let due: Vec<String> = clients.iter().filter(|c| now >= due_at(c.since, interval_min)).map(|c| c.id.clone()).collect();
    if due.is_empty() {
        Plan::Wait
    } else if idle_ms < IDLE_MS {
        Plan::Busy
    } else {
        Plan::Press(due)
    }
}

pub fn awake_wanted(v: &Settings, running: bool, afk_clients: bool) -> bool {
    afk_clients || (v.stay_awake && running && v.relaunches_on())
}

pub fn spawn(app: AppHandle) {
    let started = std::thread::Builder::new().name("anti-afk".into()).spawn(move || {
        loop {
            sleep(tick(&app));
        }
    });
    if let Err(e) = started {
        log::warn!("anti-AFK not running: {e}");
    }
}

fn tick(app: &AppHandle) -> Duration {
    let s = app.state::<App>();
    let v = match s.db.settings() {
        Ok(v) => v,
        Err(e) => {
            log::warn!("anti-AFK: could not read settings: {e}");
            return TICK;
        }
    };
    let clients = if v.anti_afk.enabled { s.tracker.afk_clients() } else { Vec::new() };
    keep_awake(awake_wanted(&v, s.tracker.any_live(), !clients.is_empty()));
    // Windows brings no window to the front while the session is locked.
    if clients.is_empty() || crate::session::locked() {
        return TICK;
    }
    if crate::instances::remote_input::holding() {
        return Duration::from_millis(u64::from(IDLE_MS));
    }
    let clients: Vec<_> = clients.into_iter().filter(|c| !process::hung(c.pid)).collect();
    let idle = idle_ms();
    let ids = match plan(&clients, now_ms(), v.anti_afk.interval_min, idle) {
        Plan::Wait => return TICK,
        Plan::Busy => return Duration::from_millis(u64::from(IDLE_MS.saturating_sub(idle))),
        Plan::Press(ids) => ids,
    };
    let mut failed = false;
    // Our own SendInput moves GetLastInputInfo too.
    let mut ours = last_input();
    if let Some(t) = ours && t != OURS.load(Ordering::Relaxed) {
        USER_AT.store(t, Ordering::Relaxed);
    }
    for c in clients.iter().filter(|c| ids.contains(&c.id)) {
        if last_input() != ours {
            failed = true;
            break;
        }
        let Some((hwnd, minimized)) = process::main_window(c.pid) else {
            log::debug!("anti-AFK: instance {} has no window", c.id);
            continue;
        };
        if minimized {
            window::unhide(c.pid, hwnd);
            sleep(RESTORED);
        }
        let r = press(hwnd);
        if minimized {
            window::hide(hwnd);
        }
        ours = last_input();
        match r {
            Pressed::Yes => {
                log::info!("anti-AFK: pressed F13 in instance {} (minimized: {minimized})", c.id);
                s.tracker.mark_afk(&c.id, now_ms());
                crate::activity::afk_pressed(app, &c.id, true);
            }
            Pressed::No => {
                failed = true;
                log::info!("anti-AFK: instance {} couldn't be brought to the front", c.id);
                crate::activity::afk_pressed(app, &c.id, false);
            }
            Pressed::Interrupted => {
                failed = true;
                break;
            }
        }
        sleep(BETWEEN);
    }
    if let Some(t) = ours {
        OURS.store(t, Ordering::Relaxed);
    }
    instances_changed(app);
    if failed { RETRY } else { TICK }
}

// SetThreadExecutionState is per thread: this one, for the app's lifetime.
fn keep_awake(on: bool) {
    use windows::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
    // SAFETY: only sets this thread's execution state.
    unsafe { SetThreadExecutionState(if on { ES_CONTINUOUS | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS }) };
}

fn last_input() -> Option<u32> {
    let mut li = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: `li` is a local with cbSize set, as GetLastInputInfo requires.
    unsafe { GetLastInputInfo(&mut li) }.as_bool().then_some(li.dwTime)
}

pub(crate) fn idle_ms() -> u32 {
    let Some(t) = last_input() else {
        log::warn!("anti-AFK: GetLastInputInfo failed: {}", std::io::Error::last_os_error());
        return 0;
    };
    // SAFETY: no arguments; the tick count wraps the same way dwTime does.
    unsafe { GetTickCount() }.wrapping_sub(t)
}

static OURS: AtomicU32 = AtomicU32::new(0);
static USER_AT: AtomicU32 = AtomicU32::new(0);

pub(crate) fn note_user() {
    if let Some(t) = last_input()
        && t != OURS.load(Ordering::Relaxed)
    {
        USER_AT.store(t, Ordering::Relaxed);
    }
}

pub(crate) fn mark_ours() {
    if let Some(t) = last_input() {
        OURS.store(t, Ordering::Relaxed);
    }
}

pub(crate) fn user_idle_ms() -> u32 {
    if last_input() == Some(OURS.load(Ordering::Relaxed)) {
        // SAFETY: no arguments; the tick count wraps the same way dwTime does.
        unsafe { GetTickCount() }.wrapping_sub(USER_AT.load(Ordering::Relaxed))
    } else {
        idle_ms()
    }
}

enum Pressed {
    Yes,
    No,
    Interrupted,
}

fn press(hwnd: HWND) -> Pressed {
    // SAFETY: reads which window is in front.
    let prev = unsafe { GetForegroundWindow() };
    // SAFETY: reads which window is in front.
    let sent = to_front(hwnd) && unsafe { GetForegroundWindow() } == hwnd;
    let mut user = false;
    if sent {
        key(VIRTUAL_KEY(0), F13, KEYEVENTF_SCANCODE);
        let after_down = last_input();
        sleep(Duration::from_millis(40));
        user = last_input() != after_down;
        key(VIRTUAL_KEY(0), F13, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP);
        sleep(Duration::from_millis(40));
    }
    // SAFETY: reads which window is in front.
    if !prev.is_invalid() && prev != hwnd && unsafe { GetForegroundWindow() } != prev && !to_front(prev) {
        log::warn!("anti-AFK: couldn't give the focus back to the previous window; stopping this round");
        return Pressed::Interrupted;
    }
    match (sent, user) {
        (_, true) => Pressed::Interrupted,
        (true, false) => Pressed::Yes,
        (false, false) => Pressed::No,
    }
}

// A SetForegroundWindow that worked leaves no window in front until the window's own thread takes
// the focus (0.1 to 15 ms with Roblox clients, measured 2026-11-15).
fn in_front(hwnd: HWND) -> bool {
    let until = Instant::now() + SETTLE;
    loop {
        // SAFETY: reads which window is in front.
        let now = unsafe { GetForegroundWindow() };
        if !now.is_invalid() || Instant::now() >= until {
            return now == hwnd;
        }
        sleep(Duration::from_millis(1));
    }
}

// A zero-movement mouse input makes this process the last input source, which lifts Windows'
// foreground lock without any window reacting (an ALT tap would open menus).
pub fn to_front(hwnd: HWND) -> bool {
    // SAFETY: a window-manager call on a top-level window handle; one that is gone just fails.
    if unsafe { SetForegroundWindow(hwnd) }.as_bool() && in_front(hwnd) {
        return true;
    }
    // SAFETY: attaches this thread's input to the foreground thread only for these calls; both thread ids are live.
    unsafe {
        let fg_thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let me = GetCurrentThreadId();
        if fg_thread != 0 && fg_thread != me && AttachThreadInput(me, fg_thread, true).as_bool() {
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = AttachThreadInput(me, fg_thread, false);
        }
    }
    if in_front(hwnd) {
        return true;
    }
    if crate::session::locked() {
        return false;
    }
    let nudge = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx: 0, dy: 0, dwFlags: MOUSEEVENTF_MOVE, ..Default::default() } },
    };
    // SAFETY: one fully initialised mouse INPUT and its size, as SendInput requires.
    if unsafe { SendInput(&[nudge], size_of::<INPUT>() as i32) } == 0 {
        log::debug!("anti-AFK: mouse nudge not sent: {}", std::io::Error::last_os_error());
    }
    // SAFETY: as the first SetForegroundWindow.
    let _ = unsafe { SetForegroundWindow(hwnd) };
    in_front(hwnd)
}

pub fn key(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) {
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    };
    // SAFETY: one fully initialised keyboard INPUT and its size, as SendInput requires.
    if unsafe { SendInput(&[input], size_of::<INPUT>() as i32) } == 0 {
        log::warn!("anti-AFK: SendInput sent no key: {}", std::io::Error::last_os_error());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(id: &str, since: i64) -> AfkClient {
        AfkClient { id: id.into(), pid: 1, since }
    }

    #[test]
    fn stays_awake_only_for_supervised_clients() {
        let off = Settings { stay_awake: false, auto_rejoin: true, ..Settings::default() };
        let rejoin = Settings { auto_rejoin: true, ..Settings::default() };
        let timed = Settings { restart_every_h: 6, ..Settings::default() };
        assert!(awake_wanted(&off, false, true), "anti-AFK clients keep it awake whatever stayAwake says");
        assert!(awake_wanted(&rejoin, true, false));
        assert!(awake_wanted(&timed, true, false));
        assert!(!awake_wanted(&Settings::default(), true, false), "nothing looks after them");
        assert!(!awake_wanted(&rejoin, false, false), "no clients");
        assert!(!awake_wanted(&off, true, false), "stayAwake off");
    }

    #[test]
    fn presses_up_to_a_fifth_early_and_never_late() {
        let every = 15 * 60_000;
        let dues: Vec<i64> = (0..500).map(|i| 1_700_000_000_000 + i * 7_919).map(|since| due_at(since, 15) - since).collect();
        assert!(dues.iter().all(|&d| (every - every / 5..=every).contains(&d)));
        assert!(dues.iter().any(|&d| d < every - every / 10), "the interval varies");
    }

    #[test]
    fn presses_only_due_clients_while_the_user_is_away() {
        let min = 60_000;
        let clients = [client("a", 0), client("b", 10 * min), client("c", 15 * min + 1)];
        let ids = |v: &[&str]| Plan::Press(v.iter().map(|s| s.to_string()).collect());
        assert_eq!(plan(&clients, 15 * min - 1, 15, 60_000), Plan::Wait);
        assert_eq!(plan(&[], 99 * min, 15, 60_000), Plan::Wait);
        assert_eq!(plan(&clients, 15 * min, 15, 60_000), ids(&["a"]));
        assert_eq!(plan(&clients, 25 * min, 15, 5_000), ids(&["a", "b"]));
        assert_eq!(plan(&clients, 25 * min, 15, 4_999), Plan::Busy);
        assert_eq!(plan(&clients, 25 * min, 15, 0), Plan::Busy);
        assert_eq!(plan(&clients, 5 * min, 15, 0), Plan::Wait);
        assert_eq!(plan(&clients, 31 * min, 1, 10_000), ids(&["a", "b", "c"]));
    }

    #[test]
    #[ignore]
    fn fronts_real_clients() {
        let clients: Vec<HWND> =
            process::roblox_processes().iter().filter_map(|p| process::main_window(p.pid)).filter(|&(_, minimized)| !minimized).map(|(w, _)| w).collect();
        assert!(!clients.is_empty(), "needs a Roblox client that isn't minimized");
        while idle_ms() < IDLE_MS {
            sleep(Duration::from_millis(250));
        }
        // SAFETY: reads which window is in front.
        let prev = unsafe { GetForegroundWindow() };
        assert!(!prev.is_invalid(), "needs a window in front to go back to");
        let mut failed = 0;
        for &w in clients.iter().cycle().take(clients.len() * 5) {
            failed += usize::from(!to_front(w)) + usize::from(!to_front(prev));
        }
        assert_eq!(failed, 0, "times a window didn't come to the front, of {}", clients.len() * 10);
    }
}

}

#[cfg(windows)]
pub use windows::{AfkClient, Plan, awake_wanted, due_at, plan, spawn};

#[cfg(windows)]
pub(crate) use windows::{idle_ms, mark_ours, note_user, user_idle_ms};

#[cfg(windows)]
pub(super) use windows::{key, to_front};

#[cfg(not(windows))]
mod linux {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{LazyLock, Once, OnceLock};
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    use tauri::{AppHandle, Manager};

    use crate::App;
    use crate::commands::{instances_changed, now_ms};
    use crate::instances::process::WindowHandle as HWND;
    use crate::instances::{process, remote_input, window};
    use crate::model::Settings;

    const IDLE_MS: u32 = 5_000;
    const TICK: Duration = Duration::from_secs(10);
    const RETRY: Duration = Duration::from_secs(30);
    const RESTORED: Duration = Duration::from_millis(300);
    const BETWEEN: Duration = Duration::from_millis(100);
    const F13: u16 = 0x64;
    const UNKNOWN_IDLE_MS: u32 = 60_000;
    pub const KEYEVENTF_SCANCODE: u32 = 0;
    pub const KEYEVENTF_KEYUP: u32 = 1;

    static YDOTOOL: LazyLock<bool> = LazyLock::new(|| window::has_tool("ydotool"));
    static XDOTOOL: LazyLock<bool> = LazyLock::new(|| window::has_tool("xdotool"));
    static WMCTRL: LazyLock<bool> = LazyLock::new(|| window::has_tool("wmctrl"));

    #[derive(Clone, Debug, PartialEq)]
    pub struct AfkClient {
        pub id: String,
        pub pid: u32,
        pub since: i64,
    }

    #[derive(Debug, PartialEq)]
    pub enum Plan {
        Wait,
        Busy,
        Press(Vec<String>),
    }

    pub fn due_at(since: i64, interval_min: u32) -> i64 {
        let every = i64::from(interval_min) * 60_000;
        since + every - since.rem_euclid(every / 5 + 1)
    }

    pub fn plan(clients: &[AfkClient], now: i64, interval_min: u32, idle_ms: u32) -> Plan {
        let due: Vec<String> = clients.iter().filter(|c| now >= due_at(c.since, interval_min)).map(|c| c.id.clone()).collect();
        if due.is_empty() {
            Plan::Wait
        } else if idle_ms < IDLE_MS {
            Plan::Busy
        } else {
            Plan::Press(due)
        }
    }

    pub fn awake_wanted(v: &Settings, running: bool, afk_clients: bool) -> bool {
        afk_clients || (v.stay_awake && running && v.relaunches_on())
    }

    pub fn spawn(app: AppHandle) {
        let started = std::thread::Builder::new().name("anti-afk".into()).spawn(move || {
            loop {
                sleep(tick(&app));
            }
        });
        if let Err(e) = started {
            log::warn!("anti-AFK not running: {e}");
        }
    }

    fn tick(app: &AppHandle) -> Duration {
        let s = app.state::<App>();
        let v = match s.db.settings() {
            Ok(v) => v,
            Err(e) => {
                log::warn!("anti-AFK: could not read settings: {e}");
                return TICK;
            }
        };
        let clients = if v.anti_afk.enabled { s.tracker.afk_clients() } else { Vec::new() };
        keep_awake(awake_wanted(&v, s.tracker.any_live(), !clients.is_empty()));
        if clients.is_empty() || crate::session::locked() {
            return TICK;
        }
        if remote_input::holding() {
            return Duration::from_millis(u64::from(IDLE_MS));
        }
        let clients: Vec<_> = clients.into_iter().filter(|c| !process::hung(c.pid)).collect();
        let idle = idle_ms();
        let ids = match plan(&clients, now_ms(), v.anti_afk.interval_min, idle) {
            Plan::Wait => return TICK,
            Plan::Busy => return Duration::from_millis(u64::from(IDLE_MS.saturating_sub(idle))),
            Plan::Press(ids) => ids,
        };
        if !input_available() {
            warn_missing_once();
            return TICK;
        }
        let mut failed = false;
        let mut ours = last_input();
        if let Some(t) = ours
            && t != OURS.load(Ordering::Relaxed)
        {
            USER_AT.store(t, Ordering::Relaxed);
        }
        for c in clients.iter().filter(|c| ids.contains(&c.id)) {
            if last_input() != ours {
                failed = true;
                break;
            }
            let Some((hwnd, minimized)) = process::main_window(c.pid) else {
                log::debug!("anti-AFK: instance {} has no window", c.id);
                continue;
            };
            if minimized {
                window::unhide(c.pid, hwnd);
                sleep(RESTORED);
            }
            let r = press(hwnd);
            if minimized {
                window::hide(hwnd);
            }
            ours = last_input();
            match r {
                Pressed::Yes => {
                    log::info!("anti-AFK: pressed F13 in instance {} (minimized: {minimized})", c.id);
                    s.tracker.mark_afk(&c.id, now_ms());
                    crate::activity::afk_pressed(app, &c.id, true);
                }
                Pressed::No => {
                    failed = true;
                    log::info!("anti-AFK: instance {} couldn't be brought to the front", c.id);
                    crate::activity::afk_pressed(app, &c.id, false);
                }
                Pressed::Interrupted => {
                    failed = true;
                    break;
                }
            }
            sleep(BETWEEN);
        }
        if let Some(t) = ours {
            OURS.store(t, Ordering::Relaxed);
        }
        instances_changed(app);
        if failed { RETRY } else { TICK }
    }

    fn keep_awake(_on: bool) {}

    fn tick_ms() -> u32 {
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u32
    }

    fn x_idle_ms() -> Option<u32> {
        static AVAILABLE: LazyLock<bool> = LazyLock::new(|| window::has_tool("xprintidle"));
        if !*AVAILABLE {
            return None;
        }
        let ms: u64 = window::tool_output("xprintidle", &[])?.parse().ok()?;
        Some(u32::try_from(ms).unwrap_or(u32::MAX))
    }

    fn last_input() -> Option<u32> {
        x_idle_ms().map(|idle| tick_ms().wrapping_sub(idle))
    }

    pub fn idle_ms() -> u32 {
        match last_input() {
            Some(t) => tick_ms().wrapping_sub(t),
            None => UNKNOWN_IDLE_MS,
        }
    }

    static OURS: AtomicU32 = AtomicU32::new(0);
    static USER_AT: AtomicU32 = AtomicU32::new(0);

    pub fn note_user() {
        if let Some(t) = last_input()
            && t != OURS.load(Ordering::Relaxed)
        {
            USER_AT.store(t, Ordering::Relaxed);
        }
    }

    pub fn mark_ours() {
        if let Some(t) = last_input() {
            OURS.store(t, Ordering::Relaxed);
        }
    }

    pub fn user_idle_ms() -> u32 {
        if last_input().is_some_and(|t| t == OURS.load(Ordering::Relaxed)) {
            tick_ms().wrapping_sub(USER_AT.load(Ordering::Relaxed))
        } else {
            idle_ms()
        }
    }

    fn input_available() -> bool {
        *YDOTOOL || *XDOTOOL
    }

    fn x11() -> bool {
        std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
    }

    fn warn_missing_once() {
        static WARNED: Once = Once::new();
        WARNED.call_once(|| log::warn!("anti-AFK: install ydotool or xdotool to send keystrokes; anti-AFK is idle until then"));
    }

    fn scan_codes(scan: u16) -> Option<(&'static str, u16)> {
        Some(match scan {
            0x02 => ("1", 2),
            0x03 => ("2", 3),
            0x04 => ("3", 4),
            0x05 => ("4", 5),
            0x06 => ("5", 6),
            0x07 => ("6", 7),
            0x08 => ("7", 8),
            0x09 => ("8", 9),
            0x0A => ("9", 10),
            0x0B => ("0", 11),
            0x0F => ("Tab", 15),
            0x10 => ("q", 16),
            0x11 => ("w", 17),
            0x12 => ("e", 18),
            0x13 => ("r", 19),
            0x1E => ("a", 30),
            0x1F => ("s", 31),
            0x20 => ("d", 32),
            0x21 => ("f", 33),
            0x22 => ("g", 34),
            0x2A => ("Shift_L", 42),
            0x39 => ("space", 57),
            0x64 => ("F13", 183),
            _ => return None,
        })
    }

    pub fn key(_vk: u16, scan: u16, flags: u32) {
        let Some((name, code)) = scan_codes(scan) else {
            log::debug!("anti-AFK: unknown scan code {scan:#x}");
            return;
        };
        let up = flags & KEYEVENTF_KEYUP != 0;
        if *YDOTOOL {
            let arg = format!("{code}:{}", if up { 0 } else { 1 });
            if window::run_tool("ydotool", &["key", arg.as_str()]) {
                return;
            }
        }
        if *XDOTOOL && x11() {
            let action = if up { "keyup" } else { "keydown" };
            if window::run_tool("xdotool", &[action, name]) {
                return;
            }
        }
        if !input_available() {
            warn_missing_once();
        } else {
            log::debug!("anti-AFK: could not send key {name}");
        }
    }

    enum Pressed {
        Yes,
        No,
        Interrupted,
    }

    fn press(hwnd: HWND) -> Pressed {
        let prev = window::foreground_window();
        let sent = to_front(hwnd);
        if sent {
            key(0, F13, KEYEVENTF_SCANCODE);
            sleep(Duration::from_millis(40));
            key(0, F13, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP);
            sleep(Duration::from_millis(40));
        }
        if let Some(prev) = prev
            && prev != hwnd
            && window::foreground_window() != Some(prev)
            && !to_front(prev)
        {
            log::warn!("anti-AFK: couldn't give the focus back to the previous window; stopping this round");
            return Pressed::Interrupted;
        }
        if sent { Pressed::Yes } else { Pressed::No }
    }

    pub fn to_front(hwnd: HWND) -> bool {
        if !x11() {
            return true;
        }
        let wmctrl = *WMCTRL;
        let xdotool = *XDOTOOL;
        if !wmctrl && !xdotool {
            return true;
        }
        let hex = format!("0x{hwnd:x}");
        let id = hwnd.to_string();
        let mut activated = false;
        if wmctrl {
            activated |= window::run_tool("wmctrl", &["-i", "-a", hex.as_str()]);
        }
        if xdotool {
            activated |= window::run_tool("xdotool", &["windowactivate", id.as_str()]);
        }
        if !activated && xdotool {
            activated = window::run_tool("xdotool", &["windowraise", id.as_str()]);
        }
        if !activated {
            return false;
        }
        sleep(Duration::from_millis(20));
        window::foreground_window().is_none_or(|fg| fg == hwnd)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn client(id: &str, since: i64) -> AfkClient {
            AfkClient { id: id.into(), pid: 1, since }
        }

        #[test]
        fn stays_awake_only_for_supervised_clients() {
            let off = Settings { stay_awake: false, auto_rejoin: true, ..Settings::default() };
            let rejoin = Settings { auto_rejoin: true, ..Settings::default() };
            let timed = Settings { restart_every_h: 6, ..Settings::default() };
            assert!(awake_wanted(&off, false, true), "anti-AFK clients keep it awake whatever stayAwake says");
            assert!(awake_wanted(&rejoin, true, false));
            assert!(awake_wanted(&timed, true, false));
            assert!(!awake_wanted(&Settings::default(), true, false), "nothing looks after them");
            assert!(!awake_wanted(&rejoin, false, false), "no clients");
            assert!(!awake_wanted(&off, true, false), "stayAwake off");
        }

        #[test]
        fn presses_up_to_a_fifth_early_and_never_late() {
            let every = 15 * 60_000;
            let dues: Vec<i64> = (0..500).map(|i| 1_700_000_000_000 + i * 7_919).map(|since| due_at(since, 15) - since).collect();
            assert!(dues.iter().all(|&d| (every - every / 5..=every).contains(&d)));
            assert!(dues.iter().any(|&d| d < every - every / 10), "the interval varies");
        }

        #[test]
        fn presses_only_due_clients_while_the_user_is_away() {
            let min = 60_000;
            let clients = [client("a", 0), client("b", 10 * min), client("c", 15 * min + 1)];
            let ids = |v: &[&str]| Plan::Press(v.iter().map(|s| s.to_string()).collect());
            assert_eq!(plan(&clients, 15 * min - 1, 15, 60_000), Plan::Wait);
            assert_eq!(plan(&[], 99 * min, 15, 60_000), Plan::Wait);
            assert_eq!(plan(&clients, 15 * min, 15, 60_000), ids(&["a"]));
            assert_eq!(plan(&clients, 25 * min, 15, 5_000), ids(&["a", "b"]));
            assert_eq!(plan(&clients, 25 * min, 15, 4_999), Plan::Busy);
            assert_eq!(plan(&clients, 25 * min, 15, 0), Plan::Busy);
            assert_eq!(plan(&clients, 5 * min, 15, 0), Plan::Wait);
            assert_eq!(plan(&clients, 31 * min, 1, 10_000), ids(&["a", "b", "c"]));
        }
    }
}

#[cfg(not(windows))]
pub use linux::{AfkClient, Plan, awake_wanted, due_at, plan, spawn};

#[cfg(not(windows))]
pub(crate) use linux::{idle_ms, mark_ours, note_user, user_idle_ms};

#[cfg(not(windows))]
pub(super) use linux::{KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, key, to_front};
