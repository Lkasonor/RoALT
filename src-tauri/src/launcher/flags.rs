// Roblox honours only allowlisted FFlags (DevForum "Allowlist for local client configuration via Fast Flags").
// Every client reads the file once as it starts; bootstrappers copy their own over it at every launch.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::client_settings::{retry, set_readonly};
use crate::error::{AppError, Result};
use crate::model::{Msaa, RenderFlags, RenderMode, TextureQuality};

// Roblox takes only one rendering mode.
const MODES: [&str; 3] = ["FFlagDebugGraphicsPreferD3D11", "FFlagDebugGraphicsPreferVulkan", "FFlagDebugGraphicsPreferOpenGL"];

fn flags_of(r: &RenderFlags) -> Vec<(&'static str, &'static str)> {
    let mut f = vec![
        ("DFIntCSGLevelOfDetailSwitchingDistance", "0"),
        ("DFIntCSGLevelOfDetailSwitchingDistanceL12", "0"),
        ("DFIntCSGLevelOfDetailSwitchingDistanceL23", "0"),
        ("DFIntCSGLevelOfDetailSwitchingDistanceL34", "0"),
    ];
    match r.msaa {
        Msaa::Default => {}
        Msaa::X1 => f.push(("FIntDebugForceMSAASamples", "1")),
        Msaa::X2 => f.push(("FIntDebugForceMSAASamples", "2")),
        Msaa::X4 => f.push(("FIntDebugForceMSAASamples", "4")),
    }
    let level = match r.texture {
        TextureQuality::Default => None,
        TextureQuality::Lowest => Some("0"),
        TextureQuality::Low => Some("1"),
        TextureQuality::Medium => Some("2"),
        TextureQuality::High => Some("3"),
    };
    if let Some(l) = level {
        f.extend([("DFFlagTextureQualityOverrideEnabled", "True"), ("DFIntTextureQualityOverride", l)]);
    }
    match r.mode {
        RenderMode::Default => {}
        RenderMode::D3d11 => f.push((MODES[0], "True")),
        RenderMode::Vulkan => f.push((MODES[1], "True")),
        RenderMode::Opengl => f.push((MODES[2], "True")),
    }
    if r.gray_sky {
        f.push(("FFlagDebugSkyGray", "True"));
    }
    if r.no_grass {
        f.extend([("FIntFRMMinGrassDistance", "0"), ("FIntFRMMaxGrassDistance", "0")]);
    }
    if r.lowest_frm {
        f.push(("DFIntDebugFRMQualityLevelOverride", "1"));
    }
    if r.pause_voxelizer {
        f.push(("DFFlagDebugPauseVoxelizer", "True"));
    }
    f
}

#[cfg(any(windows, test))]
fn merge(text: Option<&str>, set: &[(&str, &str)]) -> Option<String> {
    let mut flags: Map<String, Value> = match text.map(str::trim) {
        None | Some("") => Map::new(),
        Some(t) => serde_json::from_str(t).ok()?,
    };
    for (k, v) in set {
        if MODES.contains(k) {
            flags.retain(|k, _| !MODES.contains(&k.as_str()));
        }
        flags.insert((*k).into(), (*v).into());
    }
    serde_json::to_string_pretty(&flags).ok()
}

#[cfg(not(windows))]
fn merge_sober(text: Option<&str>, set: &[(&str, &str)]) -> Option<String> {
    let mut config: Map<String, Value> = match text.map(str::trim) {
        None | Some("") => Map::new(),
        Some(t) => serde_json::from_str(t).ok()?,
    };
    let mut flags: Map<String, Value> = match config.remove("fflags") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(flags)) => flags,
        Some(_) => return None,
    };
    for (k, v) in set {
        if MODES.contains(k) {
            flags.retain(|k, _| !MODES.contains(&k.as_str()));
        }
        flags.insert((*k).into(), (*v).into());
    }
    config.insert("fflags".into(), Value::Object(flags));
    serde_json::to_string_pretty(&config).ok()
}

pub fn launch_set<'a>(lighter: Option<&RenderFlags>, custom: &'a BTreeMap<String, String>) -> Vec<(&'a str, &'a str)> {
    let mut set = lighter.map(flags_of).unwrap_or_default();
    set.extend(custom.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    set
}

pub fn check(flags: &BTreeMap<String, String>) -> Result<()> {
    if flags.len() > 500 {
        return Err(AppError::Invalid(tr!("Use at most 500 custom FFlags.")));
    }
    for (k, v) in flags {
        if k.is_empty() || k.len() > 128 || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(AppError::Invalid(tr!("\"{name}\" isn't an FFlag name: use 1 to 128 letters, digits or _.", name = k.chars().take(40).collect::<String>())));
        }
        if v.chars().count() > 1024 {
            return Err(AppError::Invalid(tr!("The value of {name} is too long (at most 1024 characters).", name = k)));
        }
    }
    Ok(())
}

fn write(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = file.with_extension("json.roalt");
    let readonly = std::fs::metadata(file).is_ok_and(|m| m.permissions().readonly());
    let done = retry(|| std::fs::write(&tmp, bytes)).and_then(|()| {
        if readonly {
            set_readonly(file, false)?;
        }
        retry(|| std::fs::rename(&tmp, file))
    });
    if readonly && let Err(e) = set_readonly(file, true) {
        log::warn!("FFlags: couldn't make {} read-only again: {e}", file.display());
    }
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

#[cfg(windows)]
const SAVED: &str = "ClientAppSettings.json.roalt-before";

fn saved_path(file: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        file.with_file_name(SAVED)
    }
    #[cfg(not(windows))]
    {
        file.with_file_name("config.json.roalt-before")
    }
}

fn put_back_at(file: &Path) -> bool {
    let saved = saved_path(file);
    let Ok(kept) = std::fs::read(&saved) else { return true };
    let done = match kept.split_first() {
        Some((b'1', bytes)) => write(file, bytes),
        _ => retry(|| std::fs::remove_file(file)).or_else(|e| if e.kind() == ErrorKind::NotFound { Ok(()) } else { Err(e) }),
    };
    match done.and_then(|()| retry(|| std::fs::remove_file(&saved))) {
        Ok(()) => true,
        Err(e) => {
            log::warn!("FFlags: couldn't put {} back: {e}", file.display());
            false
        }
    }
}

pub struct Undo {
    file: PathBuf,
}

impl Undo {
    pub fn put_back(self) {
        let _ = put_back_at(&self.file);
    }
}

pub fn restore() {
    #[cfg(windows)]
    {
        for dir in super::client::versions_dirs() {
            for build in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let _ = put_back_at(&build.path().join("ClientSettings").join("ClientAppSettings.json"));
            }
        }
        if let Ok(exe) = super::client::find()
            && let Some(dir) = exe.path.parent()
        {
            let _ = put_back_at(&dir.join("ClientSettings").join("ClientAppSettings.json"));
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(file) = super::client_settings::sober_config() {
            let _ = put_back_at(&file);
        }
        for profile in super::client::sober_profile_roots() {
            let file = super::client::sober_app_root(&profile).join("config/sober/config.json");
            let _ = put_back_at(&file);
        }
    }
}

#[cfg(windows)]
pub fn apply_for(_account_id: Option<i64>, exe: &Path, set: &[(&str, &str)]) -> Option<Undo> {
    apply(exe, set)
}

#[cfg(windows)]
pub fn apply(exe: &Path, set: &[(&str, &str)]) -> Option<Undo> {
    let file = exe.parent()?.join("ClientSettings").join("ClientAppSettings.json");
    if !put_back_at(&file) {
        log::warn!("FFlags skipped: the user's own {} couldn't be put back", file.display());
        return None;
    }
    let before = match retry(|| std::fs::read(&file)) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => {
            log::warn!("FFlags skipped: can't read {}: {e}", file.display());
            return None;
        }
    };
    let Some(text) = merge(before.as_deref().map(String::from_utf8_lossy).as_deref(), set) else {
        log::warn!("FFlags skipped: {} isn't a JSON object", file.display());
        return None;
    };
    let saved = saved_path(&file);
    let kept = match &before {
        Some(bytes) => [b"1", bytes.as_slice()].concat(),
        None => b"0".to_vec(),
    };
    let written = file
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&saved, kept))
        .and_then(|()| write(&file, text.as_bytes()));
    match written {
        Ok(()) => Some(Undo { file }),
        Err(e) => {
            log::warn!("FFlags not written to {}: {e}", file.display());
            let _ = std::fs::remove_file(&saved);
            None
        }
    }
}

#[cfg(not(windows))]
pub fn apply_for(account_id: Option<i64>, _exe: &Path, set: &[(&str, &str)]) -> Option<Undo> {
    let Some(file) = super::client_settings::sober_config_for(account_id) else {
        log::warn!("FFlags skipped: Sober's config.json wasn't found");
        return None;
    };
    if !put_back_at(&file) {
        log::warn!("FFlags skipped: the user's own {} couldn't be put back", file.display());
        return None;
    }
    let before = match retry(|| std::fs::read(&file)) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => {
            log::warn!("FFlags skipped: can't read {}: {e}", file.display());
            return None;
        }
    };
    let Some(text) = merge_sober(before.as_deref().map(String::from_utf8_lossy).as_deref(), set) else {
        log::warn!("FFlags skipped: {} isn't a Sober config JSON object", file.display());
        return None;
    };
    let saved = saved_path(&file);
    let kept = match &before {
        Some(bytes) => [b"1", bytes.as_slice()].concat(),
        None => b"0".to_vec(),
    };
    let written = file
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&saved, kept))
        .and_then(|()| write(&file, text.as_bytes()));
    match written {
        Ok(()) => Some(Undo { file }),
        Err(e) => {
            log::warn!("FFlags not written to {}: {e}", file.display());
            let _ = std::fs::remove_file(&saved);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_into_the_users_flags() {
        let set = flags_of(&RenderFlags::default());
        let v: Value = serde_json::from_str(&merge(None, &set).unwrap()).unwrap();
        assert_eq!(v["DFIntTextureQualityOverride"], "0");
        assert_eq!(v.as_object().unwrap().len(), set.len());
        let own = r#"{"FFlagDebugGraphicsPreferD3D11": "True", "DFIntTextureQualityOverride": "3"}"#;
        let v: Value = serde_json::from_str(&merge(Some(own), &set).unwrap()).unwrap();
        assert_eq!(v["FFlagDebugGraphicsPreferD3D11"], "True", "the user's own flag stays");
        assert_eq!(v["DFIntTextureQualityOverride"], "0");
        assert!(merge(Some("  "), &set).is_some(), "blank counts as empty");
        for bad in ["not json", "[1, 2]", "{\"a\":"] {
            assert_eq!(merge(Some(bad), &set), None, "{bad}");
        }
    }

    #[test]
    fn each_choice_gives_its_flags() {
        let has = |r: RenderFlags, k: &str| flags_of(&r).iter().find(|(f, _)| *f == k).map(|(_, v)| *v);
        let d = RenderFlags::default();
        assert_eq!(has(d, "FIntDebugForceMSAASamples"), Some("1"));
        assert_eq!(has(d, "FFlagDebugSkyGray"), None);
        assert_eq!(has(d, "FIntFRMMaxGrassDistance"), Some("0"));
        assert_eq!(has(d, "DFIntDebugFRMQualityLevelOverride"), Some("1"));
        assert_eq!(has(RenderFlags { msaa: Msaa::X4, ..d }, "FIntDebugForceMSAASamples"), Some("4"));
        assert_eq!(has(RenderFlags { msaa: Msaa::Default, ..d }, "FIntDebugForceMSAASamples"), None);
        assert_eq!(has(RenderFlags { texture: TextureQuality::High, ..d }, "DFIntTextureQualityOverride"), Some("3"));
        let off = RenderFlags { texture: TextureQuality::Default, ..d };
        assert_eq!((has(off, "DFIntTextureQualityOverride"), has(off, "DFFlagTextureQualityOverrideEnabled")), (None, None));
        assert_eq!(has(RenderFlags { gray_sky: true, ..d }, "FFlagDebugSkyGray"), Some("True"));
        assert_eq!(has(RenderFlags { no_grass: false, ..d }, "FIntFRMMinGrassDistance"), None);
        assert_eq!(has(RenderFlags { lowest_frm: false, ..d }, "DFIntDebugFRMQualityLevelOverride"), None);
        assert_eq!(has(d, "DFFlagDebugPauseVoxelizer"), None);
        assert_eq!(has(RenderFlags { pause_voxelizer: true, ..d }, "DFFlagDebugPauseVoxelizer"), Some("True"));
        assert_eq!(has(RenderFlags { mode: RenderMode::Vulkan, ..d }, MODES[1]), Some("True"));

        let own = r#"{"FFlagDebugGraphicsPreferD3D11": "True"}"#;
        let set = flags_of(&RenderFlags { mode: RenderMode::Opengl, ..d });
        let v: Value = serde_json::from_str(&merge(Some(own), &set).unwrap()).unwrap();
        assert_eq!((v.get(MODES[0]), v[MODES[2]].as_str()), (None, Some("True")));
    }

    #[test]
    fn custom_flags_win() {
        let d = RenderFlags { mode: RenderMode::D3d11, ..RenderFlags::default() };
        let custom: BTreeMap<String, String> = [("FIntDebugForceMSAASamples".into(), "4".into()), (MODES[1].into(), "True".into())].into();
        let v: Value = serde_json::from_str(&merge(None, &launch_set(Some(&d), &custom)).unwrap()).unwrap();
        assert_eq!(v["FIntDebugForceMSAASamples"], "4", "over the preset's x1");
        assert_eq!((v.get(MODES[0]), v[MODES[1]].as_str()), (None, Some("True")), "one mode, the custom one");
        assert_eq!(v["DFIntTextureQualityOverride"], "0", "the preset's others stay");
        assert_eq!(launch_set(None, &custom).len(), 2, "no lighter rendering: only the custom ones");
        assert!(launch_set(None, &BTreeMap::new()).is_empty());
    }

    #[test]
    fn checks_custom_flags() {
        let one = |k: &str, v: &str| BTreeMap::from([(k.to_owned(), v.to_owned())]);
        assert!(check(&one("DFIntTaskSchedulerTargetFps", "144")).is_ok());
        assert!(check(&one("FStringX", "")).is_ok(), "an empty value is a value");
        for bad in ["", "has space", "Flag\"quote", "Ünicode", &"x".repeat(129)] {
            assert!(check(&one(bad, "1")).is_err(), "{bad:?}");
        }
        assert!(check(&one("FIntX", &"9".repeat(1025))).is_err());
        let many: BTreeMap<String, String> = (0..501).map(|n| (format!("FIntX{n}"), "1".into())).collect();
        assert!(check(&many).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn puts_the_file_back_exactly() {
        let dir = std::env::temp_dir().join(format!("roalt-test-flags-{}", std::process::id()));
        let exe = dir.join("RobloxPlayerBeta.exe");
        let file = dir.join("ClientSettings").join("ClientAppSettings.json");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let r = flags_of(&RenderFlags::default());
        let undo = apply(&exe, &r).expect("written");
        assert!(std::fs::read_to_string(&file).unwrap().contains("DFIntDebugFRMQualityLevelOverride"));
        undo.put_back();
        assert!(!file.exists());

        let own = b"{\r\n  \"FFlagDebugSkyGray\": \"True\"\r\n}";
        std::fs::write(&file, own).unwrap();
        apply(&exe, &r).expect("written").put_back();
        assert_eq!(std::fs::read(&file).unwrap(), own);

        let _left_behind = apply(&exe, &r).expect("written");
        apply(&exe, &r).expect("written").put_back();
        assert_eq!(std::fs::read(&file).unwrap(), own);
        assert!(!file.with_file_name(SAVED).exists());
        let _left_behind = apply(&exe, &r).expect("written");
        put_back_at(&file);
        assert_eq!(std::fs::read(&file).unwrap(), own, "as `restore` does");

        let _left_behind = apply(&exe, &r).expect("written");
        let flagged = std::fs::read(&file).unwrap();
        let kept = std::fs::read(file.with_file_name(SAVED)).unwrap();
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&file).unwrap();
            assert!(apply(&exe, &r).is_none());
            assert_eq!(std::fs::read(&file).unwrap(), flagged);
            assert_eq!(std::fs::read(file.with_file_name(SAVED)).unwrap(), kept);
        }
        assert!(put_back_at(&file));
        assert_eq!(std::fs::read(&file).unwrap(), own);

        std::fs::write(&file, b"oops").unwrap();
        assert!(apply(&exe, &r).is_none());
        assert_eq!(std::fs::read(&file).unwrap(), b"oops");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn merges_into_sobers_fflags_object() {
        let set = flags_of(&RenderFlags::default());
        let v: Value = serde_json::from_str(&merge_sober(None, &set).unwrap()).unwrap();
        assert_eq!(v["fflags"]["DFIntTextureQualityOverride"], "0");
        let own = r#"{"wine": {"version": "9"}, "fflags": {"FFlagDebugGraphicsPreferD3D11": "True", "DFIntTextureQualityOverride": "3"}}"#;
        let v: Value = serde_json::from_str(&merge_sober(Some(own), &set).unwrap()).unwrap();
        assert_eq!(v["wine"]["version"], "9", "other Sober settings stay");
        assert_eq!(v["fflags"]["FFlagDebugGraphicsPreferD3D11"], "True", "the user's own flag stays");
        assert_eq!(v["fflags"]["DFIntTextureQualityOverride"], "0");
        assert_eq!(merge_sober(Some("[1, 2]"), &set), None);
        assert_eq!(merge_sober(Some(r#"{"fflags": 1}"#), &set), None);
        assert_eq!(merge_sober(Some("not json"), &set), None);
    }
}
