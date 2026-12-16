use std::path::{Path, PathBuf};

#[cfg(windows)]
use windows::Win32::System::Registry::HKEY_CURRENT_USER;

#[cfg(windows)]
use crate::launcher::client::{delete_value, reg_string, set_string};
use crate::model::Gpu;

#[cfg(windows)]
const KEY: &str = r"Software\Microsoft\DirectX\UserGpuPreferences";
#[cfg(any(windows, test))]
const PLAYER: &str = "RobloxPlayerBeta.exe";
const CHOICES: [Gpu; 2] = [Gpu::PowerSaving, Gpu::HighPerformance];

pub fn root() -> PathBuf {
    super::root().join("lanes")
}

fn dir(gpu: Gpu) -> Option<PathBuf> {
    let name = match gpu {
        Gpu::Auto => return None,
        Gpu::PowerSaving => "power-saving",
        Gpu::HighPerformance => "high-performance",
    };
    Some(root().join(name))
}

pub fn wanted(gpu: Gpu) -> Option<PathBuf> {
    dir(gpu).filter(|_| crate::instances::gpu::pair().is_some())
}

pub fn of(exe: &Path) -> Option<Gpu> {
    CHOICES.into_iter().find(|&g| dir(g).is_some_and(|d| super::inside(exe, &d)))
}

pub fn dirs() -> Vec<PathBuf> {
    CHOICES.into_iter().filter_map(dir).collect()
}

#[cfg(windows)]
pub fn prefer(exe: &Path, gpu: Gpu) {
    let preference = match gpu {
        Gpu::Auto => 0,
        Gpu::PowerSaving => 1,
        Gpu::HighPerformance => 2,
    };
    let name = exe.to_string_lossy();
    let old = reg_string(HKEY_CURRENT_USER, KEY, Some(&name)).unwrap_or_default();
    let new = merged(&old, preference);
    if new != old
        && let Err(e) = set_string(KEY, &name, &new)
    {
        log::warn!("GPU lane: couldn't set Windows' graphics preference for {name}: {e}");
    }
}

#[cfg(not(windows))]
pub fn prefer(_exe: &Path, _gpu: Gpu) {
    // GPU preference is Windows' registry; on Linux Sober/Wine manages its own rendering device.
}

#[cfg(windows)]
pub fn forget(copy: &Path) {
    if !super::inside(copy, &root()) {
        return;
    }
    for v in std::fs::read_dir(copy.join("Versions")).into_iter().flatten().flatten() {
        let _ = delete_value(KEY, &v.path().join(PLAYER).to_string_lossy());
    }
}

#[cfg(not(windows))]
pub fn forget(_copy: &Path) {}

#[cfg(windows)]
fn merged(old: &str, preference: u8) -> String {
    let kept: String = old
        .split(';')
        .map(str::trim)
        .filter(|t| !t.is_empty() && !t.starts_with("GpuPreference=") && !t.starts_with("SpecificAdapter="))
        .map(|t| format!("{t};"))
        .collect();
    format!("{kept}GpuPreference={preference};")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn keeps_windows_own_tokens_and_replaces_only_the_gpu() {
        assert_eq!(merged("", 1), "GpuPreference=1;");
        assert_eq!(merged("GpuPreference=2;", 1), "GpuPreference=1;");
        assert_eq!(merged("AutoHDREnable=2097;GpuPreference=0;SwapEffectUpgradeEnable=1", 2), "AutoHDREnable=2097;SwapEffectUpgradeEnable=1;GpuPreference=2;");
        assert_eq!(merged("SpecificAdapter=1002&73EF&1EFE;GpuPreference=1073741824;", 1), "GpuPreference=1;");
    }

    #[test]
    fn a_lane_is_known_by_its_folder() {
        let v = Path::new("Versions").join("version-0123456789abcdef").join(PLAYER);
        assert_eq!(of(&dir(Gpu::PowerSaving).unwrap().join("x").join(&v)), Some(Gpu::PowerSaving));
        assert_eq!(of(&dir(Gpu::HighPerformance).unwrap().join("x").join(&v)), Some(Gpu::HighPerformance));
        assert_eq!(of(&super::super::root().join("runtime").join("x").join(&v)), None);
        assert_eq!(dir(Gpu::Auto), None);
    }
}
