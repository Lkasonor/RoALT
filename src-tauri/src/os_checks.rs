use std::collections::BTreeMap;

use tauri::{AppHandle, Manager};
#[cfg(windows)]
use windows::Win32::Foundation::{HLOCAL, LocalFree};
#[cfg(windows)]
use windows::Win32::System::Power::{PowerGetActiveScheme, PowerSetActiveScheme};
#[cfg(windows)]
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
#[cfg(windows)]
use windows::core::GUID;

use crate::App;
use crate::commands::blocking;
use crate::error::Result;
#[cfg(windows)]
use crate::error::AppError;
use crate::instances::metrics;
#[cfg(windows)]
use crate::launcher::client::{reg_dword, reg_multi, set_dword};
use crate::model::{OsCheck, OsCheckId};

#[cfg(windows)]
const MEMORY_MANAGEMENT: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management";
#[cfg(windows)]
const GAME_DVR: &str = r"Software\Microsoft\Windows\CurrentVersion\GameDVR";
#[cfg(windows)]
const HISTORICAL_CAPTURE: &str = "HistoricalCaptureEnabled";
#[cfg(windows)]
const POWER_SAVER: GUID = GUID::from_u128(0xa1841308_3541_4fab_bc81_f71556f20b4a);
#[cfg(windows)]
const BALANCED: GUID = GUID::from_u128(0x381b4222_f694_41f0_9685_ff5bb260df2e);
#[cfg(windows)]
const UNDO_POWER: &str = "os_undo:power";
#[cfg(windows)]
const UNDO_DVR: &str = "os_undo:dvr";

#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
enum PageFile {
    None,
    Managed,
    Custom { max_mb: u64 },
}

#[cfg(any(windows, test))]
fn parse_paging_files(lines: &[String]) -> PageFile {
    let mut total_max_mb = None;
    for line in lines.iter().map(|l| l.trim()).filter(|l| !l.is_empty()) {
        let sizes: Vec<u64> = line.split_whitespace().skip(1).filter_map(|n| n.parse().ok()).collect();
        if line.starts_with("?:") || sizes.iter().all(|&n| n == 0) {
            return PageFile::Managed;
        }
        total_max_mb = Some(total_max_mb.unwrap_or(0) + sizes.last().copied().unwrap_or(0));
    }
    total_max_mb.map_or(PageFile::None, |max_mb| PageFile::Custom { max_mb })
}

#[cfg(any(windows, test))]
fn commit_ok(limit_mb: f64, ram_mb: f64, page_file: &PageFile) -> bool {
    match page_file {
        PageFile::None => false,
        PageFile::Managed => true,
        PageFile::Custom { max_mb } => limit_mb.max(ram_mb + *max_mb as f64) >= 1.5 * ram_mb,
    }
}

#[cfg(windows)]
fn power_saver(scheme: &GUID) -> bool {
    *scheme == POWER_SAVER
}

#[cfg(any(windows, test))]
fn step(undo: bool, saved: Option<String>, current: Option<String>, fixed: String) -> Option<(String, Option<String>)> {
    if undo { saved.map(|v| (v, None)) } else { Some((fixed, saved.or(current))) }
}

#[cfg(windows)]
fn active_scheme() -> Option<GUID> {
    let mut p: *mut GUID = std::ptr::null_mut();
    unsafe { PowerGetActiveScheme(None, &mut p) }.ok().ok()?;
    let scheme = unsafe { *p };
    unsafe { LocalFree(Some(HLOCAL(p.cast()))) };
    Some(scheme)
}

#[cfg(windows)]
fn set_scheme(hex: &str) -> windows::core::Result<()> {
    let scheme = GUID::from_u128(u128::from_str_radix(hex, 16).map_err(|_| windows::core::Error::empty())?);
    unsafe { PowerSetActiveScheme(None, Some(&scheme)) }.ok()
}

#[cfg(windows)]
fn set_recording(value: &str) -> windows::core::Result<()> {
    set_dword(GAME_DVR, HISTORICAL_CAPTURE, value.parse().map_err(|_| windows::core::Error::empty())?)
}

#[cfg(windows)]
fn hex(scheme: GUID) -> String {
    format!("{:032x}", scheme.to_u128())
}

fn gb(mb: f64) -> f64 {
    (mb / 1024.0 * 10.0).round() / 10.0
}

#[cfg(windows)]
fn checks(s: &App) -> Result<Vec<OsCheck>> {
    let mut params = BTreeMap::new();
    let commit = match (metrics::pressure(), metrics::memory()) {
        (Some(p), Some((_, total))) => {
            let (limit, ram) = (p.limit_mb as f64, (total >> 20) as f64);
            params.extend([("limitGb".to_owned(), gb(limit)), ("ramGb".to_owned(), gb(ram))]);
            reg_multi(HKEY_LOCAL_MACHINE, MEMORY_MANAGEMENT, "PagingFiles").is_none_or(|l| commit_ok(limit, ram, &parse_paging_files(&l)))
        }
        _ => true,
    };
    let undo = |key| s.db.setting_value(key).map(|v| v.is_some());
    Ok(vec![
        OsCheck { id: OsCheckId::Commit, ok: commit, params, undo: false },
        OsCheck { id: OsCheckId::PowerPlan, ok: !active_scheme().is_some_and(|g| power_saver(&g)), params: BTreeMap::new(), undo: undo(UNDO_POWER)? },
        OsCheck { id: OsCheckId::BackgroundRecording, ok: reg_dword(HKEY_CURRENT_USER, GAME_DVR, HISTORICAL_CAPTURE) != Some(1), params: BTreeMap::new(), undo: undo(UNDO_DVR)? },
    ])
}

#[cfg(not(windows))]
fn checks(_s: &App) -> Result<Vec<OsCheck>> {
    let mut params = BTreeMap::new();
    let commit = match (metrics::pressure(), metrics::memory()) {
        (Some(p), Some((_, total))) => {
            let (limit, ram) = (p.limit_mb as f64, (total >> 20) as f64);
            params.extend([("limitGb".to_owned(), gb(limit)), ("ramGb".to_owned(), gb(ram))]);
            limit >= ram
        }
        _ => true,
    };
    let power_ok = std::fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
        .map(|g| g.trim() != "powersave")
        .unwrap_or(true);
    Ok(vec![
        OsCheck { id: OsCheckId::Commit, ok: commit, params, undo: false },
        OsCheck { id: OsCheckId::PowerPlan, ok: power_ok, params: BTreeMap::new(), undo: false },
        OsCheck { id: OsCheckId::BackgroundRecording, ok: true, params: BTreeMap::new(), undo: false },
    ])
}

#[cfg(windows)]
fn fix(s: &App, id: OsCheckId, undo: bool) -> Result<()> {
    let (key, current, fixed, write, failed): (_, _, _, fn(&str) -> windows::core::Result<()>, _) = match id {
        OsCheckId::PowerPlan => (UNDO_POWER, active_scheme().map(hex), hex(BALANCED), set_scheme, tr!("Windows didn't switch the power plan. Pick one in Control Panel › Power Options.")),
        OsCheckId::BackgroundRecording => (
            UNDO_DVR,
            reg_dword(HKEY_CURRENT_USER, GAME_DVR, HISTORICAL_CAPTURE).map(|v| v.to_string()),
            "0".to_owned(),
            set_recording,
            tr!("Windows didn't change Game Bar's background recording. Change it in Settings › Gaming › Captures."),
        ),
        OsCheckId::Commit => return Ok(()),
    };
    let Some((value, keep)) = step(undo, s.db.setting_value(key)?, current, fixed) else { return Ok(()) };
    write(&value).map_err(|e| {
        log::warn!("os fix {id:?} (undo {undo}) failed: {e}");
        AppError::Invalid(failed)
    })?;
    s.db.set_setting_value(key, keep.as_deref())
}

#[cfg(not(windows))]
fn fix(_s: &App, _id: OsCheckId, _undo: bool) -> Result<()> {
    Ok(())
}

#[tauri::command]
pub async fn os_checks(app: AppHandle) -> Result<Vec<OsCheck>> {
    blocking(move || checks(&app.state::<App>())).await?
}

#[tauri::command]
pub async fn os_fix(app: AppHandle, id: OsCheckId, undo: bool) -> Result<Vec<OsCheck>> {
    #[cfg(windows)]
    if id == OsCheckId::Commit {
        use tauri_plugin_opener::OpenerExt;
        let exe = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned()) + r"\System32\SystemPropertiesPerformance.exe";
        app.opener().open_path(exe, None::<&str>).map_err(|e| {
            log::warn!("virtual memory settings not opened: {e}");
            AppError::Invalid(tr!("Couldn't open Performance Options. Press Win+R, run SystemPropertiesPerformance, then Advanced › Virtual memory › Change."))
        })?;
    }
    blocking(move || {
        let s = app.state::<App>();
        fix(&s, id, undo)?;
        checks(&s)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn page_files_read_as_none_managed_or_custom() {
        assert_eq!(parse_paging_files(&[]), PageFile::None);
        assert_eq!(parse_paging_files(&lines(&["", "  "])), PageFile::None);
        assert_eq!(parse_paging_files(&lines(&[r"?:\pagefile.sys"])), PageFile::Managed);
        assert_eq!(parse_paging_files(&lines(&[r"C:\PAGEFILE.SYS 0 0"])), PageFile::Managed);
        assert_eq!(parse_paging_files(&lines(&[r"c:\pagefile.sys"])), PageFile::Managed);
        assert_eq!(parse_paging_files(&lines(&[r"  C:\pagefile.sys   2048   4096 "])), PageFile::Custom { max_mb: 4096 });
        assert_eq!(parse_paging_files(&lines(&[r"C:\pagefile.sys 1024 2048", r"D:\pagefile.sys 512 4096"])), PageFile::Custom { max_mb: 6144 });
        assert_eq!(parse_paging_files(&lines(&[r"D:\pagefile.sys 1024 2048", r"C:\pagefile.sys 0 0"])), PageFile::Managed);
    }

    #[test]
    fn commit_is_flagged_only_without_a_page_file_or_with_a_small_custom_one() {
        assert!(!commit_ok(16_384.0, 16_384.0, &PageFile::None));
        assert!(commit_ok(16_384.0, 16_384.0, &PageFile::Managed));
        assert!(!commit_ok(20_000.0, 16_384.0, &PageFile::Custom { max_mb: 4096 }));
        assert!(commit_ok(24_576.0, 16_384.0, &PageFile::Custom { max_mb: 8192 }));
        assert!(commit_ok(18_432.0, 16_384.0, &PageFile::Custom { max_mb: 32_768 }));
    }

    #[cfg(windows)]
    #[test]
    fn only_power_saver_is_flagged() {
        assert!(power_saver(&GUID::try_from("a1841308-3541-4fab-bc81-f71556f20b4a").unwrap()));
        assert!(!power_saver(&BALANCED));
        assert!(!power_saver(&GUID::from_u128(0x8c5e7fda_e8bf_4a96_9a85_a6e23a8c635c)));
    }

    #[test]
    fn a_fix_keeps_the_first_value_and_undo_puts_it_back() {
        let first = step(false, None, Some("1".into()), "0".into()).unwrap();
        assert_eq!(first, ("0".into(), Some("1".into())));
        let again = step(false, first.1.clone(), Some("0".into()), "0".into()).unwrap();
        assert_eq!(again.1.as_deref(), Some("1"));
        assert_eq!(step(true, again.1, Some("0".into()), "0".into()), Some(("1".into(), None)));
        assert_eq!(step(true, None, Some("0".into()), "0".into()), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_answers_the_power_plan_and_page_files() {
        assert!(active_scheme().is_some());
        assert!(reg_multi(HKEY_LOCAL_MACHINE, MEMORY_MANAGEMENT, "PagingFiles").is_some());
    }

    #[cfg(windows)]
    #[test]
    fn a_power_scheme_survives_its_saved_form() {
        assert_eq!(GUID::from_u128(u128::from_str_radix(&hex(POWER_SAVER), 16).unwrap()), POWER_SAVER);
    }
}
