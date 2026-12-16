#[cfg(windows)]
use std::io;
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
#[cfg(windows)]
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};
#[cfg(not(windows))]
use tokio::net::{UnixListener, UnixStream};
use uuid::Uuid;
#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, HLOCAL, LocalFree, SetHandleInformation};
#[cfg(windows)]
use windows::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
#[cfg(windows)]
use windows::Win32::Security::{GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser};
#[cfg(windows)]
use windows::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
#[cfg(windows)]
use windows::Win32::System::Threading::{CREATE_BREAKAWAY_FROM_JOB, DETACHED_PROCESS, GetCurrentProcess, OpenProcessToken};
#[cfg(windows)]
use windows::core::{HSTRING, PWSTR};

use crate::App;
use crate::model::McpAccess;

mod play;
mod tools;

pub const ARG: &str = "--mcp";
pub const START_ARG: &str = "--background";
const PROTOCOLS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
#[cfg(windows)]
const ERROR_PIPE_BUSY: i32 = 231;
const START_WAIT: Duration = Duration::from_secs(20);
const MAX_LABEL: usize = 40;
const DEFAULT_LABEL: &str = "AI agent";

pub struct Session {
    pub owner: Uuid,
    pub label: String,
}

fn pipe_name() -> String {
    let mut h = Sha256::new();
    #[cfg(windows)]
    let user = std::env::var("USERNAME").unwrap_or_default();
    #[cfg(not(windows))]
    let user = std::env::var("USER").unwrap_or_default();
    h.update(user);
    h.update([0]);
    h.update(std::env::var("ROALT_DATA_DIR").unwrap_or_default());
    let suffix = &hex::encode(h.finalize())[..16];
    #[cfg(windows)]
    {
        format!(r"\\.\pipe\roalt-mcp-{suffix}")
    }
    #[cfg(not(windows))]
    {
        let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_owned());
        format!("{dir}/roalt-mcp-{suffix}.sock")
    }
}

#[cfg(windows)]
pub fn spawn(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let name = pipe_name();
        let mut first = true;
        loop {
            let server = match listen(&name, first) {
                Ok(server) => server,
                Err(e) => {
                    log::warn!("AI agents (MCP) off: no pipe: {e}");
                    return;
                }
            };
            first = false;
            if let Err(e) = server.connect().await {
                log::warn!("AI agents (MCP): a connection failed: {e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            tauri::async_runtime::spawn(serve(app.clone(), server));
        }
    });
}

#[cfg(not(windows))]
pub fn spawn(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        use std::os::unix::fs::PermissionsExt;
        let path = pipe_name();
        let _ = std::fs::remove_file(&path);
        let listener = match UnixListener::bind(&path) {
            Ok(l) => l,
            Err(e) => {
                log::warn!("AI agents (MCP) off: could not bind socket {path}: {e}");
                return;
            }
        };
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    tauri::async_runtime::spawn(serve(app.clone(), stream));
                }
                Err(e) => {
                    log::warn!("AI agents (MCP): accept failed: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    });
}

#[cfg(windows)]
fn listen(name: &str, first: bool) -> io::Result<NamedPipeServer> {
    let sid = user_sid().ok_or_else(|| io::Error::other("the Windows user is unreadable"))?;
    let sddl = HSTRING::from(format!("D:P(A;;GA;;;{sid})"));
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl` is a valid string and `sd` receives a descriptor that LocalFree releases below.
    unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut sd, None) }.map_err(io::Error::other)?;
    let mut attrs = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd.0, bInheritHandle: false.into() };
    let mut opts = ServerOptions::new();
    opts.first_pipe_instance(first).reject_remote_clients(true);
    // SAFETY: `attrs` and the descriptor it points to outlive the call, which copies them into the pipe.
    let server = unsafe { opts.create_with_security_attributes_raw(name, (&raw mut attrs).cast()) };
    // SAFETY: frees the descriptor ConvertStringSecurityDescriptorToSecurityDescriptorW allocated.
    unsafe { LocalFree(Some(HLOCAL(sd.0))) };
    server
}

#[cfg(windows)]
fn user_sid() -> Option<String> {
    let mut token = HANDLE::default();
    // SAFETY: opens this process's own token for reading; closed below.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.ok()?;
    let mut len = 0u32;
    // SAFETY: a size query with no buffer; it fails by design and sets `len`.
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut len) };
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: `buf` holds `len` bytes, aligned for TOKEN_USER.
    let read = unsafe { GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr().cast()), len, &mut len) };
    // SAFETY: closes the token opened above.
    let _ = unsafe { CloseHandle(token) };
    read.ok()?;
    // SAFETY: the call above filled `buf` with a TOKEN_USER whose SID points inside `buf`.
    let user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
    let mut text = PWSTR::null();
    // SAFETY: `user.User.Sid` is valid while `buf` lives; `text` is freed with LocalFree.
    unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) }.ok()?;
    // SAFETY: `text` is the NUL-terminated string just allocated.
    let sid = unsafe { text.to_string() }.ok();
    // SAFETY: frees the string ConvertSidToStringSidW allocated.
    unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
    sid
}

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(app: AppHandle, pipe: S) {
    let mut session = Session { owner: Uuid::new_v4(), label: DEFAULT_LABEL.to_owned() };
    let (read, mut write) = tokio::io::split(pipe);
    let mut lines = BufReader::new(read).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let Some(reply) = handle(&app, &mut session, &line).await else { continue };
        let mut out = reply.to_string();
        out.push('\n');
        if write.write_all(out.as_bytes()).await.is_err() {
            break;
        }
    }
    crate::instances::remote_input::release_owner(session.owner);
    log::info!("AI agents (MCP): {} disconnected", session.label);
}

fn access(app: &AppHandle) -> McpAccess {
    app.state::<App>().db.settings().map(|v| v.mcp_access).unwrap_or_default()
}

async fn handle(app: &AppHandle, session: &mut Session, line: &str) -> Option<Value> {
    let Ok(msg) = serde_json::from_str::<Value>(line) else {
        return Some(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "Parse error" } }));
    };
    let id = msg.get("id")?.clone();
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
    let access = access(app);
    let result = match msg.get("method").and_then(Value::as_str).unwrap_or_default() {
        "initialize" => {
            session.label = label_of(&params);
            log::info!("AI agents (MCP): {} connected (access {access:?})", session.label);
            initialize(&params, access)
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools::listed(access) }),
        "tools/call" => tools::call(app, session, access, &params).await,
        _ => return Some(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "Method not found" } })),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn label_of(params: &Value) -> String {
    let name = params.pointer("/clientInfo/name").and_then(Value::as_str).unwrap_or_default();
    let name: String = name.chars().filter(|c| !c.is_control()).take(MAX_LABEL).collect();
    if name.trim().is_empty() { DEFAULT_LABEL.to_owned() } else { name.trim().to_owned() }
}

fn protocol(asked: Option<&str>) -> &'static str {
    PROTOCOLS.into_iter().find(|p| Some(*p) == asked).unwrap_or(PROTOCOLS[0])
}

fn initialize(params: &Value, access: McpAccess) -> Value {
    json!({
        "protocolVersion": protocol(params.get("protocolVersion").and_then(Value::as_str)),
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": "roalt", "version": env!("CARGO_PKG_VERSION") },
        "instructions": instructions(access),
    })
}

fn instructions(access: McpAccess) -> String {
    let level = match access {
        McpAccess::Off => return "AI agent access is off in RoALT. Ask the user to turn it on in RoALT Settings > Remote > AI agents, then reconnect.".to_owned(),
        McpAccess::Read => "read only: you can look but not change anything",
        McpAccess::Manage => "manage: you can launch, rejoin, move and close Roblox clients",
        McpAccess::Play => "play: you can also see a client's screen and send it clicks and keys",
    };
    format!(
        "RoALT runs several Roblox accounts on this PC. The user set your access to {level}. \
         Call `status` first: it lists accounts (by id) and running clients (by instance id). \
         Accounts whose status is \"challenged\" are locked by Roblox or need a human check; only the user can unlock them, so never retry them. \
         Clients the user put under Take control are theirs; leave them alone. \
         If the user changes your access level in RoALT, reconnect to see the new tools."
    )
}

pub fn bridge() -> i32 {
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("RoALT: {e}");
            return 1;
        }
    };
    let code = rt.block_on(async {
        let pipe = match connect().await {
            Ok(pipe) => pipe,
            Err(why) => {
                eprintln!("RoALT: {why}");
                return 1;
            }
        };
        let (mut from_app, mut to_app) = tokio::io::split(pipe);
        let (mut stdin, mut stdout) = (tokio::io::stdin(), tokio::io::stdout());
        tokio::select! {
            _ = tokio::io::copy(&mut stdin, &mut to_app) => {}
            _ = tokio::io::copy(&mut from_app, &mut stdout) => {}
        }
        0
    });
    rt.shutdown_background();
    code
}

#[cfg(windows)]
async fn connect() -> Result<NamedPipeClient, String> {
    let name = pipe_name();
    let until = Instant::now() + START_WAIT;
    let mut started = false;
    loop {
        match ClientOptions::new().open(&name) {
            Ok(pipe) => return Ok(pipe),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {}
            Err(_) if !started => {
                started = true;
                start_app()?;
            }
            Err(_) => {}
        }
        if Instant::now() >= until {
            return Err("RoALT didn't answer. Open RoALT and try again.".to_owned());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[cfg(not(windows))]
async fn connect() -> Result<UnixStream, String> {
    let path = pipe_name();
    let until = Instant::now() + START_WAIT;
    let mut started = false;
    loop {
        match UnixStream::connect(&path).await {
            Ok(stream) => return Ok(stream),
            Err(_) if !started => {
                started = true;
                start_app()?;
            }
            Err(_) => {}
        }
        if Instant::now() >= until {
            return Err("RoALT didn't answer. Open RoALT and try again.".to_owned());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[cfg(windows)]
fn start_app() -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let exe = std::env::current_exe().map_err(|e| format!("couldn't find RoALT: {e}"))?;
    for std in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: clears the inherit flag on this process's own standard handles; the app must not hold the agent's pipes open.
        let _ = unsafe { GetStdHandle(std).and_then(|h| SetHandleInformation(h, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0))) };
    }
    let spawn = |flags: u32| {
        std::process::Command::new(&exe).arg(START_ARG).creation_flags(flags).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
    };
    spawn(DETACHED_PROCESS.0 | CREATE_BREAKAWAY_FROM_JOB.0)
        .or_else(|_| spawn(DETACHED_PROCESS.0))
        .map(drop)
        .map_err(|e| format!("couldn't start RoALT: {e}"))
}

#[cfg(not(windows))]
fn start_app() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("couldn't find RoALT: {e}"))?;
    std::process::Command::new(&exe)
        .arg(START_ARG)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
        .map_err(|e| format!("couldn't start RoALT: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_asked_protocol_or_the_newest() {
        assert_eq!(protocol(Some("2025-03-26")), "2025-03-26");
        assert_eq!(protocol(Some("2099-01-01")), "2025-06-18");
        assert_eq!(protocol(None), "2025-06-18");
    }

    #[test]
    fn labels_are_short_and_clean() {
        assert_eq!(label_of(&json!({ "clientInfo": { "name": "Claude Desktop" } })), "Claude Desktop");
        assert_eq!(label_of(&json!({})), DEFAULT_LABEL);
        assert_eq!(label_of(&json!({ "clientInfo": { "name": "a\nb" } })), "ab");
        assert_eq!(label_of(&json!({ "clientInfo": { "name": "x".repeat(99) } })).len(), MAX_LABEL);
    }

    #[test]
    fn the_pipe_is_per_user_and_data_folder() {
        let name = pipe_name();
        #[cfg(windows)]
        assert!(name.starts_with(r"\\.\pipe\roalt-mcp-") && name.len() == r"\\.\pipe\roalt-mcp-".len() + 16);
        #[cfg(not(windows))]
        assert!(name.contains("roalt-mcp-") && name.ends_with(".sock"));
    }

    #[test]
    fn instructions_say_how_to_turn_it_on() {
        assert!(instructions(McpAccess::Off).contains("Settings > Remote"));
        assert!(instructions(McpAccess::Play).contains("status"));
    }

    #[cfg(windows)]
    #[test]
    fn the_current_user_has_a_sid() {
        assert!(user_sid().is_some_and(|s| s.starts_with("S-1-")));
    }
}
