#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
#[cfg(any(windows, test))]
use std::time::SystemTime;

#[cfg(windows)]
use windows::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, REG_ROUTINE_FLAGS, REG_SZ, RRF_RT_REG_DWORD, RRF_RT_REG_MULTI_SZ, RRF_RT_REG_SZ,
    RegCloseKey, RegDeleteKeyValueW, RegGetValueW, RegOpenKeyExW, RegSetKeyValueW,
};
#[cfg(windows)]
use windows::core::{HSTRING, PCWSTR};

use crate::error::{AppError, Result};
use crate::vault::Secret;

const PLAYER: &str = "RobloxPlayerBeta.exe";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientExe {
    pub path: PathBuf,
    pub bootstrapper: bool,
}

#[cfg(windows)]
const ENVIRONMENTS: [(HKEY, &str); 3] = [
    (HKEY_CURRENT_USER, r"Software\ROBLOX Corporation\Environments\roblox-player"),
    (HKEY_LOCAL_MACHINE, r"SOFTWARE\ROBLOX Corporation\Environments\roblox-player"),
    (HKEY_LOCAL_MACHINE, r"SOFTWARE\WOW6432Node\ROBLOX Corporation\Environments\roblox-player"),
];

// Roblox's registry can still name a version folder its updater deleted.
#[cfg(windows)]
pub fn find() -> Result<ClientExe> {
    let own = ENVIRONMENTS.into_iter().filter_map(|(root, key)| reg_string(root, key, Some("clientExe")).map(unquote));
    let named = ENVIRONMENTS
        .into_iter()
        .filter_map(|(root, key)| reg_string(root, key, Some("version")))
        .flat_map(|v| versions_dirs().into_iter().map(move |d| d.join(&v).join(PLAYER)));
    let path = handlers()
        .filter(|p| !is_roblox(p))
        // Bootstrappers point clientExe at their own copy.
        .chain(roblox_own())
        .chain(own)
        .chain(handlers())
        .chain(named)
        // Roblox may record the path a client ran from, which can be our modded copy.
        .find(|p| p.is_file() && !in_store(p) && !crate::mods::is_ours(p))
        .or_else(|| newest(versions_dirs().iter().flat_map(|d| players_in(d)).filter(|(p, _)| !in_store(p))));
    let path = path.ok_or_else(|| {
        log::warn!("no Roblox client: none in the registry (clientExe, roblox-player handler, version) or under {} (Store builds excluded)", versions_dirs().iter().map(|d| d.display().to_string()).collect::<Vec<_>>().join("; "));
        AppError::Invalid(tr!(
            "Roblox isn't installed. Install it from roblox.com, then try again. (The Microsoft Store version can't be used: install the one from roblox.com.)"
        ))
    })?;
    Ok(ClientExe { bootstrapper: !is_player(&path), path })
}

#[cfg(not(windows))]
pub fn find() -> Result<ClientExe> {
    if let Some(bin) = std::env::var_os("ROALT_SOBER_BIN").filter(|b| !b.is_empty()) {
        let path = PathBuf::from(bin);
        if (path.is_file() || path.components().count() == 1) && !crate::mods::is_ours(&path) {
            return Ok(ClientExe { path, bootstrapper: false });
        }
        log::warn!("ROALT_SOBER_BIN={} isn't a file", path.display());
        return Err(AppError::Invalid(tr!(
            "ROALT_SOBER_BIN points to {path}, which isn't a file. Set it to Sober's program or unset it to use Flatpak.",
            path = path.display()
        )));
    }
    if flatpak_sober_installed() {
        return Ok(ClientExe { path: PathBuf::from("flatpak"), bootstrapper: false });
    }
    log::warn!("no Sober client: `flatpak info org.vinegarhq.Sober` failed and ROALT_SOBER_BIN isn't set");
    Err(AppError::Invalid(tr!(
        "Sober isn't installed. Install it with Flatpak (flatpak install flathub org.vinegarhq.Sober), then try again."
    )))
}

#[cfg(not(windows))]
fn flatpak_sober_installed() -> bool {
    flatpak_installation_flag().is_some()
}

#[cfg(not(windows))]
pub(crate) fn flatpak_installation_flag() -> Option<&'static str> {
    // `flatpak run` defaults to the system installation even when Sober is user-installed.
    for scope in ["--user", "--system"] {
        let mut cmd = Command::new("flatpak");
        if let Some(dir) = flatpak_user_dir() {
            cmd.env("FLATPAK_USER_DIR", dir);
        }
        if cmd
            .args(["info", scope, "org.vinegarhq.Sober"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            return Some(scope);
        }
    }
    None
}

#[cfg(windows)]
fn handler_commands() -> impl Iterator<Item = String> {
    [
        (HKEY_CURRENT_USER, r"Software\Classes\roblox-player\shell\open\command"),
        (HKEY_CLASSES_ROOT, r"roblox-player\shell\open\command"),
    ]
    .into_iter()
    .filter_map(|(root, key)| reg_string(root, key, None))
}

#[cfg(windows)]
fn all_handlers() -> impl Iterator<Item = PathBuf> {
    handler_commands().filter_map(|c| Some(split_command(&c)?.0)).map(|h| {
        let player = h.with_file_name(PLAYER);
        if is_roblox_launcher(&h) && player.is_file() { player } else { h }
    })
}

#[cfg(windows)]
fn handlers() -> impl Iterator<Item = PathBuf> {
    all_handlers().filter(|p| !is_roalt(p))
}

#[cfg(windows)]
pub fn handler() -> Option<PathBuf> {
    all_handlers().find(|p| p.is_file())
}

#[cfg(not(windows))]
pub fn handler() -> Option<PathBuf> {
    let out = Command::new("xdg-mime")
        .args(["query", "default", "x-scheme-handler/roblox-player"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let desktop = stdout.lines().next()?.trim();
    if desktop.is_empty() || desktop.contains('/') {
        return None;
    }
    let file = desktop_file(desktop)?;
    let text = std::fs::read_to_string(file).ok()?;
    let exec = text.lines().find_map(|line| line.strip_prefix("Exec="))?.trim();
    let (path, _) = split_command(exec)?;
    (!path.as_os_str().is_empty()).then_some(path)
}

#[cfg(not(windows))]
fn desktop_file(id: &str) -> Option<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(data) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(data).join("applications"));
    } else if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(home).join(".local/share/applications"));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(home).join(".local/share/flatpak/exports/share/applications"));
    }
    dirs.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    if let Some(data_dirs) = std::env::var_os("XDG_DATA_DIRS").filter(|v| !v.is_empty()) {
        dirs.extend(std::env::split_paths(&data_dirs).map(|d| d.join("applications")));
    }
    dirs.extend([PathBuf::from("/usr/local/share/applications"), PathBuf::from("/usr/share/applications")]);
    dirs.into_iter().map(|d| d.join(id)).find(|p| p.is_file())
}

#[cfg(windows)]
fn handler_args(exe: &Path) -> Vec<String> {
    handler_commands()
        .filter_map(|c| split_command(&c).filter(|(e, _)| same_path(e, exe)).map(|(_, rest)| args_before_link(&rest)))
        .next()
        .unwrap_or_default()
}

#[cfg(any(windows, test))]
fn args_before_link(args: &str) -> Vec<String> {
    let words: Vec<&str> = args.split_whitespace().collect();
    match words.iter().position(|w| w.contains("%1")) {
        Some(i) => words[..i].iter().map(|w| (*w).to_owned()).collect(),
        None => Vec::new(),
    }
}

fn is_roblox_launcher(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| ["RobloxPlayerLauncher.exe", "RobloxPlayerInstaller.exe"].iter().any(|r| n.eq_ignore_ascii_case(r)))
}

pub fn is_roblox(path: &Path) -> bool {
    is_player(path) || is_roblox_launcher(path) || {
        #[cfg(not(windows))]
        {
            path.file_name().is_some_and(|n| n.to_str().is_some_and(|n| n == "sober"))
        }
        #[cfg(windows)]
        {
            false
        }
    }
}

#[cfg(windows)]
pub fn is_roalt(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n.eq_ignore_ascii_case("roalt.exe"))
}

#[cfg(not(windows))]
pub fn is_roalt(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("roalt") || n.eq_ignore_ascii_case("roalt.exe"))
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

#[cfg(windows)]
pub fn roblox_own() -> Option<PathBuf> {
    let own = |p: &Path| p.is_file() && is_player(p) && !in_store(p) && !in_bootstrapper_folder(p) && !crate::mods::is_ours(p);
    ENVIRONMENTS
        .into_iter()
        .filter_map(|(root, key)| reg_string(root, key, Some("clientExe")).map(unquote))
        .find(|p| own(p))
        .or_else(|| newest(versions_dirs().iter().flat_map(|d| players_in(d)).filter(|(p, _)| own(p))))
}

#[cfg(not(windows))]
pub fn roblox_own() -> Option<PathBuf> {
    None
}

#[cfg(windows)]
pub fn bootstrappers() -> Vec<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    BOOTSTRAPPERS
        .iter()
        .filter_map(|b| {
            let installed = reg_string(HKEY_CURRENT_USER, &format!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{b}"), Some("InstallLocation")).map(unquote);
            installed.into_iter().chain(local.as_ref().map(|l| l.join(b))).map(|d| d.join(format!("{b}.exe"))).find(|p| p.is_file())
        })
        .collect()
}

#[cfg(not(windows))]
pub fn bootstrappers() -> Vec<PathBuf> {
    Vec::new()
}

// The Microsoft Store build can't be started with a launch URI.
#[cfg(any(windows, test))]
fn in_store(path: &Path) -> bool {
    path.components().any(|c| c.as_os_str().eq_ignore_ascii_case("WindowsApps"))
}

const BOOTSTRAPPERS: [&str; 4] = ["Bloxstrap", "Fishstrap", "Froststrap", "Voidstrap"];

#[cfg(windows)]
pub(super) fn versions_dirs() -> Vec<PathBuf> {
    let roblox = ["LOCALAPPDATA", "ProgramFiles(x86)", "ProgramFiles"].iter().filter_map(std::env::var_os).map(|d| PathBuf::from(d).join("Roblox"));
    let strap = std::env::var_os("LOCALAPPDATA").into_iter().flat_map(|d| BOOTSTRAPPERS.map(|b| PathBuf::from(&d).join(b)));
    roblox.chain(strap).map(|d| d.join("Versions")).collect()
}

#[cfg(windows)]
pub fn installed_build(version: &str) -> Option<PathBuf> {
    let mut dirs = versions_dirs();
    dirs.extend(find().ok().and_then(|e| versions_dir_of(&e.path)));
    build_in(&dirs, version)
}

#[cfg(not(windows))]
pub fn installed_build(_version: &str) -> Option<PathBuf> {
    None
}

#[cfg(windows)]
pub(crate) fn versions_dir_of(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?.parent()?;
    dir.file_name()?.eq_ignore_ascii_case("Versions").then(|| dir.to_path_buf())
}

#[cfg(any(windows, test))]
fn build_in(dirs: &[PathBuf], version: &str) -> Option<PathBuf> {
    dirs.iter().map(|d| d.join(version).join(PLAYER)).find(|p| p.is_file())
}

#[cfg(any(windows, test))]
fn players_in(dir: &Path) -> Vec<(PathBuf, SystemTime)> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries
        .filter_map(|e| {
            let exe = e.ok()?.path().join(PLAYER);
            let modified = std::fs::metadata(&exe).ok()?.modified().ok()?;
            Some((exe, modified))
        })
        .collect()
}

#[cfg(any(windows, test))]
fn newest(found: impl IntoIterator<Item = (PathBuf, SystemTime)>) -> Option<PathBuf> {
    found.into_iter().max_by_key(|(_, t)| *t).map(|(p, _)| p)
}

#[cfg(any(windows, test))]
fn unquote(s: String) -> PathBuf {
    PathBuf::from(s.trim().trim_matches('"'))
}

// Roblox's anti-cheat has flagged long-held process handles.
#[cfg(windows)]
pub fn start(_account_id: Option<i64>, exe: &ClientExe, uri: &Secret, extra: &[String]) -> Result<(u32, u64)> {
    let dir = exe.path.parent().ok_or_else(|| AppError::Internal(tr!("Roblox's folder is unknown.")))?;
    let mut cmd = Command::new(&exe.path);
    if exe.bootstrapper {
        for a in handler_args(&exe.path) {
            cmd.raw_arg(a);
        }
    }
    cmd.raw_arg(uri.expose());
    for a in extra {
        cmd.raw_arg(a);
    }
    let child = cmd
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| AppError::Internal(tr!("Could not start Roblox: {why}", why = e)))?;
    let started = crate::instances::process::start_time(child.id()).unwrap_or_else(|| {
        log::warn!("Roblox client pid {} start time unreadable; tracking it without one", child.id());
        crate::instances::process::UNREAD_START
    });
    Ok((child.id(), started))
}

#[cfg(not(windows))]
pub fn start(account_id: Option<i64>, exe: &ClientExe, uri: &Secret, extra: &[String]) -> Result<(u32, u64)> {
    let profile = ensure_sober_profile(account_id)?;
    let sdl_driver = sober_sdl_video_driver();
    let mut cmd = Command::new(&exe.path);
    // Flatpak derives ~/.var/app/<id> from the outer HOME (not --env=HOME=...), so isolate via outer HOME
    // while keeping FLATPAK_USER_DIR pointed at the user's real Flatpak installation.
    cmd.env("HOME", &profile)
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_CACHE_HOME");
    if let Some(flatpak_user) = flatpak_user_dir() {
        cmd.env("FLATPAK_USER_DIR", flatpak_user);
    }
    if std::env::var_os("XAUTHORITY").is_none()
        && let Some(xauth) = real_home().map(|h| h.join(".Xauthority")).filter(|p| p.is_file())
    {
        cmd.env("XAUTHORITY", xauth);
    }
    if is_flatpak(&exe.path) {
        cmd.arg("run");
        if let Some(installation) = flatpak_installation_flag() {
            cmd.arg(installation);
        }
        match sdl_driver.as_deref() {
            Some(d) if d.eq_ignore_ascii_case("x11") => {
                // Sober's manifest uses `fallback-x11`, which omits X11 under Wayland unless forced.
                cmd.arg("--socket=x11")
                    .arg("--nosocket=wayland")
                    .arg("--env=SDL_VIDEODRIVER=x11");
            }
            Some(d) => {
                if d.eq_ignore_ascii_case("wayland") {
                    cmd.arg("--socket=wayland");
                }
                cmd.arg(format!("--env=SDL_VIDEODRIVER={d}"));
            }
            None => {
                cmd.env_remove("SDL_VIDEODRIVER")
                    .arg("--unset-env=SDL_VIDEODRIVER");
            }
        }
        cmd.arg("org.vinegarhq.Sober");
    } else {
        let app_root = sober_app_root(&profile);
        cmd.env("XDG_DATA_HOME", app_root.join("data"))
            .env("XDG_CONFIG_HOME", app_root.join("config"))
            .env("XDG_CACHE_HOME", app_root.join("cache"));
        if let Some(driver) = &sdl_driver {
            cmd.env("SDL_VIDEODRIVER", driver);
        } else {
            cmd.env_remove("SDL_VIDEODRIVER");
        }
    }
    cmd.arg(uri.expose());
    for a in extra {
        cmd.arg(a);
    }
    let mut child = cmd
        .current_dir(&profile)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| AppError::Internal(tr!("Could not start Roblox: {why}", why = e)))?;
    let pid = child.id();
    let started = crate::instances::process::start_time(pid).unwrap_or_else(|| {
        log::warn!("Roblox client pid {pid} start time unreadable; tracking it without one");
        crate::instances::process::UNREAD_START
    });
    if let Err(e) = std::thread::Builder::new().name(format!("sober-reap-{pid}")).spawn(move || {
        let _ = child.wait();
    }) {
        log::debug!("couldn't spawn reaper thread for pid {pid}: {e}");
    }
    log::info!("started Sober for this launch in {}", profile.display());
    Ok((pid, started))
}

// Default to Sober's native video driver (Wayland on Wayland sessions).
// Set `ROALT_SDL_VIDEODRIVER=x11` to force XWayland (`--socket=x11 --nosocket=wayland`).
#[cfg(not(windows))]
fn parse_sdl_video_driver(val: Option<&str>) -> Option<String> {
    let trimmed = val?.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

#[cfg(not(windows))]
fn sober_sdl_video_driver() -> Option<String> {
    let val = std::env::var("ROALT_SDL_VIDEODRIVER").ok();
    parse_sdl_video_driver(val.as_deref())
}

#[cfg(not(windows))]
fn is_flatpak(path: &Path) -> bool {
    path == Path::new("flatpak") || path.file_name().is_some_and(|n| n.to_str().is_some_and(|n| n == "flatpak"))
}

#[cfg(not(windows))]
fn real_home() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
}

#[cfg(not(windows))]
pub(crate) fn flatpak_user_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("FLATPAK_USER_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(d));
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        let d = PathBuf::from(xdg).join("flatpak");
        if d.is_dir() {
            return Some(d);
        }
    }
    real_home().map(|h| h.join(".local/share/flatpak")).filter(|d| d.is_dir())
}

#[cfg(not(windows))]
pub(crate) fn sober_app_root(profile_home: &Path) -> PathBuf {
    profile_home.join(".var").join("app").join("org.vinegarhq.Sober")
}

#[cfg(not(windows))]
pub(crate) fn sober_profile_roots() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut bases = Vec::new();
    if let Some(d) = std::env::var_os("ROALT_DATA_DIR").filter(|v| !v.is_empty()) {
        bases.push(PathBuf::from(d));
    }
    let default = crate::default_dir();
    if !bases.contains(&default) {
        bases.push(default);
    }
    for base in bases {
        let Ok(entries) = std::fs::read_dir(base.join("sober-profiles")) else { continue };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() && !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

#[cfg(not(windows))]
pub(crate) fn ensure_sober_profile(account_id: Option<i64>) -> Result<PathBuf> {
    let key = std::env::var("ROALT_SOBER_PROFILE")
        .ok()
        .filter(|k| !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
        .unwrap_or_else(|| profile_key(account_id));
    let data = std::env::var_os("ROALT_DATA_DIR").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(crate::default_dir);
    let profile = data.join("sober-profiles").join(key);
    let app_root = sober_app_root(&profile);
    for dir in [
        profile.clone(),
        app_root.join("config/sober"),
        app_root.join("data/sober/appData/logs"),
        app_root.join("cache"),
    ] {
        std::fs::create_dir_all(&dir).map_err(|e| {
            AppError::Internal(tr!("Couldn't create Sober's profile folder {folder}: {why}", folder = dir.display(), why = e))
        })?;
    }
    let profile = std::fs::canonicalize(&profile).unwrap_or(profile);
    crate::restrict_to_user(&profile);
    seed_sober_profile(&profile);
    Ok(profile)
}

#[cfg(not(windows))]
fn profile_key(account_id: Option<i64>) -> String {
    account_id.map_or_else(|| "link-default".to_owned(), |id| format!("user-{id}"))
}

// Carry Sober's config, runtime assets (APKs/overlay), and initial settings into an isolated profile.
#[cfg(not(windows))]
fn seed_sober_profile(profile: &Path) {
    let app_root = sober_app_root(profile);
    if let Some(source) = super::client_settings::sober_config() {
        let dest = app_root.join("config/sober/config.json");
        if !dest.is_file() && source.is_file() && source != dest {
            if let Some(parent) = dest.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(e) = std::fs::copy(&source, &dest) {
                log::debug!("couldn't copy Sober's config into {}: {e}", dest.display());
            }
        }
    }
    let Some(host_data) = real_home().map(|h| h.join(".var/app/org.vinegarhq.Sober/data/sober")) else {
        return;
    };
    let profile_data = app_root.join("data/sober");
    if !host_data.is_dir() || host_data == profile_data {
        return;
    }
    for sub in ["packages", "assets", "exe", "asset_overlay"] {
        let src = host_data.join(sub);
        if src.is_dir() {
            link_or_copy_tree(&src, &profile_data.join(sub));
        }
    }
    for rel in ["state", "appData/GlobalBasicSettings_13.xml"] {
        let src = host_data.join(rel);
        let dst = profile_data.join(rel);
        if src.is_file() && !dst.exists() {
            if let Some(parent) = dst.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(e) = std::fs::copy(&src, &dst) {
                log::debug!("couldn't copy {} into {}: {e}", src.display(), dst.display());
            }
        }
    }
}

#[cfg(not(windows))]
fn link_or_copy_tree(src_root: &Path, dst_root: &Path) {
    let mut stack = vec![(src_root.to_path_buf(), dst_root.to_path_buf())];
    while let Some((src_dir, dst_dir)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&src_dir) else { continue };
        if let Err(e) = std::fs::create_dir_all(&dst_dir) {
            log::debug!("couldn't create {}: {e}", dst_dir.display());
            continue;
        }
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let src = entry.path();
            let dst = dst_dir.join(entry.file_name());
            if ft.is_dir() {
                stack.push((src, dst));
            } else if ft.is_file() && !dst.exists() {
                // Copy, never hard-link: Sober takes a `flock(2)` on the APKs in `packages/`
                // as its single-instance lock. Hard links share one inode, so every profile
                // would hold the same lock and a second account would abort with
                // "An instance of Sober is already running".
                if let Err(e) = std::fs::copy(&src, &dst) {
                    log::debug!("couldn't copy {} into {}: {e}", src.display(), dst.display());
                }
            } else if ft.is_symlink() && !dst.exists()
                && let Ok(target) = std::fs::read_link(&src)
            {
                #[cfg(unix)]
                if let Err(e) = std::os::unix::fs::symlink(target, &dst) {
                    log::debug!("couldn't symlink {}: {e}", dst.display());
                }
            }
        }
    }
}

pub(crate) fn split_command(command: &str) -> Option<(PathBuf, String)> {
    let command = command.trim();
    let (exe, rest) = match command.strip_prefix('"') {
        Some(rest) => rest.split_once('"')?,
        None => match command.to_ascii_lowercase().find(".exe") {
            Some(i) => command.split_at(i + 4),
            None => command.split_once(char::is_whitespace).unwrap_or((command, "")),
        },
    };
    (!exe.is_empty()).then(|| (PathBuf::from(exe), rest.trim().to_owned()))
}

pub fn managed_by_bootstrapper(exe: &ClientExe) -> bool {
    #[cfg(windows)]
    {
        let handler = handlers().find(|p| p.is_file());
        exe.bootstrapper || in_bootstrapper_folder(&exe.path) || handler.is_some_and(|h| !is_player(&h))
    }
    #[cfg(not(windows))]
    {
        exe.bootstrapper || in_bootstrapper_folder(&exe.path)
    }
}

#[cfg(windows)]
pub fn channel() -> Option<String> {
    let c = reg_string(HKEY_CURRENT_USER, r"SOFTWARE\ROBLOX Corporation\Environments\RobloxPlayer\Channel", Some("www.roblox.com"))?;
    let usable = !c.is_empty() && !c.eq_ignore_ascii_case("production") && !c.eq_ignore_ascii_case("live");
    (usable && c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')).then_some(c)
}

#[cfg(not(windows))]
pub fn channel() -> Option<String> {
    None
}

// Bloxstrap's PlayerState.json has the version at the top, Fishstrap's RobloxState.json under Player.
fn state_version(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json.trim_start_matches('\u{feff}')).ok()?;
    let version = v.get("VersionGuid").or_else(|| v.get("Player")?.get("VersionGuid"))?;
    version.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

pub fn bootstrapper_version(exe: &ClientExe) -> Option<String> {
    if !exe.bootstrapper {
        return None;
    }
    let dir = exe.path.parent()?;
    ["PlayerState.json", "RobloxState.json"].iter().find_map(|f| state_version(&std::fs::read_to_string(dir.join(f)).ok()?))
}

fn in_bootstrapper_folder(path: &Path) -> bool {
    path.components().any(|c| BOOTSTRAPPERS.iter().any(|b| c.as_os_str().eq_ignore_ascii_case(b)))
}

fn is_player(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n.eq_ignore_ascii_case(PLAYER))
}

#[cfg(windows)]
pub(crate) fn reg_string(root: HKEY, key: &str, value: Option<&str>) -> Option<String> {
    let s = reg_text(root, key, value, RRF_RT_REG_SZ)?;
    Some(s.trim_end_matches('\0').to_owned()).filter(|s| !s.is_empty())
}

#[cfg(windows)]
pub(crate) fn reg_multi(root: HKEY, key: &str, value: &str) -> Option<Vec<String>> {
    Some(reg_text(root, key, Some(value), RRF_RT_REG_MULTI_SZ)?.split('\0').filter(|s| !s.is_empty()).map(str::to_owned).collect())
}

#[cfg(windows)]
fn reg_text(root: HKEY, key: &str, value: Option<&str>, kind: REG_ROUTINE_FLAGS) -> Option<String> {
    let (key, value) = (HSTRING::from(key), value.map(HSTRING::from));
    let name = value.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
    let mut len = 0u32;
    // SAFETY: `key` and `name` are live NUL-terminated strings; this call only writes `len`.
    unsafe { RegGetValueW(root, &key, name, kind, None, None, Some(&mut len)) }.ok().ok()?;
    let mut buf = vec![0u16; (len as usize).div_ceil(2) + 1];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: `buf` holds at least `len` bytes, the most the call writes.
    unsafe { RegGetValueW(root, &key, name, kind, None, Some(buf.as_mut_ptr().cast()), Some(&mut len)) }
        .ok()
        .ok()?;
    buf.truncate(len as usize / 2);
    Some(String::from_utf16_lossy(&buf))
}

#[cfg(windows)]
pub(crate) fn reg_dword(root: HKEY, key: &str, value: &str) -> Option<u32> {
    let (mut data, mut len) = (0u32, 4u32);
    unsafe { RegGetValueW(root, &HSTRING::from(key), &HSTRING::from(value), RRF_RT_REG_DWORD, None, Some((&raw mut data).cast()), Some(&mut len)) }
        .ok()
        .ok()?;
    Some(data)
}

#[cfg(windows)]
pub(crate) fn set_dword(key: &str, value: &str, data: u32) -> windows::core::Result<()> {
    unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(value), REG_DWORD.0, Some((&raw const data).cast()), 4) }.ok()
}

#[cfg(windows)]
pub(crate) fn set_string(key: &str, value: &str, data: &str) -> windows::core::Result<()> {
    let data: Vec<u16> = data.encode_utf16().chain([0]).collect();
    // SAFETY: `key`, `value` and `data` are live NUL-terminated wide strings; `data` is `data.len() * 2` bytes.
    unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(value), REG_SZ.0, Some(data.as_ptr().cast()), (data.len() * 2) as u32) }.ok()
}

#[cfg(windows)]
pub(crate) fn delete_value(key: &str, value: &str) -> windows::core::Result<()> {
    // SAFETY: `key` and `value` are live NUL-terminated wide strings.
    unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(value)) }.ok()
}

#[cfg(windows)]
pub(crate) fn reg_key_exists(root: HKEY, key: &str) -> bool {
    let mut h = HKEY::default();
    // SAFETY: `key` is a live NUL-terminated string; the call only writes `h`.
    if unsafe { RegOpenKeyExW(root, &HSTRING::from(key), None, KEY_READ, &mut h) }.is_err() {
        return false;
    }
    // SAFETY: `h` was just opened above and is closed once.
    let _ = unsafe { RegCloseKey(h) };
    true
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use std::time::Instant;
    use std::time::Duration;

    use super::*;

    #[test]
    fn reads_a_bootstrappers_version() {
        assert_eq!(state_version(r#"{"VersionGuid":"version-abc"}"#).as_deref(), Some("version-abc"), "Bloxstrap");
        assert_eq!(state_version(r#"{"Player":{"VersionGuid":"version-abc"},"Studio":{}}"#).as_deref(), Some("version-abc"), "Fishstrap");
        assert_eq!(state_version(r#"{"VersionGuid":""}"#), None);
        assert_eq!(state_version("not json"), None);
    }

    #[test]
    fn handler_command_lines() {
        let exe = |c: &str| split_command(c).map(|(p, _)| p.to_string_lossy().into_owned());
        let roblox = "C:/Users/you/AppData/Local/Roblox/Versions/version-9ac8595712b447a7/RobloxPlayerBeta.exe";
        assert_eq!(exe(&format!("\"{roblox}\" %1")).as_deref(), Some(roblox));
        let bloxstrap = "C:/Users/you/AppData/Local/Bloxstrap/Bloxstrap.exe";
        assert_eq!(exe(&format!("  \"{bloxstrap}\" -player \"%1\"")).as_deref(), Some(bloxstrap));
        let fishstrap = "C:/Program Files/Fishstrap/Fishstrap.EXE";
        assert_eq!(exe(&format!("{fishstrap} -player %1")).as_deref(), Some(fishstrap));
        assert_eq!(exe("C:/x/launcher %1").as_deref(), Some("C:/x/launcher"));
        for bad in ["", "   ", "\"", "\"\" %1", "\"C:\\no-closing-quote.exe %1"] {
            assert_eq!(exe(bad), None, "{bad}");
        }

        assert!(is_player(Path::new(roblox)) && is_player(Path::new("D:/robloxplayerbeta.EXE")));
        assert!(!is_player(Path::new(bloxstrap)) && !is_player(Path::new("C:/RobloxPlayerInstaller.exe")));

        assert!(in_bootstrapper_folder(Path::new("C:/Users/you/AppData/Local/Bloxstrap/Versions/version-9ac8595712b447a7/RobloxPlayerBeta.exe")));
        assert!(in_bootstrapper_folder(Path::new("D:/FISHSTRAP/Versions/x/RobloxPlayerBeta.exe")));
        assert!(in_bootstrapper_folder(Path::new("C:/Users/you/AppData/Local/Froststrap/Versions/x/RobloxPlayerBeta.exe")));
        assert!(in_bootstrapper_folder(Path::new("C:/Users/you/AppData/Local/Voidstrap/Versions/x/RobloxPlayerBeta.exe")));
        assert!(!in_bootstrapper_folder(Path::new(roblox)));
    }

    #[test]
    fn a_bootstrappers_own_arguments_go_before_the_link() {
        let args = |c: &str| split_command(c).map(|(_, rest)| args_before_link(&rest)).unwrap_or_default();
        assert_eq!(args(r#""C:\B\Bloxstrap.exe" -player "%1""#), ["-player"]);
        assert_eq!(args(r"C:\F\Fishstrap.exe -player %1"), ["-player"]);
        assert!(args(r#""C:\R\RobloxPlayerBeta.exe" %1"#).is_empty());
        assert!(args(r#""C:\X\x.exe" -a -b"#).is_empty(), "no %1: nothing");

        let roalt = Path::new("C:/Users/you/AppData/Local/Programs/RoALT/RoALT.exe");
        assert!(is_roalt(roalt) && is_roalt(Path::new("D:/target/release/roalt.exe")));
        assert!(!is_roblox(roalt) && is_roblox(Path::new("C:/R/RobloxPlayerBeta.exe")) && is_roblox(Path::new("C:/R/RobloxPlayerLauncher.exe")));
        assert!(!is_roalt(Path::new("C:/B/Bloxstrap.exe")) && !is_roblox(Path::new("C:/B/Bloxstrap.exe")));
        #[cfg(windows)]
        assert!(same_path(Path::new(r"C:\B\BLOXSTRAP.exe"), Path::new(r"c:\b\Bloxstrap.EXE")));
        #[cfg(not(windows))]
        {
            assert!(is_roalt(Path::new("D:/target/release/roalt")));
            assert!(same_path(Path::new("C:/B/Bloxstrap.exe"), Path::new("C:/B/Bloxstrap.exe")));
            assert!(!same_path(Path::new("C:/B/bloxstrap.exe"), Path::new("C:/B/Bloxstrap.exe")));
        }
    }

    #[test]
    fn picks_the_newest_client_and_trims_quotes() {
        let t = |s: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
        let found = vec![(PathBuf::from("old"), t(10)), (PathBuf::from("new"), t(30)), (PathBuf::from("mid"), t(20))];
        assert_eq!(newest(found), Some(PathBuf::from("new")));
        assert_eq!(newest(Vec::new()), None);
        let exe = "C:/R/RobloxPlayerBeta.exe";
        assert_eq!(unquote(format!(" \"{exe}\" ")), PathBuf::from(exe));
        assert_eq!(unquote(exe.into()), PathBuf::from(exe));

        assert!(is_roblox_launcher(Path::new("C:/R/Versions/v/RobloxPlayerLauncher.exe")));
        assert!(is_roblox_launcher(Path::new("C:/R/Versions/v/robloxplayerinstaller.EXE")));
        assert!(!is_roblox_launcher(Path::new("C:/B/Bloxstrap.exe")) && !is_roblox_launcher(Path::new(exe)));
        assert!(in_store(Path::new("C:/Program Files/WindowsApps/ROBLOXCORPORATION.ROBLOX_2.6_x64/Windows10Universal.exe")));
        assert!(!in_store(Path::new(exe)));
    }

    #[test]
    fn finds_clients_in_a_versions_folder() {
        let dir = std::env::temp_dir().join(format!("roalt-test-{}", uuid::Uuid::new_v4()));
        for v in ["version-a", "version-b", "not-a-client"] {
            std::fs::create_dir_all(dir.join(v)).unwrap();
        }
        std::fs::write(dir.join("version-a").join(PLAYER), b"").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        std::fs::write(dir.join("version-b").join(PLAYER), b"").unwrap();
        let found = players_in(&dir);
        let dirs = [dir.join("missing"), dir.clone()];
        let (a, none) = (build_in(&dirs, "version-a"), build_in(&dirs, "not-a-client"));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(found.len(), 2, "the folder without a client is skipped");
        assert_eq!(newest(found), Some(dir.join("version-b").join(PLAYER)));
        assert!(players_in(&dir.join("missing")).is_empty());
        assert_eq!(a, Some(dir.join("version-a").join(PLAYER)));
        assert_eq!(none, None);
    }

    #[cfg(not(windows))]
    #[test]
    fn profile_keys_use_the_account_id() {
        assert_eq!(profile_key(Some(123456789)), "user-123456789");
        assert_eq!(profile_key(None), "link-default");
        assert_eq!(sober_app_root(Path::new("/tmp/p")), PathBuf::from("/tmp/p/.var/app/org.vinegarhq.Sober"));
        assert_eq!(parse_sdl_video_driver(None), None);
        assert_eq!(parse_sdl_video_driver(Some("")), None);
        assert_eq!(parse_sdl_video_driver(Some("default")), None);
        assert_eq!(parse_sdl_video_driver(Some("x11")).as_deref(), Some("x11"));
        assert_eq!(parse_sdl_video_driver(Some("wayland")).as_deref(), Some("wayland"));
    }

    #[cfg(not(windows))]
    #[test]
    fn seeding_copies_apks_instead_of_hard_linking_them() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!("roalt-seed-test-{}", uuid::Uuid::new_v4()));
        let (src, dst) = (root.join("src"), root.join("dst"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("base.apk"), b"apk bytes").unwrap();
        link_or_copy_tree(&src, &dst);
        let a = std::fs::metadata(src.join("base.apk")).unwrap();
        let b = std::fs::metadata(dst.join("base.apk")).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        assert_ne!(a.ino(), b.ino(), "profile seeding must copy, not hard-link, or Sober's single-instance flock is shared across profiles");
    }

    #[cfg(windows)]
    #[test]
    fn missing_registry_values_are_none() {
        assert_eq!(reg_string(HKEY_CURRENT_USER, r"Software\RoALT-test-no-such-key", None), None);
        assert!(reg_key_exists(HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Windows\CurrentVersion"));
        assert!(!reg_key_exists(HKEY_LOCAL_MACHINE, r"SOFTWARE\RoALT-test-no-such-key"));
        assert_eq!(reg_string(HKEY_CURRENT_USER, r"Software\Classes", Some("RoALT-test-no-such-value")), None);
    }

    #[cfg(windows)]
    #[test]
    fn start_passes_the_raw_argument_in_the_exe_folder() {
        let system = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        let exe = ClientExe { path: system.join(r"System32\cmd.exe"), bootstrapper: true };
        let out = std::env::temp_dir().join(format!("roalt-test-{}.txt", uuid::Uuid::new_v4()));
        let arg = Secret::new(format!("/c cd > \"{}\" & ping -n", out.display()));

        let (pid, started) = start(None, &exe, &arg, &["2".into(), "127.0.0.1".into(), ">nul".into()]).unwrap();
        assert!(pid > 0 && started > 0);
        let deadline = Instant::now() + Duration::from_secs(10);
        let written = loop {
            match std::fs::read_to_string(&out) {
                Ok(s) if s.ends_with('\n') => break s,
                _ if Instant::now() > deadline => panic!("cmd.exe never wrote {}", out.display()),
                _ => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        let _ = std::fs::remove_file(&out);
        assert!(written.trim().eq_ignore_ascii_case(&system.join("System32").to_string_lossy()), "{written}");

        let missing = ClientExe { path: system.join(r"System32\roalt-no-such.exe"), bootstrapper: false };
        assert!(matches!(start(None, &missing, &arg, &[]), Err(AppError::Internal(_))));
    }
}
