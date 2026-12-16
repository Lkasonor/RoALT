use std::collections::BTreeMap;
#[cfg(windows)]
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tauri::{AppHandle, Manager, State};
#[cfg(windows)]
use windows::Win32::Storage::EnhancedStorage::PKEY_Title;
#[cfg(windows)]
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0, PropVariantClear};
#[cfg(windows)]
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, IPersistFile};
#[cfg(windows)]
use windows::Win32::System::Variant::VT_LPWSTR;
#[cfg(windows)]
use windows::Win32::UI::Shell::Common::{IObjectArray, IObjectCollection};
#[cfg(windows)]
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
#[cfg(windows)]
use windows::Win32::UI::Shell::{
    DestinationList, EnumerableObjectCollection, FOLDERID_Desktop, FOLDERID_Programs, ICustomDestinationList, IShellLinkW, KF_FLAG_DEFAULT,
    SHGetKnownFolderPath, SHStrDupW, ShellLink,
};
#[cfg(windows)]
use windows::core::{HSTRING, Interface};

use crate::App;
use crate::commands::{self, notice};
use crate::error::{AppError, Result};
use crate::model::{LaunchTarget, ShortcutPlace};
use crate::storage::Db;

const MADE: &str = "fav_shortcuts";

#[derive(Debug, PartialEq, Eq)]
pub enum Verb {
    Play(i64),
    CloseAll,
}

pub fn verb(args: &[String]) -> Option<Verb> {
    let at = |word: &str| args.iter().position(|a| a == word);
    if let Some(i) = at("play") {
        return match (args.get(i + 1).map(String::as_str), args.get(i + 2).and_then(|n| n.parse::<i64>().ok())) {
            (Some("--favourite-id"), Some(id)) if id > 0 => Some(Verb::Play(id)),
            _ => None,
        };
    }
    at("close-all").map(|_| Verb::CloseAll)
}

pub fn run(app: &AppHandle, v: Verb) -> bool {
    match v {
        Verb::Play(_) if app.state::<App>().vault.is_locked() => {
            let wait = Duration::from_secs(if app.get_webview_window("main").is_some() { 0 } else { 5 });
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(wait).await;
                notice(&app, false, tr!("Unlock RoALT, then use the shortcut again."));
            });
            true
        }
        Verb::Play(id) => {
            crate::tray::on_menu(app, &format!("fav:{id}"));
            false
        }
        Verb::CloseAll => {
            crate::tray::on_menu(app, "close-all");
            false
        }
    }
}

fn play_args(id: i64) -> String {
    format!("play --favourite-id {id}")
}

fn sanitize(name: &str) -> String {
    let kept: String = name.chars().filter(|c| !c.is_control() && !r#"<>:"/\|?*"#.contains(*c)).take(80).collect();
    match kept.trim() {
        "" => "RoALT".into(),
        t => t.to_owned(),
    }
}

#[cfg(any(windows, test))]
fn ico_from_png(png: &[u8]) -> Option<Vec<u8>> {
    if png.len() < 24 || !png.starts_with(b"\x89PNG\r\n\x1a\n") || &png[12..16] != b"IHDR" {
        return None;
    }
    let side = |at: usize| u8::try_from(u32::from_be_bytes([png[at], png[at + 1], png[at + 2], png[at + 3]])).unwrap_or(0);
    let size = u32::try_from(png.len()).ok()?;
    let mut ico = vec![0, 0, 1, 0, 1, 0, side(16), side(20), 0, 0, 1, 0, 32, 0];
    ico.extend_from_slice(&size.to_le_bytes());
    ico.extend_from_slice(&22u32.to_le_bytes());
    ico.extend_from_slice(png);
    Some(ico)
}

fn icon_path(data_dir: &Path, id: i64) -> PathBuf {
    #[cfg(windows)]
    {
        data_dir.join("shortcuts").join(format!("fav-{id}.ico"))
    }
    #[cfg(not(windows))]
    {
        data_dir.join("shortcuts").join(format!("fav-{id}.png"))
    }
}

fn made(db: &Db) -> BTreeMap<i64, Vec<PathBuf>> {
    db.setting_value(MADE).ok().flatten().and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default()
}

fn keep(db: &Db, map: &BTreeMap<i64, Vec<PathBuf>>) -> Result<()> {
    let json = serde_json::to_string(map).map_err(|e| AppError::Internal(e.to_string()))?;
    db.set_setting_value(MADE, Some(&json))
}

fn remember(map: &mut BTreeMap<i64, Vec<PathBuf>>, id: i64, path: &Path) {
    map.values_mut().for_each(|paths| paths.retain(|p| p != path));
    map.retain(|_, paths| !paths.is_empty());
    map.entry(id).or_default().push(path.to_owned());
}

pub fn forget(s: &App, id: i64) {
    let mut map = made(&s.db);
    for p in map.remove(&id).unwrap_or_default().into_iter().chain([icon_path(&s.data_dir, id)]) {
        if let Err(e) = std::fs::remove_file(&p)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("could not delete {}: {e}", p.display());
        }
    }
    if let Err(e) = keep(&s.db, &map) {
        log::warn!("could not update the shortcut list: {}", e.message());
    }
}

#[cfg(windows)]
fn folder(place: ShortcutPlace) -> windows::core::Result<PathBuf> {
    let id = match place {
        ShortcutPlace::Desktop => &FOLDERID_Desktop,
        ShortcutPlace::Start => &FOLDERID_Programs,
    };
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None)?;
        let path = p.to_string();
        CoTaskMemFree(Some(p.0.cast()));
        path.map(PathBuf::from).map_err(|_| windows::core::Error::empty())
    }
}

#[cfg(not(windows))]
fn folder(place: ShortcutPlace) -> std::io::Result<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| std::io::Error::other("HOME is not set"))?;
    let dir = match place {
        ShortcutPlace::Desktop => std::env::var_os("XDG_DESKTOP_DIR").map(PathBuf::from).unwrap_or_else(|| home.join("Desktop")),
        ShortcutPlace::Start => std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/share")).join("applications"),
    };
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[cfg(windows)]
unsafe fn shell_link(exe: &Path, args: &str, icon: Option<&Path>, name: &str) -> windows::core::Result<IShellLinkW> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(exe))?;
        link.SetArguments(&HSTRING::from(args))?;
        link.SetIconLocation(&HSTRING::from(icon.unwrap_or(exe)), 0)?;
        link.SetDescription(&HSTRING::from(name))?;
        Ok(link)
    }
}

#[cfg(windows)]
fn write_link(exe: &Path, path: &Path, args: &str, icon: Option<&Path>, name: &str) -> windows::core::Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        shell_link(exe, args, icon, name)?.cast::<IPersistFile>()?.Save(&HSTRING::from(path), true)
    }
}

#[cfg(not(windows))]
fn write_desktop_entry(exe: &Path, path: &Path, args: &str, icon: Option<&Path>, name: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let icon_line = icon.map(|p| format!("Icon={}\n", p.display())).unwrap_or_default();
    let body = format!(
        "[Desktop Entry]\nType=Application\nName={name} (RoALT)\nExec=\"{}\" {args}\n{icon_line}Terminal=false\nCategories=Game;\n",
        exe.display()
    );
    std::fs::write(path, body)?;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
    Ok(())
}

async fn game_icon(app: &AppHandle, s: &State<'_, App>, target: LaunchTarget) -> Option<Vec<u8>> {
    let place = commands::target_place(app.clone(), s.clone(), target, None).await.ok()?;
    let url = s.api.place_icons(&[place]).await.ok()?.remove(&place)?;
    let png = s.api.download(&url, 1 << 20, |_, _| {}).await.ok()?;
    #[cfg(windows)]
    {
        ico_from_png(&png)
    }
    #[cfg(not(windows))]
    {
        Some(png)
    }
}

#[tauri::command]
pub async fn favourite_shortcut(app: AppHandle, s: State<'_, App>, id: i64, place: ShortcutPlace) -> Result<String> {
    commands::unlocked(&s)?;
    let row = s.db.favourites()?.into_iter().find(|f| f.id == id).ok_or(AppError::NotFound)?;
    let fav = commands::favourite_of(&s, row)?;
    let ico = icon_path(&s.data_dir, id);
    if let Some(bytes) = game_icon(&app, &s, fav.target).await {
        let saved = std::fs::create_dir_all(s.data_dir.join("shortcuts")).map_err(AppError::from).and_then(|()| crate::vault::backup::write_atomic(&ico, &bytes));
        if let Err(e) = saved {
            log::info!("shortcut icon not saved: {}", e.message());
        }
    }
    let icon = ico.is_file().then_some(ico);
    let failed = |why: String| AppError::Invalid(tr!("Couldn't create the shortcut: {why}", why = why));
    #[cfg(windows)]
    let path = folder(place).map_err(|e| failed(e.message()))?.join(format!("{} (RoALT).lnk", sanitize(&fav.name)));
    #[cfg(not(windows))]
    let path = folder(place).map_err(|e| failed(e.to_string()))?.join(format!("{} (RoALT).desktop", sanitize(&fav.name)));
    let exe = std::env::current_exe().map_err(|e| failed(e.to_string()))?;
    let (link, name) = (path.clone(), fav.name);
    #[cfg(windows)]
    commands::blocking(move || write_link(&exe, &link, &play_args(id), icon.as_deref(), &name)).await?.map_err(|e| failed(e.message()))?;
    #[cfg(not(windows))]
    commands::blocking(move || write_desktop_entry(&exe, &link, &play_args(id), icon.as_deref(), &name)).await?.map_err(|e| failed(e.to_string()))?;
    let mut map = made(&s.db);
    remember(&mut map, id, &path);
    keep(&s.db, &map)?;
    Ok(path.display().to_string())
}

#[cfg(windows)]
pub fn jump_list(app: &AppHandle, favs: &[(i64, String)]) {
    let data_dir = app.state::<App>().data_dir.clone();
    let tasks: Vec<(String, String, Option<PathBuf>)> = favs
        .iter()
        .map(|(id, name)| (play_args(*id), name.clone(), Some(icon_path(&data_dir, *id)).filter(|p| p.is_file())))
        .chain([("close-all".to_owned(), tr!("Close all clients"), None)])
        .collect();
    std::thread::spawn(move || {
        let done = std::env::current_exe().map_err(|e| e.to_string()).and_then(|exe| commit_jump_list(&exe, &tasks).map_err(|e| e.message()));
        if let Err(e) = done {
            log::warn!("jump list not updated: {e}");
        }
    });
}

#[cfg(not(windows))]
pub fn jump_list(_app: &AppHandle, _favs: &[(i64, String)]) {}

#[cfg(windows)]
unsafe fn set_title(link: &IShellLinkW, title: &str) -> windows::core::Result<()> {
    unsafe {
        let mut value = PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_LPWSTR,
                    Anonymous: PROPVARIANT_0_0_0 { pwszVal: SHStrDupW(&HSTRING::from(title))? },
                    ..Default::default()
                }),
            },
        };
        let store = link.cast::<IPropertyStore>()?;
        let set = store.SetValue(&PKEY_Title, &value).and_then(|()| store.Commit());
        let _ = PropVariantClear(&mut value);
        set
    }
}

#[cfg(windows)]
fn commit_jump_list(exe: &Path, tasks: &[(String, String, Option<PathBuf>)]) -> windows::core::Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let list: ICustomDestinationList = CoCreateInstance(&DestinationList, None, CLSCTX_INPROC_SERVER)?;
        let mut slots = 0;
        let _: IObjectArray = list.BeginList(&mut slots)?;
        let links: IObjectCollection = CoCreateInstance(&EnumerableObjectCollection, None, CLSCTX_INPROC_SERVER)?;
        for (args, title, icon) in tasks {
            let link = shell_link(exe, args, icon.as_deref(), title)?;
            set_title(&link, title)?;
            links.AddObject(&link)?;
        }
        list.AddUserTasks(&links.cast::<IObjectArray>()?)?;
        list.CommitList()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn verbs_come_from_argv_only() {
        assert_eq!(verb(&args(&["RoALT.exe", "play", "--favourite-id", "7"])), Some(Verb::Play(7)));
        assert_eq!(verb(&args(&["play", "--favourite-id", "7"])), Some(Verb::Play(7)));
        assert_eq!(verb(&args(&["close-all"])), Some(Verb::CloseAll));
        assert_eq!(verb(&args(&["RoALT.exe", "roalt://x"])), None);
        assert_eq!(verb(&args(&["play"])), None);
        assert_eq!(verb(&args(&["play", "--favourite-id", "-1"])), None);
        assert_eq!(verb(&args(&["play", "--favourite-id", "0"])), None);
        assert_eq!(verb(&args(&["play", "--favourite-id", "abc"])), None);
        assert_eq!(verb(&args(&["play", "7"])), None);
        assert_eq!(verb(&args(&[crate::watchdog::TRAY_ARG])), None);
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut p = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        p.extend_from_slice(&w.to_be_bytes());
        p.extend_from_slice(&h.to_be_bytes());
        p.extend_from_slice(&[8, 6, 0, 0, 0, 1, 2, 3, 4]);
        p
    }

    #[test]
    fn an_ico_wraps_the_png() {
        let p = png(1, 1);
        let ico = ico_from_png(&p).unwrap();
        assert_eq!(&ico[..6], &[0, 0, 1, 0, 1, 0]);
        assert_eq!(&ico[6..14], &[1, 1, 0, 0, 1, 0, 32, 0]);
        assert_eq!(u32::from_le_bytes(ico[14..18].try_into().unwrap()) as usize, p.len());
        assert_eq!(u32::from_le_bytes(ico[18..22].try_into().unwrap()), 22);
        assert_eq!(&ico[22..], &p[..]);
        let big = ico_from_png(&png(256, 150)).unwrap();
        assert_eq!((big[6], big[7]), (0, 150));
        assert_eq!(ico_from_png(b"GIF89a not a png at all"), None);
        assert_eq!(ico_from_png(&p[..20]), None);
    }

    #[test]
    fn names_lose_reserved_characters_and_length() {
        assert_eq!(sanitize("Blox: \"Fruits\" <2>/|?*\\"), "Blox Fruits 2");
        assert_eq!(sanitize("a\u{7}b\nc"), "abc");
        assert_eq!(sanitize(&"x".repeat(200)).len(), 80);
        assert_eq!(sanitize(" ?? "), "RoALT");
    }

    #[test]
    fn a_path_belongs_to_the_last_favourite_that_made_it() {
        let mut map = BTreeMap::new();
        remember(&mut map, 1, Path::new("a.lnk"));
        remember(&mut map, 1, Path::new("b.lnk"));
        remember(&mut map, 2, Path::new("a.lnk"));
        assert_eq!(map[&1], vec![PathBuf::from("b.lnk")]);
        assert_eq!(map[&2], vec![PathBuf::from("a.lnk")]);
        remember(&mut map, 2, Path::new("b.lnk"));
        assert!(!map.contains_key(&1));
    }

    #[cfg(windows)]
    #[test]
    fn titled_links_keep_the_heap_intact() {
        let exe = std::env::current_exe().unwrap();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            for _ in 0..20 {
                set_title(&shell_link(&exe, "close-all", None, "Close").unwrap(), "Close all clients").unwrap();
            }
        }
    }
}
