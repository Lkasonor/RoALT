#[cfg(windows)]
use std::fs::{File, OpenOptions};
use std::io;
#[cfg(not(windows))]
use std::io::{Read, Write};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
#[cfg(not(windows))]
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde_json::{Value, json};
use tauri::{AppHandle, Manager};
#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, HANDLE, WAIT_OBJECT_0};
#[cfg(windows)]
use windows::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, ReadFile, WriteFile};
#[cfg(windows)]
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
#[cfg(windows)]
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::App;
use crate::commands::{cached_game, now_ms};
use crate::model::{DiscordRpc, Instance, InstanceState, RpcActivity, RpcImage, RpcPreview, RpcStatusText};

const CLIENT_ID: &str = "1565066775752741165";
const DOWNLOAD: &str = "https://github.com/inspectsoftware/RoALT/releases/latest";
const INVITE: &str = "https://discord.gg/roaltdev";
// Discord allows about 5 activity updates per 20 s.
const TICK: Duration = Duration::from_secs(5);
const IO_TIMEOUT_MS: u32 = 3_000;

const HANDSHAKE: u32 = 0;
const FRAME: u32 = 1;
const CLOSE: u32 = 2;

fn frame(op: u32, body: &Value) -> Vec<u8> {
    let json = body.to_string();
    let mut b = Vec::with_capacity(8 + json.len());
    b.extend(op.to_le_bytes());
    b.extend((json.len() as u32).to_le_bytes());
    b.extend(json.as_bytes());
    b
}

#[cfg(windows)]
type IpcPipe = File;
#[cfg(not(windows))]
type IpcPipe = UnixStream;

#[cfg(windows)]
fn overlapped_io(pipe: &File, op: impl FnOnce(HANDLE, *mut OVERLAPPED) -> windows::core::Result<()>) -> io::Result<usize> {
    let h = HANDLE(pipe.as_raw_handle());
    // SAFETY: `CancelIoEx` + `GetOverlappedResult(wait=true)` leave the kernel done with `ov` and the buffer before this frame unwinds; the event is closed before returning.
    unsafe {
        let ev = CreateEventW(None, true, false, None).map_err(|e| io::Error::other(e.to_string()))?;
        let mut ov = OVERLAPPED { hEvent: ev, ..Default::default() };
        let res = op(h, &mut ov);
        let out = match res {
            Ok(()) => {
                let mut n = 0u32;
                GetOverlappedResult(h, &ov, &mut n, false).map(|()| n as usize).map_err(|e| io::Error::other(e.to_string()))
            }
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                if WaitForSingleObject(ev, IO_TIMEOUT_MS) == WAIT_OBJECT_0 {
                    let mut n = 0u32;
                    GetOverlappedResult(h, &ov, &mut n, false).map(|()| n as usize).map_err(|e| io::Error::other(e.to_string()))
                } else {
                    let _ = CancelIoEx(h, Some(&ov));
                    let mut n = 0u32;
                    let _ = GetOverlappedResult(h, &ov, &mut n, true);
                    Err(io::Error::new(io::ErrorKind::TimedOut, "Discord pipe timed out"))
                }
            }
            Err(e) => Err(io::Error::other(e.to_string())),
        };
        let _ = CloseHandle(ev);
        out
    }
}

#[cfg(windows)]
fn write_all_timeout(pipe: &IpcPipe, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let n = overlapped_io(pipe, |h, ov| unsafe { WriteFile(h, Some(buf), None, Some(ov)) })?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "Discord pipe closed"));
        }
        buf = &buf[n..];
    }
    Ok(())
}

#[cfg(not(windows))]
fn write_all_timeout(mut pipe: &IpcPipe, buf: &[u8]) -> io::Result<()> {
    pipe.write_all(buf)
}

#[cfg(windows)]
fn read_exact_timeout(pipe: &IpcPipe, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let n = overlapped_io(pipe, |h, ov| unsafe { ReadFile(h, Some(buf), None, Some(ov)) })?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Discord pipe closed"));
        }
        buf = &mut buf[n..];
    }
    Ok(())
}

#[cfg(not(windows))]
fn read_exact_timeout(mut pipe: &IpcPipe, buf: &mut [u8]) -> io::Result<()> {
    pipe.read_exact(buf)
}

fn read_frame(pipe: &IpcPipe) -> io::Result<(u32, Value)> {
    let mut head = [0u8; 8];
    read_exact_timeout(pipe, &mut head)?;
    let op = u32::from_le_bytes(head[..4].try_into().unwrap());
    let len = u32::from_le_bytes(head[4..].try_into().unwrap()) as usize;
    if len > 64 * 1024 {
        return Err(io::Error::other("frame too large"));
    }
    let mut body = vec![0; len];
    read_exact_timeout(pipe, &mut body)?;
    let v = serde_json::from_slice(&body).unwrap_or_else(|e| {
        log::debug!("discord presence: unreadable frame: {e}");
        Value::Null
    });
    if op == CLOSE {
        return Err(io::Error::other(format!("closed: {v}")));
    }
    Ok((op, v))
}

#[cfg(windows)]
fn connect() -> Option<IpcPipe> {
    (0..10).find_map(|n| {
        let pipe = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(FILE_FLAG_OVERLAPPED.0)
            .open(format!(r"\\.\pipe\discord-ipc-{n}"))
            .ok()?;
        let shook = write_all_timeout(&pipe, &frame(HANDSHAKE, &json!({ "v": 1, "client_id": CLIENT_ID })))
            .and_then(|()| read_frame(&pipe));
        if let Err(e) = shook {
            log::debug!("discord presence: handshake on pipe {n} failed: {e}");
            return None;
        }
        Some(pipe)
    })
}

#[cfg(not(windows))]
fn connect() -> Option<IpcPipe> {
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_owned());
    let dirs = [
        runtime.clone(),
        format!("{runtime}/app/com.discordapp.Discord"),
        format!("{runtime}/snap.discord"),
        "/tmp".to_owned(),
    ];
    let timeout = Some(Duration::from_millis(u64::from(IO_TIMEOUT_MS)));
    for dir in dirs {
        for n in 0..10 {
            let path = format!("{dir}/discord-ipc-{n}");
            let Ok(pipe) = UnixStream::connect(&path) else { continue };
            let _ = pipe.set_read_timeout(timeout);
            let _ = pipe.set_write_timeout(timeout);
            let shook = write_all_timeout(&pipe, &frame(HANDSHAKE, &json!({ "v": 1, "client_id": CLIENT_ID })))
                .and_then(|()| read_frame(&pipe));
            if shook.is_ok() {
                return Some(pipe);
            }
        }
    }
    None
}

fn send(pipe: &IpcPipe, activity: &Value, nonce: u64) -> io::Result<()> {
    let cmd = json!({
        "cmd": "SET_ACTIVITY",
        "args": { "pid": std::process::id(), "activity": activity },
        "nonce": nonce.to_string(),
    });
    write_all_timeout(pipe, &frame(FRAME, &cmd))?;
    let (_, answer) = read_frame(pipe)?;
    if answer["evt"] == "ERROR" {
        log::info!("discord presence refused: {}", answer["data"]["message"]);
    }
    Ok(())
}

struct Vars<'a> {
    game: &'a str,
    count: usize,
    in_game: usize,
    games: usize,
}

fn render(template: &str, v: &Vars) -> String {
    template
        .trim()
        .replace("{game}", v.game)
        .replace("{count}", &v.count.to_string())
        .replace("{ingame}", &v.in_game.to_string())
        .replace("{games}", &v.games.to_string())
        .chars()
        .take(128)
        .collect()
}

pub fn is_link(url: &str) -> bool {
    url.starts_with("https://") && url.len() <= 512 && !url.contains(char::is_whitespace)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Presence {
    activity: RpcActivity,
    status_text: RpcStatusText,
    details: String,
    state: Option<String>,
    image: Option<String>,
    image_text: String,
    show_elapsed: bool,
    buttons: Vec<(String, String)>,
}

fn status(instances: &[Instance], cfg: &DiscordRpc, game: impl Fn(i64) -> Option<(String, Option<String>)>) -> Option<Presence> {
    let live: Vec<&Instance> = instances.iter().filter(|i| i.state != InstanceState::Exited).collect();
    let mut games: Vec<(i64, usize, i64)> = Vec::new();
    for i in live.iter().filter(|i| i.state == InstanceState::InGame) {
        let Some(p) = i.place_id else { continue };
        match games.iter_mut().find(|g| g.0 == p) {
            Some(g) => {
                g.1 += 1;
                g.2 = g.2.min(i.started_at);
            }
            None => games.push((p, 1, i.started_at)),
        }
    }
    let top = games.iter().max_by(|a, b| a.1.cmp(&b.1).then(b.2.cmp(&a.2)));
    if cfg.only_in_game && top.is_none() {
        return None;
    }
    let (resolved_game, icon) = top.and_then(|t| game(t.0)).map_or((None, None), |(name, icon)| (Some(name), icon));
    let vars = Vars {
        game: resolved_game.as_deref().unwrap_or("Roblox"),
        count: live.len(),
        in_game: games.iter().map(|g| g.1).sum(),
        games: games.len(),
    };

    let auto_details = match top {
        None => tr!("Idling"),
        Some(_) if !cfg.show_game => tr!("Playing a Roblox game"),
        Some(_) => match &resolved_game {
            Some(name) => tr!("Playing {game}", game = name),
            None => tr!("Playing a Roblox game"),
        },
    };
    let auto_state = if !cfg.show_count {
        None
    } else if top.is_none() {
        Some(if live.is_empty() {
            tr!("Managing Roblox alts")
        } else {
            trn!(live.len(), "{n} alt open", "{n} alts open")
        })
    } else {
        Some(match games.len() {
            1 => trn!(live.len(), "Running {n} alt", "Running {n} alts"),
            n => trn!(live.len(), "{n} alt · {games} games", "{n} alts · {games} games", games = n),
        })
    };
    let line = |idle: &str, custom: &str| {
        let t = if top.is_none() && !idle.trim().is_empty() { idle } else { custom };
        (!t.trim().is_empty()).then(|| render(t, &vars))
    };
    let details = line(&cfg.idle_details, &cfg.custom_details).unwrap_or(auto_details);
    let state = line(&cfg.idle_state, &cfg.custom_state).or(auto_state);

    let logo = || "roalt".to_owned();
    let image = match cfg.image {
        RpcImage::Logo => Some(logo()),
        RpcImage::Game => Some(icon.unwrap_or_else(logo)),
        RpcImage::Custom => Some(if is_link(&cfg.image_url) { cfg.image_url.clone() } else { logo() }),
        RpcImage::None => None,
    };
    let image_text = if cfg.image_text.trim().is_empty() {
        format!("RoALT · {}", tr!("Managing Roblox alts"))
    } else {
        render(&cfg.image_text, &vars)
    };
    let own: Vec<(String, String)> = [(&cfg.button1_label, &cfg.button1_url), (&cfg.button2_label, &cfg.button2_url)]
        .into_iter()
        .filter(|(label, url)| !label.trim().is_empty() && is_link(url))
        .map(|(label, url)| (label.trim().chars().take(32).collect(), url.clone()))
        .collect();
    let buttons = match (cfg.show_buttons, own.is_empty()) {
        (false, _) => Vec::new(),
        (true, false) => own,
        (true, true) => vec![(tr!("Get RoALT"), DOWNLOAD.to_owned()), (tr!("Join Discord"), INVITE.to_owned())],
    };
    Some(Presence { activity: cfg.activity, status_text: cfg.status_text, details, state, image, image_text, show_elapsed: cfg.show_elapsed, buttons })
}

// The type and status display only when not Discord's defaults, so a Discord that doesn't know them shows the rest.
fn activity(p: &Presence, since_ms: i64) -> Value {
    let mut obj = json!({ "details": p.details });
    if let Some(image) = &p.image {
        obj["assets"] = json!({ "large_image": image, "large_text": p.image_text });
    }
    if let Some(state) = &p.state {
        obj["state"] = json!(state);
    }
    if p.show_elapsed {
        obj["timestamps"] = json!({ "start": since_ms / 1000 });
    }
    if !p.buttons.is_empty() {
        obj["buttons"] = p.buttons.iter().map(|(label, url)| json!({ "label": label, "url": url })).collect();
    }
    let kind = match p.activity {
        RpcActivity::Playing => 0,
        RpcActivity::Listening => 2,
        RpcActivity::Watching => 3,
        RpcActivity::Competing => 5,
    };
    if kind != 0 {
        obj["type"] = json!(kind);
    }
    let shows = match p.status_text {
        RpcStatusText::App => 0,
        RpcStatusText::State => 1,
        RpcStatusText::Details => 2,
    };
    if shows != 0 {
        obj["status_display_type"] = json!(shows);
    }
    obj
}

pub fn preview(s: &App) -> crate::error::Result<RpcPreview> {
    let v = s.db.settings()?;
    let cfg = &v.discord_rpc;
    let p = v.discord_presence.then(|| status(&s.tracker.list(), cfg, |p| game_of(s, p))).flatten();
    let empty = RpcPreview {
        shown: false,
        activity: cfg.activity,
        status_text: cfg.status_text,
        details: String::new(),
        state: None,
        image: None,
        image_text: String::new(),
        elapsed: false,
        buttons: Vec::new(),
    };
    Ok(p.map_or(empty, |p| RpcPreview {
        shown: true,
        activity: p.activity,
        status_text: p.status_text,
        details: p.details,
        state: p.state,
        image: p.image,
        image_text: p.image_text,
        elapsed: p.show_elapsed,
        buttons: p.buttons.into_iter().map(|b| b.0).collect(),
    }))
}

fn game_of(s: &App, place_id: i64) -> Option<(String, Option<String>)> {
    cached_game(s, place_id).map(|g| (g.name, g.icon_url))
}

pub fn spawn(app: AppHandle) {
    std::thread::spawn(move || {
        let mut pipe: Option<IpcPipe> = None;
        let mut shown: Option<Presence> = None;
        let mut since = now_ms();
        let mut nonce = 0u64;
        let mut settings_failed = false;
        loop {
            let s = app.state::<App>();
            let settings = s.db.settings();
            match (&settings, settings_failed) {
                (Err(e), false) => log::debug!("discord presence: settings unreadable, presence off: {e}"),
                (Ok(_), true) => log::debug!("discord presence: settings readable again"),
                _ => {}
            }
            settings_failed = settings.is_err();
            let (on, cfg) = settings.map(|v| (v.discord_presence, v.discord_rpc)).unwrap_or_default();
            let want = on.then(|| status(&s.tracker.list(), &cfg, |p| game_of(&s, p))).flatten();
            if want.as_ref().map(|w| &w.details) != shown.as_ref().map(|w| &w.details) {
                since = now_ms();
            }
            if want != shown || (want.is_some() && pipe.is_none()) {
                if pipe.is_none() && want.is_some() {
                    pipe = connect();
                }
                if let Some(p) = pipe.as_ref() {
                    nonce += 1;
                    let payload = want.as_ref().map_or(Value::Null, |w| activity(w, since));
                    match send(p, &payload, nonce) {
                        Ok(()) => shown = want.clone(),
                        Err(e) => {
                            log::info!("discord presence: {e}");
                            pipe = None;
                            shown = None;
                        }
                    }
                }
                if want.is_none() {
                    pipe = None;
                    shown = None;
                }
            }
            std::thread::sleep(TICK);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LaunchTarget;

    fn inst(state: InstanceState, place: Option<i64>, started_at: i64) -> Instance {
        Instance {
            id: started_at.to_string(),
            pid: 1,
            state,
            target: LaunchTarget::Place { place_id: place.unwrap_or(1), launch_data: None },
            place_id: place,
            started_at,
            ..Instance::sample()
        }
    }

    const ICON: &str = "https://tr.rbxcdn.com/blox-fruits.png";

    fn name(p: i64) -> Option<(String, Option<String>)> {
        (p == 10).then(|| ("Blox Fruits".into(), Some(ICON.into())))
    }

    #[test]
    fn idles_until_a_client_is_in_a_game() {
        let def = DiscordRpc::default();
        let p = status(&[], &def, name).unwrap();
        assert_eq!((p.details.as_str(), p.state.as_deref()), ("Idling", Some("Managing Roblox alts")));
        let joining = [inst(InstanceState::Joining, None, 1), inst(InstanceState::Exited, Some(10), 2)];
        let p = status(&joining, &def, name).unwrap();
        assert_eq!((p.details.as_str(), p.state.as_deref()), ("Idling", Some("1 alt open")));
    }

    #[test]
    fn shows_the_game_and_the_alt_count() {
        let def = DiscordRpc::default();
        let one = [inst(InstanceState::InGame, Some(10), 1)];
        let p = status(&one, &def, name).unwrap();
        assert_eq!((p.details.as_str(), p.state.as_deref()), ("Playing Blox Fruits", Some("Running 1 alt")));
        let three = [inst(InstanceState::InGame, Some(10), 1), inst(InstanceState::InGame, Some(10), 2), inst(InstanceState::Starting, None, 3)];
        let p = status(&three, &def, name).unwrap();
        assert_eq!((p.details.as_str(), p.state.as_deref()), ("Playing Blox Fruits", Some("Running 3 alts")));
    }

    #[test]
    fn picks_the_busiest_game_then_the_first_launched() {
        let def = DiscordRpc::default();
        let mixed = [inst(InstanceState::InGame, Some(20), 1), inst(InstanceState::InGame, Some(10), 2), inst(InstanceState::InGame, Some(10), 3)];
        let p = status(&mixed, &def, name).unwrap();
        assert_eq!((p.details.as_str(), p.state.as_deref()), ("Playing Blox Fruits", Some("3 alts · 2 games")));
        let tie = [inst(InstanceState::InGame, Some(10), 5), inst(InstanceState::InGame, Some(20), 1)];
        assert_eq!(status(&tie, &def, name).unwrap().details, "Playing a Roblox game", "place 20 started first; its name isn't cached");
    }

    #[test]
    fn respects_custom_rpc_settings() {
        let one = [inst(InstanceState::InGame, Some(10), 1), inst(InstanceState::InGame, Some(10), 2)];
        let hidden = DiscordRpc { show_game: false, show_count: false, show_elapsed: false, show_buttons: false, ..Default::default() };
        let p = status(&one, &hidden, name).unwrap();
        assert_eq!((p.details.as_str(), p.state.as_deref()), ("Playing a Roblox game", None));
        let a = activity(&p, 5_000);
        assert!(a.get("state").is_none() && a.get("timestamps").is_none() && a.get("buttons").is_none());

        let custom = DiscordRpc {
            custom_details: "Grinding {game}".into(),
            custom_state: "{count} accounts active".into(),
            ..Default::default()
        };
        let p = status(&one, &custom, name).unwrap();
        assert_eq!((p.details.as_str(), p.state.as_deref()), ("Grinding Blox Fruits", Some("2 accounts active")));
    }

    #[test]
    fn frames_are_opcode_length_json() {
        let f = frame(FRAME, &json!({ "a": 1 }));
        assert_eq!(&f[..4], &1u32.to_le_bytes());
        assert_eq!(&f[4..8], &7u32.to_le_bytes());
        assert_eq!(&f[8..], br#"{"a":1}"#);
    }

    #[test]
    fn activity_has_both_buttons() {
        let p = status(&[], &DiscordRpc::default(), name).unwrap();
        let a = activity(&p, 5_000);
        assert_eq!(a["timestamps"]["start"], 5);
        assert_eq!(a["buttons"][0]["label"], "Get RoALT");
        assert_eq!(a["buttons"][1]["url"], INVITE);
    }

    #[test]
    fn idle_lines_placeholders_and_hiding_while_idle() {
        let cfg = DiscordRpc {
            custom_details: "{ingame}/{count} in {game}".into(),
            idle_details: "Idling".into(),
            idle_state: "{count} open".into(),
            ..Default::default()
        };
        let idle = [inst(InstanceState::Joining, None, 1)];
        let p = status(&idle, &cfg, name).unwrap();
        assert_eq!((p.details.as_str(), p.state.as_deref()), ("Idling", Some("1 open")));
        let playing = [inst(InstanceState::InGame, Some(10), 1), inst(InstanceState::Joining, None, 2)];
        let p = status(&playing, &cfg, name).unwrap();
        assert_eq!(p.details, "1/2 in Blox Fruits", "the custom line while in a game");
        assert_eq!(p.state.as_deref(), Some("Running 2 alts"), "no custom second line: automatic");
        let hidden = DiscordRpc { only_in_game: true, ..Default::default() };
        assert_eq!(status(&idle, &hidden, name), None, "nothing while idling");
        assert!(status(&playing, &hidden, name).is_some());
    }

    #[test]
    fn picture_verb_status_and_own_buttons() {
        let playing = [inst(InstanceState::InGame, Some(10), 1)];
        let cfg = DiscordRpc {
            activity: RpcActivity::Watching,
            status_text: RpcStatusText::Details,
            image: RpcImage::Game,
            image_text: "{games} game".into(),
            button1_label: "My server".into(),
            button1_url: "https://discord.gg/mine".into(),
            button2_label: "Broken".into(),
            button2_url: "http://insecure".into(),
            ..Default::default()
        };
        let a = activity(&status(&playing, &cfg, name).unwrap(), 5_000);
        assert_eq!((a["type"].as_i64(), a["status_display_type"].as_i64()), (Some(3), Some(2)));
        assert_eq!((a["assets"]["large_image"].as_str(), a["assets"]["large_text"].as_str()), (Some(ICON), Some("1 game")));
        assert_eq!(a["buttons"].as_array().map(Vec::len), Some(1), "a button without an https link is left out");
        assert_eq!(a["buttons"][0]["url"], "https://discord.gg/mine");

        let idle = DiscordRpc { image: RpcImage::Game, ..Default::default() };
        assert_eq!(activity(&status(&[], &idle, name).unwrap(), 0)["assets"]["large_image"], "roalt", "no game: the logo");
        let none = DiscordRpc { image: RpcImage::None, ..Default::default() };
        let a = activity(&status(&[], &none, name).unwrap(), 0);
        assert!(a.get("assets").is_none() && a.get("type").is_none() && a.get("status_display_type").is_none());
        assert!(is_link("https://x.y/a.png") && !is_link("https://x.y/a b.png") && !is_link("javascript:alert(1)"));
    }
}
