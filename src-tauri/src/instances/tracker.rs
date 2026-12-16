use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use super::logwatch::{self, LogFacts};
use super::metrics::{MEM_STRIKES, mem_strikes, mem_throttled};
use super::process::{self, ProcInfo, UNREAD_START};
use super::reasons::Policy;
use crate::model::{AccountSummary, CrashKind, Instance, InstanceState, LaunchInfo, LaunchTarget, Limits, NextAction, NextKind, PresenceKind, WindowLayout, WindowTitles};

// Roblox's updater can relaunch a client under a new PID.
const REBIND_MS: i64 = 120_000;
const MAX_ENDED: usize = 30;
const TELEPORT_MS: i64 = 60_000;
const MIN_TIMED_GAP_MS: i64 = 180_000;
const STUCK_IN_GAME_MS: i64 = 300_000;
const STUCK_QUIET_MS: i64 = 180_000;
const STUCK_GAP_MS: i64 = 120_000;
const STUCK_STRIKES: u32 = 2;
pub const LOG_SKEW_SECS: u64 = 3;
const LOG_STARTUP_SECS: u64 = 15;
pub fn wrong_account() -> String {
    tr!("Signed in as another account")
}
pub fn challenged() -> String {
    tr!("Roblox wants a human check")
}
pub fn unlock_hint() -> String {
    tr!("Roblox locked it or wants a human check. Open it on roblox.com to unlock it")
}
pub fn auth_failed() -> String {
    tr!("Roblox refused the sign-in (error 403)")
}
pub fn unexpected() -> String {
    tr!("Closed unexpectedly")
}
pub fn hung() -> String {
    tr!("Not responding")
}
pub fn closed() -> String {
    tr!("Closed")
}
pub fn replaced() -> String {
    tr!("Replaced by another Roblox client")
}
const HANG_POLLS: u32 = 30;
const HANG_FREE_POLLS: u32 = 5;
const WRITER_AFTER_MS: i64 = 2_000;
// An idle Roblox client logs every 2 minutes (measured).
const WRITER_PROOF_MS: i64 = 150_000;
const CLIENT_CHECK_TTL: Duration = Duration::from_millis(500);

pub struct Tracker {
    inner: Mutex<Vec<Entry>>,
    claimed: Mutex<Vec<i64>>,
    crashes: Mutex<Vec<Ended>>,
    unsaved_play: Mutex<Vec<(i64, i64, i64)>>,
    persisted: Mutex<Vec<Saved>>,
    slots: Mutex<Vec<i64>>,
    slots_pending: Mutex<Vec<i64>>,
    keep_spots: AtomicBool,
    spots_saved: Mutex<Vec<i64>>,
    fit_n: AtomicUsize,
    pub(crate) layout_gen: AtomicUsize,
    client_checks: Mutex<Vec<(u32, Option<u64>, Instant)>>,
    last_timed: Mutex<Option<i64>>,
}

type Place = (String, u32, super::window::Rect, Option<(u32, u32)>);

pub fn frame_size(pids: impl IntoIterator<Item = u32>) -> (i32, i32) {
    static LAST_FRAME: Mutex<Option<(i32, i32)>> = Mutex::new(None);
    let mut last = LAST_FRAME.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(f) = pids.into_iter().find_map(super::window::frame_of) {
        *last = Some(f);
    }
    *last.get_or_insert_with(super::window::default_frame)
}

pub fn layout_area(app: &AppHandle, monitor: &str) -> Option<super::window::Rect> {
    let picked = (!monitor.is_empty())
        .then(|| app.available_monitors().ok())
        .flatten()
        .and_then(|list| list.into_iter().find(|m| m.name().is_some_and(|n| n == monitor)));
    let m = picked.or_else(|| app.get_webview_window("main")?.current_monitor().ok().flatten())?;
    let a = m.work_area();
    Some((a.position.x, a.position.y, a.size.width as i32, a.size.height as i32))
}

fn plan_layout(app: &AppHandle, s: &crate::App, v: &crate::model::Settings, arrived: Option<(&str, u32, i64)>) -> (Vec<Place>, usize) {
    let layout = v.window_layout;
    if layout != WindowLayout::Fit {
        s.tracker.fit_n.store(0, Ordering::Relaxed);
    }
    let round = s.tracker.layout_gen.load(Ordering::Relaxed);
    let Some(area) = (layout != WindowLayout::Off).then(|| layout_area(app, &v.layout_monitor)).flatten() else {
        return (Vec::new(), round);
    };
    let visible = |pid| matches!(process::main_window(pid), Some((_, false)));
    let mut list: Vec<(String, u32, usize)> = arrived
        .map(|(id, pid, account)| (id.to_owned(), pid, s.tracker.slot_of(account).0))
        .filter(|c| visible(c.1))
        .into_iter()
        .collect();
    let n = s.tracker.slots().len();
    let mut round = round;
    if layout == WindowLayout::Fit && s.tracker.fit_n.swap(n, Ordering::Relaxed) != n {
        round = s.tracker.layout_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let first = arrived.map(|a| a.0.to_owned());
        let played = super::limits::played(s);
        list.extend(
            s.tracker
                .slotted()
                .into_iter()
                .filter(|o| Some(&o.0) != first.as_ref() && !played.contains(&o.3) && visible(o.1))
                .map(|(id, pid, slot, _)| (id, pid, slot)),
        );
    }
    let frame = frame_size(list.iter().map(|c| c.1));
    let micro = (v.micro_width, v.micro_height);
    let places = list.into_iter().filter_map(|(id, pid, slot)| super::window::slot_rect(layout, slot, n, area, frame, micro).map(|(r, small)| (id, pid, r, small))).collect();
    (places, round)
}

fn do_places(app: &AppHandle, places: Vec<Place>, keep: usize, round: usize) {
    let s = app.state::<crate::App>();
    for (i, (id, pid, rect, small)) in places.into_iter().enumerate() {
        if i >= keep && s.tracker.layout_gen.load(Ordering::Relaxed) != round {
            break;
        }
        match super::window::place(&id, pid, rect, small) {
            Ok(()) => {
                s.tracker.set_micro(&id, small);
            }
            Err(e) => log::debug!("instance {id}: not placed in the window layout: {e}"),
        }
    }
}

pub fn layout_batch_done(app: &AppHandle) {
    let s = app.state::<crate::App>();
    s.tracker.end_batch_slots();
    let Ok(v) = s.db.settings() else { return };
    let (places, round) = plan_layout(app, &s, &v, None);
    if !places.is_empty() {
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || do_places(&app, places, 0, round));
    }
}

pub fn reserve(slots: &mut Vec<i64>, accounts: &[i64], live: &dyn Fn(i64) -> bool) {
    let free = |a: i64| !live(a) && !accounts.contains(&a);
    for &a in accounts {
        if slots.contains(&a) {
            continue;
        }
        match slots.iter().position(|&s| free(s)) {
            Some(i) => slots[i] = a,
            None => slots.push(a),
        }
    }
    while slots.last().is_some_and(|&s| free(s)) {
        slots.pop();
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Saved {
    inst: Instance,
    btid: i64,
    start_time: u64,
    log: Option<PathBuf>,
    offset: u64,
    facts: LogFacts,
    in_game_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Ended {
    pub instance_id: String,
    pub account_id: i64,
    pub kind: CrashKind,
    pub at: i64,
    pub uptime_ms: i64,
    pub reason: Option<String>,
    pub place_id: Option<i64>,
    pub log: Option<PathBuf>,
    pub pid: u32,
    pub started_at: i64,
    pub died_after_ms: Option<i64>,
    pub clues: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StatusCounts {
    pub in_game_or_joining: usize,
    pub disconnected: usize,
    pub given_up: usize,
}

pub struct Claim<'a> {
    tracker: &'a Tracker,
    account_id: i64,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.tracker.claimed.lock().unwrap_or_else(|e| e.into_inner()).retain(|&a| a != self.account_id);
    }
}

pub struct Seen {
    pub id: String,
    pub account_id: i64,
    pub pid: u32,
    pub t0: u64,
    pub held: bool,
    pub loads: bool,
    pub hung: bool,
    pub in_game_at: Option<i64>,
    pub log_at: i64,
    pub fps_in_force: Option<u16>,
    pub fps_source: crate::model::FpsSource,
    pub limits: Limits,
    pub gpu: Option<crate::model::Gpu>,
    pub gpu_adapter: Option<String>,
    pub micro: bool,
    pub place_id: Option<i64>,
    pub universe_id: Option<i64>,
}

#[derive(Clone)]
struct Entry {
    inst: Instance,
    btid: i64,
    start_time: Option<u64>,
    adopted: bool,
    alive: bool,
    log: Option<PathBuf>,
    offset: u64,
    facts: LogFacts,
    expected_user: Option<i64>,
    user_checked: bool,
    closing: bool,
    in_game_at: Option<i64>,
    hung_polls: u32,
    gave_up: Option<String>,
    relaunching: Option<i64>,
    relaunch_at: Option<i64>,
    gone_at: Option<i64>,
    died_at: Option<i64>,
    writer_at: Option<i64>,
    unreadable_said: bool,
    rejoin_seen: bool,
    teleport_at: Option<i64>,
    teleport_failed: bool,
    loading_since: Option<i64>,
    server_seen: Option<String>,
    server_private: bool,
    mem_strikes: u32,
    mem_mb: u64,
    mem_restart: bool,
    timed: bool,
    restart_at: Option<i64>,
    timed_restart: bool,
    session_at: i64,
    window_seen: bool,
    log_warned: bool,
    played: Played,
    by_itself: bool,
    log_grew_at: i64,
    stuck_strikes: u32,
    stuck_checked_at: i64,
}

#[derive(Clone, Default, Debug)]
struct Played {
    place: Option<i64>,
    ms: i64,
    tick: Option<i64>,
}

const PLAY_GAP_MAX_MS: i64 = 5_000;

impl Played {
    fn step(&mut self, place: Option<i64>, now: i64, flush: bool) -> Option<(i64, i64)> {
        let mut out = None;
        if self.place != place {
            out = self.place.filter(|_| self.ms > 0).map(|p| (p, self.ms));
            *self = Played { place, ..Played::default() };
        }
        if place.is_some() {
            if let Some(t) = self.tick {
                self.ms += (now - t).clamp(0, PLAY_GAP_MAX_MS);
            }
            self.tick = Some(now);
        }
        if flush && out.is_none() && self.ms > 0 {
            out = self.place.map(|p| (p, self.ms));
            self.ms = 0;
        }
        out
    }
}

impl Entry {
    fn live(&self) -> bool {
        self.inst.state != InstanceState::Exited || self.relaunching.is_some()
    }

    fn new(inst: Instance, btid: i64, start_time: Option<u64>, adopted: bool) -> Entry {
        Entry {
            session_at: inst.started_at,
            log_grew_at: inst.started_at,
            inst,
            btid,
            start_time,
            adopted,
            alive: true,
            log: None,
            offset: 0,
            facts: LogFacts::default(),
            expected_user: None,
            user_checked: false,
            closing: false,
            in_game_at: None,
            hung_polls: 0,
            gave_up: None,
            relaunching: None,
            relaunch_at: None,
            gone_at: None,
            died_at: None,
            writer_at: None,
            unreadable_said: false,
            rejoin_seen: false,
            teleport_at: None,
            teleport_failed: false,
            loading_since: None,
            server_seen: None,
            server_private: false,
            mem_strikes: 0,
            mem_mb: 0,
            mem_restart: false,
            timed: false,
            restart_at: None,
            timed_restart: false,
            window_seen: false,
            log_warned: false,
            played: Played::default(),
            by_itself: false,
            stuck_strikes: 0,
            stuck_checked_at: 0,
        }
    }

    fn stuck_quiet(&self, now: i64) -> bool {
        self.inst.state == InstanceState::InGame
            && !self.facts.teleporting
            && !self.inst.held
            && !self.closing
            && self.in_game_at.is_some_and(|t| now - t >= STUCK_IN_GAME_MS)
            && now - self.log_grew_at >= STUCK_QUIET_MS
    }

    fn hung(&self) -> bool {
        self.hung_polls >= HANG_POLLS
    }

    fn runs_free(&self, now: i64) -> bool {
        self.hung_polls >= HANG_FREE_POLLS || self.loads(now)
    }

    fn loads(&self, now: i64) -> bool {
        let may_take = if self.in_game_at.is_none() { REBIND_MS } else { TELEPORT_MS };
        self.loading_since.is_some_and(|t| now - t < may_take)
    }

    fn mem_high(&self) -> bool {
        self.mem_strikes >= MEM_STRIKES
    }

    fn stop_relaunch(&mut self) {
        (self.relaunching, self.relaunch_at) = (None, None);
        self.inst.relaunching = false;
        self.inst.relaunch_problem = None;
    }

    fn cause(&self) -> Option<CrashKind> {
        if self.inst.held {
            return None;
        }
        wants_rejoin(&self.inst, &self.facts, self.hung(), self.by_itself).or_else(|| {
            let runs = self.inst.state != InstanceState::Exited && self.inst.note.is_none();
            if runs && self.mem_high() {
                Some(CrashKind::Mem)
            } else {
                (runs && self.timed).then_some(CrashKind::Timed)
            }
        })
    }
}

impl Tracker {
    pub fn new() -> Tracker {
        Tracker {
            inner: Mutex::new(Vec::new()),
            claimed: Mutex::new(Vec::new()),
            crashes: Mutex::new(Vec::new()),
            unsaved_play: Mutex::new(Vec::new()),
            persisted: Mutex::new(Vec::new()),
            slots: Mutex::new(Vec::new()),
            slots_pending: Mutex::new(Vec::new()),
            keep_spots: AtomicBool::new(false),
            spots_saved: Mutex::new(Vec::new()),
            fit_n: AtomicUsize::new(0),
            layout_gen: AtomicUsize::new(0),
            client_checks: Mutex::new(Vec::new()),
            last_timed: Mutex::new(None),
        }
    }

    fn entries(&self) -> MutexGuard<'_, Vec<Entry>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn register(&self, info: &LaunchInfo, target: LaunchTarget) -> Instance {
        self.add(info, target, false)
    }

    pub fn register_played(&self, info: &LaunchInfo, target: LaunchTarget) -> Instance {
        self.add(info, target, true)
    }

    fn add(&self, info: &LaunchInfo, target: LaunchTarget, window_seen: bool) -> Instance {
        let inst = Instance {
            id: uuid::Uuid::new_v4().to_string(),
            account_id: info.account_id,
            pid: info.pid,
            state: InstanceState::Starting,
            target,
            place_id: info.place_id,
            job_id: None,
            started_at: info.started_at,
            ended_at: None,
            via_bootstrapper: info.via_bootstrapper,
            note: None,
            rejoins: 0,
            limits: Default::default(),
            anti_afk: true,
            afk_at: None,
            throttled: false,
            micro: false,
            fps_cap: info.fps_cap,
            fps_in_force: info.fps_in_force,
            fps_source: info.fps_source,
            relaunching: false,
            relaunch_problem: None,
            sign_in_problem: false,
            micro_size: None,
            applied_limits: Limits::default(),
            held: false,
            advice: None,
            next: Vec::new(),
            universe_id: info.universe_id,
            gpu: info.gpu,
            gpu_adapter: None,
            tuned: None,
        };
        let mut entries = self.entries();
        for e in entries.iter_mut().filter(|e| e.inst.account_id == info.account_id) {
            e.inst.relaunch_problem = None;
        }
        let mut e = Entry::new(inst.clone(), info.browser_tracker_id, info.pid_start, !info.via_bootstrapper);
        e.window_seen = window_seen;
        entries.push(e);
        inst
    }

    pub fn saved(&self) -> Vec<Saved> {
        self.entries()
            .iter()
            .filter(|e| e.inst.state != InstanceState::Exited)
            .filter_map(|e| {
                let (_, start_time) = client_of(e)?;
                let (log, facts) = (e.log.clone(), e.facts.clone());
                Some(Saved { inst: e.inst.clone(), btid: e.btid, start_time, log, offset: e.offset, facts, in_game_at: e.in_game_at })
            })
            .collect()
    }

    pub fn persist(&self, db: &crate::storage::Db, due: bool) {
        self.persist_spots(db);
        let now = self.saved();
        let mut last = self.persisted.lock().unwrap_or_else(|e| e.into_inner());
        let moved = now.len() != last.len() || now.iter().zip(last.iter()).any(|(a, b)| a.inst != b.inst);
        if *last == now || !(moved || due) {
            return;
        }
        let rows: Vec<(String, String)> =
            now.iter()
                .filter_map(|c| match serde_json::to_string(c) {
                    Ok(j) => Some((c.inst.id.clone(), j)),
                    Err(e) => {
                        log::warn!("tracked instance {} not saved: {:?} error", c.inst.id, e.classify());
                        None
                    }
                })
                .collect();
        match db.save_tracked(&rows) {
            Ok(()) => *last = now,
            Err(e) => log::warn!("could not save the tracked clients: {e}"),
        }
    }

    fn persist_spots(&self, db: &crate::storage::Db) {
        if !self.keep_spots.load(Ordering::Relaxed) {
            return;
        }
        let now = self.slots().clone();
        let mut last = self.spots_saved.lock().unwrap_or_else(|e| e.into_inner());
        if *last == now {
            return;
        }
        let json = serde_json::to_string(&now).unwrap_or_default();
        match db.set_setting_value(SPOTS_KEY, Some(&json)) {
            Ok(()) => *last = now,
            Err(e) => log::warn!("could not save the layout spots: {e}"),
        }
    }

    pub fn readopt(&self, saved: Vec<Saved>, roblox: &[ProcInfo], played: &[i64]) -> Vec<(u32, u64)> {
        let mut entries = self.entries();
        let mut out = Vec::new();
        for s in saved {
            if !readoptable(&s, roblox, &entries) {
                continue;
            }
            out.push((s.inst.pid, s.start_time));
            let mut e = Entry::new(s.inst, s.btid, Some(s.start_time), true);
            (e.log, e.offset, e.facts, e.in_game_at) = (s.log, s.offset, s.facts, s.in_game_at);
            e.window_seen = true;
            entries.push(e);
        }
        let mut back: Vec<(i64, i64)> = entries
            .iter()
            .filter(|e| e.inst.state != InstanceState::Exited && !played.contains(&e.inst.account_id))
            .map(|e| (e.inst.started_at, e.inst.account_id))
            .collect();
        drop(entries);
        back.sort_unstable();
        self.reserve_slots(&back.into_iter().map(|b| b.1).collect::<Vec<_>>(), false);
        out
    }

    pub fn list(&self) -> Vec<Instance> {
        let mut v: Vec<Instance> = self.entries().iter().map(|e| e.inst.clone()).collect();
        v.sort_by_key(|i| match i.state {
            InstanceState::Exited => (1, -i.ended_at.unwrap_or(0)),
            _ => (0, i.started_at),
        });
        v
    }

    pub fn get(&self, id: &str) -> Option<Instance> {
        self.entries().iter().find(|e| e.inst.id == id).map(|e| e.inst.clone())
    }

    pub fn mark_closing(&self, id: &str) -> Option<(u32, Option<u64>)> {
        self.mark_restart(id, None)
    }

    pub fn mark_restart(&self, id: &str, cause: Option<CrashKind>) -> Option<(u32, Option<u64>)> {
        let mut entries = self.entries();
        let e = entries.iter_mut().find(|e| e.inst.id == id && e.inst.state != InstanceState::Exited)?;
        e.closing = true;
        e.mem_restart = cause == Some(CrashKind::Mem);
        e.timed_restart = cause == Some(CrashKind::Timed);
        e.alive.then_some((e.inst.pid, e.start_time))
    }

    pub fn bootstrappers(&self) -> Vec<(u32, Option<u64>)> {
        self.entries().iter().filter(|e| !e.adopted && e.alive && e.inst.state != InstanceState::Exited).map(|e| (e.inst.pid, e.start_time)).collect()
    }

    pub fn mark_all_closing(&self) {
        self.entries().iter_mut().for_each(|e| e.closing = true);
    }

    pub fn give_up(&self, id: &str, note: String) {
        if let Some(e) = self.entries().iter_mut().find(|e| e.inst.id == id) {
            if !e.closing {
                e.inst.note = Some(note.clone());
                e.by_itself = false;
            }
            e.gave_up = Some(note);
        }
    }

    pub fn take_servers(&self) -> Vec<(i64, crate::model::ServerVisit)> {
        let mut out = Vec::new();
        for e in self.entries().iter_mut().filter(|e| e.facts.in_game && !e.facts.teleporting) {
            if let (Some(job), Some(place)) = (&e.facts.job_id, e.facts.place_id)
                && e.server_seen.as_ref() != Some(job)
            {
                // Roblox's log doesn't say whether a teleport's destination needs an access code.
                let private = e.server_seen.is_some() || matches!(e.inst.target, LaunchTarget::PrivateLink { .. } | LaunchTarget::PrivateAccess { .. });
                out.push((e.inst.account_id, crate::model::ServerVisit { place_id: place, job_id: job.clone(), private, joined_at: crate::commands::now_ms() }));
                e.server_seen = Some(job.clone());
                e.server_private = private;
            }
        }
        out
    }

    pub fn take_playtime(&self, now: i64, flush: bool) -> Vec<(i64, i64, i64)> {
        let mut out = std::mem::take(&mut *self.unsaved_play.lock().unwrap_or_else(|e| e.into_inner()));
        for e in self.entries().iter_mut() {
            let place = (e.inst.state == InstanceState::InGame).then_some(e.inst.place_id).flatten();
            if let Some((p, ms)) = e.played.step(place, now, flush) {
                out.push((e.inst.account_id, p, ms));
            }
        }
        out
    }

    pub fn take_crashes(&self) -> Vec<Ended> {
        std::mem::take(&mut *self.crashes.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn clear_closing(&self, id: &str) {
        if let Some(e) = self.entries().iter_mut().find(|e| e.inst.id == id) {
            e.closing = false;
            e.mem_restart = false;
            e.timed_restart = false;
        }
    }

    pub fn has_live_client(&self, account_id: i64) -> bool {
        self.entries().iter().any(|e| {
            e.inst.account_id == account_id
                && matches!(e.inst.state, InstanceState::Starting | InstanceState::Joining | InstanceState::InGame)
        })
    }

    pub fn claim(&self, account_id: i64) -> Option<Claim<'_>> {
        let mut claimed = self.claimed.lock().unwrap_or_else(|e| e.into_inner());
        if claimed.contains(&account_id) || self.has_live_client(account_id) {
            return None;
        }
        claimed.push(account_id);
        Some(Claim { tracker: self, account_id })
    }

    pub fn live_logs(&self) -> Vec<PathBuf> {
        self.entries().iter().filter(|e| e.inst.state != InstanceState::Exited).filter_map(|e| e.log.clone()).collect()
    }

    pub fn follows(&self, pid: u32) -> bool {
        self.entries().iter().any(|e| e.inst.pid == pid && e.inst.state != InstanceState::Exited)
    }

    pub fn bind_log(&self, id: &str, log: PathBuf, offset: u64, facts: LogFacts) {
        if let Some(e) = self.entries().iter_mut().find(|e| e.inst.id == id) {
            (e.log, e.offset, e.facts) = (Some(log), offset, facts);
        }
    }

    pub fn any_running(&self) -> bool {
        self.entries().iter().any(|e| e.inst.state != InstanceState::Exited)
    }

    pub fn any_live(&self) -> bool {
        self.entries().iter().any(|e| e.live())
    }

    pub fn set_rejoins(&self, id: &str, rejoins: u32, target: &LaunchTarget) {
        if let Some(e) = self.entries().iter_mut().find(|e| e.inst.id == id) {
            e.inst.rejoins = rejoins;
            e.inst.target = target.clone();
        }
    }

    pub fn set_limits(&self, id: &str, limits: Limits) -> Option<(Limits, Option<(u32, u64)>)> {
        let mut entries = self.entries();
        let e = entries.iter_mut().find(|e| e.inst.id == id && e.inst.state != InstanceState::Exited)?;
        let prev = std::mem::replace(&mut e.inst.limits, limits);
        Some((prev, client_of(e)))
    }

    pub fn set_held(&self, id: &str, on: bool) -> bool {
        let mut entries = self.entries();
        let Some(e) = entries.iter_mut().find(|e| e.inst.id == id && e.inst.state != InstanceState::Exited) else { return false };
        e.inst.held = on;
        if on {
            e.window_seen = true;
            e.stop_relaunch();
            (e.timed, e.mem_strikes) = (false, 0);
        }
        true
    }

    pub fn set_anti_afk(&self, id: &str, on: bool) -> bool {
        let mut entries = self.entries();
        let Some(e) = entries.iter_mut().find(|e| e.inst.id == id && e.inst.state != InstanceState::Exited) else { return false };
        e.inst.anti_afk = on;
        true
    }

    pub fn afk_clients(&self) -> Vec<super::afk::AfkClient> {
        self.entries()
            .iter()
            .filter(|e| e.inst.state == InstanceState::InGame && e.inst.anti_afk && !e.inst.held && !e.closing)
            .filter_map(|e| {
                let (pid, _) = client_of(e)?;
                Some(super::afk::AfkClient { id: e.inst.id.clone(), pid, since: e.inst.afk_at.or(e.in_game_at)? })
            })
            .collect()
    }

    fn slots(&self) -> MutexGuard<'_, Vec<i64>> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn reserve_slots(&self, accounts: &[i64], batch: bool) {
        let pending = {
            let mut p = self.slots_pending.lock().unwrap_or_else(|e| e.into_inner());
            if batch {
                *p = accounts.to_vec();
            }
            p.clone()
        };
        let live = self.slot_holders(pending);
        let keep = self.keep_spots.load(Ordering::Relaxed);
        reserve(&mut self.slots(), accounts, &|a| keep || live.contains(&a));
    }

    fn slot_holders(&self, pending: Vec<i64>) -> Vec<i64> {
        let mut live: Vec<i64> = self
            .entries()
            .iter()
            .filter(|e| e.live())
            .map(|e| e.inst.account_id)
            .collect();
        live.extend(pending);
        live
    }

    pub fn preview_slots(&self, accounts: &[i64]) -> (Vec<i64>, Vec<i64>) {
        let live = self.slot_holders(self.pending_slots());
        let keep = self.keep_spots.load(Ordering::Relaxed);
        let mut slots = self.slots().clone();
        reserve(&mut slots, accounts, &|a| keep || live.contains(&a));
        (slots, self.slot_holders(Vec::new()))
    }

    pub fn pending_slots(&self) -> Vec<i64> {
        self.slots_pending.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn end_batch_slots(&self) {
        self.slots_pending.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.reserve_slots(&[], false);
    }

    pub fn set_slots(&self, mut accounts: Vec<i64>, fit: bool) {
        if self.keep_spots.load(Ordering::Relaxed) {
            let rest: Vec<i64> = self.slots().iter().copied().filter(|a| !accounts.contains(a)).collect();
            accounts.extend(rest);
        }
        self.fit_n.store(if fit { accounts.len() } else { 0 }, Ordering::Relaxed);
        *self.slots() = accounts;
    }

    pub fn keep_spots(&self, on: bool, saved: Option<Vec<i64>>) {
        self.keep_spots.store(on, Ordering::Relaxed);
        *self.spots_saved.lock().unwrap_or_else(|e| e.into_inner()) = saved.clone().unwrap_or_default();
        if let Some(saved) = saved {
            reserve(&mut self.slots(), &saved, &|_| true);
        }
    }

    pub fn slot_of(&self, account: i64) -> (usize, usize) {
        if !self.slots().contains(&account) {
            self.reserve_slots(&[account], false);
        }
        let s = self.slots();
        (s.iter().position(|&a| a == account).unwrap_or(s.len()), s.len())
    }

    pub fn slotted(&self) -> Vec<(String, u32, usize, i64)> {
        let slots = self.slots().clone();
        self.entries()
            .iter()
            .filter(|e| matches!(e.inst.state, InstanceState::InGame | InstanceState::Disconnected) && e.window_seen && !e.inst.held)
            .filter_map(|e| Some((e.inst.id.clone(), client_of(e)?.0, slots.iter().position(|&a| a == e.inst.account_id)?, e.inst.account_id)))
            .collect()
    }

    pub fn set_micro(&self, id: &str, small: Option<(u32, u32)>) -> bool {
        let mut entries = self.entries();
        let Some(e) = entries.iter_mut().find(|e| e.inst.id == id && e.inst.state != InstanceState::Exited) else { return false };
        (e.inst.micro, e.inst.micro_size) = (small.is_some(), small);
        true
    }

    pub fn first_in_game(&self, has_window: &dyn Fn(u32) -> bool) -> Vec<u32> {
        let waiting: Vec<(String, u32)> = self
            .entries()
            .iter()
            .filter(|e| !e.window_seen && e.inst.state == InstanceState::InGame)
            .filter_map(|e| client_of(e).map(|(pid, _)| (e.inst.id.clone(), pid)))
            .collect();
        let seen: Vec<(String, u32)> = waiting.into_iter().filter(|&(_, pid)| has_window(pid)).collect();
        let mut entries = self.entries();
        seen.into_iter()
            .filter(|(id, pid)| {
                let Some(e) = entries.iter_mut().find(|e| e.inst.id == *id && e.inst.pid == *pid && !e.window_seen) else { return false };
                e.window_seen = true;
                true
            })
            .map(|(_, pid)| pid)
            .collect()
    }

    pub fn mark_afk(&self, id: &str, at: i64) {
        if let Some(e) = self.entries().iter_mut().find(|e| e.inst.id == id) {
            e.inst.afk_at = Some(at);
        }
    }

    pub fn clients(&self) -> Vec<(String, u32, u64, Limits)> {
        self.entries()
            .iter()
            .filter(|e| e.inst.state != InstanceState::Exited)
            .filter_map(|e| client_of(e).map(|(pid, t0)| (e.inst.id.clone(), pid, t0, e.inst.limits)))
            .collect()
    }

    pub fn window_pid(&self, id: &str) -> Option<u32> {
        let (pid, t0) = self.window_candidate(id)?;
        let now = Instant::now();
        let fresh = |at: Instant| now.saturating_duration_since(at) < CLIENT_CHECK_TTL;
        let checks = || self.client_checks.lock().unwrap_or_else(|e| e.into_inner());
        if checks().iter().any(|&(p, t, at)| p == pid && t == t0 && fresh(at)) {
            return Some(pid);
        }
        if !same_client(&Live, pid, t0) {
            return None;
        }
        let mut kept = checks();
        kept.retain(|&(_, _, at)| fresh(at));
        kept.push((pid, t0, now));
        Some(pid)
    }

    pub fn window_client(&self, id: &str) -> Option<super::remote_input::Client> {
        let pid = self.window_pid(id)?;
        let started = self.window_candidate(id).filter(|(p, _)| *p == pid)?.1;
        Some(super::remote_input::Client { pid, started })
    }

    fn window_candidate(&self, id: &str) -> Option<(u32, Option<u64>)> {
        self.entries()
            .iter()
            .find(|e| e.inst.id == id && e.inst.state != InstanceState::Exited && e.adopted && e.alive)
            .map(|e| (e.inst.pid, e.start_time))
    }

    #[cfg(test)]
    fn window_pid_of(&self, id: &str, procs: &dyn Procs) -> Option<u32> {
        let (pid, t0) = self.window_candidate(id)?;
        same_client(procs, pid, t0).then_some(pid)
    }

    pub fn status_counts(&self) -> StatusCounts {
        let mut counts = StatusCounts::default();
        for e in self.entries().iter().filter(|e| e.inst.state != InstanceState::Exited) {
            if e.gave_up.is_some() {
                counts.given_up += 1;
            } else if e.inst.state == InstanceState::Disconnected {
                counts.disconnected += 1;
            } else {
                counts.in_game_or_joining += 1;
            }
        }
        counts
    }

    pub fn free(&self, full_quality: &[i64], now: i64) -> Vec<String> {
        self.entries()
            .iter()
            .filter(|e| e.inst.state != InstanceState::Exited && (e.runs_free(now) || e.inst.held || full_quality.contains(&e.inst.account_id)))
            .map(|e| e.inst.id.clone())
            .collect()
    }

    pub fn seen(&self, now: i64) -> Vec<Seen> {
        self.entries()
            .iter()
            .filter(|e| e.inst.state != InstanceState::Exited)
            .filter_map(|e| {
                let (pid, t0) = client_of(e)?;
                Some(Seen {
                    id: e.inst.id.clone(),
                    account_id: e.inst.account_id,
                    pid,
                    t0,
                    held: e.inst.held,
                    loads: e.loads(now),
                    hung: e.hung_polls >= HANG_FREE_POLLS,
                    in_game_at: e.in_game_at,
                    log_at: e.log_grew_at,
                    fps_in_force: e.inst.fps_in_force,
                    fps_source: e.inst.fps_source,
                    limits: e.inst.limits,
                    gpu: e.inst.gpu,
                    gpu_adapter: e.inst.gpu_adapter.clone(),
                    micro: e.inst.micro,
                    place_id: e.inst.place_id,
                    universe_id: e.inst.universe_id,
                })
            })
            .collect()
    }

    pub fn loading(&self, now: i64) -> Vec<String> {
        self.entries().iter().filter(|e| e.inst.state != InstanceState::Exited && !e.inst.held && e.loads(now)).map(|e| e.inst.id.clone()).collect()
    }

    pub fn first_loading(&self, now: i64) -> bool {
        self.entries().iter().any(|e| {
            e.inst.state != InstanceState::Exited && !e.inst.held && e.in_game_at.is_none() && e.loading_since.is_some_and(|t| now - t < REBIND_MS)
        })
    }

    pub fn relaunch_wanted(&self, id: &str, closed: bool) -> bool {
        let entries = self.entries();
        let Some(me) = entries.iter().find(|e| e.inst.id == id) else { return false };
        let Some(began) = me.relaunching else { return false };
        (closed || (!me.closing && me.cause().is_some()))
            && !entries.iter().any(|e| e.inst.id != id && e.inst.account_id == me.inst.account_id && e.inst.started_at > began)
    }

    pub fn begin_relaunch(&self, id: &str, now: i64) -> bool {
        self.entries().iter_mut().find(|e| e.inst.id == id).is_some_and(|e| {
            e.inst.relaunching = true;
            e.relaunching.replace(e.relaunching.unwrap_or(now)).is_none()
        })
    }

    pub fn set_relaunch_problem(&self, id: &str, why: Option<String>) {
        if let Some(e) = self.entries().iter_mut().find(|e| e.inst.id == id && e.relaunching.is_some()) {
            e.inst.relaunch_problem = why;
        }
    }

    pub fn set_relaunch_at(&self, id: &str, at: Option<i64>) {
        if let Some(e) = self.entries().iter_mut().find(|e| e.inst.id == id && e.relaunching.is_some()) {
            e.relaunch_at = at;
        }
    }

    pub fn set_next(&self, v: &crate::model::Settings, full_quality: &[i64]) -> bool {
        let mut changed = false;
        for e in self.entries().iter_mut() {
            let next = next_actions(e, v, full_quality.contains(&e.inst.account_id));
            changed |= next != e.inst.next;
            e.inst.next = next;
        }
        changed
    }

    pub fn is_relaunching(&self, id: &str) -> bool {
        self.entries().iter().any(|e| e.inst.id == id && e.relaunching.is_some())
    }

    pub fn end_relaunch(&self, id: &str) {
        if let Some(e) = self.entries().iter_mut().find(|e| e.inst.id == id) {
            e.stop_relaunch();
        }
    }

    pub fn cause_of(&self, id: &str) -> Option<CrashKind> {
        self.entries().iter().find(|e| e.inst.id == id).and_then(Entry::cause)
    }

    pub fn cancel_relaunches(&self) {
        for e in self.entries().iter_mut() {
            e.stop_relaunch();
            e.closing |= e.inst.state == InstanceState::Exited;
        }
    }

    pub fn any_returning(&self) -> bool {
        self.entries().iter().any(|e| e.relaunching.is_some() || matches!(e.inst.state, InstanceState::Starting | InstanceState::Joining))
    }

    pub fn relaunches_open(&self) -> usize {
        self.entries().iter().filter(|e| e.relaunching.is_some() && !e.closing && e.inst.state != InstanceState::Exited && e.cause().is_some()).count()
    }

    pub fn stuck_candidates(&self, now: i64) -> Vec<(String, i64)> {
        self.entries()
            .iter()
            .filter(|e| e.stuck_quiet(now) && now - e.stuck_checked_at >= STUCK_GAP_MS)
            .map(|e| (e.inst.id.clone(), e.inst.account_id))
            .collect()
    }

    pub fn stuck_seen(&self, id: &str, kind: PresenceKind, now: i64) {
        let mut entries = self.entries();
        let Some(e) = entries.iter_mut().find(|e| e.inst.id == id && e.stuck_quiet(now)) else { return };
        e.stuck_checked_at = now;
        match kind {
            PresenceKind::InGame => e.stuck_strikes = 0,
            PresenceKind::Online | PresenceKind::Offline => {
                e.stuck_strikes += 1;
                log::info!("instance {id}: stuck candidate, its log is quiet and Roblox says {kind:?} (strike {})", e.stuck_strikes);
                if e.stuck_strikes == STUCK_STRIKES {
                    log::warn!("instance {id}: {}", super::reasons::STUCK);
                }
            }
            PresenceKind::Studio | PresenceKind::Unknown => {}
        }
    }

    pub fn take_rejoins(&self) -> Vec<Rejoin> {
        let mut out = Vec::new();
        let mut entries = self.entries();
        let live: Vec<Sibling> = entries
            .iter()
            .filter(|e| e.inst.state == InstanceState::InGame)
            .filter_map(|e| Some(Sibling { target: e.inst.target.clone(), place_id: e.facts.place_id?, job_id: e.facts.job_id.clone()? }))
            .collect();
        for e in entries.iter_mut() {
            let trouble = e.hung() || e.mem_high() || e.timed || matches!(e.inst.state, InstanceState::Disconnected | InstanceState::Exited);
            if !trouble {
                e.rejoin_seen = false;
                e.gave_up = None;
                e.inst.relaunch_problem = None;
            } else if !e.rejoin_seen && !e.inst.held {
                e.rejoin_seen = true;
                if let Some(cause) = e.cause() {
                    let i = &e.inst;
                    // 278: Roblox's idle kick.
                    if e.facts.reason.as_deref().and_then(super::reasons::code_of) == Some(278) {
                        let last = i.afk_at.map_or_else(|| "never".into(), |t| format!("{} min ago", (crate::commands::now_ms() - t) / 60_000));
                        log::warn!("instance {} kicked for idling (278); anti-AFK on for it: {}, its last press: {last}", i.id, i.anti_afk);
                    }
                    let policy = super::reasons::policy(e.facts.reason.as_deref());
                    let fallback_place = policy == Policy::ToPlace || e.in_game_at.is_none() || i.rejoins > 0;
                    let public = matches!(i.target, LaunchTarget::Place { .. } | LaunchTarget::Server { .. } | LaunchTarget::Universe { .. } | LaunchTarget::FollowUser { .. });
                    let last_server = (cause == CrashKind::Disconnect
                        && e.in_game_at.is_some()
                        && !e.server_private
                        && e.server_seen == e.facts.job_id
                        && public
                        && super::reasons::same_server_ok(e.facts.reason.as_deref()))
                    .then(|| e.facts.place_id.zip(e.facts.job_id.clone()))
                    .flatten()
                    .map(|(place_id, job_id)| LaunchTarget::Server { place_id, job_id });
                    let rescue = (e.teleport_failed && matches!(cause, CrashKind::Disconnect | CrashKind::Crash))
                        .then(|| rescue_target(&i.target, e.facts.job_id.as_deref(), &live))
                        .flatten();
                    out.push(Rejoin {
                        from: i.id.clone(),
                        account_id: i.account_id,
                        target: i.target.clone(),
                        rejoins: i.rejoins + 1,
                        cause,
                        fallback_place,
                        policy,
                        last_server,
                        rescue,
                        outage: cause == CrashKind::Disconnect && super::reasons::outage(e.facts.reason.as_deref()),
                    });
                }
            }
        }
        out
    }

    pub fn set_tuned(&self, tuned: &HashMap<String, super::tuner::Tuned>) -> bool {
        let mut changed = false;
        for e in self.entries().iter_mut() {
            let now = tuned.get(&e.inst.id).copied();
            changed |= now != e.inst.tuned;
            e.inst.tuned = now;
        }
        changed
    }

    pub fn set_in_force(&self, in_force: &[(String, Limits)]) -> bool {
        let mut changed = false;
        for e in self.entries().iter_mut() {
            let now = in_force.iter().find(|(id, _)| *id == e.inst.id).map_or_else(Limits::default, |(_, l)| *l);
            changed |= now != e.inst.applied_limits;
            e.inst.applied_limits = now;
        }
        changed
    }

    pub fn check_memory(&self, limit_mb: &dyn Fn(&Instance) -> u32, count: bool, private_mb: &dyn Fn(u32, u64) -> Option<u64>) {
        let read: Vec<(String, u32, u64)> = self
            .clients()
            .into_iter()
            .filter_map(|(id, pid, t0, _)| Some((id, pid, private_mb(pid, t0)?)))
            .collect();
        for e in self.entries().iter_mut().filter(|e| !e.closing) {
            match read.iter().find(|(id, pid, _)| *id == e.inst.id && *pid == e.inst.pid) {
                Some(&(_, _, mb)) => {
                    if count {
                        e.mem_strikes = mem_strikes(e.mem_strikes, mb, limit_mb(&e.inst));
                    }
                    e.mem_mb = mb;
                }
                None if count && e.inst.state != InstanceState::Exited => e.mem_strikes = 0,
                None => {}
            }
        }
    }

    pub fn check_uptime(&self, restart_h: u32, now: i64, skip: &[String], hold: bool) {
        let mut entries = self.entries();
        let eligible = |e: &Entry| restart_h > 0 && !e.closing && e.inst.state == InstanceState::InGame && !e.inst.held && e.inst.note.is_none() && !skip.contains(&e.inst.id);
        for e in entries.iter_mut() {
            e.restart_at = None;
            if !e.closing && !eligible(e) && !(hold && restart_h > 0) {
                e.timed = false;
            }
        }
        let busy = entries.iter().any(|e| {
            matches!(e.inst.state, InstanceState::Starting | InstanceState::Joining)
                || (e.inst.state != InstanceState::Exited && ((e.timed && (!e.rejoin_seen || e.relaunching.is_some())) || e.timed_restart))
        });
        let in_game = entries.iter().filter(|e| eligible(e)).count() as i64;
        let mut due: Vec<&mut Entry> = entries.iter_mut().filter(|e| eligible(e) && !e.timed).collect();
        if due.is_empty() {
            return;
        }
        due.sort_by_key(|e| e.inst.started_at);
        let after = i64::from(restart_h) * 3_600_000;
        let gap = (after / in_game).max(MIN_TIMED_GAP_MS);
        let starts: Vec<i64> = due.iter().map(|e| e.inst.started_at).collect();
        let mut last = self.last_timed.lock().unwrap_or_else(|e| e.into_inner());
        for (e, t) in due.iter_mut().zip(schedule(&starts, after, gap, *last)) {
            e.restart_at = Some(t);
        }
        if !hold && !busy && due[0].restart_at.is_some_and(|t| t <= now) {
            due[0].timed = true;
            *last = Some(now);
        }
    }

    pub fn close_due(&self, close_h: u32, now: i64, skip: &[String]) -> Vec<String> {
        let after = i64::from(close_h) * 3_600_000;
        self.entries()
            .iter()
            .filter(|e| close_h > 0 && !e.closing && e.inst.state != InstanceState::Exited && now - e.session_at >= after && !skip.contains(&e.inst.id))
            .map(|e| e.inst.id.clone())
            .collect()
    }

    pub fn newest_closable(&self, skip: &[String], keep_accounts: &[i64]) -> Option<String> {
        self.entries()
            .iter()
            .filter(|e| !e.closing && e.inst.state != InstanceState::Exited && !skip.contains(&e.inst.id) && !keep_accounts.contains(&e.inst.account_id))
            .max_by_key(|e| e.inst.started_at)
            .map(|e| e.inst.id.clone())
    }

    pub fn carry_session(&self, to: &str, from: &str) {
        let mut entries = self.entries();
        let Some(at) = entries.iter().find(|e| e.inst.id == from).map(|e| e.session_at) else { return };
        if let Some(e) = entries.iter_mut().find(|e| e.inst.id == to) {
            e.session_at = at;
        }
    }

    pub fn throttle(&self, limit_mb: u32) -> (Vec<String>, bool) {
        let (mut held, mut changed) = (Vec::new(), false);
        for e in self.entries().iter_mut().filter(|e| e.inst.state != InstanceState::Exited) {
            let t = !e.inst.held && mem_throttled(e.inst.throttled, e.mem_mb, limit_mb);
            changed |= t != e.inst.throttled;
            e.inst.throttled = t;
            if t {
                held.push(e.inst.id.clone());
            }
        }
        (held, changed)
    }

    pub fn clear_ended(&self) {
        let mut entries = self.entries();
        let mut unsaved = self.unsaved_play.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|e| {
            let keep = e.inst.state != InstanceState::Exited;
            if !keep
                && let Some(place) = e.played.place.filter(|_| e.played.ms > 0)
            {
                unsaved.push((e.inst.account_id, place, e.played.ms));
            }
            keep
        });
    }

    pub fn spawn(app: AppHandle) {
        restore(&app);
        super::resize::start();
        // Window calls block while the client is busy.
        std::thread::spawn(super::window::recover);
        tauri::async_runtime::spawn(async move {
            let mut tick: u64 = 0;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                tick += 1;
                let handle = app.clone();
                let (moved, rejoins, throttle_moved, tuned) = tauri::async_runtime::spawn_blocking(move || {
                    let s = handle.state::<crate::App>();
                    let v = settings_or_default(&s);
                    let user_of = |account_id| {
                        s.db.account(account_id)
                            .inspect_err(|e| {
                                if !matches!(e, crate::error::AppError::NotFound) {
                                    log::debug!("tracker: could not read account {account_id}, wrong-account check off: {e}");
                                }
                            })
                            .ok()
                            .map(|a| a.user_id)
                    };
                    let dir = logwatch::logs_dir();
                    if dir.is_none() {
                        static ONCE: std::sync::Once = std::sync::Once::new();
                        ONCE.call_once(|| {
                            #[cfg(windows)]
                            log::warn!("LOCALAPPDATA not set: Roblox client logs can't be followed");
                            #[cfg(not(windows))]
                            log::warn!("Sober log folder not found: Roblox client logs can't be followed");
                        });
                    }
                    let moved = s.tracker.poll(dir.as_deref(), &Live, &user_of, crate::commands::now_ms());
                    s.multi.release_if(|| !s.tracker.any_running());
                    let clients = s.tracker.clients();
                    super::resize::set_clients(clients.iter().map(|c| c.1).collect());
                    super::frames::sync(v.frame_timing, &clients.iter().map(|c| c.1).collect::<Vec<_>>());
                    let was_held: Vec<String> = if v.mem_throttle.mb > 0 { s.tracker.list().into_iter().filter(|i| i.throttled).map(|i| i.id).collect() } else { Vec::new() };
                    let (held, throttle_moved) = s.tracker.throttle(v.mem_throttle.mb);
                    let tuned = super::tuner::tick(&s, &v, tick);
                    let (plan, bases) = if clients.is_empty() { Default::default() } else { super::limits::plan_now(&s, &v, &clients, &held) };
                    let capped = |id: &String| plan.iter().any(|p| p.0 == *id && p.3.cpu_cap.is_some());
                    for i in held.iter().filter(|id| !was_held.contains(id) && capped(id)).filter_map(|id| s.tracker.get(id)) {
                        crate::activity::record(&handle, Some(i.account_id), Some(&i.id), crate::model::ActivityKind::Throttled, None);
                        crate::discord::throttled(&handle, i.account_id);
                    }
                    s.limiter.sync(&plan);
                    s.limiter.lease(&bases);
                    let in_force = s.limiter.in_force();
                    let throttle_moved = s.tracker.set_in_force(&in_force) || throttle_moved;
                    let throttle_moved = s.tracker.set_tuned(&s.tuner.tuned(&plan, &bases, &in_force)) || throttle_moved;
                    let played = if clients.is_empty() || v.close_after_h == 0 { Vec::new() } else { super::limits::played(&s) };
                    let throttle_moved = s.tracker.set_next(&v, &played) || throttle_moved;
                    for pid in s.tracker.first_in_game(&|pid| process::main_window(pid).is_some()) {
                        apply_launch_steps(&handle, &s, &v, &clients, pid);
                    }
                    static SWEEPING: AtomicBool = AtomicBool::new(false);
                    if !clients.is_empty() && !SWEEPING.swap(true, Ordering::Relaxed) {
                        let size = (v.micro_width, v.micro_height);
                        let list: Vec<_> = clients.iter().map(|c| (c.1, s.tracker.get(&c.0).filter(|i| i.micro).map(|i| i.micro_size.unwrap_or(size)))).collect();
                        tauri::async_runtime::spawn_blocking(move || {
                            super::window::sweep(&list);
                            SWEEPING.store(false, Ordering::Relaxed);
                        });
                    }
                    static RETITLING: AtomicBool = AtomicBool::new(false);
                    if tick.is_multiple_of(2) && !RETITLING.load(Ordering::Relaxed) && ((v.window_titles != WindowTitles::Off && !clients.is_empty()) || super::window::retitled()) {
                        RETITLING.store(true, Ordering::Relaxed);
                        let accounts = if v.window_titles == WindowTitles::Off { Vec::new() } else { s.db.accounts().unwrap_or_default() };
                        let insts = s.tracker.list();
                        let want: Vec<_> = clients
                            .iter()
                            .map(|c| {
                                let title = insts.iter().find(|i| i.id == c.0).and_then(|i| {
                                    let a = accounts.iter().find(|a| a.id == i.account_id)?;
                                    window_title(v.window_titles, a, i.place_id.and_then(|p| crate::commands::cached_game_name(&s, p)).as_deref(), v.streamer_mode)
                                });
                                (c.1, title)
                            })
                            .collect();
                        tauri::async_runtime::spawn_blocking(move || {
                            super::window::retitle(&want);
                            RETITLING.store(false, Ordering::Relaxed);
                        });
                    }
                    static STUCK_CHECKING: AtomicBool = AtomicBool::new(false);
                    if v.stuck_detect && tick.is_multiple_of(60) && !STUCK_CHECKING.load(Ordering::Relaxed) {
                        let candidates = s.tracker.stuck_candidates(crate::commands::now_ms());
                        if !candidates.is_empty() {
                            STUCK_CHECKING.store(true, Ordering::Relaxed);
                            let app = handle.clone();
                            tauri::async_runtime::spawn(async move {
                                let s = app.state::<crate::App>();
                                for (id, account_id) in candidates {
                                    let Ok(a) = s.db.account(account_id) else { continue };
                                    if let Some(p) = crate::commands::own_presence(&s, &a).await {
                                        s.tracker.stuck_seen(&id, p.kind, crate::commands::now_ms());
                                    }
                                }
                                STUCK_CHECKING.store(false, Ordering::Relaxed);
                            });
                        }
                    }
                    if tick.is_multiple_of(10) && !clients.is_empty() {
                        let mb = |pid, t0| super::metrics::read(pid, t0).map(|r| r.private >> 20);
                        let (profiles, rules) = (s.db.account_profiles().unwrap_or_default(), s.db.game_rules().unwrap_or_default());
                        let rule = |i: &Instance| rules.get(&i.universe_id?)?.profile.mem_restart_mb;
                        let limit = |i: &Instance| profiles.get(&i.account_id).and_then(|p| p.mem_restart_mb).or_else(|| rule(i)).unwrap_or(v.mem_restart_mb);
                        s.tracker.check_memory(&limit, !s.bulk.any_launching(), &mb);
                        let protected = |now| {
                            let mut skip = s.tracker.free(&super::limits::played(&s), now);
                            let front = process::foreground_pid();
                            skip.extend(clients.iter().filter(|c| Some(c.1) == front).map(|c| c.0.clone()));
                            skip
                        };
                        if v.restart_every_h > 0 || v.close_after_h > 0 {
                            let now = crate::commands::now_ms();
                            let skip = protected(now);
                            s.tracker.check_uptime(v.restart_every_h, now, &skip, s.bulk.any_launching());
                            for id in s.tracker.close_due(v.close_after_h, now, &skip) {
                                log::info!("instance {id} closed: its run reached {} h", v.close_after_h);
                                let handle = handle.clone();
                                tauri::async_runtime::spawn(async move {
                                    if let Err(e) = crate::commands::close_timed(&handle, &id, |name| tr!("{name} was closed: its run reached the time set in Settings.", name = name), "timer").await {
                                        log::warn!("instance {id} not closed on its timer: {e}");
                                    }
                                });
                            }
                        } else {
                            s.tracker.check_uptime(0, 0, &[], false);
                        }
                        static PRESSURE: std::sync::LazyLock<Mutex<crate::discord::Sustained>> = std::sync::LazyLock::new(Default::default);
                        let mut pressure = PRESSURE.lock().unwrap_or_else(|e| e.into_inner());
                        let limit = f64::from(v.mem_pressure_close_pct);
                        let over = limit > 0.0 && !s.bulk.any_launching() && s.metrics.system().is_some_and(|u| u.mem_total_mb > 0.0 && u.mem_used_mb / u.mem_total_mb * 100.0 >= limit);
                        if pressure.step(over, Instant::now(), Duration::from_secs(60)) {
                            *pressure = Default::default();
                            let skip = protected(crate::commands::now_ms());
                            let keep: Vec<i64> = s.db.accounts().unwrap_or_default().iter().filter(|a| a.main).map(|a| a.id).collect();
                            if let Some(id) = s.tracker.newest_closable(&skip, &keep) {
                                let pct = v.mem_pressure_close_pct;
                                log::info!("instance {id} closed: the PC's memory stayed over {pct}% for a minute");
                                let handle = handle.clone();
                                tauri::async_runtime::spawn(async move {
                                    if let Err(e) = crate::commands::close_timed(&handle, &id, |name| tr!("{name} was closed: this PC's memory stayed over {pct}%.", name = name, pct = pct), "memory").await {
                                        log::warn!("instance {id} not closed under memory pressure: {e}");
                                    }
                                });
                            }
                        }
                    }
                    if v.clean_logs
                        && tick % 3600 == 30
                        && let Some(dir) = logwatch::logs_dir()
                    {
                        let done = logwatch::clean(&dir, &s.tracker.live_logs());
                        log::info!("cleaned {} Roblox logs ({} MB)", done.files, done.bytes >> 20);
                    }
                    for (account, visit) in s.tracker.take_servers() {
                        if let Err(e) = s.db.add_server(account, &visit) {
                            log::warn!("could not record a server of account {account}: {e}");
                        }
                    }
                    let now = crate::commands::now_ms();
                    let played = s.tracker.take_playtime(now, tick.is_multiple_of(60));
                    if !played.is_empty()
                        && let Err(e) = s.db.add_playtime(&played, now)
                    {
                        log::warn!("could not record playtime: {e}");
                    }
                    for mut c in s.tracker.take_crashes() {
                        c.clues.push_str(&format!("; RoALT's limits at the end: {}", s.limiter.at_end(&c.instance_id, c.pid)));
                        log::warn!(
                            "instance {} of account {} ended: {:?}, given up on after {} s (gone after {:?} ms), place {:?}, reason {:?}",
                            c.instance_id,
                            c.account_id,
                            c.kind,
                            c.uptime_ms / 1000,
                            c.died_after_ms,
                            c.place_id,
                            c.reason
                        );
                        let row = crate::storage::NewCrash {
                            instance_id: &c.instance_id,
                            account_id: c.account_id,
                            kind: c.kind,
                            at: c.at,
                            uptime_ms: c.uptime_ms,
                            reason: c.reason.as_deref(),
                            place_id: c.place_id,
                            log_path: c.log.as_ref().and_then(|p| p.to_str()),
                        };
                        if let Err(e) = s.db.add_crash(&row) {
                            log::warn!("could not record the end of instance {}: {e}", c.instance_id);
                        }
                        if !matches!(c.kind, CrashKind::Mem | CrashKind::Timed) {
                            let handle = handle.clone();
                            std::thread::spawn(move || {
                                let verdict = super::autopsy::report(&c);
                                match handle.state::<crate::App>().db.set_crash_verdict(&c.instance_id, verdict.code()) {
                                    Ok(()) => crate::commands::instances_changed(&handle),
                                    Err(e) => log::warn!("could not record the autopsy's verdict for instance {}: {e}", c.instance_id),
                                }
                            });
                        }
                    }
                    s.tracker.persist(&s.db, tick.is_multiple_of(10));
                    super::tuner::stamp();
                    (moved, s.tracker.take_rejoins(), throttle_moved, tuned)
                })
                .await
                .unwrap_or_else(|e| {
                    log::error!("tracker poll failed: {e}");
                    Default::default()
                });
                for t in &moved {
                    let (b, a) = (&t.before, &t.after);
                    if b.state != a.state || b.note != a.note {
                        let problem = a.state == InstanceState::Disconnected || a.note.as_ref().is_some_and(|n| *n != closed());
                        let level = if problem { log::Level::Warn } else { log::Level::Info };
                        let note = a.note.as_deref().unwrap_or("");
                        log::log!(level, "instance {} of account {}: {:?} -> {:?} {note}", a.id, a.account_id, b.state, a.state);
                        let bulk = &app.state::<crate::App>().bulk;
                        if a.note != b.note && a.note.as_ref().is_some_and(|n| *n == challenged()) {
                            crate::commands::client_sign_in(&app, &app.state::<crate::App>(), a.account_id, false);
                        }
                        if a.note != b.note && a.note.as_ref().is_some_and(|n| *n == auth_failed()) {
                            bulk.refused();
                        } else if a.state == InstanceState::InGame && b.state != InstanceState::InGame {
                            bulk.got_through();
                            super::rejoin::got_through(&app);
                            crate::commands::client_sign_in(&app, &app.state::<crate::App>(), a.account_id, true);
                        }
                    }
                }
                super::multi::note(&app, &moved);
                if moved.iter().any(|t| t.after.state == InstanceState::Exited && t.before.state != InstanceState::Exited) {
                    crate::commands::sweep_tray_copies(&app);
                }
                super::rejoin::handle(&app, rejoins);
                if !moved.is_empty() || throttle_moved {
                    crate::commands::instances_changed(&app);
                    crate::activity::transitions(&app, &moved);
                    crate::discord::transitions(&app, &moved);
                }
                super::rejoin::end_outage_if_idle(&app);
                for alert in tuned.alerts {
                    crate::discord::notify(&app, alert);
                }
                if tuned.view {
                    let _ = app.emit("tuner://changed", ());
                }
                if tuned.costs {
                    let _ = app.emit("tuner://costs", ());
                }
            }
        });
    }

    fn poll(&self, dir: Option<&Path>, procs: &dyn Procs, user_of: &dyn Fn(i64) -> Option<i64>, now: i64) -> Vec<Transition> {
        let mut work: Vec<Entry> = self.entries().iter().filter(|e| e.inst.state != InstanceState::Exited).cloned().collect();
        if work.is_empty() {
            return Vec::new();
        }
        let mut taken: Vec<u32> = work.iter().filter(|e| e.adopted).map(|e| e.inst.pid).collect();
        let mut taken_logs: Vec<PathBuf> = work.iter().filter_map(|e| e.log.clone()).collect();
        let all_btids: Vec<(String, i64)> = work.iter().filter(|e| e.btid != 0).map(|e| (e.inst.id.clone(), e.btid)).collect();
        let mut roblox = None;
        let mut logs = None;
        for e in &mut work {
            if !e.user_checked {
                e.expected_user = user_of(e.inst.account_id);
                e.user_checked = true;
            }
            let other_btids: Vec<i64> = all_btids.iter().filter(|(id, _)| *id != e.inst.id).map(|(_, b)| *b).collect();
            observe(e, dir, procs, &mut roblox, &mut logs, &mut taken, &mut taken_logs, &other_btids, now);
        }
        let mut entries = self.entries();
        let mut moved = Vec::new();
        for w in work {
            let Some(e) = entries.iter_mut().find(|e| e.inst.id == w.inst.id) else { continue };
            let closing = e.closing && (e.adopted || !w.adopted);
            let old = std::mem::replace(e, w);
            e.closing = closing;
            e.inst.rejoins = old.inst.rejoins;
            (e.inst.limits, e.inst.applied_limits) = (old.inst.limits, old.inst.applied_limits);
            e.inst.tuned = old.inst.tuned;
            (e.inst.anti_afk, e.inst.afk_at) = (old.inst.anti_afk, old.inst.afk_at);
            (e.inst.throttled, e.inst.micro, e.inst.micro_size, e.window_seen) = (old.inst.throttled, old.inst.micro, old.inst.micro_size, old.window_seen);
            (e.gave_up, e.relaunching, e.relaunch_at) = (old.gave_up, old.relaunching, old.relaunch_at);
            (e.inst.relaunching, e.inst.relaunch_problem) = (old.inst.relaunching, old.inst.relaunch_problem.clone());
            let had_game = old.in_game_at.is_some();
            (e.mem_strikes, e.mem_mb, e.mem_restart) = (old.mem_strikes, old.mem_mb, old.mem_restart);
            (e.timed, e.timed_restart, e.session_at) = (old.timed, old.timed_restart, old.session_at);
            e.played = old.played.clone();
            e.stuck_checked_at = old.stuck_checked_at;
            e.stuck_strikes = if e.log_grew_at == old.log_grew_at { old.stuck_strikes } else { 0 };
            if let Some(kind) = settle(e, now) {
                self.crashes.lock().unwrap_or_else(|e| e.into_inner()).push(ended(e, kind, now));
            }
            if e.inst != old.inst {
                moved.push(Transition { before: old.inst, after: e.inst.clone(), first_game: !had_game && e.in_game_at.is_some(), reason: e.facts.reason.clone() });
            }
        }
        prune(&mut entries);
        moved
    }
}

pub const SPOTS_KEY: &str = "layout_spots";

pub(crate) fn window_title(mode: WindowTitles, a: &AccountSummary, game: Option<&str>, streamer: bool) -> Option<String> {
    let name = match mode {
        WindowTitles::Off => return None,
        _ if streamer => crate::launcher::bulk::shown_name(a, true),
        WindowTitles::Alias => crate::launcher::bulk::name_of(a),
        WindowTitles::Username => a.username.clone(),
    };
    let cap = |t: &str| t.chars().take(60).collect::<String>();
    Some(match game {
        Some(g) => format!("{} · {} - Roblox", cap(&name), cap(g)),
        None => format!("{} - Roblox", cap(&name)),
    })
}

pub fn saved_spots(db: &crate::storage::Db) -> Vec<i64> {
    let spots: Vec<i64> = db.setting_value(SPOTS_KEY).ok().flatten().and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default();
    let accounts = db.accounts().unwrap_or_default();
    spots.into_iter().filter(|id| accounts.iter().any(|a| a.id == *id)).collect()
}

fn settings_or_default(s: &crate::App) -> crate::model::Settings {
    static SETTINGS_BAD: AtomicBool = AtomicBool::new(false);
    match s.db.settings() {
        Ok(v) => {
            SETTINGS_BAD.store(false, Ordering::Relaxed);
            v
        }
        Err(e) => {
            if !SETTINGS_BAD.swap(true, Ordering::Relaxed) {
                log::warn!("tracker: could not read settings, using defaults: {e}");
            }
            crate::model::Settings::default()
        }
    }
}

fn apply_launch_steps(handle: &AppHandle, s: &crate::App, v: &crate::model::Settings, clients: &[(String, u32, u64, Limits)], pid: u32) {
    let id = clients.iter().find(|(_, client_pid, ..)| *client_pid == pid).map(|(id, ..)| id.clone());
    let inst = id.as_deref().and_then(|id| s.tracker.get(id));
    let own = inst.as_ref().and_then(|i| s.db.account(i.account_id).ok()?.profile);
    let rule = inst.as_ref().and_then(|i| s.db.game_rule_for(i));
    let mine = crate::performance::layered(v, rule.as_ref(), own.as_ref());
    let full_quality = inst.as_ref().is_some_and(|i| super::limits::played(s).contains(&i.account_id));
    let size = (mine.micro_width, mine.micro_height);
    let (places, round) = match (full_quality, id.as_deref(), inst.as_ref()) {
        (false, Some(id), Some(inst)) => plan_layout(handle, s, v, Some((id, pid, inst.account_id))),
        _ => (Vec::new(), 0),
    };
    let layout_app = handle.clone();
    let in_layout = !full_quality && v.window_layout != WindowLayout::Off;
    let visible = matches!(process::main_window(pid), Some((_, false)));
    let tiny = id.filter(|id| !in_layout && visible && mine.tiny_on_launch && !full_quality && s.tracker.set_micro(id, Some(size)));
    let minimize = mine.minimize_on_launch && !full_quality;
    let mute = mine.mute_on_launch && !full_quality;
    log::info!("client {pid}: in a game; placing {} window(s), making it tiny: {}, minimizing it: {minimize}, muting it: {mute}", places.len(), tiny.is_some());
    // ShowWindow blocks while the client is busy.
    tauri::async_runtime::spawn_blocking(move || {
        do_places(&layout_app, places, 1, round);
        if let Some(id) = tiny
            && let Err(e) = super::window::micro(&id, pid, true, size)
        {
            log::debug!("instance {id}: not made tiny at launch: {e}");
        }
        if minimize {
            super::window::hide_on_launch(pid);
        }
        // Windows can carry one client's mute over to the next one.
        if !super::audio::set_mute(pid, mute) {
            log::info!("client {pid}: no audio session found to set muted: {mute}");
        }
    });
}

fn restore(app: &AppHandle) {
    let s = app.state::<crate::App>();
    if s.db.settings().is_ok_and(|v| v.keep_spots) {
        s.tracker.keep_spots(true, Some(saved_spots(&s.db)));
    }
    let saved: Vec<Saved> = match s.db.tracked() {
        Ok(rows) => rows
            .iter()
            .filter_map(|j| {
                serde_json::from_str(j)
                    .inspect_err(|e| {
                        log::warn!("a saved tracked client was dropped: {:?} error at {}:{}", e.classify(), e.line(), e.column())
                    })
                    .ok()
            })
            .collect(),
        Err(e) => return log::warn!("could not read the tracked clients: {e}"),
    };
    if saved.is_empty() {
        return;
    }
    *s.tracker.persisted.lock().unwrap_or_else(|e| e.into_inner()) = saved.clone();
    let total = saved.len();
    let roblox = with_unreadable(&saved, process::roblox_processes(), process::unreadable_client);
    let found = s.tracker.readopt(saved, &roblox, &super::limits::played(&s));
    let mut old = 0;
    for &(pid, t0) in &found {
        if super::limits::reset_followed(pid, t0) {
            s.limiter.mark_old_job(pid);
            old += 1;
        }
    }
    if old > 0 {
        s.tuner.old_caps(old, crate::commands::now_ms());
    }
    s.multi.adopt(&found);
    log::info!("following {} client(s) from before RoALT restarted", found.len());
    if total > found.len() {
        log::debug!("{} saved client(s) no longer running, dropped", total - found.len());
    }
    s.tracker.persist(&s.db, true);
}

fn with_unreadable(saved: &[Saved], mut roblox: Vec<ProcInfo>, is_unreadable: impl Fn(u32) -> bool) -> Vec<ProcInfo> {
    for s in saved {
        if !roblox.iter().any(|p| p.pid == s.inst.pid) && is_unreadable(s.inst.pid) {
            log::warn!("instance {}: process {} can't be read but is still running: following it again", s.inst.id, s.inst.pid);
            roblox.push(ProcInfo { pid: s.inst.pid, start_time: s.start_time });
        }
    }
    roblox
}

fn readoptable(s: &Saved, roblox: &[ProcInfo], entries: &[Entry]) -> bool {
    roblox.iter().any(|p| p.pid == s.inst.pid && p.start_time == s.start_time)
        && !entries.iter().any(|e| e.inst.id == s.inst.id || (e.inst.pid == s.inst.pid && e.inst.state != InstanceState::Exited))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Transition {
    pub before: Instance,
    pub after: Instance,
    pub first_game: bool,
    pub reason: Option<String>,
}

fn same_client(procs: &dyn Procs, pid: u32, t0: Option<u64>) -> bool {
    match (procs.start_time(pid), t0) {
        (Some(seen), Some(t0)) => seen == t0,
        (Some(_), None) => false,
        (None, _) => procs.unreadable_client(pid),
    }
}

fn client_of(e: &Entry) -> Option<(u32, u64)> {
    (e.adopted && e.alive).then_some((e.inst.pid, e.start_time?)).filter(|&(_, t0)| t0 != UNREAD_START)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Rejoin {
    pub from: String,
    pub account_id: i64,
    pub target: LaunchTarget,
    pub rejoins: u32,
    pub cause: CrashKind,
    pub fallback_place: bool,
    pub policy: Policy,
    pub last_server: Option<LaunchTarget>,
    pub rescue: Option<LaunchTarget>,
    pub outage: bool,
}

struct Sibling {
    target: LaunchTarget,
    place_id: i64,
    job_id: String,
}

fn rescue_target(target: &LaunchTarget, failed_job: Option<&str>, live: &[Sibling]) -> Option<LaunchTarget> {
    let same: Vec<_> = live.iter().filter(|s| s.target == *target && Some(s.job_id.as_str()) != failed_job).collect();
    let on = |s: &Sibling| same.iter().filter(|o| o.place_id == s.place_id && o.job_id == s.job_id).count();
    let (_, newest_of_most) = same.iter().enumerate().max_by_key(|(n, s)| (on(s), *n))?;
    Some(LaunchTarget::Server { place_id: newest_of_most.place_id, job_id: newest_of_most.job_id.clone() })
}

fn next_actions(e: &Entry, v: &crate::model::Settings, full_quality: bool) -> Vec<NextAction> {
    if e.inst.held || e.closing {
        return Vec::new();
    }
    let in_game = e.inst.state == InstanceState::InGame;
    let afk = (v.anti_afk.enabled && e.inst.anti_afk && in_game)
        .then(|| e.inst.afk_at.or(e.in_game_at))
        .flatten()
        .map(|since| super::afk::due_at(since, v.anti_afk.interval_min));
    let restart = e.restart_at.filter(|_| in_game);
    let close = (v.close_after_h > 0 && e.inst.state != InstanceState::Exited && !full_quality).then(|| e.session_at + i64::from(v.close_after_h) * 3_600_000);
    let mut next: Vec<NextAction> = [(NextKind::Relaunch, e.relaunch_at), (NextKind::AntiAfk, afk), (NextKind::Restart, restart), (NextKind::Close, close)]
        .into_iter()
        .filter_map(|(kind, at)| Some(NextAction { kind, at: at? }))
        .collect();
    next.sort_by_key(|n| n.at);
    next
}

fn schedule(starts: &[i64], after: i64, gap: i64, last: Option<i64>) -> Vec<i64> {
    let mut prev = last;
    starts
        .iter()
        .map(|&start| {
            let t = prev.map_or(start + after, |p| (start + after).max(p + gap));
            prev = Some(t);
            t
        })
        .collect()
}

// Roblox logs nothing when its window is closed by hand, so that looks like a crash.
pub fn wants_rejoin(inst: &Instance, facts: &LogFacts, hung: bool, by_itself: bool) -> Option<CrashKind> {
    if facts.left || facts.replaced {
        return None;
    }
    match inst.state {
        InstanceState::Exited if by_itself => {
            Some(if facts.disconnected { CrashKind::Disconnect } else { CrashKind::Crash })
        }
        InstanceState::Exited => None,
        _ if hung => inst.note.as_deref().is_none_or(|n| n == self::hung()).then_some(CrashKind::Hang),
        InstanceState::Disconnected if inst.note.is_none() => Some(CrashKind::Disconnect),
        _ => None,
    }
}

fn crash_kind(facts: &LogFacts, hung: bool, note: Option<&str>) -> Option<CrashKind> {
    if hung {
        Some(CrashKind::Hang)
    } else if facts.disconnected && !facts.left {
        Some(CrashKind::Disconnect)
    } else if note == Some(&*unexpected()) && !facts.left {
        Some(CrashKind::Crash)
    } else {
        None
    }
}

fn ended(e: &Entry, kind: CrashKind, now: i64) -> Ended {
    Ended {
        instance_id: e.inst.id.clone(),
        account_id: e.inst.account_id,
        kind,
        at: now,
        uptime_ms: (now - e.inst.started_at).max(0),
        reason: match kind {
            CrashKind::Hang => Some(hung()),
            CrashKind::Mem => Some(tr!("Commit size reached {mb} MB", mb = e.mem_mb)),
            CrashKind::Timed => Some(tr!("Restarted on its timer after {hours} h", hours = (now - e.inst.started_at).max(0) / 3_600_000)),
            _ => e.facts.reason.clone(),
        },
        place_id: e.inst.place_id,
        log: e.log.clone(),
        pid: e.inst.pid,
        started_at: e.inst.started_at,
        died_after_ms: e.died_at.map(|d| (d - e.inst.started_at).max(0)),
        clues: format!(
            "pid {}, reached a game: {}, tiny and hide done: {}, hung polls {}, followed directly: {}, last job known: {}, disconnected: {}, left: {}, human check: {}, refused sign-in: {}, replaced: {}, teleporting: {}, closing: {}, relaunches: {}",
            e.inst.pid,
            e.in_game_at.is_some(),
            e.window_seen,
            e.hung_polls,
            e.adopted,
            e.facts.job_id.is_some(),
            e.facts.disconnected,
            e.facts.left,
            e.facts.challenged,
            e.facts.auth_failed,
            e.facts.replaced,
            e.facts.teleporting,
            e.closing,
            e.inst.rejoins,
        ),
    }
}

impl Default for Tracker {
    fn default() -> Self {
        Self::new()
    }
}

trait Procs {
    fn start_time(&self, pid: u32) -> Option<u64>;
    fn roblox(&self) -> Vec<ProcInfo>;
    fn hung(&self, pid: u32) -> bool;
    fn unreadable_client(&self, pid: u32) -> bool;
}

struct Live;

impl Procs for Live {
    fn start_time(&self, pid: u32) -> Option<u64> {
        process::start_time(pid)
    }

    fn roblox(&self) -> Vec<ProcInfo> {
        process::roblox_processes()
    }

    fn hung(&self, pid: u32) -> bool {
        process::hung(pid)
    }

    fn unreadable_client(&self, pid: u32) -> bool {
        process::unreadable_client(pid)
    }
}

#[allow(clippy::too_many_arguments)]
fn observe(
    e: &mut Entry,
    dir: Option<&Path>,
    procs: &dyn Procs,
    roblox: &mut Option<Vec<ProcInfo>>,
    logs: &mut Option<Vec<logwatch::PlayerLog>>,
    taken: &mut Vec<u32>,
    taken_logs: &mut Vec<PathBuf>,
    other_btids: &[i64],
    now: i64,
) {
    let seen = procs.start_time(e.inst.pid);
    if e.start_time == Some(UNREAD_START) {
        e.start_time = seen;
    }
    let first = *e.start_time.get_or_insert(seen.unwrap_or(UNREAD_START));
    // None isn't always gone: Windows can refuse to read a client that runs on.
    let unreadable = seen.is_none() && procs.unreadable_client(e.inst.pid);
    e.alive = seen == Some(first) || unreadable;
    if unreadable && !e.unreadable_said {
        e.unreadable_said = true;
        log::warn!("instance {}: process {} can't be read but is still running: following it", e.inst.id, e.inst.pid);
    }
    if e.alive {
        e.died_at = None;
    } else {
        e.died_at.get_or_insert(now);
    }
    if !e.adopted && !e.alive {
        e.gone_at.get_or_insert(now);
    }
    if e.alive && e.adopted {
        e.hung_polls = if procs.hung(e.inst.pid) { e.hung_polls.saturating_add(1) } else { 0 };
    }
    let Some(dir) = dir else { return };
    let launched = UNIX_EPOCH.checked_add(Duration::from_millis(e.inst.started_at.max(0) as u64)).unwrap_or(UNIX_EPOCH);
    let after = first.max(u64::try_from(e.inst.started_at / 1000 - 1).unwrap_or(0));

    // Roblox's updater relaunched it: a newer log names the same tracker id (or user id).
    if !e.alive && e.adopted && may_appear(e, now) {
        let logs: &[logwatch::PlayerLog] = logs.get_or_insert_with(|| logwatch::player_logs(dir));
        let relaunch_log = logwatch::find_log_in(logs, e.btid, launched)
            .filter(|p| created_secs(p).is_some_and(|c| c > after + LOG_SKEW_SECS))
            .or_else(|| {
                e.expected_user
                    .and_then(|uid| logwatch::find_log_by_user(logs, uid, launched, taken_logs, other_btids))
                    .filter(|p| created_secs(p).is_some_and(|c| c > after + LOG_SKEW_SECS))
            });
        if let Some(path) = relaunch_log
            && let Some(created) = created_secs(&path)
            && let Some(p) = pick_client(roblox.get_or_insert_with(|| procs.roblox()), Some(created), after, taken)
        {
            log::info!("instance {}: rebound from process {} to {} (updater relaunch)", e.inst.id, e.inst.pid, p.pid);
            adopt(e, p, taken);
            if e.log.as_ref() != Some(&path) {
                taken_logs.push(path.clone());
                e.log = Some(path);
                e.offset = 0;
                e.facts = LogFacts::default();
            }
        }
    }
    if e.log.is_none() {
        let logs: &[logwatch::PlayerLog] = logs.get_or_insert_with(|| logwatch::player_logs(dir));
        e.log = logwatch::find_log_in(logs, e.btid, launched).or_else(|| {
            let uid = e.expected_user?;
            let path = logwatch::find_log_by_user(logs, uid, launched, taken_logs, other_btids)?;
            log::info!("instance {}: bound client log by user id {uid} (browser tracker id not in log)", e.inst.id);
            Some(path)
        });
        if let Some(path) = &e.log {
            taken_logs.push(path.clone());
        }
    }
    if !e.adopted
        && let Some(path) = &e.log
        && let Some(p) = pick_client(roblox.get_or_insert_with(|| procs.roblox()), created_secs(path), after, taken)
    {
        log::debug!("instance {}: adopted client process {} behind bootstrapper {}", e.inst.id, p.pid, e.inst.pid);
        adopt(e, p, taken);
    }
    if let Some(path) = &e.log {
        let (account, id) = (e.inst.account_id, &e.inst.id);
        let on_problem = |p: &str, n: usize| {
            let times = if n > 1 { format!(" (x{n})") } else { String::new() };
            log::info!(target: "roblox", "account {account} instance {id}: {p}{times}");
        };
        match logwatch::read_new(path, e.offset, &mut e.facts, on_problem) {
            Ok(offset) => {
                if offset > e.offset {
                    e.log_grew_at = now;
                }
                if offset > e.offset && e.died_at.is_some_and(|d| now - d >= WRITER_AFTER_MS) {
                    if e.writer_at.is_none() {
                        log::warn!("instance {}: process {} is gone but its log still grows: a client is running", e.inst.id, e.inst.pid);
                    }
                    e.writer_at = Some(now);
                }
                e.offset = offset;
            }
            Err(err) if e.log_warned => log::debug!("instance {}: client log not readable: {err}", e.inst.id),
            Err(err) => {
                e.log_warned = true;
                log::warn!("instance {}: client log not readable: {err}", e.inst.id);
            }
        }
    }
    if e.writer_at.is_some()
        && let Some(p) = pick_client(roblox.get_or_insert_with(|| procs.roblox()), e.log.as_deref().and_then(created_secs), after, taken)
    {
        log::info!("instance {}: rebound from process {} to {} (it writes its log)", e.inst.id, e.inst.pid, p.pid);
        adopt(e, p, taken);
    }
}

fn adopt(e: &mut Entry, p: ProcInfo, taken: &mut Vec<u32>) {
    e.inst.pid = p.pid;
    e.start_time = Some(p.start_time);
    e.adopted = true;
    e.alive = true;
    e.died_at = None;
    e.writer_at = None;
    e.loading_since = None;
    taken.push(p.pid);
}

fn pick_client(procs: &[ProcInfo], log_created: Option<u64>, after: u64, taken: &[u32]) -> Option<ProcInfo> {
    let c = log_created?;
    procs
        .iter()
        .filter(|p| {
            p.start_time >= after
                && !taken.contains(&p.pid)
                && p.start_time <= c.saturating_add(LOG_SKEW_SECS)
                && c <= p.start_time.saturating_add(LOG_STARTUP_SECS)
        })
        .min_by_key(|p| p.start_time.abs_diff(c))
        .cloned()
}

fn created_secs(path: &Path) -> Option<u64> {
    let created = std::fs::metadata(path)
        .and_then(|m| m.created())
        .inspect_err(|e| log::debug!("log creation time unreadable: {e}"))
        .ok()?;
    Some(created.duration_since(UNIX_EPOCH).ok()?.as_secs())
}

fn may_appear(e: &Entry, now: i64) -> bool {
    let closed = e.closing && (e.adopted || e.gone_at.is_some_and(|g| now - g >= BOOTSTRAPPER_GRACE_MS));
    e.in_game_at.is_none() && !closed && !e.facts.replaced && now - e.inst.started_at < REBIND_MS
}

const BOOTSTRAPPER_GRACE_MS: i64 = 5_000;

fn settle(e: &mut Entry, now: i64) -> Option<CrashKind> {
    if e.facts.in_game && e.in_game_at.is_none() {
        e.in_game_at = Some(now);
    }
    if !e.facts.teleporting {
        e.teleport_at = None;
        if !e.facts.in_game {
            e.teleport_failed = false;
        }
    } else if now - *e.teleport_at.get_or_insert(now) >= TELEPORT_MS {
        log::info!("instance {}: its teleport didn't reach a game in {} s", e.inst.id, TELEPORT_MS / 1000);
        e.facts.teleporting = false;
        e.teleport_at = None;
        e.teleport_failed = true;
    }
    if e.stuck_strikes >= STUCK_STRIKES && !e.facts.disconnected {
        e.facts.disconnected = true;
        e.facts.reason = Some(super::reasons::STUCK.into());
    }
    let written = !e.closing && e.writer_at.is_some_and(|w| now - w < WRITER_PROOF_MS);
    let ended = !e.alive && !may_appear(e, now) && !written;
    let (state, mut note) = state_of(&e.facts, e.log.is_some(), ended, e.closing, e.expected_user);
    let crash = match ended {
        true if e.closing && e.mem_restart => Some(CrashKind::Mem),
        true if e.closing && e.timed_restart => Some(CrashKind::Timed),
        true => crash_kind(&e.facts, e.hung(), note.as_deref()),
        false => None,
    };
    e.inst.sign_in_problem = note.as_ref().is_some_and(|n| *n == wrong_account() || *n == challenged() || *n == auth_failed());
    if !ended && e.hung() && note.is_none() {
        note = Some(hung());
    }
    if let Some(g) = e.gave_up.as_ref().filter(|_| !e.closing) {
        note = Some(g.clone());
    }
    e.by_itself = ended && note.as_deref() == Some(&*unexpected());
    e.inst.state = state;
    e.inst.note = note;
    e.inst.advice = matches!(state, InstanceState::Disconnected | InstanceState::Exited)
        .then_some(e.facts.reason.as_deref())
        .flatten()
        .and_then(super::reasons::advice);
    if matches!(state, InstanceState::Starting | InstanceState::Joining) {
        e.loading_since.get_or_insert(now);
    } else {
        e.loading_since = None;
    }
    if e.facts.place_id.is_some() {
        e.inst.place_id = e.facts.place_id;
    }
    if e.facts.job_id.is_some() {
        e.inst.job_id.clone_from(&e.facts.job_id);
    }
    if e.facts.adapter.is_some() {
        e.inst.gpu_adapter.clone_from(&e.facts.adapter);
    }
    if ended {
        e.inst.ended_at = Some(now);
    }
    crash
}

fn state_of(facts: &LogFacts, bound: bool, ended: bool, closing: bool, expected_user: Option<i64>) -> (InstanceState, Option<String>) {
    let problem = if facts.replaced {
        Some(replaced())
    } else if matches!((facts.user_id, expected_user), (Some(got), Some(want)) if got != want) {
        Some(wrong_account())
    } else if facts.challenged {
        Some(challenged())
    } else if facts.auth_failed {
        Some(auth_failed())
    } else {
        None
    };
    if ended {
        let note = if closing { closed() } else { problem.unwrap_or_else(unexpected) };
        return (InstanceState::Exited, Some(note));
    }
    let state = if facts.teleporting {
        InstanceState::Joining
    } else if facts.disconnected {
        InstanceState::Disconnected
    } else if facts.in_game {
        InstanceState::InGame
    } else if bound {
        InstanceState::Joining
    } else {
        InstanceState::Starting
    };
    (state, problem)
}

fn prune(entries: &mut Vec<Entry>) {
    loop {
        let ended = entries.iter().enumerate().filter(|(_, e)| e.inst.state == InstanceState::Exited && e.relaunching.is_none() && e.played.place.is_none());
        if ended.clone().count() <= MAX_ENDED {
            return;
        }
        let Some((i, _)) = ended.min_by_key(|(_, e)| e.inst.ended_at) else { return };
        entries.remove(i);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::InstanceState::*;

    impl Tracker {
        fn still_wants_rejoin(&self, id: &str) -> bool {
            self.entries().iter().any(|e| e.inst.id == id && !e.closing && e.cause().is_some())
        }
    }

    const WRONG_ACCOUNT: &str = "Signed in as another account";

    #[test]
    fn the_layout_preview_changes_nothing() {
        let t = Tracker::new();
        t.set_slots(vec![4], false);
        let (seen, _) = t.preview_slots(&[1, 2]);
        assert_eq!(seen, [1, 2], "nothing runs: slot 0 is free again and the batch follows the list");
        assert_eq!(*t.slots(), [4], "the real slots are untouched");
        t.reserve_slots(&[1, 2], true);
        assert_eq!(*t.slots(), seen, "a real batch gets what the preview showed");
    }

    #[test]
    fn the_layout_preview_marks_only_started_clients_running() {
        let t = Tracker::new();
        t.reserve_slots(&[1, 2], true);
        let (seen, running) = t.preview_slots(&[3]);
        assert_eq!(seen, [1, 2, 3], "the batch still starting keeps its slots");
        assert!(running.is_empty(), "none of its accounts has a client yet");
    }

    #[test]
    fn a_batch_keeps_its_slots_until_it_ends() {
        let t = Tracker::new();
        t.reserve_slots(&[1, 2, 3], true);
        assert_eq!(t.slot_of(9), (3, 4), "a launch during the batch goes after it, not into a pending slot");
        t.end_batch_slots();
        assert!(t.slots().is_empty(), "none of them started: their slots go");
        t.set_slots(vec![7, 8], true);
        assert_eq!((t.slot_of(8), t.fit_n.load(Ordering::Relaxed)), ((1, 2), 2), "Tile's order is the layout's");
    }

    #[test]
    fn layout_slots_follow_the_list() {
        let none = |_| false;
        let mut s = Vec::new();
        reserve(&mut s, &[5, 3, 9], &none);
        assert_eq!(s, [5, 3, 9], "list order, not load order");
        let live = |a| a == 5 || a == 9;
        reserve(&mut s, &[9, 7], &live);
        assert_eq!(s, [5, 7, 9]);
        let only5 = |a| a == 5;
        reserve(&mut s, &[], &only5);
        assert_eq!(s, [5]);
        reserve(&mut s, &[], &none);
        assert!(s.is_empty(), "nothing running: no slots");
    }

    #[test]
    fn kept_spots_stay_with_their_account() {
        let t = Tracker::new();
        t.keep_spots(true, Some(vec![5, 3, 9]));
        t.reserve_slots(&[9, 7], false);
        assert_eq!(*t.slots(), [5, 3, 9, 7], "nothing runs, yet every spot stays; a new account goes last");
        assert_eq!(t.slot_of(3), (1, 4));
        t.set_slots(vec![7, 5], true);
        assert_eq!(*t.slots(), [7, 5, 3, 9], "Tile's order first, the remembered rest after");
        t.keep_spots(false, None);
        t.reserve_slots(&[], false);
        assert!(t.slots().is_empty(), "forgotten once off");
    }
    const CHALLENGED: &str = "Roblox wants a human check";
    const UNEXPECTED: &str = "Closed unexpectedly";
    const HUNG: &str = "Not responding";
    const BTID: i64 = 5_550_001;
    const USER: i64 = 261;

    struct Fake(Mutex<Vec<ProcInfo>>, Mutex<Vec<u32>>, Mutex<Vec<u32>>);

    impl Fake {
        fn new(procs: &[(u32, u64)]) -> Fake {
            let f = Fake(Mutex::new(Vec::new()), Mutex::new(Vec::new()), Mutex::new(Vec::new()));
            f.set(procs);
            f
        }

        fn set(&self, procs: &[(u32, u64)]) {
            *self.0.lock().unwrap() = procs.iter().map(|&(pid, start_time)| ProcInfo { pid, start_time }).collect();
        }

        fn set_hung(&self, pids: &[u32]) {
            *self.1.lock().unwrap() = pids.to_vec();
        }

        fn set_unreadable(&self, pids: &[u32]) {
            *self.2.lock().unwrap() = pids.to_vec();
        }
    }

    impl Procs for Fake {
        fn start_time(&self, pid: u32) -> Option<u64> {
            self.0.lock().unwrap().iter().find(|p| p.pid == pid).map(|p| p.start_time)
        }

        fn roblox(&self) -> Vec<ProcInfo> {
            self.0.lock().unwrap().clone()
        }

        fn unreadable_client(&self, pid: u32) -> bool {
            self.2.lock().unwrap().contains(&pid)
        }

        fn hung(&self, pid: u32) -> bool {
            self.1.lock().unwrap().contains(&pid)
        }
    }

    fn now_ms() -> i64 {
        crate::commands::now_ms()
    }

    fn info(pid: u32, started_at: i64, via_bootstrapper: bool) -> LaunchInfo {
        LaunchInfo { account_id: 1, pid, browser_tracker_id: BTID, place_id: Some(1818), started_at, via_bootstrapper, warning: None, fps_cap: None, fps_in_force: None, fps_source: Default::default(), pid_start: None, universe_id: None, gpu: None }
    }

    fn target() -> LaunchTarget {
        LaunchTarget::Place { place_id: 1818, launch_data: None }
    }

    #[test]
    fn a_tuner_pick_shows_as_its_source_and_never_lands_in_the_explicit_cap() {
        let t = Tracker::new();
        let picked = LaunchInfo { fps_in_force: Some(20), fps_source: crate::model::FpsSource::Tuner, ..info(950, 1, false) };
        let i = t.register(&picked, target());
        assert_eq!((i.fps_cap, i.fps_in_force, i.fps_source), (None, Some(20), crate::model::FpsSource::Tuner));
    }

    #[test]
    fn newest_closable_takes_the_latest_start_left() {
        let t = Tracker::new();
        assert_eq!(t.newest_closable(&[], &[]), None);
        let [one, three, two] = [(901, 1), (903, 3), (902, 2)].map(|(pid, at)| t.register(&info(pid, at, false), target()).id);
        assert_eq!(t.newest_closable(&[], &[]).as_deref(), Some(three.as_str()));
        assert_eq!(t.newest_closable(std::slice::from_ref(&three), &[]).as_deref(), Some(two.as_str()));
        t.mark_closing(&two);
        t.entries().iter_mut().find(|e| e.inst.id == three).unwrap().inst.state = Exited;
        assert_eq!(t.newest_closable(&[], &[]).as_deref(), Some(one.as_str()), "not one closing or gone");
        assert_eq!(t.newest_closable(&[], &[1]), None, "not a kept account's");
    }

    #[test]
    fn live_client_per_account() {
        let t = Tracker::new();
        let id = t.register(&info(900, now_ms(), false), target()).id;
        assert!(t.has_live_client(1) && !t.has_live_client(2));
        assert!(t.claim(1).is_none(), "a running account can't be claimed");
        let claim = t.claim(2).unwrap();
        assert!(t.claim(2).is_none(), "nor one being launched");
        drop(claim);
        assert!(t.claim(2).is_some());
        t.entries().iter_mut().find(|e| e.inst.id == id).unwrap().inst.state = Disconnected;
        assert!(!t.has_live_client(1) && t.claim(1).is_some());
    }

    #[test]
    fn a_client_taken_over_is_timed_from_then() {
        let t = Tracker::new();
        let start = now_ms();
        t.register(&LaunchInfo { pid_start: Some(50), ..info(900, start, false) }, target());
        let mut entries = t.entries();
        let e = &mut entries[0];
        settle(e, start);
        let later = start + 100_000;
        adopt(e, ProcInfo { pid: 901, start_time: 60 }, &mut Vec::new());
        settle(e, later);
        assert!(e.runs_free(later + REBIND_MS - 1), "its whole load is free");
        assert!(!e.runs_free(later + REBIND_MS));
    }

    #[test]
    fn playtime_counts_in_game_time_and_caps_gaps() {
        let mut p = Played::default();
        assert_eq!(p.step(None, 0, false), None, "not in a game: nothing");
        assert_eq!(p.step(Some(7), 1_000, false), None, "the first poll in a game only starts counting");
        assert_eq!(p.step(Some(7), 2_000, false), None);
        assert_eq!(p.step(Some(7), 3_000, true), Some((7, 2_000)), "a flush hands out what was counted");
        assert_eq!(p.step(Some(7), 3_603_000, false), None, "an hour asleep...");
        assert_eq!(p.step(Some(7), 3_604_000, true), Some((7, PLAY_GAP_MAX_MS + 1_000)), "...counts 5 s");
        assert_eq!(p.step(Some(7), 3_605_000, false), None);
        assert_eq!(p.step(Some(9), 3_606_000, false), Some((7, 1_000)), "a new place hands out the old one's");
        assert_eq!(p.step(Some(9), 3_607_000, false), None);
        assert_eq!(p.step(None, 3_608_000, false), Some((9, 1_000)), "leaving the game hands it out");
        assert_eq!(p.step(None, 3_609_000, true), None, "nothing left");
    }

    #[test]
    fn loading_hung_and_full_quality_clients_run_free() {
        let t = Tracker::new();
        let start = now_ms();
        let a = t.register(&LaunchInfo { pid_start: Some(50), ..info(900, start, false) }, target()).id;
        let free = |now| t.free(&[], now);
        let set = |f: &dyn Fn(&mut Entry)| f(t.entries().iter_mut().find(|e| e.inst.id == a).unwrap());
        let settled = |now| set(&|e| _ = settle(e, now));
        assert!(free(start).is_empty(), "not seen by a poll yet");

        settled(start);
        assert_eq!(free(start + REBIND_MS - 1), std::slice::from_ref(&a));
        assert!(free(start + REBIND_MS).is_empty(), "stuck loading: limited again");
        assert!(t.first_loading(start) && t.first_loading(start + REBIND_MS - 1), "a first load shields the others");
        assert!(!t.first_loading(start + REBIND_MS));
        set(&|e| e.inst.held = true);
        assert!(!t.first_loading(start), "held: no shield");
        set(&|e| e.inst.held = false);

        set(&|e| e.facts.in_game = true);
        settled(start + 200_000);
        assert_eq!(t.get(&a).unwrap().state, InGame);
        assert!(free(start + 200_000).is_empty());
        assert!(!t.first_loading(start + 200_000), "in a game: no shield");

        let tp = start + 3_600_000;
        set(&|e| e.facts.teleporting = true);
        settled(tp);
        assert_eq!(t.get(&a).unwrap().state, Joining);
        assert!(!t.first_loading(tp), "a teleport isn't a first load");
        assert_eq!(free(tp + TELEPORT_MS - 1), std::slice::from_ref(&a));
        assert!(free(tp + TELEPORT_MS).is_empty());
        settled(tp + TELEPORT_MS);
        assert_eq!(t.get(&a).unwrap().state, InGame, "the teleport gave up");
        assert!(free(tp + TELEPORT_MS).is_empty());

        let later = tp + 100_000;
        set(&|e| e.hung_polls = HANG_FREE_POLLS - 1);
        assert!(free(later).is_empty());
        set(&|e| e.hung_polls = HANG_FREE_POLLS);
        assert_eq!(free(later), std::slice::from_ref(&a));
        set(&|e| e.hung_polls = 0);

        assert_eq!(t.free(&[1], later), std::slice::from_ref(&a), "Full quality");
        assert!(t.free(&[2], later).is_empty(), "another account");
    }

    #[test]
    fn each_client_is_handed_out_once_when_it_reaches_a_game() {
        let t = Tracker::new();
        let a = t.register(&LaunchInfo { pid_start: Some(50), ..info(900, now_ms(), false) }, target()).id;
        let b = t.register(&LaunchInfo { pid_start: Some(60), ..info(901, now_ms(), true) }, target()).id;
        assert_eq!(t.first_in_game(&|_| true), Vec::<u32>::new(), "still loading: left alone");
        t.entries().iter_mut().for_each(|e| e.inst.state = InGame);
        assert_eq!(t.first_in_game(&|_| false), Vec::<u32>::new(), "no window yet");
        assert_eq!(t.first_in_game(&|_| true), [900], "a bootstrapper isn't the client");
        assert_eq!(t.first_in_game(&|_| true), Vec::<u32>::new(), "once");
        t.entries().iter_mut().find(|e| e.inst.id == b).unwrap().adopted = true;
        assert_eq!(t.first_in_game(&|_| true), [901]);
        assert!(t.set_micro(&a, Some((320, 240))) && t.get(&a).unwrap().micro);
        assert_eq!(t.get(&a).unwrap().micro_size, Some((320, 240)));
        assert!(!t.set_micro("nope", Some((320, 240))));
    }

    #[test]
    fn a_client_the_user_plays_keeps_its_window() {
        let t = Tracker::new();
        t.register_played(&LaunchInfo { pid_start: Some(50), ..info(900, now_ms(), false) }, target());
        t.entries().iter_mut().for_each(|e| e.inst.state = InGame);
        assert_eq!(t.first_in_game(&|_| true), Vec::<u32>::new(), "no minimize, tiny, mute or layout");
        assert_eq!(t.clients().len(), 1, "followed all the same");
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("roalt-tracker-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn append(path: &Path, msgs: &[String]) {
        use std::io::Write;
        let mut f = std::fs::File::options().create(true).append(true).open(path).unwrap();
        for m in msgs {
            writeln!(f, "2026-10-19T09:08:03.437Z,0.437181,0a50,6,Info {m}").unwrap();
        }
    }

    fn btid_line(btid: i64) -> String {
        format!("[FLog::LogWin32BTId] LogWin32BTId, App, web launch, websiteBTId is {btid}")
    }

    fn join_lines(user: i64) -> Vec<String> {
        vec![
            "[FLog::Output] ! Joining game '0d6c3f4e-5b2a-4c1d-9e8f-7a6b5c4d3e2f' place 1818 at 10.9.2.90".into(),
            format!("[FLog::GameJoinLoadTime] Report game_join_loadtime: placeid:1818, join_time:0.68, userid:{user},"),
        ]
    }

    fn replicator() -> String {
        "[FLog::Network] Replicator created: 000000007A26CF00".into()
    }

    fn user_of(_: i64) -> Option<i64> {
        Some(USER)
    }

    fn state(t: &Tracker, id: &str) -> (InstanceState, Option<String>, u32) {
        let i = t.get(id).unwrap();
        (i.state, i.note, i.pid)
    }

    fn note(s: &str) -> Option<String> {
        Some(s.into())
    }

    #[test]
    fn states_from_facts() {
        let f = |set: fn(&mut LogFacts)| {
            let mut f = LogFacts::default();
            set(&mut f);
            f
        };
        let none = LogFacts::default();
        let in_game = f(|f| f.in_game = true);
        assert_eq!(state_of(&none, false, false, false, Some(USER)), (Starting, None));
        assert_eq!(state_of(&none, true, false, false, Some(USER)), (Joining, None));
        assert_eq!(state_of(&in_game, true, false, false, Some(USER)), (InGame, None));
        let dropped = f(|f| {
            f.in_game = true;
            f.disconnected = true;
        });
        assert_eq!(state_of(&dropped, true, false, false, Some(USER)), (Disconnected, None));

        let other = f(|f| f.user_id = Some(USER + 1));
        assert_eq!(state_of(&other, true, false, false, Some(USER)), (Joining, note("Signed in as another account")));
        assert_eq!(state_of(&other, true, false, false, None), (Joining, None));
        assert_eq!(state_of(&f(|f| f.user_id = Some(USER)), true, false, false, Some(USER)), (Joining, None));
        let challenged = f(|f| f.challenged = true);
        assert_eq!(state_of(&challenged, true, false, false, Some(USER)), (Joining, note("Roblox wants a human check")));
        let mut refused = LogFacts::default();
        refused.auth_failed = true;
        assert_eq!(state_of(&refused, true, false, false, Some(USER)), (Joining, note("Roblox refused the sign-in (error 403)")));
        assert_eq!(state_of(&refused, true, true, false, Some(USER)), (Exited, note("Roblox refused the sign-in (error 403)")));
        assert_eq!(state_of(&refused, true, true, true, Some(USER)), (Exited, note("Closed")));

        let teleport = f(|f| (f.in_game, f.teleporting, f.disconnected) = (true, true, true));
        assert_eq!(state_of(&teleport, true, false, false, Some(USER)), (Joining, None), "not a disconnect");
        let failed = f(|f| (f.in_game, f.disconnected) = (true, true));
        assert_eq!(state_of(&failed, true, false, false, Some(USER)), (Disconnected, None));

        let replaced = f(|f| f.replaced = true);
        assert_eq!(state_of(&replaced, true, true, false, Some(USER)), (Exited, note("Replaced by another Roblox client")));
        assert_eq!(state_of(&replaced, true, true, true, Some(USER)), (Exited, note("Closed")));
        assert_eq!(state_of(&in_game, true, true, false, Some(USER)), (Exited, note("Closed unexpectedly")));
        assert_eq!(state_of(&in_game, true, true, true, Some(USER)), (Exited, note("Closed")));
        assert_eq!(state_of(&other, true, true, false, Some(USER)), (Exited, note("Signed in as another account")));
        assert_eq!(state_of(&challenged, false, true, false, Some(USER)), (Exited, note("Roblox wants a human check")));
    }

    #[test]
    fn lists_running_first_and_keeps_30_ended() {
        let t = Tracker::new();
        let ids: Vec<String> = (0..40).map(|n| t.register(&info(100 + n, 1_000 + n as i64, false), target()).id).collect();
        {
            let mut v = t.entries();
            for (n, e) in v.iter_mut().enumerate().take(35) {
                e.inst.state = Exited;
                e.inst.ended_at = Some(if n == 0 { 99_999 } else { 5_000 + n as i64 });
            }
            prune(&mut v);
        }
        let list = t.list();
        assert_eq!(list.len(), 35);
        let running: Vec<&str> = list[..5].iter().map(|i| i.id.as_str()).collect();
        assert_eq!(running, ids[35..].iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(list[5].id, ids[0]);
        assert_eq!(list[6].id, ids[34]);
        assert_eq!(list.last().unwrap().id, ids[6]);

        t.mark_closing(&ids[0]);
        assert!(!t.entries().iter().any(|e| e.closing));
        t.clear_ended();
        assert_eq!(t.list().len(), 5);
    }

    #[test]
    fn follows_a_client_from_start_to_exit() {
        let dir = temp_dir();
        let t = Tracker::new();
        let start = now_ms();
        let secs = (start / 1000) as u64;
        let id = t.register(&info(100, start, false), target()).id;
        let procs = Fake::new(&[(100, secs)]);
        let poll = |now: i64| t.poll(Some(&dir), &procs, &user_of, now);

        assert!(poll(start + 1_000).is_empty());
        assert_eq!(state(&t, &id), (Starting, None, 100));

        let log = dir.join("0.744.0.7441080_20261024T120000Z_Player_ABCDE_last.log");
        append(&dir.join("0.744.0.7441080_20261024T120000Z_Player_ABCDE_CrashHandler_last.log"), &[btid_line(BTID)]);
        append(&log, &[btid_line(BTID)]);
        assert!(!poll(start + 2_000).is_empty());
        assert_eq!(state(&t, &id), (Joining, None, 100));
        assert!(poll(start + 3_000).is_empty());

        append(&log, &join_lines(USER));
        append(&log, &[replicator()]);
        assert!(!poll(start + 4_000).is_empty());
        let i = t.get(&id).unwrap();
        assert_eq!((i.state, i.job_id.as_deref(), i.place_id), (InGame, Some("0d6c3f4e-5b2a-4c1d-9e8f-7a6b5c4d3e2f"), Some(1818)));
        assert_eq!(t.afk_clients().iter().map(|c| (c.pid, c.since)).collect::<Vec<_>>(), [(100, start + 4_000)]);
        t.mark_afk(&id, start + 4_500);
        assert_eq!(t.afk_clients()[0].since, start + 4_500);
        assert!(t.set_anti_afk(&id, false) && t.afk_clients().is_empty());

        append(&log, &["[FLog::Network] Disconnection Notification. Reason: 267".into()]);
        let moved = poll(start + 5_000);
        assert_eq!(moved.iter().map(|m| (m.before.state, m.after.state)).collect::<Vec<_>>(), [(InGame, Disconnected)]);
        assert_eq!(state(&t, &id).0, Disconnected);
        assert_eq!(t.get(&id).map(|i| (i.anti_afk, i.afk_at)), Some((false, Some(start + 4_500))));

        procs.set(&[]);
        assert!(!poll(start + 6_000).is_empty());
        assert_eq!(state(&t, &id), (Exited, note("Closed unexpectedly"), 100));
        assert_eq!(t.get(&id).unwrap().ended_at, Some(start + 6_000));
        assert!(poll(start + 7_000).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_quiet_client_roblox_says_is_out_of_a_server_is_stuck() {
        const MIN: i64 = 60_000;
        let dir = temp_dir();
        let t = Tracker::new();
        let start = now_ms();
        let id = t.register(&info(100, start, false), target()).id;
        let procs = Fake::new(&[(100, (start / 1000) as u64)]);
        let poll = |now: i64| t.poll(Some(&dir), &procs, &user_of, now);
        let log = dir.join("0.744.0.7441080_20261024T120000Z_Player_ABCDE_last.log");
        append(&log, &[btid_line(BTID)]);
        append(&log, &join_lines(USER));
        append(&log, &[replicator()]);
        poll(start + 1_000);
        assert_eq!(state(&t, &id).0, InGame);
        let picked = |now: i64| t.stuck_candidates(now).into_iter().map(|c| c.0).collect::<Vec<_>>();
        assert!(picked(start + 5 * MIN).is_empty(), "under 5 min in a game");
        let at = start + 6 * MIN;
        assert_eq!(picked(at), std::slice::from_ref(&id));
        type Skip = (&'static str, fn(&mut Entry));
        let skips: [Skip; 4] = [
            ("teleporting", |e| e.facts.teleporting = true),
            ("held", |e| e.inst.held = true),
            ("closing", |e| e.closing = true),
            ("log grew under 3 min ago", |e| e.log_grew_at += 4 * MIN),
        ];
        for (why, skip) in skips {
            let kept = t.entries()[0].clone();
            skip(&mut t.entries()[0]);
            assert!(picked(at).is_empty(), "{why}");
            t.entries()[0] = kept;
        }
        let strikes = || t.entries()[0].stuck_strikes;

        t.stuck_seen(&id, PresenceKind::Online, at);
        assert_eq!(strikes(), 1);
        assert!(picked(at + MIN).is_empty(), "checked under 2 min ago");
        append(&log, &["[FLog::Output] still playing".into()]);
        poll(at + MIN);
        assert_eq!((strikes(), state(&t, &id).0), (0, InGame), "a log line resets the strikes");

        let at = at + 5 * MIN;
        t.stuck_seen(&id, PresenceKind::Unknown, at);
        assert_eq!(strikes(), 0, "an unknown presence doesn't count");
        t.stuck_seen(&id, PresenceKind::Online, at);
        t.stuck_seen(&id, PresenceKind::InGame, at);
        assert_eq!(strikes(), 0, "in a game resets");
        t.stuck_seen(&id, PresenceKind::Online, at);
        poll(at + 1_000);
        assert_eq!(state(&t, &id).0, InGame, "one strike isn't enough");
        t.stuck_seen(&id, PresenceKind::Offline, at + 2 * MIN);
        let moved = poll(at + 2 * MIN + 1_000);
        assert_eq!(moved.iter().map(|m| (m.before.state, m.after.state)).collect::<Vec<_>>(), [(InGame, Disconnected)]);
        assert_eq!(moved[0].reason.as_deref(), Some(super::super::reasons::STUCK));
        assert!(t.get(&id).unwrap().advice.is_some());
        assert_eq!(t.take_rejoins().iter().map(|r| r.cause).collect::<Vec<_>>(), [CrashKind::Disconnect]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn notes_the_wrong_account_and_a_requested_close() {
        let dir = temp_dir();
        let t = Tracker::new();
        let start = now_ms();
        let id = t.register(&info(100, start, false), target()).id;
        let procs = Fake::new(&[(100, (start / 1000) as u64)]);
        let log = dir.join("0.744.0.7441080_20261024T120000Z_Player_ABCDE_last.log");
        append(&log, &[btid_line(BTID)]);
        append(&log, &join_lines(USER + 1));
        t.poll(Some(&dir), &procs, &user_of, start + 1_000);
        assert_eq!(state(&t, &id), (Joining, note("Signed in as another account"), 100));

        t.mark_closing(&id);
        procs.set(&[]);
        t.poll(Some(&dir), &procs, &user_of, start + 2_000);
        assert_eq!(state(&t, &id), (Exited, note("Closed"), 100));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn readopts_only_the_same_running_client() {
        let old = Tracker::new();
        let start = now_ms();
        let a = old.register(&LaunchInfo { pid_start: Some(50), ..info(900, start, false) }, target()).id;
        old.register(&LaunchInfo { pid_start: Some(60), ..info(901, start, true) }, target());
        old.entries()[0].offset = 4_096;
        old.entries()[0].facts.in_game = true;
        old.entries()[0].in_game_at = Some(start + 9);
        assert!(old.set_limits(&a, Limits { cpu_cap: Some(20), ..Limits::default() }).is_some() && old.set_anti_afk(&a, false));
        let saved = old.saved();
        assert_eq!(saved.len(), 1);
        let json = serde_json::to_string(&saved).unwrap();
        let saved: Vec<Saved> = serde_json::from_str(&json).unwrap();
        assert_eq!(saved, old.saved(), "JSON round trip");

        let p = |pid, start_time| ProcInfo { pid, start_time };
        let fresh = Tracker::new();
        assert!(readoptable(&saved[0], &[p(900, 50)], &fresh.entries()));
        assert!(!readoptable(&saved[0], &[], &fresh.entries()), "gone");
        assert!(!readoptable(&saved[0], &[p(900, 51)], &fresh.entries()), "pid reused");
        assert!(!readoptable(&saved[0], &[p(900, 50)], &old.entries()), "already followed");

        assert_eq!(fresh.readopt(saved.clone(), &[p(900, 50)], &[]), [(900, 50)]);
        assert_eq!(fresh.readopt(saved, &[p(900, 50)], &[]), [], "not twice");
        let e = fresh.entries()[0].clone();
        assert_eq!((e.offset, e.facts.in_game, e.in_game_at, e.window_seen), (4_096, true, Some(start + 9), true));
        assert_eq!(fresh.get(&a), old.get(&a), "the UI sees it as before");
        assert_eq!(fresh.clients().len(), 1, "limits apply to it again");
    }

    #[test]
    fn a_client_that_cant_be_read_is_followed_again_after_a_restart() {
        let old = Tracker::new();
        old.register(&LaunchInfo { pid_start: Some(50), ..info(900, now_ms(), false) }, target());
        let saved = old.saved();
        let p = |pid, start_time| ProcInfo { pid, start_time };
        assert!(with_unreadable(&saved, vec![], |_| false).is_empty(), "gone");
        assert_eq!(with_unreadable(&saved, vec![], |pid| pid == 900), [p(900, 50)], "at its saved start time");
        assert_eq!(with_unreadable(&saved, vec![p(900, 51)], |_| true), [p(900, 51)], "readable: another process took the pid");
        let fresh = Tracker::new();
        assert_eq!(fresh.readopt(saved.clone(), &with_unreadable(&saved, vec![], |_| true), &[]), [(900, 50)]);
    }

    #[test]
    fn a_reused_pid_is_not_the_client() {
        let t = Tracker::new();
        let start = now_ms();
        let id = t.register(&info(100, start, false), target()).id;
        let procs = Fake::new(&[(100, 10)]);
        t.poll(None, &procs, &user_of, start + 1_000);
        procs.set(&[(100, 20)]);
        t.poll(None, &procs, &user_of, start + 121_000);
        assert_eq!(state(&t, &id).0, Exited);
    }

    #[cfg(windows)]
    fn old_log(path: &Path, secs: u64) {
        use std::os::windows::fs::FileTimesExt;
        let times = std::fs::FileTimes::new()
            .set_created(UNIX_EPOCH + Duration::from_secs(secs))
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(2));
        std::fs::File::options().write(true).open(path).unwrap().set_times(times).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn rebinds_after_an_updater_relaunch() {
        let dir = temp_dir();
        let t = Tracker::new();
        let start = now_ms() - 10_000;
        let secs = (start / 1000) as u64;
        let id = t.register(&info(100, start, false), target()).id;
        let other = t.register(&LaunchInfo { browser_tracker_id: BTID + 1, ..info(300, start, false) }, target()).id;
        let procs = Fake::new(&[(100, secs), (300, secs)]);
        let poll = |now: i64| t.poll(Some(&dir), &procs, &user_of, now);

        let old = dir.join("0.743.0.7431134_20261024T120000Z_Player_AAAAA_last.log");
        append(&old, &[btid_line(BTID), "[FLog::UpdateController] Update check thread: updateRequired TRUE".into()]);
        old_log(&old, secs);
        poll(start + 1_000);
        assert_eq!(state(&t, &id), (Joining, None, 100));

        procs.set(&[(300, secs)]);
        poll(start + 2_000);
        assert_eq!(state(&t, &id), (Joining, None, 100));

        let new = dir.join("0.744.0.7441080_20261024T120010Z_Player_BBBBB_last.log");
        append(&new, &[btid_line(BTID)]);
        append(&new, &join_lines(USER));
        procs.set(&[(300, secs), (200, secs + 10)]);
        poll(start + 12_000);
        assert_eq!(state(&t, &id), (Joining, None, 200));
        append(&new, &[replicator()]);
        poll(start + 13_000);
        assert_eq!(state(&t, &id), (InGame, None, 200));
        assert_eq!(state(&t, &other), (Starting, None, 300));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn the_dead_clients_own_log_is_not_a_relaunch() {
        let dir = temp_dir();
        let t = Tracker::new();
        let start = now_ms() - 10_000;
        let secs = (start / 1000) as u64;
        let id = t.register(&info(100, start, false), target()).id;
        let procs = Fake::new(&[(100, secs)]);
        t.poll(Some(&dir), &procs, &user_of, start + 1_000);

        let own = dir.join("0.743.0.7431134_20261024T120000Z_Player_AAAAA_last.log");
        append(&own, &[btid_line(BTID)]);
        old_log(&own, secs);
        procs.set(&[(400, secs + 1)]);
        t.poll(Some(&dir), &procs, &user_of, start + 2_000);
        assert_eq!(state(&t, &id), (Joining, None, 100));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn in_game_client(dir: &Path, start: i64) -> (Tracker, String, Fake, PathBuf) {
        let t = Tracker::new();
        let id = t.register(&info(100, start, false), target()).id;
        let procs = Fake::new(&[(100, (start / 1000) as u64)]);
        let log = dir.join("0.744.0.7441080_20261024T120000Z_Player_ABCDE_last.log");
        append(&log, &[btid_line(BTID)]);
        append(&log, &join_lines(USER));
        append(&log, &["[FLog::Network] Replicator created".to_owned()]);
        t.poll(Some(dir), &procs, &user_of, start + 1_000);
        assert_eq!(state(&t, &id), (InGame, None, 100));
        (t, id, procs, log)
    }

    #[test]
    fn a_client_that_cant_be_read_but_runs_isnt_closed() {
        let dir = temp_dir();
        let start = now_ms() - 600_000;
        let (t, id, procs, _) = in_game_client(&dir, start);
        procs.set(&[]);
        procs.set_unreadable(&[100]);
        t.poll(Some(&dir), &procs, &user_of, start + 2_000);
        t.poll(Some(&dir), &procs, &user_of, start + 300_000);
        assert_eq!(state(&t, &id), (InGame, None, 100));
        assert!(t.take_crashes().is_empty());
        procs.set_unreadable(&[]);
        t.poll(Some(&dir), &procs, &user_of, start + 301_000);
        assert_eq!(state(&t, &id), (Exited, note("Closed unexpectedly"), 100));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_start_time_unread_at_launch_is_read_later() {
        let t = Tracker::new();
        let start = now_ms() - 600_000;
        let launched = LaunchInfo { pid_start: Some(0), ..info(100, start, false) };
        let id = t.register(&launched, target()).id;
        let procs = Fake::new(&[(100, 555)]);
        t.poll(None, &procs, &user_of, start + 300_000);
        assert_eq!(state(&t, &id).0, Starting);
        procs.set(&[(100, 556)]);
        t.poll(None, &procs, &user_of, start + 301_000);
        assert_eq!(state(&t, &id).0, Exited);
    }

    #[test]
    fn a_log_that_grows_after_its_process_went_means_a_running_client() {
        let dir = temp_dir();
        let start = now_ms() - 600_000;
        let (t, id, procs, log) = in_game_client(&dir, start);
        procs.set(&[]);
        let gone = start + 2_000;
        t.entries().iter_mut().for_each(|e| e.died_at = Some(gone));
        append(&log, &["[FLog::Network] still here".to_owned()]);
        t.poll(Some(&dir), &procs, &user_of, gone + WRITER_AFTER_MS);
        assert_eq!(state(&t, &id), (InGame, None, 100), "the log grew after it went");
        assert!(t.take_crashes().is_empty());

        procs.set(&[(200, created_secs(&log).unwrap())]);
        t.poll(Some(&dir), &procs, &user_of, gone + WRITER_AFTER_MS + 1_000);
        assert_eq!(state(&t, &id), (InGame, None, 200));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_the_client_started_with_the_log_is_picked() {
        let p = |pid, start_time| ProcInfo { pid, start_time };
        let procs = [p(1, 100), p(2, 104), p(3, 200), p(4, 106)];
        assert_eq!(pick_client(&procs, Some(105), 90, &[]).map(|c| c.pid), Some(2), "the closest in time");
        assert_eq!(pick_client(&procs, Some(105), 90, &[2]).map(|c| c.pid), Some(4), "not one already followed");
        assert_eq!(pick_client(&procs, Some(105), 105, &[]).map(|c| c.pid), Some(4), "not one from before the launch");
        assert_eq!(pick_client(&[p(5, 100)], Some(110), 90, &[]).map(|c| c.pid), Some(5));
        assert_eq!(pick_client(&procs, Some(150), 90, &[]), None);
        assert_eq!(pick_client(&procs, None, 90, &[]), None, "no log, no claim");
    }

    #[cfg(windows)]
    #[test]
    fn adopts_bootstrapper_client_by_user_id_when_btid_is_missing_and_startup_is_slow() {
        let dir = temp_dir();
        let t = Tracker::new();
        let start = now_ms() - 10_000;
        let secs = (start / 1000) as u64;
        let id = t.register(&info(900, start, true), target()).id;
        let procs = Fake::new(&[(901, secs)]);
        let log = dir.join("0.744.0.7441080_20261024T120008Z_Player_NOBTID_last.log");
        append(&log, &join_lines(USER));
        append(&log, &[replicator()]);
        old_log(&log, secs + 8);
        t.poll(Some(&dir), &procs, &user_of, start + 9_000);
        assert_eq!(state(&t, &id), (InGame, None, 901));
        assert_eq!(t.window_pid_of(&id, &procs), Some(901));
        procs.set(&[(901, secs + 30)]);
        assert_eq!(t.window_pid_of(&id, &procs), None, "another process got the PID before the next poll");
        procs.set(&[]);
        procs.set_unreadable(&[901]);
        assert_eq!(t.window_pid_of(&id, &procs), Some(901), "an elevated client that runs on");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_crashing_clients_last_words_prove_nothing() {
        let dir = temp_dir();
        let start = now_ms() - 600_000;
        let (t, id, procs, log) = in_game_client(&dir, start);
        procs.set(&[]);
        append(&log, &["[FLog::Network] last words".to_owned()]);
        t.poll(Some(&dir), &procs, &user_of, start + 2_000);
        assert_eq!(state(&t, &id), (Exited, note("Closed unexpectedly"), 100));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_log_that_stops_growing_ends_the_client_after_all() {
        let dir = temp_dir();
        let start = now_ms() - 600_000;
        let (t, id, procs, log) = in_game_client(&dir, start);
        procs.set(&[]);
        let gone = start + 2_000;
        t.entries().iter_mut().for_each(|e| e.died_at = Some(gone));
        append(&log, &["[FLog::Network] still here".to_owned()]);
        t.poll(Some(&dir), &procs, &user_of, gone + WRITER_AFTER_MS);
        assert_eq!(state(&t, &id).0, InGame);
        t.poll(Some(&dir), &procs, &user_of, gone + WRITER_AFTER_MS + WRITER_PROOF_MS);
        assert_eq!(state(&t, &id), (Exited, note("Closed unexpectedly"), 100));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_client_gone_before_the_game_ends_after_120_s() {
        let t = Tracker::new();
        let start = now_ms();
        let id = t.register(&info(100, start, false), target()).id;
        let procs = Fake::new(&[]);
        t.poll(None, &procs, &user_of, start + 1_000);
        assert_eq!(state(&t, &id).0, Starting);
        t.poll(None, &procs, &user_of, start + 119_000);
        assert_eq!(state(&t, &id).0, Starting);
        t.poll(None, &procs, &user_of, start + 120_000);
        assert_eq!(state(&t, &id), (Exited, note("Closed unexpectedly"), 100));
        let ended = t.take_crashes().remove(0);
        assert_eq!((ended.uptime_ms, ended.died_after_ms), (120_000, Some(1_000)), "when it really went, not when it was given up on");
    }

    #[test]
    fn adopts_the_client_behind_a_bootstrapper() {
        let dir = temp_dir();
        let t = Tracker::new();
        let start = now_ms();
        let secs = (start / 1000) as u64;
        let id = t.register(&info(900, start, true), target()).id;
        let procs = Fake::new(&[(900, secs), (50, secs - 600)]);
        let poll = |now: i64| t.poll(Some(&dir), &procs, &user_of, now);
        poll(start + 1_000);
        assert_eq!(state(&t, &id), (Starting, None, 900));

        procs.set(&[(50, secs - 600), (901, secs + 1)]);
        poll(start + 3_000);
        assert_eq!(state(&t, &id), (Starting, None, 900));
        append(&dir.join("0.744.0.7441080_20261024T120002Z_Player_CCCCC_last.log"), &[btid_line(BTID)]);
        poll(start + 4_000);
        assert_eq!(state(&t, &id), (Joining, None, 901));
        procs.set(&[(50, secs - 600)]);
        poll(start + 5_000);
        assert_eq!(state(&t, &id).0, Joining);
        assert!(t.get(&id).unwrap().via_bootstrapper);
        poll(start + 121_000);
        assert_eq!(state(&t, &id), (Exited, note("Closed unexpectedly"), 901));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn closing_a_bootstrapper_leaves_its_client_running() {
        let dir = temp_dir();
        let t = Tracker::new();
        let start = now_ms();
        let secs = (start / 1000) as u64;
        let id = t.register(&info(900, start, true), target()).id;
        let procs = Fake::new(&[(900, secs)]);
        let poll = |now: i64| t.poll(Some(&dir), &procs, &user_of, now);
        poll(start + 1_000);
        assert_eq!(t.mark_closing(&id), Some((900, Some(secs))));

        procs.set(&[(901, secs + 1)]);
        poll(start + 3_000);
        assert_eq!(state(&t, &id), (Starting, None, 900));
        append(&dir.join("0.744.0.7441080_20261024T120002Z_Player_DDDDD_last.log"), &[btid_line(BTID)]);
        poll(start + 4_000);
        assert_eq!(state(&t, &id), (Joining, None, 901));
        assert_eq!(t.mark_closing(&id), Some((901, Some(secs + 1))));
        procs.set(&[]);
        poll(start + 5_000);
        assert_eq!(state(&t, &id), (Exited, note("Closed"), 901));

        let empty = temp_dir();
        let poll = |now: i64| t.poll(Some(&empty), &procs, &user_of, now);
        let id = t.register(&info(910, start, true), target()).id;
        procs.set(&[(910, secs)]);
        poll(start + 1_000);
        t.mark_closing(&id);
        procs.set(&[]);
        poll(start + 2_000);
        assert_eq!(state(&t, &id).0, Starting);
        poll(start + 8_000);
        assert_eq!(state(&t, &id), (Exited, note("Closed"), 910));
        assert_eq!(t.mark_closing(&id), None);
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&empty).unwrap();
    }

    #[test]
    fn rejoins_disconnects_and_restarts_crashes_and_hangs() {
        use CrashKind::*;
        let base = Tracker::new().register(&info(100, 0, false), target());
        let inst = |state, note: Option<&str>| Instance { state, note: note.map(Into::into), ..base.clone() };
        let facts = |disconnected, left| {
            let mut f = LogFacts::default();
            (f.disconnected, f.left) = (disconnected, left);
            f
        };
        let (kicked, none) = (facts(true, false), facts(false, false));
        let wants_rejoin = |i: &Instance, f: &LogFacts, hung| wants_rejoin(i, f, hung, i.state == Exited && i.note.as_deref() == Some(UNEXPECTED));
        assert_eq!(wants_rejoin(&inst(Disconnected, None), &kicked, false), Some(Disconnect));
        assert_eq!(wants_rejoin(&inst(Exited, Some(UNEXPECTED)), &kicked, false), Some(Disconnect), "closed by itself after the kick");
        assert_eq!(wants_rejoin(&inst(Disconnected, None), &facts(true, true), false), None, "the player left");
        assert_eq!(wants_rejoin(&inst(Exited, Some(UNEXPECTED)), &facts(true, true), false), None, "left, then closed");
        assert_eq!(wants_rejoin(&inst(Exited, Some(UNEXPECTED)), &none, false), Some(Crash));
        let mut replaced = none.clone();
        replaced.replaced = true;
        assert_eq!(wants_rejoin(&inst(Exited, Some(UNEXPECTED)), &replaced, false), None);
        for n in ["Closed", WRONG_ACCOUNT, CHALLENGED, "Gave up after 3 restarts"] {
            assert_eq!(wants_rejoin(&inst(Exited, Some(n)), &kicked, false), None, "{n}");
            assert_eq!(wants_rejoin(&inst(InGame, Some(n)), &none, true), None, "hung, {n}");
        }
        assert_eq!(wants_rejoin(&inst(Disconnected, Some(CHALLENGED)), &kicked, false), None);
        for state in [Starting, Joining, InGame] {
            assert_eq!(wants_rejoin(&inst(state, None), &none, false), None, "{state:?}");
            assert_eq!(wants_rejoin(&inst(state, Some(HUNG)), &none, true), Some(Hang), "{state:?}");
        }
        assert_eq!(wants_rejoin(&inst(Disconnected, Some(HUNG)), &kicked, true), Some(Hang));
        assert_eq!(wants_rejoin(&inst(Exited, Some("Closed")), &none, true), None, "a hung client RoALT closed");
    }

    #[test]
    fn what_ended_badly() {
        let facts = |disconnected, left| {
            let mut f = LogFacts::default();
            (f.disconnected, f.left) = (disconnected, left);
            f
        };
        assert_eq!(crash_kind(&facts(false, false), false, Some(UNEXPECTED)), Some(CrashKind::Crash));
        assert_eq!(crash_kind(&facts(true, false), false, Some("Closed")), Some(CrashKind::Disconnect));
        assert_eq!(crash_kind(&facts(false, false), true, Some("Closed")), Some(CrashKind::Hang));
        for note in ["Closed", "Replaced by another Roblox client", WRONG_ACCOUNT, CHALLENGED] {
            assert_eq!(crash_kind(&facts(false, false), false, Some(note)), None, "{note}");
        }
        assert_eq!(crash_kind(&facts(true, true), false, Some(UNEXPECTED)), None, "the player left");
    }

    #[test]
    fn hands_out_each_disconnect_once() {
        let dir = temp_dir();
        let t = Tracker::new();
        let start = now_ms();
        let secs = (start / 1000) as u64;
        let launch = |pid: u32, account_id: i64| LaunchInfo { account_id, browser_tracker_id: BTID + i64::from(pid), ..info(pid, start, false) };
        let follow = LaunchTarget::FollowUser { user_id: 42 };
        let kicked = t.register(&launch(100, 7), follow.clone()).id;
        let left = t.register(&launch(200, 1), target()).id;
        let closed = t.register(&launch(300, 1), target()).id;
        t.set_rejoins(&kicked, 1, &follow);
        let log = |pid: u32| dir.join(format!("0.744.0.7441080_20261024T1200{pid}Z_Player_R{pid}_last.log"));
        for pid in [100, 200, 300] {
            append(&log(pid), &[btid_line(BTID + i64::from(pid))]);
            append(&log(pid), &join_lines(USER));
            append(&log(pid), &[replicator()]);
        }
        let procs = Fake::new(&[(100, secs), (200, secs), (300, secs)]);
        let poll = |now: i64| t.poll(Some(&dir), &procs, &user_of, now);
        poll(start + 1_000);
        assert_eq!(state(&t, &kicked).0, InGame);
        assert!(t.take_rejoins().is_empty());

        append(&log(100), &["[FLog::Network] Sending disconnect with reason: 267".into()]);
        append(&log(200), &["[FLog::Network] Disconnection Notification. Reason: 285".into()]);
        procs.set(&[(100, secs), (200, secs)]);
        poll(start + 2_000);
        assert_eq!(state(&t, &kicked).0, Disconnected);
        assert_eq!(state(&t, &closed), (Exited, note("Closed unexpectedly"), 300));
        let crash = Rejoin { from: closed.clone(), account_id: 1, target: target(), rejoins: 1, cause: CrashKind::Crash, fallback_place: false, policy: Policy::Rejoin, last_server: None, rescue: None, outage: false };
        let kick = Rejoin { from: kicked.clone(), account_id: 7, target: follow.clone(), rejoins: 2, cause: CrashKind::Disconnect, fallback_place: true, policy: Policy::Rejoin, last_server: None, rescue: None, outage: false };
        assert_eq!(t.take_rejoins(), vec![kick, crash]);
        assert!(t.take_rejoins().is_empty());
        let ended = t.take_crashes();
        assert_eq!(ended.iter().map(|c| (c.instance_id.as_str(), c.kind)).collect::<Vec<_>>(), [(closed.as_str(), CrashKind::Crash)]);
        assert_eq!((ended[0].reason.as_ref(), ended[0].uptime_ms, ended[0].log.as_ref()), (None, 2_000, Some(&log(300))));
        poll(start + 3_000);
        assert!(t.take_rejoins().is_empty());

        append(&log(100), &join_lines(USER));
        append(&log(100), &[replicator()]);
        poll(start + 4_000);
        assert!(t.take_rejoins().is_empty());
        append(&log(100), &["[FLog::Network] Lost connection with reason : You have been kicked from the game".into()]);
        poll(start + 5_000);
        assert_eq!(t.take_rejoins().len(), 1);
        assert_eq!(state(&t, &left).0, Disconnected);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_held_client_is_left_alone_until_given_back() {
        let dir = temp_dir();
        let t = Tracker::new();
        let start = now_ms();
        let secs = (start / 1000) as u64;
        let id = t.register(&info(100, start, false), target()).id;
        let log = dir.join("0.744.0.7441080_20261024T1200100Z_Player_R100_last.log");
        append(&log, &[btid_line(BTID)]);
        append(&log, &join_lines(USER));
        append(&log, &[replicator()]);
        let procs = Fake::new(&[(100, secs)]);
        let poll = |now: i64| t.poll(Some(&dir), &procs, &user_of, now);
        poll(start + 1_000);
        assert_eq!(t.afk_clients().len(), 1);

        assert!(t.set_held(&id, true));
        assert!(t.first_in_game(&|_| true).is_empty(), "no launch steps");
        assert!(t.afk_clients().is_empty(), "no anti-AFK");
        assert_eq!(t.free(&[], start + 1_000), std::slice::from_ref(&id), "no limits, no timers");
        append(&log, &["[FLog::Network] Sending disconnect with reason: 267".into()]);
        poll(start + 2_000);
        assert!(t.take_rejoins().is_empty(), "no rejoin while held");
        assert!(t.set_held(&id, false));
        assert_eq!(t.take_rejoins().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_waiting_relaunch_ends_with_close_all_a_clear_or_a_newer_launch() {
        let dir = temp_dir();
        let t = Tracker::new();
        let start = now_ms();
        let secs = (start / 1000) as u64;
        let id = t.register(&info(100, start, false), target()).id;
        let procs = Fake::new(&[(100, secs)]);
        let poll = |now: i64| t.poll(Some(&dir), &procs, &user_of, now);
        poll(start + 1_000);
        procs.set(&[]);
        poll(start + 200_000);
        assert_eq!(t.take_rejoins().len(), 1);
        assert!(!t.relaunch_wanted(&id, false), "no task at work");

        assert!(t.begin_relaunch(&id, start));
        assert!(!t.begin_relaunch(&id, start) && t.is_relaunching(&id));
        poll(start + 201_000);
        assert!(t.relaunch_wanted(&id, false));
        t.entries()[0].closing = true;
        assert!(!t.relaunch_wanted(&id, false));
        assert!(t.relaunch_wanted(&id, true));
        t.entries()[0].closing = false;

        for pid in 0..(MAX_ENDED as u32 + 2) {
            let other = t.register(&LaunchInfo { account_id: 50 + i64::from(pid), browser_tracker_id: BTID + 10 + i64::from(pid), ..info(1_000 + pid, start, false) }, target()).id;
            let mut entries = t.entries();
            let e = entries.iter_mut().find(|e| e.inst.id == other).unwrap();
            (e.inst.state, e.inst.ended_at) = (Exited, Some(start + 300_000 + i64::from(pid)));
        }
        prune(&mut t.entries());
        assert_eq!(t.entries().iter().filter(|e| e.inst.state == Exited).count(), MAX_ENDED + 1);
        assert!(t.get(&id).is_some());
        t.end_relaunch(&id);
        prune(&mut t.entries());
        assert!(t.get(&id).is_none());

        let second = t.register(&LaunchInfo { account_id: 2, browser_tracker_id: BTID + 1, ..info(200, start + 1, false) }, target()).id;
        procs.set(&[(200, secs)]);
        poll(start + 400_000);
        procs.set(&[]);
        poll(start + 600_000);
        assert!(t.begin_relaunch(&second, start) && t.relaunch_wanted(&second, false));
        assert_eq!(t.relaunches_open(), 0, "ended: nothing to close");
        t.cancel_relaunches();
        assert!(!t.relaunch_wanted(&second, false) && !t.relaunch_wanted(&second, true) && !t.is_relaunching(&second));
        assert!(t.begin_relaunch(&second, start + 1));
        assert!(!t.relaunch_wanted(&second, false), "handed out after Close all: counts as closed by the user");
        t.entries().iter_mut().find(|e| e.inst.id == second).unwrap().closing = false;

        let older = t.register(&LaunchInfo { account_id: 2, browser_tracker_id: BTID + 3, ..info(202, start, false) }, target()).id;
        t.entries().iter_mut().find(|e| e.inst.id == older).unwrap().inst.state = Exited;
        assert!(t.relaunch_wanted(&second, false));
        t.set_relaunch_problem(&second, Some("no network".into()));
        let newer = t.register(&LaunchInfo { account_id: 2, browser_tracker_id: BTID + 2, ..info(201, start + 2, false) }, target()).id;
        assert!(!t.relaunch_wanted(&second, true));
        assert_eq!(t.get(&second).unwrap().relaunch_problem, None, "the new client ended the wait");
        t.entries().iter_mut().find(|e| e.inst.id == newer).unwrap().inst.state = Exited;
        assert!(!t.relaunch_wanted(&second, true));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_recovered_client_loses_its_gave_up_note() {
        let dir = temp_dir();
        let t = Tracker::new();
        let start = now_ms();
        let secs = (start / 1000) as u64;
        let id = t.register(&info(100, start, false), target()).id;
        let log = dir.join("0.744.0.7441080_20261024T120100Z_Player_R100_last.log");
        append(&log, &[btid_line(BTID)]);
        append(&log, &join_lines(USER));
        append(&log, &[replicator()]);
        let procs = Fake::new(&[(100, secs)]);
        let poll = |now: i64| t.poll(Some(&dir), &procs, &user_of, now);
        poll(start + 1_000);
        append(&log, &["[FLog::Network] Sending disconnect with reason: 267".into()]);
        poll(start + 2_000);
        assert_eq!(t.take_rejoins().len(), 1);
        t.begin_relaunch(&id, start);
        t.set_relaunch_problem(&id, Some("no network".into()));
        t.give_up(&id, "Gave up".into());
        poll(start + 3_000);
        assert_eq!(state(&t, &id).1, note("Gave up"));
        assert!(t.take_rejoins().is_empty(), "still the same trouble");

        append(&log, &join_lines(USER));
        append(&log, &[replicator()]);
        poll(start + 4_000);
        assert!(t.take_rejoins().is_empty());
        assert_eq!(t.get(&id).unwrap().relaunch_problem, None, "back in a game: nothing to wait for");
        poll(start + 5_000);
        assert_eq!(state(&t, &id), (InGame, None, 100));
        append(&log, &["[FLog::Network] Sending disconnect with reason: 267".into()]);
        poll(start + 6_000);
        assert_eq!(t.take_rejoins().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_disconnect_code_picks_the_rejoin_policy() {
        let dir = temp_dir();
        let t = Tracker::new();
        let start = now_ms();
        let secs = (start / 1000) as u64;
        let launch = |pid: u32| LaunchInfo { browser_tracker_id: BTID + i64::from(pid), ..info(pid, start, false) };
        let banned = t.register(&launch(100), target()).id;
        let shut = t.register(&launch(200), target()).id;
        let log = |pid: u32| dir.join(format!("0.744.0.7441080_20261024T1200{pid}Z_Player_R{pid}_last.log"));
        for pid in [100, 200] {
            append(&log(pid), &[btid_line(BTID + i64::from(pid))]);
            append(&log(pid), &join_lines(USER));
            append(&log(pid), &[replicator()]);
        }
        let procs = Fake::new(&[(100, secs), (200, secs)]);
        let poll = |now: i64| t.poll(Some(&dir), &procs, &user_of, now);
        poll(start + 1_000);
        assert_eq!(t.get(&banned).unwrap().advice, None);
        append(&log(100), &["[FLog::Network] Sending disconnect with reason: 600".into()]);
        append(&log(200), &["[FLog::Network] Connection closed by server for reason: RCC: 288 (DisconnectServerShutdown)".into()]);
        poll(start + 2_000);
        let got = t.take_rejoins();
        let of = |id: &str| got.iter().find(|r| r.from == id).map(|r| (r.policy, r.fallback_place));
        assert_eq!(of(&banned), Some((Policy::Never, false)));
        assert_eq!(of(&shut), Some((Policy::ToPlace, true)));
        assert!(t.get(&banned).unwrap().advice.is_some_and(|a| !a.what.is_empty()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_teleport_follows_most_siblings() {
        let fav = target();
        let other = LaunchTarget::Place { place_id: 42, launch_data: None };
        let sib = |target: &LaunchTarget, job: &str| Sibling { target: target.clone(), place_id: 1919, job_id: job.into() };
        let server = |job: &str| Some(LaunchTarget::Server { place_id: 1919, job_id: job.into() });
        let live = [sib(&fav, "B"), sib(&fav, "C"), sib(&fav, "B"), sib(&other, "X"), sib(&other, "X"), sib(&other, "X")];
        assert_eq!(rescue_target(&fav, Some("A"), &live), server("B"), "most siblings, other targets ignored");
        assert_eq!(rescue_target(&fav, Some("A"), &live[..2]), server("C"), "the newest breaks a tie");
        assert_eq!(rescue_target(&fav, Some("A"), &[]), None);
        assert_eq!(rescue_target(&fav, Some("A"), &[sib(&fav, "A")]), None, "only at the failed job");
        assert_eq!(rescue_target(&LaunchTarget::Place { place_id: 7, launch_data: None }, Some("A"), &live), None);
    }

    #[test]
    fn a_timed_out_teleport_rejoins_where_its_siblings_went() {
        let dir = temp_dir();
        let t = Tracker::new();
        let start = now_ms();
        let secs = (start / 1000) as u64;
        let launch = |pid: u32| LaunchInfo { browser_tracker_id: BTID + i64::from(pid), ..info(pid, start, false) };
        let [failed, moved, stayed] = [100, 200, 300].map(|pid| t.register(&launch(pid), target()).id);
        let log = |pid: u32| dir.join(format!("0.744.0.7441080_20261024T1200{pid}Z_Player_R{pid}_last.log"));
        for pid in [100, 200, 300] {
            append(&log(pid), &[btid_line(BTID + i64::from(pid))]);
            append(&log(pid), &join_lines(USER));
            append(&log(pid), &[replicator()]);
        }
        let procs = Fake::new(&[(100, secs), (200, secs), (300, secs)]);
        let poll = |now: i64| t.poll(Some(&dir), &procs, &user_of, now);
        poll(start + 1_000);
        let teleport = "[FLog::UgcExperienceController] UgcExperienceController: doTeleport: joinScriptUrl = ...".to_string();
        append(&log(100), std::slice::from_ref(&teleport));
        append(&log(200), &[teleport, "[FLog::Output] ! Joining game 'bbbbbbbb-5b2a-4c1d-9e8f-7a6b5c4d3e2f' place 1919 at 10.9.2.91".into(), replicator()]);
        poll(start + 2_000);
        append(&log(100), &["[FLog::Network] Sending disconnect with reason: 277".into()]);
        poll(start + 3_000);
        assert!(t.take_rejoins().is_empty(), "still teleporting");
        poll(start + 2_000 + TELEPORT_MS);
        let got = t.take_rejoins();
        assert_eq!(got.iter().map(|r| &r.from).collect::<Vec<_>>(), [&failed]);
        assert_eq!(got[0].rescue, Some(LaunchTarget::Server { place_id: 1919, job_id: "bbbbbbbb-5b2a-4c1d-9e8f-7a6b5c4d3e2f".into() }));
        assert_eq!([&moved, &stayed].map(|id| t.get(id).unwrap().state), [InGame, InGame]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_public_server_is_kept_for_a_same_server_rejoin() {
        let dir = temp_dir();
        let t = Tracker::new();
        let start = now_ms();
        let secs = (start / 1000) as u64;
        let launch = |pid: u32| LaunchInfo { browser_tracker_id: BTID + i64::from(pid), ..info(pid, start, false) };
        let [lost, kicked, moved, loading] = [100, 200, 300, 400].map(|pid| t.register(&launch(pid), target()).id);
        let log = |pid: u32| dir.join(format!("0.744.0.7441080_20261024T1200{pid}Z_Player_R{pid}_last.log"));
        for pid in [100, 200, 300, 400] {
            append(&log(pid), &[btid_line(BTID + i64::from(pid))]);
        }
        for pid in [100, 200, 300] {
            append(&log(pid), &join_lines(USER));
            append(&log(pid), &[replicator()]);
        }
        let procs = Fake::new(&[(100, secs), (200, secs), (300, secs), (400, secs)]);
        let poll = |now: i64| t.poll(Some(&dir), &procs, &user_of, now);
        poll(start + 1_000);
        assert_eq!(t.take_servers().len(), 3);
        append(&log(300), &["[FLog::UgcExperienceController] UgcExperienceController: doTeleport: joinScriptUrl = ...".into()]);
        poll(start + 1_500);
        append(&log(300), &["[FLog::Output] ! Joining game 'aaaaaaaa-5b2a-4c1d-9e8f-7a6b5c4d3e2f' place 1818 at 10.9.2.91".into(), replicator()]);
        poll(start + 2_000);
        assert!(matches!(t.take_servers()[..], [(_, ref v)] if v.private));
        for (pid, code) in [(100, 277), (200, 267), (300, 277), (400, 277)] {
            append(&log(pid), &[format!("[FLog::Network] Sending disconnect with reason: {code}")]);
        }
        poll(start + 3_000);
        let got = t.take_rejoins();
        let of = |id: &str| got.iter().find(|r| r.from == id).and_then(|r| r.last_server.clone());
        assert_eq!(of(&lost), Some(LaunchTarget::Server { place_id: 1818, job_id: "0d6c3f4e-5b2a-4c1d-9e8f-7a6b5c4d3e2f".into() }));
        assert_eq!(of(&kicked), None, "a game kick");
        assert_eq!(of(&moved), None, "a teleport's destination");
        assert_eq!(of(&loading), None, "never reached a game");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_closed_client_is_not_rejoined() {
        let dir = temp_dir();
        let t = Tracker::new();
        let start = now_ms();
        let secs = (start / 1000) as u64;
        let id = t.register(&info(100, start, false), target()).id;
        let log = dir.join("0.744.0.7441080_20261024T120100Z_Player_R100_last.log");
        append(&log, &[btid_line(BTID)]);
        append(&log, &join_lines(USER));
        append(&log, &[replicator()]);
        let procs = Fake::new(&[(100, secs)]);
        let poll = |now: i64| t.poll(Some(&dir), &procs, &user_of, now);
        poll(start + 1_000);
        t.set_rejoins(&id, 5, &target());
        append(&log, &["[FLog::Network] Sending disconnect with reason: 267".into()]);
        poll(start + 2_000);
        assert_eq!(t.take_rejoins(), vec![Rejoin { from: id.clone(), account_id: 1, target: target(), rejoins: 6, cause: CrashKind::Disconnect, fallback_place: true, policy: Policy::Rejoin, last_server: None, rescue: None, outage: false }]);
        assert!(t.still_wants_rejoin(&id));

        t.mark_closing(&id);
        assert!(!t.still_wants_rejoin(&id));
        procs.set(&[]);
        poll(start + 3_000);
        assert_eq!(state(&t, &id).1, note("Closed"));
        assert!(!t.still_wants_rejoin(&id));
        let ended = t.take_crashes();
        assert_eq!((ended.len(), ended[0].kind), (1, CrashKind::Disconnect));
        assert_eq!(ended[0].reason.as_deref(), Some("Sending disconnect with reason: 267"));
        t.clear_ended();
        assert!(!t.still_wants_rejoin(&id));

        let crashed = t.register(&LaunchInfo { browser_tracker_id: BTID + 1, ..info(200, start, false) }, target()).id;
        procs.set(&[(200, secs)]);
        poll(start + 4_000);
        procs.set(&[]);
        poll(start + 200_000);
        assert!(t.still_wants_rejoin(&crashed));
        t.entries().iter_mut().find(|e| e.inst.id == crashed).unwrap().inst.note = Some("Unerwartet geschlossen".into());
        assert!(t.still_wants_rejoin(&crashed));
        t.mark_all_closing();
        assert!(!t.still_wants_rejoin(&crashed));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_hung_client_is_restarted_once_and_given_up_on() {
        let t = Tracker::new();
        let start = now_ms();
        let secs = (start / 1000) as u64;
        let id = t.register(&info(100, start, false), target()).id;
        let procs = Fake::new(&[(100, secs)]);
        let poll = |n: i64| t.poll(None, &procs, &user_of, start + n * 1_000);
        poll(1);
        procs.set_hung(&[100]);
        for n in 2..=i64::from(HANG_POLLS) {
            poll(n);
        }
        assert_eq!(state(&t, &id).1, None, "not yet");
        assert!(t.take_rejoins().is_empty());
        poll(i64::from(HANG_POLLS) + 1);
        assert_eq!(state(&t, &id), (Starting, note(HUNG), 100));
        assert_eq!(t.take_rejoins().iter().map(|r| r.cause).collect::<Vec<_>>(), [CrashKind::Hang]);
        assert!(t.take_rejoins().is_empty() && t.still_wants_rejoin(&id));

        procs.set_hung(&[]);
        poll(40);
        assert_eq!(state(&t, &id).1, None);
        assert!(!t.still_wants_rejoin(&id) && t.take_rejoins().is_empty());

        procs.set_hung(&[100]);
        for n in 41..=41 + i64::from(HANG_POLLS) {
            poll(n);
        }
        assert_eq!(t.take_rejoins().len(), 1);
        t.give_up(&id, "Gave up after 3 restarts".into());
        poll(80);
        assert_eq!(state(&t, &id).1, note("Gave up after 3 restarts"));
        assert!(!t.still_wants_rejoin(&id));

        procs.set(&[]);
        poll(200);
        assert_eq!(state(&t, &id), (Exited, note("Gave up after 3 restarts"), 100));
        let ended = t.take_crashes();
        assert_eq!((ended.len(), ended[0].kind, ended[0].reason.as_deref()), (1, CrashKind::Hang, Some(HUNG)));
    }

    #[test]
    fn samples_during_a_batch_reach_the_throttle_but_not_the_restart() {
        let t = Tracker::new();
        let start = now_ms();
        let id = t.register(&info(100, start, false), target()).id;
        let procs = Fake::new(&[(100, (start / 1000) as u64)]);
        t.poll(None, &procs, &user_of, start + 1_000);
        for _ in 0..MEM_STRIKES + 1 {
            t.check_memory(&|_| 4_096,false, &|_, _| Some(5_000));
        }
        assert!(t.take_rejoins().is_empty(), "restarts wait for the batch");
        assert_eq!(t.throttle(4_096).0, [id], "the throttle doesn't");
    }

    #[test]
    fn what_is_in_force_reaches_the_instance() {
        let t = Tracker::new();
        let id = t.register(&info(100, now_ms(), false), target()).id;
        let on = Limits { eco: true, ..Limits::default() };
        assert!(t.set_in_force(&[(id.clone(), on)]));
        assert_eq!(t.get(&id).unwrap().applied_limits, on);
        assert!(!t.set_in_force(&[(id.clone(), on)]), "no change");
        assert!(t.set_in_force(&[]), "nothing in force any more");
        assert_eq!(t.get(&id).unwrap().applied_limits, Limits::default());
    }

    #[test]
    fn a_client_over_its_memory_limit_is_restarted_once() {
        let t = Tracker::new();
        let start = now_ms();
        let secs = (start / 1000) as u64;
        let id = t.register(&info(100, start, false), target()).id;
        let procs = Fake::new(&[(100, secs)]);
        t.poll(None, &procs, &user_of, start + 1_000);
        let mb = Mutex::new(5_000u64);
        let read = |_: u32, _: u64| Some(*mb.lock().unwrap());
        t.check_memory(&|_| 4_096,true, &read);
        t.check_memory(&|_| 4_096,true, &read);
        assert!(t.take_rejoins().is_empty(), "two samples aren't enough");
        *mb.lock().unwrap() = 1_000;
        t.check_memory(&|_| 4_096,true, &read);
        *mb.lock().unwrap() = 5_000;
        for _ in 0..MEM_STRIKES {
            t.check_memory(&|_| 4_096,true, &read);
        }
        t.poll(None, &procs, &user_of, start + 2_000);
        assert_eq!(t.take_rejoins().iter().map(|r| r.cause).collect::<Vec<_>>(), [CrashKind::Mem]);
        assert!(t.take_rejoins().is_empty() && t.still_wants_rejoin(&id));
        t.check_memory(&|_| 0, true, &read);
        assert!(!t.still_wants_rejoin(&id), "turned off");
        for _ in 0..MEM_STRIKES {
            t.check_memory(&|_| 4_096,true, &read);
        }

        t.mark_restart(&id, Some(CrashKind::Mem));
        procs.set(&[]);
        t.poll(None, &procs, &user_of, start + 3_000);
        assert_eq!(state(&t, &id).1, note("Closed"));
        let ended = t.take_crashes();
        assert_eq!((ended.len(), ended[0].kind, ended[0].reason.as_deref()), (1, CrashKind::Mem, Some("Commit size reached 5000 MB")));
    }

    #[test]
    fn a_client_that_ran_its_hours_is_restarted_on_its_timer() {
        const HOUR: i64 = 3_600_000;
        let dir = temp_dir();
        let start = now_ms();
        let (t, id, procs, _log) = in_game_client(&dir, start);
        t.check_uptime(2, start + HOUR, &[], false);
        assert!(t.take_rejoins().is_empty(), "not yet");
        t.check_uptime(2, start + 2 * HOUR, std::slice::from_ref(&id), false);
        assert!(t.take_rejoins().is_empty(), "skipped");
        t.check_uptime(2, start + 2 * HOUR, &[], true);
        assert!(t.take_rejoins().is_empty(), "held");
        t.check_uptime(2, start + 2 * HOUR, &[], false);
        assert_eq!(t.take_rejoins().iter().map(|r| r.cause).collect::<Vec<_>>(), [CrashKind::Timed]);
        assert!(t.take_rejoins().is_empty() && t.still_wants_rejoin(&id), "handed out once");
        t.check_uptime(2, start + 2 * HOUR, &[], true);
        assert!(t.still_wants_rejoin(&id));
        t.check_uptime(0, 0, &[], false);
        assert!(!t.still_wants_rejoin(&id), "turned off");
        t.check_uptime(2, start + 2 * HOUR, &[], false);
        assert!(!t.still_wants_rejoin(&id), "its next turn is a period after the last");
        t.check_uptime(2, start + 4 * HOUR, &[], false);
        assert!(t.still_wants_rejoin(&id));

        assert!(t.close_due(3, start + 2 * HOUR, &[]).is_empty());
        assert_eq!(t.close_due(2, start + 2 * HOUR, &[]), std::slice::from_ref(&id));
        assert!(t.close_due(2, start + 2 * HOUR, std::slice::from_ref(&id)).is_empty(), "skipped");
        assert!(t.close_due(0, start + 99 * HOUR, &[]).is_empty(), "off");
        let next = t.register(&info(200, start + 2 * HOUR, false), target()).id;
        assert!(!t.close_due(2, start + 3 * HOUR, &[]).contains(&next), "a new run");
        t.carry_session(&next, &id);
        assert!(t.close_due(2, start + 3 * HOUR, &[]).contains(&next), "the same run, relaunched");

        t.mark_restart(&id, Some(CrashKind::Timed));
        procs.set(&[]);
        t.poll(Some(&dir), &procs, &user_of, start + 2 * HOUR + 1_000);
        let ended = t.take_crashes();
        let mine: Vec<_> = ended.iter().filter(|e| e.instance_id == id).collect();
        assert_eq!((mine.len(), mine[0].kind, mine[0].reason.as_deref()), (1, CrashKind::Timed, Some("Restarted on its timer after 2 h")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn timed_restarts_take_turns() {
        const HOUR: i64 = 3_600_000;
        assert_eq!(schedule(&[0, 0, 0], 6 * HOUR, 2 * HOUR, None), [6 * HOUR, 8 * HOUR, 10 * HOUR]);
        assert_eq!(schedule(&[0, 5 * HOUR], 6 * HOUR, 2 * HOUR, None), [6 * HOUR, 11 * HOUR], "a late starter keeps its own time");
        assert_eq!(schedule(&[0, 0], 6 * HOUR, 2 * HOUR, Some(5 * HOUR)), [7 * HOUR, 9 * HOUR], "the last restart pushes the first slot");

        let t = Tracker::new();
        let start = now_ms();
        let first = t.register(&info(100, start, false), target()).id;
        let second = t.register(&info(200, start + 1, false), target()).id;
        let set = |id: &str, state: InstanceState| t.entries().iter_mut().filter(|e| e.inst.id == id).for_each(|e| e.inst.state = state);
        let timed = |id: &str| t.entries().iter().any(|e| e.inst.id == id && e.timed);
        set(&first, InGame);
        set(&second, InGame);
        t.check_uptime(2, start + 3 * HOUR, &[], false);
        assert!(timed(&first) && !timed(&second), "one at a time, the oldest first");
        t.check_uptime(2, start + 3 * HOUR, &[], false);
        assert!(!timed(&second), "not while one is under way");
        set(&first, InstanceState::Exited);
        t.check_uptime(2, start + 3 * HOUR + HOUR / 2, &[], false);
        assert!(!timed(&second), "a gap after the last one");
        let loading = t.register(&info(300, start + 3 * HOUR, false), target()).id;
        set(&loading, InstanceState::Joining);
        t.check_uptime(2, start + 4 * HOUR, &[], false);
        assert!(!timed(&second), "not while a client joins");
        set(&loading, InGame);
        t.give_up(&second, "Gave up".into());
        t.check_uptime(2, start + 4 * HOUR, &[], false);
        assert!(!timed(&second) && !timed(&loading), "one RoALT gave up on is left out");
        t.entries().iter_mut().filter(|e| e.inst.id == second).for_each(|e| e.inst.note = None);
        t.check_uptime(2, start + 4 * HOUR, &[], false);
        assert!(timed(&second) && !timed(&loading));
        t.check_uptime(2, start + 4 * HOUR, &[], false);
        let at = |id: &str| t.entries().iter().find(|e| e.inst.id == id).and_then(|e| e.restart_at);
        assert_eq!((at(&second), at(&loading)), (None, Some(start + 5 * HOUR)), "the next one's time is shown");
        t.check_uptime(0, start + 4 * HOUR, &[], false);
        assert_eq!((timed(&second), at(&loading)), (false, None), "turned off");

        let t = Tracker::new();
        let first = t.register(&info(100, start, false), target()).id;
        let second = t.register(&info(200, start + 1, false), target()).id;
        let timed = |id: &str| t.entries().iter().any(|e| e.inst.id == id && e.timed);
        t.entries().iter_mut().for_each(|e| e.inst.state = InGame);
        t.check_uptime(2, start + 3 * HOUR, &[], false);
        assert!(timed(&first));
        assert!(t.take_rejoins().iter().any(|r| r.from == first), "handed out, then dropped (its account allows disconnects)");
        t.check_uptime(2, start + 3 * HOUR + HOUR / 2, &[], false);
        assert!(!timed(&second), "the gap still holds");
        t.check_uptime(2, start + 4 * HOUR, &[], false);
        assert!(timed(&second), "a dropped one doesn't block the others");
    }

    #[test]
    fn next_actions_say_what_comes_next() {
        use crate::model::{NextKind::*, Settings};
        const MIN: i64 = 60_000;
        let mut v = Settings::default();
        v.anti_afk.enabled = true;
        v.anti_afk.interval_min = 10;
        let mut e = Entry::new(Instance { started_at: 1_000, ..Instance::sample() }, BTID, None, true);
        let kinds = |e: &Entry, v: &Settings, fq: bool| next_actions(e, v, fq).into_iter().map(|n| (n.kind, n.at)).collect::<Vec<_>>();
        assert_eq!(kinds(&e, &v, false), [], "no anti-AFK before it reached a game");
        e.in_game_at = Some(5_000);
        assert_eq!(kinds(&e, &v, false), [(AntiAfk, super::super::afk::due_at(5_000, 10))], "counted from reaching the game");
        e.inst.afk_at = Some(9_000);
        assert_eq!(kinds(&e, &v, false), [(AntiAfk, super::super::afk::due_at(9_000, 10))], "then from the last press");
        e.inst.anti_afk = false;
        assert_eq!(kinds(&e, &v, false), [], "opted out");
        e.inst.anti_afk = true;
        v.anti_afk.enabled = false;
        assert_eq!(kinds(&e, &v, false), [], "off in Settings");

        e.restart_at = Some(7 * MIN);
        v.close_after_h = 1;
        assert_eq!(kinds(&e, &v, false), [(Restart, 7 * MIN), (Close, 1_000 + 60 * MIN)], "soonest first, close from the run's start");
        assert_eq!(kinds(&e, &v, true), [(Restart, 7 * MIN)], "Full quality skips the close timer");
        e.inst.state = InstanceState::Disconnected;
        e.relaunch_at = Some(2 * MIN);
        assert_eq!(kinds(&e, &v, false), [(Relaunch, 2 * MIN), (Close, 1_000 + 60 * MIN)], "no restart out of a game");
        e.stop_relaunch();
        assert_eq!(kinds(&e, &v, false), [(Close, 1_000 + 60 * MIN)], "relaunch only while it waits");
        e.inst.held = true;
        v.anti_afk.enabled = true;
        assert_eq!(kinds(&e, &v, false), [], "held: nothing");
        e.inst.held = false;
        e.closing = true;
        assert_eq!(kinds(&e, &v, false), [], "closing: nothing");

        let t = Tracker::new();
        let first = t.register(&info(100, 1_000, false), target()).id;
        let second = t.register(&info(200, 50 * MIN, false), target()).id;
        t.carry_session(&second, &first);
        assert!(t.set_next(&v, &[]));
        assert!(!t.set_next(&v, &[]), "nothing changed");
        assert_eq!(t.get(&second).unwrap().next, [crate::model::NextAction { kind: Close, at: 1_000 + 60 * MIN }], "a relaunch keeps its run's close time");
    }

    #[test]
    fn a_user_close_over_the_memory_limit_is_not_a_memory_restart() {
        let t = Tracker::new();
        let start = now_ms();
        let id = t.register(&info(100, start, false), target()).id;
        let procs = Fake::new(&[(100, (start / 1000) as u64)]);
        t.poll(None, &procs, &user_of, start + 1_000);
        for _ in 0..MEM_STRIKES {
            t.check_memory(&|_| 4_096,true, &|_, _| Some(5_000));
        }
        t.mark_closing(&id);
        procs.set(&[]);
        t.poll(None, &procs, &user_of, start + 2_000);
        assert!(t.take_crashes().is_empty());
    }

    #[test]
    fn a_replaced_client_ends_at_once() {
        let dir = temp_dir();
        let t = Tracker::new();
        let start = now_ms();
        let id = t.register(&info(100, start, false), target()).id;
        let procs = Fake::new(&[(100, (start / 1000) as u64)]);
        let log = dir.join("0.744.0.7441080_20261024T120000Z_Player_ABCDE_last.log");
        append(&log, &[btid_line(BTID)]);
        t.poll(Some(&dir), &procs, &user_of, start + 1_000);
        append(
            &log,
            &[
                "[FLog::WndProcessCheck] WindowsAppReloadTelemetry EventWaitResultUpdate".into(),
                "[FLog::Systray] Main thread: Received close main window request".into(),
            ],
        );
        procs.set(&[]);
        t.poll(Some(&dir), &procs, &user_of, start + 2_000);
        assert_eq!(state(&t, &id), (Exited, note("Replaced by another Roblox client"), 100));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn window_titles_name_the_account_and_game() {
        let mut a = AccountSummary {
            id: 1,
            user_id: 2,
            username: "nova_alt01".into(),
            display_name: "Nova Alt".into(),
            alias: String::new(),
            notes: String::new(),
            color: None,
            favourite: false,
            sort_order: 0,
            group_ids: vec![],
            status: crate::model::AccountStatus::Valid,
            status_checked_at: None,
            created_at: 0,
            allow_disconnect: false,
            launch_args: None,
            discord_muted: false,
            full_quality: false,
            main: false,
            custom_flags: Default::default(),
            client_limits: None,
            profile: None,
            fps_cap: None,
            refreshed_at: None,
            standing: Default::default(),
            standing_until: None,
            rejoin_same_server: false,
        };
        assert_eq!(window_title(WindowTitles::Off, &a, Some("Blox Fruits"), false), None);
        assert_eq!(window_title(WindowTitles::Alias, &a, None, false).as_deref(), Some("Nova Alt - Roblox"), "no alias: the display name");
        assert_eq!(window_title(WindowTitles::Username, &a, Some("Blox Fruits"), false).as_deref(), Some("nova_alt01 · Blox Fruits - Roblox"));
        a.alias = "Alt 3".into();
        assert_eq!(window_title(WindowTitles::Alias, &a, Some("Blox Fruits"), false).as_deref(), Some("Alt 3 · Blox Fruits - Roblox"));
        a.alias = "é".repeat(80);
        let long = window_title(WindowTitles::Alias, &a, Some(&"g".repeat(80)), false).unwrap();
        assert_eq!(long, format!("{} · {} - Roblox", "é".repeat(60), "g".repeat(60)));
        a.alias = " ".into();
        let hidden = window_title(WindowTitles::Username, &a, Some("Blox Fruits"), true).unwrap();
        assert!(!hidden.contains("nova_alt01") && !hidden.contains("Nova Alt"), "{hidden}");
        assert_eq!(hidden, format!("{} · Blox Fruits - Roblox", tr!("Account {id}", id = 1)));
        a.alias = "Alt 3".into();
        assert_eq!(window_title(WindowTitles::Username, &a, None, true).as_deref(), Some("Alt 3 - Roblox"));
        assert_eq!(window_title(WindowTitles::Off, &a, None, true), None);
    }
}
