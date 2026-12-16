// Windows may remember a mute for the next session of the same exe: every client gets set, unmuted when the setting is off.
// On Linux the same is done through PipeWire (`wpctl`) or PulseAudio (`pactl`) sink inputs by process id.

use std::time::Duration;

// A client can open its audio session a moment after it reaches a game.
const TRIES: u32 = 5;
const STEP: Duration = Duration::from_secs(2);

#[cfg(windows)]
mod windows {
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, ISimpleAudioVolume,
    MMDeviceEnumerator, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::core::{Interface, Result};

use super::{STEP, TRIES};

pub fn set_mute(pid: u32, mute: bool) -> bool {
    for attempt in 1..=TRIES {
        match set_once(pid, mute) {
            Ok(n) if n > 0 => return true,
            Ok(_) => {}
            Err(e) => log::debug!("client {pid}: setting muted: {mute} failed (try {attempt}): {e}"),
        }
        if attempt < TRIES {
            std::thread::sleep(STEP);
        }
    }
    false
}

fn set_once(pid: u32, mute: bool) -> Result<u32> {
    // SAFETY: COM on this thread's own multithreaded apartment; every interface is released on drop.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let devices = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)?
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        let mut muted = 0;
        for d in 0..devices.GetCount()? {
            let sessions = devices.Item(d)?.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None)?.GetSessionEnumerator()?;
            for i in 0..sessions.GetCount()? {
                let session = sessions.GetSession(i)?;
                if session.cast::<IAudioSessionControl2>()?.GetProcessId().is_ok_and(|p| p == pid) {
                    session.cast::<ISimpleAudioVolume>()?.SetMute(mute, std::ptr::null())?;
                    muted += 1;
                }
            }
        }
        Ok(muted)
    }
}
}

#[cfg(windows)]
pub use windows::set_mute;

#[cfg(not(windows))]
mod linux {
    use std::process::{Command, Stdio};

    use serde_json::Value;

    use super::{STEP, TRIES};

    fn has_tool(program: &str) -> bool {
        Command::new(program)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
    }

    fn output(program: &str, args: &[&str]) -> Option<String> {
        let out = Command::new(program).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn set_tool(program: &str, args: &[&str]) -> bool {
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn pactl_ids(text: &str, pid: u32) -> Vec<u32> {
        let mut ids = Vec::new();
        let mut current: Option<u32> = None;
        let mut matches = false;
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("Sink Input #") {
                if let Some(id) = current.take()
                    && matches
                {
                    ids.push(id);
                }
                current = rest.trim().parse().ok();
                matches = false;
            } else if let Some((key, value)) = trimmed.split_once('=')
                && key.trim() == "application.process.id"
            {
                let value = value.trim().trim_matches('"').trim();
                if value.parse::<u32>().ok() == Some(pid) {
                    matches = true;
                }
            }
        }
        if matches && let Some(id) = current {
            ids.push(id);
        }
        ids
    }

    fn pipewire_ids(dump: &str, pid: u32) -> Vec<u32> {
        let Ok(Value::Array(objects)) = serde_json::from_str::<Value>(dump) else {
            return Vec::new();
        };
        objects
            .iter()
            .filter_map(|o| {
                let props = o.get("info")?.get("props")?;
                let id = props.get("application.process.id")?;
                let matches = id
                    .as_u64()
                    .is_some_and(|v| v == u64::from(pid))
                    || id.as_str().and_then(|s| s.parse::<u32>().ok()) == Some(pid);
                if !matches {
                    return None;
                }
                if let Some(class) = props.get("media.class").and_then(Value::as_str)
                    && !class.starts_with("Stream/Output")
                    && !class.starts_with("Audio/")
                {
                    return None;
                }
                o.get("id").and_then(Value::as_u64).and_then(|id| u32::try_from(id).ok())
            })
            .collect()
    }

    fn set_once(pid: u32, mute: bool, pactl: bool, pipewire: bool) -> u32 {
        let flag = if mute { "1" } else { "0" };
        let mut muted = 0;
        if pactl
            && let Some(text) = output("pactl", &["list", "sink-inputs"])
        {
            for id in pactl_ids(&text, pid) {
                let id = id.to_string();
                if set_tool("pactl", &["set-sink-input-mute", id.as_str(), flag]) {
                    muted += 1;
                }
            }
        }
        if muted == 0
            && pipewire
            && let Some(dump) = output("pw-dump", &[])
        {
            for id in pipewire_ids(&dump, pid) {
                let id = id.to_string();
                if set_tool("wpctl", &["set-mute", id.as_str(), flag]) {
                    muted += 1;
                }
            }
        }
        muted
    }

    pub fn set_mute(pid: u32, mute: bool) -> bool {
        let pactl = has_tool("pactl");
        let pipewire = has_tool("pw-dump") && has_tool("wpctl");
        if !pactl && !pipewire {
            log::debug!("client {pid}: mute not set: neither PipeWire (wpctl/pw-dump) nor PulseAudio (pactl) is available");
            return false;
        }
        for attempt in 1..=TRIES {
            if set_once(pid, mute, pactl, pipewire) > 0 {
                return true;
            }
            if attempt < TRIES {
                std::thread::sleep(STEP);
            }
        }
        false
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn pactl_reads_the_stream_of_one_process() {
            let list = "Sink Input #12\n\tProperties:\n\t\tapplication.process.id = \"4321\"\n\t\tapplication.name = \"Roblox\"\nSink Input #13\n\tProperties:\n\t\tapplication.process.id = \"99\"\n";
            assert_eq!(pactl_ids(list, 4321), vec![12]);
            assert!(pactl_ids(list, 7).is_empty());
        }

        #[test]
        fn pipewire_reads_output_nodes_of_one_process() {
            let dump = r#"[
                {"id": 40, "info": {"props": {"application.process.id": 4321, "media.class": "Stream/Output/Audio"}}},
                {"id": 41, "info": {"props": {"application.process.id": "4321", "media.class": "Stream/Input/Audio"}}},
                {"id": 42, "info": {"props": {"application.process.id": "99", "media.class": "Stream/Output/Audio"}}}
            ]"#;
            assert_eq!(pipewire_ids(dump, 4321), vec![40]);
            assert!(pipewire_ids("not json", 4321).is_empty());
        }
    }
}

#[cfg(not(windows))]
pub use linux::set_mute;
