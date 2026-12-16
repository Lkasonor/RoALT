// Setting a QoS policy and reading it back both need admin rights: `apply` runs a fixed script elevated, and
// whether it is in force is judged by boot time (an ActiveStore policy is gone after a restart).

pub const MIN_KBPS: u32 = 64;
pub const MAX_KBPS: u32 = 10_000_000;

pub struct Refusals {
    pub declined: String,
    pub late: String,
    pub refused: fn(u32) -> String,
}

// The two readings of the boot time differ by a few ms.
pub fn applied_this_boot(applied_boot_ms: i64, boot_ms: i64) -> bool {
    (applied_boot_ms - boot_ms).abs() < 60_000
}

#[cfg(windows)]
mod win {
use std::os::windows::ffi::OsStrExt;
use std::time::Duration;

use windows::Win32::Foundation::{ERROR_CANCELLED, WAIT_OBJECT_0};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
use windows::Win32::UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{Owned, PCWSTR, w};

use super::{MAX_KBPS, MIN_KBPS, Refusals};
use crate::error::{AppError, Result};

const POLICY: &str = "RoALT-Roblox";
const TIMEOUT: Duration = Duration::from_secs(60);

pub fn script(kbps: u32) -> Result<String> {
    let remove = format!("Remove-NetQosPolicy -Name '{POLICY}' -PolicyStore ActiveStore -Confirm:$false -ErrorAction SilentlyContinue");
    if kbps == 0 {
        // Nothing to remove is fine, yet leaves PowerShell's exit code at 1.
        return Ok(format!("{remove}; exit 0"));
    }
    if !(MIN_KBPS..=MAX_KBPS).contains(&kbps) {
        return Err(AppError::Invalid(tr!("The bandwidth limit must be 0 (none) or {min} to {max} kbit/s.", min = MIN_KBPS, max = MAX_KBPS)));
    }
    let bits = u64::from(kbps) * 1000;
    Ok(format!(
        "$ErrorActionPreference = 'Stop'; {remove}; New-NetQosPolicy -Name '{POLICY}' -AppPathNameMatchCondition \
         'RobloxPlayerBeta.exe' -ThrottleRateActionBitsPerSecond {bits} -PolicyStore ActiveStore | Out-Null"
    ))
}

pub fn apply(kbps: u32) -> Result<()> {
    run_elevated(
        &script(kbps)?,
        Refusals {
            declined: tr!("The bandwidth limit needs admin rights; the prompt was declined."),
            late: tr!("Windows didn't answer in time; the limit may or may not be set. Apply again to be sure."),
            refused: |code| tr!("Windows refused the bandwidth limit (PowerShell exit code {code}).", code = code),
        },
    )?;
    log::info!("bandwidth limit set to {kbps} kbit/s");
    Ok(())
}

pub struct Refusals {
    pub declined: String,
    pub late: String,
    pub refused: fn(u32) -> String,
}

pub fn run_elevated(script: &str, refusals: Refusals) -> Result<()> {
    let exe = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let exe = std::path::Path::new(&exe).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let wide = |s: &std::ffi::OsStr| s.encode_wide().chain([0]).collect::<Vec<u16>>();
    let file = wide(exe.as_os_str());
    let params = wide(format!("-NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -Command \"{script}\"").as_ref());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: `info` is a local with its size set; the strings it points at outlive the call.
    if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
        return Err(if e.code() == ERROR_CANCELLED.to_hresult() {
            AppError::Invalid(refusals.declined)
        } else {
            AppError::Internal(tr!("Could not start PowerShell: {why}", why = e.message()))
        });
    }
    if info.hProcess.is_invalid() {
        return Err(AppError::Internal(tr!("PowerShell didn't start.")));
    }
    // SAFETY: SEE_MASK_NOCLOSEPROCESS hands us the process handle; Owned closes it.
    let h = unsafe { Owned::new(info.hProcess) };
    let mut code = 1u32;
    // SAFETY: `h` is a live process handle; `code` is a local.
    unsafe {
        if WaitForSingleObject(*h, TIMEOUT.as_millis() as u32) != WAIT_OBJECT_0 {
            return Err(AppError::Internal(refusals.late));
        }
        GetExitCodeProcess(*h, &mut code).map_err(|e| AppError::Internal(e.message()))?;
    }
    if code != 0 {
        return Err(AppError::Internal((refusals.refused)(code)));
    }
    Ok(())
}

pub fn boot_ms(now_ms: i64) -> i64 {
    // SAFETY: no arguments; reads the tick count.
    now_ms - unsafe { GetTickCount64() } as i64
}
}

#[cfg(windows)]
pub use win::{apply, boot_ms, run_elevated, script};

#[cfg(not(windows))]
#[allow(dead_code)]
mod linux {
    use super::{MAX_KBPS, MIN_KBPS, Refusals};
    use crate::error::{AppError, Result};

    pub fn script(kbps: u32) -> Result<String> {
        if kbps == 0 {
            return Ok(String::new());
        }
        if !(MIN_KBPS..=MAX_KBPS).contains(&kbps) {
            return Err(AppError::Invalid(tr!("The bandwidth limit must be 0 (none) or {min} to {max} kbit/s.", min = MIN_KBPS, max = MAX_KBPS)));
        }
        Err(AppError::Invalid(tr!("Bandwidth limits are only available on Windows.")))
    }

    pub fn apply(kbps: u32) -> Result<()> {
        if kbps == 0 {
            return Ok(());
        }
        Err(AppError::Invalid(tr!("Bandwidth limits are only available on Windows.")))
    }

    pub fn run_elevated(_script: &str, _refusals: Refusals) -> Result<()> {
        Err(AppError::Invalid(tr!("Elevated PowerShell scripts are only available on Windows.")))
    }

    fn uptime_ms() -> Option<u64> {
        let raw = std::fs::read_to_string("/proc/uptime").ok()?;
        let secs: f64 = raw.split_whitespace().next()?.parse().ok()?;
        if !secs.is_finite() || secs < 0.0 {
            return None;
        }
        Some((secs * 1000.0) as u64)
    }

    fn btime_ms() -> Option<i64> {
        let raw = std::fs::read_to_string("/proc/stat").ok()?;
        let secs: i64 = raw
            .lines()
            .find_map(|l| l.strip_prefix("btime ").and_then(|v| v.trim().parse().ok()))?;
        Some(secs.saturating_mul(1000))
    }

    pub fn boot_ms(now_ms: i64) -> i64 {
        if let Some(ms) = uptime_ms().and_then(|ms| i64::try_from(ms).ok()) {
            return now_ms.saturating_sub(ms);
        }
        btime_ms().unwrap_or(now_ms)
    }
}

#[cfg(not(windows))]
pub use linux::{apply, boot_ms, run_elevated, script};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::AppError;

    #[cfg(windows)]
    #[test]
    fn the_script_has_only_a_checked_rate_in_it() {
        let s = script(1_000).unwrap();
        assert!(s.contains("-ThrottleRateActionBitsPerSecond 1000000 -PolicyStore ActiveStore"), "{s}");
        assert!(s.starts_with("$ErrorActionPreference = 'Stop'; Remove-NetQosPolicy -Name 'RoALT-Roblox'"), "{s}");
        assert!(!s.contains('"'), "it goes inside -Command \"...\"");
        let off = script(0).unwrap();
        assert!(off.starts_with("Remove-NetQosPolicy") && !off.contains("New-NetQosPolicy"), "{off}");
        for bad in [1, MIN_KBPS - 1, MAX_KBPS + 1, u32::MAX] {
            assert!(matches!(script(bad), Err(AppError::Invalid(_))), "{bad}");
        }
        assert!(script(MIN_KBPS).is_ok() && script(MAX_KBPS).is_ok());
        assert!(script(MAX_KBPS).unwrap().contains(&format!("{}", u64::from(MAX_KBPS) * 1000)));
    }

    #[cfg(not(windows))]
    #[test]
    fn bandwidth_limit_is_refused_cleanly_without_windows() {
        assert!(matches!(script(1_000), Err(AppError::Invalid(_))));
        assert!(matches!(script(1), Err(AppError::Invalid(_))));
        assert!(script(0).unwrap().is_empty());
        assert!(apply(0).is_ok());
        assert!(matches!(apply(1_000), Err(AppError::Invalid(_))));
    }

    #[test]
    fn a_policy_lasts_until_windows_restarts() {
        let now = 1_800_000_000_000;
        let boot = boot_ms(now);
        assert!(boot <= now);
        assert!(applied_this_boot(boot + 30, boot));
        assert!(!applied_this_boot(boot - 3_600_000, boot), "applied before a restart");
        assert!(!applied_this_boot(0, boot), "never applied");
    }
}
