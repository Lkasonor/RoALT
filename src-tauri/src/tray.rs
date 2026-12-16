use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

#[cfg(windows)]
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::window::{ProgressBarState, ProgressBarStatus};
use tauri::{AppHandle, Emitter, Manager, Wry};

use crate::App;
use crate::commands::{self, notice};
use crate::error::{AppError, Result};
use crate::instances::window::Show;
use crate::model::{
    AccountStatus, AntiAfk, BulkProgress, BulkRequest, BulkStage, Instance, InstanceState, SameServer, SettingsPatch, VaultMode,
};

const TRAY: &str = "main";

#[derive(PartialEq)]
struct View {
    favourites: Vec<(i64, String)>,
    locked: bool,
    master: bool,
    running: usize,
    ended: bool,
    afk: bool,
    watching: bool,
    trouble: usize,
    lang: &'static str,
}

static SHOWN: Mutex<Option<View>> = Mutex::new(None);

fn shown() -> MutexGuard<'static, Option<View>> {
    SHOWN.lock().unwrap_or_else(|e| e.into_inner())
}

static GENERATION: AtomicU64 = AtomicU64::new(0);
static APPLIED: AtomicU64 = AtomicU64::new(0);

fn next_generation() -> u64 {
    GENERATION.fetch_add(1, Ordering::AcqRel) + 1
}

pub fn setup(app: &AppHandle) -> tauri::Result<()> {
    let generation = next_generation();
    let view = view(app);
    let mut tray = TrayIconBuilder::with_id(TRAY)
        .tooltip(tooltip(&view))
        .menu(&menu(app, &view)?)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, e| on_menu(app, e.id().as_ref()))
        .on_tray_icon_event(|tray, e| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    crate::shortcuts::jump_list(app, &view.favourites);
    #[cfg(windows)]
    if view.trouble > 0 {
        badge(app, true);
    }
    APPLIED.fetch_max(generation, Ordering::Relaxed);
    *shown() = Some(view);
    Ok(())
}

pub fn refresh(app: &AppHandle) {
    let generation = next_generation();
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let view = view(&app);
        let handle = app.clone();
        let queued = app.run_on_main_thread(move || {
            if generation <= APPLIED.load(Ordering::Relaxed) {
                return;
            }
            APPLIED.store(generation, Ordering::Relaxed);
            #[cfg(windows)]
            if shown().as_ref().map(|v| v.trouble > 0) != Some(view.trouble > 0) {
                badge(&handle, view.trouble > 0);
            }
            if shown().as_ref().is_none_or(|v| v.favourites != view.favourites || v.lang != view.lang) {
                crate::shortcuts::jump_list(&handle, &view.favourites);
            }
            if shown().as_ref() == Some(&view) {
                return;
            }
            let Some(tray) = handle.tray_by_id(TRAY) else {
                log::warn!("tray icon missing; menu not updated");
                return;
            };
            if let Err(e) = tray.set_tooltip(Some(tooltip(&view))) {
                log::debug!("could not update the tray tooltip: {e}");
            }
            match menu(&handle, &view).and_then(|m| tray.set_menu(Some(m))) {
                Ok(()) => *shown() = Some(view),
                Err(e) => log::warn!("could not update the tray menu: {e}"),
            }
        });
        if let Err(e) = queued {
            log::warn!("could not update the tray menu: {e}");
        }
    });
}

fn view(app: &AppHandle) -> View {
    let s = app.state::<App>();
    let favourites = match s.db.favourites() {
        Ok(rows) => rows.into_iter().filter(|f| f.in_tray).map(|f| (f.id, f.name)).collect(),
        Err(e) => {
            log::warn!("tray: could not read favourites: {e}");
            Vec::new()
        }
    };
    let list = s.tracker.list();
    let flagged: Vec<i64> = match s.db.accounts() {
        Ok(l) => l.into_iter().filter(|a| matches!(a.status, AccountStatus::Invalid | AccountStatus::Challenged)).map(|a| a.id).collect(),
        Err(e) => {
            log::debug!("tray: could not read accounts: {e}");
            Vec::new()
        }
    };
    View {
        favourites,
        locked: s.vault.is_locked(),
        master: s.vault.mode() == VaultMode::Master,
        running: s.tracker.clients().len(),
        ended: list.iter().any(|i| i.state == InstanceState::Exited),
        afk: s.db.settings().is_ok_and(|v| v.anti_afk.enabled),
        watching: crate::remote::watching(app),
        trouble: trouble(&flagged, &list),
        lang: crate::i18n::current(),
    }
}

fn trouble(flagged: &[i64], list: &[Instance]) -> usize {
    let waiting = list.iter().filter(|i| (i.relaunching && i.state != InstanceState::InGame) || i.sign_in_problem).map(|i| i.account_id);
    flagged.iter().copied().chain(waiting).collect::<HashSet<_>>().len()
}

#[cfg(windows)]
fn badge(app: &AppHandle, on: bool) {
    let Some(w) = app.get_webview_window("main") else { return };
    if let Err(e) = w.set_overlay_icon(on.then(|| Image::new_owned(badge_rgba(16), 16, 16))) {
        log::debug!("could not set the taskbar badge: {e}");
    }
}

#[cfg(windows)]
fn badge_rgba(size: u32) -> Vec<u8> {
    let r = size as f32 / 2.0;
    (0..size * size)
        .flat_map(|i| {
            let (x, y) = ((i % size) as f32 + 0.5 - r, (i / size) as f32 + 0.5 - r);
            let alpha = (r - (x * x + y * y).sqrt()).clamp(0.0, 1.0);
            [0xFF, 0xA0, 0x5C, (alpha * 255.0).round() as u8]
        })
        .collect()
}

static ERRORED: AtomicBool = AtomicBool::new(false);

fn taskbar_state(p: &BulkProgress, slowed: bool) -> (ProgressBarStatus, Option<u64>) {
    let finished = p.items.iter().filter(|i| matches!(i.stage, BulkStage::InGame | BulkStage::Done | BulkStage::Failed { .. } | BulkStage::Cancelled)).count();
    let pct = u64::try_from(finished * 100 / p.items.len().max(1)).ok();
    match &p.stopped {
        Some(why) if p.done && *why != crate::launcher::bulk::cancelled() => (ProgressBarStatus::Error, Some(100)),
        _ if p.done => (ProgressBarStatus::None, None),
        _ if slowed => (ProgressBarStatus::Paused, pct),
        _ => (ProgressBarStatus::Normal, pct),
    }
}

pub fn batch_progress(app: &AppHandle, p: &BulkProgress, slowed: bool) {
    let (status, progress) = taskbar_state(p, slowed);
    ERRORED.store(matches!(status, ProgressBarStatus::Error), Ordering::Relaxed);
    set_progress(app, status, progress);
}

pub fn clear_error_progress(app: &AppHandle) {
    if ERRORED.swap(false, Ordering::Relaxed) {
        set_progress(app, ProgressBarStatus::None, None);
    }
}

fn set_progress(app: &AppHandle, status: ProgressBarStatus, progress: Option<u64>) {
    let Some(w) = app.get_webview_window("main") else { return };
    if let Err(e) = w.set_progress_bar(ProgressBarState { status: Some(status), progress }) {
        log::debug!("could not set the taskbar progress: {e}");
    }
}

fn tooltip(v: &View) -> String {
    let base = match (v.locked, v.running) {
        (true, 0) => format!("RoALT · {}", tr!("Locked")),
        (true, n) => format!("RoALT · {} · {}: {}", tr!("Locked"), tr!("Roblox clients"), n),
        (false, 0) => "RoALT".into(),
        (false, n) => format!("RoALT · {}: {}", tr!("Roblox clients"), n),
    };
    let base = if v.watching { format!("{base} · {}", tr!("Remote device watching")) } else { base };
    if v.trouble > 0 { format!("{base} · {}", tr!("Needs a look: {n}", n = v.trouble)) } else { base }
}

fn menu(app: &AppHandle, v: &View) -> tauri::Result<Menu<Wry>> {
    let item = |id: &str, text: &str, enabled: bool| MenuItem::with_id(app, id, text, enabled, None::<&str>);
    let favourites = Submenu::new(app, tr!("Favourites"), true)?;
    if v.favourites.is_empty() {
        favourites.append(&MenuItem::new(app, tr!("No favourites"), false, None::<&str>)?)?;
    } else if v.locked {
        favourites.append(&MenuItem::new(app, tr!("Unlock RoALT to launch"), false, None::<&str>)?)?;
    } else {
        for (id, name) in &v.favourites {
            // A single `&` would mark a shortcut key in a Windows menu.
            favourites.append(&item(&format!("fav:{id}"), &name.replace('&', "&&"), true)?)?;
        }
    }
    let running = v.running > 0;
    let menu = Menu::with_items(
        app,
        &[
            &item("show", &tr!("Show RoALT"), true)?,
            &favourites,
            &PredefinedMenuItem::separator(app)?,
            &item("tile", &tr!("Tile windows"), running)?,
            &item("minimize-all", &tr!("Minimize all"), running)?,
            &item("restore-all", &tr!("Restore all"), running)?,
            &item("play-again", &tr!("Play all again"), v.ended && !v.locked)?,
            &CheckMenuItem::with_id(app, "afk", tr!("Anti-AFK"), true, v.afk, None::<&str>)?,
            &PredefinedMenuItem::separator(app)?,
            &item("close-all", &tr!("Close all clients"), running)?,
            &item("kill-all", &tr!("Stop all Roblox"), true)?,
        ],
    )?;
    if v.watching {
        menu.insert(&item("remote-pause", &tr!("Stop remote watching"), true)?, 1)?;
    }
    if v.master {
        menu.append(&item("lock", &tr!("Lock vault"), !v.locked)?)?;
    }
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&item("quit", &tr!("Quit RoALT"), true)?)?;
    Ok(menu)
}

pub fn show_main(app: &AppHandle) {
    // The page first, or the window shows a stale frame.
    crate::set_main_shown(app, true);
    if let Some(w) = app.get_webview_window("main") {
        for r in [w.show(), w.unminimize(), w.set_focus()] {
            if let Err(e) = r {
                log::debug!("tray: could not show the main window: {e}");
            }
        }
    }
}

pub(crate) fn on_menu(app: &AppHandle, id: &str) {
    match id {
        "show" => show_main(app),
        "toggle" => match app.get_webview_window("main") {
            Some(w) if w.is_visible().unwrap_or(false) && w.is_focused().unwrap_or(false) => {
                if let Err(e) = w.hide() {
                    log::warn!("could not hide the main window to the tray: {e}");
                }
                crate::set_main_shown(app, false);
            }
            _ => show_main(app),
        },
        "close-all" => {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(e) = commands::close_running(&app.state::<App>()).await {
                    notice(&app, true, tr!("Couldn't close the clients: {why}", why = e.message()));
                }
            });
        }
        "kill-all" => kill_all(app),
        "remote-pause" => {
            if let Err(e) = crate::remote::set_paused(app, true) {
                notice(app, true, e.message());
            }
        }
        "tile" | "minimize-all" | "restore-all" => {
            let (app, id) = (app.clone(), id.to_owned());
            tauri::async_runtime::spawn(async move {
                let s = app.state::<App>();
                let done = match id.as_str() {
                    "tile" => commands::instances_tile(app.clone(), s, false).await.map(drop),
                    "minimize-all" => commands::instances_show_all(s, Show::Minimize).await,
                    _ => commands::instances_show_all(s, Show::Restore).await,
                };
                if let Err(e) = done {
                    notice(&app, true, e.message());
                }
            });
        }
        "client-next" | "client-prev" => {
            let pids: Vec<u32> = app.state::<App>().tracker.clients().into_iter().map(|c| c.1).collect();
            if pids.is_empty() {
                log::debug!("cycle: no clients running");
            } else {
                let forward = id == "client-next";
                tauri::async_runtime::spawn_blocking(move || crate::instances::window::cycle(&pids, forward));
            }
        }
        "play-again" => {
            let _ = app.emit("app://play-again", ());
        }
        "afk" => {
            let s = app.state::<App>();
            let set = s.db.settings().and_then(|v| {
                let anti_afk = Some(AntiAfk { enabled: !v.anti_afk.enabled, ..v.anti_afk });
                commands::set_settings(app, &s, SettingsPatch { anti_afk, ..Default::default() })
            });
            match set {
                Ok(_) => drop(app.emit("settings://changed", ())),
                Err(e) => notice(app, true, e.message()),
            }
            // Also when it failed: Windows ticked the item by itself.
            *shown() = None;
            refresh(app);
        }
        "lock" if app.state::<App>().vault.mode() == VaultMode::Master => commands::lock_vault(app),
        "quit" => app.exit(0),
        _ => {
            if let Some(fav) = id.strip_prefix("fav:").and_then(|n| n.parse().ok()) {
                launch_favourite(app, fav);
            } else {
                log::debug!("tray: unknown menu id {id}");
            }
        }
    }
}

pub fn kill_all(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = commands::kill_all(&app.state::<App>()).await {
            notice(&app, true, tr!("Couldn't kill every Roblox client: {why}", why = e.message()));
        }
    });
}

fn launch_favourite(app: &AppHandle, id: i64) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = launch(&app, id).await {
            notice(&app, true, tr!("Couldn't launch that favourite: {why}", why = e.message()));
        }
    });
}

async fn launch(app: &AppHandle, id: i64) -> Result<()> {
    let s = app.state::<App>();
    let row = s.db.favourites()?.into_iter().find(|f| f.id == id).ok_or(AppError::NotFound)?;
    let fav = commands::favourite_of(&s, row)?;
    let valid: Vec<i64> = commands::favourite_accounts(&s, &fav)?
        .into_iter()
        .filter(|&a| match s.db.account(a) {
            Ok(a) => a.status == AccountStatus::Valid,
            Err(e) => {
                log::warn!("tray: could not read account {a} of favourite {id}: {e}");
                false
            }
        })
        .collect();
    let ids: Vec<i64> = valid.iter().copied().filter(|&a| !s.tracker.has_live_client(a)).collect();
    if ids.is_empty() && !valid.is_empty() {
        notice(app, false, tr!("Every account of \"{name}\" is already running.", name = fav.name));
        return Ok(());
    }
    match ids.len() {
        0 => {
            show_main(app);
            notice(app, false, tr!("No account of \"{name}\" can launch. Pick accounts for it in RoALT.", name = fav.name));
        }
        1 => {
            // Without the multi-instance lock a new Roblox client ends the running one.
            if !s.multi.is_active() && s.tracker.list().iter().any(|i| i.account_id != ids[0] && i.state != crate::model::InstanceState::Exited) {
                show_main(app);
                notice(app, false, tr!("\"{name}\" wasn't started: another client is running and multi-instance is off.", name = fav.name));
                return Ok(());
            }
            commands::apply_favourite_profile(app, fav.options.profile.as_ref())?;
            let _single = s.bulk.begin_single_launch()?;
            commands::launch_tracked(app, &s, ids[0], fav.target, None, fav.options.fps_cap, true, None).await?;
        }
        _ => {
            commands::apply_favourite_profile(app, fav.options.profile.as_ref())?;
            let delay_ms = s.db.settings()?.launch_delay_ms;
            let req = BulkRequest {
                account_ids: ids,
                target: fav.target,
                delay_ms,
                same_server: fav.options.same_server.unwrap_or(SameServer::PickFirst),
                fps_cap: fav.options.fps_cap,
            };
            crate::launcher::bulk::start(app.clone(), req)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BulkItem, LaunchTarget};

    fn batch(stages: &[BulkStage]) -> BulkProgress {
        BulkProgress {
            batch_id: "b".into(),
            target: LaunchTarget::Place { place_id: 1, launch_data: None },
            same_server: SameServer::Off,
            delay_ms: 0,
            job_id: None,
            items: stages.iter().map(|s| BulkItem { account_id: 1, user_id: 1, stage: s.clone(), instance_id: None }).collect(),
            stopped: None,
            done: false,
            note: None,
        }
    }

    #[test]
    fn the_taskbar_follows_the_batch() {
        use BulkStage::*;
        let mut p = batch(&[InGame, Failed { message: "x".into() }, Joining, Queued, Queued]);
        assert!(matches!(taskbar_state(&p, false), (ProgressBarStatus::Normal, Some(40))));
        assert!(matches!(taskbar_state(&p, true), (ProgressBarStatus::Paused, Some(40))));
        p.done = true;
        assert!(matches!(taskbar_state(&p, true), (ProgressBarStatus::None, None)), "a normal finish");
        p.stopped = Some(crate::launcher::bulk::cancelled());
        assert!(matches!(taskbar_state(&p, false), (ProgressBarStatus::None, None)), "Cancel");
        p.stopped = Some("Roblox refused the launch (403).".into());
        assert!(matches!(taskbar_state(&p, false), (ProgressBarStatus::Error, Some(100))));
        p.done = false;
        assert!(matches!(taskbar_state(&p, false), (ProgressBarStatus::Normal, Some(40))), "still stopping");
        assert!(matches!(taskbar_state(&batch(&[]), false), (ProgressBarStatus::Normal, Some(0))));
    }

    #[test]
    #[cfg(windows)]
    fn the_badge_is_a_round_dot() {
        let px = badge_rgba(16);
        assert_eq!(px.len(), 16 * 16 * 4);
        let alpha = |x: usize, y: usize| px[(y * 16 + x) * 4 + 3];
        assert_eq!((alpha(8, 8), alpha(0, 0), alpha(15, 15)), (255, 0, 0));
        assert_eq!(&px[(8 * 16 + 8) * 4..][..3], &[0xFF, 0xA0, 0x5C]);
    }

    #[test]
    fn trouble_counts_each_account_once() {
        let inst = |account_id, relaunching, state, sign_in_problem| Instance { account_id, relaunching, state, sign_in_problem, ..Instance::sample() };
        let list = [
            inst(1, true, InstanceState::Disconnected, false),
            inst(2, true, InstanceState::InGame, false),
            inst(3, false, InstanceState::InGame, true),
            inst(4, false, InstanceState::Exited, false),
        ];
        assert_eq!(trouble(&[], &list), 2);
        assert_eq!(trouble(&[1, 5], &list), 3);
    }

    #[test]
    fn the_tooltip_says_how_many_need_a_look() {
        let v = |trouble| View { favourites: Vec::new(), locked: false, master: false, running: 0, ended: false, afk: false, watching: false, trouble, lang: "en" };
        assert!(tooltip(&v(2)).ends_with("Needs a look: 2"));
        assert!(!tooltip(&v(0)).contains("Needs a look"));
    }
}
