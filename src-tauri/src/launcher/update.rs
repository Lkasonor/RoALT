#[cfg(windows)]
use std::fs::{File, OpenOptions};
#[cfg(windows)]
use std::io::Write;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager};

#[cfg(windows)]
use super::authenticode;
use super::client;
use crate::App;
use crate::commands::{blocking, lock, now_secs};
use crate::error::{AppError, Result};
use crate::model::{ActivityKind, InstallProgress, Instance, InstanceState, LaunchTarget, RobloxClient, WindowLayout};
use crate::roblox_api::endpoints;

pub const CLIENT_EVENT: &str = "roblox://client";
pub const INSTALL_EVENT: &str = "roblox://install";
const CHECK_EVERY: Duration = Duration::from_secs(30 * 60);
#[cfg(windows)]
const MAX_INSTALLER: u64 = 50_000_000;
pub const INSTALL_TIMEOUT: Duration = Duration::from_secs(10 * 60);
#[cfg(windows)]
pub(crate) const FILE_SHARE_READ: u32 = 0x1;
#[cfg(windows)]
fn bootstrapper() -> String {
    tr!("A bootstrapper (e.g. Bloxstrap) manages this Roblox install and keeps it up to date; RoALT leaves it alone.")
}

#[derive(Default)]
pub struct Updater {
    latest: Mutex<Option<String>>,
    sent: Mutex<Option<RobloxClient>>,
    installing: AtomicBool,
    auto_tried: Mutex<Option<String>>,
    probes: Mutex<Vec<(u32, u64, String, u64)>>,
    not_here: Mutex<Option<(String, u64)>>,
    fleet: AtomicBool,
    fleet_tried: Mutex<Option<String>>,
}

const NOT_HERE_FOR: u64 = 30 * 60;

impl Updater {
    pub fn new() -> Self {
        Self::default()
    }

    fn set_latest(&self, v: String) {
        *lock(&self.latest) = Some(v);
    }

    fn not_here(&self, live: &str) -> bool {
        lock(&self.not_here).as_ref().is_some_and(|(v, at)| v == live && now_secs().saturating_sub(*at) < NOT_HERE_FOR)
    }

    pub fn installing(&self) -> bool {
        self.installing.load(Ordering::SeqCst)
    }

    fn begin(&self) -> Result<ClearOnDrop<'_>> {
        self.installing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| AppError::Invalid(tr!("Roblox is already being installed.")))?;
        Ok(ClearOnDrop(&self.installing))
    }

    pub fn restarting_fleet(&self) -> bool {
        self.fleet.load(Ordering::SeqCst)
    }

    pub fn fleet_tried(&self, latest: Option<&str>) -> bool {
        lock(&self.fleet_tried).as_deref() == latest
    }
}

struct ClearOnDrop<'a>(&'a AtomicBool);

impl Drop for ClearOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

pub fn is_version(s: &str) -> bool {
    s.strip_prefix("version-").is_some_and(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

pub fn installed_version(exe: &Path) -> Option<String> {
    let dir = exe.parent()?;
    if !dir.parent()?.file_name()?.eq_ignore_ascii_case("Versions") {
        return None;
    }
    let name = dir.file_name()?.to_str()?.to_ascii_lowercase();
    is_version(&name).then_some(name)
}

pub fn outdated(version: Option<&str>, latest: Option<&str>) -> bool {
    matches!((version, latest), (Some(v), Some(l)) if v != l)
}

pub fn may_auto_update(enabled: bool, c: &RobloxClient, clients_running: usize, busy: bool) -> bool {
    enabled && c.outdated && c.path.is_some() && !c.bootstrapper && clients_running == 0 && !busy
}

#[allow(clippy::too_many_arguments)]
pub fn may_restart_fleet(enabled: bool, c: &RobloxClient, tracked_live: usize, roblox_running: usize, loading: usize, away: bool, busy: bool, tried: bool) -> bool {
    enabled && c.path.is_some() && !c.bootstrapper && tracked_live > 0 && tracked_live == roblox_running && loading == 0 && away && !busy && !tried
}

fn fleet_plan(list: &[Instance]) -> Vec<(i64, LaunchTarget, Option<u32>)> {
    let mut plan: Vec<&Instance> = Vec::new();
    for i in list.iter().filter(|i| i.state != InstanceState::Exited) {
        match plan.iter_mut().find(|p| p.account_id == i.account_id) {
            Some(p) if p.started_at < i.started_at => *p = i,
            Some(_) => {}
            None => plan.push(i),
        }
    }
    plan.into_iter().map(|i| (i.account_id, i.target.clone(), i.fps_cap)).collect()
}

pub async fn restart_fleet(app: AppHandle) {
    let s = app.state::<App>();
    if s.update.fleet.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return;
    }
    let _fleet = ClearOnDrop(&s.update.fleet);
    let latest = lock(&s.update.latest).clone();
    lock(&s.update.fleet_tried).clone_from(&latest);
    let kills = s.bulk.kills();
    let plan = fleet_plan(&s.tracker.list());
    log::info!("restarting {} client(s) for Roblox's update to {latest:?}", plan.len());
    crate::commands::notice(&app, false, tr!("Roblox has an update: closing every client, updating Roblox and starting them again."));
    if let Err(e) = crate::commands::close_running(&s).await {
        log::warn!("fleet restart: could not close the clients: {e}");
    }
    crate::commands::close_idle_tray_copies(&s).await;
    let closed_by = Instant::now() + Duration::from_secs(30);
    while !crate::instances::process::roblox_processes().is_empty() && Instant::now() < closed_by {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let installed = install(&app).await;
    if let Err(e) = &installed {
        crate::commands::notice(&app, true, tr!("Roblox couldn't be updated: {why}", why = e.message()));
    }
    let laid_out = s.db.settings().is_ok_and(|v| v.window_layout != WindowLayout::Off);
    if laid_out {
        s.tracker.reserve_slots(&plan.iter().map(|p| p.0).collect::<Vec<_>>(), true);
    }
    let mut started = 0;
    for (account_id, target, fps_cap) in &plan {
        if s.bulk.kills() != kills {
            break;
        }
        match crate::commands::launch_tracked(&app, &s, *account_id, target.clone(), None, *fps_cap, false, None).await {
            Ok(_) => started += 1,
            Err(e) => log::warn!("fleet restart: account {account_id} not started: {e}"),
        }
    }
    if laid_out {
        crate::instances::layout_batch_done(&app);
    }
    crate::commands::instances_changed(&app);
    let version = installed.ok().and_then(|c| c.version);
    crate::activity::record(&app, None, None, ActivityKind::FleetUpdated, Some(&format!("{started}/{}", plan.len())));
    crate::discord::notify(&app, crate::discord::Event::FleetUpdated { version, started, total: plan.len() });
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn installer_url(version: &str) -> Option<String> {
    is_version(version).then(|| format!("{}{version}-RobloxPlayerInstaller.exe", endpoints::SETUP))
}

// A bootstrapper updating Roblox closes every client.
// Roblox moves the registry's channel per account; bootstrappers mostly keep to production.
#[cfg(any(windows, test))]
fn bootstrapper_would_close(installed: Option<&str>, live: &[Option<&str>], running: usize) -> bool {
    let mut known = live.iter().flatten().peekable();
    running > 0 && known.peek().is_some() && known.all(|l| outdated(installed, Some(l)))
}

#[cfg(windows)]
async fn channel_version(s: &App) -> Option<String> {
    let channel = client::channel()?;
    s.api
        .client_version_on(&channel)
        .await
        .inspect_err(|e| log::info!("bootstrapper check: version of channel {channel} unknown: {e}"))
        .ok()
}

#[cfg(windows)]
pub async fn update_hold(s: &App, closing: usize) -> Option<String> {
    let exe = client::find().ok()?;
    let running = crate::instances::process::roblox_processes().len().saturating_sub(closing);
    if running == 0 {
        return None;
    }
    if let Some(installed) = client::bootstrapper_version(&exe) {
        let (production, channel) = (production_version(s).await, channel_version(s).await);
        if !bootstrapper_would_close(Some(&installed), &[production.as_deref(), channel.as_deref()], running) {
            return None;
        }
        log::info!(
            "launch held: the bootstrapper has {installed}, Roblox's live is {production:?} (production) and {channel:?} (channel {:?}), {running} client(s) running",
            client::channel()
        );
        return Some(tr!("Roblox has an update, and your bootstrapper (e.g. Bloxstrap) would close every running client to install it. Close your clients first, then launch."));
    }
    if client::managed_by_bootstrapper(&exe) {
        return None;
    }
    let live = production_version(s).await?;
    if client::installed_build(&live).is_some() || not_here(s, &live) {
        return None;
    }
    Some(tr!("Roblox has an update, and installing it would close every running client. Close your clients first, then launch."))
}

#[cfg(not(windows))]
pub async fn update_hold(_s: &App, _closing: usize) -> Option<String> {
    // Sober manages its own Roblox updates through Flatpak; RoALT never installs over it.
    None
}

pub fn note_started(s: &App, exe: &client::ClientExe, production: bool, pid: u32, started: u64) {
    let Some(live) = lock(&s.update.latest).clone() else { return };
    if !production || exe.bootstrapper || pid == 0 || client::installed_build(&live).is_some() {
        return;
    }
    let mut probes = lock(&s.update.probes);
    probes.retain(|(p, t, _, _)| crate::instances::process::start_time(*p) == Some(*t));
    probes.push((pid, started, live, now_secs()));
}

fn not_here(s: &App, live: &str) -> bool {
    if s.update.not_here(live) {
        return true;
    }
    if crate::instances::process::installer_running() || !not_rolled_out(live, &probe_results(s)) {
        return false;
    }
    log::info!("Roblox lists {live} as live, but a client RoALT started asking for it got into a game on an older build: not rolled out to this PC yet, launches go on");
    *lock(&s.update.not_here) = Some((live.to_owned(), now_secs()));
    true
}

fn probe_results(s: &App) -> Vec<(String, Option<String>, bool)> {
    let probes = lock(&s.update.probes).clone();
    let list = s.tracker.list();
    let now = now_secs();
    probes
        .into_iter()
        .filter(|(pid, t, _, noted)| now.saturating_sub(*noted) < NOT_HERE_FOR && crate::instances::process::start_time(*pid) == Some(*t))
        .map(|(pid, _, asked, _)| {
            let now = crate::instances::process::exe_path(pid).and_then(|e| installed_version(&e));
            let in_game = list.iter().any(|i| i.pid == pid && i.state == crate::model::InstanceState::InGame);
            (asked, now, in_game)
        })
        .collect()
}

// Roblox lists a version before every PC gets it (staged rollouts).
fn not_rolled_out(live: &str, probes: &[(String, Option<String>, bool)]) -> bool {
    probes.iter().any(|(asked, now, in_game)| asked == live && *in_game && now.as_deref().is_some_and(|v| v != live))
}

async fn production_version(s: &App) -> Option<String> {
    match s.api.client_version().await {
        Ok(v) => {
            s.update.set_latest(v.clone());
            Some(v)
        }
        Err(e) => {
            log::info!("launch: Roblox version check failed, using the last one known: {e}");
            lock(&s.update.latest).clone()
        }
    }
}

// Roblox rewrites clientExe and the registry's channel for whichever account last played; a client
// whose build differs from the channel it asks about runs the installer, which closes every client.
#[cfg(windows)]
pub async fn launch_client(s: &App) -> Result<(client::ClientExe, bool, bool)> {
    let exe = client::find()?;
    let managed = client::managed_by_bootstrapper(&exe);
    let live = if managed { None } else { production_version(s).await };
    let chosen = launch_choice(exe, managed, live.as_deref(), client::installed_build);
    log::info!(
        "launching {} (production: {}, bootstrapper manages this install: {managed}, Roblox's live version: {live:?}, channel: {:?}, roblox-player handler: {:?})",
        chosen.0.path.display(),
        chosen.1,
        client::channel(),
        client::handler(),
    );
    let updates = chosen.1 && live.as_deref().is_some_and(|v| client::installed_build(v).is_none());
    if updates {
        log::warn!("Roblox's live version isn't installed: the updated client won't have this launch's graphics flags, which go in the old version's folder");
    }
    Ok((chosen.0, chosen.1, updates))
}

#[cfg(not(windows))]
pub async fn launch_client(s: &App) -> Result<(client::ClientExe, bool, bool)> {
    let exe = client::find()?;
    // Sober updates Roblox inside its Flatpak; keep the UI's latest version fresh without holding launches.
    let live = production_version(s).await;
    let chosen = launch_choice(exe, true, live.as_deref(), client::installed_build);
    log::info!(
        "launching {} with Sober (production: {}, Roblox's live version: {live:?}, channel: {:?}, roblox-player handler: {:?})",
        chosen.0.path.display(),
        chosen.1,
        client::channel(),
        client::handler(),
    );
    Ok((chosen.0, false, false))
}

fn launch_choice(exe: client::ClientExe, managed: bool, live: Option<&str>, installed: impl FnOnce(&str) -> Option<PathBuf>) -> (client::ClientExe, bool) {
    let Some(live) = live.filter(|_| !managed) else { return (exe, false) };
    match installed(live) {
        Some(path) => (client::ClientExe { path, bootstrapper: false }, true),
        None => (exe, true),
    }
}

pub fn client(s: &App) -> RobloxClient {
    let exe = client::find().ok();
    let bootstrapper = exe.as_ref().is_some_and(client::managed_by_bootstrapper);
    let version = exe.as_ref().filter(|_| !bootstrapper).and_then(|e| installed_version(&e.path));
    let latest = lock(&s.update.latest).clone();
    let stale = latest.as_deref().is_some_and(|l| client::installed_build(l).is_none() && !not_here(s, l));
    let build = version.clone().or_else(|| exe.as_ref().and_then(client::bootstrapper_version));
    RobloxClient {
        path: exe.map(|e| e.path.display().to_string()),
        bootstrapper,
        outdated: stale && outdated(version.as_deref(), latest.as_deref()),
        version,
        latest,
        multi: crate::instances::multi::health(&s.db, build.as_deref()),
        build,
    }
}

pub fn publish(app: &AppHandle) -> RobloxClient {
    let s = app.state::<App>();
    super::links::reclaim(&s);
    let c = client(&s);
    let mut sent = lock(&s.update.sent);
    if sent.as_ref() != Some(&c) {
        let _ = app.emit(CLIENT_EVENT, &c);
        *sent = Some(c.clone());
    }
    c
}

pub fn spawn(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(3)).await;
        loop {
            check(&app).await;
            tokio::time::sleep(CHECK_EVERY).await;
        }
    });
}

async fn check(app: &AppHandle) {
    let s = app.state::<App>();
    match s.api.client_version().await {
        Ok(v) => s.update.set_latest(v),
        Err(e) => log::info!("Roblox version check failed: {e}"),
    }
    let c = publish(app);
    let enabled = s.db.settings().inspect_err(|e| log::warn!("auto-update: settings unreadable, skipped: {e}")).is_ok_and(|v| v.auto_update);
    let running = crate::instances::process::roblox_processes().len();
    if !may_auto_update(enabled, &c, running, s.bulk.any_busy() || s.update.installing() || s.self_update.installing() || s.update.restarting_fleet()) {
        return;
    }
    {
        let mut tried = lock(&s.update.auto_tried);
        if *tried == c.latest {
            return;
        }
        tried.clone_from(&c.latest);
    }
    log::info!("auto-update: {:?} → {:?}", c.version, c.latest);
    match install(app).await {
        Ok(c) => crate::commands::notice(
            app,
            false,
            match c.version.as_deref() {
                Some(v) => tr!("Roblox was updated to {version}.", version = v),
                None => tr!("Roblox was updated to the latest version."),
            },
        ),
        Err(e) => crate::commands::notice(app, true, tr!("Roblox couldn't be updated: {why}", why = e.message())),
    }
}

pub async fn install(app: &AppHandle) -> Result<RobloxClient> {
    let s = app.state::<App>();
    let installing = s.update.begin()?;
    let result = run_install(app, &s).await;
    drop(installing);
    let _ = app.emit(
        INSTALL_EVENT,
        match &result {
            Ok(()) => InstallProgress::Done,
            Err(e) => InstallProgress::Error { message: e.message() },
        },
    );
    if let Err(e) = &result {
        log::warn!("Roblox install failed: {e}");
    }
    result.map(|()| publish(app))
}

#[cfg(windows)]
async fn run_install(app: &AppHandle, s: &App) -> Result<()> {
    if s.bulk.any_busy() {
        return Err(AppError::Invalid(tr!("Wait for the running launch, batch or auto-rejoin to finish, then install Roblox.")));
    }
    if !crate::instances::process::roblox_processes().is_empty() {
        return Err(AppError::Invalid(tr!("Close every Roblox client first: installing Roblox ends them.")));
    }
    if client::find().is_ok_and(|e| client::managed_by_bootstrapper(&e)) {
        return Err(AppError::Invalid(bootstrapper()));
    }
    let emit = |p: InstallProgress| {
        let _ = app.emit(INSTALL_EVENT, p);
    };
    emit(InstallProgress::Downloading { percent: 0 });
    let version = s.api.client_version().await?;
    *lock(&s.update.latest) = Some(version.clone());
    let url = installer_url(&version).ok_or_else(|| AppError::Roblox("unexpected version name".into()))?;

    let dir = TempDir::new("roalt-install-")?;
    let mut shown = 0;
    let bytes = s
        .api
        .download(&url, MAX_INSTALLER, |got, total| {
            let percent = total.map_or(0, |t| (got.saturating_mul(100) / t.max(1)).min(100) as u8);
            if percent != shown {
                shown = percent;
                emit(InstallProgress::Downloading { percent });
            }
        })
        .await?;
    let exe = dir.0.join("RobloxPlayerInstaller.exe");
    File::create_new(&exe)?.write_all(&bytes)?;
    drop(bytes);
    let pinned = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&exe)?;

    emit(InstallProgress::Verifying);
    let checked = exe.clone();
    blocking(move || authenticode::verify(&checked, authenticode::ROBLOX)).await??;

    emit(InstallProgress::Installing);
    log::info!("running Roblox's installer ({version}, signature checked)");
    let code = blocking(move || run(&exe, INSTALL_TIMEOUT)).await??;
    drop(pinned);
    if code == Some(0) {
        log::info!("Roblox's installer exited with {code:?}");
    } else {
        log::warn!("Roblox's installer exited with {code:?}");
    }
    match client::find() {
        Ok(e) => {
            let installed = installed_version(&e.path);
            if installed.as_deref() != Some(version.as_str()) {
                return Err(AppError::Internal(match installed.as_deref() {
                    Some(v) => tr!("Roblox's installer finished, but Roblox is still on {version}.", version = v),
                    None => tr!("Roblox's installer finished, but Roblox is still on an unknown version."),
                }));
            }
            Ok(())
        }
        Err(_) => Err(AppError::Internal(tr!("Roblox's installer finished, but Roblox wasn't found. Install it from roblox.com."))),
    }
}

#[cfg(not(windows))]
async fn run_install(app: &AppHandle, s: &App) -> Result<()> {
    if s.bulk.any_busy() {
        return Err(AppError::Invalid(tr!("Wait for the running launch, batch or auto-rejoin to finish, then install Roblox.")));
    }
    if !crate::instances::process::roblox_processes().is_empty() {
        return Err(AppError::Invalid(tr!("Close every Roblox client first: installing Roblox ends them.")));
    }
    let exe = client::find()?;
    let emit = |p: InstallProgress| {
        let _ = app.emit(INSTALL_EVENT, p);
    };
    if exe.path.file_name().is_some_and(|n| n.to_str().is_some_and(|n| n == "flatpak")) {
        emit(InstallProgress::Installing);
        let flatpak = exe.path.clone();
        log::info!("updating Sober through Flatpak");
        blocking(move || run_flatpak_update(&flatpak, INSTALL_TIMEOUT)).await??;
    } else {
        log::info!("Sober is managed outside Flatpak ({}); nothing to update", exe.path.display());
    }
    Ok(())
}

#[cfg(not(windows))]
fn run_flatpak_update(flatpak: &Path, timeout: Duration) -> Result<()> {
    let mut cmd = Command::new(flatpak);
    if let Some(dir) = client::flatpak_user_dir() {
        cmd.env("FLATPAK_USER_DIR", dir);
    }
    cmd.arg("update");
    if let Some(installation) = client::flatpak_installation_flag() {
        cmd.arg(installation);
    }
    let mut child = cmd
        .args(["-y", "org.vinegarhq.Sober"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| AppError::Internal(tr!("Could not start Sober's update: {why}", why = e)))?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return Ok(());
            }
            let code = status.code().map_or("signal".to_owned(), |c| c.to_string());
            return Err(AppError::Internal(tr!("Sober's update failed (exit {code}).", code = code)));
        }
        if Instant::now() > deadline {
            if let Err(e) = child.kill() {
                log::warn!("could not end Sober's update (pid {}): {e}", child.id());
            }
            if let Err(e) = child.wait() {
                log::warn!("could not wait for Sober's update (pid {}): {e}", child.id());
            }
            return Err(AppError::Internal(tr!("Sober's update took over 10 minutes and was stopped. Try again.")));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(windows)]
fn run(exe: &Path, timeout: Duration) -> Result<Option<i32>> {
    let dir = exe.parent().ok_or_else(|| AppError::Internal("installer folder unknown".into()))?;
    let mut child = Command::new(exe)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| AppError::Internal(tr!("Could not start Roblox's installer: {why}", why = e)))?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.code());
        }
        if Instant::now() > deadline {
            if let Err(e) = child.kill() {
                log::warn!("could not end Roblox's installer (pid {}): {e}", child.id());
            }
            if let Err(e) = child.wait() {
                log::warn!("could not wait for Roblox's installer (pid {}): {e}", child.id());
            }
            return Err(AppError::Internal(tr!("Roblox's installer took over 10 minutes and was stopped. Try again, or install Roblox from roblox.com.")));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new(prefix: &str) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("{prefix}{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            log::warn!("could not delete {}: {e}", self.0.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MultiHealth;

    #[test]
    fn version_names() {
        assert!(is_version("version-9ac8595712b447a7"));
        for bad in [
            "",
            "version-",
            "version-9ac8595712b447a",
            "version-9ac8595712b447a77",
            "version-9AC8595712B447A7",
            "version-9ac8595712b447g7",
            "Version-9ac8595712b447a7",
            "version-9ac8595712b447a7/../x",
            " version-9ac8595712b447a7",
        ] {
            assert!(!is_version(bad), "{bad:?}");
        }
        assert_eq!(
            installer_url("version-9ac8595712b447a7").as_deref(),
            Some("https://setup.rbxcdn.com/version-9ac8595712b447a7-RobloxPlayerInstaller.exe")
        );
        assert_eq!(installer_url("version-x?y"), None);
    }

    #[test]
    fn version_folders() {
        let v = |p: &str| installed_version(Path::new(p));
        let own = "C:/Users/you/AppData/Local/Roblox/Versions/version-9ac8595712b447a7/RobloxPlayerBeta.exe";
        assert_eq!(v(own).as_deref(), Some("version-9ac8595712b447a7"));
        assert_eq!(v("D:/R/VERSIONS/Version-9AC8595712B447A7/RobloxPlayerBeta.exe").as_deref(), Some("version-9ac8595712b447a7"));
        assert_eq!(v("C:/Users/you/AppData/Local/Bloxstrap/Bloxstrap.exe"), None);
        assert_eq!(v("C:/Roblox/Other/version-9ac8595712b447a7/RobloxPlayerBeta.exe"), None);
        assert_eq!(v("C:/Roblox/Versions/version-xyz/RobloxPlayerBeta.exe"), None);
        assert_eq!(v("RobloxPlayerBeta.exe"), None);
    }

    fn roblox(version: Option<&str>, latest: Option<&str>, bootstrapper: bool) -> RobloxClient {
        RobloxClient {
            path: Some(r"C:\x\RobloxPlayerBeta.exe".into()),
            bootstrapper,
            version: version.map(Into::into),
            latest: latest.map(Into::into),
            outdated: outdated(version, latest),
            build: version.map(Into::into),
            multi: MultiHealth::Untested,
        }
    }

    #[test]
    fn launches_production_unless_a_bootstrapper_manages_it_or_the_version_is_unknown() {
        let found = client::ClientExe { path: PathBuf::from(r"C:\R\version-test\RobloxPlayerBeta.exe"), bootstrapper: false };
        let prod = PathBuf::from(r"C:\R\version-live\RobloxPlayerBeta.exe");
        let there = |v: &str| (v == "version-live").then(|| prod.clone());
        let (exe, production) = launch_choice(found.clone(), false, Some("version-live"), there);
        assert_eq!((exe.path, production), (prod.clone(), true));
        assert_eq!(launch_choice(found.clone(), false, Some("version-new"), there), (found.clone(), true), "missing: the client updates itself");
        assert_eq!(launch_choice(found.clone(), false, None, there), (found.clone(), false), "unknown: as before");
        assert_eq!(launch_choice(found.clone(), true, Some("version-live"), there), (found, false), "a bootstrapper's own");
    }

    #[test]
    fn holds_a_launch_only_when_a_bootstrapper_would_close_clients() {
        let (a, b) = ("version-aaaaaaaaaaaaaaaa", "version-bbbbbbbbbbbbbbbb");
        let c = "version-cccccccccccccccc";
        assert!(bootstrapper_would_close(Some(a), &[Some(b), None], 1));
        assert!(!bootstrapper_would_close(Some(a), &[Some(b), None], 0), "nothing to close");
        assert!(!bootstrapper_would_close(Some(a), &[Some(a), None], 3), "up to date");
        assert!(!bootstrapper_would_close(None, &[Some(b), None], 3), "unknown");
        assert!(!bootstrapper_would_close(Some(a), &[None, None], 3), "unknown");
        assert!(!bootstrapper_would_close(Some(a), &[Some(a), Some(c)], 3), "up to date on production");
        assert!(!bootstrapper_would_close(Some(c), &[Some(a), Some(c)], 3), "up to date on the channel");
        assert!(bootstrapper_would_close(Some(b), &[Some(a), Some(c)], 3), "behind both");
    }

    #[test]
    fn a_probe_in_a_game_on_an_old_build_means_not_rolled_out() {
        let (old, live) = (Some("version-aaaaaaaaaaaaaaaa".to_owned()), "version-bbbbbbbbbbbbbbbb");
        let probe = |asked: &str, now: Option<String>, in_game| (asked.to_owned(), now, in_game);
        assert!(not_rolled_out(live, &[probe(live, old.clone(), true)]), "asked for it, got into a game, not updated");
        assert!(!not_rolled_out(live, &[probe(live, old.clone(), false)]), "not in a game yet: may still be updating");
        assert!(!not_rolled_out(live, &[probe("version-cccccccccccccccc", old.clone(), true)]), "asked for another live version");
        assert!(!not_rolled_out(live, &[probe(live, None, true)]), "version unknown");
        assert!(!not_rolled_out(live, &[probe(live, Some(live.to_owned()), true)]), "it did update");
        assert!(!not_rolled_out(live, &[]));
        assert!(not_rolled_out(live, &[probe(live, None, true), probe(live, old, true)]), "any one is enough");
    }

    #[cfg(windows)]
    #[test]
    fn a_custom_install_folder_counts() {
        let exe = Path::new(r"D:\Games\Roblox\Versions\version-aaaaaaaaaaaaaaaa\RobloxPlayerBeta.exe");
        assert_eq!(client::versions_dir_of(exe), Some(PathBuf::from(r"D:\Games\Roblox\Versions")));
        assert_eq!(client::versions_dir_of(Path::new(r"C:\Bloxstrap\Bloxstrap.exe")), None);
    }

    #[test]
    fn outdated_and_auto_update_gate() {
        let (a, b) = ("version-aaaaaaaaaaaaaaaa", "version-bbbbbbbbbbbbbbbb");
        assert!(outdated(Some(a), Some(b)));
        assert!(!outdated(Some(a), Some(a)));
        assert!(!outdated(None, Some(b)), "unknown install: not outdated");
        assert!(!outdated(Some(a), None), "not checked yet");

        let old = roblox(Some(a), Some(b), false);
        assert!(may_auto_update(true, &old, 0, false));
        assert!(!may_auto_update(false, &old, 0, false), "off");
        assert!(!may_auto_update(true, &old, 1, false), "a client runs");
        assert!(!may_auto_update(true, &old, 0, true), "a launch, batch or install runs");
        assert!(!may_auto_update(true, &roblox(Some(a), Some(a), false), 0, false), "up to date");
        assert!(!may_auto_update(true, &RobloxClient { bootstrapper: true, ..old.clone() }, 0, false), "bootstrapper");
        assert!(!may_auto_update(true, &RobloxClient { path: None, ..old }, 0, false), "not installed");
    }

    #[test]
    fn restarts_the_fleet_only_when_every_gate_passes() {
        let (a, b) = ("version-aaaaaaaaaaaaaaaa", "version-bbbbbbbbbbbbbbbb");
        let old = roblox(Some(a), Some(b), false);
        assert!(may_restart_fleet(true, &old, 2, 2, 0, true, false, false));
        assert!(!may_restart_fleet(false, &old, 2, 2, 0, true, false, false), "off");
        assert!(!may_restart_fleet(true, &RobloxClient { bootstrapper: true, ..old.clone() }, 2, 2, 0, true, false, false), "bootstrapper");
        assert!(!may_restart_fleet(true, &RobloxClient { path: None, ..old.clone() }, 2, 2, 0, true, false, false), "not installed");
        assert!(!may_restart_fleet(true, &old, 2, 3, 0, true, false, false), "a Roblox process RoALT doesn't track");
        assert!(!may_restart_fleet(true, &old, 0, 0, 0, true, false, false), "nothing to restart");
        assert!(!may_restart_fleet(true, &old, 2, 2, 1, true, false, false), "a client is loading");
        assert!(!may_restart_fleet(true, &old, 2, 2, 0, false, false, false), "the user is here");
        assert!(!may_restart_fleet(true, &old, 2, 2, 0, true, true, false), "busy");
        assert!(!may_restart_fleet(true, &old, 2, 2, 0, true, false, true), "already tried for this version");
    }

    #[test]
    fn the_fleet_plan_takes_each_live_account_once_at_its_newest_client() {
        let inst = |id: &str, account_id, started_at, state, place_id, fps_cap| Instance {
            id: id.into(),
            account_id,
            started_at,
            state,
            target: LaunchTarget::Place { place_id, launch_data: None },
            fps_cap,
            ..Instance::sample()
        };
        let list = [
            inst("a", 1, 10, InstanceState::Disconnected, 100, Some(30)),
            inst("b", 2, 20, InstanceState::Exited, 200, None),
            inst("c", 1, 30, InstanceState::InGame, 101, Some(60)),
            inst("d", 3, 40, InstanceState::InGame, 300, None),
        ];
        assert_eq!(
            fleet_plan(&list),
            [(1, LaunchTarget::Place { place_id: 101, launch_data: None }, Some(60)), (3, LaunchTarget::Place { place_id: 300, launch_data: None }, None)]
        );
    }

    #[cfg(windows)]
    #[test]
    fn run_waits_for_a_write_locked_program() {
        let system = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        let dir = TempDir::new("roalt-install-").unwrap();
        let exe = dir.0.join("ping-copy.exe");
        std::fs::copy(system.join(r"System32\PING.EXE"), &exe).unwrap();
        let pinned = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&exe).unwrap();
        assert!(OpenOptions::new().write(true).open(&exe).is_err(), "no writer while pinned");
        // PING without arguments prints its usage and exits 1.
        assert_eq!(run(&exe, Duration::from_secs(30)).unwrap(), Some(1));
        drop(pinned);
        let path = dir.0.clone();
        drop(dir);
        assert!(!path.exists());
        assert!(run(&path.join("missing.exe"), Duration::from_secs(1)).is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn temp_dir_is_removed_on_drop() {
        let dir = TempDir::new("roalt-install-").unwrap();
        let path = dir.0.clone();
        assert!(path.is_dir());
        drop(dir);
        assert!(!path.exists());
    }
}
