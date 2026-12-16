use std::collections::HashSet;

use tauri::State;
#[cfg(windows)]
use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;

use crate::App;
use crate::error::{AppError, Result};
use crate::instances::metrics;
#[cfg(windows)]
use crate::launcher::client::reg_key_exists;
use crate::model::{AccountStatus, Check, CheckId, CheckLevel, InstanceState};

#[cfg(windows)]
const REBOOT_KEYS: [&str; 2] = [
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired",
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending",
];

fn reboot_pending() -> bool {
    #[cfg(windows)]
    {
        REBOOT_KEYS.iter().any(|k| reg_key_exists(HKEY_LOCAL_MACHINE, k))
    }
    #[cfg(not(windows))]
    {
        std::path::Path::new("/var/run/reboot-required").exists()
    }
}

#[tauri::command]
pub async fn preflight(s: State<'_, App>) -> Result<Vec<Check>> {
    if !s.tracker.any_running() {
        return Ok(Vec::new());
    }
    let check = |id, level| Check { id, level, detail: None, count: None };
    let mut out = Vec::new();
    let restart = tauri::async_runtime::spawn_blocking(reboot_pending)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;
    if restart {
        out.push(check(CheckId::WindowsRestart, CheckLevel::Warn));
    }
    if let Some(why) = crate::launcher::update::update_hold(&s, 0).await {
        out.push(Check { detail: Some(why), ..check(CheckId::UpdateHold, CheckLevel::Warn) });
    }
    let running: HashSet<i64> = s.tracker.list().iter().filter(|i| i.state != InstanceState::Exited).map(|i| i.account_id).collect();
    let signed_out = s.db.accounts()?.iter().filter(|a| running.contains(&a.id) && matches!(a.status, AccountStatus::Invalid | AccountStatus::Challenged)).count();
    if signed_out > 0 {
        out.push(Check { count: Some(signed_out as u32), ..check(CheckId::SignIn, CheckLevel::Fail) });
    }
    if !s.db.settings()?.auto_rejoin {
        out.push(check(CheckId::Rejoin, CheckLevel::Warn));
    }
    if let Some(level) = alerts_level(crate::discord::configured(&s), s.vault.is_locked()) {
        out.push(check(CheckId::Alerts, level));
    }
    if let Some(p) = metrics::pressure()
        && let Some(level) = metrics::commit_level(p.commit_mb, p.limit_mb)
    {
        out.push(Check { detail: Some(format!("{}%", p.commit_mb * 100 / p.limit_mb)), ..check(CheckId::Commit, level) });
    }
    Ok(sorted(out))
}

fn alerts_level(configured: bool, locked: bool) -> Option<CheckLevel> {
    match (configured, locked) {
        (false, _) => Some(CheckLevel::Warn),
        (true, true) => Some(CheckLevel::Fail),
        (true, false) => None,
    }
}

fn sorted(mut checks: Vec<Check>) -> Vec<Check> {
    checks.sort_by_key(|c| (c.level, c.id));
    checks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alerts_warn_when_missing_and_fail_when_locked() {
        assert_eq!(alerts_level(false, false), Some(CheckLevel::Warn));
        assert_eq!(alerts_level(false, true), Some(CheckLevel::Warn));
        assert_eq!(alerts_level(true, true), Some(CheckLevel::Fail));
        assert_eq!(alerts_level(true, false), None);
    }

    #[test]
    fn failures_come_first_then_check_order() {
        let c = |id, level| Check { id, level, detail: None, count: None };
        let got = sorted(vec![c(CheckId::Commit, CheckLevel::Warn), c(CheckId::Alerts, CheckLevel::Fail), c(CheckId::WindowsRestart, CheckLevel::Warn), c(CheckId::SignIn, CheckLevel::Fail)]);
        let ids: Vec<CheckId> = got.iter().map(|c| c.id).collect();
        assert_eq!(ids, [CheckId::SignIn, CheckId::Alerts, CheckId::WindowsRestart, CheckId::Commit]);
    }
}
