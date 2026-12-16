#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![cfg_attr(not(windows), allow(dead_code))]

#[macro_use]
mod i18n;

mod activity;
mod autobackup;
mod browse;
mod commands;
mod cookie_export;
mod diagnostics;
mod discord;
mod hotkeys;
mod error;
mod instances;
mod launcher;
mod mcp;
mod http;
mod model;
mod mods;
mod network;
mod performance;
mod preflight;
mod roblox_api;
mod rpc;
mod session;
mod shortcuts;
mod news;
mod online;
mod os_checks;
mod remote;
mod rolimons;
mod self_update;
mod splash;
mod storage;
mod tray;
mod vault;
mod watch;
mod watchdog;
mod webview;

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::window::Color;
use tauri::{App as TauriApp, AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_global_shortcut::ShortcutState;
use tauri_plugin_log::{RotationStrategy, Target, TargetKind};

use crate::error::{AppError, Result};
use crate::model::VaultMode;
use crate::vault::{Secret, cookie_aad};

pub struct App {
    pub db: storage::Db,
    pub vault: vault::Vault,
    pub api: roblox_api::Client,
    pub data_dir: PathBuf,
    pub copied: Mutex<Option<Secret>>,
    pub tracker: instances::Tracker,
    pub multi: instances::multi::Multi,
    pub limiter: instances::limits::Limiter,
    pub tuner: instances::tuner::Tuner,
    pub metrics: instances::metrics::Sampler,
    pub bulk: launcher::bulk::Bulk,
    pub discord: discord::Discord,
    pub update: launcher::update::Updater,
    pub self_update: self_update::SelfUpdater,
    pub network: network::Network,
    pub shutdown: Mutex<Option<i64>>,
    pub close_at: Mutex<Option<i64>>,
    pub rotated_later: Mutex<Vec<(i64, vault::Secret)>>,
    pub remote: remote::Remote,
}

impl App {
    pub fn store_rotated(&self, account_id: i64, cookie: Secret) {
        if self.vault.is_locked() {
            self.rotated_later.lock().unwrap_or_else(|e| e.into_inner()).push((account_id, cookie));
            return;
        }
        match self.save_cookie(account_id, &cookie) {
            Ok(()) => log::info!("stored rotated cookie for account {account_id}"),
            Err(e) => log::warn!("could not store rotated cookie for account {account_id}: {e}"),
        }
    }

    pub fn save_cookie(&self, account_id: i64, cookie: &Secret) -> Result<()> {
        let (user_id, _) = self.db.account_cookie(account_id)?;
        let blob = self.vault.encrypt(&cookie_aad(user_id), cookie.expose().as_bytes())?;
        self.db.set_cookie(account_id, &blob)
    }

    pub fn store_rotated_later(&self) {
        let later = std::mem::take(&mut *self.rotated_later.lock().unwrap_or_else(|e| e.into_inner()));
        later.into_iter().for_each(|(id, cookie)| self.store_rotated(id, cookie));
    }
}

pub const DB_FILE: &str = "roalt.db";
pub const DB_FILES: [&str; 4] = [DB_FILE, "roalt.db-wal", "roalt.db-shm", "roalt.db.key"];
const LOCATION: &str = "location.json";

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Location {
    pub data_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_from: Option<PathBuf>,
}

pub fn default_dir() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("RoALT")
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .unwrap_or_else(std::env::temp_dir)
            .join("RoALT")
    }
}

pub fn data_dir_overridden() -> bool {
    std::env::var_os("ROALT_DATA_DIR").is_some()
}

fn data_dir() -> std::result::Result<(PathBuf, Option<PathBuf>), String> {
    if let Some(d) = std::env::var_os("ROALT_DATA_DIR") {
        return Ok((d.into(), None));
    }
    let default = default_dir();
    let json = std::fs::read_to_string(default.join(LOCATION)).ok();
    chosen_dir(default, json.as_deref())
}

fn chosen_dir(default: PathBuf, json: Option<&str>) -> std::result::Result<(PathBuf, Option<PathBuf>), String> {
    match json.and_then(|j| serde_json::from_str::<Location>(j).ok()) {
        Some(l) if l.data_dir.is_absolute() => {
            if l.data_dir.join(DB_FILE).is_file() {
                Ok((l.data_dir, l.moved_from))
            } else if same_dir(&l.data_dir, &default) {
                Ok((default, None))
            } else {
                Err(tr!(
                    "RoALT's data folder {folder} isn't available (no {db}). Connect that drive and start RoALT again, \
                     or delete {location} to start fresh in the default folder.",
                    folder = l.data_dir.display(),
                    db = DB_FILE,
                    location = default.join(LOCATION).display()
                ))
            }
        }
        _ => Ok((default, None)),
    }
}

pub fn write_location(l: &Location) -> std::io::Result<()> {
    use std::io::Write;
    let dir = default_dir();
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join("location.json.tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(&serde_json::to_vec_pretty(l)?)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(tmp, dir.join(LOCATION))
}

fn path_key(p: &Path) -> Vec<String> {
    let p = std::path::absolute(p).unwrap_or_else(|_| p.to_owned());
    p.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect()
}

pub fn same_dir(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => path_key(a) == path_key(b),
    }
}

fn normalize_absolute(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

pub fn move_target(current: &Path, path: &str) -> Result<PathBuf> {
    let refuse = |why: String| Err(AppError::Invalid(why));
    let path = Path::new(path.trim());
    if !path.is_absolute() {
        return refuse(tr!("Pick a full folder path, like D:\\RoALT."));
    }
    let target = normalize_absolute(&std::path::absolute(path)?);
    if same_dir(&target, current) {
        return refuse(tr!("RoALT already keeps its data there."));
    }
    if path_key(&target).starts_with(&path_key(current)) {
        return refuse(tr!("Pick a folder outside the current data folder."));
    }
    if DB_FILES.iter().any(|f| target.join(f).exists()) {
        return refuse(tr!("That folder already has a RoALT database. Pick another one."));
    }
    Ok(target)
}

fn finish_move(data_dir: &Path, old: &Path) {
    if !remove_old_db(data_dir, old) {
        return;
    }
    if let Err(e) = write_location(&Location { data_dir: data_dir.to_owned(), moved_from: None }) {
        log::warn!("could not update {LOCATION}: {e}");
    }
}

fn remove_old_db(data_dir: &Path, old: &Path) -> bool {
    if same_dir(old, data_dir) {
        return true;
    }
    let mut gone = true;
    for f in DB_FILES {
        match std::fs::remove_file(old.join(f)) {
            Ok(()) => log::info!("deleted {f} from the old data folder {}", old.display()),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                log::warn!("could not delete {f} from the old data folder {}: {e}", old.display());
                gone = false;
            }
        }
    }
    storage::drop_snapshots(&old.join(DB_FILE));
    gone
}

fn main_window(app: &AppHandle, data_dir: &Path, skip_splash: bool, seasonal: bool, hidden: bool) -> std::result::Result<(), String> {
    let failed = |e: tauri::Error| -> ! {
        log::error!("main window failed: {e}");
        fatal_webview2()
    };
    let bg = Color(10, 10, 10, 255);

    let mut builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .title("RoALT")
        .inner_size(splash::DEFAULT.0, splash::DEFAULT.1)
        .visible(false)
        .decorations(false)
        .background_color(bg)
        .data_directory(data_dir.join("webview"))
        .on_navigation(in_app);
    if skip_splash || hidden {
        builder = builder.initialization_script("window.__ROALT_SKIP_SPLASH = true;");
    }
    if seasonal {
        builder = builder.initialization_script("window.__ROALT_SEASONAL = true;");
    }
    if let Some(args) = cdp_args() {
        builder = builder.additional_browser_args(&args);
    }
    let w = match builder.build() {
        Ok(w) => w,
        Err(e) => failed(e),
    };
    webview::log_process_failures(&w);
    if let Err(e) = splash::start(app, &w, skip_splash, hidden) {
        failed(e);
    }
    if hidden {
        set_main_shown(app, false);
    }
    Ok(())
}

// WebView2 refuses a second set of options on one profile, so every window passes the same.
pub(crate) fn cdp_args() -> Option<String> {
    #[cfg(debug_assertions)]
    if let Ok(port) = std::env::var("ROALT_CDP_PORT") {
        return Some(format!("--remote-debugging-port={port} --disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection"));
    }
    None
}

fn main_only(handler: impl Fn(tauri::ipc::Invoke) -> bool + Send + Sync + 'static) -> impl Fn(tauri::ipc::Invoke) -> bool + Send + Sync + 'static {
    move |invoke| {
        if invoke.message.webview_ref().label() != "main" {
            log::warn!("refused command {} from window {}", invoke.message.command(), invoke.message.webview_ref().label());
            invoke.resolver.reject("not allowed");
            return true;
        }
        handler(invoke)
    }
}

fn in_app(url: &url::Url) -> bool {
    let host = url.host_str();
    (host == Some("tauri.localhost") && url.port().is_none() && url.username().is_empty() && url.password().is_none())
        || url.scheme() == "tauri"
        || (cfg!(debug_assertions) && host == Some("localhost"))
}

pub fn restrict_to_user(dir: &Path) {
    restrict_path(dir, true);
}

pub fn restrict_file_to_user(file: &Path) {
    restrict_path(file, false);
}

#[cfg(windows)]
fn restrict_path(path: &Path, is_dir: bool) {
    use std::os::windows::process::CommandExt;
    let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
    let user = std::env::var("USERNAME").unwrap_or_default();
    let flags = if is_dir { "(OI)(CI)F" } else { "F" };
    let done = std::process::Command::new(root.join(r"System32\icacls.exe"))
        .arg(path)
        .args(["/inheritance:r", "/grant:r", &format!("{user}:{flags}"), &format!("*S-1-5-18:{flags}"), &format!("*S-1-5-32-544:{flags}")])
        .creation_flags(0x0800_0000)
        .output();
    match done {
        Ok(o) if o.status.success() => {}
        Ok(o) => log::warn!("could not restrict {}: icacls exit {:?}", path.display(), o.status.code()),
        Err(e) => log::warn!("could not restrict {}: {e}", path.display()),
    }
}

#[cfg(not(windows))]
fn restrict_path(path: &Path, is_dir: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if is_dir { 0o700 } else { 0o600 };
    if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)) {
        log::warn!("could not restrict {}: {e}", path.display());
    }
}

pub(crate) fn vault_held_open(app: &AppHandle) -> bool {
    let s = app.state::<App>();
    crate::webview::signing_in(app)
        || s.update.restarting_fleet()
        || (s.tracker.any_running()
            && (crate::discord::configured(&s)
                || s.db
                    .settings()
                    .inspect_err(|e| log::debug!("vault: could not read settings: {e}"))
                    .is_ok_and(|v| v.relaunches_on() || v.anti_afk.enabled)))
}

fn spawn_auto_lock(handle: AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(20)).await;
            let s = handle.state::<App>();
            if s.vault.mode() != VaultMode::Master || s.vault.is_locked() {
                continue;
            }
            if vault_held_open(&handle) {
                s.vault.touch();
                continue;
            }
            let minutes = s.db.settings().map(|v| v.auto_lock_minutes).unwrap_or_else(|e| {
                log::debug!("auto-lock: could not read settings, using 15 min: {e}");
                15
            });
            if minutes > 0 && s.vault.idle() >= Duration::from_secs(minutes as u64 * 60) {
                commands::lock_vault(&handle);
            }
        }
    });
}

static LOG_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

fn fatal(message: &str) -> ! {
    use std::io::Write;
    log::error!("{message}");
    eprintln!("RoALT fatal error: {message}");
    // Before the log plugin exists `log::error!` goes nowhere, so append the line directly.
    if let Some(dir) = LOG_DIR.get()
        && let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("roalt.log"))
    {
        let _ = writeln!(f, "[fatal] {message}");
    }
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
        // SAFETY: a plain modal message box with no owner window.
        unsafe { MessageBoxW(None, &windows::core::HSTRING::from(message), windows::core::w!("RoALT"), MB_ICONERROR | MB_OK) };
    }
    std::process::exit(1)
}

fn fatal_webview2() -> ! {
    #[cfg(windows)]
    {
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONERROR, MB_YESNO, MessageBoxW, SW_SHOWNORMAL};
        let text = tr!(
            "RoALT couldn't open its window. If this PC was very busy, try starting RoALT again.\n\n\
             Otherwise, RoALT needs the Microsoft Edge WebView2 Runtime. Open Microsoft's download page in your browser now?"
        );
        // SAFETY: plain modal message box; opens Microsoft's WebView2 download link if the user clicks Yes.
        unsafe {
            if MessageBoxW(None, &windows::core::HSTRING::from(text), windows::core::w!("RoALT"), MB_ICONERROR | MB_YESNO) == IDYES {
                let _ = ShellExecuteW(
                    None,
                    windows::core::w!("open"),
                    windows::core::w!("https://go.microsoft.com/fwlink/p/?LinkId=2124703"),
                    None,
                    None,
                    SW_SHOWNORMAL,
                );
            }
        }
        std::process::exit(1)
    }
    #[cfg(not(windows))]
    {
        fatal("RoALT couldn't open its WebKitGTK window. Make sure libwebkit2gtk-4.1 is installed and a Wayland/X11 display is available.")
    }
}

fn panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let what = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "(no message)".into());
        let at = info.location().map(|l| l.to_string()).unwrap_or_default();
        let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
        log::error!("panic in thread {thread} at {at}: {what}");
        log::logger().flush();
        previous(info);
    }));
}

fn set_aside_unreadable(data_dir: &Path) -> bool {
    let secs = commands::now_secs();
    let aside = data_dir.join(format!("unreadable-{secs}"));
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONWARNING, MB_YESNO, MessageBoxW};
        let text = tr!(
            "Windows can't unlock RoALT's database on this account. This happens after a Windows password \
             reset or reinstall, or with a data folder copied from another PC.\n\nStart with an empty \
             database? The old files are kept in {path}.",
            path = aside.display()
        );
        // SAFETY: a plain modal message box with no owner window.
        let answer = unsafe { MessageBoxW(None, &windows::core::HSTRING::from(text), windows::core::w!("RoALT"), MB_ICONWARNING | MB_YESNO) };
        if answer != IDYES {
            return false;
        }
    }
    #[cfg(not(windows))]
    {
        log::warn!("database unreadable; moving old files aside to {}", aside.display());
    }
    let moved = std::fs::create_dir_all(&aside).and_then(|()| {
        DB_FILES.iter().filter(|f| data_dir.join(f).exists()).try_for_each(|f| std::fs::rename(data_dir.join(f), aside.join(f)))
    });
    match &moved {
        Ok(()) => log::warn!("unreadable database moved to {}", aside.display()),
        Err(e) => log::error!("could not move the unreadable database to {}: {e}", aside.display()),
    }
    moved.is_ok()
}

fn init(app: &TauriApp, data_dir: &Path, moved_from: Option<&Path>) -> std::result::Result<(), String> {
    let db_path = data_dir.join(DB_FILE);
    let db = match storage::Db::open(&db_path) {
        Err(AppError::Crypto) if set_aside_unreadable(data_dir) => storage::Db::open(&db_path),
        r => r,
    }
    .map_err(|e| tr!("RoALT can't open its database {path}: {why}", path = db_path.display(), why = e.message()))?;
    let record = db.vault_record().map_err(|e| e.message())?;
    let moved_from = moved_from.filter(|_| record.is_some());
    let vault = match record {
        Some(rec) => vault::Vault::open(&rec).map_err(|e| {
            tr!(
                "RoALT can't open its vault on this Windows account ({why}).\n\nIf this data folder came from another PC or \
                 Windows account, rename {path} and import a .roalt backup.",
                why = e.message(),
                path = db_path.display()
            )
        })?,
        None => {
            let (v, rec) = vault::Vault::create().map_err(|e| e.message())?;
            db.save_vault_record(&rec).map_err(|e| e.message())?;
            v
        }
    };
    if let Some(old) = moved_from {
        finish_move(data_dir, old);
    }
    let handle = app.handle().clone();
    let api = roblox_api::Client::new(Arc::new(move |id, cookie| handle.state::<App>().store_rotated(id, cookie)));
    let settings = db.settings().map_err(|e| e.message())?;
    i18n::set(&settings.language);
    let shutdown = commands::pending_shutdown(&db);
    let close_at = commands::pending_close_at(&db);
    let multi = instances::multi::Multi::new();
    if settings.multi_instance
        && let Err(e) = multi.enable().inspect(|()| {
            if settings.protect_shared_login && multi.has_survivors() {
                multi.lock_shared();
            }
        })
    {
        log::info!("multi-instance not active at start: {e}");
    }
    app.manage(App {
        rotated_later: Mutex::new(Vec::new()),
        db,
        vault,
        api,
        data_dir: data_dir.to_owned(),
        copied: Mutex::new(None),
        tracker: instances::Tracker::new(),
        multi,
        limiter: instances::limits::Limiter::new(),
        tuner: instances::tuner::Tuner::new(),
        metrics: instances::metrics::Sampler::new(),
        bulk: launcher::bulk::Bulk::new(),
        discord: discord::Discord::new(),
        update: launcher::update::Updater::new(),
        self_update: self_update::SelfUpdater::new(),
        network: network::Network::new(),
        shutdown: Mutex::new(shutdown),
        close_at: Mutex::new(close_at),
        remote: remote::Remote::new(),
    });
    if let Some(at) = close_at {
        commands::arm_close_at(app.handle(), at);
    }
    launcher::flags::restore();
    instances::tuner::spawn_lease();
    instances::Tracker::spawn(app.handle().clone());
    let watchdog_restart = std::env::args().any(|a| a == watchdog::TRAY_ARG);
    let locked_restart = watchdog_restart && app.state::<App>().vault.is_locked();
    let background = std::env::args().any(|a| a == mcp::START_ARG);
    let quiet = !locked_restart && (!commands::open_link(app.handle(), std::env::args().skip(1)) || watchdog_restart || background);
    if locked_restart {
        let handle = app.handle().clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            commands::notice(&handle, true, tr!("RoALT restarted after it stopped responding. Unlock the vault so auto-rejoin and Discord alerts can keep running."));
        });
    } else if watchdog_restart {
        let handle = app.handle().clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            commands::notice(&handle, false, tr!("RoALT restarted in the tray after it stopped responding. Your running clients weren't closed."));
        });
    }
    if let Err(e) = commands::set_panic_hotkey(app.handle(), "", &settings.panic_hotkey) {
        let handle = app.handle().clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            commands::notice(&handle, true, tr!("{why} The panic hotkey is off; change it in Settings, Automation.", why = e.message()));
        });
    }
    if let Some(e) = hotkeys::sync(app.handle()).into_iter().next() {
        let handle = app.handle().clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            commands::notice(&handle, true, e.message());
        });
    }
    if let Err(e) = tray::setup(app.handle()) {
        log::warn!("no tray icon: {e}");
    }
    self_update::spawn(app.handle().clone());
    app.manage(splash::Pending::default());
    if quiet {
        // WebView2 starting alongside the client nearly doubled its start-up.
        let (handle, dir, skip, seasonal) = (app.handle().clone(), data_dir.to_owned(), settings.skip_splash, settings.seasonal);
        tauri::async_runtime::spawn(async move {
            launcher::links::started().await;
            if let Err(message) = main_window(&handle, &dir, skip, seasonal, true) {
                fatal(&message);
            }
        });
    } else {
        main_window(app.handle(), data_dir, settings.skip_splash, settings.seasonal, false)?;
    }
    spawn_auto_lock(app.handle().clone());
    instances::afk::spawn(app.handle().clone());
    session::spawn(app.handle().clone());
    network::spawn(app.handle().clone());
    launcher::client_settings::spawn(app.handle().clone());
    discord::spawn(app.handle().clone());
    remote::spawn(app.handle().clone());
    mcp::spawn(app.handle().clone());
    watch::spawn(app.handle().clone());
    rpc::spawn(app.handle().clone());
    launcher::update::spawn(app.handle().clone());
    remind_bandwidth(app.handle().clone());
    watchdog::spawn(app.handle().clone());
    autobackup::spawn(app.handle().clone());
    let sweep_app = app.handle().clone();
    let sweep_dir = data_dir.to_owned();
    let _ = std::thread::Builder::new().name("startup-sweep".into()).spawn(move || {
        instances::leftovers::sweep();
        webview::sweep_temp_profiles(&sweep_dir);
        webview::sweep_dirty_profiles(&sweep_dir);
        cookie_export::sweep(&sweep_dir);
        let _ = std::fs::remove_dir_all(sweep_dir.join("macros"));
        if let Some(s) = sweep_app.try_state::<App>() {
            if let Ok(accounts) = s.db.accounts() {
                webview::sweep_orphan_profiles(&sweep_dir, &accounts.iter().map(|a| a.id).collect::<Vec<_>>());
            }
            mods::library::sweep(&s.db);
            match s.db.prune_cache(commands::now_ms()) {
                Ok(0) => {}
                Ok(n) => log::info!("cache: {n} old rows dropped"),
                Err(e) => log::warn!("cache: old rows not dropped: {e}"),
            }
        }
    });
    Ok(())
}

pub(crate) fn exit_cleanup(app: &AppHandle) {
    instances::tuner::lease_release();
    instances::remote_input::release_now(Duration::from_millis(500));
    let Some(s) = app.try_state::<App>() else { return };
    s.tracker.persist(&s.db, true);
    let now = commands::now_ms();
    if let Err(e) = s.db.add_playtime(&s.tracker.take_playtime(now, true), now) {
        log::warn!("could not record playtime at exit: {e}");
    }
    s.limiter.release_all();
    instances::frames::stop();
    cookie_export::delete_all();
    launcher::client_settings::restore(&s.db);
    launcher::flags::restore();
}

// Windows drops the bandwidth policy when it restarts, and setting it again needs admin rights.
fn remind_bandwidth(handle: AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        if commands::bandwidth(&handle.state::<App>())
            .inspect_err(|e| log::debug!("bandwidth reminder: could not read the limit: {e}"))
            .is_ok_and(|b| b.kbps > 0 && !b.active)
        {
            commands::notice(
                &handle,
                true,
                tr!("The Roblox bandwidth limit is off: Windows clears it when it restarts. Apply it again in Settings > Performance > Network."),
            );
        }
    });
}

static MAIN_SHOWN: AtomicBool = AtomicBool::new(true);

pub(crate) fn main_shown() -> bool {
    MAIN_SHOWN.load(Ordering::Relaxed)
}

// WebView2 isn't told of the tray or a minimize on its own: the page kept counting as visible.
pub(crate) fn set_main_shown(app: &AppHandle, shown: bool) {
    if MAIN_SHOWN.swap(shown, Ordering::Relaxed) == shown {
        return;
    }
    let now = commands::now_ms();
    if shown {
        activity::came_back(app, now);
    } else {
        activity::went_away(now);
    }
    if let Some(wv) = app.get_webview("main") {
        if let Err(e) = if shown { wv.show() } else { wv.hide() } {
            log::warn!("could not tell the page it is {}: {e}", if shown { "shown" } else { "hidden" });
        }
        webview::memory_target(&wv, !shown);
    }
    browse::window_shown(app, shown);
}

#[derive(Debug, PartialEq)]
enum Close {
    Hide,
    Ask,
    BrowseFirst,
    Exit,
}

fn close_action(to_tray: bool, supervising: bool, browse_open: bool) -> Close {
    match (to_tray, supervising, browse_open) {
        (true, ..) => Close::Hide,
        (_, true, _) => Close::Ask,
        (_, _, true) => Close::BrowseFirst,
        _ => Close::Exit,
    }
}

fn supervising(s: &App, v: &model::Settings) -> bool {
    s.tracker.any_running() && (v.auto_rejoin || v.auto_restart_on_crash || !s.tracker.afk_clients().is_empty() || discord::configured(s))
}

pub(crate) fn hide_main(window: &tauri::Window) {
    if let Err(e) = window.hide() {
        log::warn!("could not hide the main window to the tray: {e}");
    }
    set_main_shown(window.app_handle(), false);
}

fn on_window_event(window: &tauri::Window, event: &WindowEvent) {
    // Minimizing and restoring send a resize; Tauri reports the page's size, not 0 × 0.
    if let WindowEvent::Resized(_) = event
        && window.label() == "main"
    {
        let shown = window.is_visible().unwrap_or(true) && !window.is_minimized().unwrap_or(false);
        set_main_shown(window.app_handle(), shown);
    }
    if let WindowEvent::Focused(true) = event
        && window.label() == "main"
    {
        tray::clear_error_progress(window.app_handle());
    }
    if let WindowEvent::Destroyed = event
        && window.label() == "main"
    {
        commands::close_layout_previews(window.app_handle());
    }
    if let WindowEvent::CloseRequested { api, .. } = event
        && window.label() == "main"
    {
        let (to_tray, watching) = window.try_state::<App>().map_or((false, false), |s| {
            match s.db.settings().inspect_err(|e| log::debug!("close: could not read settings, exiting: {e}")) {
                Ok(v) => (v.close_to_tray, supervising(&s, &v)),
                Err(_) => (false, false),
            }
        });
        let action = close_action(to_tray, watching, browse::is_open());
        if action == Close::Hide {
            api.prevent_close();
            hide_main(window);
        } else if action == Close::Ask {
            api.prevent_close();
            tray::show_main(window.app_handle());
            let _ = window.emit("app://close-ask", ());
        } else if action == Close::BrowseFirst {
            api.prevent_close();
            let window = window.clone();
            std::thread::spawn(move || {
                browse::close(window.app_handle());
                if let Err(e) = window.close() {
                    log::warn!("could not close the main window after Browse: {e}");
                }
            });
        }
    }
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some(mcp::ARG) {
        std::process::exit(mcp::bridge());
    }
    watchdog::wait_for_previous();
    webview::clear_webview2_env();
    i18n::set("");
    let (data_dir, moved_from) = data_dir().unwrap_or_else(|e| fatal(&e));
    if let Err(e) = std::fs::create_dir_all(&data_dir) {
        fatal(&tr!("RoALT can't create its data folder {path}: {why}", path = data_dir.display(), why = e));
    }
    let log_dir = data_dir.join("logs");
    let _ = std::fs::create_dir_all(&log_dir);
    let _ = LOG_DIR.set(log_dir.clone());

    tauri::Builder::default()
        // The single-instance plugin must be registered first.
        .plugin(tauri_plugin_single_instance::init(|app, args, _| {
            let background = args.iter().any(|a| a == mcp::START_ARG);
            if commands::open_link(app, args) && !background {
                tray::show_main(app);
            }
        }))
        .plugin(
            tauri_plugin_log::Builder::new()
                .clear_targets()
                .target(Target::new(TargetKind::Folder { path: log_dir, file_name: Some("roalt".into()) }))
                .target(Target::new(TargetKind::Webview))
                .level(log::LevelFilter::Info)
                .level_for("roalt", log::LevelFilter::Debug)
                .max_file_size(5 << 20)
                .rotation_strategy(RotationStrategy::KeepSome(5))
                .build(),
        )
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, key, e| {
                    if e.state != ShortcutState::Pressed {
                        return;
                    }
                    if commands::is_panic_key(key) {
                        tray::kill_all(app);
                    } else if let Some(id) = hotkeys::id_of(key) {
                        tray::on_menu(app, &id);
                    }
                })
                .build(),
        )
        .plugin(tauri_plugin_window_state::Builder::new().with_filter(|label| label == "main").skip_initial_state("main").build())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .setup(move |app| {
            panic_hook();
            if let Err(message) = init(app, &data_dir, moved_from.as_deref()) {
                fatal(&message);
            }
            Ok(())
        })
        .on_window_event(on_window_event)
        .invoke_handler(main_only(tauri::generate_handler![
            commands::vault_status,
            commands::mcp_exe,
            commands::vault_unlock,
            commands::vault_lock,
            commands::vault_set_mode,
            commands::vault_recover,
            commands::vault_recovery_create,
            commands::vault_recovery_save,
            commands::vault_recovery_copy,
            commands::app_activity,
            splash::splash_done,
            commands::accounts_list,
            commands::account_add_cookie,
            commands::accounts_import_cookies,
            commands::accounts_import_ram,
            commands::account_add_login,
            commands::account_sign_in_again,
            commands::account_update,
            commands::accounts_reorder,
            commands::accounts_remove,
            commands::accounts_validate,
            commands::accounts_robux,
            commands::accounts_befriend,
            commands::accounts_sign_out_others,
            commands::account_reveal_cookie,
            commands::account_copy_cookie,
            commands::accounts_export_cookies,
            commands::cookie_export_delete,
            commands::cookie_export_reveal,
            commands::account_info,
            commands::accounts_headshots,
            commands::accounts_presence,
            browse::browse_open,
            browse::browse_bounds,
            browse::browse_card,
            browse::browse_nav,
            browse::browse_close,
            commands::playtime_list,
            commands::games_popular,
            commands::games_search,
            commands::target_parse,
            commands::take_pending_link,
            commands::market_items,
            commands::asset_thumbnails,
            commands::mods_list,
            commands::mods_import,
            commands::mods_export,
            commands::mods_export_name,
            commands::mods_remove,
            commands::mods_set_on,
            commands::mods_reorder,
            commands::user_lookup,
            commands::launch,
            commands::favourites_list,
            commands::favourite_save,
            commands::favourite_remove,
            commands::favourites_reorder,
            commands::join_candidates,
            commands::instances_list,
            commands::instance_close,
            commands::instance_move,
            commands::account_login_cancel,
            commands::instances_close_all,
            commands::instances_clear_ended,
            commands::instance_set_limits,
            commands::instances_apply_limits,
            commands::instance_trim,
            commands::instance_set_anti_afk,
            commands::instance_take_control,
            commands::instances_metrics,
            commands::system_usage,
            commands::own_usage,
            commands::cpu_topology,
            commands::instance_stop_relaunch,
            commands::instances_retry_relaunch,
            commands::relaunch_outage,
            commands::away_report,
            commands::away_dismiss,
            preflight::preflight,
            os_checks::os_checks,
            os_checks::os_fix,
            shortcuts::favourite_shortcut,
            commands::instance_thumbnail,
            commands::instance_thumbs,
            commands::instance_show,
            commands::instances_show_all,
            commands::instance_micro,
            commands::instances_tile,
            commands::layout_preview,
            commands::monitors,
            commands::rpc_preview,
            commands::layout_preview_stop,
            commands::bandwidth_status,
            commands::bandwidth_apply,
            commands::frame_timing_status,
            commands::frame_timing_allow,
            commands::multi_instance_status,
            commands::multi_instance_set,
            commands::multi_instance_take_over,
            commands::roblox_close_all,
            commands::window_to_tray,
            commands::app_quit,
            commands::panic_kill,
            commands::crashes_list,
            commands::diagnostics_text,
            commands::diagnostics_save,
            commands::server_history,
            commands::server_history_recent,
            commands::crash_open_log,
            commands::discord_get,
            commands::discord_set,
            commands::discord_test,
            commands::bulk_launch,
            commands::bulk_cancel,
            commands::bulk_current,
            commands::servers_list,
            commands::game_info,
            commands::game_stats,
            commands::account_value,
            commands::accounts_values,
            commands::account_info_cached,
            commands::player_stats,
            commands::player_value,
            commands::target_place,
            commands::roblox_client,
            commands::roblox_install,
            commands::roblox_launchers,
            commands::roblox_launcher_set,
            commands::news,
            commands::extras,
            commands::online_ping,
            commands::self_update_status,
            commands::self_update_check,
            commands::self_update_install,
            commands::data_dir_info,
            commands::data_dir_open,
            commands::data_dir_move,
            commands::logs_open,
            commands::logs_clean,
            commands::browser_data_reset,
            commands::debug_tail,
            commands::debug_log,
            commands::background_set,
            commands::background_clear,
            commands::background_get,
            commands::shutdown_schedule,
            commands::shutdown_cancel,
            commands::shutdown_status,
            commands::close_at_schedule,
            commands::close_at_cancel,
            commands::close_at_status,
            commands::favourite_apply_profile,
            commands::private_servers_list,
            commands::robux_transactions,
            commands::robux_totals,
            commands::playtime_days,
            commands::crashes_export,
            commands::activity_list,
            commands::activity_export,
            commands::playtime_export,
            commands::groups_list,
            commands::group_save,
            commands::group_remove,
            commands::group_clear_overrides,
            commands::backup_export,
            commands::backup_import,
            commands::config_export,
            commands::config_preview,
            commands::config_import,
            commands::auto_backup_status,
            commands::auto_backup_set,
            commands::auto_backup_run,
            commands::auto_backup_test,
            commands::performance_profile,
            commands::game_rules,
            commands::game_rule_set,
            commands::game_rule_remove,
            commands::performance_export,
            commands::performance_read,
            commands::performance_parse,
            commands::performance_benchmark,
            commands::performance_specs,
            commands::performance_insights,
            commands::gpu_adapters,
            commands::insight_dismiss,
            commands::settings_get,
            commands::settings_set,
            commands::network_status,
            commands::remote_status,
            commands::remote_pair_start,
            commands::remote_pair_cancel,
            commands::remote_pair_approve,
            commands::remote_device_revoke,
            commands::security_events,
            commands::tuner_status,
            commands::tuner_log,
            commands::tuner_forget,
            commands::tuner_check,
            commands::tuner_ramp_start,
            commands::tuner_stop,
            commands::tuner_suggestion,
            commands::tuner_pick_remove,
            commands::self_verify,
            commands::network_ledger,
            commands::remote_device_update,
            commands::remote_set_paused,
            commands::remote_push_test,
        ]))
        .build(tauri::generate_context!())
        .unwrap_or_else(|e| fatal(&tr!("RoALT failed to start: {why}", why = e)))
        .run(|app, event| {
            // Before the Exit event: the clipboard plugin has cleaned up by then.
            if let tauri::RunEvent::ExitRequested { code, api, .. } = &event {
                watchdog::exiting();
                // Browse keeps its newest cookie as it closes, which can't run here on the main thread.
                if browse::is_open() && *code != Some(tauri::RESTART_EXIT_CODE) {
                    api.prevent_exit();
                    let (handle, code) = (app.clone(), code.unwrap_or(0));
                    std::thread::spawn(move || {
                        browse::close(&handle);
                        handle.exit(code);
                    });
                    return;
                }
                commands::clear_copied_cookie(app);
            }
            if let tauri::RunEvent::Exit = event {
                log::info!("shutting down");
                exit_cleanup(app);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("roalt-datadir-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"x").unwrap();
    }

    #[test]
    fn closing_asks_only_while_clients_are_looked_after() {
        assert_eq!(close_action(true, true, true), Close::Hide, "the tray setting wins");
        assert_eq!(close_action(false, true, true), Close::Ask);
        assert_eq!(close_action(false, false, true), Close::BrowseFirst);
        assert_eq!(close_action(false, false, false), Close::Exit);
    }

    fn json(data_dir: &Path, moved_from: Option<&Path>) -> String {
        serde_json::to_string(&Location { data_dir: data_dir.into(), moved_from: moved_from.map(Into::into) }).unwrap()
    }

    #[test]
    fn location_json_picks_a_folder_with_a_database() {
        let tmp = temp_dir();
        let (default, moved, empty) = (tmp.join("default"), tmp.join("moved"), tmp.join("empty"));
        touch(&moved.join("roalt.db"));
        std::fs::create_dir_all(&empty).unwrap();
        let pick = |j: Option<&str>| chosen_dir(default.clone(), j).unwrap();

        assert_eq!(pick(None), (default.clone(), None));
        for bad in ["", "{", "[]", "null", r#"{"dataDir": 5}"#, r#"{"movedFrom": "C:\\x"}"#] {
            assert_eq!(pick(Some(bad)), (default.clone(), None), "{bad}");
        }
        assert_eq!(pick(Some(r#"{"dataDir": "relative\\moved"}"#)), (default.clone(), None));
        assert_eq!(pick(Some(&json(&default, Some(&moved)))), (default.clone(), None));
        for gone in [empty.clone(), tmp.join("gone")] {
            let err = chosen_dir(default.clone(), Some(&json(&gone, Some(&default)))).unwrap_err();
            assert!(err.contains(&gone.display().to_string()) && err.contains(LOCATION), "{err}");
        }

        assert_eq!(pick(Some(&json(&moved, None))), (moved.clone(), None));
        assert_eq!(pick(Some(&json(&moved, Some(&default)))), (moved.clone(), Some(default.clone())));
        let extra = format!(r#"{{"dataDir": {}, "later": true}}"#, serde_json::to_string(&moved).unwrap());
        assert_eq!(pick(Some(&extra)), (moved.clone(), None));
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn move_targets() {
        let tmp = temp_dir();
        let current = tmp.join("Current");
        touch(&current.join("roalt.db"));
        let refused = |p: &Path| matches!(move_target(&current, &p.display().to_string()), Err(AppError::Invalid(_)));

        assert!(matches!(move_target(&current, r"relative\folder"), Err(AppError::Invalid(_))));
        assert!(matches!(move_target(&current, ""), Err(AppError::Invalid(_))));
        assert!(refused(&current));
        assert!(refused(&tmp.join("current")));
        assert!(refused(&tmp.join("current/.")));
        assert!(refused(&current.join("sub")));
        assert!(refused(&tmp.join("current/../Current/sub")));
        for f in DB_FILES {
            let taken = tmp.join(format!("taken-{f}"));
            touch(&taken.join(f));
            assert!(refused(&taken), "{f}");
        }

        let new = tmp.join("a/../new");
        assert_eq!(move_target(&current, &format!("  {}  ", new.display())).unwrap(), tmp.join("new"));
        let existing = tmp.join("existing");
        touch(&existing.join("notes.txt"));
        assert_eq!(move_target(&current, &existing.display().to_string()).unwrap(), existing);
        assert!(move_target(&current, &tmp.join("Current2").display().to_string()).is_ok());
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn a_finished_move_deletes_only_the_old_database() {
        let tmp = temp_dir();
        let (old, new) = (tmp.join("old"), tmp.join("new"));
        for f in DB_FILES.iter().chain(&["notes.txt", r"logs\roalt.log", r"webview\x", r"snapshots\roalt-v1.db"]) {
            touch(&old.join(f));
            touch(&new.join(f));
        }
        let left = |dir: &Path| DB_FILES.iter().filter(|f| dir.join(f).exists()).count();

        assert!(remove_old_db(&new, &tmp.join(r"NEW\.\")));
        assert_eq!(left(&new), DB_FILES.len());

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let held = std::fs::File::options().read(true).share_mode(1).open(old.join(DB_FILE)).unwrap();
            assert!(!remove_old_db(&new, &old));
            assert_eq!(left(&old), 1);
            drop(held);
        }

        assert!(remove_old_db(&new, &old));
        assert_eq!(left(&old), 0);
        assert_eq!(left(&new), DB_FILES.len());
        assert!(old.join("notes.txt").exists() && old.join(r"logs\roalt.log").exists() && old.join(r"webview\x").exists());
        assert!(!old.join("snapshots").exists() && new.join(r"snapshots\roalt-v1.db").exists());
        assert!(remove_old_db(&new, &old));
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
