use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use super::costs::{self, BucketKey, Confidence, Cost, FpsBucket, Model, Power, Room, RoomLimit, Sample, Steady, Window, median};
use super::frames::Block;
use super::limits::Job;
use crate::model::{FpsSource, FrameTiming, Gpu, GpuAdapter, Limits, Settings, TunerAim, TunerMode};

const BLOCK_S: f64 = 2.0;
const BLOCK_MS: f64 = 2_000.0;
const BLOCK_ENDS: Duration = Duration::from_secs(3);
const MIN_JUDGED: u32 = 10;
const MIN_PRESENTING: u32 = 3;
const KEPT_BLOCKS: usize = 64;
const USUAL_OVER: Duration = Duration::from_secs(120);
const USUAL_BLOCKS: usize = 10;
const STEADY_LEVELS: Duration = Duration::from_secs(10);
const CALM: Duration = Duration::from_secs(16);
const EFFECT_AT: Duration = Duration::from_secs(12);
const EFFECT_GAP: Duration = Duration::from_secs(2);
const EFFECT_BLOCKS: usize = 4;
const BEFORE_BLOCKS: usize = 5;
const GAIN: f64 = 0.10;
const LOCKOUT: Duration = Duration::from_secs(300);
const LOCKOUT_CALM: Duration = Duration::from_secs(60);
const HOLD: Duration = Duration::from_secs(15);
const HOLD_MAX: Duration = Duration::from_secs(600);
const HOLD_RESET: Duration = Duration::from_secs(600);
const RELAPSE: Duration = Duration::from_secs(20);
const EASE_GAP: Duration = Duration::from_secs(10);
const FLAPS: usize = 3;
const FLAP_OVER: Duration = Duration::from_secs(300);
const BUDGET: usize = 12;
const BUDGET_OVER: Duration = Duration::from_secs(60);
const RATE_FREEZE: Duration = Duration::from_secs(60);
const TICK_GAP: Duration = Duration::from_secs(3);
const CPU_ONLY_AFTER: Duration = Duration::from_secs(10);
const FRAMES_BACK: u8 = 3;
const HOT_PCT: f64 = 90.0;
const HOT_FOR: Duration = Duration::from_secs(5);
const COOL_PCT: f64 = 75.0;
const COOL_FOR: Duration = Duration::from_secs(15);
const SHIFT: f64 = 0.25;
const SHIFT_OVER: Duration = Duration::from_secs(60);
const SHIFT_FULL: Duration = Duration::from_secs(56);
const PRE_OVER: Duration = Duration::from_secs(10);
const BINDS: f64 = 0.9;
const COLLAPSE: f64 = 0.6;
const SEVERE_HITCHES: u32 = 4;
const GPU_BUSY: f64 = 90.0;
const GPU_FULL: f64 = 95.0;
const KEPT: usize = 50;
const SHOWN: usize = 20;
const HISTORY: usize = 120;
const LOAD_GPU_AGE: Duration = Duration::from_secs(10);
const STALE_AFTER: Duration = Duration::from_secs(20);
const LOG_NEAR_MS: i64 = 5_000;
const LOG_SPIKE_MS: f64 = 250.0;
const NO_DXGI_MS: i64 = 30_000;
const CPU_FAST: Duration = Duration::from_secs(2);
const CPU_SLOW: Duration = Duration::from_secs(10);
const GPU_FAST: Duration = Duration::from_secs(2);
const GPU_SLOWER: Duration = Duration::from_secs(4);
const GPU_COLLECT_SLOW: Duration = Duration::from_millis(20);
const POWER_EVERY: Duration = Duration::from_secs(10);
const ROOM_GPU_AGE: Duration = Duration::from_secs(30);
const RUN_PHASES: usize = 5;
const RUN_PHASE: Duration = Duration::from_secs(10);
const FREEZE_MAX: Duration = Duration::from_secs(12);
const RUN_BLOCKS: usize = 3;
const SPREAD_MAX: f64 = 0.08;
const FREEZABLE: f64 = 0.5;
const WITHIN_MIN: f64 = 0.05;
const OWN_QUIET_PCT: f64 = 5.0;
const SAVE_EVERY: Duration = Duration::from_secs(60);
const MB: f64 = 1024.0 * 1024.0;
const RAMP_SETTLE: Duration = Duration::from_secs(20);
const RAMP_MEASURE: Duration = Duration::from_secs(30);
const RAMP_MEASURE_MAX: Duration = Duration::from_secs(60);
const RAMP_JOIN: Duration = Duration::from_secs(180);
const RAMP_BAD_FOR: Duration = Duration::from_secs(30);
const RAMP_HOT_FOR: Duration = Duration::from_secs(20);
const RAMP_STEP_S: u64 = 90;
const RAMP_LIGHT: u8 = 2;
const RAMP_COMMIT: f64 = 0.85;
const RAMP_AVAIL: f64 = 1.5;
const RAMP_POLL: Duration = Duration::from_millis(500);
const LADDER: [u16; 5] = [60, 30, 20, 15, 10];

#[derive(Serialize, Deserialize, TS, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum Exempt {
    Held,
    Foreground,
    FullQuality,
    Loading,
    Hung,
    Manual,
    Refused,
}

/// What the Tuner does to one alt right now: its hold-back level (0 to 3), the CPU cap that level set, or why it is left alone.
#[derive(Serialize, Deserialize, TS, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Tuned {
    pub level: u8,
    pub cap: Option<u8>,
    pub exempt: Option<Exempt>,
}

#[derive(Serialize, TS, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum TunerPhase {
    Off,
    NoMain,
    MainNotRunning,
    MainHeld,
    MainLoading,
    NoAlts,
    Learning,
    Steady,
    Protecting,
    Easing,
    NotAlts,
    Checking,
    Ramping,
}

#[derive(Serialize, TS, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum FrameWhy {
    Ok,
    NoAccess,
    Off,
    NoDxgi,
    Minimized,
    Loading,
    Hung,
}

#[derive(Serialize, TS, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum Verdict {
    Smooth,
    Okay,
    Bad,
}

#[derive(Serialize, Deserialize, TS, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum DecisionKind {
    Learned,
    Relearned,
    Squeeze,
    Tighten,
    Ease,
    Relapse,
    Released,
    NotAlts,
    Flapping,
    CapRefused,
    CpuOnly,
    FramesBack,
    Paused,
    RateLimited,
    OldCaps,
    Checked,
    RampStep,
    RampDone,
    Suggested,
    Applied,
}

impl DecisionKind {
    fn kept(self) -> bool {
        matches!(
            self,
            DecisionKind::Squeeze
                | DecisionKind::Released
                | DecisionKind::NotAlts
                | DecisionKind::Flapping
                | DecisionKind::CapRefused
                | DecisionKind::Checked
                | DecisionKind::RampDone
                | DecisionKind::Applied
        )
    }
}

#[derive(Serialize, Deserialize, TS, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum Signal {
    Avg,
    Tail,
    Hitches,
    Rate,
    Cpu,
}

#[derive(Serialize, Deserialize, TS, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Cause {
    pub signal: Signal,
    pub value: f64,
    pub usual: f64,
    pub threshold: f64,
}

#[derive(Serialize, Deserialize, TS, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Effect {
    pub after_s: u8,
    pub tail_before: f64,
    pub tail_after: f64,
}

#[derive(Serialize, Deserialize, TS, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum Context {
    Battery,
    MainGpuFull,
    AltLoading,
    Game,
}

#[derive(Serialize, Deserialize, TS, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum Relearn {
    Power,
    Cap,
    Version,
    NotAlts,
    Shift,
    Asked,
    Hardware,
}

#[derive(Serialize, Deserialize, TS, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum CheckVerdict {
    Costs,
    NoCost,
    Noisy,
    TooBusy,
    FewFreezable,
    MainBusy,
    Fleet,
    AutoLaunch,
    Stalled,
    Stopped,
}

/// A Quick check's result. `cost_pct` is set only when the alts measurably slow MAIN; `spread_pct` is how far the three runs with the alts free differed; `unfrozen` lists the accounts its Freeze could not hold back (exempt or already light).
#[derive(Serialize, Deserialize, TS, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct CheckResult {
    pub verdict: CheckVerdict,
    pub cost_pct: Option<f64>,
    pub spread_pct: Option<f64>,
    pub unfrozen: Vec<i64>,
}

#[derive(Serialize, TS, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum RunKind {
    Check,
    Ramp,
}

/// Why Find my limit ended. `Smooth`, `Ram`, `Cpu` and `Gpu` are the limit it found; `AllFit` means every account it was given ran with MAIN still smooth.
#[derive(Serialize, Deserialize, TS, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum RampEnd {
    Smooth,
    Ram,
    Cpu,
    Gpu,
    AllFit,
    Refused,
    NoJoin,
    Stopped,
    Fleet,
    AutoLaunch,
    MainBusy,
    Stalled,
}

impl RampEnd {
    fn limit(self) -> Option<RoomLimit> {
        match self {
            RampEnd::Smooth => Some(RoomLimit::Smooth),
            RampEnd::Ram => Some(RoomLimit::Ram),
            RampEnd::Cpu => Some(RoomLimit::Cpu),
            RampEnd::Gpu => Some(RoomLimit::Gpu),
            _ => None,
        }
    }

    fn over(self) -> bool {
        matches!(self, RampEnd::Smooth | RampEnd::Cpu | RampEnd::Gpu)
    }
}

/// Launch knobs the Tuner asks for. Each one fills in only where the user's whole chain, global included, left it unset; the GPU lane only where it resolves to Auto.
#[derive(Serialize, Deserialize, TS, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct TunerPick {
    pub fps_cap: Option<u16>,
    pub gpu: Option<Gpu>,
}

/// Lighter launch knobs the Tuner measured for new alts in the game at `place_id`. `saving_pct` is how much less of `limit` each alt used; `more` is the room with them.
#[derive(Serialize, TS, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct TunerSuggestion {
    pub id: String,
    pub place_id: i64,
    pub universe_id: Option<i64>,
    pub pick: TunerPick,
    pub limit: RoomLimit,
    pub saving_pct: f64,
    pub more: u32,
}

#[derive(Serialize, Deserialize, TS, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum SuggestionChoice {
    UseNew,
    Dismiss,
}

/// A pick new alts in one game launch with, where the user left these knobs unset.
#[derive(Serialize, TS, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct LaunchPick {
    pub universe_id: i64,
    pub place_id: Option<i64>,
    pub fps_cap: Option<u16>,
    pub gpu: Option<Gpu>,
    pub at: i64,
}

#[derive(Serialize, Deserialize, TS, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum RampTarget {
    Server,
    Game,
}

/// What Find my limit launches: `account_ids` in launch order, into MAIN's server or game. `alternate` lets the launch knobs the user left unset alternate between alts; `close_last` closes the alt that took the PC over its limit.
#[derive(Serialize, Deserialize, TS, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct RampPlan {
    pub account_ids: Vec<i64>,
    pub target: RampTarget,
    pub alternate: bool,
    pub close_last: bool,
}

/// A measuring run in progress: on `step` of `of`, about `eta_s` seconds left.
#[derive(Serialize, TS, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct TunerRun {
    pub kind: RunKind,
    pub step: u8,
    pub of: u8,
    pub eta_s: u16,
}

/// One thing the Tuner did, or would have done in Watch (`would`). `from`/`to` are levels; a group step names no instance and counts its alts in `n`.
#[derive(Serialize, Deserialize, TS, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct TunerDecision {
    pub id: i64,
    pub at_ms: i64,
    pub kind: DecisionKind,
    pub would: bool,
    pub instance_id: Option<String>,
    pub account_id: Option<i64>,
    pub from: u8,
    pub to: u8,
    pub cap: Option<u8>,
    pub n: u8,
    pub cause: Option<Cause>,
    pub effect: Option<Effect>,
    pub context: Option<Context>,
    pub relearn: Option<Relearn>,
    #[serde(default)]
    pub check: Option<CheckResult>,
    #[serde(default)]
    pub ramp: Option<RampEnd>,
    #[serde(default)]
    pub pick: Option<TunerPick>,
}

/// What the Remote dashboard shows of the Tuner: its phase, how many alts it holds back now, and MAIN's FPS and 1% low when frame timing has them.
#[derive(Serialize, TS, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct TunerBrief {
    pub phase: TunerPhase,
    pub held_back: u8,
    pub main_fps: Option<f64>,
    pub main_low: Option<f64>,
}

/// One second of MAIN's graph. Without frame data that second, `frames` and the times are 0 and only `cpu_pct` is set.
#[derive(Serialize, TS, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct FrameSecond {
    pub at: i64,
    pub frames: u32,
    pub avg_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    pub cpu_pct: Option<f64>,
    pub level_sum: u16,
}

#[derive(Serialize, TS, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct MainTuning {
    pub instance_id: String,
    pub fps: Option<f64>,
    pub low: Option<f64>,
    pub tail_ms: Option<f64>,
    pub usual_tail_ms: Option<f64>,
    pub verdict: Option<Verdict>,
    pub cap: Option<u16>,
    pub cap_source: FpsSource,
    pub frame_why: FrameWhy,
    pub history: Vec<FrameSecond>,
}

#[derive(Serialize, TS, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AltTuning {
    pub instance_id: String,
    pub level: u8,
    pub top: u8,
    pub cap: Option<u8>,
    pub exempt: Option<Exempt>,
    pub cost: Option<f64>,
}

/// One graphics card's load; `kind` is None when the PC has only one to choose from.
#[derive(Serialize, TS, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct GpuLoad {
    pub name: String,
    pub kind: Option<Gpu>,
    pub pct: f64,
}

#[derive(Serialize, TS, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Load {
    pub cpu_pct: Option<f64>,
    pub ram_pct: Option<f64>,
    pub gpus: Vec<GpuLoad>,
}

#[derive(Serialize, TS, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct TunerStatus {
    pub mode: TunerMode,
    pub phase: TunerPhase,
    pub cpu_only: Option<FrameWhy>,
    pub frame_timing: FrameTiming,
    pub main: Option<MainTuning>,
    pub alts: Vec<AltTuning>,
    pub decisions: Vec<TunerDecision>,
    pub load: Load,
    pub room: Option<Room>,
    pub run: Option<TunerRun>,
    pub suggestion: Option<TunerSuggestion>,
    pub picks: Vec<LaunchPick>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Lv {
    pub level: u8,
    pub cap: Option<u8>,
}

pub type Levels = HashMap<String, Lv>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MainState {
    NoMain,
    NotRunning,
    Held,
    Running(FrameWhy),
}

#[derive(Clone, Debug)]
pub struct AltIn {
    pub id: String,
    pub account_id: i64,
    pub exempt: Option<Exempt>,
    pub cpu_pct: Option<f64>,
    pub uncapped: bool,
    pub ready: bool,
}

#[derive(Clone, Debug, Default)]
pub struct GpuIn {
    pub main_pct: f64,
    pub alts: HashMap<String, f64>,
}

#[derive(Clone, Debug)]
pub struct Input {
    pub mode: TunerMode,
    pub aim: TunerAim,
    pub at_ms: i64,
    pub main_account: Option<i64>,
    pub main: MainState,
    pub alts: Vec<AltIn>,
    pub block: Option<Block>,
    pub cpu_pct: Option<f64>,
    pub alt_loading: bool,
    pub battery: Option<bool>,
    pub fps_cap: Option<u16>,
    pub version: Option<String>,
    pub log_event: bool,
    pub stale: bool,
    pub gpu: Option<GpuIn>,
    pub threads: u32,
    pub warm: Option<(f64, f64)>,
    pub ram_full: bool,
}

struct Bar {
    avg: f64,
    tail_x: f64,
    tail_ms: f64,
    hitches: u32,
    calm_avg: f64,
    calm_tail: f64,
    rate: f64,
}

fn bar(aim: TunerAim) -> Bar {
    let (avg, tail_x, tail_ms, hitches, calm_avg, calm_tail) = match aim {
        TunerAim::Strict => (0.90, 1.3, 5.0, 2, 0.95, 1.15),
        TunerAim::Balanced => (0.85, 1.5, 8.0, 2, 0.92, 1.25),
        TunerAim::Relaxed => (0.75, 2.0, 12.0, 3, 0.85, 1.5),
    };
    Bar { avg, tail_x, tail_ms, hitches, calm_avg, calm_tail, rate: avg }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Usual {
    avg: f64,
    tail: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mark {
    Smooth,
    Okay,
    Bad(Cause),
    Stalled,
}

fn judge(b: &Block, u: Usual, bar: &Bar) -> Mark {
    if b.frames < MIN_PRESENTING {
        return Mark::Stalled;
    }
    let bad = |signal, value, usual, threshold| Mark::Bad(Cause { signal, value, usual, threshold });
    if b.frames < MIN_JUDGED {
        let (fps, usual) = (f64::from(b.frames) / BLOCK_S, 1000.0 / u.avg);
        return if fps < bar.rate * usual { bad(Signal::Rate, fps, usual, bar.rate * usual) } else { Mark::Okay };
    }
    let avg = u.avg / bar.avg;
    if b.avg_ms > avg {
        return bad(Signal::Avg, b.avg_ms, u.avg, avg);
    }
    let tail = (bar.tail_x * u.tail).max(u.tail + bar.tail_ms);
    if b.tail_ms > tail {
        return bad(Signal::Tail, b.tail_ms, u.tail, tail);
    }
    if b.hitches >= bar.hitches {
        return bad(Signal::Hitches, f64::from(b.hitches), 0.0, f64::from(bar.hitches));
    }
    if b.avg_ms <= u.avg / bar.calm_avg && b.tail_ms <= bar.calm_tail * u.tail { Mark::Smooth } else { Mark::Okay }
}

struct Judged {
    start: Instant,
    block: Block,
    mark: Option<Mark>,
}

impl Judged {
    fn bad(&self) -> bool {
        matches!(self.mark, Some(Mark::Bad(_) | Mark::Stalled))
    }

    fn tail(&self) -> f64 {
        if self.block.frames < MIN_PRESENTING { BLOCK_MS } else { self.block.tail_ms }
    }

    fn fps(&self) -> f64 {
        f64::from(self.block.frames) / BLOCK_S
    }
}

fn floor_of(threads: u32) -> u8 {
    40u32.div_ceil(threads.max(1)).clamp(2, 100) as u8
}

fn cap_at(pre: f64, level: u8, floor: u8) -> u8 {
    let k = if level >= 3 { 0.5 } else { 0.75 };
    ((k * pre).ceil().clamp(1.0, 100.0) as u8).max(floor)
}

fn top_of(pre: Option<f64>, floor: u8, uncapped: bool) -> u8 {
    let Some(pre) = pre.filter(|_| !uncapped) else { return 1 };
    let two = cap_at(pre, 2, floor);
    match f64::from(two) < BINDS * pre {
        false => 1,
        true if cap_at(pre, 3, floor) < two => 3,
        true => 2,
    }
}

pub fn exempt_of(held: bool, full_quality: bool, loads: bool, hung: bool, front: bool, manual: &Limits) -> Option<Exempt> {
    if held {
        Some(Exempt::Held)
    } else if full_quality {
        Some(Exempt::FullQuality)
    } else if loads {
        Some(Exempt::Loading)
    } else if hung {
        Some(Exempt::Hung)
    } else if front {
        Some(Exempt::Foreground)
    } else if manual.cpu_cap.is_some() || manual.affinity.is_some() {
        Some(Exempt::Manual)
    } else {
        None
    }
}

#[derive(Default)]
struct Alt {
    account_id: i64,
    level: u8,
    top: u8,
    pre: Option<f64>,
    seen: VecDeque<(Instant, f64)>,
    pinned: Option<Instant>,
    eased: Option<Instant>,
    refused: bool,
    exempt: Option<Exempt>,
}

impl Alt {
    fn eligible(&self) -> bool {
        self.exempt.is_none()
    }

    fn cap(&self, floor: u8) -> Option<u8> {
        self.pre.filter(|_| self.level >= 2).map(|p| cap_at(p, self.level, floor))
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Step {
    id: String,
    from: u8,
    to: u8,
}

#[derive(Clone, Copy)]
struct Check {
    at: Instant,
    before: f64,
    round: u8,
    decision: i64,
}

struct Run {
    began: Instant,
    at: Instant,
    phase: usize,
    skip: bool,
    tails: [Vec<f64>; RUN_PHASES],
    fleet: Vec<String>,
    frozen: Vec<String>,
    unfrozen: Vec<i64>,
}

impl Run {
    fn freezing(&self) -> bool {
        self.phase % 2 == 1
    }
}

struct Ran {
    verdict: CheckVerdict,
    cost: Option<f64>,
    spread: Option<f64>,
    means: Option<(f64, f64)>,
}

fn judge_run(tails: &[Vec<f64>; RUN_PHASES]) -> Ran {
    let noisy = Ran { verdict: CheckVerdict::Noisy, cost: None, spread: None, means: None };
    let Some(m) = tails.iter().map(|t| median(t.clone()).filter(|_| t.len() >= RUN_BLOCKS)).collect::<Option<Vec<f64>>>() else { return noisy };
    let (a, b) = ([m[0], m[2], m[4]], [m[1], m[3]]);
    let mean_a = a.iter().sum::<f64>() / 3.0;
    let mean_b = b.iter().sum::<f64>() / 2.0;
    if mean_a <= 0.0 {
        return noisy;
    }
    let spread = (a.iter().copied().fold(f64::MIN, f64::max) - a.iter().copied().fold(f64::MAX, f64::min)) / mean_a;
    let means = Some((mean_a, mean_b));
    if spread > SPREAD_MAX {
        return Ran { verdict: CheckVerdict::TooBusy, cost: None, spread: Some(spread), means };
    }
    let cost = (mean_a - mean_b) / mean_a;
    let below = m[1] < m[0] && m[1] < m[2] && m[3] < m[2] && m[3] < m[4];
    let verdict = match () {
        _ if below && cost >= GAIN && cost > spread => CheckVerdict::Costs,
        _ if b.iter().all(|x| (x - mean_a).abs() / mean_a <= spread.max(WITHIN_MIN)) => CheckVerdict::NoCost,
        _ => CheckVerdict::Noisy,
    };
    Ran { verdict, cost: (verdict == CheckVerdict::Costs).then_some(cost), spread: Some(spread), means }
}

fn pick_for(k: usize, lanes: bool) -> TunerPick {
    TunerPick {
        fps_cap: Some(LADDER[k % LADDER.len()]),
        gpu: lanes.then_some(if k.is_multiple_of(2) { Gpu::PowerSaving } else { Gpu::HighPerformance }),
    }
}

enum Stage {
    Next,
    Launching,
    Settle { id: String, began: Instant, since: Option<Instant> },
    Measure { id: String, since: Instant },
}

struct Ramp {
    accounts: Vec<i64>,
    picks: Vec<Option<TunerPick>>,
    next: usize,
    stage: Stage,
    fleet: Vec<String>,
    ours: Vec<String>,
    seen: Vec<String>,
    best: HashMap<String, u8>,
    fit: u8,
    applied: Option<TunerPick>,
    close_last: bool,
    failed: Option<RampEnd>,
    bad: Option<Instant>,
    hot: Option<Instant>,
    gpu: Option<Instant>,
}

pub enum RampWant {
    Launch(i64, Option<TunerPick>),
    Wait,
    Close(String),
    Done,
}

fn held_for(since: Option<Instant>, now: Instant, d: Duration) -> bool {
    since.is_some_and(|t| now.saturating_duration_since(t) >= d)
}

#[derive(Clone, PartialEq)]
struct Seen {
    battery: Option<bool>,
    cap: Option<u16>,
    version: Option<String>,
}

pub struct TunerCore {
    mode: TunerMode,
    main_account: Option<i64>,
    phase: TunerPhase,
    cpu_only: Option<FrameWhy>,
    alts: HashMap<String, Alt>,
    floor: u8,
    stack: Vec<Step>,
    blocks: VecDeque<Judged>,
    learn: VecDeque<(Instant, f64, f64)>,
    usual: Option<Usual>,
    recent: VecDeque<(Instant, f64)>,
    last_bad: Option<Instant>,
    check: Option<Check>,
    lockout: Option<Instant>,
    hold: Duration,
    next_ease: Option<Instant>,
    last_ease: Option<(Instant, Step)>,
    releases: VecDeque<Instant>,
    budget: VecDeque<Instant>,
    rate_frozen: Option<Instant>,
    last_step: Option<Instant>,
    levels_at: Option<Instant>,
    valid_at: Option<Instant>,
    valid_run: u8,
    hot: Option<Instant>,
    cool: Option<Instant>,
    seen: Option<Seen>,
    decisions: VecDeque<TunerDecision>,
    fresh: Vec<TunerDecision>,
    next_id: i64,
    at_ms: i64,
    acted: bool,
    run: Option<Run>,
    asked: bool,
    outside: Option<CheckVerdict>,
    warm_ok: bool,
    ramp: Option<Ramp>,
    ramp_over: Option<Option<String>>,
}

impl TunerCore {
    pub fn new() -> TunerCore {
        TunerCore {
            mode: TunerMode::Off,
            main_account: None,
            phase: TunerPhase::Off,
            cpu_only: None,
            alts: HashMap::new(),
            floor: floor_of(1),
            stack: Vec::new(),
            blocks: VecDeque::new(),
            learn: VecDeque::new(),
            usual: None,
            recent: VecDeque::new(),
            last_bad: None,
            check: None,
            lockout: None,
            hold: HOLD,
            next_ease: None,
            last_ease: None,
            releases: VecDeque::new(),
            budget: VecDeque::new(),
            rate_frozen: None,
            last_step: None,
            levels_at: None,
            valid_at: None,
            valid_run: 0,
            hot: None,
            cool: None,
            seen: None,
            decisions: VecDeque::new(),
            fresh: Vec::new(),
            next_id: 1,
            at_ms: 0,
            acted: false,
            run: None,
            asked: false,
            outside: None,
            warm_ok: true,
            ramp: None,
            ramp_over: None,
        }
    }

    /// One controller step: the tick calls it once a second, and nothing else moves the Tuner's state.
    pub fn step(&mut self, inp: &Input, now: Instant) -> Vec<TunerDecision> {
        self.acted = false;
        self.at_ms = inp.at_ms;
        let gap = self.last_step.is_some_and(|t| now.saturating_duration_since(t) > TICK_GAP);
        self.last_step = Some(now);
        match self.ramp.is_some() {
            true => self.ramp_guard(inp, gap, now),
            false => self.run_guard(inp, gap, now),
        }
        let mode = if self.ramp.is_some() && inp.mode == TunerMode::Watch { TunerMode::Auto } else { inp.mode };
        if mode != self.mode {
            self.reset(now);
            self.mode = mode;
        }
        if inp.main_account != self.main_account {
            self.reset(now);
            self.forget();
            self.main_account = inp.main_account;
        }
        let why = match inp.main {
            _ if inp.mode == TunerMode::Off => return self.settle(TunerPhase::Off, now),
            MainState::NoMain => return self.settle(TunerPhase::NoMain, now),
            MainState::NotRunning => return self.settle(TunerPhase::MainNotRunning, now),
            MainState::Held => {
                if self.phase != TunerPhase::MainHeld {
                    self.info(self.decision(DecisionKind::Paused));
                }
                return self.settle(TunerPhase::MainHeld, now);
            }
            MainState::Running(why) => why,
        };
        if inp.stale {
            self.reset(now);
        }
        self.sync_alts(inp, now);
        self.relearn_on_change(inp);
        if self.usual.is_none()
            && self.warm_ok
            && let Some((avg, tail)) = inp.warm
        {
            (self.usual, self.warm_ok) = (Some(Usual { avg, tail }), false);
        }
        if gap || inp.stale || matches!(why, FrameWhy::Loading | FrameWhy::Minimized | FrameWhy::Hung) {
            self.valid_at = Some(now);
            self.phase = if why == FrameWhy::Loading { TunerPhase::MainLoading } else { self.phase_now(now) };
            return std::mem::take(&mut self.fresh);
        }
        if self.any_level() && !self.alts.values().any(Alt::eligible) {
            self.reset(now);
        }
        let fresh = self.take_block(inp, why, now);
        if std::mem::take(&mut self.asked) {
            self.start_run(inp, now);
        }
        if self.run.is_some() {
            let tail = fresh.and(self.blocks.back()).map(Judged::tail);
            self.run_step(inp, tail, now);
            self.phase = self.phase_now(now);
            return std::mem::take(&mut self.fresh);
        }
        self.cpu_only_entry(why, now);
        if self.ramp.is_some() {
            self.ramp_step(inp, fresh, now);
        }
        let (trigger, severe) = match self.cpu_only {
            Some(_) => (self.cpu_hot(inp.cpu_pct, now), false),
            None => {
                let trigger = fresh == Some(true) && self.blocks.iter().rev().take(3).filter(|j| j.bad()).count() >= 2;
                (trigger, trigger && self.severe())
            }
        };
        if self.rate_frozen.is_none_or(|t| now >= t) {
            self.rate_frozen = None;
            self.act(inp, trigger, severe, now);
        }
        if fresh.is_some() && self.ramp.is_none() {
            self.shift(now);
            self.learn(inp, now);
        }
        self.phase = self.phase_now(now);
        std::mem::take(&mut self.fresh)
    }

    fn settle(&mut self, phase: TunerPhase, now: Instant) -> Vec<TunerDecision> {
        self.reset(now);
        self.valid_at = None;
        self.phase = phase;
        std::mem::take(&mut self.fresh)
    }

    fn reset(&mut self, now: Instant) {
        if self.any_level() {
            self.levels_at = Some(now);
        }
        for a in self.alts.values_mut() {
            (a.level, a.pinned) = (0, None);
        }
        self.stack.clear();
        (self.check, self.next_ease, self.last_ease, self.lockout) = (None, None, None, None);
    }

    fn forget(&mut self) {
        self.usual = None;
        self.learn.clear();
        self.recent.clear();
        self.blocks.clear();
        self.seen = None;
        self.warm_ok = true;
    }

    fn run_guard(&mut self, inp: &Input, gap: bool, now: Instant) {
        let outside = self.outside.take();
        let ok = inp.mode != TunerMode::Off && inp.main_account == self.main_account && inp.main == MainState::Running(FrameWhy::Ok) && self.cpu_only.is_none();
        if self.asked && (!ok || outside.is_some()) {
            self.asked = false;
            let check = CheckResult { verdict: outside.unwrap_or(CheckVerdict::MainBusy), cost_pct: None, spread_pct: None, unfrozen: Vec::new() };
            return self.checked(inp, check, None, 0);
        }
        let Some(run) = &self.run else { return };
        let verdict = match () {
            _ if outside.is_some() => outside,
            _ if gap || inp.stale || (run.freezing() && now.saturating_duration_since(run.at) >= FREEZE_MAX) => Some(CheckVerdict::Stalled),
            _ if inp.mode != self.mode => Some(CheckVerdict::Stopped),
            _ if !ok => Some(CheckVerdict::MainBusy),
            _ if fleet(inp) != run.fleet => Some(CheckVerdict::Fleet),
            _ => None,
        };
        if let Some(verdict) = verdict {
            self.end_run(inp, Ran { verdict, cost: None, spread: None, means: None }, now);
        }
    }

    fn start_run(&mut self, inp: &Input, now: Instant) {
        let floor = self.floor;
        let binds = |a: &Alt| a.eligible() && !a.refused && a.pre.is_some_and(|p| f64::from(floor) < BINDS * p);
        let total: f64 = self.alts.values().filter_map(|a| a.pre).sum();
        let mut frozen: Vec<String> = self.alts.iter().filter(|(_, a)| binds(a)).map(|(id, _)| id.clone()).collect();
        frozen.sort();
        let held: f64 = self.alts.values().filter(|a| binds(a)).filter_map(|a| a.pre).sum();
        let mut unfrozen: Vec<i64> = self.alts.values().filter(|a| !binds(a)).map(|a| a.account_id).collect();
        unfrozen.sort_unstable();
        unfrozen.dedup();
        self.check = None;
        self.run = Some(Run { began: now, at: now, phase: 0, skip: true, tails: Default::default(), fleet: fleet(inp), frozen, unfrozen });
        if total <= 0.0 || held / total < FREEZABLE {
            self.end_run(inp, Ran { verdict: CheckVerdict::FewFreezable, cost: None, spread: None, means: None }, now);
        }
    }

    fn run_step(&mut self, inp: &Input, tail: Option<f64>, now: Instant) {
        let Some(run) = self.run.as_mut() else { return };
        if let Some(t) = tail {
            match run.skip {
                true => run.skip = false,
                false => run.tails[run.phase].push(t),
            }
        }
        if now.saturating_duration_since(run.at) < RUN_PHASE {
            return;
        }
        if run.phase + 1 < RUN_PHASES {
            (run.phase, run.at, run.skip) = (run.phase + 1, now, true);
            self.levels_at = Some(now);
            return;
        }
        let ran = judge_run(&run.tails);
        self.end_run(inp, ran, now);
    }

    fn end_run(&mut self, inp: &Input, ran: Ran, now: Instant) {
        let Some(run) = self.run.take() else { return };
        self.levels_at = Some(now);
        let effect = ran.means.map(|(a, b)| Effect { after_s: secs(now.saturating_duration_since(run.began)), tail_before: a, tail_after: b });
        let check = CheckResult { verdict: ran.verdict, cost_pct: ran.cost.map(|c| c * 100.0), spread_pct: ran.spread.map(|s| s * 100.0), unfrozen: run.unfrozen };
        self.checked(inp, check, effect, run.frozen.len());
    }

    fn checked(&mut self, inp: &Input, check: CheckResult, effect: Option<Effect>, frozen: usize) {
        let context = match () {
            _ if inp.battery == Some(true) => Some(Context::Battery),
            _ if inp.gpu.as_ref().is_some_and(|g| g.main_pct >= GPU_FULL) => Some(Context::MainGpuFull),
            _ => None,
        };
        let d = TunerDecision { would: false, n: frozen.min(255) as u8, check: Some(check), effect, context, ..self.decision(DecisionKind::Checked) };
        self.info(d);
    }

    fn any_level(&self) -> bool {
        self.alts.values().any(|a| a.level > 0)
    }

    fn sync_alts(&mut self, inp: &Input, now: Instant) {
        self.floor = floor_of(inp.threads);
        self.alts.retain(|id, _| inp.alts.iter().any(|a| a.id == *id));
        let alts = &self.alts;
        self.stack.retain(|s| alts.contains_key(&s.id));
        let mut refused = Vec::new();
        let measuring = self.run.is_some();
        for a in &inp.alts {
            let alt = self.alts.entry(a.id.clone()).or_default();
            if alt.exempt.is_some() && a.exempt.is_none() {
                alt.seen.clear();
                alt.pre = None;
            }
            (alt.account_id, alt.exempt) = (a.account_id, a.exempt);
            if let Some(p) = a.cpu_pct.filter(|_| alt.level == 0 && !measuring) {
                alt.seen.push_back((now, p));
                while alt.seen.len() > 1 && alt.seen.front().is_some_and(|s| now.saturating_duration_since(s.0) > PRE_OVER) {
                    alt.seen.pop_front();
                }
                alt.pre = median(alt.seen.iter().map(|s| s.1).collect());
            }
            alt.top = top_of(alt.pre, self.floor, a.uncapped);
            alt.level = alt.level.min(alt.top);
            if a.uncapped && !alt.refused {
                alt.refused = true;
                refused.push((a.id.clone(), a.account_id));
            }
        }
        if self.mode == TunerMode::Auto {
            for (id, account) in refused {
                let d = TunerDecision { instance_id: Some(id), account_id: Some(account), to: 1, ..self.decision(DecisionKind::CapRefused) };
                self.info(d);
            }
        }
    }

    fn relearn_on_change(&mut self, inp: &Input) {
        let seen = Seen { battery: inp.battery.or(self.seen.as_ref().and_then(|s| s.battery)), cap: inp.fps_cap, version: inp.version.clone() };
        let why = self.seen.as_ref().and_then(|was| match () {
            _ if was.battery.is_some() && was.battery != seen.battery => Some(Relearn::Power),
            _ if was.cap != seen.cap => Some(Relearn::Cap),
            _ if was.version.is_some() && was.version != seen.version => Some(Relearn::Version),
            _ => None,
        });
        self.seen = Some(seen);
        if let Some(why) = why.filter(|_| self.usual.is_some() || !self.learn.is_empty()) {
            self.relearn(why);
        }
    }

    fn relearn(&mut self, why: Relearn) {
        self.warm_ok = why == Relearn::Power;
        self.usual = None;
        self.learn.clear();
        self.recent.clear();
        self.info(TunerDecision { relearn: Some(why), ..self.decision(DecisionKind::Relearned) });
    }

    fn take_block(&mut self, inp: &Input, why: FrameWhy, now: Instant) -> Option<bool> {
        if why != FrameWhy::Ok {
            self.valid_run = 0;
        }
        let b = inp.block.filter(|_| why == FrameWhy::Ok)?;
        self.valid_at = Some(now);
        if self.cpu_only.is_some() {
            self.valid_run += 1;
            if self.valid_run >= FRAMES_BACK {
                self.cpu_only = None;
                self.info(self.decision(DecisionKind::FramesBack));
            }
        }
        if inp.log_event && b.max_ms > LOG_SPIKE_MS && b.frames >= MIN_JUDGED {
            return None;
        }
        let mark = self.usual.map(|u| judge(&b, u, &bar(inp.aim)));
        let j = Judged { start: now.checked_sub(BLOCK_ENDS).unwrap_or(now), block: b, mark };
        let bad = j.bad();
        if bad {
            self.last_bad = Some(now);
        }
        self.blocks.push_back(j);
        while self.blocks.len() > KEPT_BLOCKS {
            self.blocks.pop_front();
        }
        Some(bad)
    }

    fn cpu_only_entry(&mut self, why: FrameWhy, now: Instant) {
        let since = *self.valid_at.get_or_insert(now);
        if self.cpu_only.is_none() && why != FrameWhy::Ok && now.saturating_duration_since(since) >= CPU_ONLY_AFTER {
            self.cpu_only = Some(why);
            (self.hot, self.cool) = (None, None);
            self.info(self.decision(DecisionKind::CpuOnly));
        }
    }

    fn cpu_hot(&mut self, cpu: Option<f64>, now: Instant) -> bool {
        self.hot = if cpu.is_some_and(|c| c >= HOT_PCT) { Some(self.hot.unwrap_or(now)) } else { None };
        self.cool = if cpu.is_some_and(|c| c < COOL_PCT) { Some(self.cool.unwrap_or(now)) } else { None };
        let hot = self.hot.is_some_and(|t| now.saturating_duration_since(t) >= HOT_FOR);
        if hot {
            self.last_bad = Some(now);
        }
        hot
    }

    fn severe(&self) -> bool {
        let Some(u) = self.usual else { return false };
        let last: Vec<&Judged> = self.blocks.iter().rev().take(2).collect();
        let two = last.len() == 2;
        let stalled = two && last.iter().all(|j| j.block.frames < MIN_PRESENTING);
        let collapsed = two && last.iter().map(|j| j.fps()).sum::<f64>() / 2.0 < COLLAPSE * 1000.0 / u.avg;
        let hitchy = last.first().is_some_and(|j| j.block.hitches >= SEVERE_HITCHES);
        stalled || collapsed || hitchy
    }

    fn calm(&self, now: Instant) -> bool {
        match self.cpu_only {
            Some(_) => self.cool.is_some_and(|t| now.saturating_duration_since(t) >= COOL_FOR),
            None => self.last_bad.is_none_or(|t| now.saturating_duration_since(t) >= CALM),
        }
    }

    fn locked(&self, now: Instant) -> bool {
        self.lockout.is_some_and(|t| now.saturating_duration_since(t) < LOCKOUT && self.last_bad.is_some_and(|b| now.saturating_duration_since(b) < LOCKOUT_CALM))
    }

    fn act(&mut self, inp: &Input, trigger: bool, severe: bool, now: Instant) {
        if inp.alt_loading {
            self.check = None;
        }
        if trigger {
            self.next_ease = None;
            if let Some((_, step)) = self.last_ease.take().filter(|(at, _)| now.saturating_duration_since(*at) <= RELAPSE) {
                return self.relapse(step, now);
            }
            if self.check.is_none() {
                if !self.locked(now) || inp.alt_loading {
                    self.squeeze(inp, severe, now);
                }
                return;
            }
        }
        if let Some(c) = self.check {
            if now >= c.at + EFFECT_AT {
                self.evaluate(inp, c, now);
            }
            return;
        }
        if !self.calm(now) {
            return;
        }
        if self.last_bad.is_none_or(|t| now.saturating_duration_since(t) >= HOLD_RESET) {
            self.hold = HOLD;
        }
        match self.mode {
            TunerMode::Watch if self.any_level() => {
                self.reset(now);
                self.info(self.decision(DecisionKind::Released));
            }
            TunerMode::Watch => {}
            _ => self.ease(now),
        }
    }

    fn squeeze(&mut self, inp: &Input, severe: bool, now: Instant) {
        let cpu_only = self.cpu_only.is_some();
        let raised: Vec<(String, u8, u8, f64)> = self
            .alts
            .iter()
            .filter(|(_, a)| a.eligible())
            .filter_map(|(id, a)| {
                let top = if cpu_only { a.top.min(2) } else { a.top };
                let want = (a.level.max(2) + u8::from(severe)).min(top);
                (want > a.level).then(|| (id.clone(), a.level, want, a.pre.unwrap_or(0.0)))
            })
            .collect();
        if raised.is_empty() {
            return;
        }
        let cause = match cpu_only {
            true => inp.cpu_pct.map(|c| Cause { signal: Signal::Cpu, value: c, usual: COOL_PCT, threshold: HOT_PCT }),
            false => self.blocks.iter().rev().find_map(|j| match j.mark {
                Some(Mark::Bad(c)) => Some(c),
                Some(Mark::Stalled) => Some(Cause { signal: Signal::Rate, value: j.fps(), usual: self.usual.map_or(0.0, |u| 1000.0 / u.avg), threshold: 0.0 }),
                _ => None,
            }),
        };
        let context = inp.alt_loading.then_some(Context::AltLoading);
        let d = TunerDecision { cause, context, ..self.group(DecisionKind::Squeeze, &raised) };
        let Some(id) = self.act_on(d, now) else { return };
        self.raise(raised, now);
        let last = || self.blocks.iter().rev().take(BEFORE_BLOCKS);
        let before = median(last().filter(|j| j.bad()).map(Judged::tail).collect()).or_else(|| median(last().map(Judged::tail).collect()));
        if self.mode == TunerMode::Auto && !cpu_only && !inp.alt_loading
            && let Some(before) = before
        {
            self.check = Some(Check { at: now, before, round: 0, decision: id });
        }
    }

    fn raise(&mut self, mut raised: Vec<(String, u8, u8, f64)>, now: Instant) {
        raised.sort_by(|a, b| b.3.total_cmp(&a.3).then_with(|| b.0.cmp(&a.0)));
        for (id, from, to, _) in raised {
            if let Some(a) = self.alts.get_mut(&id) {
                a.level = to;
                self.stack.push(Step { id, from, to });
            }
        }
        self.levels_at = Some(now);
    }

    fn evaluate(&mut self, inp: &Input, c: Check, now: Instant) {
        let after: Vec<f64> = self.blocks.iter().filter(|j| j.start >= c.at + EFFECT_GAP).map(Judged::tail).collect();
        if after.len() < EFFECT_BLOCKS {
            return;
        }
        self.check = None;
        let tail_after = median(after).unwrap_or(c.before);
        let effect = Effect { after_s: secs(now.saturating_duration_since(c.at)), tail_before: c.before, tail_after };
        if let Some(d) = self.decisions.iter_mut().find(|d| d.id == c.decision) {
            d.effect = Some(effect);
        }
        let gain = if c.before > 0.0 { (c.before - tail_after) / c.before } else { 0.0 };
        let bad = self.blocks.iter().rev().take(2).any(Judged::bad);
        match () {
            _ if gain >= GAIN && !bad => {}
            _ if gain >= GAIN => self.tighten(inp, c.round, tail_after, effect, now),
            _ => self.not_alts(inp, effect, now),
        }
    }

    fn tighten(&mut self, inp: &Input, round: u8, before: f64, effect: Effect, now: Instant) {
        let gpu = inp.gpu.as_ref().filter(|g| g.main_pct >= GPU_BUSY && inp.cpu_pct.is_some_and(|c| c < COOL_PCT));
        let mut room: Vec<(String, u8, u8, f64)> = self
            .alts
            .iter()
            .filter(|(_, a)| a.eligible() && a.level < a.top)
            .map(|(id, a)| (id.clone(), a.level, a.top, gpu.map_or(a.pre.unwrap_or(0.0), |g| g.alts.get(id).copied().unwrap_or(0.0))))
            .collect();
        if round == 0 {
            room.sort_by(|a, b| b.3.total_cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
            room.truncate(room.len().div_ceil(2));
        }
        if room.is_empty() {
            return;
        }
        let d = TunerDecision { effect: Some(effect), ..self.group(DecisionKind::Tighten, &room) };
        let Some(id) = self.act_on(d, now) else { return };
        self.raise(room, now);
        self.check = Some(Check { at: now, before, round: round.saturating_add(1), decision: id });
    }

    fn not_alts(&mut self, inp: &Input, effect: Effect, now: Instant) {
        let context = match () {
            _ if inp.battery == Some(true) => Context::Battery,
            _ if inp.gpu.as_ref().is_some_and(|g| g.main_pct >= GPU_FULL) => Context::MainGpuFull,
            _ => Context::Game,
        };
        let down: Vec<(String, u8, u8, f64)> = self.alts.iter().filter(|(_, a)| a.level > 0).map(|(id, a)| (id.clone(), a.level, 1, a.pre.unwrap_or(0.0))).collect();
        let d = TunerDecision { effect: Some(effect), context: Some(context), ..self.group(DecisionKind::NotAlts, &down) };
        if self.act_on(d, now).is_none() {
            return;
        }
        self.stack.clear();
        self.raise(down.into_iter().map(|(id, _, _, pre)| (id, 0, 1, pre)).collect(), now);
        self.lockout = Some(now);
        if self.ramp.is_none() {
            self.relearn(Relearn::NotAlts);
        }
    }

    fn relapse(&mut self, step: Step, now: Instant) {
        let Some(a) = self.alts.get(&step.id) else { return };
        let d = TunerDecision { instance_id: Some(step.id.clone()), account_id: Some(a.account_id), from: a.level, to: step.to, n: 1, ..self.decision(DecisionKind::Relapse) };
        if self.act_on(d, now).is_none() {
            return;
        }
        if let Some(a) = self.alts.get_mut(&step.id) {
            a.level = step.to;
            a.pinned = Some(now + self.hold);
        }
        self.stack.push(step);
        self.hold = (self.hold * 2).min(HOLD_MAX);
        self.levels_at = Some(now);
    }

    fn ease(&mut self, now: Instant) {
        if self.stack.is_empty() || now < *self.next_ease.get_or_insert(now) {
            return;
        }
        let alts = &self.alts;
        let free = |s: &Step| alts.get(&s.id).is_some_and(|a| a.pinned.is_none_or(|p| now >= p) && a.eased.is_none_or(|t| now.saturating_duration_since(t) >= EASE_GAP));
        let Some(i) = self.stack.iter().rposition(free) else { return };
        let Some(a) = self.alts.get(&self.stack[i].id) else { return };
        let to = self.stack[i].from.min(a.level);
        let d = TunerDecision { instance_id: Some(self.stack[i].id.clone()), account_id: Some(a.account_id), from: a.level, to, n: 1, ..self.decision(DecisionKind::Ease) };
        if self.act_on(d, now).is_none() {
            return;
        }
        let step = self.stack.remove(i);
        if let Some(a) = self.alts.get_mut(&step.id) {
            (a.level, a.eased, a.pinned) = (to, Some(now), None);
        }
        self.last_ease = Some((now, step));
        self.next_ease = Some(now + self.hold);
        self.levels_at = Some(now);
        if !self.any_level() {
            self.stack.clear();
            self.released(now);
        }
    }

    fn released(&mut self, now: Instant) {
        self.info(self.decision(DecisionKind::Released));
        self.releases.push_back(now);
        while self.releases.front().is_some_and(|t| now.saturating_duration_since(*t) > FLAP_OVER) {
            self.releases.pop_front();
        }
        if self.releases.len() >= FLAPS {
            self.releases.clear();
            self.hold = HOLD_MAX;
            self.info(self.decision(DecisionKind::Flapping));
        }
    }

    fn shift(&mut self, now: Instant) {
        let (Some(u), Some(j)) = (self.usual, self.blocks.back().filter(|j| j.block.frames >= MIN_JUDGED)) else { return };
        self.recent.push_back((now, j.block.avg_ms));
        while self.recent.front().is_some_and(|r| now.saturating_duration_since(r.0) > SHIFT_OVER) {
            self.recent.pop_front();
        }
        let still = self.levels_at.is_none_or(|t| now.saturating_duration_since(t) >= SHIFT_OVER);
        let full = self.recent.front().is_some_and(|r| now.saturating_duration_since(r.0) >= SHIFT_FULL);
        if still
            && full
            && let Some(m) = median(self.recent.iter().map(|r| r.1).collect())
            && (m - u.avg).abs() / u.avg >= SHIFT
        {
            self.relearn(Relearn::Shift);
        }
    }

    fn learn(&mut self, inp: &Input, now: Instant) {
        let Some(j) = self.blocks.back().filter(|j| j.block.frames >= MIN_JUDGED) else { return };
        let (avg, tail) = (j.block.avg_ms, j.block.tail_ms);
        let busy = inp.alt_loading || self.cpu_only.is_some() || self.check.is_some();
        let unsettled = self.last_bad.is_some_and(|t| now.saturating_duration_since(t) < CALM) || self.levels_at.is_some_and(|t| now.saturating_duration_since(t) < STEADY_LEVELS);
        if busy || unsettled {
            return;
        }
        self.learn.push_back((now, avg, tail));
        while self.learn.front().is_some_and(|l| now.saturating_duration_since(l.0) > USUAL_OVER) {
            self.learn.pop_front();
        }
        if self.learn.len() < USUAL_BLOCKS {
            return;
        }
        let most = inp.fps_cap.filter(|&c| c > 0).map_or(f64::MAX, |c| 1.5 * 1000.0 / f64::from(c));
        let (Some(avg), Some(tail)) = (median(self.learn.iter().map(|l| l.1).collect()), median(self.learn.iter().map(|l| l.2).collect())) else { return };
        let first = self.usual.is_none();
        self.usual = Some(Usual { avg, tail: tail.min(most) });
        if first {
            self.info(self.decision(DecisionKind::Learned));
        }
    }

    fn phase_now(&mut self, now: Instant) -> TunerPhase {
        if !self.locked(now) {
            self.lockout = None;
        }
        match () {
            _ if self.run.is_some() => TunerPhase::Checking,
            _ if self.ramp.is_some() => TunerPhase::Ramping,
            _ if self.lockout.is_some() => TunerPhase::NotAlts,
            _ if self.any_level() && (self.check.is_some() || !self.calm(now)) => TunerPhase::Protecting,
            _ if self.any_level() => TunerPhase::Easing,
            _ if self.usual.is_none() && self.cpu_only.is_none() => TunerPhase::Learning,
            _ if !self.alts.values().any(Alt::eligible) => TunerPhase::NoAlts,
            _ => TunerPhase::Steady,
        }
    }

    fn decision(&self, kind: DecisionKind) -> TunerDecision {
        TunerDecision {
            id: 0,
            at_ms: self.at_ms,
            kind,
            would: self.mode == TunerMode::Watch,
            instance_id: None,
            account_id: None,
            from: 0,
            to: 0,
            cap: None,
            n: 0,
            cause: None,
            effect: None,
            context: None,
            relearn: None,
            check: None,
            ramp: None,
            pick: None,
        }
    }

    fn group(&self, kind: DecisionKind, steps: &[(String, u8, u8, f64)]) -> TunerDecision {
        let one = steps.first().filter(|_| steps.len() == 1);
        TunerDecision {
            instance_id: one.map(|s| s.0.clone()),
            account_id: one.and_then(|s| self.alts.get(&s.0)).map(|a| a.account_id),
            from: steps.iter().map(|s| s.1).min().unwrap_or(0),
            to: steps.iter().map(|s| s.2).max().unwrap_or(0),
            cap: one.filter(|s| s.2 >= 2).and_then(|s| Some(cap_at(self.alts.get(&s.0)?.pre?, s.2, self.floor))),
            n: steps.len().min(255) as u8,
            ..self.decision(kind)
        }
    }

    fn info(&mut self, d: TunerDecision) -> i64 {
        let d = TunerDecision { id: self.next_id, ..d };
        self.next_id += 1;
        self.decisions.push_back(d.clone());
        while self.decisions.len() > KEPT {
            self.decisions.pop_front();
        }
        self.fresh.push(d);
        self.next_id - 1
    }

    fn act_on(&mut self, d: TunerDecision, now: Instant) -> Option<i64> {
        if self.acted {
            return None;
        }
        self.acted = true;
        let id = self.info(d);
        self.budget.push_back(now);
        while self.budget.front().is_some_and(|t| now.saturating_duration_since(*t) > BUDGET_OVER) {
            self.budget.pop_front();
        }
        if self.budget.len() > BUDGET {
            self.budget.clear();
            self.rate_frozen = Some(now + RATE_FREEZE);
            self.info(self.decision(DecisionKind::RateLimited));
        }
        Some(id)
    }

    /// The levels `plan()` applies: in Auto, for alts the Tuner may hold back; in any mode, a Quick check's Freeze.
    pub fn levels(&self) -> Levels {
        if let Some(run) = self.run.as_ref().filter(|r| r.freezing()) {
            let auto = self.mode == TunerMode::Auto;
            return run
                .fleet
                .iter()
                .filter_map(|id| {
                    let a = self.alts.get(id)?;
                    let cap = run.frozen.contains(id).then_some(self.floor).or_else(|| a.cap(self.floor).filter(|_| auto));
                    Some((id.clone(), Lv { level: if auto { a.level.max(1) } else { 1 }, cap }))
                })
                .collect();
        }
        if self.mode != TunerMode::Auto {
            return Levels::new();
        }
        self.alts.iter().filter(|(_, a)| a.level > 0 && a.eligible()).map(|(id, a)| (id.clone(), Lv { level: a.level, cap: a.cap(self.floor) })).collect()
    }

    fn freeze_until(&self) -> Option<Instant> {
        self.run.as_ref().filter(|r| r.freezing()).map(|r| r.at + FREEZE_MAX)
    }

    fn run_status(&self, now: Instant) -> Option<TunerRun> {
        let eta = |d: Duration| d.as_secs().min(u64::from(u16::MAX)) as u16;
        if let Some(r) = &self.ramp {
            let of = r.accounts.len();
            let step = (r.next + 1).min(of);
            let left = match &r.stage {
                Stage::Next | Stage::Launching => Duration::from_secs(RAMP_STEP_S),
                Stage::Settle { .. } => RAMP_SETTLE + RAMP_MEASURE,
                Stage::Measure { since, .. } => RAMP_MEASURE.saturating_sub(now.saturating_duration_since(*since)),
            };
            let later = Duration::from_secs(RAMP_STEP_S * (of - step) as u64);
            return Some(TunerRun { kind: RunKind::Ramp, step: step.min(255) as u8, of: of.min(255) as u8, eta_s: eta(left + later) });
        }
        self.run.as_ref().map(|r| {
            let left = RUN_PHASE * (RUN_PHASES - r.phase) as u32;
            TunerRun { kind: RunKind::Check, step: r.phase as u8 + 1, of: RUN_PHASES as u8, eta_s: eta(left.saturating_sub(now.saturating_duration_since(r.at))) }
        })
    }

    fn ramp_mark(&self) -> Option<(usize, u8)> {
        self.ramp.as_ref().map(|r| {
            let stage = match r.stage {
                Stage::Next => 0,
                Stage::Launching => 1,
                Stage::Settle { since, .. } => 2 + u8::from(since.is_some()),
                Stage::Measure { .. } => 4,
            };
            (r.next, stage)
        })
    }

    fn ramp_quiet(&self) -> bool {
        self.ramp.as_ref().is_some_and(|r| matches!(r.stage, Stage::Settle { since: Some(_), .. } | Stage::Measure { .. }))
    }

    fn start_ramp(&mut self, plan: &RampPlan, lanes: bool) {
        let mut fleet: Vec<String> = self.alts.keys().cloned().collect();
        fleet.sort();
        let auto = self.mode == TunerMode::Auto;
        self.ramp = Some(Ramp {
            accounts: plan.account_ids.clone(),
            picks: (0..plan.account_ids.len()).map(|k| plan.alternate.then(|| pick_for(k, lanes))).collect(),
            next: 0,
            stage: Stage::Next,
            fit: self.alts.values().filter(|a| a.eligible()).count().min(255) as u8,
            fleet,
            ours: Vec::new(),
            seen: Vec::new(),
            best: self.alts.iter().filter(|_| auto).map(|(id, a)| (id.clone(), a.level)).collect(),
            applied: None,
            close_last: plan.close_last,
            failed: None,
            bad: None,
            hot: None,
            gpu: None,
        });
        self.ramp_over = None;
    }

    fn want_ramp(&mut self) -> RampWant {
        if let Some(over) = self.ramp_over.take() {
            return over.map_or(RampWant::Done, RampWant::Close);
        }
        let Some(r) = self.ramp.as_mut() else { return RampWant::Done };
        match (&r.stage, r.failed, r.accounts.get(r.next)) {
            (Stage::Next, None, Some(&account)) => {
                r.stage = Stage::Launching;
                RampWant::Launch(account, r.picks.get(r.next).copied().flatten())
            }
            _ => RampWant::Wait,
        }
    }

    fn launched(&mut self, got: Result<(String, TunerPick), RampEnd>, now: Instant) {
        let Some(r) = self.ramp.as_mut().filter(|r| matches!(r.stage, Stage::Launching)) else { return };
        match got {
            Ok((id, pick)) => {
                r.ours.push(id.clone());
                r.applied = Some(pick).filter(|p| *p != TunerPick::default());
                r.stage = Stage::Settle { id, began: now, since: None };
            }
            Err(end) => r.failed = Some(end),
        }
    }

    fn ramp_guard(&mut self, inp: &Input, gap: bool, now: Instant) {
        let outside = self.outside.take().map(|v| if v == CheckVerdict::AutoLaunch { RampEnd::AutoLaunch } else { RampEnd::Stopped });
        let ok = inp.main_account == self.main_account && inp.main == MainState::Running(FrameWhy::Ok) && self.cpu_only.is_none();
        let end = match () {
            _ if outside.is_some() => outside,
            _ if self.ramp.as_ref().is_some_and(|r| r.failed.is_some()) => self.ramp.as_ref().and_then(|r| r.failed),
            _ if inp.mode == TunerMode::Off => Some(RampEnd::Stopped),
            _ if gap || inp.stale => Some(RampEnd::Stalled),
            _ if !ok || self.usual.is_none() => Some(RampEnd::MainBusy),
            _ => self.ramp_fleet(inp),
        };
        if let Some(end) = end {
            self.end_ramp(end, now);
        }
    }

    fn ramp_fleet(&mut self, inp: &Input) -> Option<RampEnd> {
        let r = self.ramp.as_mut()?;
        let running = |id: &String| inp.alts.iter().any(|a| a.id == *id);
        for id in &r.ours {
            if running(id) && !r.seen.contains(id) {
                r.seen.push(id.clone());
            }
        }
        if matches!(r.stage, Stage::Launching) {
            return None;
        }
        let gone: Vec<&String> = r.ours.iter().filter(|id| r.seen.contains(id) && !running(id)).collect();
        let settling = match &r.stage {
            Stage::Settle { id, .. } => Some(id),
            _ => None,
        };
        if !gone.is_empty() {
            return Some(if gone.len() == 1 && settling == gone.first().copied() { RampEnd::NoJoin } else { RampEnd::Fleet });
        }
        let mut others: Vec<String> = inp.alts.iter().filter(|a| !r.ours.contains(&a.id)).map(|a| a.id.clone()).collect();
        others.sort();
        (others != r.fleet).then_some(RampEnd::Fleet)
    }

    fn ramp_step(&mut self, inp: &Input, fresh: Option<bool>, now: Instant) {
        let free: Vec<&Alt> = self.alts.values().filter(|a| a.eligible()).collect();
        let at_top = !free.is_empty() && free.iter().all(|a| a.level >= a.top);
        let light = free.iter().all(|a| a.level <= RAMP_LIGHT);
        let last_bad = self.blocks.back().is_some_and(Judged::bad);
        let smooth = self.blocks.iter().rev().take(3).filter(|j| j.bad()).count() < 2;
        let levels: HashMap<String, u8> = self.alts.iter().map(|(id, a)| (id.clone(), a.level)).collect();
        let running = free.len().min(255) as u8;
        let Some(r) = self.ramp.as_mut() else { return };
        if matches!(r.stage, Stage::Settle { since: Some(_), .. } | Stage::Measure { .. }) {
            if fresh.is_some() {
                r.bad = (last_bad && at_top).then(|| r.bad.unwrap_or(now));
            }
            r.hot = (inp.cpu_pct.is_some_and(|c| c >= HOT_PCT) && at_top).then(|| r.hot.unwrap_or(now));
            r.gpu = inp.gpu.as_ref().is_some_and(|g| g.main_pct >= GPU_FULL).then(|| r.gpu.unwrap_or(now));
            let over = match () {
                _ if inp.ram_full => Some(RampEnd::Ram),
                _ if held_for(r.gpu, now, RAMP_HOT_FOR) => Some(RampEnd::Gpu),
                _ if held_for(r.hot, now, RAMP_HOT_FOR) => Some(RampEnd::Cpu),
                _ if held_for(r.bad, now, RAMP_BAD_FOR) => Some(RampEnd::Smooth),
                _ => None,
            };
            if let Some(end) = over {
                return self.end_ramp(end, now);
            }
        }
        let mut passed = None;
        let mut end = None;
        match &mut r.stage {
            Stage::Settle { id, began, since } => {
                let ready = inp.alts.iter().any(|a| a.id == *id && a.ready);
                *since = if ready { Some(since.unwrap_or(now)) } else { None };
                if held_for(*since, now, RAMP_SETTLE) {
                    r.stage = Stage::Measure { id: id.clone(), since: now };
                } else if since.is_none() && now.saturating_duration_since(*began) >= RAMP_JOIN {
                    end = Some(RampEnd::NoJoin);
                }
            }
            Stage::Measure { id, since } => {
                let long = now.saturating_duration_since(*since);
                if long >= RAMP_MEASURE && smooth && light {
                    passed = Some(id.clone());
                } else if long >= RAMP_MEASURE_MAX {
                    end = Some(RampEnd::Smooth);
                }
            }
            Stage::Next | Stage::Launching => {}
        }
        if let Some(id) = passed {
            (r.best, r.fit, r.next, r.stage) = (levels, running, r.next + 1, Stage::Next);
            let (account, pick, last) = (r.accounts.get(r.next - 1).copied(), r.applied.take(), r.next >= r.accounts.len());
            let d = TunerDecision { would: false, instance_id: Some(id), account_id: account, n: running, pick, ..self.decision(DecisionKind::RampStep) };
            self.info(d);
            if last {
                end = Some(RampEnd::AllFit);
            }
        }
        if let Some(end) = end {
            self.end_ramp(end, now);
        }
    }

    fn end_ramp(&mut self, end: RampEnd, now: Instant) {
        let Some(r) = self.ramp.take() else { return };
        let close = r.ours.last().filter(|_| r.close_last && end.over()).cloned();
        for (id, a) in &mut self.alts {
            if let Some(&best) = r.best.get(id) {
                a.level = a.level.min(best);
            }
        }
        let alts = &self.alts;
        self.stack.retain(|s| alts.get(&s.id).is_some_and(|a| s.from < a.level));
        self.check = None;
        self.levels_at = Some(now);
        let d = TunerDecision { would: false, n: r.fit, ramp: Some(end), ..self.decision(DecisionKind::RampDone) };
        self.info(d);
        self.ramp_over = Some(close);
    }

    fn held_all(&self, now: Instant) -> bool {
        let mut free = self.alts.values().filter(|a| a.eligible()).peekable();
        self.mode == TunerMode::Auto
            && self.phase == TunerPhase::Protecting
            && self.cpu_only.is_none()
            && !self.calm(now)
            && free.peek().is_some()
            && free.all(|a| a.level >= a.top)
    }

    fn usual_now(&self) -> Option<(f64, f64)> {
        self.usual.map(|u| (u.avg, u.tail))
    }
}

fn secs(d: Duration) -> u8 {
    d.as_secs().min(255) as u8
}

fn gave_up(was_ramping: bool, decisions: &[TunerDecision]) -> bool {
    !was_ramping && decisions.iter().any(|d| d.kind == DecisionKind::NotAlts && !d.would)
}

fn fleet(inp: &Input) -> Vec<String> {
    let mut ids: Vec<String> = inp.alts.iter().filter(|a| a.exempt.is_none()).map(|a| a.id.clone()).collect();
    ids.sort();
    ids
}

impl Default for TunerCore {
    fn default() -> Self {
        Self::new()
    }
}

struct MainLive {
    instance_id: String,
    pid: u32,
    cap: Option<u16>,
    source: FpsSource,
    why: FrameWhy,
}

#[derive(Default)]
struct Live {
    cpu: HashMap<String, (u64, Instant, u64)>,
    cpu_at: Option<Instant>,
    battery: Option<bool>,
    battery_at: Option<Instant>,
    version: Option<(u32, Option<String>)>,
    gpu_slow: bool,
    history: VecDeque<FrameSecond>,
    main: Option<MainLive>,
    steady: Steady,
    power: Option<Power>,
    room: Option<Room>,
    room_at: Option<Instant>,
    observed: Option<Instant>,
    alt_mb: Option<f64>,
    suggestion: Option<TunerSuggestion>,
    suggested: Option<String>,
    choppy: crate::discord::ChoppyGate,
}

#[derive(Default)]
struct Store {
    model: Option<Model>,
    dirty: bool,
    saved: Option<Instant>,
    new_hardware: bool,
}

impl Store {
    fn load(&mut self, s: &crate::App, threads: u32) {
        if self.model.is_some() {
            return;
        }
        let Some(ram_mb) = s.metrics.system().map(|u| u.mem_total_mb).filter(|&mb| mb > 0.0) else { return };
        let gpus = match super::gpu::pair() {
            Some(pair) => pair.iter().map(|a| a.name.clone()).collect(),
            None => only_adapter().map(str::to_owned).into_iter().collect(),
        };
        let raw = s.db.setting_value(costs::MODEL_KEY).unwrap_or_else(|e| {
            log::warn!("tuner: could not read what it learned: {e}");
            None
        });
        let stored = raw.and_then(|r| serde_json::from_str::<Model>(&r).inspect_err(|e| log::warn!("tuner: what it learned is unreadable, starting over: {e}")).ok());
        let (model, reset) = stored.unwrap_or_default().for_pc(costs::Fingerprint { threads, ram_mb, gpus });
        self.model = Some(model);
        self.dirty |= reset;
        self.new_hardware |= reset;
    }

    fn save(&mut self, s: &crate::App, now: Instant) {
        let Some(model) = self.model.as_ref() else { return };
        match serde_json::to_string(model) {
            Ok(raw) => {
                if let Err(e) = s.db.set_setting_value(costs::MODEL_KEY, Some(&raw)) {
                    log::warn!("tuner: could not keep what it learned: {e}");
                }
            }
            Err(e) => log::warn!("tuner: could not write what it learned: {e}"),
        }
        (self.dirty, self.saved) = (false, Some(now));
    }
}

pub struct Tuner {
    live: Mutex<Live>,
    core: Mutex<TunerCore>,
    levels: Mutex<Arc<Levels>>,
    store: Mutex<Store>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Tuner {
    pub fn new() -> Tuner {
        Tuner { live: Mutex::default(), core: Mutex::new(TunerCore::new()), levels: Mutex::default(), store: Mutex::default() }
    }

    /// The last published levels; reading them never moves the Tuner.
    pub fn levels(&self) -> Arc<Levels> {
        lock(&self.levels).clone()
    }

    /// True while Auto is holding alts back for MAIN: a batch waits before its next launch.
    pub fn pace_hint(&self) -> bool {
        let core = lock(&self.core);
        core.mode == TunerMode::Auto && core.phase == TunerPhase::Protecting
    }

    pub fn old_caps(&self, n: usize, at_ms: i64) {
        let mut core = lock(&self.core);
        core.at_ms = at_ms;
        let d = TunerDecision { n: n.min(255) as u8, ..core.decision(DecisionKind::OldCaps) };
        core.info(d);
        core.fresh.clear();
    }

    /// Drops everything learned: MAIN's usual frame times, this PC's costs and smooth curve on both power sources, and every level; learning starts again from the next blocks. The launch picks the user chose stay.
    pub fn forget(&self, db: &crate::storage::Db, at_ms: i64) -> crate::error::Result<()> {
        let mut live = lock(&self.live);
        let mut store = lock(&self.store);
        let stored = db.setting_value(costs::MODEL_KEY)?.and_then(|raw| serde_json::from_str::<Model>(&raw).ok());
        let kept = Model { launch: stored.map(|m| m.launch).unwrap_or_default(), ..Model::default() };
        let raw = (!kept.launch.is_empty()).then(|| serde_json::to_string(&kept)).transpose().map_err(|e| crate::error::AppError::Storage(e.to_string()))?;
        db.set_setting_value(costs::MODEL_KEY, raw.as_deref())?;
        *store = Store::default();
        live.steady.clear();
        (live.suggestion, live.suggested) = (None, None);
        drop(store);
        drop(live);
        self.forget_usual(at_ms);
        Ok(())
    }

    /// The pick new alts in `universe` launch with, where the user left those knobs unset.
    pub fn launch_pick(&self, s: &crate::App, universe: i64) -> Option<TunerPick> {
        let mut store = lock(&self.store);
        store.load(s, crate::commands::cores());
        store.model.as_ref()?.launch.get(&universe).map(|p| TunerPick { fps_cap: p.fps_cap, gpu: p.gpu })
    }

    pub fn has_picks(&self, s: &crate::App) -> bool {
        let mut store = lock(&self.store);
        store.load(s, crate::commands::cores());
        store.model.as_ref().is_some_and(|m| !m.launch.is_empty())
    }

    /// The suggestion shown now, when its id is `id`.
    pub fn suggestion(&self, id: &str) -> Option<TunerSuggestion> {
        lock(&self.live).suggestion.clone().filter(|g| g.id == id)
    }

    /// Keeps the suggestion's pick for new alts in `universe`; the `applied` decision, already in the shown list, for the 'tuner' stream.
    pub fn use_pick(&self, s: &crate::App, g: &TunerSuggestion, universe: i64, at_ms: i64) -> crate::error::Result<TunerDecision> {
        let mut live = lock(&self.live);
        let mut store = lock(&self.store);
        store.load(s, crate::commands::cores());
        let Some(model) = store.model.as_mut() else {
            return Err(crate::error::AppError::Invalid(tr!("The Tuner can't read what it learned right now. Try again in a moment.")));
        };
        model.launch.insert(universe, costs::SavedPick { fps_cap: g.pick.fps_cap, gpu: g.pick.gpu, place_id: Some(g.place_id), at: at_ms });
        store.save(s, Instant::now());
        (live.suggestion, live.suggested) = (None, None);
        drop(store);
        drop(live);
        let mut core = lock(&self.core);
        core.at_ms = at_ms;
        let d = TunerDecision { would: false, pick: Some(g.pick), ..core.decision(DecisionKind::Applied) };
        let id = core.info(d.clone());
        core.fresh.retain(|f| f.id != id);
        Ok(TunerDecision { id, ..d })
    }

    /// Hides the suggestion `id` for 24 hours.
    pub fn dismiss(&self, s: &crate::App, id: &str, at_ms: i64) {
        let mut live = lock(&self.live);
        let mut store = lock(&self.store);
        if let Some(model) = store.model.as_mut() {
            model.hide(id, at_ms);
            store.save(s, Instant::now());
        }
        (live.suggestion, live.suggested) = (None, None);
    }

    /// Drops the pick for new alts in `universe`; false when there was none.
    pub fn remove_pick(&self, s: &crate::App, universe: i64) -> bool {
        let mut store = lock(&self.store);
        store.load(s, crate::commands::cores());
        let removed = store.model.as_mut().is_some_and(|m| m.launch.remove(&universe).is_some());
        if removed {
            store.save(s, Instant::now());
        }
        removed
    }

    fn forget_usual(&self, at_ms: i64) {
        let mut core = lock(&self.core);
        core.at_ms = at_ms;
        core.reset(Instant::now());
        core.forget();
        let d = TunerDecision { relearn: Some(Relearn::Asked), ..core.decision(DecisionKind::Relearned) };
        core.info(d);
        core.fresh.clear();
    }

    /// Starts a Quick check on the next tick, or says why it can't.
    pub fn ask_check(&self) -> Result<(), String> {
        let mut core = lock(&self.core);
        if core.asked || core.run.is_some() {
            return Err(tr!("A Quick check is already running."));
        }
        match core.phase {
            TunerPhase::Off => Err(tr!("Turn the Tuner on first.")),
            TunerPhase::NoAlts => Err(tr!("Start an alt first: Quick check measures what running alts cost MAIN.")),
            TunerPhase::Learning | TunerPhase::Steady | TunerPhase::Protecting | TunerPhase::Easing | TunerPhase::NotAlts => match core.cpu_only {
                Some(_) => Err(tr!("Quick check needs MAIN's frame times, and they aren't coming in.")),
                None => {
                    core.asked = true;
                    Ok(())
                }
            },
            _ => Err(tr!("Start MAIN and let it reach a game first.")),
        }
    }

    /// True from the moment a Quick check is asked for until it ends.
    pub fn running(&self) -> bool {
        let core = lock(&self.core);
        core.asked || core.run.is_some()
    }

    pub fn stop(&self) {
        self.interrupt(CheckVerdict::Stopped);
    }

    /// An automatic launch (rejoin, restart) went ahead during a run, which can no longer be trusted.
    pub fn outside_launch(&self) {
        self.interrupt(CheckVerdict::AutoLaunch);
    }

    fn interrupt(&self, why: CheckVerdict) {
        let mut core = lock(&self.core);
        if core.asked || core.run.is_some() || core.ramp.is_some() {
            core.outside = Some(why);
        }
    }

    /// Starts Find my limit with `plan`, or says why it can't. `lanes` is true when the graphics-card lane may alternate.
    pub fn ask_ramp(&self, plan: &RampPlan, lanes: bool) -> Result<(), String> {
        let mut core = lock(&self.core);
        if core.asked || core.run.is_some() || core.ramp.is_some() {
            return Err(crate::launcher::bulk::measuring());
        }
        match core.phase {
            TunerPhase::Off => Err(tr!("Turn the Tuner on first.")),
            TunerPhase::Learning => Err(tr!("Let the Tuner learn what is usual for MAIN first, about 20 seconds.")),
            TunerPhase::Steady | TunerPhase::Protecting | TunerPhase::Easing | TunerPhase::NotAlts | TunerPhase::NoAlts => match core.cpu_only {
                Some(_) => Err(tr!("Find my limit needs MAIN's frame times, and they aren't coming in.")),
                None if core.usual.is_none() => Err(tr!("Let the Tuner learn what is usual for MAIN first, about 20 seconds.")),
                None => {
                    core.start_ramp(plan, lanes);
                    Ok(())
                }
            },
            _ => Err(tr!("Start MAIN and let it reach a game first.")),
        }
    }

    fn ramp_stalled(&self) {
        lock(&self.core).end_ramp(RampEnd::Stalled, Instant::now());
    }

    /// What the Find my limit runner should do next.
    pub fn ramp_want(&self) -> RampWant {
        lock(&self.core).want_ramp()
    }

    /// The runner's launch for the current step: the new instance and the knobs that really applied, or why it ended the run.
    pub fn ramp_launched(&self, got: Result<(String, TunerPick), RampEnd>) {
        lock(&self.core).launched(got, Instant::now());
    }

    /// Measured cost per alt (commit MB, cores) for each spec-scan preset on the current power source, where the Tuner measured it.
    pub fn preset_costs(&self, s: &crate::App) -> [Option<(f64, f64)>; 3] {
        let mut store = lock(&self.store);
        store.load(s, crate::commands::cores());
        let Some(model) = store.model.as_ref() else { return [None; 3] };
        let (power, at_ms) = (Power::of(on_battery()), crate::commands::now_ms());
        [(FpsBucket::To10, Window::Micro), (FpsBucket::To30, Window::Shown), (FpsBucket::Free, Window::Shown)].map(|(fps, window)| model.preset_cost(power, fps, window, at_ms))
    }

    pub fn status(&self, frame_timing: FrameTiming, load: Load) -> TunerStatus {
        let live = lock(&self.live);
        let picks = lock(&self.store)
            .model
            .as_ref()
            .map(|m| m.launch.iter().map(|(&universe_id, p)| LaunchPick { universe_id, place_id: p.place_id, fps_cap: p.fps_cap, gpu: p.gpu, at: p.at }).collect())
            .unwrap_or_default();
        let core = lock(&self.core);
        let main = live.main.as_ref().map(|m| {
            let fps = super::frames::stats(m.pid);
            let last = core.blocks.back();
            MainTuning {
                instance_id: m.instance_id.clone(),
                fps: fps.map(|f| f.avg),
                low: fps.map(|f| f.low),
                tail_ms: last.map(|j| j.block.tail_ms),
                usual_tail_ms: core.usual.map(|u| u.tail),
                verdict: last.and_then(|j| j.mark).map(|m| match m {
                    Mark::Smooth => Verdict::Smooth,
                    Mark::Okay => Verdict::Okay,
                    Mark::Bad(_) | Mark::Stalled => Verdict::Bad,
                }),
                cap: m.cap,
                cap_source: m.source,
                frame_why: m.why,
                history: live.history.iter().copied().collect(),
            }
        });
        let mut alts: Vec<AltTuning> = core
            .alts
            .iter()
            .map(|(id, a)| AltTuning { instance_id: id.clone(), level: a.level, top: a.top, cap: a.cap(core.floor), exempt: a.exempt.or(a.refused.then_some(Exempt::Refused)), cost: a.pre })
            .collect();
        alts.sort_by(|a, b| a.instance_id.cmp(&b.instance_id));
        TunerStatus {
            mode: core.mode,
            phase: core.phase,
            cpu_only: core.cpu_only,
            frame_timing,
            main,
            alts,
            decisions: core.decisions.iter().rev().take(SHOWN).cloned().collect(),
            load,
            room: live.room,
            run: core.run_status(Instant::now()),
            suggestion: live.suggestion.clone().filter(|_| core.mode != TunerMode::Off),
            picks,
        }
    }

    pub fn mode(&self) -> TunerMode {
        lock(&self.core).mode
    }

    pub fn brief(&self) -> Option<TunerBrief> {
        let pid = lock(&self.live).main.as_ref().map(|m| m.pid);
        let phase = {
            let core = lock(&self.core);
            (core.mode != TunerMode::Off).then_some(core.phase)?
        };
        let fps = pid.and_then(super::frames::stats);
        Some(TunerBrief { phase, held_back: self.levels().len().min(255) as u8, main_fps: fps.map(|f| f.avg), main_low: fps.map(|f| f.low) })
    }

    pub fn tuned(&self, plan: &[(String, u32, u64, Limits)], bases: &[(String, Option<u8>)], in_force: &[(String, Limits)]) -> HashMap<String, Tuned> {
        let core = lock(&self.core);
        let running = !matches!(core.phase, TunerPhase::Off | TunerPhase::NoMain | TunerPhase::MainNotRunning | TunerPhase::MainHeld);
        if core.mode != TunerMode::Auto || !running {
            return HashMap::new();
        }
        let mut out = HashMap::new();
        for (id, a) in &core.alts {
            let planned = plan.iter().find(|p| p.0 == *id).map(|p| p.3);
            let level = if a.eligible() { a.level } else { 0 };
            let cap = planned.and_then(|p| p.cpu_cap).filter(|_| bases.iter().any(|b| b.0 == *id));
            let held = in_force.iter().find(|f| f.0 == *id).map(|f| f.1);
            let refused = level > 0 && planned.is_some_and(|p| held.is_none_or(|h| (h.cpu_cap, h.eco) != (p.cpu_cap, p.eco)));
            let exempt = a.exempt.or(refused.then_some(Exempt::Refused));
            if level > 0 || exempt.is_some() {
                out.insert(id.clone(), Tuned { level, cap, exempt });
            }
        }
        out
    }
}

impl Default for Tuner {
    fn default() -> Self {
        Self::new()
    }
}

fn gpu_rows(adapters: &HashMap<u64, super::gpu::AdapterUse>, pair: Option<&[GpuAdapter; 2]>, only: Option<&str>) -> Vec<GpuLoad> {
    let pct = |luid: u64| adapters.get(&luid).map_or(0.0, |a| a.pct);
    match (pair, only) {
        (Some(pair), _) => pair.iter().map(|a| GpuLoad { name: a.name.clone(), kind: Some(a.kind), pct: pct(a.luid) }).collect(),
        (None, Some(name)) => vec![GpuLoad { name: name.to_owned(), kind: None, pct: adapters.values().map(|a| a.pct).fold(0.0, f64::max) }],
        (None, None) => Vec::new(),
    }
}

fn only_adapter() -> Option<&'static str> {
    static ONLY: OnceLock<Option<String>> = OnceLock::new();
    ONLY.get_or_init(|| super::gpu::adapter().map(|a| a.0)).as_deref()
}

fn gpu_of(usage: &super::gpu::Usage, pid: u32, pair: Option<&[GpuAdapter; 2]>) -> BTreeMap<String, f64> {
    let Some(adapters) = usage.adapters.as_ref() else { return BTreeMap::new() };
    match pair {
        Some(pair) => pair.iter().filter_map(|a| Some((a.name.clone(), *adapters.get(&a.luid)?.by_pid.get(&pid)?))).collect(),
        None => only_adapter().zip(adapters.values().filter_map(|a| a.by_pid.get(&pid).copied()).reduce(f64::max)).map(|(name, pct)| (name.to_owned(), pct)).into_iter().collect(),
    }
}

/// CPU and memory from the shared caches; each graphics card only while the Tuner runs, from the one shared GPU query.
pub fn load(metrics: &super::metrics::Sampler, gpus: bool) -> Load {
    let system = metrics.system();
    let gpus = match gpus {
        false => Vec::new(),
        true => {
            let usage = metrics.gpu_fresh(LOAD_GPU_AGE);
            let pair = super::gpu::pair();
            let only = pair.is_none().then(only_adapter).flatten();
            usage.adapters.as_ref().map(|a| gpu_rows(a, pair, only)).unwrap_or_default()
        }
    };
    Load {
        cpu_pct: system.and_then(|u| u.cpu_pct),
        ram_pct: system.filter(|u| u.mem_total_mb > 0.0).map(|u| u.mem_used_mb / u.mem_total_mb * 100.0),
        gpus,
    }
}

/// The reason a client shows no FPS, when frame timing runs; None when it is off or still starting.
pub fn client_why(pid: u32, hung: bool, loads: bool, in_game_at: Option<i64>, now_ms: i64) -> Option<FrameWhy> {
    match super::frames::status() {
        FrameTiming::Idle => None,
        FrameTiming::NeedsAccess | FrameTiming::SignOut => Some(FrameWhy::NoAccess),
        FrameTiming::Failed => Some(FrameWhy::Off),
        FrameTiming::On => Some(main_why(true, pid, hung, loads, in_game_at, now_ms).0),
    }
}

fn main_why(timing: bool, pid: u32, hung: bool, loads: bool, in_game_at: Option<i64>, now_ms: i64) -> (FrameWhy, bool) {
    if hung || super::process::hung(pid) {
        return (FrameWhy::Hung, false);
    }
    if loads {
        return (FrameWhy::Loading, false);
    }
    if super::process::main_window(pid).is_some_and(|(_, iconic)| iconic) {
        return (FrameWhy::Minimized, false);
    }
    if !timing {
        return (FrameWhy::Off, false);
    }
    match super::frames::status() {
        FrameTiming::On if super::frames::ever_presented(pid) => (FrameWhy::Ok, true),
        FrameTiming::On if in_game_at.is_some_and(|t| now_ms - t >= NO_DXGI_MS) => (FrameWhy::NoDxgi, false),
        FrameTiming::On => (FrameWhy::Ok, false),
        FrameTiming::NeedsAccess | FrameTiming::SignOut => (FrameWhy::NoAccess, false),
        FrameTiming::Idle | FrameTiming::Failed => (FrameWhy::Off, false),
    }
}

#[cfg(windows)]
fn on_battery() -> Option<bool> {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut p = SYSTEM_POWER_STATUS::default();
    // SAFETY: writes one local struct.
    unsafe { GetSystemPowerStatus(&mut p) }.ok()?;
    match p.ACLineStatus {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

#[cfg(not(windows))]
fn on_battery() -> Option<bool> {
    let dir = std::path::Path::new("/sys/class/power_supply");
    let entries = std::fs::read_dir(dir).ok()?;
    let entries: Vec<_> = entries.flatten().map(|e| (e.file_name().to_string_lossy().to_ascii_uppercase(), e.path())).collect();
    for (name, path) in &entries {
        if name.starts_with("AC") || name.starts_with("ADP") || name == "ACAD" {
            let online = std::fs::read_to_string(path.join("online")).ok()?;
            return match online.trim() {
                "1" => Some(false),
                "0" => Some(true),
                _ => None,
            };
        }
    }
    for (name, path) in &entries {
        if !name.starts_with("BAT") {
            continue;
        }
        if let Ok(status) = std::fs::read_to_string(path.join("status")) {
            match status.trim() {
                "Discharging" => return Some(true),
                "Charging" | "Full" | "Not charging" => return Some(false),
                _ => {}
            }
        }
        return None;
    }
    Some(false)
}

/// What one tick moved: `view` when the Home view should refresh, `costs` when the learned per-alt costs changed, `alerts` to send to Discord and the phone.
#[derive(Clone, Debug, Default)]
pub struct Ticked {
    pub view: bool,
    pub costs: bool,
    pub alerts: Vec<crate::discord::Event>,
}

type Readings = HashMap<String, (Option<f64>, super::metrics::Reading)>;

struct RoomAt<'a> {
    model: Option<&'a Model>,
    power: Power,
    readings: &'a Readings,
    alts: &'a [AltIn],
    main: Option<&'a str>,
    main_account: Option<i64>,
    threads: u32,
    at_ms: i64,
}

fn room_now(s: &crate::App, r: &RoomAt, next: &BucketKey) -> Option<Room> {
    let to_cores = |pct: f64| pct * f64::from(r.threads) / 100.0;
    let free: Vec<&AltIn> = r.alts.iter().filter(|a| a.exempt.is_none()).collect();
    let live_cost = || {
        let commit_mb = median(free.iter().filter_map(|a| r.readings.get(&a.id)).map(|x| x.1.private as f64 / MB).collect())?;
        let cores = median(free.iter().filter_map(|a| a.cpu_pct).map(to_cores).collect())?;
        Some(Cost { cores, commit_mb, gpu: BTreeMap::new(), n: 0, confidence: Confidence::Estimated })
    };
    let guess = || {
        let (commit_mb, cores) = crate::performance::guess_per_client(next.fps.cap());
        Cost { cores, commit_mb, gpu: BTreeMap::new(), n: 0, confidence: Confidence::Estimated }
    };
    let cost = r.model.and_then(|m| m.nearest(r.power, next, r.at_ms)).or_else(live_cost).unwrap_or_else(guess);
    room_with(s, r, next, &cost)
}

fn room_with(s: &crate::App, r: &RoomAt, next: &BucketKey, cost: &Cost) -> Option<Room> {
    let (model, power, readings, alts, main, main_account, threads, at_ms) = (r.model, r.power, r.readings, r.alts, r.main, r.main_account, r.threads, r.at_ms);
    let to_cores = |pct: f64| pct * f64::from(threads) / 100.0;
    let free = alts.iter().filter(|a| a.exempt.is_none()).count();
    let system = s.metrics.system()?;
    let p = super::metrics::pressure()?;
    let lane = super::gpu::pair().and_then(|p| p.iter().find(|a| a.kind == next.lane));
    let gpu_cost = match lane {
        Some(a) => cost.gpu.get(&a.name).copied(),
        None => cost.gpu.values().copied().reduce(f64::max),
    };
    let gpu_used = gpu_cost.and_then(|_| {
        let usage = s.metrics.gpu_fresh(ROOM_GPU_AGE);
        let adapters = usage.adapters.as_ref()?;
        match lane {
            Some(a) => adapters.get(&a.luid).map(|u| u.pct),
            None => adapters.values().map(|u| u.pct).reduce(f64::max),
        }
    });
    let clients: f64 = readings.values().filter_map(|r| r.0).sum();
    let room = costs::RoomIn {
        threads,
        other_cores: system.cpu_pct.map_or(0.0, |c| to_cores((c - clients).max(0.0))),
        main_cores: main.and_then(|id| readings.get(id)).and_then(|r| r.0).map_or(0.0, to_cores),
        alt_cores: alts.iter().filter_map(|a| a.cpu_pct).map(to_cores).sum(),
        commit_mb: p.commit_mb as f64,
        limit_mb: p.limit_mb as f64,
        avail_mb: p.avail_mb as f64,
        gpu_used,
        gpu_cost,
        smooth_most: model.and_then(|m| m.smooth_limit(power, main_account, at_ms)),
        n: free as u32,
    };
    costs::room(&room, cost)
}

fn suggest(s: &crate::App, v: &Settings, r: &RoomAt, seen: &[super::tracker::Seen], next: &BucketKey, room: Room) -> Option<TunerSuggestion> {
    let model = r.model?;
    let alts: Vec<&super::tracker::Seen> = seen.iter().filter(|c| Some(c.account_id) != r.main_account).collect();
    let places: Vec<i64> = alts.iter().filter_map(|c| c.place_id).collect();
    let &place_id = places.iter().max_by_key(|&&p| (places.iter().filter(|&&q| q == p).count(), p))?;
    let playing: Vec<&super::tracker::Seen> = alts.into_iter().filter(|c| c.place_id == Some(place_id)).collect();
    let universe_id = crate::launcher::known_universe(place_id).or_else(|| playing.iter().find_map(|c| c.universe_id));
    if universe_id.is_some_and(|u| model.launch.contains_key(&u)) || model.launch.values().any(|p| p.place_id == Some(place_id)) {
        return None;
    }
    let rules = s.db.game_rules().inspect_err(|e| log::debug!("tuner: could not read game rules: {e}")).ok()?;
    let rule = universe_id.and_then(|u| rules.get(&u)).map(|g| &g.profile);
    let tunable: Vec<(&super::tracker::Seen, Gpu)> = playing
        .into_iter()
        .filter_map(|c| {
            let account = s.db.effective(c.account_id).inspect_err(|e| log::debug!("tuner: could not read account {}: {e}", c.account_id)).ok()?;
            (!account.full_quality).then(|| (c, crate::performance::layered(v, rule, account.profile.as_ref()).gpu))
        })
        .collect();
    let &(first, gpu) = tunable.first()?;
    let free_fps = tunable.iter().any(|(c, _)| matches!(c.fps_source, FpsSource::Roblox | FpsSource::Tuner));
    let pair = super::gpu::pair().is_some();
    let free_lane = pair && tunable.iter().any(|&(_, g)| g == Gpu::Auto);
    let now = BucketKey {
        fps: if free_fps { FpsBucket::Free } else { FpsBucket::of(first.fps_in_force.map(u32::from)) },
        lane: if pair && !free_lane { gpu } else { Gpu::Auto },
        window: next.window,
    };
    let more = |k: &BucketKey, c: &Cost| room_with(s, r, k, c).map(|x| x.more);
    let l = model.lighter(r.power, &now, free_fps, free_lane, room.limit, room.more, more, r.at_ms)?;
    let pick = TunerPick { fps_cap: (l.key.fps != now.fps).then(|| l.key.fps.cap()).flatten(), gpu: (l.key.lane != now.lane).then_some(l.key.lane) };
    let id = format!("{place_id}/{}", l.key.id());
    (pick != TunerPick::default() && !model.hidden(&id, r.at_ms)).then(|| TunerSuggestion { id, place_id, universe_id, pick, limit: room.limit, saving_pct: (l.saving * 100.0).max(0.0), more: l.more })
}

/// Runs one Tuner step from the tick, before `plan_now`, publishes the levels and learns what the alts cost.
pub fn tick(s: &crate::App, v: &Settings, tick: u64) -> Ticked {
    let now = Instant::now();
    let at_ms = crate::commands::now_ms();
    let stale = STALE.swap(false, Ordering::AcqRel);
    let mode = v.tuner.mode;
    let main_account = match mode {
        TunerMode::Off => None,
        _ => s.db.main_account().unwrap_or_else(|e| {
            log::debug!("tuner: could not read the main account: {e}");
            None
        }),
    };
    let seen = if mode == TunerMode::Off { Vec::new() } else { s.tracker.seen(at_ms) };
    let main = seen.iter().filter(|c| Some(c.account_id) == main_account).min_by_key(|c| c.held);
    let threads = crate::commands::cores();
    let (state, presenting) = match (main_account, main) {
        (None, _) => (MainState::NoMain, false),
        (Some(_), None) => (MainState::NotRunning, false),
        (_, Some(m)) if m.held => (MainState::Held, false),
        (_, Some(m)) => {
            let (why, presenting) = main_why(v.frame_timing, m.pid, m.hung, m.loads, m.in_game_at, at_ms);
            (MainState::Running(why), presenting)
        }
    };
    let main = main.filter(|_| matches!(state, MainState::Running(_)));
    let (fast, ramping) = {
        let core = lock(&s.tuner.core);
        (core.phase == TunerPhase::Protecting || core.asked || core.run.is_some() || core.ramp.is_some(), core.ramp.is_some())
    };
    let full_quality = if seen.is_empty() { Vec::new() } else { super::limits::played(s) };
    let front = super::process::foreground_pid();
    let uncapped = s.limiter.uncapped();
    let mut live_guard = lock(&s.tuner.live);
    let live = &mut *live_guard;
    let read_cpu = !seen.is_empty() && live.cpu_at.is_none_or(|t| now.saturating_duration_since(t) >= if fast { CPU_FAST } else { CPU_SLOW });
    if read_cpu {
        live.cpu_at = Some(now);
    }
    let readings: Readings = match read_cpu {
        false => HashMap::new(),
        true => seen
            .iter()
            .filter_map(|c| {
                let r = super::metrics::read(c.pid, c.t0)?;
                let prev = live.cpu.insert(c.id.clone(), (c.t0, now, r.cpu)).filter(|p| p.0 == c.t0);
                let pct = prev.and_then(|p| {
                    let secs = now.saturating_duration_since(p.1).as_secs_f64();
                    (secs > 0.0).then(|| (r.cpu.saturating_sub(p.2) as f64 / 1e7 / secs / f64::from(threads) * 100.0).min(100.0))
                });
                Some((c.id.clone(), (pct, r)))
            })
            .collect(),
    };
    let alts: Vec<AltIn> = seen
        .iter()
        .filter(|c| Some(c.account_id) != main_account)
        .map(|c| AltIn {
            id: c.id.clone(),
            account_id: c.account_id,
            exempt: exempt_of(c.held, full_quality.contains(&c.account_id), c.loads, c.hung, front == Some(c.pid), &c.limits),
            cpu_pct: readings.get(&c.id).and_then(|r| r.0),
            uncapped: uncapped.contains(&c.id),
            ready: c.in_game_at.is_some() && !c.loads,
        })
        .collect();
    let measured_mb: Vec<f64> = alts.iter().filter_map(|a| readings.get(&a.id)).map(|r| r.1.private as f64 / MB).collect();
    if !measured_mb.is_empty() {
        live.alt_mb = Some(crate::performance::client_cost(&measured_mb));
    }
    let per = live.alt_mb.unwrap_or_else(|| crate::performance::client_cost(&[]));
    let ram_full = ramping && super::metrics::pressure().is_some_and(|p| p.commit_mb as f64 > RAMP_COMMIT * p.limit_mb as f64 && (p.avail_mb as f64) < RAMP_AVAIL * per);
    live.cpu.retain(|id, _| seen.iter().any(|c| c.id == *id));
    if !seen.is_empty() && live.battery_at.is_none_or(|t| now.saturating_duration_since(t) >= POWER_EVERY) {
        live.battery_at = Some(now);
        live.battery = on_battery().or(live.battery);
    }
    let version = main.map(|m| {
        if live.version.as_ref().is_none_or(|v| v.0 != m.pid) {
            live.version = Some((m.pid, super::process::exe_path(m.pid).map(|p| p.to_string_lossy().into_owned())));
        }
        live.version.as_ref().and_then(|v| v.1.clone())
    });
    let gpu = main.filter(|_| fast).and_then(|m| {
        let usage = s.metrics.gpu_fresh(if live.gpu_slow { GPU_SLOWER } else { GPU_FAST });
        live.gpu_slow = usage.collect > GPU_COLLECT_SLOW;
        let adapters = usage.adapters.as_ref()?;
        let (_, on) = adapters.iter().filter_map(|(luid, a)| Some((a.by_pid.get(&m.pid).copied()?, (luid, a)))).max_by(|a, b| a.0.total_cmp(&b.0))?;
        let alts = seen.iter().filter_map(|c| Some((c.id.clone(), on.1.by_pid.get(&c.pid).copied()?))).collect();
        Some(GpuIn { main_pct: on.1.pct, alts })
    });
    let system = s.metrics.system().and_then(|u| u.cpu_pct);
    let block = main.filter(|_| presenting && tick.is_multiple_of(2)).and_then(|m| super::frames::block(m.pid, 1, 2));
    let power = Power::of(live.battery);
    let mut store_guard = lock(&s.tuner.store);
    let store = &mut *store_guard;
    store.load(s, threads);
    let hardware = mode != TunerMode::Off && std::mem::take(&mut store.new_hardware);
    let warm = main_account.zip(store.model.as_ref()).and_then(|(m, model)| model.usual(power, m, at_ms)).map(|u| (u.avg_ms, u.tail_ms));
    let input = Input {
        mode,
        aim: v.tuner.aim,
        at_ms,
        main_account,
        main: state,
        alts,
        block,
        cpu_pct: system,
        alt_loading: seen.iter().any(|c| Some(c.account_id) != main_account && c.loads && !c.held),
        battery: live.battery,
        fps_cap: main.and_then(|m| m.fps_in_force),
        version: version.flatten(),
        log_event: main.is_some_and(|m| at_ms - m.log_at < LOG_NEAR_MS),
        stale,
        gpu,
        threads,
        warm,
        ram_full,
    };
    let mut core = lock(&s.tuner.core);
    if hardware {
        core.at_ms = at_ms;
        let d = TunerDecision { relearn: Some(Relearn::Hardware), ..core.decision(DecisionKind::Learned) };
        core.info(d);
    }
    let step_of = |c: &TunerCore| (c.run.as_ref().map(|r| r.phase), c.ramp_mark());
    let (was_phase, was_cpu_only, was_step, was_ramping) = (core.phase, core.cpu_only, step_of(&core), core.ramp.is_some());
    let usual_before = core.usual;
    let decisions = core.step(&input, now);
    let low_ms = core.blocks.iter().rev().take(2).map(Judged::tail).reduce(f64::max);
    let choppy = live.choppy.step(core.held_all(now), gave_up(was_ramping, &decisions), now).zip(low_ms).zip(core.usual.or(usual_before));
    let levels = core.levels();
    let level_sum: u16 = levels.values().map(|l| u16::from(l.level)).sum();
    let freeze = core.freeze_until();
    let usual = core.usual_now();
    let checking = core.run.is_some();
    let measuring = checking || core.ramp.is_some();
    let ramp_quiet = core.ramp_quiet();
    let observing = !measuring && matches!(core.phase, TunerPhase::Steady | TunerPhase::Protecting | TunerPhase::Easing | TunerPhase::NotAlts);
    let mut changed = !decisions.is_empty() || was_phase != core.phase || was_cpu_only != core.cpu_only || was_step != step_of(&core);
    drop(core);
    lease_freeze(freeze);
    if live.power != Some(power) {
        live.steady.clear();
        live.power = Some(power);
    }
    let mut costs_moved = false;
    let pair = super::gpu::pair();
    if let Some(model) = store.model.as_mut() {
        for (d, limit) in decisions.iter().filter_map(|d| Some((d, d.ramp?.limit()?))) {
            if let Some(main_account) = main_account {
                model.keep_ramp(power, costs::SavedRamp { n: u32::from(d.n), limit, main_account, at: d.at_ms });
                (store.dirty, store.saved) = (true, None);
            }
        }
        if let (Some(m), Some((avg_ms, tail_ms))) = (main_account, usual)
            && model.usual(power, m, at_ms).is_none_or(|u| (u.avg_ms, u.tail_ms) != (avg_ms, tail_ms))
        {
            model.keep_usual(power, costs::SavedUsual { avg_ms, tail_ms, main_account: m, at: at_ms });
            store.dirty = true;
        }
        if observing {
            let n = input.alts.iter().filter(|a| a.exempt.is_none()).count() as u32;
            let minutes = live.observed.map_or(0.0, |t| now.saturating_duration_since(t).min(TICK_GAP).as_secs_f64() / 60.0);
            model.observe(power, n, minutes, decisions.iter().any(|d| d.kind == DecisionKind::Squeeze));
            store.dirty = true;
        }
        let steady = read_cpu && !input.alts.is_empty() && !checking && !seen.iter().any(|c| c.loads) && (ramp_quiet || !s.bulk.any_busy()) && s.metrics.own().cpu_pct.is_some_and(|c| c < OWN_QUIET_PCT);
        let mut usage = None;
        for c in seen.iter().filter(|_| read_cpu).filter(|c| Some(c.account_id) != main_account) {
            let Some((_, r)) = readings.get(&c.id) else { continue };
            let eligible = input.alts.iter().any(|a| a.id == c.id && a.exempt.is_none());
            let key = (steady && eligible).then(|| costs::lane(c.gpu, c.gpu_adapter.as_deref(), pair)).flatten().map(|lane| BucketKey {
                fps: FpsBucket::of(c.fps_in_force.map(u32::from)),
                lane,
                window: Window::of(super::process::main_window(c.pid).is_some_and(|(_, iconic)| iconic), c.micro),
            });
            let level = levels.get(&c.id).map_or(0, |l| l.level);
            if let Some(cores) = live.steady.feed(&c.id, c.t0, r.cpu, key, level, now)
                && let Some(key) = key
            {
                let usage = usage.get_or_insert_with(|| s.metrics.gpu_fresh(LOAD_GPU_AGE));
                model.add(power, &key, Sample { cores, commit_mb: r.private as f64 / MB, gpu: gpu_of(usage, c.pid, pair), at: at_ms });
                (store.dirty, costs_moved) = (true, true);
            }
        }
    }
    live.steady.keep(|id| seen.iter().any(|c| c.id == id));
    live.observed = observing.then_some(now);
    let next = BucketKey { fps: FpsBucket::of(Some(v.fps_cap)), lane: if pair.is_some() { v.gpu } else { Gpu::Auto }, window: Window::of(v.minimize_on_launch, v.tiny_on_launch) };
    let at = RoomAt { model: store.model.as_ref(), power, readings: &readings, alts: &input.alts, main: main.map(|m| m.id.as_str()), main_account, threads, at_ms };
    if seen.is_empty() {
        changed |= live.suggestion.take().is_some();
        if live.room_at.is_none_or(|t| now.saturating_duration_since(t) >= CPU_SLOW) {
            live.room_at = Some(now);
            let room = room_now(s, &at, &next);
            changed |= room != live.room;
            live.room = room;
        }
    } else if read_cpu && !measuring && readings.values().all(|r| r.0.is_some()) {
        let room = room_now(s, &at, &next);
        let suggestion = room.and_then(|room| suggest(s, v, &at, &seen, &next, room));
        changed |= room != live.room || suggestion != live.suggestion;
        if let Some(g) = suggestion.as_ref().filter(|g| live.suggested.as_ref() != Some(&g.id)) {
            live.suggested = Some(g.id.clone());
            let mut core = lock(&s.tuner.core);
            core.at_ms = at_ms;
            let d = TunerDecision { would: false, pick: Some(g.pick), ..core.decision(DecisionKind::Suggested) };
            core.info(d);
        }
        live.room = room;
        live.suggestion = suggestion;
    }
    if store.dirty && store.saved.is_none_or(|t| now.saturating_duration_since(t) >= SAVE_EVERY) {
        store.save(s, now);
    }
    let published = {
        let mut l = lock(&s.tuner.levels);
        let moved = **l != levels;
        if moved {
            *l = Arc::new(levels);
        }
        moved
    };
    let same_main = live.main.as_ref().map(|l| l.instance_id.as_str()) == main.map(|m| m.id.as_str());
    live.main = main.map(|m| MainLive {
        instance_id: m.id.clone(),
        pid: m.pid,
        cap: m.fps_in_force,
        source: m.fps_source,
        why: match state {
            MainState::Running(why) => why,
            _ => FrameWhy::Off,
        },
    });
    if !same_main {
        live.history.clear();
    }
    if let Some(m) = main {
        let b = presenting.then(|| super::frames::block(m.pid, 1, 1)).flatten().unwrap_or_default();
        live.history.push_back(FrameSecond { at: at_ms, frames: b.frames, avg_ms: b.avg_ms, p99_ms: b.tail_ms, max_ms: b.max_ms, cpu_pct: system, level_sum });
        while live.history.len() > HISTORY {
            live.history.pop_front();
        }
    }
    drop(store_guard);
    drop(live_guard);
    let mut alerts: Vec<crate::discord::Event> = decisions
        .iter()
        .filter_map(|d| d.ramp.filter(|&end| d.kind == DecisionKind::RampDone && end != RampEnd::Stopped).map(|end| crate::discord::Event::TunerDone { n: d.n, end }))
        .collect();
    if let Some(((cause, low_ms), u)) = choppy
        && let Some(name) = main_account.and_then(|m| crate::discord::named_in(s, m))
    {
        alerts.push(crate::discord::Event::MainChoppy { name, low: (1000.0 / low_ms).round() as u32, usual: (1000.0 / u.tail).round() as u32, cause });
    }
    for d in &decisions {
        log::info!("tuner: {:?}{} (instance {:?}, level {} -> {}, {} alts)", d.kind, if d.would { " (would)" } else { "" }, d.instance_id, d.from, d.to, d.n);
        keep(&s.db, d);
    }
    Ticked { view: changed || published, costs: costs_moved, alerts }
}

fn tag<T: Serialize>(v: T) -> String {
    serde_json::to_value(v).ok().and_then(|k| k.as_str().map(str::to_owned)).unwrap_or_default()
}

/// The Activity detail of a decision that goes there: `ramp:<end>:<n>` for Find my limit's result, `pick:<fps cap>:<lane>` (either may be empty) for a pick put to use.
pub fn activity_detail(d: &TunerDecision) -> Option<String> {
    match d.kind {
        DecisionKind::RampDone => Some(format!("ramp:{}:{}", d.ramp.map(tag).unwrap_or_default(), d.n)),
        DecisionKind::Applied => {
            let p = d.pick.unwrap_or_default();
            Some(format!("pick:{}:{}", p.fps_cap.map(|c| c.to_string()).unwrap_or_default(), p.gpu.map(tag).unwrap_or_default()))
        }
        _ => None,
    }
}

/// Persists a decision that marks an episode in the 'tuner' stream, and the ones Activity shows there too.
pub fn keep(db: &crate::storage::Db, d: &TunerDecision) {
    if !d.kind.kept() {
        return;
    }
    match serde_json::to_string(d) {
        Ok(json) => {
            if let Err(e) = db.add_tuner_event(&tag(d.kind), &json, d.at_ms) {
                log::warn!("tuner: could not keep a decision: {e}");
            }
        }
        Err(e) => log::warn!("tuner: could not write a decision: {e}"),
    }
    if let Some(detail) = activity_detail(d) {
        let e = crate::storage::NewEvent { at: d.at_ms, account_id: d.account_id, instance_id: d.instance_id.as_deref(), kind: crate::model::ActivityKind::Tuned, detail: Some(&detail) };
        if let Err(e) = db.add_event(&e) {
            log::warn!("tuner: could not add to Activity: {e}");
        }
    }
}

/// Proof that a launch is Find my limit's own step: it does not spoil the run, and it carries the knobs the step asks for.
pub struct RampLaunch {
    pick: Option<TunerPick>,
}

impl RampLaunch {
    pub fn pick(&self) -> Option<TunerPick> {
        self.pick
    }
}

fn applied(asked: Option<TunerPick>, info: &crate::model::LaunchInfo) -> TunerPick {
    let asked = asked.unwrap_or_default();
    TunerPick { fps_cap: info.fps_in_force.filter(|_| info.fps_source == FpsSource::Tuner), gpu: asked.gpu.filter(|g| info.gpu == Some(*g)) }
}

fn ramp_target(s: &crate::App, plan: &RampPlan) -> crate::error::Result<(crate::model::LaunchTarget, bool)> {
    use crate::error::AppError;
    use crate::model::{InstanceState, LaunchTarget};
    let main_account = s.db.main_account()?.ok_or_else(|| AppError::Invalid(tr!("Mark a MAIN first.")))?;
    let streamer = s.db.settings().is_ok_and(|v| v.streamer_mode);
    if plan.account_ids.contains(&main_account) {
        let name = crate::launcher::bulk::shown_name(&s.db.effective(main_account)?, streamer);
        return Err(AppError::Invalid(tr!("{name} is your MAIN. Find my limit only launches alts.", name = name)));
    }
    crate::launcher::bulk::check_accounts(s, &plan.account_ids, streamer)?;
    if !s.multi.is_active() {
        if !s.db.settings()?.multi_instance {
            return Err(AppError::Invalid(tr!("Turn on multi-instance to launch several accounts.")));
        }
        s.multi.enable()?;
    }
    let main = s.tracker.list().into_iter().find(|i| i.account_id == main_account && i.state == InstanceState::InGame);
    let target = match (main.as_ref().and_then(|m| m.place_id), main.and_then(|m| m.job_id), plan.target) {
        (None, _, _) => return Err(AppError::Invalid(tr!("Start MAIN and let it reach a game first."))),
        (Some(place_id), Some(job_id), RampTarget::Server) => LaunchTarget::Server { place_id, job_id },
        (Some(_), None, RampTarget::Server) => return Err(AppError::Invalid(tr!("MAIN's server isn't known yet. Pick MAIN's game instead."))),
        (Some(place_id), _, RampTarget::Game) => LaunchTarget::Place { place_id, launch_data: None },
    };
    let lanes = plan.alternate && super::gpu::pair().is_some() && crate::launcher::client::find().is_ok_and(|exe| !crate::launcher::client::managed_by_bootstrapper(&exe));
    Ok((target, lanes))
}

/// Runs Find my limit to its end. `started` answers once the run is under way or refused; user launches and benchmarks are refused for the whole run.
pub async fn ramp(app: tauri::AppHandle, plan: RampPlan, started: tokio::sync::oneshot::Sender<crate::error::Result<()>>) {
    use tauri::{Emitter, Manager};
    let s = app.state::<crate::App>();
    let measuring = match s.bulk.begin_measuring() {
        Ok(m) => m,
        Err(e) => {
            let _ = started.send(Err(e));
            return;
        }
    };
    let begun = ramp_target(&s, &plan).and_then(|(target, lanes)| s.tuner.ask_ramp(&plan, lanes).map(|_| target).map_err(crate::error::AppError::Invalid));
    let target = match begun {
        Ok(t) => t,
        Err(e) => {
            let _ = started.send(Err(e));
            return;
        }
    };
    let _ = started.send(Ok(()));
    let _ = app.emit("tuner://changed", ());
    log::info!("tuner: Find my limit started with {} account(s)", plan.account_ids.len());
    loop {
        match s.tuner.ramp_want() {
            RampWant::Wait => {
                if lock(&LAST_TICK).is_some_and(|t| t.elapsed() > STALE_AFTER) {
                    s.tuner.ramp_stalled();
                }
                tokio::time::sleep(RAMP_POLL).await;
            }
            RampWant::Launch(account_id, pick) => {
                let got = match crate::commands::no_room(&s, account_id) {
                    Some(_) => Err(RampEnd::Ram),
                    None => crate::commands::launch_tracked(&app, &s, account_id, target.clone(), None, None, true, Some(&RampLaunch { pick }))
                        .await
                        .map(|(info, i)| (i.id, applied(pick, &info)))
                        .map_err(|e| {
                            log::info!("tuner: Find my limit could not launch account {account_id}: {e}");
                            RampEnd::Refused
                        }),
                };
                s.tuner.ramp_launched(got);
                let _ = app.emit("tuner://changed", ());
            }
            RampWant::Close(id) => {
                if s.tracker.get(&id).is_some_and(|i| i.held || Some(i.pid) == super::process::foreground_pid()) {
                    log::info!("tuner: kept {id} open past the limit: it is held or in front");
                } else if let Err(e) = crate::commands::close_timed(&app, &id, |name| tr!("{name} was closed: it took this PC over its limit.", name = name), "tuner").await {
                    log::warn!("tuner: could not close the alt that went over the limit: {e}");
                }
            }
            RampWant::Done => break,
        }
    }
    drop(measuring);
    let _ = app.emit("tuner://changed", ());
}

struct Leased {
    id: String,
    pid: u32,
    t0: u64,
    job: Job,
    base: Option<u8>,
}

struct Lease {
    jobs: Vec<Leased>,
    freeze_until: Option<Instant>,
}

static LEASE: Mutex<Lease> = Mutex::new(Lease { jobs: Vec::new(), freeze_until: None });
static TOUCHED: Mutex<Vec<(String, Option<u8>)>> = Mutex::new(Vec::new());
static LAST_TICK: Mutex<Option<Instant>> = Mutex::new(None);
static STALE: AtomicBool = AtomicBool::new(false);

fn lease_freeze(until: Option<Instant>) {
    lock(&LEASE).freeze_until = until;
}

pub fn stamp() {
    *lock(&LAST_TICK) = Some(Instant::now());
}

/// Registers the alts whose CPU cap the Tuner changed, each with the cap it would have without the Tuner (`base`).
pub fn lease_set(list: Vec<(String, u32, u64, Option<u8>)>, dup: impl Fn(&str) -> Option<Job>) {
    lock(&LAST_TICK).get_or_insert_with(Instant::now);
    let mut lease = lock(&LEASE);
    lease.jobs.retain(|j| list.iter().any(|(id, pid, t0, base)| (&j.id, j.pid, j.t0, j.base) == (id, *pid, *t0, *base)));
    for (id, pid, t0, base) in list {
        if lease.jobs.iter().any(|j| j.id == id) {
            continue;
        }
        match dup(&id) {
            Some(job) => lease.jobs.push(Leased { id, pid, t0, job, base }),
            None => log::debug!("tuner lease: no job to keep for instance {id}"),
        }
    }
}

fn due(now: Instant, last_tick: Option<Instant>, freeze_until: Option<Instant>, any: bool) -> bool {
    any && (last_tick.is_some_and(|t| now.saturating_duration_since(t) > STALE_AFTER) || freeze_until.is_some_and(|f| now >= f))
}

/// Puts every alt the Tuner capped back on its base cap. Safe to call from any thread, even with the Limiter stuck.
pub fn lease_release() {
    let restored = restore_leased();
    if restored.is_empty() {
        return;
    }
    lock(&TOUCHED).extend(restored);
    STALE.store(true, Ordering::Release);
    log::warn!("tuner lease: the Tuner's caps were taken back to their base");
}

pub(crate) fn restore_leased() -> Vec<(String, Option<u8>)> {
    let jobs = {
        let mut lease = lock(&LEASE);
        lease.freeze_until = None;
        std::mem::take(&mut lease.jobs)
    };
    jobs.into_iter()
        .map(|j| {
            if let Err(e) = super::limits::set_cap(&j.job, j.base) {
                log::warn!("tuner lease: instance {} kept its Tuner cap: {e}", j.id);
            }
            (j.id, j.base)
        })
        .collect()
}

pub fn take_touched() -> Vec<(String, Option<u8>)> {
    std::mem::take(&mut *lock(&TOUCHED))
}

pub fn spawn_lease() {
    let started = std::thread::Builder::new().name("tuner-lease".into()).spawn(|| {
        loop {
            let freeze = lock(&LEASE).freeze_until;
            let wait = freeze.map_or(Duration::from_secs(1), |f| f.saturating_duration_since(Instant::now()).min(Duration::from_secs(1)));
            std::thread::sleep(wait.max(Duration::from_millis(50)));
            let last = *lock(&LAST_TICK);
            let go = {
                let lease = lock(&LEASE);
                due(Instant::now(), last, lease.freeze_until, !lease.jobs.is_empty())
            };
            if go {
                lease_release();
            }
        }
    });
    if let Err(e) = started {
        log::error!("tuner lease: could not start its thread: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALTS: [&str; 3] = ["a", "b", "c"];

    fn block(frames: u32, avg_ms: f64, tail_ms: f64, hitches: u32) -> Block {
        Block { frames, avg_ms, tail_ms, max_ms: tail_ms + 2.0, hitches }
    }

    fn smooth() -> Block {
        block(120, 16.7, 20.0, 0)
    }

    fn bad() -> Block {
        block(90, 22.2, 40.0, 0)
    }

    struct Sim {
        core: TunerCore,
        t0: Instant,
        s: u64,
        inp: Input,
    }

    impl Sim {
        fn new(mode: TunerMode, alts: &[(&str, f64)]) -> Sim {
            let alts = alts.iter().enumerate().map(|(i, (id, pre))| AltIn { id: (*id).into(), account_id: i as i64 + 10, exempt: None, cpu_pct: Some(*pre), uncapped: false, ready: true }).collect();
            let inp = Input {
                mode,
                aim: TunerAim::Balanced,
                at_ms: 0,
                main_account: Some(1),
                main: MainState::Running(FrameWhy::Ok),
                alts,
                block: None,
                cpu_pct: Some(50.0),
                alt_loading: false,
                battery: Some(false),
                fps_cap: None,
                version: Some("v1".into()),
                log_event: false,
                stale: false,
                gpu: None,
                threads: 16,
                warm: None,
                ram_full: false,
            };
            Sim { core: TunerCore::new(), t0: Instant::now(), s: 0, inp }
        }

        fn auto() -> Sim {
            Sim::new(TunerMode::Auto, &[("a", 10.0), ("b", 20.0), ("c", 5.0)])
        }

        fn now(&self) -> Instant {
            self.t0 + Duration::from_secs(self.s)
        }

        fn tick(&mut self, b: Option<Block>) -> Vec<TunerDecision> {
            self.s += 1;
            self.inp.at_ms = self.s as i64 * 1000;
            self.inp.block = b.filter(|_| self.s.is_multiple_of(2));
            let now = self.now();
            self.core.step(&self.inp, now)
        }

        fn run(&mut self, secs: u64, b: Block) -> Vec<TunerDecision> {
            (0..secs).flat_map(|_| self.tick(Some(b))).collect()
        }

        fn learned(&mut self) {
            let d = self.run(24, smooth());
            assert!(d.iter().any(|d| d.kind == DecisionKind::Learned), "learned in 20 s");
            assert_eq!(self.core.phase, TunerPhase::Steady);
        }

        fn levels(&self) -> Vec<u8> {
            ALTS.iter().map(|id| self.core.alts.get(*id).map_or(0, |a| a.level)).collect()
        }
    }

    fn kinds(d: &[TunerDecision]) -> Vec<DecisionKind> {
        d.iter().map(|d| d.kind).collect()
    }

    #[test]
    fn levels_bind_relative_to_what_an_alt_uses() {
        assert_eq!((floor_of(16), floor_of(8), floor_of(64)), (3, 5, 2));
        assert_eq!((cap_at(10.0, 2, 3), cap_at(10.0, 3, 3)), (8, 5));
        assert_eq!(top_of(Some(10.0), 3, false), 3);
        assert_eq!(top_of(Some(3.3), 3, false), 1, "3 % is not under 90 % of 3.3 %: the cap would not bind");
        assert_eq!(top_of(Some(4.0), 3, false), 2, "L3 would be the same 3 % as L2");
        assert_eq!(top_of(Some(40.0), 3, true), 1, "a refused cap stays at eco");
        assert_eq!(top_of(None, 3, false), 1, "unmeasured: eco only");
    }

    #[test]
    fn one_bad_block_or_one_hitch_does_nothing_and_two_of_three_squeeze_every_alt() {
        let mut sim = Sim::auto();
        sim.learned();
        let hitch = Block { max_ms: 120.0, hitches: 1, ..smooth() };
        assert!(sim.run(6, hitch).is_empty(), "a lone hitch moves neither the tail nor the hitch count");
        assert!(sim.run(2, bad()).is_empty());
        assert!(sim.run(2, smooth()).is_empty());
        assert!(sim.run(2, smooth()).is_empty(), "one bad block of three");
        assert_eq!(sim.levels(), [0, 0, 0]);
        sim.run(2, bad());
        let d = sim.run(2, smooth()).into_iter().chain(sim.run(2, bad())).collect::<Vec<_>>();
        assert_eq!(kinds(&d), [DecisionKind::Squeeze]);
        assert_eq!((d[0].n, d[0].to, d[0].cause.map(|c| c.signal)), (3, 2, Some(Signal::Avg)));
        assert_eq!(sim.levels(), [2, 2, 2]);
        assert_eq!(sim.core.phase, TunerPhase::Protecting);
        assert_eq!(sim.core.levels()["a"], Lv { level: 2, cap: Some(8) });
    }

    #[test]
    fn what_an_alt_used_while_loading_never_sets_its_cap() {
        let mut sim = Sim::new(TunerMode::Auto, &[("a", 25.0), ("b", 10.0)]);
        sim.inp.alts[0].exempt = Some(Exempt::Loading);
        sim.learned();
        assert_eq!(sim.core.alts["a"].pre, Some(25.0));
        sim.inp.alts[0].exempt = None;
        sim.inp.alts[0].cpu_pct = Some(10.0);
        sim.run(2, smooth());
        let d = sim.run(4, bad());
        assert_eq!(kinds(&d), [DecisionKind::Squeeze]);
        assert_eq!(sim.core.levels()["a"], Lv { level: 2, cap: Some(8) }, "8 from 10 %, not 20 from 25 %");
    }

    #[test]
    fn the_effect_check_holds_then_tightens_the_heavier_half_then_all() {
        let mut sim = Sim::auto();
        sim.learned();
        sim.run(4, bad());
        let at = sim.core.check.expect("armed").at;
        let better = block(110, 18.5, 34.0, 0);
        let d = sim.run(12, better);
        assert_eq!(kinds(&d), [DecisionKind::Tighten], "better by 15 % but still bad");
        let e = d[0].effect.unwrap();
        assert!(e.after_s >= 12 && (e.tail_before, e.tail_after) == (40.0, 34.0));
        let used: Vec<_> = sim.core.blocks.iter().filter(|j| j.start >= at + EFFECT_GAP).collect();
        assert!(used.len() >= EFFECT_BLOCKS && used.iter().all(|j| j.start >= at + EFFECT_GAP), "after starts 2 s past the change, 8 s or more");
        assert_eq!(sim.levels(), [3, 3, 2], "the heavier half: b and a");
        let d = sim.run(14, block(115, 18.0, 30.5, 0));
        assert_eq!(kinds(&d), [DecisionKind::Tighten]);
        assert_eq!(sim.levels(), [3, 3, 3], "then all to the top");
        let d = sim.run(14, smooth());
        assert!(d.is_empty() && sim.core.check.is_none(), "smooth again: held");
        assert_eq!(sim.levels(), [3, 3, 3]);
    }

    #[test]
    fn main_still_choppy_with_every_alt_at_its_top_is_what_the_alert_waits_for() {
        let mut sim = Sim::auto();
        sim.learned();
        assert!(!sim.core.held_all(sim.now()));
        sim.run(4, bad());
        assert!(!sim.core.held_all(sim.now()), "room left above L2");
        sim.run(12, block(110, 18.5, 34.0, 0));
        sim.run(14, block(115, 18.0, 30.5, 0));
        assert_eq!(sim.levels(), [3, 3, 3]);
        assert!(sim.core.held_all(sim.now()));
        sim.run(20, smooth());
        assert!(!sim.core.held_all(sim.now()), "calm again");
        let mut watch = Sim::new(TunerMode::Watch, &[("a", 10.0)]);
        watch.learned();
        watch.run(30, bad());
        assert!(!watch.core.held_all(watch.now()), "Watch holds nothing back");
    }

    #[test]
    fn no_gain_is_not_alts_then_l1_eases_back_and_escalation_waits() {
        let mut sim = Sim::auto();
        sim.learned();
        sim.run(4, bad());
        let d = sim.run(14, bad());
        assert!(kinds(&d).contains(&DecisionKind::NotAlts) && kinds(&d).contains(&DecisionKind::Relearned));
        let n = d.iter().find(|d| d.kind == DecisionKind::NotAlts).unwrap();
        assert_eq!((n.context, n.n), (Some(Context::Game), 3));
        assert_eq!(sim.levels(), [1, 1, 1]);
        assert_eq!(sim.core.stack.len(), 3);
        assert_eq!(sim.core.phase, TunerPhase::NotAlts);
        assert!(sim.core.usual.is_none());
        let d = sim.run(90, smooth());
        assert_eq!(kinds(&d).iter().filter(|k| **k == DecisionKind::Ease).count(), 3);
        assert!(kinds(&d).contains(&DecisionKind::Released) && kinds(&d).contains(&DecisionKind::Learned), "relearned");
        assert_eq!(sim.levels(), [0, 0, 0]);
    }

    #[test]
    fn a_dip_inside_the_lockout_does_not_escalate() {
        let mut sim = Sim::auto();
        sim.learned();
        sim.run(4, bad());
        sim.run(14, bad());
        assert!(sim.core.lockout.is_some());
        sim.core.usual = Some(Usual { avg: 16.7, tail: 20.0 });
        let d = sim.run(4, bad());
        assert!(!kinds(&d).contains(&DecisionKind::Squeeze), "locked out");
        assert_eq!(sim.levels(), [1, 1, 1]);
    }

    #[test]
    fn a_dip_while_an_alt_loads_squeezes_without_a_check_or_lockout() {
        let mut sim = Sim::auto();
        sim.learned();
        sim.inp.alt_loading = true;
        let d = sim.run(4, bad());
        assert_eq!(kinds(&d), [DecisionKind::Squeeze]);
        assert_eq!(d[0].context, Some(Context::AltLoading));
        assert!(sim.core.check.is_none());
        let d = sim.run(30, bad());
        assert!(!kinds(&d).contains(&DecisionKind::NotAlts) && sim.core.lockout.is_none());
    }

    #[test]
    fn an_alt_that_starts_loading_cancels_an_armed_check() {
        let mut sim = Sim::auto();
        sim.learned();
        sim.run(4, bad());
        assert!(sim.core.check.is_some());
        sim.inp.alt_loading = true;
        let d = sim.run(14, bad());
        assert!(!kinds(&d).contains(&DecisionKind::NotAlts) && sim.core.lockout.is_none() && sim.core.check.is_none());
    }

    #[test]
    fn a_spike_near_a_log_event_is_ignored_but_a_stalled_or_slow_main_is_still_judged() {
        let mut sim = Sim::auto();
        sim.learned();
        sim.inp.log_event = true;
        assert!(sim.run(6, Block { max_ms: 300.0, ..bad() }).is_empty());
        for b in [block(1, 300.0, 300.0, 0), block(8, 250.0, 260.0, 0)] {
            let mut sim = Sim::auto();
            sim.learned();
            sim.inp.log_event = true;
            assert_eq!(kinds(&sim.run(4, b)), [DecisionKind::Squeeze]);
        }
    }

    #[test]
    fn calm_for_16_s_then_eases_one_step_every_15_s_lightest_last_in_first_out() {
        let mut sim = Sim::auto();
        sim.learned();
        sim.run(4, bad());
        let bad_at = sim.s;
        let mut eases = Vec::new();
        for _ in 0..60 {
            for d in sim.tick(Some(smooth())) {
                if d.kind == DecisionKind::Ease {
                    eases.push((sim.s - bad_at, d.instance_id.unwrap()));
                }
            }
        }
        assert_eq!(eases.iter().map(|e| e.1.as_str()).collect::<Vec<_>>(), ["c", "a", "b"]);
        assert_eq!(eases.iter().map(|e| e.0).collect::<Vec<_>>(), [16, 31, 46]);
        assert_eq!(sim.core.phase, TunerPhase::Steady);
    }

    #[test]
    fn a_relapse_reverts_pins_and_doubles_the_hold_and_flapping_holds_10_min() {
        let mut sim = Sim::auto();
        sim.learned();
        sim.run(4, bad());
        sim.run(18, smooth());
        assert_eq!(sim.levels(), [2, 2, 0], "c eased");
        let d = sim.run(4, bad());
        assert_eq!(kinds(&d), [DecisionKind::Relapse]);
        assert_eq!(sim.levels(), [2, 2, 2]);
        assert_eq!(sim.core.hold, Duration::from_secs(30));
        assert!(sim.core.alts["c"].pinned.is_some());

        let mut sim = Sim::new(TunerMode::Auto, &[("a", 10.0)]);
        sim.learned();
        let mut flaps = 0;
        for _ in 0..3 {
            sim.run(4, bad());
            let d = sim.run(40, smooth());
            assert!(kinds(&d).contains(&DecisionKind::Released));
            flaps += kinds(&d).iter().filter(|k| **k == DecisionKind::Flapping).count();
        }
        assert_eq!((flaps, sim.core.hold), (1, HOLD_MAX));
    }

    #[test]
    fn a_slow_but_presenting_main_is_judged_on_rate_and_a_collapse_is_severe() {
        let mut sim = Sim::auto();
        sim.learned();
        let slow = block(8, 250.0, 260.0, 0);
        let d = sim.run(4, slow);
        assert_eq!(kinds(&d), [DecisionKind::Squeeze]);
        assert_eq!(d[0].cause.map(|c| c.signal), Some(Signal::Rate));
        assert_eq!(sim.levels(), [3, 3, 3], "severe: one level past L2");
        assert_ne!(sim.core.phase, TunerPhase::MainLoading);

        let mut sim = Sim::auto();
        sim.learned();
        sim.run(4, block(1, 0.0, 0.0, 0));
        assert_eq!(sim.levels(), [3, 3, 3], "two stalled blocks");
    }

    #[test]
    fn main_loading_minimized_or_hung_freezes_levels_and_learning() {
        for why in [FrameWhy::Loading, FrameWhy::Minimized, FrameWhy::Hung] {
            let mut sim = Sim::auto();
            sim.learned();
            sim.run(4, bad());
            let levels = sim.levels();
            sim.inp.main = MainState::Running(why);
            let d = sim.run(60, bad());
            assert!(d.is_empty(), "{why:?}");
            assert_eq!(sim.levels(), levels);
            assert!(sim.core.cpu_only.is_none(), "{why:?} is not a reason for CPU-only");
            assert_eq!(sim.core.phase == TunerPhase::MainLoading, why == FrameWhy::Loading);
        }
        let mut sim = Sim::auto();
        sim.learned();
        sim.run(4, bad());
        sim.s += 5;
        assert!(sim.tick(Some(bad())).is_empty(), "a tick gap over 3 s freezes");
    }

    #[test]
    fn cpu_only_after_10_s_without_frames_and_back_after_3_blocks() {
        let mut sim = Sim::auto();
        sim.learned();
        sim.inp.main = MainState::Running(FrameWhy::NoAccess);
        let d = sim.run(9, smooth());
        assert!(d.is_empty());
        let d = sim.run(1, smooth());
        assert_eq!(kinds(&d), [DecisionKind::CpuOnly]);
        assert_eq!(sim.core.cpu_only, Some(FrameWhy::NoAccess));
        sim.inp.cpu_pct = Some(95.0);
        let d = sim.run(6, smooth());
        assert_eq!(kinds(&d), [DecisionKind::Squeeze]);
        assert_eq!(sim.levels(), [2, 2, 2], "no L3 and no check on CPU alone");
        assert!(sim.core.check.is_none());
        sim.inp.cpu_pct = Some(60.0);
        let d = sim.run(16, smooth());
        assert_eq!(kinds(&d), [DecisionKind::Ease], "calm after 15 s under 75 %");
        sim.inp.main = MainState::Running(FrameWhy::Ok);
        let d = sim.run(4, smooth());
        assert!(!kinds(&d).contains(&DecisionKind::FramesBack));
        let d = sim.run(2, smooth());
        assert!(kinds(&d).contains(&DecisionKind::FramesBack));
        assert!(sim.core.cpu_only.is_none());
    }

    #[test]
    fn relearns_on_a_lasting_shift_a_power_change_and_learns_at_a_constant_level() {
        let mut sim = Sim::auto();
        sim.learned();
        sim.inp.alt_loading = true;
        let faster = block(160, 12.5, 15.0, 0);
        let d = sim.run(70, faster);
        assert!(d.iter().any(|d| d.relearn == Some(Relearn::Shift)), "25 % faster for 60 s");

        let mut sim = Sim::auto();
        sim.learned();
        sim.inp.battery = Some(true);
        let d = sim.run(1, smooth());
        assert_eq!(d.iter().map(|d| d.relearn).collect::<Vec<_>>(), [Some(Relearn::Power)]);
        assert!(sim.core.usual.is_none());

        let mut sim = Sim::auto();
        sim.run(2, smooth());
        for a in sim.core.alts.values_mut() {
            a.level = 1;
        }
        sim.core.levels_at = Some(sim.now());
        let d = sim.run(34, smooth());
        assert!(kinds(&d).contains(&DecisionKind::Learned), "usual for the current hold-back");
        assert_eq!(sim.levels(), [1, 1, 1]);
    }

    #[test]
    fn twenty_alts_squeezed_and_severe_spend_one_decision_each() {
        let ids: Vec<String> = (0..20).map(|i| format!("alt{i:02}")).collect();
        let alts: Vec<(&str, f64)> = ids.iter().map(|id| (id.as_str(), 12.0)).collect();
        let mut sim = Sim::new(TunerMode::Auto, &alts);
        sim.learned();
        let d = sim.run(4, block(1, 0.0, 0.0, 0));
        assert_eq!(kinds(&d), [DecisionKind::Squeeze]);
        assert_eq!(d[0].n, 20);
        assert!(sim.core.rate_frozen.is_none() && sim.core.budget.len() == 1);
        for _ in 0..BUDGET {
            let d = sim.core.decision(DecisionKind::Ease);
            sim.core.acted = false;
            sim.core.act_on(d, sim.now());
        }
        assert!(sim.core.rate_frozen.is_some(), "13 in a minute");
        assert_eq!(sim.core.decisions.back().map(|d| d.kind), Some(DecisionKind::RateLimited));
    }

    #[test]
    fn watch_keeps_virtual_levels_publishes_none_and_lets_go_when_calm() {
        let mut sim = Sim::new(TunerMode::Watch, &[("a", 10.0), ("b", 20.0), ("c", 5.0)]);
        sim.learned();
        let d = sim.run(4, block(110, 18.0, 20.0, 4));
        assert_eq!(kinds(&d), [DecisionKind::Squeeze]);
        assert!(d[0].would);
        assert_eq!(sim.levels(), [3, 3, 3], "severe: +1 for everyone");
        assert!(sim.core.levels().is_empty() && sim.core.check.is_none());
        let d = sim.run(20, smooth());
        assert_eq!(kinds(&d), [DecisionKind::Released]);
        assert_eq!(sim.levels(), [0, 0, 0]);
    }

    #[test]
    fn leaving_auto_or_losing_main_clears_every_level() {
        for change in 0..3 {
            let mut sim = Sim::auto();
            sim.learned();
            sim.run(4, bad());
            match change {
                0 => sim.inp.mode = TunerMode::Watch,
                1 => sim.inp.main = MainState::NotRunning,
                _ => sim.inp.main = MainState::Held,
            }
            let d = sim.run(1, smooth());
            assert_eq!(sim.levels(), [0, 0, 0]);
            assert!(sim.core.levels().is_empty());
            assert_eq!(change == 2, kinds(&d) == [DecisionKind::Paused]);
        }
        let mut sim = Sim::auto();
        sim.learned();
        sim.run(4, bad());
        for a in &mut sim.inp.alts {
            a.exempt = Some(Exempt::Foreground);
        }
        sim.run(1, smooth());
        assert_eq!(sim.levels(), [0, 0, 0], "no eligible alt left");
    }

    #[test]
    fn each_exemption_leaves_an_alt_alone() {
        let none = Limits::default();
        assert_eq!(exempt_of(false, false, false, false, false, &none), None);
        assert_eq!(exempt_of(true, false, false, false, false, &none), Some(Exempt::Held));
        assert_eq!(exempt_of(false, false, false, false, true, &none), Some(Exempt::Foreground));
        assert_eq!(exempt_of(false, true, false, false, false, &none), Some(Exempt::FullQuality));
        assert_eq!(exempt_of(false, false, true, false, false, &none), Some(Exempt::Loading));
        assert_eq!(exempt_of(false, false, false, true, false, &none), Some(Exempt::Hung));
        assert_eq!(exempt_of(false, false, false, false, false, &Limits { cpu_cap: Some(50), ..none }), Some(Exempt::Manual));
        assert_eq!(exempt_of(false, false, false, false, false, &Limits { affinity: Some(1), ..none }), Some(Exempt::Manual));

        let mut sim = Sim::auto();
        sim.inp.alts[0].exempt = Some(Exempt::Manual);
        sim.learned();
        sim.run(4, bad());
        assert_eq!(sim.levels(), [0, 2, 2]);
        assert!(!sim.core.levels().contains_key("a"));
    }

    #[test]
    fn reading_the_levels_never_moves_the_tuner() {
        let t = Tuner::new();
        let before = t.levels();
        for _ in 0..3 {
            assert!(Arc::ptr_eq(&before, &t.levels()));
        }
        assert!(!t.pace_hint());
        assert!(lock(&t.core).decisions.is_empty() && lock(&t.core).last_step.is_none());
    }

    #[test]
    fn forgetting_drops_the_usual_and_every_level_and_says_so() {
        let mut sim = Sim::auto();
        sim.learned();
        sim.run(4, bad());
        assert_eq!(sim.levels(), [2, 2, 2]);
        let t = Tuner::new();
        *lock(&t.core) = sim.core;
        t.forget_usual(99_000);
        let core = lock(&t.core);
        assert!(core.usual.is_none() && core.learn.is_empty() && core.stack.is_empty());
        assert!(core.alts.values().all(|a| a.level == 0));
        let last = core.decisions.back().expect("logged");
        assert_eq!((last.kind, last.relearn, last.at_ms), (DecisionKind::Relearned, Some(Relearn::Asked), 99_000));
        assert!(core.fresh.is_empty(), "nothing for the tick to persist");
    }

    #[test]
    fn graphics_card_rows_follow_the_pair_or_the_only_card() {
        let used = |pct: f64| super::super::gpu::AdapterUse { pct, by_pid: HashMap::new() };
        let adapters = HashMap::from([(1, used(12.0)), (2, used(70.0))]);
        let pair = [
            GpuAdapter { name: "Radeon 680M".into(), kind: Gpu::PowerSaving, luid: 1 },
            GpuAdapter { name: "RTX 4060".into(), kind: Gpu::HighPerformance, luid: 3 },
        ];
        assert_eq!(
            gpu_rows(&adapters, Some(&pair), Some("ignored")),
            [
                GpuLoad { name: "Radeon 680M".into(), kind: Some(Gpu::PowerSaving), pct: 12.0 },
                GpuLoad { name: "RTX 4060".into(), kind: Some(Gpu::HighPerformance), pct: 0.0 },
            ]
        );
        assert_eq!(gpu_rows(&adapters, None, Some("RTX 4060")), [GpuLoad { name: "RTX 4060".into(), kind: None, pct: 70.0 }]);
        assert!(gpu_rows(&adapters, None, None).is_empty());
    }

    fn tail(t: f64) -> Block {
        block(120, 16.7, t, 0)
    }

    impl Sim {
        fn check(&mut self, a: f64, b: f64) -> Vec<TunerDecision> {
            self.check_with(|phase| if phase % 2 == 1 { b } else { a })
        }

        fn check_with(&mut self, tail_in: impl Fn(usize) -> f64) -> Vec<TunerDecision> {
            self.core.asked = true;
            let mut out = Vec::new();
            for _ in 0..60 {
                let phase = self.core.run.as_ref().map_or(0, |r| r.phase);
                out.extend(self.tick(Some(tail(tail_in(phase)))));
                if self.core.run.is_none() && !self.core.asked {
                    break;
                }
            }
            out
        }
    }

    fn checked(d: &[TunerDecision]) -> &TunerDecision {
        d.iter().find(|d| d.kind == DecisionKind::Checked).expect("a checked decision")
    }

    #[test]
    fn a_quick_check_runs_a_b_a_b_a_with_four_blocks_a_phase_and_freezes_only_in_b() {
        let mut sim = Sim::auto();
        sim.learned();
        sim.core.asked = true;
        let start = sim.s;
        let mut seen = Vec::new();
        while sim.core.asked || sim.core.run.is_some() {
            let phase = sim.core.run.as_ref().map(|r| r.phase);
            sim.tick(Some(tail(if phase.is_some_and(|p| p % 2 == 1) { 30.0 } else { 40.0 })));
            let Some(run) = sim.core.run.as_ref() else { break };
            assert_eq!(sim.core.phase, TunerPhase::Checking);
            if run.freezing() {
                assert_eq!(sim.core.levels(), ["a", "b", "c"].map(|id| (id.to_owned(), Lv { level: 1, cap: Some(3) })).into_iter().collect::<Levels>());
                assert_eq!(sim.core.freeze_until(), Some(run.at + FREEZE_MAX));
            } else {
                assert!(sim.core.levels().is_empty() && sim.core.freeze_until().is_none());
            }
            seen.push((run.phase, run.tails.iter().map(Vec::len).collect::<Vec<_>>()));
        }
        assert_eq!(seen.last().unwrap().1, [4, 4, 4, 4, 4], "the first block after each change is dropped");
        assert!((50..=52).contains(&(sim.s - start)), "about 50 s");
        let d = sim.core.decisions.back().unwrap();
        let check = d.check.as_ref().unwrap();
        assert_eq!((d.kind, d.would, d.n, check.verdict), (DecisionKind::Checked, false, 3, CheckVerdict::Costs));
        assert_eq!(check.cost_pct, Some(25.0));
        assert_eq!(d.effect.map(|e| (e.tail_before, e.tail_after)), Some((40.0, 30.0)));
        assert!(DecisionKind::Checked.kept());
        assert!(sim.core.levels().is_empty() && sim.core.phase != TunerPhase::Checking);
    }

    #[test]
    fn a_quick_check_says_no_cost_too_busy_or_too_noisy() {
        let ran = |a: [f64; 3], b: [f64; 2]| {
            let tails = [vec![a[0]; 4], vec![b[0]; 4], vec![a[1]; 4], vec![b[1]; 4], vec![a[2]; 4]];
            judge_run(&tails)
        };
        assert_eq!(ran([40.0; 3], [39.0; 2]).verdict, CheckVerdict::NoCost);
        let busy = ran([40.0, 46.0, 40.0], [30.0; 2]);
        assert_eq!((busy.verdict, busy.spread.map(|s| (s * 1000.0).round())), (CheckVerdict::TooBusy, Some(143.0)), "an A spread over 8 %");
        assert_eq!(ran([40.0, 42.0, 41.0], [30.0; 2]).verdict, CheckVerdict::Costs, "a spread under 8 % is fine");
        assert_eq!(ran([40.0; 3], [30.0, 42.0]).verdict, CheckVerdict::Noisy, "the B phases disagree");
        assert_eq!(ran([40.0; 3], [38.0, 36.0]).verdict, CheckVerdict::Noisy, "below A but under 10 %");
        assert_eq!(ran([40.0; 3], [45.0; 2]).verdict, CheckVerdict::Noisy, "worse while frozen");
        let mut few = [vec![40.0; 4], vec![30.0; 2], vec![40.0; 4], vec![30.0; 4], vec![40.0; 4]];
        assert_eq!(judge_run(&few).verdict, CheckVerdict::Noisy, "too few blocks in a phase");
        few[1].push(30.0);
        assert_eq!(judge_run(&few).verdict, CheckVerdict::Costs);

        let mut sim = Sim::auto();
        sim.learned();
        let d = sim.check(40.0, 39.0);
        assert_eq!(checked(&d).check.as_ref().map(|c| c.verdict), Some(CheckVerdict::NoCost));
        let d = sim.check_with(|p| [40.0, 30.0, 40.0, 42.0, 40.0][p]);
        assert_eq!(checked(&d).check.as_ref().map(|c| c.verdict), Some(CheckVerdict::Noisy));
    }

    #[test]
    fn a_quick_check_with_mostly_unfreezable_alts_is_invalid_and_lists_them() {
        let mut sim = Sim::new(TunerMode::Watch, &[("a", 3.0), ("b", 30.0), ("c", 40.0)]);
        sim.inp.alts[2].exempt = Some(Exempt::Foreground);
        sim.learned();
        let d = sim.check(40.0, 30.0);
        let check = checked(&d).check.clone().unwrap();
        assert_eq!(check.verdict, CheckVerdict::FewFreezable, "30 of 73 % can be held back");
        assert_eq!(check.unfrozen, [10, 12], "a is already light, c is in front");
        assert!(sim.core.run.is_none() && sim.core.levels().is_empty());

        let mut sim = Sim::new(TunerMode::Watch, &[("a", 3.0), ("b", 30.0)]);
        sim.learned();
        let d = sim.check(40.0, 30.0);
        let c = checked(&d);
        assert_eq!((c.check.as_ref().unwrap().verdict, c.check.as_ref().unwrap().unfrozen.clone(), c.would), (CheckVerdict::Costs, vec![10], false), "Watch measures too");
    }

    #[test]
    fn a_quick_check_stops_on_a_fleet_change_an_automatic_launch_stop_a_busy_main_or_a_long_freeze() {
        type Change = fn(&mut Sim);
        let cases: [(&str, Change, CheckVerdict); 6] = [
            ("fleet", |sim| drop(sim.inp.alts.pop()), CheckVerdict::Fleet),
            ("front", |sim| sim.inp.alts[0].exempt = Some(Exempt::Foreground), CheckVerdict::Fleet),
            ("main", |sim| sim.inp.main = MainState::Running(FrameWhy::Minimized), CheckVerdict::MainBusy),
            ("mode", |sim| sim.inp.mode = TunerMode::Watch, CheckVerdict::Stopped),
            ("gap", |sim| sim.s += 4, CheckVerdict::Stalled),
            ("freeze", |sim| sim.s += 2, CheckVerdict::Stalled),
        ];
        for (name, change, want) in cases {
            let mut sim = Sim::auto();
            sim.learned();
            sim.core.asked = true;
            while sim.core.run.as_ref().is_none_or(|r| r.phase < 1 || sim.now().saturating_duration_since(r.at) < Duration::from_secs(9)) {
                sim.tick(Some(tail(40.0)));
            }
            change(&mut sim);
            let d = sim.tick(Some(tail(40.0)));
            assert_eq!(checked(&d).check.as_ref().map(|c| c.verdict), Some(want), "{name}");
            assert!(sim.core.run.is_none(), "{name}");
            assert!(sim.core.levels().is_empty(), "{name}: the Freeze is over");
        }
        for (why, act) in [(CheckVerdict::AutoLaunch, Tuner::outside_launch as fn(&Tuner)), (CheckVerdict::Stopped, Tuner::stop)] {
            let mut sim = Sim::auto();
            sim.learned();
            sim.core.asked = true;
            sim.run(12, tail(40.0));
            let t = Tuner::new();
            *lock(&t.core) = std::mem::take(&mut sim.core);
            assert!(t.running());
            act(&t);
            sim.core = std::mem::take(&mut *lock(&t.core));
            let d = sim.run(1, tail(40.0));
            assert_eq!(checked(&d).check.as_ref().map(|c| c.verdict), Some(why));
        }
        let t = Tuner::new();
        t.outside_launch();
        assert!(lock(&t.core).outside.is_none(), "nothing to spoil without a run");
    }

    #[test]
    fn a_quick_check_asked_without_main_frames_ends_at_once_and_the_controller_waits_for_it() {
        let mut sim = Sim::auto();
        sim.learned();
        sim.inp.main = MainState::Running(FrameWhy::Loading);
        sim.core.asked = true;
        let d = sim.run(1, tail(40.0));
        assert_eq!(checked(&d).check.as_ref().map(|c| c.verdict), Some(CheckVerdict::MainBusy));
        assert!(!sim.core.asked && sim.core.run.is_none());

        let mut sim = Sim::auto();
        sim.learned();
        sim.core.asked = true;
        let d = sim.run(20, bad());
        assert!(!kinds(&d).contains(&DecisionKind::Squeeze), "no squeeze mid-check");
        assert_eq!(sim.levels(), [0, 0, 0]);
        let pre = sim.core.alts["a"].pre;
        sim.inp.alts[0].cpu_pct = Some(1.0);
        sim.run(10, tail(20.0));
        assert_eq!(sim.core.alts["a"].pre, pre, "no cost samples while frozen");

        let t = Tuner::new();
        assert!(t.ask_check().is_err(), "off");
        let mut sim = Sim::auto();
        sim.learned();
        *lock(&t.core) = std::mem::take(&mut sim.core);
        assert!(t.ask_check().is_ok() && t.running());
        assert!(t.ask_check().is_err(), "one at a time");
    }

    #[test]
    fn a_warm_start_takes_the_saved_usual_once_and_again_only_after_a_power_change() {
        let mut sim = Sim::auto();
        sim.inp.warm = Some((16.7, 20.0));
        sim.run(2, smooth());
        assert_eq!((sim.core.usual, sim.core.phase), (Some(Usual { avg: 16.7, tail: 20.0 }), TunerPhase::Steady), "no 20 s of learning");
        sim.core.relearn(Relearn::Shift);
        sim.run(2, smooth());
        assert!(sim.core.usual.is_none(), "a shift means the saved usual is stale");
        sim.inp.battery = Some(true);
        sim.inp.warm = Some((25.0, 30.0));
        sim.run(1, smooth());
        assert_eq!(sim.core.usual, Some(Usual { avg: 25.0, tail: 30.0 }), "the battery's own usual");
    }

    #[test]
    fn the_lease_fires_on_a_stale_tick_or_a_passed_freeze_deadline() {
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        assert!(!due(at(30), Some(at(0)), None, false), "nothing leased");
        assert!(!due(at(20), Some(at(0)), None, true));
        assert!(due(at(21), Some(at(0)), None, true));
        assert!(!due(at(5), Some(at(4)), Some(at(12)), true));
        assert!(due(at(12), Some(at(11)), Some(at(12)), true), "a Freeze ends at 12 s even with the tick alive");
        assert!(!due(at(100), None, None, true), "no tick yet");
    }

    impl Sim {
        fn start_ramp(&mut self, accounts: usize, alternate: bool) {
            let plan = RampPlan { account_ids: (0..accounts as i64).map(|k| 100 + k).collect(), target: RampTarget::Server, alternate, close_last: true };
            self.core.start_ramp(&plan, true);
        }

        fn launch(&mut self, pre: f64) -> Option<(i64, Option<TunerPick>)> {
            let RampWant::Launch(account, pick) = self.core.want_ramp() else { return None };
            let id = format!("r{account}");
            self.inp.alts.push(AltIn { id: id.clone(), account_id: account, exempt: None, cpu_pct: Some(pre), uncapped: false, ready: true });
            self.core.launched(Ok((id, pick.unwrap_or_default())), self.now());
            Some((account, pick))
        }

        fn until_done(&mut self, secs: u64, b: Block) -> Vec<TunerDecision> {
            let mut out = Vec::new();
            for _ in 0..secs {
                out.extend(self.tick(Some(b)));
                if self.core.ramp.is_none() {
                    break;
                }
            }
            out
        }
    }

    fn ramp_end(d: &[TunerDecision]) -> Option<(RampEnd, u8)> {
        d.iter().find(|d| d.kind == DecisionKind::RampDone).map(|d| (d.ramp.expect("an end"), d.n))
    }

    #[test]
    fn a_ramp_launches_one_alt_at_a_time_settles_measures_and_ends_when_all_fit() {
        let mut sim = Sim::auto();
        sim.learned();
        sim.start_ramp(2, false);
        assert!(matches!(sim.core.want_ramp(), RampWant::Launch(100, None)));
        assert!(matches!(sim.core.want_ramp(), RampWant::Wait), "one launch at a time");
        sim.core.launched(Ok(("r100".into(), TunerPick::default())), sim.now());
        sim.inp.alts.push(AltIn { id: "r100".into(), account_id: 100, exempt: Some(Exempt::Loading), cpu_pct: Some(10.0), uncapped: false, ready: false });
        assert!(sim.run(30, smooth()).iter().all(|d| d.kind != DecisionKind::RampStep), "no settle while it loads");
        assert_eq!(sim.core.phase, TunerPhase::Ramping);
        let alt = sim.inp.alts.last_mut().unwrap();
        (alt.exempt, alt.ready) = (None, true);
        let d = sim.run(49, smooth());
        assert!(!kinds(&d).contains(&DecisionKind::RampStep), "20 s settle and 30 s measure");
        let d = sim.run(2, smooth());
        let step = d.iter().find(|d| d.kind == DecisionKind::RampStep).expect("the step passed");
        assert_eq!((step.account_id, step.n, step.would), (Some(100), 4, false));
        assert!(sim.launch(10.0).is_some_and(|(a, _)| a == 101));
        let d = sim.until_done(60, smooth());
        assert_eq!(ramp_end(&d), Some((RampEnd::AllFit, 5)));
        assert!(matches!(sim.core.want_ramp(), RampWant::Done), "nothing to close");
        assert!(DecisionKind::RampDone.kept() && !DecisionKind::RampStep.kept());
        assert_ne!(sim.core.phase, TunerPhase::Ramping);
    }

    #[test]
    fn holding_alts_back_in_vain_during_find_my_limit_sends_no_choppy_alert() {
        let mut sim = Sim::new(TunerMode::Watch, &[("a", 10.0), ("b", 20.0), ("c", 5.0)]);
        sim.learned();
        sim.start_ramp(2, false);
        sim.launch(10.0);
        let mut gate = crate::discord::ChoppyGate::default();
        let mut held_back = false;
        for _ in 0..40 {
            let was_ramping = sim.core.ramp.is_some();
            let d = sim.tick(Some(bad()));
            held_back |= was_ramping && d.iter().any(|d| d.kind == DecisionKind::NotAlts && !d.would);
            assert_eq!(gate.step(sim.core.held_all(sim.now()), gave_up(was_ramping, &d), sim.now()), None);
        }
        assert!(held_back, "the ramp ran into NotAlts");
        let not_alts = TunerDecision { would: false, ..sim.core.decision(DecisionKind::NotAlts) };
        assert!(gave_up(false, &[not_alts]));
    }

    #[test]
    fn a_finished_ramp_and_a_used_pick_reach_activity_and_a_suggestion_stays_in_memory() {
        let core = TunerCore::new();
        let ramp = TunerDecision { n: 5, ramp: Some(RampEnd::Smooth), ..core.decision(DecisionKind::RampDone) };
        assert_eq!(activity_detail(&ramp).as_deref(), Some("ramp:smooth:5"));
        let pick = TunerPick { fps_cap: Some(20), gpu: Some(Gpu::PowerSaving) };
        let applied = TunerDecision { pick: Some(pick), ..core.decision(DecisionKind::Applied) };
        assert_eq!(activity_detail(&applied).as_deref(), Some("pick:20:powerSaving"));
        let lane_only = TunerDecision { pick: Some(TunerPick { fps_cap: None, gpu: Some(Gpu::HighPerformance) }), ..applied.clone() };
        assert_eq!(activity_detail(&lane_only).as_deref(), Some("pick::highPerformance"));
        assert!(DecisionKind::Applied.kept() && !DecisionKind::Suggested.kept());
        assert_eq!(activity_detail(&TunerDecision { pick: Some(pick), ..core.decision(DecisionKind::Suggested) }), None);
        assert_eq!(activity_detail(&core.decision(DecisionKind::Checked)), None);
    }

    #[test]
    fn every_stop_rule_names_its_limit_and_only_going_over_closes_the_last_alt() {
        type Setup = fn(&mut Sim);
        let light = |sim: &mut Sim| {
            for a in &mut sim.inp.alts {
                a.cpu_pct = Some(3.0);
            }
        };
        let cases: [(&str, Setup, Block, RampEnd, u64); 4] = [
            ("smooth", light, bad(), RampEnd::Smooth, 40),
            ("cpu", |sim| sim.inp.cpu_pct = Some(95.0), bad(), RampEnd::Cpu, 30),
            ("gpu", |sim| sim.inp.gpu = Some(GpuIn { main_pct: 96.0, alts: HashMap::new() }), smooth(), RampEnd::Gpu, 30),
            ("ram", |sim| sim.inp.ram_full = true, smooth(), RampEnd::Ram, 3),
        ];
        for (name, setup, b, want, within) in cases {
            let mut sim = Sim::new(TunerMode::Auto, &[("a", 3.0), ("b", 3.0), ("c", 3.0)]);
            sim.learned();
            sim.start_ramp(3, false);
            sim.launch(3.0);
            setup(&mut sim);
            let d = sim.until_done(within, b);
            assert_eq!(ramp_end(&d).map(|e| e.0), Some(want), "{name}");
            assert_eq!(ramp_end(&d).map(|e| e.1), Some(3), "{name}: the three alts that ran before");
            match want {
                RampEnd::Ram => assert!(matches!(sim.core.want_ramp(), RampWant::Done), "{name}: memory ran out, the alt stays"),
                _ => assert!(matches!(sim.core.want_ramp(), RampWant::Close(id) if id == "r100"), "{name}: the last alt is closed"),
            }
            assert!(want.limit().is_some(), "{name}");
        }
        let mut sim = Sim::auto();
        sim.learned();
        sim.start_ramp(1, false);
        sim.launch(10.0);
        sim.inp.alts.last_mut().unwrap().ready = false;
        let d = sim.until_done(200, smooth());
        assert_eq!(ramp_end(&d).map(|e| e.0), Some(RampEnd::NoJoin), "never reached the game");
        let mut sim = Sim::auto();
        sim.learned();
        sim.start_ramp(1, false);
        assert!(matches!(sim.core.want_ramp(), RampWant::Launch(..)));
        sim.core.launched(Err(RampEnd::Refused), sim.now());
        assert_eq!(ramp_end(&sim.run(1, smooth())).map(|e| e.0), Some(RampEnd::Refused));
    }

    #[test]
    fn launch_knobs_alternate_in_order_only_when_allowed() {
        let order: Vec<(Option<u16>, Option<Gpu>)> = (0..6).map(|k| pick_for(k, true)).map(|p| (p.fps_cap, p.gpu)).collect();
        let (ps, hp) = (Some(Gpu::PowerSaving), Some(Gpu::HighPerformance));
        assert_eq!(order, [(Some(60), ps), (Some(30), hp), (Some(20), ps), (Some(15), hp), (Some(10), ps), (Some(60), hp)]);
        assert!((0..5).all(|k| pick_for(k, false).gpu.is_none()), "one graphics card or a bootstrapper: caps only");
        let mut sim = Sim::auto();
        sim.learned();
        sim.start_ramp(2, true);
        assert_eq!(sim.launch(10.0), Some((100, Some(TunerPick { fps_cap: Some(60), gpu: ps }))));
        let mut sim = Sim::auto();
        sim.learned();
        sim.start_ramp(2, false);
        assert_eq!(sim.launch(10.0), Some((100, None)), "nothing alternates without consent");
    }

    #[test]
    fn an_outside_fleet_change_or_launch_aborts_the_ramp_but_its_own_launch_does_not() {
        type Change = fn(&mut Sim);
        let cases: [(&str, Change, RampEnd); 7] = [
            ("started", |sim| sim.inp.alts.push(AltIn { id: "x".into(), account_id: 99, exempt: None, cpu_pct: None, uncapped: false, ready: false }), RampEnd::Fleet),
            ("closed", |sim| drop(sim.inp.alts.remove(0)), RampEnd::Fleet),
            ("ours", |sim| drop(sim.inp.alts.pop()), RampEnd::NoJoin),
            ("rejoin", |sim| sim.core.outside = Some(CheckVerdict::AutoLaunch), RampEnd::AutoLaunch),
            ("stop", |sim| sim.core.outside = Some(CheckVerdict::Stopped), RampEnd::Stopped),
            ("main", |sim| sim.inp.main = MainState::Running(FrameWhy::Minimized), RampEnd::MainBusy),
            ("forgot", |sim| sim.core.usual = None, RampEnd::MainBusy),
        ];
        for (name, change, want) in cases {
            let mut sim = Sim::auto();
            sim.learned();
            sim.start_ramp(2, false);
            sim.launch(10.0);
            sim.run(4, smooth());
            change(&mut sim);
            let d = sim.run(1, smooth());
            assert_eq!(ramp_end(&d).map(|e| e.0), Some(want), "{name}");
            assert!(matches!(sim.core.want_ramp(), RampWant::Done), "{name}: only going over closes an alt");
        }
        let mut sim = Sim::auto();
        sim.learned();
        sim.start_ramp(2, false);
        assert!(matches!(sim.core.want_ramp(), RampWant::Launch(..)));
        sim.inp.alts.push(AltIn { id: "r100".into(), account_id: 100, exempt: Some(Exempt::Loading), cpu_pct: None, uncapped: false, ready: false });
        assert!(sim.run(2, smooth()).is_empty(), "its own launch shows up before the runner hears back");
        sim.core.launched(Ok(("r100".into(), TunerPick::default())), sim.now());
        assert!(ramp_end(&sim.run(4, smooth())).is_none());
    }

    #[test]
    fn stop_keeps_the_best_so_far_levels_and_watch_runs_the_ramp_on_auto() {
        let mut sim = Sim::new(TunerMode::Watch, &[("a", 10.0), ("b", 20.0), ("c", 5.0)]);
        sim.learned();
        sim.start_ramp(2, false);
        sim.launch(10.0);
        sim.run(4, bad());
        assert_eq!(sim.levels(), [2, 2, 2], "Auto while it runs");
        assert!(!sim.core.levels().is_empty() && sim.core.decisions.iter().any(|d| d.kind == DecisionKind::Squeeze && !d.would));
        let mut sim = Sim::auto();
        sim.learned();
        sim.start_ramp(2, false);
        sim.launch(10.0);
        sim.run(4, bad());
        assert_eq!(sim.levels(), [2, 2, 2]);
        let d = sim.until_done(60, smooth());
        assert!(kinds(&d).contains(&DecisionKind::RampStep));
        let mut best = sim.core.ramp.as_ref().unwrap().best.clone();
        assert!(best.values().any(|&l| l > 0), "held back when the step passed: {best:?}");
        best.insert("c".into(), 1);
        sim.core.ramp.as_mut().unwrap().best.insert("c".into(), 1);
        for a in sim.core.alts.values_mut() {
            a.level = a.top;
        }
        sim.core.stack.extend(["a", "b"].map(|id| Step { id: id.into(), from: 2, to: 3 }));
        sim.core.stack.push(Step { id: "c".into(), from: 0, to: 2 });
        let now = sim.now();
        sim.core.end_ramp(RampEnd::Stopped, now);
        assert_eq!(ramp_end(&sim.core.fresh).map(|e| e.0), Some(RampEnd::Stopped));
        for (id, a) in &sim.core.alts {
            assert_eq!(a.level, best.get(id).copied().unwrap_or(a.top), "{id}");
        }
        assert!(sim.core.stack.iter().all(|s| s.from < sim.core.alts[&s.id].level), "no step that holds nothing");
        assert!(sim.core.stack.iter().any(|s| s.id == "c" && s.from == 0), "an alt cut back below a step keeps the step that eases it");
        assert!(sim.core.any_level(), "Stop does not let every alt go");
    }

    #[test]
    fn a_ramp_that_ended_on_smoothness_caps_the_room_for_this_main_only() {
        let mut m = Model::default();
        m.keep_ramp(Power::Ac, costs::SavedRamp { n: 4, limit: RoomLimit::Smooth, main_account: 1, at: 0 });
        assert_eq!(m.smooth_limit(Power::Ac, Some(1), 1), Some(4));
        assert_eq!(m.smooth_limit(Power::Ac, Some(2), 1), None, "another MAIN");
        assert_eq!(m.smooth_limit(Power::Battery, Some(1), 1), None, "kept apart by power source");
        m.keep_ramp(Power::Ac, costs::SavedRamp { n: 4, limit: RoomLimit::Ram, main_account: 1, at: 0 });
        assert_eq!(m.smooth_limit(Power::Ac, Some(1), 1), None, "memory is measured live, not from the ramp");
    }
}
