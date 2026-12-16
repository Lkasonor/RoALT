// Frame timing: Windows reads ETW present events through the DXGI provider. Other platforms compile
// the same public API as an empty implementation.

#[cfg(windows)]
mod win {
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::Security::{CheckTokenMembership, CreateWellKnownSid, PSID, SECURITY_MAX_SID_SIZE, WELL_KNOWN_SID_TYPE, WinBuiltinAdministratorsSid, WinBuiltinPerfLoggingUsersSid};
use windows::Win32::System::Diagnostics::Etw::{
    CONTROLTRACE_HANDLE, CloseTrace, ControlTraceW, ENABLE_TRACE_PARAMETERS, ENABLE_TRACE_PARAMETERS_VERSION_2, EVENT_CONTROL_CODE_ENABLE_PROVIDER,
    EVENT_ENABLE_PROPERTY_IGNORE_KEYWORD_0, EVENT_FILTER_DESCRIPTOR, EVENT_FILTER_EVENT_ID, EVENT_FILTER_TYPE_EVENT_ID, EVENT_HEADER_FLAG_32_BIT_HEADER, EVENT_RECORD,
    EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW, EVENT_TRACE_LOGFILEW_0, EVENT_TRACE_LOGFILEW_1, EVENT_TRACE_PROPERTIES, EVENT_TRACE_REAL_TIME_MODE, EnableTraceEx2,
    OpenTraceW, PROCESS_TRACE_MODE_EVENT_RECORD, PROCESS_TRACE_MODE_RAW_TIMESTAMP, PROCESS_TRACE_MODE_REAL_TIME, ProcessTrace, StartTraceW, TRACE_LEVEL_INFORMATION,
    WNODE_FLAG_TRACED_GUID,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::core::{BOOL, GUID, PCWSTR, PWSTR, w};

use super::{Block, Fps, Presents, summary};
use crate::error::{AppError, Result};
use crate::instances::qos::{Refusals, run_elevated};
use crate::model::FrameTiming;

const NAME: PCWSTR = w!("RoALT-FrameTiming");
const DXGI: GUID = GUID::from_u128(0xCA11C036_0102_4A2D_A6AD_F03CFED5D3C9);
const PRESENT_START: u16 = 42;
const KEYWORDS: u64 = 0x8000_0000_0000_0002;
const PRESENT_TEST: u32 = 1;
const WINDOW_S: i64 = 20;
const RETRY: Duration = Duration::from_secs(60);
const PERF_LOG_USERS: &str = "S-1-5-32-559";

#[derive(Default)]
struct Rings {
    watch: Vec<u32>,
    by_pid: HashMap<u32, VecDeque<i64>>,
}

static RINGS: LazyLock<Mutex<Rings>> = LazyLock::new(Default::default);

enum Session {
    Off,
    On(CONTROLTRACE_HANDLE),
    Denied,
    Failed,
}

struct State {
    session: Session,
    tried: Option<Instant>,
    allowed: bool,
    closing: bool,
}

static STATE: Mutex<State> = Mutex::new(State { session: Session::Off, tried: None, allowed: false, closing: false });
static READERS: AtomicUsize = AtomicUsize::new(0);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn sync(on: bool, pids: &[u32]) {
    {
        let mut r = lock(&RINGS);
        if r.watch != pids {
            r.watch = pids.to_vec();
            r.by_pid.retain(|p, _| pids.contains(p));
        }
    }
    let want = on && !pids.is_empty() && can_trace();
    let mut st = lock(&STATE);
    if st.closing {
        return;
    }
    if let Session::On(h) = st.session
        && READERS.load(Ordering::Acquire) == 0
    {
        log::warn!("frame timing: the session ended from outside");
        end(h);
        st.session = Session::Failed;
    }
    let due = matches!(st.session, Session::Off) || st.tried.is_some_and(|t| t.elapsed() >= RETRY);
    match st.session {
        Session::On(h) if !want => {
            end(h);
            st.session = Session::Off;
        }
        Session::On(_) => {}
        _ if want && due => {
            st.tried = Some(Instant::now());
            st.session = start();
        }
        _ => {}
    }
}

pub fn stop() {
    let mut st = lock(&STATE);
    st.closing = true;
    if let Session::On(h) = st.session {
        end(h);
        st.session = Session::Off;
    }
}

pub fn status() -> FrameTiming {
    let st = lock(&STATE);
    let needs = if st.allowed { FrameTiming::SignOut } else { FrameTiming::NeedsAccess };
    match st.session {
        Session::On(_) => FrameTiming::On,
        Session::Failed => FrameTiming::Failed,
        Session::Denied => needs,
        Session::Off if can_trace() => FrameTiming::Idle,
        Session::Off => needs,
    }
}

pub fn stats(pid: u32) -> Option<Fps> {
    let (now, freq) = (qpc()?, freq()?);
    let stamps: Vec<i64> = lock(&RINGS).by_pid.get(&pid)?.iter().copied().filter(|&t| now - t <= WINDOW_S * freq).collect();
    summary(&stamps, freq)
}

pub fn presents(pid: u32) -> Option<Presents> {
    let (now, freq) = (qpc()?, freq()?);
    let stamps = lock(&RINGS).by_pid.get(&pid)?.iter().copied().collect();
    Some(Presents { stamps, now, freq })
}

pub fn block(pid: u32, end_s_ago: i64, len_s: i64) -> Option<Block> {
    presents(pid).map(|p| p.block(end_s_ago, len_s))
}

pub fn ever_presented(pid: u32) -> bool {
    lock(&RINGS).by_pid.contains_key(&pid)
}

pub fn allow() -> Result<()> {
    let var = |k| std::env::var(k).unwrap_or_default();
    let script = script(&member(&var("USERDOMAIN"), &var("USERNAME"))?);
    run_elevated(
        &script,
        Refusals {
            declined: tr!("Frame timing needs admin rights once; the prompt was declined."),
            late: tr!("Windows didn't answer in time. Try again."),
            refused: |code| tr!("Windows didn't add you to Performance Log Users (PowerShell exit code {code}).", code = code),
        },
    )?;
    lock(&STATE).allowed = true;
    log::info!("frame timing: this Windows user is now in Performance Log Users, it applies after signing in again");
    Ok(())
}

fn member(domain: &str, user: &str) -> Result<String> {
    let plain = |s: &str| s.chars().count() <= 256 && s.starts_with(char::is_alphanumeric) && s.chars().all(|c| c.is_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-'));
    if !plain(domain) || !plain(user) {
        return Err(AppError::Invalid(tr!("Your Windows user name has characters RoALT can't pass on safely. Add yourself to Performance Log Users by hand.")));
    }
    Ok(format!(r"{domain}\{user}"))
}

fn script(member: &str) -> String {
    format!(
        "$ErrorActionPreference = 'Stop'; try {{ Add-LocalGroupMember -SID '{PERF_LOG_USERS}' -Member '{member}' }} \
         catch [Microsoft.PowerShell.Commands.MemberExistsException] {{ }}"
    )
}

fn qpc() -> Option<i64> {
    let mut n = 0;
    // SAFETY: writes one i64 to a local.
    unsafe { QueryPerformanceCounter(&mut n) }.ok()?;
    Some(n)
}

fn freq() -> Option<i64> {
    static FREQ: OnceLock<Option<i64>> = OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut n = 0;
        // SAFETY: writes one i64 to a local.
        unsafe { QueryPerformanceFrequency(&mut n) }.ok()?;
        (n > 0).then_some(n)
    })
}

// Token groups are fixed at sign-in, so the answer holds for the whole run.
fn can_trace() -> bool {
    static CAN: OnceLock<bool> = OnceLock::new();
    *CAN.get_or_init(|| member_of(WinBuiltinPerfLoggingUsersSid) || member_of(WinBuiltinAdministratorsSid))
}

fn member_of(kind: WELL_KNOWN_SID_TYPE) -> bool {
    let mut sid = [0u32; SECURITY_MAX_SID_SIZE as usize / 4];
    let mut size = SECURITY_MAX_SID_SIZE;
    let mut is = BOOL(0);
    let psid = PSID(sid.as_mut_ptr().cast());
    // SAFETY: `sid` is SECURITY_MAX_SID_SIZE bytes, 4-aligned, and `size` says so; `is` is a local.
    unsafe { CreateWellKnownSid(kind, None, Some(psid), &mut size).is_ok() && CheckTokenMembership(None, psid, &mut is).is_ok() && is.as_bool() }
}

#[repr(C)]
struct Props {
    p: EVENT_TRACE_PROPERTIES,
    name: [u16; 64],
}

fn props() -> Props {
    let mut p = Props { p: EVENT_TRACE_PROPERTIES::default(), name: [0; 64] };
    p.p.Wnode.BufferSize = size_of::<Props>() as u32;
    p.p.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
    p.p.Wnode.ClientContext = 1;
    p.p.LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
    p.p.BufferSize = 64;
    p.p.MinimumBuffers = 4;
    p.p.MaximumBuffers = 32;
    p.p.FlushTimer = 1;
    p.p.LoggerNameOffset = size_of::<EVENT_TRACE_PROPERTIES>() as u32;
    p
}

fn control_stop(h: CONTROLTRACE_HANDLE, name: PCWSTR) -> WIN32_ERROR {
    let mut p = props();
    // SAFETY: `p` is a full properties buffer with room for the name ETW writes back.
    unsafe { ControlTraceW(h, name, (&raw mut p).cast(), EVENT_TRACE_CONTROL_STOP) }
}

fn end(h: CONTROLTRACE_HANDLE) {
    match control_stop(h, PCWSTR::null()) {
        ERROR_SUCCESS => log::info!("frame timing: stopped"),
        e => log::warn!("frame timing: could not stop the session: {}", windows::core::Error::from(e).message()),
    }
}

fn start() -> Session {
    let begin = |h: &mut CONTROLTRACE_HANDLE| {
        let mut p = props();
        // SAFETY: `p` is a full properties buffer with room for the name; `h` is a local.
        unsafe { StartTraceW(h, NAME, (&raw mut p).cast()) }
    };
    let mut h = CONTROLTRACE_HANDLE::default();
    let mut r = begin(&mut h);
    if r == ERROR_ALREADY_EXISTS {
        log::info!("frame timing: stopping a session left over from an earlier run");
        let _ = control_stop(CONTROLTRACE_HANDLE::default(), NAME);
        r = begin(&mut h);
    }
    match r {
        ERROR_SUCCESS => {}
        ERROR_ACCESS_DENIED => {
            log::info!("frame timing: Windows refused the session (not in Performance Log Users)");
            return Session::Denied;
        }
        e => {
            log::warn!("frame timing: could not start: {}", windows::core::Error::from(e).message());
            return Session::Failed;
        }
    }
    match enable(h).and_then(|()| consume()) {
        Ok(()) => {
            log::info!("frame timing: started");
            Session::On(h)
        }
        Err(e) => {
            log::warn!("frame timing: could not start: {}", e.message());
            end(h);
            Session::Failed
        }
    }
}

fn enable(h: CONTROLTRACE_HANDLE) -> windows::core::Result<()> {
    let ids = EVENT_FILTER_EVENT_ID { FilterIn: true, Reserved: 0, Count: 1, Events: [PRESENT_START] };
    let mut filter = EVENT_FILTER_DESCRIPTOR { Ptr: &raw const ids as u64, Size: size_of_val(&ids) as u32, Type: EVENT_FILTER_TYPE_EVENT_ID };
    let params = ENABLE_TRACE_PARAMETERS {
        Version: ENABLE_TRACE_PARAMETERS_VERSION_2,
        EnableProperty: EVENT_ENABLE_PROPERTY_IGNORE_KEYWORD_0,
        EnableFilterDesc: &mut filter,
        FilterDescCount: 1,
        ..Default::default()
    };
    // SAFETY: `params`, `filter` and `ids` are locals that outlive the call.
    unsafe { EnableTraceEx2(h, &DXGI, EVENT_CONTROL_CODE_ENABLE_PROVIDER.0, TRACE_LEVEL_INFORMATION as u8, KEYWORDS, 0, 0, Some(&params)) }.ok()
}

fn consume() -> windows::core::Result<()> {
    let mut name: Vec<u16> = "RoALT-FrameTiming".encode_utf16().chain([0]).collect();
    let mut log = EVENT_TRACE_LOGFILEW {
        LoggerName: PWSTR(name.as_mut_ptr()),
        Anonymous1: EVENT_TRACE_LOGFILEW_0 { ProcessTraceMode: PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD | PROCESS_TRACE_MODE_RAW_TIMESTAMP },
        Anonymous2: EVENT_TRACE_LOGFILEW_1 { EventRecordCallback: Some(on_event) },
        ..Default::default()
    };
    // SAFETY: `log` and the name it points at are locals that outlive the call.
    let trace = unsafe { OpenTraceW(&mut log) };
    if trace.Value == u64::MAX {
        return Err(windows::core::Error::from_thread());
    }
    READERS.fetch_add(1, Ordering::AcqRel);
    std::thread::Builder::new()
        .name("frame-timing".into())
        .spawn(move || {
            // SAFETY: `trace` came from OpenTraceW; ProcessTrace returns once the session stops, then it is closed once.
            unsafe {
                if let Err(e) = ProcessTrace(&[trace], None, None).ok() {
                    log::debug!("frame timing: the reader ended: {}", e.message());
                }
                let _ = CloseTrace(trace);
            }
            READERS.fetch_sub(1, Ordering::AcqRel);
        })
        .map(|_| ())
        .map_err(|e| {
            // SAFETY: the reader thread never started, so nothing else closes `trace`.
            let _ = unsafe { CloseTrace(trace) };
            READERS.fetch_sub(1, Ordering::AcqRel);
            windows::core::Error::new(windows::core::HRESULT(-1), e.to_string())
        })
}

unsafe extern "system" fn on_event(e: *mut EVENT_RECORD) {
    // SAFETY: ETW passes a valid record that lives for the whole callback.
    let e = unsafe { &*e };
    let h = &e.EventHeader;
    if h.ProviderId != DXGI || h.EventDescriptor.Id != PRESENT_START || tested(e) {
        return;
    }
    let Some(freq) = freq() else { return };
    let mut r = lock(&RINGS);
    if !r.watch.contains(&h.ProcessId) {
        return;
    }
    let ring = r.by_pid.entry(h.ProcessId).or_default();
    ring.push_back(h.TimeStamp);
    while ring.front().is_some_and(|&t| h.TimeStamp - t > WINDOW_S * freq) {
        ring.pop_front();
    }
}

fn tested(e: &EVENT_RECORD) -> bool {
    let pointer = if u32::from(e.EventHeader.Flags) & EVENT_HEADER_FLAG_32_BIT_HEADER != 0 { 4 } else { 8 };
    if e.UserData.is_null() || usize::from(e.UserDataLength) < pointer + 4 {
        return false;
    }
    // SAFETY: UserDataLength bytes at UserData stay readable during the callback, and the read is in range.
    let flags = unsafe { e.UserData.cast::<u8>().add(pointer).cast::<u32>().read_unaligned() };
    flags & PRESENT_TEST != 0
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_user_names_reach_the_script() {
        assert_eq!(member("DESKTOP-1", "Jānis Bērziņš").unwrap(), r"DESKTOP-1\Jānis Bērziņš");
        assert_eq!(member("AzureAD", "first.last_2").unwrap(), r"AzureAD\first.last_2");
        for (d, u) in [("PC", "o'brien"), ("PC", "a‘b"), ("PC", "a;b"), ("PC", "$x"), ("PC", "a`b"), ("PC", "a\"b"), ("PC", ""), ("", "me"), ("PC", " me"), ("P\\C", "me")] {
            assert!(matches!(member(d, u), Err(AppError::Invalid(_))), "{d}\\{u}");
        }
        let s = script(&member("PC", "me").unwrap());
        assert!(s.contains(r"Add-LocalGroupMember -SID 'S-1-5-32-559' -Member 'PC\me'"), "{s}");
        assert!(!s.contains('"'), "it goes inside -Command \"...\"");
    }
}
}

#[cfg(windows)]
pub use win::{allow, block, ever_presented, presents, stats, status, stop, sync};


#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fps {
    pub avg: f64,
    pub low: f64,
}

/// Frame times over one span of presents. Each interval belongs to the span its later present falls in, so spans side by side never share one.
/// With no interval in the span, the times are 0.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Block {
    pub frames: u32,
    pub avg_ms: f64,
    pub tail_ms: f64,
    pub max_ms: f64,
    pub hitches: u32,
}

pub struct Presents {
    stamps: Vec<i64>,
    now: i64,
    freq: i64,
}

impl Presents {
    /// The span of `len_s` seconds that ends `end_s_ago` seconds before this copy was taken.
    pub fn block(&self, end_s_ago: i64, len_s: i64) -> Block {
        let to = self.now - end_s_ago * self.freq;
        block_of(&self.stamps, to - len_s * self.freq, to, self.freq)
    }
}

const MIN_FRAMES: usize = 200;
const HITCH_TIMES: f64 = 2.5;
const HITCH_MIN_MS: f64 = 50.0;

fn summary(stamps: &[i64], freq: i64) -> Option<Fps> {
    let mut ms: Vec<f64> = stamps.windows(2).map(|w| (w[1] - w[0]) as f64 * 1000.0 / freq as f64).collect();
    if ms.len() < MIN_FRAMES {
        return None;
    }
    let avg = 1000.0 / (ms.iter().sum::<f64>() / ms.len() as f64);
    let at = (ms.len() * 99).div_ceil(100) - 1;
    let p99 = *ms.select_nth_unstable_by(at, f64::total_cmp).1;
    (avg.is_finite() && p99 > 0.0).then(|| Fps { avg, low: 1000.0 / p99 })
}

fn block_of(stamps: &[i64], from: i64, to: i64, freq: i64) -> Block {
    let inside = |t: i64| t > from && t <= to;
    let frames = stamps.iter().filter(|&&t| inside(t)).count() as u32;
    let mut ms: Vec<f64> = stamps.windows(2).filter(|w| inside(w[1])).map(|w| (w[1] - w[0]) as f64 * 1000.0 / freq as f64).collect();
    if ms.is_empty() {
        return Block { frames, ..Block::default() };
    }
    ms.sort_unstable_by(f64::total_cmp);
    let n = ms.len();
    let tail = if n >= MIN_FRAMES { ms[(n * 99).div_ceil(100) - 1] } else { ms[n.saturating_sub(2)] };
    let hitch = (HITCH_TIMES * ms[n / 2]).max(HITCH_MIN_MS);
    Block {
        frames,
        avg_ms: ms.iter().sum::<f64>() / n as f64,
        tail_ms: tail,
        max_ms: ms[n - 1],
        hitches: ms.iter().filter(|&&m| m > hitch).count() as u32,
    }
}

#[cfg(not(windows))]
#[allow(dead_code, clippy::unnecessary_wraps)]
mod linux {
    use super::{Block, Fps, Presents};
    use crate::error::{AppError, Result};
    use crate::model::FrameTiming;

    pub fn sync(_on: bool, _pids: &[u32]) {}

    pub fn stop() {}

    pub fn status() -> FrameTiming {
        FrameTiming::Failed
    }

    pub fn stats(_pid: u32) -> Option<Fps> {
        None
    }

    pub fn presents(_pid: u32) -> Option<Presents> {
        None
    }

    pub fn block(_pid: u32, _end_s_ago: i64, _len_s: i64) -> Option<Block> {
        None
    }

    pub fn ever_presented(_pid: u32) -> bool {
        false
    }

    pub fn allow() -> Result<()> {
        Err(AppError::Invalid(tr!("Frame timing isn't available on this platform.")))
    }
}

#[cfg(not(windows))]
pub use linux::{allow, block, ever_presented, presents, stats, status, stop, sync};

#[cfg(test)]
mod tests {
    use super::*;

    const F: i64 = 10_000_000;

    fn frames(ms: &[f64]) -> Vec<i64> {
        let mut t = 0i64;
        std::iter::once(0).chain(ms.iter().map(|m| {
            t += (m * F as f64 / 1000.0) as i64;
            t
        })).collect()
    }

    #[test]
    fn steady_frames_give_the_same_average_and_low() {
        let s = summary(&frames(&[16.0; 600]), F).unwrap();
        assert!((s.avg - 62.5).abs() < 0.01 && (s.low - 62.5).abs() < 0.01, "{s:?}");
    }

    #[test]
    fn the_low_is_the_99th_percentile_frame_time() {
        let mut ms = vec![10.0; 990];
        ms.extend([50.0; 10]);
        let s = summary(&frames(&ms), F).unwrap();
        assert!((s.low - 100.0).abs() < 0.01, "the 990th frame is still 10 ms: {s:?}");
        ms.push(50.0);
        let s = summary(&frames(&ms), F).unwrap();
        assert!((s.low - 20.0).abs() < 0.01, "11 slow frames reach into the slowest 1 %: {s:?}");
        assert!((s.avg - 1000.0 / (10_450.0 / 1001.0)).abs() < 0.01, "{s:?}");
    }

    #[test]
    fn too_few_frames_say_nothing() {
        assert_eq!(summary(&frames(&[16.0; 199]), F), None);
        assert!(summary(&frames(&[16.0; 200]), F).is_some());
        assert_eq!(summary(&[], F), None);
        assert_eq!(summary(&[5; 300], F), None, "no time passed");
    }

    fn at(stamps: &[i64], s: f64) -> i64 {
        stamps[0] + (s * F as f64) as i64
    }

    #[test]
    fn a_steady_60_block_is_smooth() {
        let s = frames(&[1000.0 / 60.0; 600]);
        let b = block_of(&s, at(&s, 2.0), at(&s, 4.0), F);
        assert!((119..=121).contains(&b.frames), "{b:?}");
        assert!((b.avg_ms - 16.67).abs() < 0.05 && (b.tail_ms - 16.67).abs() < 0.05 && (b.max_ms - 16.67).abs() < 0.05, "{b:?}");
        assert_eq!(b.hitches, 0);
    }

    #[test]
    fn one_hitch_spoils_one_block_and_never_its_tail() {
        let mut ms = vec![1000.0 / 60.0; 150];
        ms.push(120.0);
        ms.extend([1000.0 / 60.0; 300]);
        let s = frames(&ms);
        let blocks: Vec<Block> = (0..3).map(|i| block_of(&s, at(&s, 2.0 * i as f64), at(&s, 2.0 * (i + 1) as f64), F)).collect();
        assert_eq!(blocks.iter().map(|b| b.hitches).collect::<Vec<_>>(), [0, 1, 0], "{blocks:?}");
        let hit = blocks[1];
        assert!((hit.max_ms - 120.0).abs() < 0.01, "{hit:?}");
        assert!((hit.tail_ms - 16.67).abs() < 0.05, "the 2nd-largest interval sets the tail: {hit:?}");
        assert!(blocks[0].max_ms < 17.0 && blocks[2].max_ms < 17.0, "{blocks:?}");
    }

    #[test]
    fn a_block_with_200_intervals_takes_the_99th_percentile_as_tail() {
        let mut ms = vec![5.0; 197];
        ms.extend([10.0, 20.0, 30.0]);
        let s = frames(&ms);
        let b = block_of(&s, s[0], s[200], F);
        assert_eq!(b.frames, 200);
        assert!((b.tail_ms - 10.0).abs() < 0.01 && (b.max_ms - 30.0).abs() < 0.01, "{b:?}");
        assert_eq!(b.hitches, 0, "30 ms is under 50 ms");
        let s = frames(&ms[1..]);
        let b = block_of(&s, s[0], s[199], F);
        assert!((b.tail_ms - 20.0).abs() < 0.01, "199 intervals fall back to the 2nd-largest: {b:?}");
    }

    #[test]
    fn a_slow_but_steady_client_keeps_its_rate() {
        let s = frames(&[125.0; 40]);
        let b = block_of(&s, at(&s, 1.0), at(&s, 3.0), F);
        assert_eq!(b.frames, 16, "8 FPS over 2 s");
        assert!((b.avg_ms - 125.0).abs() < 0.01 && (b.tail_ms - 125.0).abs() < 0.01, "{b:?}");
        assert_eq!(b.hitches, 0);
    }

    #[test]
    fn a_stalled_block_still_counts_its_frames() {
        let s = frames(&[16.0, 16.0, 1500.0, 16.0, 1500.0]);
        let b = block_of(&s, s[2], s[2] + 2 * F, F);
        assert_eq!(b.frames, 2, "under 3 frames: stalled, not missing: {b:?}");
        assert!((b.max_ms - 1500.0).abs() < 0.01);
        let empty = block_of(&s, s[5] + F, s[5] + 3 * F, F);
        assert_eq!(empty, Block::default(), "no frames is still a block");
    }

    #[test]
    fn blocks_side_by_side_share_no_frame() {
        let s = frames(&[10.0; 1000]);
        let edge = s[300];
        let (a, b) = (block_of(&s, s[100], edge, F), block_of(&s, edge, s[500], F));
        assert_eq!((a.frames, b.frames), (200, 200), "a present on the edge belongs to the earlier block");
        assert_eq!(block_of(&s, s[100], s[500], F).frames, a.frames + b.frames);
        let first = block_of(&s, s[0] - F, s[0], F);
        assert_eq!((first.frames, first.avg_ms), (1, 0.0), "the first present has no interval");
    }

    #[test]
    fn a_copy_of_the_presents_measures_back_from_when_it_was_taken() {
        let stamps: Vec<i64> = (0..=500).map(|i| i * F / 100).collect();
        let p = Presents { now: stamps[500], stamps, freq: F };
        assert_eq!(p.block(1, 2).frames, 200);
        assert_eq!(p.block(0, 1).frames, 100);
        assert_eq!(p.block(6, 1).frames, 0);
    }

}
