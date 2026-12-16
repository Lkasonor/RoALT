use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager};
#[cfg(windows)]
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW};
#[cfg(windows)]
use windows::core::HSTRING;

use super::{client, client_settings, update};
use crate::App;
use crate::error::{AppError, Result};
use crate::model::{LaunchInfo, LaunchTarget, LauncherKind, RobloxLauncher};
use crate::vault::Secret;

const SCHEMES: [&str; 2] = ["roblox-player", "roblox"];
#[cfg(windows)]
const BEFORE: &str = "RoALTBefore";
const HOLD: &str = "roblox_links";

fn kind_of(exe: &Path) -> LauncherKind {
    if client::is_roalt(exe) {
        LauncherKind::Roalt
    } else if client::is_roblox(exe) {
        LauncherKind::Roblox
    } else {
        LauncherKind::Bootstrapper
    }
}

pub fn list() -> Vec<RobloxLauncher> {
    let handler = client::handler();
    let mut found: Vec<(LauncherKind, std::path::PathBuf)> = Vec::new();
    found.extend(client::roblox_own().map(|p| (LauncherKind::Roblox, p)));
    found.extend(client::bootstrappers().into_iter().map(|p| (LauncherKind::Bootstrapper, p)));
    if let Some(h) = handler.as_ref().filter(|h| kind_of(h) == LauncherKind::Bootstrapper && !found.iter().any(|(_, p)| client::same_path(p, h))) {
        found.push((LauncherKind::Bootstrapper, h.clone()));
    }
    found.extend(std::env::current_exe().ok().map(|p| (LauncherKind::Roalt, p)));
    found
        .into_iter()
        .map(|(kind, path)| RobloxLauncher {
            kind,
            name: match kind {
                LauncherKind::Roblox => "Roblox".into(),
                LauncherKind::Roalt => "RoALT".into(),
                LauncherKind::Bootstrapper => path.file_stem().map_or_else(String::new, |s| s.to_string_lossy().into_owned()),
            },
            // Roblox's own may be registered from another version folder.
            current: handler.as_ref().is_some_and(|h| kind_of(h) == kind && (kind == LauncherKind::Roblox || client::same_path(h, &path))),
            path: path.display().to_string(),
        })
        .collect()
}

pub fn set(s: &App, path: &str) -> Result<LauncherKind> {
    let pick = list()
        .into_iter()
        .find(|l| client::same_path(Path::new(&l.path), Path::new(path)))
        .ok_or_else(|| AppError::Invalid(tr!("That launcher isn't installed anymore. Pick another one.")))?;
    if !pick.current {
        write(pick.kind, Path::new(&pick.path))?;
    }
    s.db.set_setting_value(HOLD, (pick.kind == LauncherKind::Roalt).then_some("1"))?;
    log::info!("default Roblox launcher: {} ({})", pick.name, pick.path);
    Ok(pick.kind)
}

#[cfg(windows)]
fn command(kind: LauncherKind, exe: &Path) -> String {
    let exe = exe.display();
    match kind {
        LauncherKind::Roblox => format!("\"{exe}\" %1"),
        LauncherKind::Bootstrapper => format!("\"{exe}\" -player \"%1\""),
        LauncherKind::Roalt => format!("\"{exe}\" \"%1\""),
    }
}

#[cfg(windows)]
fn write(kind: LauncherKind, exe: &Path) -> Result<()> {
    let command = command(kind, exe);
    for scheme in SCHEMES {
        let key = format!(r"Software\Classes\{scheme}");
        let open = format!(r"{key}\shell\open\command");
        if kind == LauncherKind::Roalt
            && let Some(before) = client::reg_string(HKEY_CURRENT_USER, &open, None)
            && !client::split_command(&before).is_some_and(|(e, _)| client::is_roalt(&e))
        {
            reg_set(&key, Some(BEFORE), &before)?;
        }
        reg_set(&key, None, "URL: Roblox Protocol")?;
        reg_set(&key, Some("URL Protocol"), "")?;
        reg_set(&open, None, &command)?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn desktop_exec(kind: LauncherKind, exe: &Path) -> String {
    let path = exe.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
    match kind {
        LauncherKind::Roblox => format!("\"{path}\" %u"),
        LauncherKind::Bootstrapper => format!("\"{path}\" -player %u"),
        LauncherKind::Roalt => format!("\"{path}\" \"%u\""),
    }
}

#[cfg(not(windows))]
fn write(kind: LauncherKind, exe: &Path) -> Result<()> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()).map(|h| std::path::PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
    let apps = data.join("applications");
    std::fs::create_dir_all(&apps).map_err(|e| AppError::Internal(tr!("Could not change which program opens Roblox links: {why}", why = e)))?;
    let desktop = apps.join("roalt-roblox.desktop");
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=RoALT Roblox Link Handler\nNoDisplay=true\nTerminal=false\nMimeType=x-scheme-handler/roblox-player;x-scheme-handler/roblox;\nExec={}\n",
        desktop_exec(kind, exe)
    );
    std::fs::write(&desktop, entry).map_err(|e| AppError::Internal(tr!("Could not change which program opens Roblox links: {why}", why = e)))?;
    for scheme in SCHEMES {
        let handler = format!("x-scheme-handler/{scheme}");
        match std::process::Command::new("xdg-mime")
            .args(["default", "roalt-roblox.desktop", handler.as_str()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            Ok(status) if status.success() => {}
            Ok(status) => log::warn!("xdg-mime didn't register the {} handler (exit {status:?}); wrote {}", scheme, desktop.display()),
            Err(e) => log::warn!("couldn't run xdg-mime to register the {} handler: {e}; wrote {}", scheme, desktop.display()),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn reg_set(key: &str, name: Option<&str>, value: &str) -> Result<()> {
    let (key, name) = (HSTRING::from(key), name.map(HSTRING::from));
    let data: Vec<u16> = value.encode_utf16().chain([0]).collect();
    // SAFETY: `key`, `name` and `data` are live NUL-terminated wide strings; `data` is
    // `data.len() * 2` bytes.
    let r = unsafe {
        RegSetKeyValueW(HKEY_CURRENT_USER, &key, name.as_ref().map_or(windows::core::PCWSTR::null(), |n| windows::core::PCWSTR(n.as_ptr())), REG_SZ.0, Some(data.as_ptr().cast()), (data.len() * 2) as u32)
    };
    r.ok().map_err(|e| AppError::Internal(tr!("Could not change which program opens Roblox links: {why}", why = e)))
}

#[derive(Debug, PartialEq, Eq)]
enum Reclaim {
    Nothing,
    Take,
    LetGo,
}

fn reclaim_choice(hold: bool, holder: Option<LauncherKind>) -> Reclaim {
    match (hold, holder) {
        (false, _) | (true, Some(LauncherKind::Roalt)) => Reclaim::Nothing,
        (true, Some(LauncherKind::Bootstrapper)) => Reclaim::LetGo,
        (true, Some(LauncherKind::Roblox) | None) => Reclaim::Take,
    }
}

// Roblox's installer takes the links back on every update.
pub fn reclaim(s: &App) {
    let hold = s.db.setting_value(HOLD).ok().flatten().is_some();
    let holder = client::handler();
    match reclaim_choice(hold, holder.as_deref().map(kind_of)) {
        Reclaim::Nothing => {}
        Reclaim::Take => match std::env::current_exe().map_err(AppError::from).and_then(|me| write(LauncherKind::Roalt, &me)) {
            Ok(()) => log::info!("Roblox links taken back from {holder:?}"),
            Err(e) => log::warn!("could not take Roblox links back: {e}"),
        },
        Reclaim::LetGo => {
            log::info!("Roblox links: {holder:?} holds them now; RoALT no longer takes them back");
            if let Err(e) = s.db.set_setting_value(HOLD, None) {
                log::warn!("could not save that RoALT lets go of Roblox links: {e}");
            }
        }
    }
}

const LAUNCH_PREFIX: &str = "roblox-player:1+launchmode:";

fn launch_link(arg: &str) -> Option<&str> {
    let ok = arg.len() <= 8192
        && arg.get(..LAUNCH_PREFIX.len()).is_some_and(|p| p.eq_ignore_ascii_case(LAUNCH_PREFIX))
        && arg.bytes().all(|b| b.is_ascii_graphic() && !b"\"'^&|<>".contains(&b));
    ok.then_some(arg)
}

static STARTING: AtomicBool = AtomicBool::new(false);

pub fn open(app: &AppHandle, arg: &str) {
    let Some(link) = launch_link(arg).map(Secret::new) else {
        log::warn!("ignored a roblox-player: link that isn't a game launch");
        return;
    };
    STARTING.store(true, Ordering::Release);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = start(&app, &link).await {
            crate::commands::notice(&app, true, e.message());
        }
        STARTING.store(false, Ordering::Release);
    });
}

// WebView2 starting alongside nearly doubles the client's start-up (measured).
pub async fn started() {
    let until = Instant::now() + Duration::from_secs(30);
    while STARTING.load(Ordering::Acquire) && Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn start(app: &AppHandle, link: &Secret) -> Result<()> {
    let s = app.state::<App>();
    if s.update.installing() {
        return Err(AppError::Invalid(tr!("Roblox is being installed. Launch again once it is done.")));
    }
    s.bulk.check_user_launch()?;
    let _held = client_settings::LOCK.lock().await;
    let (exe, _, self_updates) = update::launch_client(&s).await?;
    let (exe, skipped) = tokio::task::block_in_place(|| crate::mods::runtime::prepare(&s, exe, self_updates, s.db.settings().map(|v| v.gpu).unwrap_or_default()));
    if let Some(why) = skipped {
        log::info!("Modpacks not applied to a link from the browser: {why}");
    }
    let (since, started_at) = (std::time::SystemTime::now(), crate::commands::now_ms());
    let (pid, pid_start) = client::start(None, &exe, link, &[])?;
    log::info!("started a roblox-player: link from the browser (pid {pid}, bootstrapper: {})", exe.bootstrapper);
    if let Some(id) = tracker_id(link.expose()) {
        let info = LaunchInfo {
            account_id: 0,
            pid,
            browser_tracker_id: id,
            place_id: None,
            started_at,
            via_bootstrapper: exe.bootstrapper,
            warning: None,
            fps_cap: None,
            fps_in_force: None,
            fps_source: Default::default(),
            pid_start: Some(pid_start),
            universe_id: None,
            gpu: crate::mods::lanes::of(&exe.path),
        };
        let (app, target) = (app.clone(), super::uri::target_of_player_uri(link.expose()));
        std::thread::spawn(move || follow(&app, info, target, since));
        // A bootstrapper exits by design; only the log tells.
        client_settings::wait_until_read(id, since, (!exe.bootstrapper).then_some((pid, pid_start))).await;
    }
    Ok(())
}

const FOLLOW_FOR: Duration = Duration::from_secs(5 * 60);

fn follow(app: &AppHandle, mut info: LaunchInfo, target: Option<LaunchTarget>, since: std::time::SystemTime) {
    use crate::instances::{logwatch, process};
    let Some(dir) = logwatch::logs_dir() else { return };
    let until = Instant::now() + FOLLOW_FOR;
    let (mut file, mut offset, mut facts) = (None, 0, logwatch::LogFacts::default());
    let user = loop {
        std::thread::sleep(Duration::from_secs(1));
        // A bootstrapper exits by design.
        let gone = !info.via_bootstrapper && info.pid_start.is_some_and(|t| t != process::UNREAD_START && process::start_time(info.pid) != Some(t));
        if gone || Instant::now() > until {
            let why = if gone { "ended before joining a game" } else { "didn't join a game in time" };
            return log::info!("the client started from the browser (pid {}) {why}: not shown in Overview", info.pid);
        }
        if file.is_none() {
            file = logwatch::find_log(&dir, info.browser_tracker_id, since);
        }
        let Some(path) = &file else { continue };
        match logwatch::read_new(path, offset, &mut facts, |_, _| {}) {
            Ok(o) => offset = o,
            Err(e) => log::debug!("the browser's client log couldn't be read yet: {e}"),
        }
        if let Some(user) = facts.user_id {
            break user;
        }
    };
    let s = app.state::<App>();
    let Some(account) = s.db.accounts().ok().and_then(|all| all.into_iter().find(|a| a.user_id == user)) else {
        return log::info!("the client started from the browser (pid {}) plays a Roblox user RoALT doesn't have: not shown in Overview", info.pid);
    };
    let Some(target) = target.or_else(|| facts.place_id.map(|place_id| LaunchTarget::Place { place_id, launch_data: None })) else { return };
    (info.account_id, info.place_id) = (account.id, facts.place_id);
    let inst = crate::commands::track(&s, &info, target, true);
    crate::commands::instances_changed(app);
    log::info!("the client started from the browser (pid {}) is account {}'s: followed as instance {}", info.pid, account.id, inst.id);
}

fn tracker_id(link: &str) -> Option<i64> {
    link.split('+').find_map(|p| p.strip_prefix("browsertrackerid:"))?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_for_each_launcher() {
        #[cfg(windows)]
        {
            let exe = Path::new(r"C:\X\a.exe");
            assert_eq!(command(LauncherKind::Roblox, exe), r#""C:\X\a.exe" %1"#);
            assert_eq!(command(LauncherKind::Bootstrapper, exe), r#""C:\X\a.exe" -player "%1""#);
            assert_eq!(command(LauncherKind::Roalt, exe), r#""C:\X\a.exe" "%1""#);
        }
        assert_eq!(kind_of(Path::new("C:/P/RoALT/RoALT.exe")), LauncherKind::Roalt);
        assert_eq!(kind_of(Path::new("C:/R/Versions/v/RobloxPlayerBeta.exe")), LauncherKind::Roblox);
        assert_eq!(kind_of(Path::new("C:/B/Bloxstrap.exe")), LauncherKind::Bootstrapper);
        #[cfg(not(windows))]
        {
            assert_eq!(kind_of(Path::new("/usr/bin/roalt")), LauncherKind::Roalt);
            assert_eq!(kind_of(Path::new("/usr/bin/sober")), LauncherKind::Roblox);
            assert_eq!(desktop_exec(LauncherKind::Roalt, Path::new("/opt/RoALT/roalt")), "\"/opt/RoALT/roalt\" \"%u\"");
        }
    }

    #[test]
    fn takes_the_links_back_only_from_roblox() {
        use LauncherKind::*;
        assert_eq!(reclaim_choice(false, Some(Roblox)), Reclaim::Nothing);
        assert_eq!(reclaim_choice(true, Some(Roalt)), Reclaim::Nothing);
        assert_eq!(reclaim_choice(true, Some(Roblox)), Reclaim::Take);
        assert_eq!(reclaim_choice(true, None), Reclaim::Take);
        assert_eq!(reclaim_choice(true, Some(Bootstrapper)), Reclaim::LetGo);
    }

    #[test]
    fn only_a_launch_link_goes_to_the_client() {
        let good = "roblox-player:1+launchmode:play+gameinfo:abc_DEF-123+launchtime:1792839000000+placelauncherurl:https%3A%2F%2Fwww.roblox.com%2FGame%2FPlaceLauncher.ashx%3Frequest%3DRequestGame%26placeId%3D1818+browsertrackerid:1+robloxLocale:en_us+gameLocale:en_us+LaunchExp:InApp";
        assert_eq!(launch_link(good), Some(good));
        assert_eq!(tracker_id(good), Some(1));
        assert_eq!(tracker_id("roblox-player:1+launchmode:play+browsertrackerid:x"), None);
        assert_eq!(tracker_id("roblox-player:1+launchmode:play"), None);
        for bad in [
            "roblox-player:1+launchmode:play+gameinfo:x --other",
            "roblox-player:1+launchmode:play\"+-flag",
            "roblox-player:1+launchmode:play&calc",
            "roblox-player:1+launchmode:play\n",
            "roblox-player:1+gameinfo:x",
            "roblox://experiences/start?placeId=1818",
            "",
        ] {
            assert_eq!(launch_link(bad), None, "{bad:?}");
        }
        assert_eq!(launch_link(&format!("{LAUNCH_PREFIX}{}", "a".repeat(8192))), None, "too long");
    }

    #[cfg(windows)]
    #[test]
    fn writes_a_value_in_a_new_key() {
        use windows::Win32::System::Registry::{RegDeleteKeyW, RegDeleteTreeW};
        let root = format!(r"Software\RoALT-test-{}", uuid::Uuid::new_v4());
        let key = format!(r"{root}\shell\open\command");
        reg_set(&key, None, r#""C:\X\a.exe" "%1""#).unwrap();
        reg_set(&key, Some(BEFORE), "old").unwrap();
        let (default, before) = (client::reg_string(HKEY_CURRENT_USER, &key, None), client::reg_string(HKEY_CURRENT_USER, &key, Some(BEFORE)));
        let root = HSTRING::from(root.as_str());
        // SAFETY: a live NUL-terminated string naming only this test's key (its tree, then itself).
        let _ = unsafe { (RegDeleteTreeW(HKEY_CURRENT_USER, &root), RegDeleteKeyW(HKEY_CURRENT_USER, &root)) };
        assert_eq!(default.as_deref(), Some(r#""C:\X\a.exe" "%1""#));
        assert_eq!(before.as_deref(), Some("old"));
    }
}
