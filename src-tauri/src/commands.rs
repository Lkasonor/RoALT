use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_clipboard_manager::ClipboardExt;

use crate::error::{AppError, Result};
use crate::model::*;
use crate::storage::{AccountMeta, NewAccount};
use crate::vault::backup::{self, BackupAccount, BackupGroup, BackupPayload};
use crate::vault::{Secret, cookie_aad, throttle};
use crate::roblox_api::types::{AuthenticatedUser, GameDetails, Holding, UserPresence};
use crate::{App, webview};

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn accounts_changed(app: &AppHandle) {
    let _ = app.emit("accounts://changed", ());
    app.state::<App>().remote.notify_accounts_changed();
    crate::tray::refresh(app);
}

// Tauri runs sync commands on the main thread: a wait on the DB lock would freeze the window.
#[tauri::command(async)]
pub fn vault_status(s: State<'_, App>) -> Result<VaultStatus> {
    Ok(VaultStatus {
        mode: s.vault.mode(),
        locked: s.vault.is_locked(),
        accounts: s.db.account_count()?,
        auto_lock_minutes: s.db.settings()?.auto_lock_minutes,
        has_recovery: s.db.recovery_record()?.is_some(),
    })
}

#[tauri::command]
pub async fn vault_unlock(app: AppHandle, s: State<'_, App>, password: String) -> Result<()> {
    let rec = s.db.vault_record()?.ok_or(AppError::Internal("vault record missing".into()))?;
    let handle = app.clone();
    let ((), failures) = throttle::attempt(&s.db, async move { blocking(move || handle.state::<App>().vault.unlock(&rec, &password)).await? }).await?;
    after_unlock(&app, &s, failures);
    Ok(())
}

fn after_unlock(app: &AppHandle, s: &App, failures: u32) {
    s.store_rotated_later();
    crate::tray::refresh(app);
    s.remote.notify_lock_state_changed();
    if failures > 0 {
        throttle::record(&s.db, SecurityEventKind::UnlockedAfterFailures, None, Some(&failures.to_string()));
        notice(app, true, crate::discord::vault_failures(failures));
        crate::discord::notify(app, crate::discord::Event::VaultFailures { count: failures });
    }
}

#[tauri::command]
pub async fn vault_recover(app: AppHandle, s: State<'_, App>, code: String, new_password: String) -> Result<String> {
    let handle = app.clone();
    let (new_code, failures) = throttle::attempt(&s.db, async {
        let recovery = s.db.recovery_record()?.ok_or(AppError::WrongPassword)?;
        blocking(move || -> Result<String> {
            let s = handle.state::<App>();
            let (rec, new_code, new_recovery) = crate::vault::recover(&recovery, &code, &new_password)?;
            s.db.save_vault_and_recovery(&rec, &new_recovery)?;
            crate::storage::drop_snapshots(&s.data_dir.join(crate::DB_FILE));
            s.vault.unlock(&rec, &new_password)?;
            Ok(new_code.expose().to_owned())
        })
        .await?
    })
    .await?;
    throttle::record(&s.db, SecurityEventKind::RecoveryUsed, None, None);
    after_unlock(&app, &s, failures);
    Ok(new_code)
}

#[tauri::command]
pub async fn vault_recovery_create(app: AppHandle, s: State<'_, App>, current_password: String) -> Result<String> {
    let rec = s.db.vault_record()?.ok_or(AppError::Internal("vault record missing".into()))?;
    if rec.mode != VaultMode::Master {
        return Err(AppError::Invalid(tr!("No master password is set.")));
    }
    let handle = app.clone();
    let (code, _) = throttle::attempt(&s.db, async move {
        blocking(move || -> Result<String> {
            let s = handle.state::<App>();
            s.vault.check_password(&rec, &current_password)?;
            let (code, recovery) = s.vault.seal_recovery()?;
            s.db.save_recovery_record(&recovery)?;
            crate::storage::drop_snapshots(&s.data_dir.join(crate::DB_FILE));
            Ok(code.expose().to_owned())
        })
        .await?
    })
    .await?;
    throttle::record(&s.db, SecurityEventKind::RecoveryCreated, None, None);
    Ok(code)
}

fn recovery_file_text(code: &str) -> Result<String> {
    let code = crate::vault::master::normalize_code(code).ok_or_else(not_a_code)?;
    Ok(tr!(
        "RoALT recovery code: {code}\n\nIf you forget your master password, press Forgot password? on the unlock screen and enter this code. \
         It works once, for this Windows user on this PC.\n\nAnyone who finds this file on this PC can open your vault. Keep it on a USB stick, \
         a phone or paper.\n",
        code = code.expose()
    ))
}

fn not_a_code() -> AppError {
    AppError::Invalid(tr!("That isn't a recovery code."))
}

#[tauri::command]
pub async fn vault_recovery_save(path: String, code: String) -> Result<()> {
    crate::vault::backup::write_atomic(Path::new(&path), recovery_file_text(&code)?.as_bytes())
}

#[tauri::command]
pub async fn vault_recovery_copy(app: AppHandle, s: State<'_, App>, code: String) -> Result<()> {
    let code = crate::vault::master::normalize_code(&code).ok_or_else(not_a_code)?;
    copy_secret(&app, &s, code)
}

#[tauri::command]
pub async fn vault_lock(app: AppHandle) -> Result<()> {
    if app.state::<App>().vault.mode() == VaultMode::Master {
        blocking(move || lock_vault_now(&app)).await?;
    }
    Ok(())
}

#[tauri::command]
pub async fn vault_set_mode(
    app: AppHandle,
    s: State<'_, App>,
    mode: VaultMode,
    current_password: Option<String>,
    new_password: Option<String>,
) -> Result<()> {
    let rec = s.db.vault_record()?.ok_or(AppError::Internal("vault record missing".into()))?;
    if rec.mode == VaultMode::Dpapi && mode == VaultMode::Master && crate::vault::hello_available().await {
        reauth(&app, &s, None, &tr!("Confirm it's you to set a master password.")).await?;
    }
    let event = match (rec.mode, mode) {
        (VaultMode::Dpapi, VaultMode::Master) => Some(SecurityEventKind::MasterSet),
        (VaultMode::Master, VaultMode::Master) => Some(SecurityEventKind::MasterChanged),
        (VaultMode::Master, VaultMode::Dpapi) => Some(SecurityEventKind::MasterRemoved),
        (VaultMode::Dpapi, VaultMode::Dpapi) => None,
    };
    let handle = app.clone();
    let set = blocking(move || -> Result<()> {
        let s = handle.state::<App>();
        if rec.mode == VaultMode::Dpapi && mode == VaultMode::Master {
            let (new_key, new_rec) = s.vault.prepare_master_rotation(new_password.as_deref())?;
            let cookies: Vec<(i64, Vec<u8>)> = s
                .db
                .all_account_cookies()?
                .into_iter()
                .map(|(id, user_id, blob)| Ok((id, s.vault.reencrypt_with_key(&new_key, &cookie_aad(user_id), &blob)?)))
                .collect::<Result<_>>()?;
            let favourites: Vec<(i64, Vec<u8>)> = s
                .db
                .favourites()?
                .into_iter()
                .map(|row| Ok((row.id, s.vault.reencrypt_with_key(&new_key, FAVOURITE_AAD, &row.target)?)))
                .collect::<Result<_>>()?;
            let values = [
                (crate::discord::KEY, crate::discord::reencrypt_webhook(&s, &new_key)?),
                (crate::autobackup::PASSWORD_KEY, crate::autobackup::reencrypt_password(&s, &new_key)?),
            ];
            s.db.commit_key_rotation(&new_rec, &cookies, &favourites, &values)?;
            s.vault.commit_rotation(new_key, VaultMode::Master);
        } else {
            let new_rec = s.vault.rewrap(&rec, mode, current_password.as_deref(), new_password.as_deref())?;
            s.db.save_vault_record(&new_rec)?;
            s.vault.set_mode(mode);
        }
        crate::storage::drop_snapshots(&s.data_dir.join(crate::DB_FILE));
        Ok(())
    });
    throttle::attempt(&s.db, async move { set.await? }).await?;
    if let Some(kind) = event {
        throttle::record(&s.db, kind, None, None);
    }
    crate::tray::refresh(&app);
    Ok(())
}

#[tauri::command]
pub fn app_activity(s: State<'_, App>) {
    s.vault.touch();
}

#[tauri::command(async)]
pub fn accounts_list(s: State<'_, App>) -> Result<Vec<AccountSummary>> {
    s.db.accounts()
}

fn normalize_cookie(raw: &str) -> Result<Secret> {
    let v = raw.trim().trim_matches(|c| c == '"' || c == '\'').trim();
    let v = v.strip_prefix(".ROBLOSECURITY=").unwrap_or(v).trim_end_matches(';').trim();
    if v.is_empty() || v.len() > 8192 || !v.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(AppError::Invalid(tr!("That doesn't look like a .ROBLOSECURITY cookie.")));
    }
    Ok(Secret::new(v))
}

async fn add_account(app: &AppHandle, s: &App, cookie: Secret) -> Result<AccountSummary> {
    let (user, rotated): (AuthenticatedUser, _) = s.api.authenticated_user(0, &cookie).await?;
    let cookie = rotated.unwrap_or(cookie);
    let blob = s.vault.encrypt(&cookie_aad(user.id), cookie.expose().as_bytes())?;
    let id = s.db.upsert_account(&NewAccount {
        user_id: user.id,
        username: &user.name,
        display_name: &user.display_name,
        cookie: &blob,
        status: AccountStatus::Valid,
        checked_at: Some(now_ms()),
    })?;
    accounts_changed(app);
    s.db.account(id)
}

#[tauri::command]
pub async fn account_add_cookie(app: AppHandle, s: State<'_, App>, cookie: String) -> Result<AccountSummary> {
    unlocked(&s)?;
    add_account(&app, &s, normalize_cookie(&cookie)?).await
}

#[tauri::command]
pub async fn account_add_login(app: AppHandle, s: State<'_, App>, username: Option<String>, password: Option<String>) -> Result<AccountSummary> {
    unlocked(&s)?;
    let fill = match (username, password.map(Secret::new)) {
        (None, None) => None,
        (Some(username), Some(password)) => Some(login_fill(username, password)?),
        _ => return Err(AppError::Invalid(tr!("Give both a username and a password, or neither."))),
    };
    let cookie = webview::capture_login(&app, &s.data_dir, fill.as_ref()).await?;
    let a = add_account(&app, &s, cookie).await?;
    s.db.set_refreshed(a.id, now_ms())?;
    s.db.account(a.id)
}

#[tauri::command]
pub async fn account_sign_in_again(app: AppHandle, s: State<'_, App>, id: i64) -> Result<AccountSummary> {
    unlocked(&s)?;
    let a = s.db.account(id)?;
    let fill = webview::LoginFill { username: a.username.clone(), password: Secret::new("") };
    let cookie = webview::capture_login(&app, &s.data_dir, Some(&fill)).await?;
    let (u, rotated) = s.api.authenticated_user(0, &cookie).await?;
    resign_target(a.user_id, &a.username, &u)?;
    s.save_cookie(id, &rotated.unwrap_or(cookie))?;
    let now = now_ms();
    s.db.set_status(id, AccountStatus::Valid, now, Some(&u.name), Some(&u.display_name))?;
    s.db.set_refreshed(id, now)?;
    accounts_changed(&app);
    s.db.account(id)
}

fn resign_target(user_id: i64, username: &str, u: &AuthenticatedUser) -> Result<()> {
    if u.id == user_id {
        return Ok(());
    }
    Err(AppError::Invalid(tr!("That signed in as {got}, not {want}. Nothing was changed.", got = u.name, want = username)))
}

fn login_fill(username: String, password: Secret) -> Result<webview::LoginFill> {
    let name = username.trim();
    if name.is_empty() || name.chars().count() > 254 || name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(AppError::Invalid(tr!("That isn't a Roblox username: use 1 to 254 characters without spaces.")));
    }
    let len = password.expose().chars().count();
    if len == 0 || len > 256 {
        return Err(AppError::Invalid(tr!("The password must be 1 to 256 characters.")));
    }
    Ok(webview::LoginFill { username: name.to_owned(), password })
}

#[tauri::command]
pub fn account_login_cancel(app: AppHandle) {
    webview::close_login(&app);
}

const COOKIE_MARK: &str = "_|WARNING:-DO-NOT-SHARE-THIS.";

fn find_cookies(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let mut rest = line;
        while let Some(at) = rest.find(COOKIE_MARK) {
            let tail = &rest[at..];
            // The warning ends with "|_"; the value proper starts after it.
            let body = tail.find("|_").map_or(COOKIE_MARK.len(), |i| i + 2);
            let end = tail[body..].find(|c: char| !c.is_ascii_graphic() || "\"';,:".contains(c)).map_or(tail.len(), |i| body + i);
            let c = &tail[..end];
            if end > body && !out.iter().any(|o| o == c) {
                out.push(c.to_owned());
            }
            rest = &tail[end..];
        }
    }
    out
}

async fn import_cookies(app: &AppHandle, s: &App, cookies: Vec<(Secret, ImportExtras)>) -> Result<ImportReport> {
    let mut report = ImportReport::default();
    let before: Vec<i64> = s.db.accounts()?.iter().map(|a| a.id).collect();
    for (i, (cookie, extras)) in cookies.into_iter().enumerate() {
        if i > 0 {
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        match add_account(app, s, cookie).await {
            Ok(a) => {
                if before.contains(&a.id) { report.updated += 1 } else { report.added += 1 }
                let patch = AccountPatch {
                    alias: Some(extras.alias.chars().take(64).collect()).filter(|v: &String| !v.trim().is_empty()),
                    notes: Some(extras.notes.chars().take(2000).collect()).filter(|v: &String| !v.trim().is_empty()),
                    ..Default::default()
                };
                if (patch.alias.is_some() || patch.notes.is_some()) && let Err(e) = s.db.update_account(a.id, &patch) {
                    log::warn!("import: details of account {} not kept: {e}", a.id);
                }
                let group: String = extras.group.trim().chars().take(64).collect();
                if !group.is_empty()
                    && let Err(e) = s.db.group_by_name_or_create(&group, None).and_then(|g| {
                        let mut ids = a.group_ids.clone();
                        if !ids.contains(&g) {
                            ids.push(g);
                        }
                        s.db.set_account_groups(a.id, &ids)
                    })
                {
                    log::warn!("import: group of account {} not kept: {e}", a.id);
                }
            }
            Err(AppError::Locked) => return Err(AppError::Locked),
            Err(e) => {
                log::info!("import: entry #{} was refused: {e}", i + 1);
                report.failed += 1;
                let who = if !extras.alias.trim().is_empty() {
                    extras.alias.trim().to_owned()
                } else {
                    tr!("Line {n}", n = i + 1)
                };
                report.failures.push(format!("{who}: {}", e.message()));
            }
        }
    }
    accounts_changed(app);
    Ok(report)
}

#[derive(Default)]
struct ImportExtras {
    alias: String,
    notes: String,
    group: String,
}

#[tauri::command]
pub async fn accounts_import_cookies(app: AppHandle, s: State<'_, App>, text: String) -> Result<ImportReport> {
    unlocked(&s)?;
    let found = find_cookies(&text);
    if found.is_empty() {
        return Err(AppError::Invalid(tr!("No .ROBLOSECURITY cookies found. Each starts with _|WARNING:-DO-NOT-SHARE-THIS.")));
    }
    let total = text.matches(COOKIE_MARK).count();
    let cookies = found.iter().map(|c| normalize_cookie(c).map(|c| (c, ImportExtras::default()))).collect::<Result<Vec<_>>>()?;
    let mut report = import_cookies(&app, &s, cookies).await?;
    report.skipped = total.saturating_sub(found.len()) as u32;
    Ok(report)
}

/// ic3w0lf22/Roblox-Account-Manager, AccountManager.cs.
const RAM_ENTROPY: &[u8] = b"ROBLOX ACCOUNT MANAGER | :) | BROUGHT TO YOU BUY ic3w0lf";
/// Starts a RAM file saved with its own password (libsodium).
const RAM_HEADER: &[u8] = b"Roblox Account Manager created by ic3w0lf22 @ github.com .......";

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RamAccount {
    #[serde(default)]
    security_token: Option<String>,
    #[serde(default)]
    alias: Option<String>,
    #[serde(default)]
    description: Option<String>,
    /// RAM's own default for no group is "Default" (Account.cs).
    #[serde(default)]
    group: Option<String>,
}

fn ram_accounts(json: &[u8]) -> Result<Vec<(Option<String>, ImportExtras)>> {
    let list: Vec<RamAccount> = serde_json::from_slice(json.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(json))
        .map_err(|e| {
            log::debug!("RAM AccountData.json unreadable: {:?} at {}:{}", e.classify(), e.line(), e.column());
            AppError::Invalid(tr!("That isn't a Roblox Account Manager AccountData.json."))
        })?;
    Ok(list
        .into_iter()
        .map(|a| {
            let cookie = a.security_token.filter(|t| !t.trim().is_empty());
            let group = a.group.filter(|g| g.trim() != "Default").unwrap_or_default();
            (cookie, ImportExtras { alias: a.alias.unwrap_or_default(), notes: a.description.unwrap_or_default(), group })
        })
        .collect())
}

#[tauri::command]
pub async fn accounts_import_ram(app: AppHandle, s: State<'_, App>, path: String) -> Result<ImportReport> {
    unlocked(&s)?;
    let meta = std::fs::metadata(&path).map_err(|e| {
        log::warn!("could not read RAM file metadata: {e}");
        AppError::Invalid(tr!("RoALT couldn't read that file."))
    })?;
    if meta.len() > 32 * 1024 * 1024 {
        return Err(AppError::Invalid(tr!("That file is too big to be an AccountData.json.")));
    }
    let data = zeroize::Zeroizing::new(std::fs::read(&path).map_err(|e| {
        log::warn!("could not read RAM file: {e}");
        AppError::Invalid(tr!("RoALT couldn't read that file."))
    })?);
    if data.starts_with(RAM_HEADER) {
        return Err(AppError::Invalid(tr!(
            "This file is locked with a Roblox Account Manager password. Remove the password in Roblox Account Manager, then import again."
        )));
    }
    let entries = match crate::vault::unprotect_with(&data, RAM_ENTROPY).inspect_err(|e| log::debug!("RAM file not DPAPI-readable: {e}")) {
        Ok(plain) => ram_accounts(&plain)?,
        Err(_) if data.trim_ascii_start().starts_with(b"[") || data.starts_with(b"\xEF\xBB\xBF") => ram_accounts(&data)?,
        Err(_) => {
            return Err(AppError::Invalid(tr!(
                "RoALT couldn't decrypt this file. It must come from Roblox Account Manager on this PC, signed in as the same Windows user."
            )));
        }
    };
    let mut cookies = Vec::new();
    let mut failed = 0;
    for (cookie, extras) in entries {
        match cookie.as_deref().map(normalize_cookie) {
            Some(Ok(c)) => cookies.push((c, extras)),
            _ => failed += 1,
        }
    }
    if failed > 0 {
        log::debug!("RAM import: {failed} entries with a blank or malformed cookie");
    }
    let mut report = import_cookies(&app, &s, cookies).await?;
    report.failed += failed;
    Ok(report)
}

pub(crate) fn unlocked(s: &App) -> Result<()> {
    if s.vault.is_locked() { Err(AppError::Locked) } else { Ok(()) }
}

fn not_too_many(ids: &[i64]) -> Result<()> {
    if ids.len() > 20_000 { Err(AppError::Internal("too many ids".into())) } else { Ok(()) }
}

#[tauri::command]
pub fn account_update(app: AppHandle, s: State<'_, App>, id: i64, mut patch: AccountPatch) -> Result<AccountSummary> {
    unlocked(&s)?;
    if let Some(p) = patch.profile.take() {
        crate::performance::check(&p, &s.db.settings()?)?;
        patch.profile = Some(crate::performance::per_client(p));
    }
    if let Some(a) = &patch.launch_args {
        crate::launcher::launch_args(a)?;
    }
    if let Some(f) = patch.fps_cap {
        check_fps(f)?;
    }
    if let Some(f) = &patch.custom_flags {
        crate::launcher::flags::check(f)?;
    }
    s.db.update_account(id, &patch)?;
    accounts_changed(&app);
    s.db.account(id)
}

#[tauri::command]
pub fn accounts_reorder(app: AppHandle, s: State<'_, App>, ids: Vec<i64>) -> Result<()> {
    unlocked(&s)?;
    not_too_many(&ids)?;
    s.db.reorder_accounts(&ids)?;
    accounts_changed(&app);
    Ok(())
}

#[tauri::command]
pub async fn accounts_remove(app: AppHandle, ids: Vec<i64>) -> Result<()> {
    blocking(move || -> Result<()> {
        let s = app.state::<App>();
        unlocked(&s)?;
        not_too_many(&ids)?;
        s.db.remove_accounts(&ids)?;
        accounts_changed(&app);
        let dir = s.data_dir.clone();
        std::thread::spawn(move || ids.into_iter().for_each(|id| webview::remove_account_profile(&app, &dir, id)));
        Ok(())
    })
    .await?
}

#[tauri::command]
pub async fn accounts_validate(app: AppHandle, s: State<'_, App>, ids: Option<Vec<i64>>) -> Result<Vec<AccountSummary>> {
    validate_accounts(&app, &s, ids).await
}

pub(crate) async fn validate_accounts(app: &AppHandle, s: &App, ids: Option<Vec<i64>>) -> Result<Vec<AccountSummary>> {
    use futures_util::StreamExt;
    let ids = match ids {
        Some(ids) => ids,
        None => s.db.account_ids()?,
    };
    let stop = AtomicBool::new(false);
    let checked: Vec<Checked> = futures_util::stream::iter(ids).map(|id| validate_one(app, s, id, &stop)).buffer_unordered(VALIDATE_AT_ONCE).collect().await;
    let (mut answered, mut last_err) = (0, None);
    for c in checked {
        match c {
            Checked::Hard(e) => {
                accounts_changed(app);
                return Err(e);
            }
            Checked::Answered => answered += 1,
            Checked::Failed(e) => last_err = Some(e),
            Checked::Skipped => {}
        }
    }
    accounts_changed(app);
    match last_err {
        Some(e) if answered == 0 => Err(e),
        _ => s.db.accounts(),
    }
}

const VALIDATE_AT_ONCE: usize = 4;

enum Checked {
    Skipped,
    Answered,
    Failed(AppError),
    Hard(AppError),
}

async fn validate_one(app: &AppHandle, s: &App, id: i64, stop: &AtomicBool) -> Checked {
    if stop.load(Ordering::Relaxed) {
        return Checked::Skipped;
    }
    check_one(app, s, id).await.unwrap_or_else(|e| {
        stop.store(true, Ordering::Relaxed);
        Checked::Hard(e)
    })
}

async fn check_one(app: &AppHandle, s: &App, id: i64) -> Result<Checked> {
    let (user_id, blob) = match s.db.account_cookie(id) {
        Err(AppError::NotFound) => return Ok(Checked::Skipped),
        r => r?,
    };
    let cookie = s
        .vault
        .decrypt_secret(&cookie_aad(user_id), &blob)
        .inspect_err(|e| log::warn!("could not decrypt the cookie of account {id}: {e}"))?;
    let now = now_ms();
    let before = s.db.account(id).ok();
    let was = before.as_ref().map(|a| a.status);
    let banned = before.as_ref().is_some_and(|a| a.standing == Standing::Banned);
    let stored = match s.api.authenticated_user(id, &cookie).await {
        Ok((u, _)) if u.id == user_id => {
            if was == Some(AccountStatus::Challenged) {
                account_unlocked(app, id);
            }
            let r = s.db.set_status(id, AccountStatus::Valid, now, Some(&u.name), Some(&u.display_name));
            if r.is_ok() {
                update_standing(app, s, id, &cookie, before.map_or(Standing::Unknown, |a| a.standing)).await;
            }
            r
        }
        Ok(_) => s.db.set_status(id, AccountStatus::Invalid, now, None, None),
        Err(AppError::CookieInvalid | AppError::BoundSessionRequired) => {
            s.db.set_status(id, AccountStatus::Invalid, now, None, None)
        }
        Err(AppError::Challenge) if !banned => s.db.set_status(id, AccountStatus::Challenged, now, None, None),
        Err(e) => {
            log::warn!("could not validate account {id}: {e}");
            return Ok(Checked::Failed(e));
        }
    };
    match stored {
        Err(AppError::NotFound) => return Ok(Checked::Skipped),
        r => r?,
    }
    if let Ok(a) = s.db.account(id)
        && a.status != AccountStatus::Valid
        && was.is_some_and(|w| w != a.status)
    {
        record_sign_in(app, id, a.status);
    }
    Ok(Checked::Answered)
}

async fn update_standing(app: &AppHandle, s: &App, id: i64, cookie: &Secret, was: Standing) {
    let v = match s.api.not_approved(id, cookie).await {
        Ok(v) => v,
        Err(e) => return log::debug!("could not read the standing of account {id}: {e}"),
    };
    let (standing, until) = crate::roblox_api::standing_of(&v, now_ms());
    if standing != was {
        log::info!("account {id} standing {was:?} -> {standing:?} ({})", v["punishmentTypeDescription"]);
    }
    if let Err(e) = s.db.set_standing(id, standing, until) {
        return log::warn!("could not store the standing of account {id}: {e}");
    }
    if standing.worsened_from(was) {
        crate::discord::standing(app, id, standing, until);
    }
}

pub(crate) enum SessionOp {
    Refresh,
    SignOutOthers,
}

#[tauri::command]
pub async fn accounts_sign_out_others(app: AppHandle, s: State<'_, App>, ids: Vec<i64>, password: Option<String>) -> Result<SignOutReport> {
    unlocked(&s)?;
    not_too_many(&ids)?;
    swap_blocked(webview::browsing(&app), false)?;
    if s.vault.mode() == VaultMode::Master {
        reauth(&app, &s, password, "").await?;
    }
    let mut report = SignOutReport::default();
    for (i, id) in ids.into_iter().enumerate() {
        if i > 0 {
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        unlocked(&s)?;
        s.vault.touch();
        let Ok(name) = s.db.account(id).map(|a| a.username) else { continue };
        if has_client(&s, id) {
            report.skipped.push(name);
            continue;
        }
        match swap_session(&app, &s, id, SessionOp::SignOutOthers).await {
            Ok(()) => report.done += 1,
            Err(AppError::Locked) => return Err(AppError::Locked),
            Err(e) => report.failed.push(format!("{name}: {}", e.message())),
        }
    }
    Ok(report)
}

fn has_client(s: &App, id: i64) -> bool {
    s.tracker.list().iter().any(|i| i.account_id == id && i.state != InstanceState::Exited)
}

pub(crate) async fn swap_session(app: &AppHandle, s: &App, id: i64, op: SessionOp) -> Result<()> {
    unlocked(s)?;
    swap_blocked(webview::browsing(app), has_client(s, id))?;
    let _claim = s.tracker.claim(id).ok_or_else(client_running)?;
    let (user_id, blob) = s.db.account_cookie(id)?;
    s.db.set_cookie(id, &blob)?;
    let old = s.vault.decrypt_secret(&cookie_aad(user_id), &blob)?;
    let fresh = match op {
        SessionOp::Refresh => s.api.refresh_session(&old).await,
        SessionOp::SignOutOthers => s.api.sign_out_others(&old).await,
    };
    let done = match fresh {
        Ok(fresh) => {
            save_swapped(s, id, &fresh).await?;
            s.db.set_refreshed(id, now_ms())?;
            confirm_swapped(s, id, user_id, &fresh).await
        }
        Err(e) => Err(e),
    };
    if let Err(e) = &done {
        log::info!("session swap of account {id} failed: {e}");
        let _ = validate_accounts(app, s, Some(vec![id])).await;
    }
    accounts_changed(app);
    done
}

fn swap_blocked(browsing: bool, live_client: bool) -> Result<()> {
    if browsing {
        return Err(AppError::Wait(tr!("Close Browse and the Roblox sign-in window first.")));
    }
    if live_client {
        return Err(client_running());
    }
    Ok(())
}

fn client_running() -> AppError {
    AppError::Invalid(tr!("it already has a client running"))
}

async fn save_swapped(s: &App, id: i64, fresh: &Secret) -> Result<()> {
    let mut tries = 1;
    loop {
        match s.save_cookie(id, fresh) {
            Ok(()) => return Ok(()),
            Err(e) if tries < 3 => log::warn!("could not store the new cookie of account {id}, retrying: {e}"),
            Err(e) => {
                log::error!("new cookie of account {id} not stored, kept until the next unlock: {e}");
                s.rotated_later.lock().unwrap_or_else(|e| e.into_inner()).push((id, fresh.clone()));
                return Err(e);
            }
        }
        tries += 1;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn confirm_swapped(s: &App, id: i64, user_id: i64, fresh: &Secret) -> Result<()> {
    let (u, _) = s.api.authenticated_user(id, fresh).await?;
    if u.id != user_id {
        return Err(AppError::CookieInvalid);
    }
    s.db.set_status(id, AccountStatus::Valid, now_ms(), Some(&u.name), Some(&u.display_name))
}

async fn reauth(app: &AppHandle, s: &App, password: Option<String>, prompt: &str) -> Result<()> {
    match s.vault.mode() {
        VaultMode::Master => {
            let rec = s.db.vault_record()?.ok_or(AppError::Internal("vault record missing".into()))?;
            let pw = password.ok_or(AppError::WrongPassword)?;
            let handle = app.clone();
            throttle::attempt(&s.db, async move { blocking(move || handle.state::<App>().vault.check_password(&rec, &pw)).await? }).await.map(|_| ())
        }
        VaultMode::Dpapi => {
            let window = app.get_webview_window("main").ok_or(AppError::Internal("no main window".into()))?;
            crate::vault::windows_hello(&window, prompt).await
        }
    }
}

fn reveal_prompt() -> String {
    tr!("Confirm it's you to reveal a Roblox cookie.")
}

pub(crate) fn record_cookie_error(app: &AppHandle, s: &App, id: i64, e: &AppError) -> Result<bool> {
    let before = s.db.account(id).ok();
    let status = match e {
        AppError::CookieInvalid | AppError::BoundSessionRequired => AccountStatus::Invalid,
        AppError::Challenge if before.as_ref().is_some_and(|a| a.standing == Standing::Banned) => return Ok(false),
        AppError::Challenge => AccountStatus::Challenged,
        _ => return Ok(false),
    };
    log::info!("account {id} marked {status:?}: {e}");
    let news = before.is_some_and(|a| a.status != status);
    s.db.set_status(id, status, now_ms(), None, None)?;
    accounts_changed(app);
    if news {
        record_sign_in(app, id, status);
    }
    Ok(true)
}

fn account_unlocked(app: &AppHandle, id: i64) {
    crate::instances::rejoin::unlocked(id);
    crate::activity::record(app, Some(id), None, ActivityKind::Unlocked, None);
}

pub(crate) fn client_sign_in(app: &AppHandle, s: &App, id: i64, passed: bool) {
    let (from, to) = if passed { (AccountStatus::Challenged, AccountStatus::Valid) } else { (AccountStatus::Valid, AccountStatus::Challenged) };
    match s.db.account(id) {
        Ok(a) if a.status == from && a.standing != Standing::Banned => {}
        _ => return,
    }
    log::info!("account {id} marked {to:?}: its client {}", if passed { "reached a game" } else { "got a human check" });
    match s.db.set_status(id, to, now_ms(), None, None) {
        Ok(()) => accounts_changed(app),
        Err(e) => log::warn!("could not mark account {id} {to:?}: {e}"),
    }
}

fn record_sign_in(app: &AppHandle, id: i64, status: AccountStatus) {
    let note = if status == AccountStatus::Challenged { crate::instances::challenged() } else { tr!("The saved sign-in no longer works. Sign in again") };
    crate::activity::record(app, Some(id), None, ActivityKind::SignIn, Some(&note));
    crate::discord::sign_in(app, id, note);
}

pub(crate) fn stored_cookie(s: &App, id: i64) -> Result<Secret> {
    let (user_id, blob) = s.db.account_cookie(id)?;
    s.vault.decrypt_secret(&cookie_aad(user_id), &blob)
}

#[tauri::command]
pub async fn account_reveal_cookie(app: AppHandle, s: State<'_, App>, id: i64, password: Option<String>) -> Result<String> {
    reauth(&app, &s, password, &reveal_prompt()).await?;
    let cookie = stored_cookie(&s, id)?.expose().to_owned();
    throttle::record(&s.db, SecurityEventKind::CookieRevealed, Some(id), None);
    Ok(cookie)
}

#[tauri::command]
pub async fn account_copy_cookie(app: AppHandle, s: State<'_, App>, id: i64, password: Option<String>) -> Result<()> {
    reauth(&app, &s, password, &reveal_prompt()).await?;
    copy_secret(&app, &s, stored_cookie(&s, id)?)?;
    throttle::record(&s.db, SecurityEventKind::CookieCopied, Some(id), None);
    Ok(())
}

fn copy_secret(app: &AppHandle, s: &App, secret: Secret) -> Result<()> {
    let secs = s.db.settings()?.clipboard_clear_seconds.max(5);
    app.clipboard().write_secret(secret.expose().to_owned()).map_err(|e| AppError::Internal(e.to_string()))?;
    *s.copied.lock().unwrap_or_else(|e| e.into_inner()) = Some(secret);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(secs as u64)).await;
        clear_copied_cookie(&app);
    });
    Ok(())
}

pub fn clear_copied_cookie(app: &AppHandle) {
    let s = app.state::<App>();
    let Some(cookie) = s.copied.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
    match app.clipboard().read_text() {
        Ok(t) if t == cookie.expose() => {
            if let Err(e) = app.clipboard().clear() {
                log::warn!("could not clear the copied cookie from the clipboard: {e}");
            }
        }
        Ok(_) => {}
        Err(e) => log::warn!("could not read the clipboard to clear the copied cookie: {e}"),
    }
}

#[tauri::command]
pub async fn accounts_export_cookies(app: AppHandle, s: State<'_, App>, account_ids: Option<Vec<i64>>, password: Option<String>) -> Result<CookieExport> {
    reauth(&app, &s, password, &tr!("Confirm it's you to export Roblox cookies.")).await?;
    let mut found = Vec::new();
    let mut skipped = 0u32;
    for a in s.db.accounts()?.into_iter().filter(|a| account_ids.as_ref().is_none_or(|ids| ids.contains(&a.id))) {
        match stored_cookie(&s, a.id) {
            Ok(cookie) => found.push((a.username, cookie)),
            Err(e @ AppError::Locked) => return Err(e),
            Err(e) => {
                log::warn!("cookie export: account {} skipped: {e}", a.id);
                skipped += 1;
            }
        }
    }
    if found.is_empty() {
        return Err(crate::cookie_export::none_to_export());
    }
    let path = crate::cookie_export::write(&s.data_dir, &crate::cookie_export::lines(&found))?;
    log::info!("cookie export: {} account(s) written, {skipped} skipped", found.len());
    throttle::record(&s.db, SecurityEventKind::CookiesExported, None, Some(&found.len().to_string()));
    reveal(&app, &path);
    let forget = path.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(crate::cookie_export::DELETE_AFTER).await;
        crate::cookie_export::forget(&forget);
    });
    Ok(CookieExport {
        path: path.display().to_string(),
        count: found.len() as u32,
        skipped,
        deletes_at: now_ms() + crate::cookie_export::DELETE_AFTER.as_millis() as i64,
    })
}

#[tauri::command]
pub fn cookie_export_delete() -> u32 {
    crate::cookie_export::delete_all() as u32
}

#[tauri::command]
pub fn cookie_export_reveal(app: AppHandle) -> Result<()> {
    let path = crate::cookie_export::newest().ok_or_else(|| AppError::Invalid(tr!("The exported file is gone.")))?;
    reveal(&app, &path);
    Ok(())
}

fn reveal(app: &AppHandle, path: &std::path::Path) {
    use tauri_plugin_opener::OpenerExt;
    if let Err(e) = app.opener().reveal_item_in_dir(path) {
        log::warn!("could not show {} in Explorer: {e}", path.display());
    }
}

const HEADSHOT_TTL_MS: i64 = 6 * 60 * 60 * 1000;

fn presence_of(p: UserPresence) -> Presence {
    Presence {
        kind: PresenceKind::from_code(p.user_presence_type),
        last_location: p.last_location,
        place_id: p.place_id,
        root_place_id: p.root_place_id,
        universe_id: p.universe_id,
        game_id: p.game_id,
    }
}

#[tauri::command(async)]
pub fn accounts_robux(s: State<'_, App>) -> Result<Vec<(i64, i64)>> {
    let robux = |json: &str| serde_json::from_str::<serde_json::Value>(json).ok()?.get("robux")?.as_i64();
    Ok(s.db.accounts_cached("info:", None)?.into_iter().filter_map(|(id, _, cached)| Some((id, robux(&cached?.0)?))).collect())
}

#[tauri::command]
pub async fn account_info(app: AppHandle, s: State<'_, App>, id: i64, refresh: bool) -> Result<AccountInfo> {
    let a = s.db.account(id)?;
    let key = format!("info:{}", a.user_id);
    let ttl = s.db.settings()?.cache_minutes as i64 * 60_000;
    if !refresh
        && let Some((json, _)) = s.db.cache_get(&key, ttl, now_ms())?
        && let Ok(mut info) = serde_json::from_str::<AccountInfo>(&json).inspect_err(|e| {
            log::debug!("cached info of account {id} unreadable: {:?} at {}:{}", e.classify(), e.line(), e.column())
        })
    {
        if now_ms() - info.fetched_at > 60_000
            && let Ok(rows) = s.api.presence(id, &stored_cookie(&s, id)?, &[a.user_id]).await
        {
            info.presence = rows.into_iter().find(|p| p.user_id == a.user_id).map(presence_of);
        }
        return Ok(info);
    }
    let cookie = stored_cookie(&s, id)?;
    let uid = a.user_id;
    let one = [uid];
    let (details, heads, robux, premium, plus, counts, presence, email, two_step, pin, phone, age) = tokio::join!(
        s.api.user_details(id, Some(&cookie), uid),
        s.api.headshots(&one),
        s.api.robux(id, &cookie),
        s.api.premium(id, &cookie, uid),
        s.api.plus(&one),
        s.api.social_counts(uid),
        s.api.presence(id, &cookie, &one),
        s.api.email_verified(id, &cookie),
        s.api.two_step_methods(id, &cookie, uid),
        s.api.pin_enabled(id, &cookie),
        s.api.phone_verified(id, &cookie),
        async { if crate::roblox_api::endpoints::AGE_VERIFIED_ON { Some(s.api.age_checked(id, &cookie).await) } else { None } },
    );
    let mut unavailable = Vec::new();
    let mut asked = 0;
    let mut part = |name: &str, ok: bool| {
        asked += 1;
        if !ok {
            unavailable.push(name.to_owned());
        }
    };
    part("profile", details.is_ok());
    part("avatar", heads.as_ref().is_ok_and(|h| h.contains_key(&uid)));
    part("robux", robux.is_ok());
    part("friends", counts.is_ok());
    part("presence", presence.as_ref().is_ok_and(|p| !p.is_empty()));
    part("email", email.is_ok());
    part("2-step", two_step.is_ok());
    part("pin", pin.is_ok());
    part("phone", phone.is_ok());
    if let Some(age) = &age {
        part("age", age.is_ok());
    }
    let subscription = match (plus.as_ref().ok().and_then(|p| p.get(&uid).copied()), premium.as_ref().ok().copied()) {
        (Some(true), _) => Some(Subscription::Plus),
        (_, Some(true)) => Some(Subscription::Premium),
        (Some(false), _) => Some(Subscription::None),
        (None, _) => None,
    };
    part("subscription", subscription.is_some());

    let robux = match robux {
        Ok(r) => Some(r),
        Err(e) => {
            if record_cookie_error(&app, &s, id, &e)? || unavailable.len() == asked {
                return Err(e);
            }
            None
        }
    };
    let details = details.ok();
    let counts = counts.ok();
    let info = AccountInfo {
        account_id: id,
        user_id: uid,
        username: details.as_ref().map_or(a.username.clone(), |d| d.name.clone()),
        display_name: details.as_ref().map_or(a.display_name.clone(), |d| d.display_name.clone()),
        description: details.as_ref().map(|d| d.description.clone()).unwrap_or_default(),
        created: details.as_ref().and_then(|d| d.created.clone()),
        is_banned: details.as_ref().is_some_and(|d| d.is_banned),
        verified_badge: details.as_ref().is_some_and(|d| d.has_verified_badge),
        headshot_url: heads.ok().and_then(|mut h| h.remove(&uid)),
        robux,
        subscription,
        friends: counts.map(|c| c.friends),
        followers: counts.map(|c| c.followers),
        following: counts.map(|c| c.following),
        email_verified: email.ok(),
        two_step_methods: two_step.ok(),
        pin_enabled: pin.ok(),
        phone_verified: phone.ok(),
        age_checked: age.and_then(Result::ok),
        presence: presence.ok().and_then(|p| p.into_iter().find(|p| p.user_id == uid)).map(presence_of),
        fetched_at: now_ms(),
        unavailable,
    };
    let json = serde_json::to_string(&info).map_err(|e| AppError::Internal(e.to_string()))?;
    s.db.cache_put(&key, &json, info.fetched_at)?;
    if let Some(url) = &info.headshot_url {
        s.db.cache_put(&format!("headshot:{uid}"), url, info.fetched_at)?;
    }
    Ok(info)
}

#[tauri::command(async)]
pub fn account_info_cached(s: State<'_, App>, id: i64) -> Result<Option<AccountInfo>> {
    unlocked(&s)?;
    let user_id = s.db.account(id)?.user_id;
    let Some((json, _)) = s.db.cache_get(&format!("info:{user_id}"), i64::MAX / 2, now_ms())? else { return Ok(None) };
    Ok(serde_json::from_str(&json).ok())
}

#[tauri::command]
pub async fn accounts_headshots(s: State<'_, App>) -> Result<Vec<Headshot>> {
    let now = now_ms();
    let mut out = Vec::new();
    let mut missing = Vec::new();
    for (account_id, user_id, cached) in s.db.accounts_cached("headshot:", None)? {
        match cached.filter(|(_, at)| *at >= now - HEADSHOT_TTL_MS) {
            Some((url, _)) => out.push(Headshot { account_id, url }),
            None => missing.push((account_id, user_id)),
        }
    }
    if !missing.is_empty() {
        let user_ids: Vec<i64> = missing.iter().map(|&(_, user_id)| user_id).collect();
        match s.api.headshots(&user_ids).await {
            Ok(urls) => {
                for (account_id, user_id) in missing {
                    if let Some(url) = urls.get(&user_id) {
                        s.db.cache_put(&format!("headshot:{user_id}"), url, now)?;
                        out.push(Headshot { account_id, url: url.clone() });
                    }
                }
            }
            Err(e) => log::warn!("could not fetch avatars: {e}"),
        }
    }
    Ok(out)
}

/// Each asked with its own cookie: Roblox hides friends-only presence from other viewers.
#[tauri::command]
pub async fn accounts_presence(s: State<'_, App>, ids: Vec<i64>) -> Result<Vec<AccountPresence>> {
    use futures_util::StreamExt;
    let ids: std::collections::HashSet<i64> = ids.into_iter().collect();
    let s: &App = &s;
    let asked = s.db.accounts()?.into_iter().filter(|a| ids.contains(&a.id) && a.status == AccountStatus::Valid);
    let answers: Vec<Option<AccountPresence>> = futures_util::stream::iter(asked)
        .map(|a| async move { own_presence(s, &a).await.map(|presence| AccountPresence { account_id: a.id, presence }) })
        .buffered(PRESENCE_AT_ONCE)
        .collect()
        .await;
    Ok(answers.into_iter().flatten().collect())
}

const PRESENCE_AT_ONCE: usize = 8;

pub(crate) async fn own_presence(s: &App, a: &AccountSummary) -> Option<Presence> {
    let cookie = match stored_cookie(s, a.id) {
        Ok(c) => c,
        Err(AppError::Locked) => return None,
        Err(e) => {
            log::debug!("presence: cookie of account {} unusable: {e}", a.id);
            return None;
        }
    };
    match s.api.presence(a.id, &cookie, &[a.user_id]).await {
        Ok(rows) => rows.into_iter().find(|p| p.user_id == a.user_id).map(presence_of),
        Err(e) => {
            log::info!("presence of account {} unavailable: {e}", a.id);
            None
        }
    }
}

pub const BEFRIEND_MAX: usize = 20;

#[tauri::command]
pub async fn accounts_befriend(app: AppHandle, s: State<'_, App>, ids: Vec<i64>) -> Result<FriendReport> {
    use crate::roblox_api::types::FriendStatus;
    unlocked(&s)?;
    #[derive(Clone, Copy)]
    struct Befriender {
        id: i64,
        user_id: i64,
    }
    let accts: Vec<Befriender> = s
        .db
        .accounts()?
        .into_iter()
        .filter(|a| ids.contains(&a.id) && a.status == AccountStatus::Valid)
        .map(|a| Befriender { id: a.id, user_id: a.user_id })
        .collect();
    if accts.len() > BEFRIEND_MAX {
        return Err(AppError::Invalid(tr!("Make friends takes up to {max} accounts at a time.", max = BEFRIEND_MAX)));
    }
    // Read per call: Roblox may rotate a cookie mid-run.
    let cookie = |id: i64| stored_cookie(&s, id).map_err(|e| (id, e));
    let api = &s.api;
    let accept = |by: i64, from_user: i64| async move {
        let c = cookie(by)?;
        api.accept_friend(by, &c, from_user).await.map_err(|e| (by, e))
    };
    let mut report = FriendReport::default();
    // A captcha blocks sending only; accepting still works.
    let mut dead = std::collections::HashSet::new();
    let mut captcha = std::collections::HashSet::new();
    type Ids = std::collections::HashSet<i64>;
    let note = |report: &mut FriendReport, dead: &mut Ids, captcha: &mut Ids, id: i64, e: AppError| -> Result<()> {
        if matches!(e, AppError::Challenge) {
            if captcha.insert(id) {
                report.challenged.push(id);
            }
        } else if matches!(e, AppError::CookieInvalid | AppError::BoundSessionRequired) {
            dead.insert(id);
            record_cookie_error(&app, &s, id, &e)?;
        } else {
            log::info!("befriend: account {id}: {e}");
        }
        Ok(())
    };
    for (i, &Befriender { id: a_id, user_id: a_user }) in accts.iter().enumerate() {
        unlocked(&s)?;
        s.vault.touch();
        let rest = &accts[i + 1..];
        let others: Vec<i64> = rest.iter().map(|b| b.user_id).collect();
        let statuses = if dead.contains(&a_id) {
            None
        } else {
            let asked = async {
                let c = cookie(a_id)?;
                api.friend_statuses(a_id, &c, a_user, &others).await.map_err(|e| (a_id, e))
            };
            match asked.await {
                Ok(m) => Some(m),
                Err((id, e)) => {
                    note(&mut report, &mut dead, &mut captcha, id, e)?;
                    None
                }
            }
        };
        let Some(statuses) = statuses else {
            report.failed += rest.len() as u32;
            continue;
        };
        for &Befriender { id: b_id, user_id: b_user } in rest {
            let status = statuses.get(&b_user).copied().unwrap_or(FriendStatus::NotFriends);
            let step = befriend_step(status, dead.contains(&a_id), captcha.contains(&a_id), dead.contains(&b_id));
            let done = match step {
                BefriendStep::Skip => {
                    report.already += 1;
                    continue;
                }
                BefriendStep::Fail => {
                    report.failed += 1;
                    continue;
                }
                BefriendStep::Accept { by_b: false } => accept(a_id, b_user).await,
                BefriendStep::Accept { by_b: true } => accept(b_id, a_user).await,
                BefriendStep::RequestThenAccept => {
                    let sent = async {
                        let c = cookie(a_id)?;
                        api.request_friendship(a_id, &c, b_user).await.map_err(|e| (a_id, e))
                    };
                    match sent.await {
                        Ok(()) => accept(b_id, a_user).await,
                        Err(e) => Err(e),
                    }
                }
            };
            match done {
                Ok(()) => report.added += 1,
                Err((id, e)) => {
                    report.failed += 1;
                    note(&mut report, &mut dead, &mut captcha, id, e)?;
                }
            }
        }
    }
    Ok(report)
}

#[derive(Debug, PartialEq, Eq)]
enum BefriendStep {
    Skip,
    Fail,
    Accept { by_b: bool },
    RequestThenAccept,
}

fn befriend_step(status: crate::roblox_api::types::FriendStatus, a_dead: bool, a_captcha: bool, b_dead: bool) -> BefriendStep {
    use crate::roblox_api::types::FriendStatus;
    match status {
        FriendStatus::Friends => BefriendStep::Skip,
        FriendStatus::RequestReceived if a_dead => BefriendStep::Fail,
        FriendStatus::RequestReceived => BefriendStep::Accept { by_b: false },
        FriendStatus::RequestSent if b_dead => BefriendStep::Fail,
        FriendStatus::RequestSent => BefriendStep::Accept { by_b: true },
        FriendStatus::NotFriends if a_dead || a_captcha || b_dead => BefriendStep::Fail,
        FriendStatus::NotFriends => BefriendStep::RequestThenAccept,
    }
}

#[cfg(test)]
mod befriend_tests {
    use super::{BefriendStep as S, befriend_step};
    use crate::roblox_api::types::FriendStatus as F;

    #[test]
    fn friends_always_skip() {
        for (a, c, b) in [(false, false, false), (true, true, true), (false, true, false)] {
            assert_eq!(befriend_step(F::Friends, a, c, b), S::Skip);
        }
    }

    #[test]
    fn received_is_accepted_by_a() {
        assert_eq!(befriend_step(F::RequestReceived, false, false, false), S::Accept { by_b: false });
        assert_eq!(befriend_step(F::RequestReceived, false, true, false), S::Accept { by_b: false });
        assert_eq!(befriend_step(F::RequestReceived, false, false, true), S::Accept { by_b: false });
        assert_eq!(befriend_step(F::RequestReceived, true, false, false), S::Fail);
    }

    #[test]
    fn sent_is_accepted_by_b() {
        assert_eq!(befriend_step(F::RequestSent, false, false, false), S::Accept { by_b: true });
        assert_eq!(befriend_step(F::RequestSent, true, false, false), S::Accept { by_b: true });
        assert_eq!(befriend_step(F::RequestSent, false, true, false), S::Accept { by_b: true });
        assert_eq!(befriend_step(F::RequestSent, false, false, true), S::Fail);
    }

    #[test]
    fn new_request_needs_both_and_no_captcha_on_a() {
        assert_eq!(befriend_step(F::NotFriends, false, false, false), S::RequestThenAccept);
        assert_eq!(befriend_step(F::NotFriends, true, false, false), S::Fail);
        assert_eq!(befriend_step(F::NotFriends, false, true, false), S::Fail);
        assert_eq!(befriend_step(F::NotFriends, false, false, true), S::Fail);
    }
}

pub(crate) fn keep_session_cookie(app: &AppHandle, id: i64, user_id: i64, last: Secret) {
    tauri::async_runtime::block_on(async move {
        let s = app.state::<App>();
        let was = match s.db.account(id) {
            Ok(a) if a.user_id == user_id => a.status,
            Ok(_) | Err(AppError::NotFound) => return,
            Err(e) => {
                log::debug!("Browse for account {id}: could not read the account: {e}");
                return;
            }
        };
        match s.api.authenticated_user(0, &last).await {
            Ok((u, rotated)) if u.id == user_id => {
                if was == AccountStatus::Challenged {
                    account_unlocked(app, id);
                }
                s.store_rotated(id, rotated.unwrap_or(last));
                if let Err(e) = s.db.set_status(id, AccountStatus::Valid, now_ms(), Some(&u.name), Some(&u.display_name)) {
                    log::warn!("could not mark account {id} valid after Browse: {e}");
                }
            }
            Ok(_) => log::warn!("Browse for account {id} ended signed in as another user; cookie not changed"),
            Err(e) => log::warn!("Browse for account {id} ended with an unusable cookie ({e}); cookie not changed"),
        }
        accounts_changed(app);
    });
}

#[tauri::command]
pub fn target_parse(input: String) -> ParsedInput {
    crate::launcher::target::parse(&input)
}

static PENDING_LINK: std::sync::Mutex<Option<LaunchTarget>> = std::sync::Mutex::new(None);

pub fn open_link(app: &AppHandle, args: impl IntoIterator<Item = String>) -> bool {
    let args: Vec<String> = args.into_iter().collect();
    if let Some(v) = crate::shortcuts::verb(&args) {
        return crate::shortcuts::run(app, v);
    }
    for arg in args {
        let scheme = arg.split_once(':').map(|(s, _)| s.to_ascii_lowercase());
        match scheme.as_deref() {
            Some("roblox-player") => {
                let ask = app.state::<App>().db.settings().is_ok_and(|v| v.ask_browser_links);
                if let Some(t) = crate::launcher::uri::target_of_player_uri(&arg).filter(|_| ask && arg.len() <= 8192) {
                    *PENDING_LINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
                    let _ = app.emit("app://open-link", ());
                    return true;
                }
                crate::launcher::links::open(app, &arg);
                return false;
            }
            Some(scheme @ ("roalt" | "roblox")) if arg.len() <= 2048 => {
                match crate::launcher::target::parse(&arg) {
                    ParsedInput::Target { target: t } if scheme == "roblox" || matches!(t, LaunchTarget::Place { .. } | LaunchTarget::Server { .. }) => {
                        *PENDING_LINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
                        let _ = app.emit("app://open-link", ());
                    }
                    _ => log::info!("ignored a {scheme}: link that names no game or server"),
                }
                return true;
            }
            _ => {}
        }
    }
    true
}

#[tauri::command]
pub fn mcp_exe() -> Result<String> {
    std::env::current_exe().map(|p| p.display().to_string()).map_err(|e| AppError::Internal(e.to_string()))
}

#[tauri::command]
pub fn take_pending_link() -> Option<LaunchTarget> {
    PENDING_LINK.lock().unwrap_or_else(|e| e.into_inner()).take()
}

#[tauri::command]
pub async fn user_lookup(s: State<'_, App>, name: String) -> Result<UserRef> {
    let name = name.trim().trim_start_matches('@').to_owned();
    if name.is_empty() {
        return Err(AppError::Invalid(tr!("Type a Roblox username.")));
    }
    let found = s.api.users_by_name(std::slice::from_ref(&name)).await?;
    let u = found.into_iter().next().ok_or_else(|| AppError::Invalid(tr!("No Roblox user is called \"{name}\".", name = name)))?;
    Ok(UserRef { user_id: u.id, username: u.name, display_name: u.display_name })
}

#[tauri::command]
pub async fn launch(app: AppHandle, s: State<'_, App>, account_id: i64, target: LaunchTarget, fps_cap: Option<u32>) -> Result<LaunchInfo> {
    let fps_cap = launch_fps(fps_cap)?;
    let _single = s.bulk.begin_single_launch()?;
    Ok(launch_tracked(&app, &s, account_id, target, None, fps_cap, true, None).await?.0)
}

pub(crate) fn track(s: &App, info: &LaunchInfo, target: LaunchTarget, played: bool) -> Instance {
    let instance = if played { s.tracker.register_played(info, target) } else { s.tracker.register(info, target) };
    if let Some(p) = s.db.effective(info.account_id).ok().and_then(|a| a.client_limits) {
        s.tracker.set_limits(&instance.id, p.limits);
        s.tracker.set_anti_afk(&instance.id, p.anti_afk);
    }
    instance
}

pub(crate) fn installing() -> String {
    tr!("Roblox is being installed. Launch again once it is done.")
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn launch_tracked(
    app: &AppHandle,
    s: &App,
    account_id: i64,
    target: LaunchTarget,
    delay_ms: Option<u32>,
    fps_cap: Option<u32>,
    hold: bool,
    ramp: Option<&crate::instances::tuner::RampLaunch>,
) -> Result<(LaunchInfo, Instance)> {
    let kills = s.bulk.kills();
    let killed = || AppError::Invalid(tr!("Launch cancelled by Stop all."));
    let Some(_claim) = s.tracker.claim(account_id) else {
        let streamer = s.db.settings().is_ok_and(|v| v.streamer_mode);
        let name = s.db.account(account_id).map(|a| crate::launcher::bulk::shown_name(&a, streamer)).ok().filter(|n| !n.is_empty());
        let name = name.unwrap_or_else(|| tr!("This account"));
        return Err(AppError::Busy(tr!("{name} is already running. Close its client first.", name = name)));
    };
    if let Some(why) = crate::network::blocked(s) {
        return Err(AppError::Wait(why));
    }
    if s.bulk.measuring() && ramp.is_none() {
        s.tuner.outside_launch();
    }
    let _busy = s.bulk.begin_launch();
    if s.update.installing() {
        return Err(AppError::Wait(installing()));
    }
    if hold {
        if let Some(why) = crate::launcher::update::update_hold(s, 0).await {
            return Err(AppError::Wait(why));
        }
        crate::launcher::update::publish(app);
    }
    if hold && let Some(why) = no_room(s, account_id) {
        return Err(AppError::Wait(why));
    }
    let v = s.db.settings()?;
    let gap = s.bulk.launch_gap(delay_ms.unwrap_or(v.launch_delay_ms), Instant::now());
    let (wait, slot) = s.bulk.cooldown(gap);
    if !wait.is_zero() {
        log::debug!("launch of account {account_id} waits {wait:?} (launch gap {gap:?})");
    }
    tokio::time::sleep(wait).await;
    if s.bulk.kills() != kills {
        s.bulk.release(slot);
        return Err(killed());
    }
    close_idle_tray_copies(s).await;
    retake_multi(s, &v);
    let launching = s.multi.launching(v.multi_instance && v.protect_shared_login);
    let info = match crate::launcher::launch(s, account_id, &target, fps_cap, ramp.and_then(|r| r.pick())).await {
        Ok(info) => info,
        Err(e) => {
            log::warn!("launch failed for account {account_id}: {e}");
            s.bulk.release(slot);
            if e.is_forbidden() {
                s.bulk.refused();
                crate::activity::record(app, Some(account_id), None, ActivityKind::Refused, Some("403"));
            } else if matches!(e, AppError::Challenge | AppError::RateLimited(_)) {
                s.bulk.refused();
            }
            record_cookie_error(app, s, account_id, &e)?;
            return Err(e);
        }
    };
    let instance = track(s, &info, target, false);
    drop(launching);
    instances_changed(app);
    if s.bulk.kills() != kills {
        if let Some((pid, started)) = s.tracker.mark_closing(&instance.id) {
            match tauri::async_runtime::spawn_blocking(move || {
                crate::instances::process::close(pid, started, true, Duration::ZERO)
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => log::warn!("could not close client {pid} started during kill all: {e}"),
                Err(e) => log::warn!("close of client {pid} started during kill all failed: {e}"),
            }
        }
        return Err(killed());
    }
    Ok((info, instance))
}

pub(crate) fn no_room(s: &App, account_id: i64) -> Option<String> {
    let p = crate::instances::metrics::pressure()?;
    let private: Vec<f64> = tokio::task::block_in_place(|| s.metrics.sample(&s.tracker.clients())).iter().map(|c| c.private_mb).collect();
    let cost = crate::performance::client_cost(&private);
    if crate::performance::room_for_one(&p, cost) || crate::instances::limits::played(s).contains(&account_id) {
        return None;
    }
    let pct = p.commit_mb * 100 / p.limit_mb;
    log::info!("launch of account {account_id} waits for room: commit {} of {} MB, {} MB free, a client needs about {cost:.0} MB", p.commit_mb, p.limit_mb, p.avail_mb);
    Some(tr!(
        "Waiting for room: this PC's memory is {pct}% committed and one more client needs about {gb} GB. Close a client or give Windows a bigger page file.",
        pct = pct,
        gb = format!("{:.1}", cost / 1024.0)
    ))
}

pub fn notice(app: &AppHandle, error: bool, message: impl Into<String>) {
    let message = message.into();
    if error {
        log::warn!("notice: {message}");
    } else {
        log::info!("notice: {message}");
    }
    let _ = app.emit("app://notice", Notice { error, message });
}

#[tauri::command]
pub async fn roblox_client(app: AppHandle) -> Result<RobloxClient> {
    blocking(move || crate::launcher::update::publish(&app)).await
}

#[tauri::command(async)]
pub fn roblox_launchers() -> Vec<RobloxLauncher> {
    crate::launcher::links::list()
}

#[tauri::command(async)]
pub fn roblox_launcher_set(app: AppHandle, s: State<'_, App>, path: String) -> Result<Vec<RobloxLauncher>> {
    crate::launcher::links::set(&s, &path)?;
    crate::launcher::update::publish(&app);
    Ok(crate::launcher::links::list())
}

#[tauri::command]
pub async fn roblox_install(app: AppHandle) -> Result<RobloxClient> {
    crate::launcher::update::install(&app).await
}

#[tauri::command]
pub fn self_update_status(s: State<'_, App>) -> AppUpdate {
    crate::self_update::status(&s)
}

#[tauri::command]
pub async fn news(s: State<'_, App>) -> Result<crate::model::News> {
    if !s.db.settings().is_ok_and(|v| v.news) {
        return Ok(crate::model::News::default());
    }
    Ok(crate::news::fetch().await)
}

#[tauri::command]
pub async fn extras() -> crate::model::Extras {
    crate::news::extras().await
}

#[tauri::command]
pub async fn online_ping(s: State<'_, App>) -> Result<Option<crate::online::Online>> {
    if !s.db.settings().is_ok_and(|v| v.online_count) {
        return Ok(None);
    }
    Ok(crate::online::ping(s.tracker.clients().len()).await)
}

#[tauri::command]
pub async fn self_update_check(app: AppHandle) -> Result<AppUpdate> {
    crate::self_update::check(&app).await
}

#[tauri::command]
pub async fn self_update_install(app: AppHandle) -> Result<()> {
    crate::self_update::install(&app).await
}

#[tauri::command]
pub async fn self_verify(online: bool) -> Result<CopyCheck> {
    crate::self_update::verify_copy(online).await
}

#[tauri::command]
pub fn network_ledger() -> Vec<HostUse> {
    crate::http::ledger()
}

#[tauri::command]
pub fn data_dir_info(s: State<'_, App>) -> DataDir {
    DataDir {
        path: s.data_dir.display().to_string(),
        overridden: crate::data_dir_overridden(),
    }
}

#[tauri::command]
pub fn data_dir_open(app: AppHandle, s: State<'_, App>) -> Result<()> {
    use tauri_plugin_opener::OpenerExt;
    app.opener().open_path(s.data_dir.display().to_string(), None::<&str>).map_err(|e| AppError::Internal(e.to_string()))
}

#[tauri::command]
pub fn logs_open(app: AppHandle, s: State<'_, App>) -> Result<()> {
    use tauri_plugin_opener::OpenerExt;
    let dir = s.data_dir.join("logs");
    std::fs::create_dir_all(&dir)?;
    app.opener().open_path(dir.display().to_string(), None::<&str>).map_err(|e| AppError::Internal(e.to_string()))
}

#[tauri::command]
pub async fn debug_tail(s: State<'_, App>, lines: u32) -> Result<Vec<String>> {
    let path = s.data_dir.join("logs").join("roalt.log");
    blocking(move || tail(&path, lines.min(10_000) as usize)).await?
}

fn tail(path: &Path, n: usize) -> Result<Vec<String>> {
    use std::io::{Read, Seek, SeekFrom};
    const WINDOW: u64 = 4 << 20;
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let len = f.metadata()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(WINDOW)))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let all: Vec<&str> = text.lines().collect();
    let skip = usize::from(len > WINDOW && !all.is_empty());
    let all = &all[skip..];
    Ok(all[all.len().saturating_sub(n)..].iter().map(|l| l.to_string()).collect())
}

#[tauri::command]
pub fn debug_log(level: String, message: String) {
    let level = match level.as_str() {
        "error" => log::Level::Error,
        "warn" => log::Level::Warn,
        "info" => log::Level::Info,
        _ => log::Level::Debug,
    };
    let mut message = message;
    if message.len() > 4096 {
        let mut end = 4096;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
    }
    log::log!(target: "ui", level, "{message}");
}

#[tauri::command]
pub async fn logs_clean(s: State<'_, App>) -> Result<LogsCleaned> {
    let Some(dir) = crate::instances::logwatch::logs_dir() else {
        log::debug!("logs clean: no Roblox logs folder");
        return Ok(LogsCleaned::default());
    };
    let keep = s.tracker.live_logs();
    blocking(move || crate::instances::logwatch::clean(&dir, &keep)).await
}

#[tauri::command]
pub async fn browser_data_reset(app: AppHandle, s: State<'_, App>) -> Result<bool> {
    let dir = s.data_dir.clone();
    blocking(move || webview::reset_profiles(&app, &dir)).await
}

const BACKGROUND_KEY: &str = "background";
const BACKGROUND_MAX: u64 = 16 * 1024 * 1024;

fn is_image(b: &[u8]) -> bool {
    b.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a])
        || b.starts_with(&[0xff, 0xd8, 0xff])
        || b.starts_with(b"GIF8")
        || (b.len() >= 12 && b.starts_with(b"RIFF") && &b[8..12] == b"WEBP")
}

#[tauri::command]
pub async fn background_set(app: AppHandle, path: String) -> Result<()> {
    blocking(move || -> Result<()> {
        if std::fs::metadata(&path)?.len() > BACKGROUND_MAX {
            return Err(AppError::Invalid(tr!("Pick an image of 16 MB or less.")));
        }
        let bytes = std::fs::read(&path)?;
        if !is_image(&bytes) {
            return Err(AppError::Invalid(tr!("Pick a PNG, JPEG, WebP or GIF image.")));
        }
        app.state::<App>().db.set_blob(BACKGROUND_KEY, Some(&bytes))
    })
    .await?
}

#[tauri::command]
pub async fn background_clear(app: AppHandle) -> Result<()> {
    blocking(move || app.state::<App>().db.set_blob(BACKGROUND_KEY, None)).await?
}

#[tauri::command]
pub async fn background_get(app: AppHandle) -> Result<tauri::ipc::Response> {
    let bytes = blocking(move || app.state::<App>().db.blob(BACKGROUND_KEY)).await??;
    Ok(tauri::ipc::Response::new(bytes.unwrap_or_default()))
}

fn shutdown_secs(at_ms: Option<i64>, in_secs: Option<u32>, now_ms: i64) -> Result<u32> {
    let secs = match (in_secs, at_ms) {
        (Some(s), _) => i64::from(s),
        (None, Some(at)) => (at - now_ms + 999).div_euclid(1000),
        (None, None) => return Err(AppError::Invalid(tr!("Pick when to shut down."))),
    };
    if !(60..=7 * 24 * 3600).contains(&secs) {
        return Err(AppError::Invalid(tr!("The shutdown must be 1 minute to 7 days from now.")));
    }
    Ok(secs as u32)
}

#[cfg(windows)]
fn shutdown_exe(args: &[&str]) -> Result<(i32, String)> {
    use std::os::windows::process::CommandExt;
    let root = std::env::var_os("SystemRoot").map(std::path::PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
    let out = std::process::Command::new(root.join(r"System32\shutdown.exe")).args(args).creation_flags(0x0800_0000).output()?;
    let text = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    let code = out.status.code().unwrap_or(-1);
    if code != 0 {
        log::warn!("shutdown.exe {} exited {code}: {}", args.join(" "), text.chars().take(300).collect::<String>());
    }
    Ok((code, text))
}

#[cfg(not(windows))]
fn shutdown_exe(args: &[&str]) -> Result<(i32, String)> {
    let linux_args: Vec<String> = match args {
        ["/a"] => vec!["-c".to_owned()],
        ["/s", "/t", secs] => {
            let mins = secs.parse::<u64>().unwrap_or(60).div_ceil(60).max(1);
            vec!["-h".to_owned(), format!("+{mins}")]
        }
        _ => return Ok((1, "unsupported shutdown arguments".to_owned())),
    };
    let out = std::process::Command::new("shutdown").args(&linux_args).output()?;
    let text = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    let code = out.status.code().unwrap_or(-1);
    if code != 0 {
        log::warn!("shutdown {} exited {code}: {}", linux_args.join(" "), text.chars().take(300).collect::<String>());
    }
    Ok((code, text))
}

const SHUTDOWN_KEY: &str = "shutdown_at";

pub fn pending_shutdown(db: &crate::storage::Db) -> Option<i64> {
    pending_deadline(db, SHUTDOWN_KEY)
}

fn pending_deadline(db: &crate::storage::Db, key: &str) -> Option<i64> {
    let v = db.setting_value(key).inspect_err(|e| log::warn!("could not read the {key} deadline: {e}")).ok().flatten()?;
    v.parse::<i64>().inspect_err(|e| log::warn!("{key} deadline {v:?} unreadable: {e}")).ok().filter(|&at| at > now_ms())
}

const CLOSE_AT_KEY: &str = "close_at";

pub fn pending_close_at(db: &crate::storage::Db) -> Option<i64> {
    pending_deadline(db, CLOSE_AT_KEY)
}

fn close_at_secs(at_ms: Option<i64>, in_secs: Option<u32>, now_ms: i64) -> Result<u32> {
    shutdown_secs(at_ms, in_secs, now_ms).map_err(|_| AppError::Invalid(tr!("Pick a time 1 minute to 7 days from now.")))
}

#[tauri::command]
pub fn close_at_schedule(app: AppHandle, s: State<'_, App>, at_ms: Option<i64>, in_secs: Option<u32>) -> Result<Option<i64>> {
    let deadline = now_ms() + i64::from(close_at_secs(at_ms, in_secs, now_ms())?) * 1000;
    *s.close_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(deadline);
    if let Err(e) = s.db.set_setting_value(CLOSE_AT_KEY, Some(&deadline.to_string())) {
        log::warn!("the close-at deadline wasn't stored: {e}");
    }
    arm_close_at(&app, deadline);
    Ok(Some(deadline))
}

#[tauri::command]
pub fn close_at_cancel(s: State<'_, App>) -> Result<Option<i64>> {
    *s.close_at.lock().unwrap_or_else(|e| e.into_inner()) = None;
    s.db.set_setting_value(CLOSE_AT_KEY, None)?;
    Ok(None)
}

#[tauri::command]
pub fn close_at_status(s: State<'_, App>) -> Option<i64> {
    *s.close_at.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn arm_close_at(app: &AppHandle, deadline: i64) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(u64::try_from(deadline - now_ms()).unwrap_or(0))).await;
        let s = app.state::<App>();
        {
            let mut at = s.close_at.lock().unwrap_or_else(|e| e.into_inner());
            if *at != Some(deadline) {
                return;
            }
            *at = None;
        }
        if let Err(e) = s.db.set_setting_value(CLOSE_AT_KEY, None) {
            log::warn!("the close-at deadline wasn't cleared: {e}");
        }
        if let Some(p) = s.bulk.current() {
            let _ = s.bulk.cancel(&p.batch_id);
        }
        match close_running(&s).await {
            Ok(()) => notice(&app, false, tr!("Every client was closed at the time you set.")),
            Err(e) => notice(&app, true, e.message()),
        }
        let _ = app.emit("app://close-at", ());
    });
}

#[tauri::command(async)]
pub fn shutdown_schedule(app: AppHandle, s: State<'_, App>, at_ms: Option<i64>, in_secs: Option<u32>, close_clients: bool) -> Result<Option<i64>> {
    let secs = shutdown_secs(at_ms, in_secs, now_ms())?;
    let mut at = s.shutdown.lock().unwrap_or_else(|e| e.into_inner());
    if at.take().is_some() {
        shutdown_exe(&["/a"])?;
    }
    let (code, text) = shutdown_exe(&["/s", "/t", &secs.to_string()])?;
    if code != 0 {
        // 1190: a shutdown is already scheduled.
        return Err(AppError::Invalid(tr!("Windows wouldn't schedule the shutdown: {text}", text = text)));
    }
    let deadline = now_ms() + i64::from(secs) * 1000;
    *at = Some(deadline);
    if let Err(e) = s.db.set_setting_value(SHUTDOWN_KEY, Some(&deadline.to_string())) {
        log::warn!("the shutdown's deadline wasn't stored: {e}");
    }
    log::info!("shutdown scheduled in {secs} s");
    if close_clients {
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_secs(u64::from(secs.saturating_sub(30)))).await;
            let s = app.state::<App>();
            if *s.shutdown.lock().unwrap_or_else(|e| e.into_inner()) == Some(deadline)
                && let Err(e) = close_running(&s).await
            {
                log::warn!("could not close the clients before the shutdown: {e}");
            }
        });
    }
    Ok(Some(deadline))
}

#[tauri::command]
pub fn shutdown_cancel(s: State<'_, App>) -> Result<Option<i64>> {
    let mut at = s.shutdown.lock().unwrap_or_else(|e| e.into_inner());
    if at.is_some() {
        // 1116: no shutdown is scheduled any more.
        let (code, text) = shutdown_exe(&["/a"])?;
        if code != 0 && code != 1116 {
            return Err(AppError::Invalid(tr!("Windows wouldn't call off the shutdown: {text}", text = text)));
        }
        log::info!("shutdown called off");
    }
    *at = None;
    s.db.set_setting_value(SHUTDOWN_KEY, None)?;
    Ok(None)
}

#[tauri::command]
pub fn shutdown_status(s: State<'_, App>) -> Option<i64> {
    *s.shutdown.lock().unwrap_or_else(|e| e.into_inner())
}

#[tauri::command]
pub async fn data_dir_move(app: AppHandle, s: State<'_, App>, path: String) -> Result<()> {
    if crate::data_dir_overridden() {
        return Err(AppError::Invalid(tr!("A test run's data folder (ROALT_DATA_DIR) can't be moved.")));
    }
    if s.bulk.any_busy() {
        return Err(AppError::Invalid(tr!("Wait for the running launch, batch or auto-rejoin to finish, then move the data folder.")));
    }
    if crate::webview::browsing(&app) {
        return Err(AppError::Invalid(tr!("Close the sign-in and Roblox browser windows first, then move the data folder.")));
    }
    let target = crate::move_target(&s.data_dir, &path)?;
    let handle = app.clone();
    let target_for_log = target.clone();
    blocking(move || -> Result<()> {
        let s = handle.state::<App>();
        let empty = std::fs::read_dir(&target).map_or(true, |mut d| d.next().is_none());
        std::fs::create_dir_all(&target)?;
        if empty {
            crate::restrict_to_user(&target);
        }
        s.tracker.persist(&s.db, true);
        let now = now_ms();
        if let Err(e) = s.db.add_playtime(&s.tracker.take_playtime(now, true), now) {
            log::warn!("could not record playtime before the move: {e}");
        }
        let location = crate::Location { data_dir: target.clone(), moved_from: Some(s.data_dir.clone()) };
        let db_dst = target.join(crate::DB_FILE);
        let failed = s.db.copy_to(&db_dst, || crate::write_location(&location).map_err(AppError::from));
        if failed.is_ok() {
            if !empty {
                crate::restrict_file_to_user(&db_dst);
            }
            crate::cookie_export::sweep(&s.data_dir);
            return Ok(());
        }
        for f in crate::DB_FILES {
            if let Err(e) = std::fs::remove_file(target.join(f))
                && e.kind() != std::io::ErrorKind::NotFound
            {
                log::debug!("could not delete the half-written {f}: {e}");
            }
        }
        failed
    })
    .await??;
    log::info!("database copied to {}; restarting to use it", target_for_log.display());
    app.request_restart();
    Ok(())
}

#[tauri::command(async)]
pub fn bulk_launch(app: AppHandle, request: BulkRequest) -> Result<String> {
    crate::launcher::bulk::start(app, request)
}

#[tauri::command]
pub fn bulk_cancel(s: State<'_, App>, batch_id: String) -> Result<()> {
    s.bulk.cancel(&batch_id)
}

#[tauri::command]
pub fn bulk_current(s: State<'_, App>) -> Option<BulkProgress> {
    s.bulk.current()
}

pub(crate) fn cached_game(s: &App, place_id: i64) -> Option<GameInfo> {
    s.db.cache_get(&format!("game:{place_id}"), i64::MAX / 2, now_ms()).ok().flatten().and_then(|(json, _)| {
        serde_json::from_str::<GameInfo>(&json).inspect_err(|e| log::debug!("cached game {place_id} unreadable: {e}")).ok()
    })
}

pub(crate) fn cached_game_name(s: &App, place_id: i64) -> Option<String> {
    cached_game(s, place_id).map(|g| g.name)
}

#[tauri::command(async)]
pub fn rpc_preview(s: State<'_, App>) -> Result<crate::model::RpcPreview> {
    crate::rpc::preview(&s)
}

#[tauri::command]
pub async fn game_info(s: State<'_, App>, place_id: i64) -> Result<GameInfo> {
    let key = format!("game:{place_id}");
    let ttl = s.db.settings()?.cache_minutes as i64 * 60_000;
    if let Some((json, _)) = s.db.cache_get(&key, ttl, now_ms())?
        && let Ok(info) = serde_json::from_str::<GameInfo>(&json).inspect_err(|e| log::debug!("cached game {place_id} unreadable: {e}"))
    {
        return Ok(info);
    }
    let (universe, icons) = tokio::join!(s.api.place_universe(place_id), s.api.place_icons(std::slice::from_ref(&place_id)));
    let universe = universe?.ok_or(AppError::NotFound)?;
    let game = s.api.games(&[universe]).await?.into_iter().find(|g| g.universe_id == universe).ok_or(AppError::NotFound)?;
    let info = game_info_of(place_id, game, icons.ok().and_then(|mut i| i.remove(&place_id)));
    if info.icon_url.is_some() {
        let json = serde_json::to_string(&info).map_err(|e| AppError::Internal(e.to_string()))?;
        s.db.cache_put(&key, &json, now_ms())?;
    }
    Ok(info)
}

fn explore_session() -> &'static str {
    // Roblox's website keeps one session id per visit.
    static SESSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SESSION.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

fn search_query(query: &str) -> Result<&str> {
    let q = query.trim();
    if !(2..=50).contains(&q.chars().count()) {
        return Err(AppError::Invalid(tr!("Type 2 to 50 characters to search for a game.")));
    }
    Ok(q)
}

#[tauri::command]
pub async fn games_search(s: State<'_, App>, query: String) -> Result<GameSearch> {
    let q = search_query(&query)?;
    let key = format!("search:{}", q.to_lowercase());
    let ttl = s.db.settings()?.cache_minutes as i64 * 60_000;
    if let Some((json, _)) = s.db.cache_get(&key, ttl, now_ms())?
        && let Ok(found) = serde_json::from_str::<GameSearch>(&json).inspect_err(|e| log::debug!("cached game search unreadable: {e}"))
    {
        return Ok(found);
    }
    let (mut games, players) = s.api.search(q, explore_session()).await?;
    let ids: Vec<i64> = games.iter().map(|g| g.universe_id).collect();
    let (icons, complete) = s.api.game_icons(&ids).await;
    for g in &mut games {
        g.icon_url = icons.get(&g.universe_id).cloned();
    }
    let found = GameSearch { games, players };
    if complete && !(found.games.is_empty() && found.players.is_empty()) {
        let json = serde_json::to_string(&found).map_err(|e| AppError::Internal(e.to_string()))?;
        s.db.cache_put(&key, &json, now_ms())?;
    }
    Ok(found)
}

#[tauri::command]
pub async fn games_popular(s: State<'_, App>) -> Result<Vec<GameSort>> {
    const KEY: &str = "popular";
    let ttl = s.db.settings()?.cache_minutes as i64 * 60_000;
    if let Some((json, _)) = s.db.cache_get(KEY, ttl, now_ms())?
        && let Ok(sorts) = serde_json::from_str::<Vec<GameSort>>(&json).inspect_err(|e| log::debug!("cached popular games unreadable: {e}"))
    {
        return Ok(sorts);
    }
    let mut sorts = s.api.popular_games(explore_session()).await?;
    let mut ids: Vec<i64> = sorts.iter().flat_map(|s| s.games.iter().map(|g| g.universe_id)).collect();
    ids.sort_unstable();
    ids.dedup();
    let (icons, complete) = s.api.game_icons(&ids).await;
    for g in sorts.iter_mut().flat_map(|s| s.games.iter_mut()) {
        g.icon_url = icons.get(&g.universe_id).cloned();
    }
    if !sorts.is_empty() && complete {
        let json = serde_json::to_string(&sorts).map_err(|e| AppError::Internal(e.to_string()))?;
        s.db.cache_put(KEY, &json, now_ms())?;
    }
    Ok(sorts)
}

#[tauri::command]
pub async fn game_stats(s: State<'_, App>, universe_id: i64) -> Result<GameStats> {
    let key = format!("gamestats:{universe_id}");
    let ttl = s.db.settings()?.cache_minutes as i64 * 60_000;
    if let Some((json, _)) = s.db.cache_get(&key, ttl, now_ms())?
        && let Ok(stats) = serde_json::from_str::<GameStats>(&json).inspect_err(|e| log::debug!("cached game stats {universe_id} unreadable: {e}"))
    {
        return Ok(stats);
    }
    let one = [universe_id];
    let (game, votes, passes, badges, age, archived, places) = tokio::join!(
        s.api.games(&one),
        s.api.game_votes(universe_id),
        s.api.game_passes(universe_id),
        s.api.game_badges(universe_id),
        s.api.age_rating(universe_id),
        s.api.universe_archived(universe_id),
        s.api.universe_places(universe_id)
    );
    let g = game?.into_iter().find(|g| g.universe_id == universe_id).ok_or(AppError::NotFound)?;
    let part = |what: &str, e: &AppError| log::info!("game {universe_id}: {what} not loaded: {e}");
    let votes = votes.inspect_err(|e| part("votes", e)).ok();
    let passes = passes.inspect_err(|e| part("passes", e)).ok();
    let badges = badges.inspect_err(|e| part("badges", e)).ok();
    let age = age.inspect_err(|e| part("age rating", e)).ok();
    let group_members = match g.group_id {
        // Roblox allows 7 calls a minute here: don't hold the panel back waiting.
        Some(id) => match tokio::time::timeout(std::time::Duration::from_secs(3), s.api.group_members(id)).await {
            Ok(r) => r.inspect_err(|e| part("group", e)).ok().flatten(),
            Err(_) => None,
        },
        None => None,
    };
    let complete = votes.as_ref().is_some_and(Option::is_some)
        && passes.as_ref().is_some_and(|l| l.complete)
        && badges.as_ref().is_some_and(|l| l.complete)
        && age.is_some();
    let votes = votes.flatten();
    let stats = GameStats {
        universe_id,
        playing: g.playing,
        visits: g.visits,
        favourites: g.favourites,
        max_players: g.max_players,
        created: g.created,
        updated: g.updated,
        genre: g.genre,
        subgenre: g.subgenre,
        up_votes: votes.map(|v| v.0),
        down_votes: votes.map(|v| v.1),
        more_passes: passes.as_ref().is_some_and(|l| l.more),
        more_badges: badges.as_ref().is_some_and(|l| l.more),
        passes: passes.map(|l| l.items),
        badges: badges.map(|l| l.items),
        age_rating: age.flatten(),
        avatar_type: g.avatar_type,
        copying: g.copying,
        places: places.inspect_err(|e| part("places", e)).ok().filter(|l| !l.more).map(|l| l.items.len() as i64),
        servers: servers_estimate(g.playing, g.max_players),
        group_members,
        archived: archived.inspect_err(|e| part("universe", e)).ok().flatten(),
    };
    if complete {
        let json = serde_json::to_string(&stats).map_err(|e| AppError::Internal(e.to_string()))?;
        s.db.cache_put(&key, &json, now_ms())?;
    }
    Ok(stats)
}

fn servers_estimate(playing: i64, max_players: i32) -> Option<i64> {
    let size = i64::from(max_players);
    (size > 0).then(|| (playing.max(0) + size - 1) / size)
}

#[tauri::command]
pub async fn player_stats(s: State<'_, App>, account_id: i64, user_id: i64) -> Result<PlayerStats> {
    if user_id <= 0 {
        return Err(AppError::NotFound);
    }
    let cookie = stored_cookie(&s, account_id).inspect_err(|e| log::debug!("player {user_id}: no cookie for presence: {e}")).ok();
    let presence = async {
        let c = cookie.as_ref()?;
        let p = s.api.presence(account_id, c, &[user_id]).await.inspect_err(|e| log::debug!("player {user_id}: presence not loaded: {e}")).ok()?;
        p.into_iter().find(|p| p.user_id == user_id).map(|p| PlayerPresence {
            kind: p.user_presence_type,
            place: p.last_location.filter(|l| p.user_presence_type == 2 && !l.is_empty()),
        })
    };
    let key = format!("player:{user_id}");
    let ttl = s.db.settings()?.cache_minutes as i64 * 60_000;
    if let Some((json, _)) = s.db.cache_get(&key, ttl, now_ms())?
        && let Ok(mut stats) = serde_json::from_str::<PlayerStats>(&json).inspect_err(|e| log::debug!("cached player {user_id} unreadable: {e}"))
    {
        stats.presence = presence.await;
        return Ok(stats);
    }
    let one = [user_id];
    let (user, counts, groups, badges, games, headshot, presence) = tokio::join!(
        s.api.user_details(0, None, user_id),
        s.api.social_counts(user_id),
        s.api.user_groups(user_id),
        s.api.roblox_badges(user_id),
        s.api.user_games(user_id),
        s.api.headshots(&one),
        presence
    );
    let u = user?;
    let part = |what: &str, e: &AppError| log::info!("player {user_id}: {what} not loaded: {e}");
    let counts = counts.inspect_err(|e| part("counts", e)).ok();
    let groups = groups.inspect_err(|e| part("groups", e)).ok();
    let badges = badges.inspect_err(|e| part("badges", e)).ok();
    let games = games.inspect_err(|e| part("games", e)).ok();
    let headshot_url = headshot.inspect_err(|e| part("headshot", e)).ok().and_then(|mut h| h.remove(&user_id));
    let complete = counts.is_some() && groups.is_some() && badges.is_some() && games.as_ref().is_some_and(|l| l.complete);
    let mut stats = PlayerStats {
        user_id,
        name: u.name,
        display_name: u.display_name,
        verified: u.has_verified_badge,
        banned: u.is_banned,
        created: u.created,
        headshot_url,
        friends: counts.map(|c| c.friends),
        followers: counts.map(|c| c.followers),
        following: counts.map(|c| c.following),
        presence: None,
        groups,
        badges,
        more_games: games.as_ref().is_some_and(|l| l.more),
        games: games.map(|l| l.items),
    };
    if complete {
        let json = serde_json::to_string(&stats).map_err(|e| AppError::Internal(e.to_string()))?;
        s.db.cache_put(&key, &json, now_ms())?;
    }
    stats.presence = presence;
    Ok(stats)
}

#[tauri::command]
pub async fn player_value(app: AppHandle, s: State<'_, App>, account_id: i64, user_id: i64, refresh: bool) -> Result<PlayerValue> {
    if user_id <= 0 {
        return Err(AppError::NotFound);
    }
    let ttl = s.db.settings()?.cache_minutes as i64 * 60_000;
    let fresh = if refresh { None } else { kept_holdings(&s, user_id, ttl)? };
    let counted = fresh.is_none();
    let held = match fresh {
        Some(h) => h,
        None => {
            let cookie = stored_cookie(&s, account_id)?;
            match count_limiteds(&s, account_id, &cookie, user_id, refresh, || true).await {
                Ok(Some(h)) => h,
                Ok(None) => match kept_holdings(&s, user_id, i64::MAX / 2)? {
                    Some(h) => h,
                    None => return Ok(PlayerValue { private: false, busy: true, value: None }),
                },
                Err(e) if crate::roblox_api::is_private_inventory(&e) => return Ok(PlayerValue { private: true, busy: false, value: None }),
                Err(e) => {
                    record_cookie_error(&app, &s, account_id, &e)?;
                    return Err(e);
                }
            }
        }
    };
    let rolimons = if s.db.settings()?.rolimons_values { crate::rolimons::items(&s.db, now_ms(), counted).await } else { None };
    Ok(PlayerValue { private: false, busy: false, value: Some(value_of(&held, rolimons.as_deref())) })
}

#[derive(Serialize, Deserialize)]
struct Holdings {
    fetched_at: i64,
    partial: bool,
    items: Vec<Holding>,
}

static COUNTING: std::sync::LazyLock<tokio::sync::Mutex<()>> = std::sync::LazyLock::new(Default::default);

fn kept_holdings(s: &App, user_id: i64, max_age: i64) -> Result<Option<Holdings>> {
    let Some((json, _)) = s.db.cache_get(&format!("value:{user_id}"), max_age, now_ms())? else { return Ok(None) };
    Ok(serde_json::from_str(&json).inspect_err(|e| log::debug!("kept limiteds of user {user_id} unreadable: {e}")).ok())
}

async fn count_limiteds(s: &App, account_id: i64, cookie: &Secret, user_id: i64, wait: bool, keep: impl Fn() -> bool) -> Result<Option<Holdings>> {
    let _one = if wait {
        COUNTING.lock().await
    } else {
        match COUNTING.try_lock() {
            Ok(g) => g,
            Err(_) => return Ok(None),
        }
    };
    let list = s.api.collectibles(account_id, cookie, user_id).await?;
    if !list.complete
        && let Some(old) = kept_holdings(s, user_id, i64::MAX / 2)?
    {
        log::info!("user {user_id}: count cut short, the last one stays");
        return Ok(Some(old));
    }
    let held = Holdings { fetched_at: now_ms(), partial: list.more, items: list.items };
    if keep() {
        let json = serde_json::to_string(&held).map_err(|e| AppError::Internal(e.to_string()))?;
        s.db.cache_put(&format!("value:{user_id}"), &json, held.fetched_at)?;
    }
    Ok(Some(held))
}

#[tauri::command]
pub async fn account_value(app: AppHandle, s: State<'_, App>, id: i64, refresh: bool) -> Result<Option<AccountValue>> {
    let a = s.db.account(id)?;
    let held = if refresh {
        let cookie = stored_cookie(&s, id)?;
        let still_here = || s.db.account(id).is_ok_and(|now| now.user_id == a.user_id);
        match count_limiteds(&s, id, &cookie, a.user_id, true, still_here).await {
            Ok(Some(h)) => h,
            Ok(None) => return Ok(None),
            Err(e) => {
                record_cookie_error(&app, &s, id, &e)?;
                return Err(e);
            }
        }
    } else {
        let Some(h) = kept_holdings(&s, a.user_id, i64::MAX / 2)? else { return Ok(None) };
        h
    };
    let rolimons = if s.db.settings()?.rolimons_values { crate::rolimons::items(&s.db, now_ms(), refresh).await } else { None };
    Ok(Some(value_of(&held, rolimons.as_deref())))
}

#[tauri::command]
pub async fn accounts_values(s: State<'_, App>, ids: Vec<i64>) -> Result<Vec<(i64, Option<AccountValue>)>> {
    not_too_many(&ids)?;
    let kept = s.db.accounts_cached("value:", Some(ids.as_slice()))?;
    let rolimons = if s.db.settings()?.rolimons_values { crate::rolimons::items(&s.db, now_ms(), false).await } else { None };
    Ok(kept
        .into_iter()
        .map(|(id, user_id, cached)| {
            let held = cached.and_then(|(json, _)| {
                serde_json::from_str::<Holdings>(&json).inspect_err(|e| log::debug!("kept limiteds of user {user_id} unreadable: {e}")).ok()
            });
            (id, held.map(|h| value_of(&h, rolimons.as_deref())))
        })
        .collect())
}

#[tauri::command]
pub async fn market_items(s: State<'_, App>) -> Result<Option<Market>> {
    if !s.db.settings()?.rolimons_values {
        return Ok(None);
    }
    let Some((at, items)) = crate::rolimons::list(&s.db, now_ms(), true).await else {
        return Ok(Some(Market { fetched_at: None, items: Vec::new() }));
    };
    Ok(Some(Market { fetched_at: Some(at), items: items.iter().map(|(id, item)| (*id, item.clone())).collect() }))
}

#[tauri::command]
pub async fn asset_thumbnails(s: State<'_, App>, mut ids: Vec<i64>) -> Result<Vec<(i64, String)>> {
    ids.truncate(200);
    Ok(s.api.asset_thumbnails(&ids).await?.into_iter().collect())
}

#[tauri::command(async)]
pub fn mods_list(s: State<'_, App>) -> Result<crate::mods::library::ModsList> {
    Ok(crate::mods::library::ModsList { mods: crate::mods::library::list(&s.db)?, last: crate::mods::runtime::last() })
}

#[tauri::command]
pub async fn mods_import(app: AppHandle, path: String) -> Result<crate::mods::library::ModImported> {
    blocking(move || crate::mods::library::import(&app.state::<App>().db, Path::new(&path), now_ms())).await?
}

#[tauri::command]
pub async fn mods_export(id: String, path: String) -> Result<()> {
    blocking(move || crate::mods::library::export(&id, Path::new(&path))).await?
}

#[tauri::command(async)]
pub fn mods_export_name(id: String) -> Result<String> {
    crate::mods::library::export_name(&id)
}

#[tauri::command(async)]
pub fn mods_remove(s: State<'_, App>, id: String) -> Result<()> {
    crate::mods::library::remove(&s.db, &id)
}

#[tauri::command(async)]
pub fn mods_set_on(s: State<'_, App>, id: String, on: bool) -> Result<()> {
    crate::mods::library::set_on(&s.db, &id, on)
}

#[tauri::command(async)]
pub fn mods_reorder(s: State<'_, App>, ids: Vec<String>) -> Result<()> {
    if ids.len() > 1000 {
        return Err(AppError::Internal("too many ids".into()));
    }
    crate::mods::library::reorder(&s.db, &ids)
}

const TOP_ITEMS: usize = 10;

fn value_of(held: &Holdings, rolimons: Option<&crate::rolimons::Items>) -> AccountValue {
    let mut items: Vec<LimitedItem> = held
        .items
        .iter()
        .map(|h| LimitedItem {
            asset_id: h.asset_id,
            name: h.name.clone(),
            copies: h.copies,
            rap: h.rap,
            rolimons: rolimons.and_then(|r| r.get(&h.asset_id)).cloned(),
        })
        .collect();
    let worth = |i: &LimitedItem| i.rolimons.as_ref().and_then(|r| r.value).unwrap_or(i.rap);
    let total = |each: &dyn Fn(&LimitedItem) -> i64| items.iter().map(|i| each(i).saturating_mul(i64::from(i.copies))).fold(0i64, i64::saturating_add);
    let (rap, value) = (total(&|i| i.rap), rolimons.map(|_| total(&worth)));
    let count = items.iter().map(|i| i.copies).fold(0u32, u32::saturating_add);
    items.sort_by(|a, b| worth(b).cmp(&worth(a)).then(b.copies.cmp(&a.copies)).then_with(|| a.name.cmp(&b.name)));
    items.truncate(TOP_ITEMS);
    AccountValue { count, rap, value, top: items, partial: held.partial, fetched_at: held.fetched_at }
}

fn game_info_of(place_id: i64, g: GameDetails, icon_url: Option<String>) -> GameInfo {
    GameInfo {
        place_id,
        universe_id: g.universe_id,
        root_place_id: g.root_place_id,
        name: g.name,
        creator: g.creator,
        playing: g.playing,
        visits: g.visits,
        max_players: g.max_players,
        icon_url,
        private_servers: g.private_servers,
    }
}

#[tauri::command]
pub async fn target_place(app: AppHandle, s: State<'_, App>, target: LaunchTarget, account_id: Option<i64>) -> Result<i64> {
    let no_game = || AppError::Invalid(tr!("That link doesn't lead to a game."));
    match &target {
        LaunchTarget::Place { place_id, .. }
        | LaunchTarget::Server { place_id, .. }
        | LaunchTarget::PrivateLink { place_id, .. }
        | LaunchTarget::PrivateAccess { place_id, .. } => Ok(*place_id),
        LaunchTarget::Universe { universe_id } => crate::launcher::root_place(&s.api, *universe_id).await,
        LaunchTarget::ShareLink { .. } | LaunchTarget::ShareLinkV2 { .. } => {
            let id = account_id.ok_or_else(|| AppError::Invalid(tr!("Pick an account first: share links open as an account.")))?;
            let cookie = stored_cookie(&s, id)?;
            match crate::launcher::resolve(&s.api, id, &cookie, &target).await {
                Ok((join, _)) => join.place_id().ok_or_else(no_game),
                Err(e) => {
                    record_cookie_error(&app, &s, id, &e)?;
                    Err(e)
                }
            }
        }
        LaunchTarget::FollowUser { .. } => Err(no_game()),
    }
}

#[tauri::command]
pub async fn private_servers_list(
    app: AppHandle,
    s: State<'_, App>,
    place_id: i64,
    account_id: i64,
    cursor: Option<String>,
) -> Result<PrivateServerPage> {
    let cookie = stored_cookie(&s, account_id)?;
    let page = s.api.private_servers(account_id, &cookie, place_id, cursor.as_deref()).await;
    if let Err(e) = &page {
        record_cookie_error(&app, &s, account_id, e)?;
    }
    page
}

/// Recommended / BestLatency need an account's cookie; a guest gets 3 requests a minute.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn servers_list(
    app: AppHandle,
    s: State<'_, App>,
    place_id: i64,
    order: ServerOrder,
    exclude_full: bool,
    limit: u8,
    cursor: Option<String>,
    account_id: Option<i64>,
) -> Result<ServerPage> {
    let cookie = account_id.map(|id| stored_cookie(&s, id)).transpose()?;
    let id = account_id.unwrap_or(0);
    let page = s.api.servers_public(id, cookie.as_ref(), place_id, order, exclude_full, limit, cursor.as_deref()).await;
    if let (Err(e), Some(id)) = (&page, account_id) {
        record_cookie_error(&app, &s, id, e)?;
    }
    page
}

fn action_error(app: &AppHandle, s: &App, account_id: i64, e: AppError) -> AppError {
    if matches!(e, AppError::Challenge) {
        return AppError::Invalid(tr!("Roblox wants a verification for this: do it on roblox.com, then try again."));
    }
    match record_cookie_error(app, s, account_id, &e) {
        Err(stored) => stored,
        Ok(_) => e,
    }
}

#[tauri::command]
pub async fn robux_transactions(app: AppHandle, s: State<'_, App>, account_id: i64, kind: RobuxKind) -> Result<Vec<RobuxTransaction>> {
    unlocked(&s)?;
    let user_id = s.db.account(account_id)?.user_id;
    let cookie = stored_cookie(&s, account_id)?;
    s.api.transactions(account_id, &cookie, user_id, kind).await.map_err(|e| action_error(&app, &s, account_id, e))
}

#[tauri::command]
pub async fn robux_totals(app: AppHandle, s: State<'_, App>, account_id: i64) -> Result<RobuxTotals> {
    unlocked(&s)?;
    let user_id = s.db.account(account_id)?.user_id;
    let cookie = stored_cookie(&s, account_id)?;
    s.api.transaction_totals(account_id, &cookie, user_id).await.map_err(|e| action_error(&app, &s, account_id, e))
}

pub fn instances_changed(app: &AppHandle) {
    let _ = app.emit("instances://changed", ());
    crate::tray::refresh(app);
    app.state::<App>().remote.notify_instances_changed();
}

#[tauri::command]
pub fn instances_list(s: State<'_, App>) -> Vec<Instance> {
    s.tracker.list()
}

#[tauri::command]
pub async fn instance_close(s: State<'_, App>, id: String, force: bool) -> Result<()> {
    s.tracker.get(&id).ok_or(AppError::NotFound)?;
    s.tracker.end_relaunch(&id);
    let Some(target) = s.tracker.mark_closing(&id) else { return Ok(()) };
    let r = close_all(vec![target], force, grace(&s)).await?.pop().unwrap_or(Ok(()));
    if r.is_err() {
        s.tracker.clear_closing(&id);
    }
    r
}

pub(crate) async fn close_timed(app: &AppHandle, id: &str, message: impl FnOnce(String) -> String + Send, detail: &str) -> Result<()> {
    let s = app.state::<App>();
    let Some(i) = s.tracker.get(id) else { return Ok(()) };
    s.tracker.end_relaunch(id);
    let Some(target) = s.tracker.mark_closing(id) else { return Ok(()) };
    let r = close_all(vec![target], false, grace(&s)).await?.pop().unwrap_or(Ok(()));
    if r.is_err() {
        s.tracker.clear_closing(id);
    } else {
        let streamer = s.db.settings().is_ok_and(|v| v.streamer_mode);
        let name = s.db.account(i.account_id).map_or_else(|_| tr!("An account"), |a| crate::launcher::bulk::shown_name(&a, streamer));
        notice(app, false, message(name));
        crate::activity::record(app, Some(i.account_id), Some(id), ActivityKind::Closed, Some(detail));
    }
    instances_changed(app);
    r
}

#[tauri::command]
pub async fn instance_move(
    app: AppHandle,
    s: State<'_, App>,
    id: String,
    target: LaunchTarget,
    fps_cap: Option<u32>,
) -> Result<LaunchInfo> {
    let fps_cap = launch_fps(fps_cap)?;
    let _single = s.bulk.begin_single_launch()?;
    let kills = s.bulk.kills();
    let inst = s.tracker.get(&id).ok_or(AppError::NotFound)?;
    if let Some(why) = crate::network::blocked(&s) {
        return Err(AppError::Wait(why));
    }
    let target = hop_target(&s, &inst, target).await?;
    if let Some(why) = crate::launcher::update::update_hold(&s, 1).await {
        return Err(AppError::Wait(why));
    }
    crate::launcher::launch_check(&s, inst.account_id, &target).await?;
    s.tracker.end_relaunch(&id);
    if let Some(pid) = s.tracker.mark_closing(&id) {
        if let Err(e) = close_all(vec![pid], false, grace(&s)).await?.pop().unwrap_or(Ok(())) {
            s.tracker.clear_closing(&id);
            return Err(e);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while s.tracker.get(&id).is_some_and(|i| i.state != InstanceState::Exited) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    if s.bulk.kills() != kills {
        return Err(AppError::Invalid(tr!("Launch cancelled by Stop all.")));
    }
    log::info!("moving account {} from instance {id}", inst.account_id);
    Ok(launch_tracked(&app, &s, inst.account_id, target, None, fps_cap.or(inst.fps_cap), false, None).await?.0)
}

async fn hop_target(s: &App, inst: &Instance, target: LaunchTarget) -> Result<LaunchTarget> {
    let (Some(place), Some(job)) = (inst.place_id, inst.job_id.as_deref()) else { return Ok(target) };
    let cookie = crate::launcher::account_cookie(s, inst.account_id)?;
    let (join, _) = crate::launcher::resolve(&s.api, inst.account_id, &cookie, &target).await?;
    match join {
        crate::launcher::Join::Job { job_id, .. } if job_id.eq_ignore_ascii_case(job) => {
            Err(AppError::Invalid(tr!("This account is already in that server.")))
        }
        crate::launcher::Join::Game { place_id, launch_data: None } if place_id == place => {
            let servers = crate::launcher::bulk::server_page(&s.api, inst.account_id, &cookie, place, crate::model::ServerOrder::OccupancyAsc).await?;
            Ok(crate::launcher::bulk::smallest_other(&servers, job).map_or(target, |job_id| LaunchTarget::Server { place_id, job_id }))
        }
        _ => Ok(target),
    }
}

fn grace(s: &App) -> Duration {
    Duration::from_secs(u64::from(
        s.db.settings().inspect_err(|e| log::debug!("could not read settings, close grace 5 s: {e}")).map_or(5, |v| v.close_grace_s),
    ))
}

async fn close_all(targets: Vec<(u32, Option<u64>)>, force: bool, grace: Duration) -> Result<Vec<Result<()>>> {
    blocking(move || {
        std::thread::scope(|sc| {
            let jobs: Vec<_> = targets
                .into_iter()
                .map(|(pid, t0)| sc.spawn(move || crate::instances::process::close(pid, t0, force, grace)))
                .collect();
            jobs.into_iter()
                .map(|j| j.join().unwrap_or_else(|_| Err(AppError::Internal("close panicked".into()))))
                .collect()
        })
    }).await
}

/// Roblox hands a launch to its idle tray copy, and the client RoALT started exits at once.
pub(crate) async fn close_idle_tray_copies(s: &App) {
    let copies: Vec<_> = crate::instances::process::idle_tray_copies()
        .into_iter()
        .filter(|p| !s.tracker.follows(p.pid))
        .map(|p| (p.pid, Some(p.start_time)))
        .collect();
    if copies.is_empty() {
        return;
    }
    log::info!("closing {} idle Roblox tray process(es)", copies.len());
    match close_all(copies, true, Duration::ZERO).await {
        Ok(results) => results.into_iter().filter_map(|r| r.err()).for_each(|e| log::warn!("could not close Roblox's tray process: {e}")),
        Err(e) => log::warn!("could not close Roblox's tray processes: {e}"),
    }
}

/// Roblox starts a tray copy as a client's window closes.
const TRAY_COPY_CHECKS: [Duration; 2] = [Duration::from_secs(3), Duration::from_secs(12)];

pub(crate) fn sweep_tray_copies(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        for wait in TRAY_COPY_CHECKS {
            tokio::time::sleep(wait).await;
            close_idle_tray_copies(&app.state::<App>()).await;
        }
    });
}

#[tauri::command]
pub async fn instances_close_all(s: State<'_, App>) -> Result<()> {
    close_running(&s).await
}

pub(crate) async fn close_running(s: &App) -> Result<()> {
    s.tracker.cancel_relaunches();
    let running: Vec<Instance> = s.tracker.list().into_iter().filter(|i| i.state != InstanceState::Exited).collect();
    let (ids, targets): (Vec<String>, Vec<_>) =
        running.into_iter().filter_map(|i| Some((i.id.clone(), s.tracker.mark_closing(&i.id)?))).unzip();
    for (id, r) in ids.iter().zip(close_all(targets, false, grace(s)).await?) {
        if let Err(e) = r {
            log::warn!("could not close Roblox client of instance {id}: {e}");
            s.tracker.clear_closing(id);
        }
    }
    Ok(())
}

#[tauri::command]
pub fn cpu_topology() -> Vec<u8> {
    crate::instances::limits::efficiency_classes()
}

pub fn cores() -> u32 {
    std::thread::available_parallelism().map_or(1, |n| n.get() as u32)
}

pub(crate) fn launch_fps(f: Option<u32>) -> Result<Option<u32>> {
    let f = f.filter(|&f| f != 0);
    if let Some(f) = f {
        check_fps(f)?;
    }
    Ok(f)
}

fn check_fps(f: u32) -> Result<()> {
    if f != 0 && !crate::launcher::client_settings::RANGE.contains(&f) {
        return Err(AppError::Invalid(tr!("The FPS cap must be 0 (off) or 5 to 360.")));
    }
    Ok(())
}

fn check_limits(l: &Limits) -> Result<()> {
    if l.cpu_cap.is_some_and(|c| !(1..=100).contains(&c)) {
        return Err(AppError::Invalid(tr!("The CPU limit must be between 1 and 100 %.")));
    }
    if l.trim_every_min.is_some_and(|m| m > 24 * 60) {
        return Err(AppError::Invalid(tr!("Trimming can be at most once a day apart.")));
    }
    if l.affinity == Some(0) {
        return Err(AppError::Invalid(tr!("Pick at least one CPU core.")));
    }
    Ok(())
}

#[tauri::command]
pub async fn instance_set_limits(app: AppHandle, s: State<'_, App>, id: String, limits: Limits) -> Result<()> {
    check_limits(&limits)?;
    let (prev, client) = s.tracker.set_limits(&id, limits).ok_or(AppError::NotFound)?;
    instances_changed(&app);
    let kept = id.clone();
    if client.is_none() {
        remember_client(&app, &s, &kept);
        return Ok(());
    }
    let app2 = app.clone();
    let r = blocking(move || {
        let s = app2.state::<App>();
        let v = s.db.settings().unwrap_or_else(|e| {
            log::warn!("could not read settings for the limits of {id}; using defaults: {e}");
            Default::default()
        });
        let held = s.tracker.throttle(v.mem_throttle.mb).0;
        let plan = crate::instances::limits::plan_now(&s, &v, &s.tracker.clients(), &held).0;
        match plan.into_iter().find(|c| c.0 == id) {
            Some((_, pid, t0, l)) => s.limiter.apply(&id, pid, t0, l).map_err(|e| (id, e)),
            None => Ok(()),
        }
    }).await?;
    if let Err((id, e)) = r {
        s.tracker.set_limits(&id, prev);
        instances_changed(&app);
        return Err(e);
    }
    remember_client(&app, &s, &kept);
    Ok(())
}

#[tauri::command]
pub async fn instances_apply_limits(app: AppHandle, s: State<'_, App>, limits: Limits) -> Result<u32> {
    check_limits(&limits)?;
    let ids: Vec<String> = s
        .tracker
        .list()
        .into_iter()
        .filter(|i| i.state != InstanceState::Exited)
        .map(|i| i.id)
        .collect();
    let mut updated = 0u32;
    for id in &ids {
        if s.tracker.set_limits(id, limits).is_some() {
            updated += 1;
        }
    }
    instances_changed(&app);
    let app2 = app.clone();
    blocking(move || {
        let s = app2.state::<App>();
        let v = s.db.settings().unwrap_or_default();
        let held = s.tracker.throttle(v.mem_throttle.mb).0;
        let plan = crate::instances::limits::plan_now(&s, &v, &s.tracker.clients(), &held).0;
        for (id, pid, t0, l) in plan {
            if let Err(e) = s.limiter.apply(&id, pid, t0, l) {
                log::warn!("bulk limits: could not apply to {id}: {e}");
            }
        }
    })
    .await?;
    Ok(updated)
}

fn remember_client(app: &AppHandle, s: &App, id: &str) {
    let Some(i) = s.tracker.get(id) else { return };
    let prefs = crate::model::ClientPrefs { limits: i.limits, anti_afk: i.anti_afk };
    let inherited = s.db.account(i.account_id).and_then(|a| {
        let groups = s.db.groups()?;
        Ok(crate::storage::with_group_defaults(AccountSummary { client_limits: None, ..a }, &groups).client_limits.unwrap_or_default())
    });
    let keep = if inherited.is_ok_and(|base| base == prefs) { None } else { Some(&prefs) };
    match s.db.set_client_limits(i.account_id, keep) {
        Ok(()) => accounts_changed(app),
        Err(e) => log::warn!("the limits of account {} aren't remembered: {e}", i.account_id),
    }
}

#[tauri::command]
pub fn instance_set_anti_afk(app: AppHandle, s: State<'_, App>, id: String, enabled: bool) -> Result<()> {
    if !s.tracker.set_anti_afk(&id, enabled) {
        return Err(AppError::NotFound);
    }
    instances_changed(&app);
    remember_client(&app, &s, &id);
    Ok(())
}

#[tauri::command]
pub async fn instance_take_control(app: AppHandle, s: State<'_, App>, id: String, on: bool) -> Result<()> {
    if !s.tracker.set_held(&id, on) {
        return Err(AppError::NotFound);
    }
    let account_id = s.tracker.get(&id).map(|i| i.account_id);
    crate::activity::record(&app, account_id, Some(&id), ActivityKind::Held, Some(if on { "on" } else { "off" }));
    crate::instances::rejoin::retry_now();
    instances_changed(&app);
    let Some(pid) = client_pid(&s, &id)?.filter(|_| on) else { return Ok(()) };
    if s.tracker.get(&id).is_some_and(|i| i.micro) {
        let id2 = id.clone();
        blocking(move || crate::instances::window::micro(&id2, pid, false, (0, 0))).await??;
        s.tracker.set_micro(&id, None);
        instances_changed(&app);
    }
    tauri::async_runtime::spawn_blocking(move || crate::instances::audio::set_mute(pid, false));
    blocking(move || crate::instances::window::show(pid, crate::instances::window::Show::Focus)).await?
}

#[tauri::command]
pub async fn instance_trim(app: AppHandle, s: State<'_, App>, id: String) -> Result<(u64, u64)> {
    s.tracker.get(&id).ok_or(AppError::NotFound)?;
    let (_, pid, t0, _) = s
        .tracker
        .clients()
        .into_iter()
        .find(|c| c.0 == id)
        .ok_or_else(|| AppError::Invalid(tr!("That client hasn't started yet, or has closed.")))?;
    blocking(move || app.state::<App>().limiter.logged_trim("by hand", pid, t0)).await?
}

fn client_pid(s: &App, id: &str) -> Result<Option<u32>> {
    s.tracker.get(id).ok_or(AppError::NotFound)?;
    Ok(s.tracker.clients().into_iter().find(|c| c.0 == id).map(|c| c.1))
}

fn not_started() -> AppError {
    AppError::Invalid(tr!("That client hasn't started yet, or has closed."))
}

pub(crate) fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(|e| AppError::Internal(e.to_string()))
}

#[tauri::command]
pub async fn instance_thumbnail(s: State<'_, App>, id: String, max_w: u32, known: u32) -> Result<tauri::ipc::Response> {
    s.tracker.get(&id).ok_or(AppError::NotFound)?;
    let pid = s.tracker.window_pid(&id);
    let max_w = (max_w > 0).then(|| max_w.clamp(16, 1280));
    let preview = blocking(move || crate::instances::window::preview(pid, max_w, false)).await?;
    Ok(tauri::ipc::Response::new(preview.to_bytes(known)))
}

/// Live previews would get Windows' yellow capture frame.
#[tauri::command]
pub fn instance_thumbs(app: AppHandle, s: State<'_, App>, places: Vec<crate::instances::thumbs::ThumbPlace>) -> Result<()> {
    #[cfg(windows)]
    {
        let w = app.get_webview_window("main").ok_or(AppError::NotFound)?;
        // Tauri's HWND comes from its own `windows` version.
        let dest = windows::Win32::Foundation::HWND(w.hwnd()?.0 as _);
        let window_of = |id: &str| {
            let pid = client_pid(&s, id).ok().flatten()?;
            crate::instances::process::main_window(pid).filter(|&(_, minimized)| !minimized).map(|(h, _)| h)
        };
        crate::instances::thumbs::place(dest, w.scale_factor()?, &places, window_of);
    }
    #[cfg(not(windows))]
    {
        let _ = (app, s, places);
    }
    Ok(())
}

#[tauri::command]
pub async fn instance_show(s: State<'_, App>, id: String, what: crate::instances::window::Show) -> Result<()> {
    let pid = client_pid(&s, &id)?.ok_or_else(not_started)?;
    blocking(move || crate::instances::window::show(pid, what)).await?
}

#[tauri::command]
pub async fn instances_show_all(s: State<'_, App>, what: crate::instances::window::Show) -> Result<()> {
    if what == crate::instances::window::Show::Focus {
        return Err(AppError::Invalid(tr!("Only one client can be in front.")));
    }
    let pids: Vec<u32> = s.tracker.clients().into_iter().map(|c| c.1).collect();
    blocking(move || crate::instances::window::show_all(&pids, what)).await
}

/// Roblox may keep the window bigger than asked: returns the client area it got.
#[tauri::command]
pub async fn instance_micro(app: AppHandle, s: State<'_, App>, id: String, on: bool, size: Option<(u32, u32)>) -> Result<(u32, u32)> {
    let pid = client_pid(&s, &id)?.ok_or_else(not_started)?;
    let id2 = id.clone();
    let v = s.db.settings()?;
    let inst = s.tracker.get(&id);
    let own = inst.as_ref().and_then(|i| s.db.account(i.account_id).ok()?.profile);
    let rule = inst.and_then(|i| s.db.game_rule_for(&i));
    let v = crate::performance::layered(&v, rule.as_ref(), own.as_ref());
    let wanted = size.unwrap_or((v.micro_width, v.micro_height));
    check_window_size(wanted)?;
    let size = blocking(move || crate::instances::window::micro(&id2, pid, on, wanted)).await??;
    s.tracker.set_micro(&id, on.then_some(wanted));
    instances_changed(&app);
    Ok(size)
}

fn check_window_size((w, h): (u32, u32)) -> Result<()> {
    if !(16..=7680).contains(&w) || !(16..=4320).contains(&h) {
        return Err(AppError::Invalid(tr!("A window can be 16 to 7680 pixels wide and 16 to 4320 high.")));
    }
    Ok(())
}

#[tauri::command]
pub async fn instances_tile(app: AppHandle, s: State<'_, App>, micro: bool) -> Result<usize> {
    let v = s.db.settings()?;
    let layout_on = v.window_layout != WindowLayout::Off;
    let played = if layout_on { crate::instances::limits::played(&s) } else { Vec::new() };
    let account_of = |id: &str| s.tracker.get(id).map(|i| i.account_id);
    let left_alone = |id: &str| s.tracker.get(id).is_some_and(|i| i.held || played.contains(&i.account_id));
    let clients: Vec<(String, u32)> = s.tracker.clients().into_iter().filter(|c| !left_alone(&c.0)).map(|c| (c.0, c.1)).collect();
    let Some(area) = crate::instances::layout_area(&app, &v.layout_monitor) else {
        log::warn!("monitor unreadable, nothing laid out");
        return Ok(0);
    };
    let size = micro.then_some((v.micro_width, v.micro_height));
    s.tracker.layout_gen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let cells = blocking(move || crate::instances::window::tile(&clients, area, size)).await?;
    for (id, placed) in &cells {
        if let Some(small) = placed {
            s.tracker.set_micro(id, *small);
        }
    }
    if layout_on {
        s.tracker.set_slots(cells.iter().filter_map(|(id, _)| account_of(id)).collect(), !micro && v.window_layout == WindowLayout::Fit);
        let mut rest: Vec<i64> = s
            .tracker
            .list()
            .into_iter()
            .filter(|i| i.state != crate::model::InstanceState::Exited && !played.contains(&i.account_id))
            .map(|i| i.account_id)
            .collect();
        for a in s.tracker.pending_slots() {
            if !played.contains(&a) && !rest.contains(&a) {
                rest.push(a);
            }
        }
        s.tracker.reserve_slots(&rest, false);
    }
    instances_changed(&app);
    Ok(cells.iter().filter(|c| c.1.is_some()).count())
}

#[tauri::command]
pub fn monitors(app: AppHandle) -> Result<Vec<crate::model::MonitorInfo>> {
    let primary = app.primary_monitor()?.and_then(|m| m.name().cloned());
    Ok(app
        .available_monitors()?
        .into_iter()
        .filter_map(|m| {
            let id = m.name()?.clone();
            let size = m.size();
            Some(crate::model::MonitorInfo { primary: primary.as_ref() == Some(&id), id, width: size.width, height: size.height })
        })
        .collect())
}

const PREVIEW_FOR: Duration = Duration::from_secs(6);
static PREVIEW_ROUND: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[tauri::command]
pub async fn layout_preview(app: AppHandle, s: State<'_, App>, account_ids: Vec<i64>, running: String) -> Result<()> {
    use std::sync::atomic::Ordering;
    use tauri::{PhysicalPosition, PhysicalSize};
    let v = s.db.settings()?;
    if v.window_layout == WindowLayout::Off {
        return Err(AppError::Invalid(tr!("Pick Fit or Tiny to see where the windows go.")));
    }
    let accounts = s.db.accounts()?;
    let played = crate::instances::limits::played(&s);
    let ids: Vec<i64> = account_ids.iter().copied().filter(|id| accounts.iter().any(|a| a.id == *id) && !played.contains(id)).collect();
    let area = crate::instances::layout_area(&app, &v.layout_monitor).ok_or(AppError::Internal("monitor unreadable".into()))?;
    let (slots, live) = s.tracker.preview_slots(&ids);
    let frame = crate::instances::frame_size(s.tracker.clients().iter().map(|c| c.1));
    let name = |id: i64| accounts.iter().find(|a| a.id == id).map(|a| crate::launcher::bulk::shown_name(a, v.streamer_mode)).unwrap_or_default();
    let cells: Vec<serde_json::Value> = slots
        .iter()
        .enumerate()
        .filter_map(|(slot, &account)| {
            let ((x, y, w, h), _) = crate::instances::window::slot_rect(v.window_layout, slot, slots.len(), area, frame, (v.micro_width, v.micro_height))?;
            let order = ids.contains(&account).then(|| account_ids.iter().position(|&a| a == account).map(|i| i + 1)).flatten();
            Some(serde_json::json!({ "x": x - area.0, "y": y - area.1, "w": w, "h": h, "order": order, "name": name(account), "running": order.is_none() && live.contains(&account) }))
        })
        .collect();
    if cells.is_empty() {
        return Err(AppError::Invalid(tr!("Pick accounts to see where their windows go.")));
    }
    let data = serde_json::json!({ "cells": cells, "running": running });
    close_layout_previews(&app);
    // A destroyed window's label stays taken until the event loop has ended it.
    let label = format!("{PREVIEW}-{}", PREVIEW_ROUND.fetch_add(1, Ordering::Relaxed) + 1);
    let mut builder = WebviewWindowBuilder::new(&app, &label, WebviewUrl::App("index.html".into()));
    if let Some(args) = crate::cdp_args() {
        builder = builder.additional_browser_args(&args);
    }
    let w = builder
        .initialization_script(format!("window.__ROALT_LAYOUT_PREVIEW__ = {data};"))
        .title("RoALT")
        .data_directory(s.data_dir.join("webview"))
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .focused(false)
        .focusable(false)
        .resizable(false)
        .visible(false)
        .on_page_load(|w, p| {
            if p.event() == tauri::webview::PageLoadEvent::Finished {
                let _ = w.show();
            }
        })
        .build()?;
    let timer = (app.clone(), label);
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(PREVIEW_FOR).await;
        if let Some(w) = timer.0.get_webview_window(&timer.1) {
            let _ = w.destroy();
        }
    });
    let placed = w
        .set_position(PhysicalPosition::new(area.0, area.1))
        .and_then(|()| w.set_size(PhysicalSize::new(area.2.max(1) as u32, area.3.max(1) as u32)))
        .and_then(|()| w.set_ignore_cursor_events(true));
    if let Err(e) = placed {
        let _ = w.destroy();
        return Err(e.into());
    }
    Ok(())
}

const PREVIEW: &str = "layout-preview";

#[tauri::command]
pub fn layout_preview_stop(app: AppHandle) {
    close_layout_previews(&app);
}

pub fn close_layout_previews(app: &AppHandle) {
    for (label, w) in app.webview_windows() {
        if label.starts_with(PREVIEW) {
            let _ = w.destroy();
        }
    }
}

#[tauri::command]
pub async fn instances_metrics(app: AppHandle) -> Result<Vec<ClientMetrics>> {
    blocking(move || {
        let s = app.state::<App>();
        let mut out = s.metrics.sample(&s.tracker.clients());
        if out.iter().any(|m| m.fps.is_none()) {
            let now = now_ms();
            let seen = s.tracker.seen(now);
            for m in out.iter_mut().filter(|m| m.fps.is_none()) {
                m.frame_why = seen.iter().find(|c| c.id == m.instance_id).and_then(|c| crate::instances::tuner::client_why(c.pid, c.hung, c.loads, c.in_game_at, now));
            }
        }
        out
    }).await
}

const QOS_KEY: &str = "qos:applied";

pub(crate) fn bandwidth(s: &App) -> Result<BandwidthStatus> {
    let kbps = s.db.settings()?.bandwidth_kbps;
    let now = now_ms();
    let boot = crate::instances::qos::boot_ms(now);
    let applied = s.db.cache_get(QOS_KEY, i64::MAX / 2, now)?.is_some_and(|(_, at)| crate::instances::qos::applied_this_boot(at, boot));
    Ok(BandwidthStatus { kbps, active: kbps > 0 && applied })
}

#[tauri::command]
pub fn bandwidth_status(s: State<'_, App>) -> Result<BandwidthStatus> {
    bandwidth(&s)
}

#[tauri::command]
pub async fn bandwidth_apply(s: State<'_, App>, kbps: u32) -> Result<BandwidthStatus> {
    crate::instances::qos::script(kbps)?;
    blocking(move || crate::instances::qos::apply(kbps)).await??;
    {
        let _change = s.db.settings_change();
        let mut v = s.db.settings()?;
        v.bandwidth_kbps = kbps;
        s.db.save_settings(&v)?;
    }
    s.db.cache_put(QOS_KEY, "", crate::instances::qos::boot_ms(now_ms()))?;
    bandwidth(&s)
}

#[tauri::command]
pub fn frame_timing_status() -> FrameTiming {
    crate::instances::frames::status()
}

#[tauri::command]
pub async fn frame_timing_allow() -> Result<FrameTiming> {
    blocking(crate::instances::frames::allow).await??;
    Ok(crate::instances::frames::status())
}

#[tauri::command]
pub async fn system_usage(app: AppHandle) -> Result<Option<crate::model::SystemUsage>> {
    blocking(move || app.state::<App>().metrics.system()).await
}

#[tauri::command]
pub async fn own_usage(app: AppHandle) -> Result<crate::model::OwnUsage> {
    blocking(move || app.state::<App>().metrics.own()).await
}

#[tauri::command]
pub fn instance_stop_relaunch(app: AppHandle, s: State<'_, App>, id: String) {
    s.tracker.end_relaunch(&id);
    crate::instances::rejoin::retry_now();
    instances_changed(&app);
}

#[tauri::command]
pub fn instances_retry_relaunch() {
    crate::instances::rejoin::retry_now();
}

#[tauri::command]
pub fn relaunch_outage() -> Option<i64> {
    crate::instances::rejoin::outage_since()
}

#[tauri::command]
pub fn away_report() -> Option<NightReport> {
    crate::activity::pending()
}

#[tauri::command]
pub fn away_dismiss() {
    crate::activity::dismiss();
}

#[tauri::command]
pub fn instances_clear_ended(app: AppHandle, s: State<'_, App>) {
    s.tracker.clear_ended();
    instances_changed(&app);
}

#[tauri::command]
pub async fn multi_instance_status(app: AppHandle) -> Result<MultiInstanceStatus> {
    blocking(move || {
        let s = app.state::<App>();
        let v = s.db.settings()?;
        retake_multi(&s, &v);
        Ok(s.multi.status(v.multi_instance, v.protect_shared_login))
    }).await?
}

pub(crate) fn retake_multi(s: &App, v: &Settings) {
    if v.multi_instance && !s.multi.is_active() && s.multi.enable().is_ok() {
        protect_running(s, v);
    }
}

fn protect_running(s: &App, v: &Settings) {
    if v.protect_shared_login && (s.multi.in_flight() || s.tracker.any_running() || s.multi.has_survivors()) {
        s.multi.lock_shared();
    }
}

#[tauri::command]
pub async fn multi_instance_set(app: AppHandle, enabled: bool) -> Result<MultiInstanceStatus> {
    blocking(move || {
        let s = app.state::<App>();
        let change = s.db.settings_change();
        let mut v = s.db.settings()?;
        v.multi_instance = enabled;
        s.db.save_settings(&v)?;
        drop(change);
        if enabled {
            s.multi.clear_holders_cache();
            match s.multi.enable() {
                Ok(()) => protect_running(&s, &v),
                Err(e) => log::info!("multi-instance not active yet: {e}"),
            }
        } else {
            s.multi.disable();
        }
        Ok(s.multi.status(v.multi_instance, v.protect_shared_login))
    }).await?
}

#[tauri::command]
pub async fn multi_instance_take_over(app: AppHandle) -> Result<MultiInstanceStatus> {
    blocking(move || {
        let s = app.state::<App>();
        let v = s.db.settings()?;
        if !v.multi_instance {
            return Err(AppError::Invalid(tr!("Turn on multi-instance first.")));
        }
        s.multi.take_over()?;
        protect_running(&s, &v);
        follow_outside(&app, &s);
        Ok(s.multi.status(v.multi_instance, v.protect_shared_login))
    }).await?
}

fn follow_outside(app: &AppHandle, s: &App) {
    use crate::instances::{LOG_SKEW_SECS, logwatch, process};
    let (Some(dir), Ok(accounts)) = (logwatch::logs_dir(), s.db.accounts()) else { return };
    let (mut followed, mut left) = (0, 0);
    for p in process::roblox_processes().into_iter().filter(|p| !s.tracker.follows(p.pid)) {
        let mut facts = logwatch::LogFacts::default();
        let read = logwatch::log_started_at(&dir, p.start_time, LOG_SKEW_SECS)
            .and_then(|log| logwatch::read_new(&log, 0, &mut facts, |_, _| {}).ok().map(|offset| (log, offset)));
        let account = facts.user_id.and_then(|u| accounts.iter().find(|a| a.user_id == u));
        let found = read.is_some();
        let (Some((log, offset)), Some(account), Some(place_id)) = (read, account, facts.place_id) else {
            let (joined, known) = (facts.user_id.is_some(), account.is_some());
            log::info!("take-over: client {} not followed (log found: {found}, in a game: {joined}, RoALT's account: {known})", p.pid);
            left += 1;
            continue;
        };
        let info = LaunchInfo {
            account_id: account.id,
            pid: p.pid,
            browser_tracker_id: facts.browser_tracker_id.unwrap_or(0),
            place_id: Some(place_id),
            started_at: i64::try_from(p.start_time * 1000).unwrap_or(0),
            via_bootstrapper: false,
            warning: None,
            fps_cap: None,
            fps_in_force: None,
            fps_source: Default::default(),
            pid_start: Some(p.start_time),
            universe_id: None,
            gpu: crate::instances::process::exe_path(p.pid).as_deref().and_then(crate::mods::lanes::of),
        };
        let inst = track(s, &info, LaunchTarget::Place { place_id, launch_data: None }, true);
        s.tracker.bind_log(&inst.id, log, offset, facts);
        s.multi.adopt(&[(p.pid, p.start_time)]);
        log::info!("take-over: client {} is account {}'s: followed as instance {}", p.pid, account.id, inst.id);
        followed += 1;
    }
    if followed > 0 {
        instances_changed(app);
    }
    if left > 0 {
        notice(app, false, tr!("A Roblox client that isn't in a game yet, or plays a Roblox user RoALT doesn't have, isn't shown in Overview."));
    }
}

#[tauri::command]
pub async fn roblox_close_all(s: State<'_, App>) -> Result<MultiInstanceStatus> {
    close_roblox(&s, false, false).await
}

#[tauri::command]
pub fn window_to_tray(window: tauri::Window) {
    crate::hide_main(&window);
}

#[tauri::command]
pub fn app_quit(app: AppHandle) {
    app.exit(0);
}

#[tauri::command]
pub async fn panic_kill(s: State<'_, App>) -> Result<MultiInstanceStatus> {
    kill_all(&s).await
}

pub fn set_panic_hotkey(app: &AppHandle, old: &str, key: &str) -> Result<()> {
    swap_hotkey(app, old, key, "panic")?;
    *PANIC_KEY.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = if key.is_empty() { None } else { parse_hotkey(key).ok() };
    Ok(())
}

static PANIC_KEY: std::sync::Mutex<Option<tauri_plugin_global_shortcut::Shortcut>> = std::sync::Mutex::new(None);

pub fn is_panic_key(key: &tauri_plugin_global_shortcut::Shortcut) -> bool {
    PANIC_KEY.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() == Some(key)
}


fn swap_hotkey(app: &AppHandle, old: &str, key: &str, what: &str) -> Result<()> {
    use tauri_plugin_global_shortcut::GlobalShortcutExt;
    let parse = parse_hotkey;
    let new = if key.is_empty() { None } else { Some(parse(key)?) };
    let gs = app.global_shortcut();
    let old = parse(old).ok().filter(|&o| gs.is_registered(o));
    if new == old {
        return Ok(());
    }
    if let Some(o) = old
        && let Err(e) = gs.unregister(o)
    {
        log::warn!("could not unregister the old {what} hotkey: {e}");
    }
    if let Some(n) = new
        && let Err(e) = gs.register(n)
    {
        if let Some(o) = old
            && let Err(e) = gs.register(o)
        {
            log::warn!("could not re-register the old {what} hotkey; none is bound: {e}");
        }
        log::warn!("could not register the {what} hotkey {key}: {e}");
        return Err(AppError::Invalid(tr!("Windows wouldn't give RoALT {key}: another app probably uses it. Pick another.", key = key)));
    }
    Ok(())
}

pub(crate) fn parse_hotkey(k: &str) -> Result<tauri_plugin_global_shortcut::Shortcut> {
    k.parse().map_err(|_| AppError::Invalid(tr!("\"{k}\" isn't a key combination, like Ctrl+Shift+F12.", k = k.chars().take(32).collect::<String>())))
}

pub(crate) async fn kill_all(s: &App) -> Result<MultiInstanceStatus> {
    log::info!("kill all Roblox");
    s.bulk.kill();
    s.tracker.mark_all_closing();
    for r in close_all(s.tracker.bootstrappers(), true, Duration::ZERO).await? {
        if let Err(e) = r {
            log::warn!("could not close a bootstrapper: {e}");
        }
    }
    close_roblox(s, true, true).await
}

async fn close_roblox(s: &App, force: bool, keep_closing: bool) -> Result<MultiInstanceStatus> {
    s.tracker.cancel_relaunches();
    for i in s.tracker.list() {
        s.tracker.mark_closing(&i.id);
    }
    let procs = crate::instances::process::roblox_processes();
    let targets = procs.iter().map(|p| (p.pid, Some(p.start_time))).collect();
    for (p, r) in procs.iter().zip(close_all(targets, force, grace(s)).await?) {
        if let Err(e) = r {
            log::warn!("could not close Roblox process {}: {e}", p.pid);
            for i in s.tracker.list().iter().filter(|i| !keep_closing && i.pid == p.pid && i.state != InstanceState::Exited) {
                s.tracker.clear_closing(&i.id);
            }
        }
    }
    let v = s.db.settings()?;
    s.multi.clear_holders_cache();
    retake_multi(s, &v);
    if v.multi_instance && !s.multi.is_active() {
        let helpers = s.multi.roblox_helper_holders();
        if !helpers.is_empty() {
            for ((pid, _), r) in helpers.iter().zip(close_all(helpers.clone(), force, grace(s)).await?) {
                if let Err(e) = r {
                    log::warn!("could not close Roblox helper process {pid}: {e}");
                }
            }
            s.multi.clear_holders_cache();
            retake_multi(s, &v);
        }
    }
    Ok(s.multi.status(v.multi_instance, v.protect_shared_login))
}

fn diagnostics_sources(s: &App) -> Result<crate::diagnostics::Sources> {
    #[cfg(windows)]
    let os_desc = {
        use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
        let reg = |value| crate::launcher::client::reg_string(HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", Some(value)).unwrap_or_default();
        format!("{} {} (build {})", reg("ProductName"), reg("DisplayVersion"), reg("CurrentBuildNumber"))
    };
    #[cfg(not(windows))]
    let os_desc = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|txt| {
            txt.lines()
                .find_map(|l| l.strip_prefix("PRETTY_NAME="))
                .map(|v| v.trim_matches('"').to_owned())
        })
        .unwrap_or_else(|| std::env::consts::OS.to_owned());
    let v = s.db.settings()?;
    let multi = s.multi.status(v.multi_instance, v.protect_shared_login);
    let head = format!(
        "RoALT {} on {os_desc}\nMulti-instance: {}, lock held: {}{}\nPerformance: {}\n",
        env!("CARGO_PKG_VERSION"),
        v.multi_instance,
        multi.active,
        multi.message.map(|m| format!(" ({m}; blocked by {:?})", multi.blocked_by)).unwrap_or_default(),
        crate::performance::of(&v, None, now_ms()),
    );
    let mut names: Vec<String> = s
        .db
        .accounts()?
        .into_iter()
        .flat_map(|a| [a.username, a.display_name, a.alias, a.user_id.to_string()])
        .collect();
    names.extend(s.db.favourites()?.into_iter().map(|f| f.name));
    let mut roblox_logs = s.tracker.live_logs();
    for crash in s.db.crashes()?.iter().filter(|c| c.has_log).take(5) {
        if let Ok(path) = s.db.crash_log(crash.id) {
            let path = std::path::PathBuf::from(path);
            if !roblox_logs.contains(&path) {
                roblox_logs.push(path);
            }
        }
    }
    roblox_logs.truncate(5);
    Ok(crate::diagnostics::Sources { head, roalt_log: s.data_dir.join("logs").join("roalt.log"), roblox_logs, names })
}

#[tauri::command]
pub async fn diagnostics_text(s: State<'_, App>) -> Result<String> {
    let src = diagnostics_sources(&s)?;
    blocking(move || crate::diagnostics::report(&src, crate::diagnostics::FOR_CLIPBOARD)).await
}

#[tauri::command]
pub async fn diagnostics_save(s: State<'_, App>, path: String) -> Result<()> {
    let src = diagnostics_sources(&s)?;
    let text = blocking(move || crate::diagnostics::report(&src, crate::diagnostics::FOR_FILE)).await?;
    crate::vault::backup::write_atomic(Path::new(&path), text.as_bytes())
}

#[tauri::command(async)]
pub fn server_history(s: State<'_, App>, account_id: i64) -> Result<Vec<crate::model::ServerVisit>> {
    s.db.servers(account_id)
}

#[tauri::command(async)]
pub fn server_history_recent(s: State<'_, App>) -> Result<Vec<crate::model::PlayedServer>> {
    s.db.recent_servers()
}

#[tauri::command(async)]
pub fn crashes_list(s: State<'_, App>) -> Result<Vec<Crash>> {
    s.db.crashes()
}

#[tauri::command]
pub fn crash_open_log(app: AppHandle, s: State<'_, App>, id: i64) -> Result<()> {
    use tauri_plugin_opener::OpenerExt;
    let path = s.db.crash_log(id)?;
    if !Path::new(&path).is_file() {
        return Err(AppError::Invalid(tr!("That client log is gone; Roblox deletes old logs.")));
    }
    app.opener().open_path(path, None::<&str>).map_err(|e| AppError::Internal(e.to_string()))
}

pub(crate) fn favourite_accounts(s: &App, f: &Favourite) -> Result<Vec<i64>> {
    let mut ids = f.account_ids.clone();
    if !f.options.group_ids.is_empty() {
        let members = s.db.accounts()?.into_iter().filter(|a| a.group_ids.iter().any(|g| f.options.group_ids.contains(g)));
        for a in members {
            if !ids.contains(&a.id) {
                ids.push(a.id);
            }
        }
    }
    Ok(ids)
}
const FAVOURITE_AAD: &[u8] = b"roalt.favourite";

pub(crate) fn favourite_of(s: &App, row: crate::storage::FavouriteRow) -> Result<Favourite> {
    let json = s.vault.decrypt(FAVOURITE_AAD, &row.target)?;
    let target = serde_json::from_slice(&json).map_err(|e| {
        log::warn!("favourite {} target unreadable: {:?} at {}:{}", row.id, e.classify(), e.line(), e.column());
        AppError::Crypto
    })?;
    Ok(Favourite {
        id: row.id,
        name: row.name,
        target,
        account_ids: row.account_ids,
        in_tray: row.in_tray,
        sort_order: row.sort_order,
        options: row.options,
    })
}

#[tauri::command(async)]
pub fn favourites_list(s: State<'_, App>) -> Result<Vec<Favourite>> {
    s.db.favourites()?.into_iter().map(|r| favourite_of(&s, r)).collect()
}

#[tauri::command]
pub fn favourite_save(app: AppHandle, s: State<'_, App>, input: FavouriteInput) -> Result<Favourite> {
    not_too_many(&input.account_ids)?;
    let json = zeroize::Zeroizing::new(serde_json::to_vec(&input.target).map_err(|e| AppError::Internal(e.to_string()))?);
    let blob = s.vault.encrypt(FAVOURITE_AAD, &json)?;
    if let Some(o) = &input.options {
        if let Some(fps) = o.fps_cap {
            check_fps(fps)?;
        }
        not_too_many(&o.group_ids)?;
        if let Some(p) = &o.profile {
            crate::performance::check(p, &s.db.settings()?)?;
        }
    }
    if let Some(o) = &input.options {
        let had = match input.id {
            Some(id) => s.db.favourites()?.into_iter().find(|f| f.id == id).map(|f| f.options.hotkey).unwrap_or_default(),
            None => String::new(),
        };
        let key = o.hotkey.trim();
        let changed: &[&str] = if key.is_empty() || key == had.trim() { &[] } else { &[key] };
        crate::hotkeys::try_change(&app, None, Some((input.id, key)), changed)?;
    }
    let saved = s.db.save_favourite(input.id, &input.name, &blob, &input.account_ids, input.in_tray).and_then(|id| {
        if let Some(o) = &input.options {
            s.db.set_favourite_options(id, o)?;
        }
        Ok(id)
    });
    crate::hotkeys::sync(&app);
    let id = saved?;
    crate::tray::refresh(&app);
    let row = s.db.favourites()?.into_iter().find(|f| f.id == id).ok_or(AppError::NotFound)?;
    favourite_of(&s, row)
}

pub(crate) fn apply_favourite_profile(app: &AppHandle, profile: Option<&crate::performance::Profile>) -> Result<()> {
    let Some(p) = profile else { return Ok(()) };
    let mut patch = crate::performance::patch_of(p);
    if let Some(a) = &mut patch.adaptive {
        a.background.affinity = app.state::<App>().db.settings()?.adaptive.background.affinity;
    }
    set_settings_on_main(app, patch)?;
    let _ = app.emit("settings://changed", ());
    Ok(())
}

#[tauri::command(async)]
pub fn favourite_apply_profile(app: AppHandle, s: State<'_, App>, id: i64) -> Result<()> {
    let row = s.db.favourites()?.into_iter().find(|f| f.id == id).ok_or(AppError::NotFound)?;
    apply_favourite_profile(&app, row.options.profile.as_ref())
}

#[tauri::command]
pub fn favourite_remove(app: AppHandle, s: State<'_, App>, id: i64) -> Result<()> {
    unlocked(&s)?;
    s.db.remove_favourite(id)?;
    crate::shortcuts::forget(&s, id);
    crate::hotkeys::sync(&app);
    crate::tray::refresh(&app);
    Ok(())
}

#[tauri::command]
pub fn favourites_reorder(app: AppHandle, s: State<'_, App>, ids: Vec<i64>) -> Result<()> {
    unlocked(&s)?;
    not_too_many(&ids)?;
    s.db.reorder_favourites(&ids)?;
    crate::tray::refresh(&app);
    Ok(())
}

fn presence_kind(s: Option<&str>) -> PresenceKind {
    match s {
        Some("InGame") => PresenceKind::InGame,
        Some("Online") => PresenceKind::Online,
        Some("InStudio") => PresenceKind::Studio,
        Some("Offline") => PresenceKind::Offline,
        None => PresenceKind::Unknown,
        Some(other) => {
            log::debug!("unrecognised friend presence {other:?}");
            PresenceKind::Unknown
        }
    }
}

#[tauri::command]
pub async fn join_candidates(app: AppHandle, s: State<'_, App>, account_id: i64) -> Result<Vec<JoinCandidate>> {
    let me = s.db.account(account_id)?;
    let cookie = stored_cookie(&s, account_id)?;
    let friends = match s.api.friends_online(account_id, &cookie, me.user_id).await {
        Ok(f) => f,
        Err(e) if record_cookie_error(&app, &s, account_id, &e)? => return Err(e),
        Err(e) => {
            log::info!("friends online for account {account_id} failed: {e}");
            Vec::new()
        }
    };
    let mut out: Vec<JoinCandidate> = friends
        .into_iter()
        .map(|f| {
            let p = f.presence.unwrap_or_default();
            JoinCandidate {
                user_id: f.id,
                username: f.name,
                display_name: f.display_name,
                account_id: None,
                presence: Presence {
                    kind: presence_kind(p.user_presence_type.as_deref()),
                    last_location: p.last_location,
                    place_id: p.place_id,
                    root_place_id: p.root_place_id,
                    universe_id: p.universe_id,
                    game_id: p.game_instance_id,
                },
            }
        })
        .collect();
    for a in s.db.accounts()?.into_iter().filter(|a| a.id != account_id && a.status == AccountStatus::Valid) {
        let c = match stored_cookie(&s, a.id) {
            Ok(c) => c,
            Err(e) => {
                log::debug!("join candidates: cookie of account {} unusable: {e}", a.id);
                continue;
            }
        };
        let Ok(rows) = s.api.presence(a.id, &c, &[a.user_id]).await else { continue };
        let Some(p) = rows.into_iter().find(|p| p.user_id == a.user_id) else { continue };
        out.retain(|f| f.user_id != a.user_id);
        out.push(JoinCandidate {
            user_id: a.user_id,
            username: a.username,
            display_name: a.display_name,
            account_id: Some(a.id),
            presence: presence_of(p),
        });
    }
    Ok(out)
}

#[tauri::command(async)]
pub fn playtime_list(s: State<'_, App>) -> Result<Vec<PlaytimeRow>> {
    s.db.playtime()
}
#[tauri::command(async)]
pub fn playtime_days(s: State<'_, App>) -> Result<Vec<PlaytimeDay>> {
    s.db.playtime_days()
}

/// RFC 4180; a leading ' stops spreadsheets running = + - @ cells as formulas.
fn csv_line<S: AsRef<str>>(cells: &[S]) -> String {
    let cell = |c: &S| {
        let c = c.as_ref();
        let c = if c.starts_with(['=', '+', '-', '@']) { format!("'{c}") } else { c.to_owned() };
        if c.contains([',', '"', '\n', '\r']) { format!("\"{}\"", c.replace('"', "\"\"")) } else { c }
    };
    cells.iter().map(cell).collect::<Vec<_>>().join(",") + "\r\n"
}

/// With a BOM, for Excel.
fn write_csv<const N: usize>(path: &str, head: [&str; N], rows: &[[String; N]]) -> Result<()> {
    let text = rows.iter().fold(format!("\u{feff}{}", csv_line(&head)), |text, row| text + &csv_line(row));
    crate::vault::backup::write_atomic(Path::new(path), text.as_bytes())
}

#[tauri::command]
pub async fn crashes_export(s: State<'_, App>, path: String) -> Result<()> {
    write_csv(&path, ["When", "Account", "Kind", "Seconds", "Place ID", "Reason", "Verdict"], &s.db.crash_cells()?)
}

#[tauri::command(async)]
pub fn activity_list(s: State<'_, App>, since: Option<i64>) -> Result<Vec<ActivityEvent>> {
    s.db.events(since.unwrap_or_else(|| now_ms() - 14 * 24 * 3_600_000))
}

#[tauri::command]
pub async fn activity_export(s: State<'_, App>, path: String) -> Result<()> {
    write_csv(&path, ["When", "Account", "Kind", "Instance", "Detail"], &s.db.event_cells()?)
}

#[tauri::command]
pub async fn playtime_export(s: State<'_, App>, path: String) -> Result<()> {
    write_csv(&path, ["Day", "Account", "Minutes"], &s.db.playtime_day_cells()?)
}

pub fn lock_vault(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || lock_vault_now(&app));
}

pub(crate) fn lock_vault_now(app: &AppHandle) {
    clear_copied_cookie(app);
    crate::browse::close_then(app, || {
        let s = app.state::<App>();
        s.rotated_later.lock().unwrap_or_else(|e| e.into_inner()).clear();
        s.vault.lock();
    });
    let _ = app.emit("vault://locked", ());
    crate::tray::refresh(app);
    app.state::<App>().remote.notify_lock_state_changed();
}

#[tauri::command]
pub fn discord_get(s: State<'_, App>) -> Result<DiscordStatus> {
    crate::discord::status(&s)
}

#[tauri::command]
pub fn discord_set(s: State<'_, App>, url: Option<String>) -> Result<DiscordStatus> {
    crate::discord::set(&s, url.as_deref())
}

#[tauri::command]
pub async fn discord_test(s: State<'_, App>) -> Result<()> {
    crate::discord::test(&s).await
}

#[tauri::command(async)]
pub fn groups_list(s: State<'_, App>) -> Result<Vec<Group>> {
    s.db.groups()
}

fn check_group_defaults(d: &GroupDefaults) -> Result<()> {
    if let Some(f) = d.fps_cap {
        check_fps(f)?;
    }
    if let Some(a) = &d.launch_args {
        crate::launcher::launch_args(a)?;
    }
    if let Some(p) = &d.client {
        check_limits(&p.limits)?;
    }
    Ok(())
}
#[tauri::command]
pub fn group_save(app: AppHandle, s: State<'_, App>, input: GroupInput) -> Result<Group> {
    unlocked(&s)?;
    if let Some(d) = &input.defaults {
        check_group_defaults(d)?;
    }
    let g = s.db.save_group(&input)?;
    accounts_changed(&app);
    Ok(g)
}

#[tauri::command]
pub fn group_remove(app: AppHandle, s: State<'_, App>, id: i64) -> Result<()> {
    unlocked(&s)?;
    s.db.remove_group(id)?;
    accounts_changed(&app);
    Ok(())
}

#[tauri::command]
pub fn group_clear_overrides(app: AppHandle, s: State<'_, App>, id: i64) -> Result<u32> {
    unlocked(&s)?;
    let n = s.db.clear_group_overrides(id)?;
    accounts_changed(&app);
    Ok(n)
}

const MIN_BACKUP_PASSWORD: usize = 12;

#[tauri::command]
pub async fn backup_export(
    app: AppHandle,
    s: State<'_, App>,
    path: String,
    password: String,
    current_password: Option<String>,
) -> Result<u32> {
    if password.chars().count() < MIN_BACKUP_PASSWORD {
        return Err(AppError::Invalid(tr!("Use at least {min} characters for the backup password.", min = MIN_BACKUP_PASSWORD)));
    }
    reauth(&app, &s, current_password, &export_prompt()).await?;
    let payload = backup_payload(&s)?;
    let count = payload.accounts.len() as u32;
    blocking(move || backup::write(Path::new(&path), &password, &payload)).await??;
    throttle::record(&s.db, SecurityEventKind::BackupExported, None, Some(&count.to_string()));
    Ok(count)
}

fn export_prompt() -> String {
    tr!("Confirm it's you to export your Roblox accounts.")
}

pub(crate) fn backup_payload(s: &App) -> Result<BackupPayload> {
    let groups = s.db.groups()?;
    let name_of = |gid: i64| groups.iter().find(|g| g.id == gid).map(|g| g.name.clone());
    let mut accounts = Vec::new();
    let mut user_of = std::collections::HashMap::new();
    for a in s.db.accounts()? {
        user_of.insert(a.id, a.user_id);
        let cookie = stored_cookie(s, a.id)?;
        accounts.push(BackupAccount {
            user_id: a.user_id,
            username: a.username,
            display_name: a.display_name,
            alias: a.alias,
            notes: a.notes,
            color: a.color,
            favourite: a.favourite,
            sort_order: a.sort_order,
            groups: a.group_ids.iter().filter_map(|g| name_of(*g)).collect(),
            cookie: cookie.expose().to_owned().into(),
            allow_disconnect: Some(a.allow_disconnect),
            rejoin_same_server: Some(a.rejoin_same_server),
            launch_args: a.launch_args,
            discord_muted: a.discord_muted,
            fps_cap: a.fps_cap,
            full_quality: a.full_quality,
            main: a.main,
            custom_flags: Some(a.custom_flags),
            profile: Some(a.profile.unwrap_or_default()),
        });
    }
    let (favourites, _) = backup_favourites(s, &groups, &user_of, false)?;
    Ok(BackupPayload {
        version: 1,
        exported_at: now_ms(),
        accounts,
        groups: backup_groups(&groups),
        favourites,
        settings: Some(without_local(serde_json::to_value(s.db.settings()?).map_err(|e| AppError::Internal(e.to_string()))?)),
        discord_webhook: crate::discord::stored_url(s),
        game_rules: s.db.game_rules()?.into_values().collect(),
    })
}

fn without_local(mut settings: serde_json::Value) -> serde_json::Value {
    if let Some(o) = settings.as_object_mut() {
        o.remove("remote");
        o.remove("autoBackup");
    }
    settings
}

fn backup_groups(groups: &[Group]) -> Vec<BackupGroup> {
    groups
        .iter()
        .map(|g| BackupGroup {
            name: g.name.clone(),
            color: g.color.clone(),
            sort_order: g.sort_order,
            defaults: (g.defaults != GroupDefaults::default()).then(|| g.defaults.clone()),
        })
        .collect()
}

fn backup_favourites(s: &App, groups: &[Group], user_of: &std::collections::HashMap<i64, i64>, portable: bool) -> Result<(Vec<backup::BackupFavourite>, u32)> {
    let mut favourites = Vec::new();
    let mut left_out = 0;
    for row in s.db.favourites()? {
        let f = favourite_of(s, row)?;
        if portable && !shareable(&f.target) {
            left_out += 1;
            continue;
        }
        let options = crate::model::FavouriteOptions { same_server: f.options.same_server, fps_cap: f.options.fps_cap, profile: f.options.profile.clone(), ..Default::default() };
        let in_groups = groups.iter().filter(|g| f.options.group_ids.contains(&g.id)).map(|g| g.name.clone()).collect();
        favourites.push(backup::BackupFavourite {
            name: f.name,
            target: f.target,
            user_ids: f.account_ids.iter().filter_map(|id| user_of.get(id).copied()).collect(),
            in_tray: f.in_tray,
            options,
            groups: in_groups,
        });
    }
    Ok((favourites, left_out))
}

fn shareable(t: &LaunchTarget) -> bool {
    matches!(t, LaunchTarget::Place { .. } | LaunchTarget::Server { .. } | LaunchTarget::Universe { .. } | LaunchTarget::FollowUser { .. })
}

const PC_ONLY_SETTINGS: [&str; 2] = ["layoutMonitor", "onboarded"];
const NOT_IN_SETTINGS_PATCH: [&str; 2] = ["multiInstance", "bandwidthKbps"];

fn portable_settings(settings: serde_json::Value) -> serde_json::Value {
    let mut settings = without_local(settings);
    if let Some(o) = settings.as_object_mut() {
        for key in PC_ONLY_SETTINGS.iter().chain(&NOT_IN_SETTINGS_PATCH) {
            o.remove(*key);
        }
    }
    settings
}

fn changed_keys(here: &serde_json::Value, file: &serde_json::Value) -> Vec<String> {
    let (here, file) = (portable_settings(here.clone()), portable_settings(file.clone()));
    let (Some(here), Some(file)) = (here.as_object(), file.as_object()) else { return Vec::new() };
    file.iter().filter(|(k, v)| here.get(*k).is_some_and(|h| h != *v)).map(|(k, _)| k.clone()).collect()
}

#[tauri::command(async)]
pub fn auto_backup_status(s: State<'_, App>) -> Result<AutoBackupStatus> {
    crate::autobackup::status(&s)
}

#[tauri::command]
pub async fn auto_backup_set(
    app: AppHandle,
    s: State<'_, App>,
    folder: String,
    every_days: u32,
    keep: u32,
    password: Option<String>,
    current_password: Option<String>,
) -> Result<AutoBackupStatus> {
    unlocked(&s)?;
    if every_days == 0 {
        crate::autobackup::configure(&s, AutoBackup::default(), None)?;
        return crate::autobackup::status(&s);
    }
    if every_days != 1 && every_days != 7 {
        return Err(AppError::Internal(format!("auto backup every {every_days} days")));
    }
    let password = password.unwrap_or_default();
    if password.chars().count() < MIN_BACKUP_PASSWORD {
        return Err(AppError::Invalid(tr!("Use at least {min} characters for the backup password.", min = MIN_BACKUP_PASSWORD)));
    }
    crate::autobackup::check_folder(&folder)?;
    reauth(&app, &s, current_password, &export_prompt()).await?;
    crate::autobackup::configure(&s, AutoBackup { every_days, keep: keep.clamp(1, 30), folder }, Some(&password))?;
    throttle::record(&s.db, SecurityEventKind::AutoBackupSet, None, None);
    auto_backup_run(app).await
}

#[tauri::command]
pub async fn auto_backup_run(app: AppHandle) -> Result<AutoBackupStatus> {
    blocking(move || {
        let s = app.state::<App>();
        crate::autobackup::run(&s)?;
        crate::autobackup::status(&s)
    })
    .await?
}

#[tauri::command]
pub async fn auto_backup_test(app: AppHandle) -> Result<BackupCounts> {
    blocking(move || crate::autobackup::test(&app.state::<App>())).await?
}

fn check_backup(p: &backup::BackupPayload) -> Result<()> {
    let bad = |t: &str| t.chars().count() > 64;
    let wrong = p.version != 1
        || p.accounts.iter().any(|a| a.user_id <= 0 || bad(&a.username) || bad(&a.display_name))
        || p.game_rules.iter().any(|r| r.universe_id <= 0 || bad(&r.name));
    let refused = || AppError::Invalid(tr!("This isn't a RoALT backup."));
    if wrong {
        return Err(refused());
    }
    check_shared(&p.groups, &p.favourites, refused)?;
    for a in &p.accounts {
        if let Some(args) = &a.launch_args {
            crate::launcher::launch_args(args)?;
        }
        if let Some(fps) = a.fps_cap {
            check_fps(fps)?;
        }
        if let Some(f) = &a.custom_flags {
            crate::launcher::flags::check(f)?;
        }
    }
    p.accounts.iter().try_for_each(|a| crate::storage::check_meta(&AccountMeta { alias: a.alias.clone(), notes: a.notes.clone(), color: a.color.clone(), favourite: a.favourite }))
}

fn check_shared(groups: &[BackupGroup], favourites: &[backup::BackupFavourite], refused: impl Fn() -> AppError) -> Result<()> {
    let bad = |t: &str| t.chars().count() > 64;
    if groups.iter().any(|g| bad(&g.name)) || favourites.iter().any(|f| f.name.is_empty() || bad(&f.name) || f.groups.len() > 200 || f.groups.iter().any(|g| bad(g))) {
        return Err(refused());
    }
    groups.iter().filter_map(|g| g.defaults.as_ref()).try_for_each(check_group_defaults)
}

fn import_groups(s: &App, groups: &[BackupGroup]) -> Result<()> {
    let here = s.db.groups()?;
    for g in groups {
        let id = s.db.group_by_name_or_create(&g.name, g.color.as_deref())?;
        if let Some(d) = &g.defaults
            && here.iter().find(|h| h.id == id).is_none_or(|h| h.defaults == GroupDefaults::default())
        {
            s.db.set_group_defaults(id, d)?;
        }
    }
    Ok(())
}

fn import_favourites(s: &App, favourites: &[backup::BackupFavourite]) -> Result<u32> {
    let have: Vec<String> = s.db.favourites()?.into_iter().map(|f| f.name).collect();
    let mut added = 0;
    for f in favourites.iter().filter(|f| !have.contains(&f.name)) {
        let ids: Vec<i64> = f.user_ids.iter().filter_map(|u| s.db.account_id_for_user(*u).ok().flatten()).collect();
        let json = zeroize::Zeroizing::new(serde_json::to_vec(&f.target).map_err(|e| AppError::Internal(e.to_string()))?);
        let blob = s.vault.encrypt(FAVOURITE_AAD, &json)?;
        let id = s.db.save_favourite(None, &f.name, &blob, &ids, f.in_tray)?;
        let o = crate::model::FavouriteOptions {
            same_server: f.options.same_server,
            fps_cap: f.options.fps_cap.filter(|&fps| check_fps(fps).is_ok()),
            group_ids: f.groups.iter().filter_map(|n| s.db.group_by_name_or_create(n, None).ok()).collect(),
            profile: f.options.profile.clone().filter(|p| s.db.settings().is_ok_and(|v| crate::performance::check(p, &v).is_ok())),
            ..Default::default()
        };
        s.db.set_favourite_options(id, &o)?;
        added += 1;
    }
    Ok(added)
}

fn restore_settings(app: &AppHandle, s: &App, payload: &BackupPayload) -> bool {
    let Some(mut json) = payload.settings.clone().map(without_local) else { return false };
    let apply = |json: serde_json::Value| serde_json::from_value::<SettingsPatch>(json).map_err(|e| AppError::Internal(e.to_string())).and_then(|p| set_settings_on_main(app, p));
    let done = apply(json.clone()).or_else(|e| {
        log::info!("backup settings refused ({e}); trying without its global keys");
        if let Some(o) = json.as_object_mut() {
            for key in ["panicHotkey", "toggleHotkey", "tileHotkey", "minimizeHotkey", "nextClientHotkey", "prevClientHotkey"] {
                o.remove(key);
            }
        }
        apply(json)
    });
    if let Err(e) = &done {
        log::warn!("backup settings not restored: {e}");
    }
    if let Some(url) = &payload.discord_webhook
        && let Err(e) = crate::discord::set(s, Some(url.as_str()))
    {
        log::warn!("backup webhook not restored: {e}");
    }
    done.is_ok()
}

/// Global keys register on the main thread: off it, this would wait for it under the settings lock and deadlock.
fn set_settings_on_main(app: &AppHandle, patch: SettingsPatch) -> Result<Settings> {
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = app.clone();
    app.run_on_main_thread(move || _ = tx.send(set_settings(&handle, &handle.state::<App>(), patch)))
        .map_err(|e| AppError::Internal(e.to_string()))?;
    rx.recv().map_err(|e| AppError::Internal(e.to_string()))?
}

#[tauri::command]
pub async fn backup_import(app: AppHandle, s: State<'_, App>, path: String, password: String, on_conflict: ConflictPolicy, settings: bool) -> Result<ImportReport> {
    unlocked(&s)?;
    let payload = blocking(move || backup::read(Path::new(&path), &password)).await??;
    check_backup(&payload)?;
    import_groups(&s, &payload.groups)?;
    let mut report = ImportReport::default();
    for a in &payload.accounts {
        let existing = s.db.account_id_for_user(a.user_id)?;
        if existing.is_some() && on_conflict == ConflictPolicy::Skip {
            report.skipped += 1;
            continue;
        }
        let Ok(mut cookie) = normalize_cookie(&a.cookie) else {
            report.failed += 1;
            continue;
        };
        if existing.is_some() {
            match s.api.authenticated_user(0, &cookie).await {
                Ok((u, rotated)) if u.id == a.user_id => cookie = rotated.unwrap_or(cookie),
                _ => {
                    report.failed += 1;
                    continue;
                }
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        let blob = s.vault.encrypt(&cookie_aad(a.user_id), cookie.expose().as_bytes())?;
        let id = s.db.upsert_account(&NewAccount {
            user_id: a.user_id,
            username: &a.username,
            display_name: &a.display_name,
            cookie: &blob,
            status: AccountStatus::Unknown,
            checked_at: None,
        })?;
        s.db.set_meta(id, &AccountMeta { alias: a.alias.clone(), notes: a.notes.clone(), color: a.color.clone(), favourite: a.favourite })?;
        let gids = a.groups.iter().map(|n| s.db.group_by_name_or_create(n, None)).collect::<Result<Vec<_>>>()?;
        s.db.set_account_groups(id, &gids)?;
        if a.allow_disconnect.is_some() {
            s.db.update_account(id, &AccountPatch {
                allow_disconnect: a.allow_disconnect,
                rejoin_same_server: a.rejoin_same_server,
                launch_args: Some(a.launch_args.clone().unwrap_or_default()),
                discord_muted: Some(a.discord_muted),
                fps_cap: Some(a.fps_cap.unwrap_or(0)),
                full_quality: Some(a.full_quality),
                custom_flags: a.custom_flags.clone(),
                profile: a.profile.clone().filter(|p| s.db.settings().is_ok_and(|v| crate::performance::check(p, &v).is_ok())).map(crate::performance::per_client),
                ..Default::default()
            })?;
        }
        if a.main {
            s.db.update_account(id, &AccountPatch { main: Some(true), ..Default::default() })?;
        }
        if existing.is_some() { report.updated += 1 } else { report.added += 1 }
    }
    import_favourites(&s, &payload.favourites)?;
    let (rules, v) = (s.db.game_rules()?, s.db.settings()?);
    for r in payload.game_rules.iter().filter(|r| !rules.contains_key(&r.universe_id) && crate::performance::check(&r.profile, &v).is_ok()) {
        s.db.set_game_rule(r.universe_id, &r.name, &crate::performance::per_client(r.profile.clone()))?;
    }
    if settings && payload.settings.is_some() {
        report.settings = Some(restore_settings(&app, &s, &payload));
    }
    throttle::record(&s.db, SecurityEventKind::BackupImported, None, Some(&(report.added + report.updated).to_string()));
    crate::tray::refresh(&app);
    accounts_changed(&app);
    Ok(report)
}

#[tauri::command(async)]
pub fn config_export(s: State<'_, App>, path: String) -> Result<ConfigCounts> {
    unlocked(&s)?;
    let groups = s.db.groups()?;
    let user_of = s.db.accounts()?.into_iter().map(|a| (a.id, a.user_id)).collect();
    let (favourites, left_out) = backup_favourites(&s, &groups, &user_of, true)?;
    let file = backup::ConfigFile {
        format: backup::CONFIG_FORMAT.into(),
        version: 1,
        exported_at: now_ms(),
        groups: backup_groups(&groups),
        favourites,
        settings: portable_settings(serde_json::to_value(s.db.settings()?).map_err(|e| AppError::Internal(e.to_string()))?),
    };
    let counts = ConfigCounts { groups: file.groups.len() as u32, favourites: file.favourites.len() as u32, left_out };
    backup::write_atomic(Path::new(&path), &serde_json::to_vec_pretty(&file).map_err(|e| AppError::Internal(e.to_string()))?)?;
    Ok(counts)
}

fn read_config(path: &str) -> Result<backup::ConfigFile> {
    let refused = || AppError::Invalid(tr!("This isn't a RoALT settings file."));
    if std::fs::metadata(path)?.len() > backup::MAX_CONFIG_BYTES {
        return Err(refused());
    }
    let file = backup::parse_config(&std::fs::read(path)?)?;
    check_shared(&file.groups, &file.favourites, refused)?;
    Ok(file)
}

#[tauri::command(async)]
pub fn config_preview(s: State<'_, App>, path: String) -> Result<ConfigDiff> {
    let file = read_config(&path)?;
    let groups = s.db.groups()?;
    let favourites: Vec<String> = s.db.favourites()?.into_iter().map(|f| f.name).collect();
    let (skipped, new): (Vec<String>, Vec<String>) = file.favourites.into_iter().map(|f| f.name).partition(|n| favourites.contains(n));
    let here = serde_json::to_value(s.db.settings()?).map_err(|e| AppError::Internal(e.to_string()))?;
    Ok(ConfigDiff {
        new_groups: file.groups.into_iter().map(|g| g.name).filter(|n| !groups.iter().any(|h| h.name.to_lowercase() == n.trim().to_lowercase())).collect(),
        new_favourites: new,
        skipped_favourites: skipped,
        settings_changed: changed_keys(&here, &file.settings),
    })
}

#[tauri::command]
pub async fn config_import(app: AppHandle, s: State<'_, App>, path: String, settings: bool) -> Result<ImportReport> {
    unlocked(&s)?;
    let file = read_config(&path)?;
    import_groups(&s, &file.groups)?;
    let added = import_favourites(&s, &file.favourites)?;
    let mut report = ImportReport { added, skipped: file.favourites.len() as u32 - added, ..Default::default() };
    if settings {
        let payload = BackupPayload {
            version: 1,
            exported_at: file.exported_at,
            accounts: Vec::new(),
            groups: Vec::new(),
            favourites: Vec::new(),
            settings: Some(portable_settings(file.settings)),
            discord_webhook: None,
            game_rules: Vec::new(),
        };
        report.settings = Some(restore_settings(&app, &s, &payload));
    }
    crate::tray::refresh(&app);
    accounts_changed(&app);
    Ok(report)
}

#[tauri::command(async)]
pub fn settings_get(s: State<'_, App>) -> Result<Settings> {
    s.db.settings()
}

#[tauri::command]
pub fn performance_profile(s: State<'_, App>, preview_fps: Option<u32>) -> Result<String> {
    Ok(crate::performance::of(&s.db.settings()?, preview_fps, now_ms()))
}

#[tauri::command]
pub async fn performance_export(s: State<'_, App>, path: String, preview_fps: Option<u32>) -> Result<()> {
    let text = crate::performance::of(&s.db.settings()?, preview_fps, now_ms());
    crate::vault::backup::write_atomic(Path::new(&path), text.as_bytes())
}

#[tauri::command]
pub async fn performance_read(s: State<'_, App>, path: String) -> Result<crate::performance::Profile> {
    let refused = || AppError::Invalid(tr!("This isn't a RoALT performance profile."));
    if std::fs::metadata(&path)?.len() > crate::performance::MAX_BYTES as u64 {
        return Err(refused());
    }
    let text = std::fs::read_to_string(&path).map_err(|_| refused())?;
    crate::performance::parse(&text, &s.db.settings()?)
}

#[tauri::command]
pub fn performance_parse(s: State<'_, App>, text: String) -> Result<crate::performance::Profile> {
    crate::performance::parse(&text, &s.db.settings()?)
}

#[tauri::command(async)]
pub fn game_rules(s: State<'_, App>) -> Result<Vec<GameRule>> {
    let mut rules: Vec<_> = s.db.game_rules()?.into_values().collect();
    rules.sort_by_key(|a| a.name.to_lowercase());
    Ok(rules)
}

#[tauri::command]
pub async fn game_rule_set(s: State<'_, App>, target: LaunchTarget, profile: crate::performance::Profile) -> Result<GameRule> {
    let universe_id = match target {
        LaunchTarget::Universe { universe_id } => Some(universe_id),
        LaunchTarget::Place { place_id, .. }
        | LaunchTarget::Server { place_id, .. }
        | LaunchTarget::PrivateLink { place_id, .. }
        | LaunchTarget::PrivateAccess { place_id, .. } => crate::launcher::universe_of(&s.api, place_id).await?,
        _ => return Err(AppError::Invalid(tr!("Pick a game, not a player or a share link."))),
    };
    let gone = || AppError::Invalid(tr!("This game no longer exists."));
    let universe_id = universe_id.ok_or_else(gone)?;
    let name = s.api.games(&[universe_id]).await?.into_iter().find(|g| g.universe_id == universe_id).ok_or_else(gone)?.name;
    let profile = crate::performance::per_client(profile);
    crate::performance::check(&profile, &s.db.settings()?)?;
    s.db.set_game_rule(universe_id, &name, &profile)?;
    Ok(GameRule { universe_id, name, profile })
}

#[tauri::command(async)]
pub fn game_rule_remove(s: State<'_, App>, universe_id: i64) -> Result<()> {
    s.db.remove_game_rule(universe_id)
}

static BENCHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const BENCH_ROUNDS: usize = 8;
const BENCH_GAP: Duration = Duration::from_millis(2500);

#[tauri::command]
pub async fn performance_benchmark(app: AppHandle, target: Option<u32>, preset: Option<String>) -> Result<crate::performance::Benchmark> {
    use std::sync::atomic::Ordering;
    if BENCHING.swap(true, Ordering::SeqCst) {
        return Err(AppError::Invalid(tr!("A measurement is already running.")));
    }
    if app.state::<App>().bulk.measuring() {
        BENCHING.store(false, Ordering::SeqCst);
        return Err(AppError::Invalid(crate::launcher::bulk::measuring()));
    }
    let r = blocking(move || benchmark(&app.state::<App>(), target, preset)).await;
    BENCHING.store(false, Ordering::SeqCst);
    r?
}

const MEASURED_KEY: &str = "measured_rooms";

fn measured_rooms(s: &App) -> crate::performance::MeasuredRooms {
    s.db.setting_value(MEASURED_KEY).ok().flatten().and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_default()
}

fn save_measured(s: &App, preset: &str, b: &crate::performance::Bench) -> Result<()> {
    let mut rooms: crate::performance::MeasuredRooms = s.db.setting_value(MEASURED_KEY)?.and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_default();
    rooms.insert(preset.to_owned(), crate::performance::Measured { per_mb: b.per_mb, per_cores: b.per_cores, at: now_ms(), ram_mb: b.ram_mb, cores: b.cores });
    let raw = serde_json::to_string(&rooms).map_err(|e| AppError::Internal(e.to_string()))?;
    s.db.set_setting_value(MEASURED_KEY, Some(&raw))
}

fn benchmark(s: &App, target: Option<u32>, preset: Option<String>) -> Result<crate::performance::Benchmark> {
    use crate::performance::{Bench, Benchmark, Caps, LONG_RUN_MS, Round, measured, suggest};
    let no_game = || AppError::Invalid(tr!("Start a client and let it reach a game first."));
    let in_game = || s.tracker.list().into_iter().filter(|i| i.state == InstanceState::InGame).collect::<Vec<_>>();
    if in_game().is_empty() {
        return Err(no_game());
    }
    let full_quality = s.db.full_quality_accounts()?;
    let mut rounds = Vec::new();
    for i in 0..=BENCH_ROUNDS {
        if i > 0 {
            std::thread::sleep(BENCH_GAP);
        }
        let games = in_game();
        let free = s.tracker.free(&full_quality, now_ms());
        let front = crate::instances::process::foreground_pid();
        let all = s.metrics.sample(&s.tracker.clients());
        let system = s.metrics.system();
        let Some(system) = system.filter(|_| i > 0) else { continue };
        rounds.push(Round {
            games: all
                .iter()
                .filter(|m| games.iter().any(|g| g.id == m.instance_id))
                .map(|m| (m.clone(), front != Some(m.pid) && !free.contains(&m.instance_id)))
                .collect(),
            clients_mb: all.iter().map(|m| m.memory_mb).sum(),
            clients_cpu: all.iter().filter_map(|m| m.cpu_pct).sum(),
            system,
        });
    }
    rounds.retain(|r| !r.games.is_empty());
    let last = rounds.last().ok_or_else(no_game)?;
    let list = in_game();
    let cap_of = |id: &str| list.iter().find(|i| i.id == id).and_then(|i| i.applied_limits.cpu_cap);
    let caps = if !s.limiter.uncapped().is_empty() {
        Caps::Refused
    } else if list.iter().any(|i| i.applied_limits.cpu_cap.is_some()) {
        Caps::Works
    } else {
        Caps::Unknown
    };
    let week = now_ms() - 7 * 24 * 3_600_000;
    let crashes: Vec<Crash> = s.db.crashes()?.into_iter().filter(|c| c.at >= week).collect();
    let bench = Bench {
        under_limits: last.games.iter().any(|(m, bg)| *bg && cap_of(&m.instance_id).is_some()),
        caps,
        mem_restarts: crashes.iter().filter(|c| c.kind == CrashKind::Mem).count() as u32,
        long_crashes: crashes.iter().filter(|c| matches!(c.kind, CrashKind::Crash | CrashKind::Hang) && c.uptime_ms >= LONG_RUN_MS).count() as u32,
        ..measured(&rounds, cores())
    };
    let advice = suggest(&bench, &s.db.settings()?, target);
    let saved = preset
        .filter(|p| crate::performance::PRESET_IDS.contains(&p.as_str()) && crate::performance::worth_saving(&bench))
        .filter(|p| save_measured(s, p, &bench).inspect_err(|e| log::warn!("could not save the measured room of {p}: {e}")).is_ok());
    Ok(Benchmark { bench, advice, saved })
}

const DISMISSED_KEY: &str = "insights_dismissed";

fn dismissed_insights(s: &App) -> Result<Vec<String>> {
    Ok(s.db.setting_value(DISMISSED_KEY)?.and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_default())
}

#[tauri::command(async)]
pub fn performance_insights(s: State<'_, App>) -> Result<Vec<crate::performance::Insight>> {
    let accounts: Vec<_> = s.db.accounts()?.into_iter().map(|a| (a.id, a.group_ids, a.profile)).collect();
    Ok(crate::performance::insights(&s.db.crashes()?, &accounts, &s.db.settings()?, now_ms(), &dismissed_insights(&s)?))
}

#[tauri::command(async)]
pub fn gpu_adapters() -> Vec<crate::model::GpuAdapter> {
    crate::instances::gpu::pair().map(|p| p.to_vec()).unwrap_or_default()
}

#[tauri::command(async)]
pub fn insight_dismiss(s: State<'_, App>, key: String) -> Result<()> {
    if key.is_empty() || key.len() > 64 {
        return Err(AppError::Internal("bad insight key".into()));
    }
    let kept = crate::performance::dismiss(dismissed_insights(&s)?, key);
    let raw = serde_json::to_string(&kept).map_err(|e| AppError::Internal(e.to_string()))?;
    s.db.set_setting_value(DISMISSED_KEY, Some(&raw))
}

#[tauri::command]
pub async fn performance_specs(app: AppHandle) -> Result<crate::performance::Specs> {
    blocking(move || {
        let s = app.state::<App>();
        #[cfg(windows)]
        let cpu = {
            use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
            crate::launcher::client::reg_string(HKEY_LOCAL_MACHINE, r"HARDWARE\DESCRIPTION\System\CentralProcessor\0", Some("ProcessorNameString")).unwrap_or_default()
        };
        #[cfg(not(windows))]
        let cpu = std::fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|txt| {
                txt.lines()
                    .find_map(|l| l.strip_prefix("model name"))
                    .and_then(|l| l.split_once(':'))
                    .map(|(_, v)| v.trim().to_owned())
            })
            .unwrap_or_default();
        let threads = cores();
        let all = s.metrics.sample(&s.tracker.clients());
        let system = s.metrics.system().ok_or_else(|| AppError::Internal("memory status unreadable".into()))?;
        let other_mb = (system.mem_used_mb - all.iter().map(|m| m.memory_mb).sum::<f64>()).max(0.0);
        let other_cores = system.cpu_pct.map_or(0.0, |c| (c - all.iter().filter_map(|m| m.cpu_pct).sum::<f64>()).max(0.0)) * f64::from(threads) / 100.0;
        let (gpu, vram_mb) = crate::instances::gpu::adapter().map_or((None, 0.0), |(name, mb)| (Some(name), mb));
        let (rooms, source) = crate::performance::spec_rooms(system.mem_total_mb, other_mb, threads, other_cores, &s.tuner.preset_costs(&s), &measured_rooms(&s));
        Ok(crate::performance::Specs {
            cpu: cpu.trim().to_owned(),
            threads,
            ram_mb: system.mem_total_mb,
            integrated: gpu.is_some() && crate::performance::integrated(vram_mb),
            gpu,
            vram_mb,
            rooms,
            source,
        })
    })
    .await?
}

pub(crate) fn apply_performance(v: &mut Settings, patch: &SettingsPatch) -> Result<()> {
    if let Some(f) = patch.fps_cap {
        check_fps(f)?;
        v.fps_cap = f;
    }
    if let Some(l) = patch.low_graphics { v.low_graphics = l }
    if let Some(l) = patch.lighter_rendering { v.lighter_rendering = l }
    if let Some(r) = patch.render_flags { v.render_flags = r }
    if let Some(m) = patch.minimize_on_launch { v.minimize_on_launch = m }
    if let Some(t) = patch.tiny_on_launch { v.tiny_on_launch = t }
    if patch.micro_width.is_some() || patch.micro_height.is_some() {
        let size = (patch.micro_width.unwrap_or(v.micro_width), patch.micro_height.unwrap_or(v.micro_height));
        check_window_size(size)?;
        (v.micro_width, v.micro_height) = size;
    }
    if let Some(m) = patch.mem_restart_mb {
        if m != 0 && !(512..=65_536).contains(&m) {
            return Err(AppError::Invalid(tr!("The memory limit must be 0 (off) or 512 to 65 536 MB.")));
        }
        v.mem_restart_mb = m;
    }
    if let Some(t) = patch.mem_throttle {
        if t.mb != 0 && !(512..=65_536).contains(&t.mb) {
            return Err(AppError::Invalid(tr!("The memory throttle must be 0 (off) or 512 to 65 536 MB.")));
        }
        if !(1..=100).contains(&t.cpu_cap) {
            return Err(AppError::Invalid(tr!("The throttle's CPU limit must be 1 to 100 %.")));
        }
        v.mem_throttle = t;
    }
    if let Some(p) = patch.mem_pressure_close_pct {
        if p != 0 && !(80..=98).contains(&p) {
            return Err(AppError::Invalid(tr!("The memory limit for closing alts must be off or 80 to 98 %.")));
        }
        v.mem_pressure_close_pct = p;
    }
    if let Some(m) = patch.trim_every_min {
        if m > 24 * 60 {
            return Err(AppError::Invalid(tr!("Trimming can be at most once a day apart.")));
        }
        v.trim_every_min = m;
    }
    if let Some(a) = patch.auto_spread { v.auto_spread = a }
    if let Some(f) = patch.fair_cap { v.fair_cap = f }
    if let Some(x) = patch.load_shield { v.load_shield = x }
    if let Some(x) = patch.tuner { v.tuner = x }
    if let Some(x) = patch.frame_timing { v.frame_timing = x }
    if let Some(x) = patch.gpu { v.gpu = x }
    if let Some(a) = patch.adaptive {
        check_limits(&a.background)?;
        v.adaptive = a;
    }
    Ok(())
}

const CORNERS: [u8; 5] = [0, 50, 100, 150, 200];
const LOOK_MAX: usize = 64;

fn is_colour(c: &str) -> bool {
    c.len() == 7 && c.starts_with('#') && c[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

fn checked_look(mut l: crate::model::Look) -> Result<crate::model::Look> {
    let id_ok = |k: &str| (1..=24).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if l.colors.len() > LOOK_MAX || !l.colors.iter().all(|(k, c)| id_ok(k) && is_colour(c)) {
        return Err(AppError::Invalid(tr!("That theme has a colour RoALT can't use.")));
    }
    for c in l.colors.values_mut() {
        c.make_ascii_lowercase();
    }
    Ok(l)
}

#[tauri::command]
pub fn settings_set(app: AppHandle, s: State<'_, App>, patch: SettingsPatch) -> Result<Settings> {
    set_settings(&app, &s, patch)
}

pub(crate) fn set_settings(app: &AppHandle, s: &App, patch: SettingsPatch) -> Result<Settings> {
    if patch.auto_lock_minutes.is_some() || patch.lock_on_session_lock.is_some() {
        unlocked(s)?;
    }
    let change = s.db.settings_change();
    let mut v = s.db.settings()?;
    apply_performance(&mut v, &patch)?;
    if let Some(t) = patch.theme { v.theme = t }
    if let Some(l) = &patch.language {
        if !(l.is_empty() || crate::i18n::LANGS.contains(&l.as_str())) {
            return Err(AppError::Invalid(tr!("That language isn't available.")));
        }
        v.language = l.clone();
    }
    if let Some(a) = patch.accent {
        if !(a.is_empty() || is_colour(&a)) {
            return Err(AppError::Invalid(tr!("The accent must be a #rrggbb colour.")));
        }
        v.accent = a.to_ascii_lowercase();
    }
    if let Some(l) = patch.look { v.look = checked_look(l)? }
    if let Some(c) = patch.corners {
        if !CORNERS.contains(&c) {
            return Err(AppError::Invalid(tr!("Corners must be 0, 50, 100, 150 or 200 %.")));
        }
        v.corners = c;
    }
    if let Some(d) = patch.background_dim {
        if d > 95 {
            return Err(AppError::Invalid(tr!("The background dim must be 0 to 95 %.")));
        }
        v.background_dim = d;
    }
    if let Some(m) = patch.background_motion { v.background_motion = m }
    if let Some(d) = patch.density { v.density = d }
    if let Some(m) = patch.auto_lock_minutes {
        if m > 24 * 60 {
            return Err(AppError::Invalid(tr!("Auto-lock can be at most 24 hours.")));
        }
        v.auto_lock_minutes = m;
    }
    if let Some(l) = patch.lock_on_session_lock { v.lock_on_session_lock = l }
    if let Some(c) = patch.clipboard_clear_seconds {
        if !(5..=300).contains(&c) {
            return Err(AppError::Invalid(tr!("Clipboard clearing must be between 5 and 300 seconds.")));
        }
        v.clipboard_clear_seconds = c;
    }
    if let Some(c) = patch.cache_minutes {
        if !(1..=24 * 60).contains(&c) {
            return Err(AppError::Invalid(tr!("Cache time must be between 1 minute and 24 hours.")));
        }
        v.cache_minutes = c;
    }
    if let Some(r) = patch.auto_rejoin { v.auto_rejoin = r }
    if let Some(r) = patch.auto_restart_on_crash { v.auto_restart_on_crash = r }
    if let Some(a) = patch.stay_awake { v.stay_awake = a }
    if let Some(a) = patch.stuck_detect { v.stuck_detect = a }
    if let Some(n) = patch.breaker_max {
        if !(1..=20).contains(&n) {
            return Err(AppError::Invalid(tr!("The restart limit must be between 1 and 20.")));
        }
        v.breaker_max = n;
    }
    if let Some(m) = patch.breaker_window_min {
        if !(1..=240).contains(&m) {
            return Err(AppError::Invalid(tr!("The restart window must be between 1 minute and 4 hours.")));
        }
        v.breaker_window_min = m;
    }
    if let Some(g) = patch.close_grace_s {
        if !(1..=60).contains(&g) {
            return Err(AppError::Invalid(tr!("The close grace must be between 1 and 60 seconds.")));
        }
        v.close_grace_s = g;
    }
    if let Some(a) = patch.launch_args {
        crate::launcher::launch_args(&a)?;
        v.launch_args = a.trim().to_owned();
    }
    if let Some(f) = patch.custom_flags {
        crate::launcher::flags::check(&f)?;
        v.custom_flags = f;
    }
    if let Some(c) = patch.custom_flags_scope { v.custom_flags_scope = c }
    if let Some(l) = patch.lock_purchases { v.lock_purchases = l }
    if let Some(m) = patch.mods_on { v.mods_on = m }
    if let Some(m) = patch.mods_ack { v.mods_ack = m }
    if let Some(o) = patch.onboarded { v.onboarded = o }
    if let Some(l) = patch.tab_layout { v.tab_layout = l }
    if let Some(c) = patch.close_to_tray { v.close_to_tray = c }
    if let Some(s) = patch.skip_splash { v.skip_splash = s }
    if let Some(s) = patch.seasonal { v.seasonal = s }
    if let Some(p) = patch.protect_main { v.protect_main = p }
    if let Some(m) = patch.mute_on_launch { v.mute_on_launch = m }
    if let Some(l) = patch.window_layout { v.window_layout = l }
    if let Some(t) = patch.window_titles { v.window_titles = t }
    if let Some(m) = patch.streamer_mode { v.streamer_mode = m }
    if let Some(m) = patch.layout_monitor {
        if m.len() > 64 {
            return Err(AppError::Internal("monitor name too long".into()));
        }
        v.layout_monitor = m;
    }
    if let Some(k) = patch.keep_spots { v.keep_spots = k }
    if let Some(a) = patch.anti_afk {
        // Roblox disconnects after 20 idle minutes.
        if !(1..=19).contains(&a.interval_min) {
            return Err(AppError::Invalid(tr!("Anti-AFK must press a key every 1 to 19 minutes.")));
        }
        v.anti_afk = a;
    }
    if let Some(mut d) = patch.discord {
        if d.status_every_min != 0 && !(5..=24 * 60).contains(&d.status_every_min) {
            return Err(AppError::Invalid(tr!("The status summary must be off (0) or every 5 minutes to 24 hours.")));
        }
        if !crate::activity::valid_clock(&d.report_at) {
            return Err(AppError::Invalid(tr!("The night report must be off or at a time like 07:00.")));
        }
        d.ping = crate::discord::parse_ping(&d.ping)?;
        v.discord = d;
    }
    if let Some(a) = patch.auto_update { v.auto_update = a }
    if let Some(a) = patch.restart_fleet_for_updates { v.restart_fleet_for_updates = a }
    if let Some(a) = patch.ask_browser_links { v.ask_browser_links = a }
    let self_update = patch.self_update.filter(|&u| u != v.self_update);
    if let Some(u) = self_update { v.self_update = u }
    if let Some(p) = patch.discord_presence { v.discord_presence = p }
    if let Some(mut r) = patch.discord_rpc {
        let line = |t: &str, max: usize| t.trim().chars().take(max).collect::<String>();
        for t in [&mut r.custom_details, &mut r.custom_state, &mut r.idle_details, &mut r.idle_state, &mut r.image_text] {
            *t = line(t, 128);
        }
        for t in [&mut r.button1_label, &mut r.button2_label] {
            *t = line(t, 32);
        }
        for u in [&mut r.image_url, &mut r.button1_url, &mut r.button2_url] {
            *u = u.trim().to_owned();
            if !u.is_empty() && !crate::rpc::is_link(u) {
                return Err(AppError::Invalid(tr!("Links must start with https:// and have no spaces.")));
            }
        }
        v.discord_rpc = r;
    }
    if let Some(o) = patch.online_count { v.online_count = o }
    if let Some(o) = patch.news { v.news = o }
    if let Some(o) = patch.show_sponsor { v.show_sponsor = o }
    if let Some(o) = patch.sign_in_watch { v.sign_in_watch = o }
    if let Some(o) = patch.refresh_sessions { v.refresh_sessions = o }
    if let Some(o) = patch.mcp_access { v.mcp_access = o }
    for (hours, to) in [(patch.restart_every_h, &mut v.restart_every_h), (patch.close_after_h, &mut v.close_after_h)] {
        if let Some(h) = hours {
            if h > 7 * 24 {
                return Err(AppError::Invalid(tr!("The timer must be off (0) or 1 to 168 hours.")));
            }
            *to = h;
        }
    }
    if let Some(r) = patch.rolimons_values { v.rolimons_values = r }
    if let Some(c) = patch.clean_logs { v.clean_logs = c }
    if let Some(d) = patch.launch_delay_ms {
        if !(2_000..=60_000).contains(&d) {
            return Err(AppError::Invalid(tr!("The launch delay must be between 2 and 60 seconds.")));
        }
        v.launch_delay_ms = d;
    }
    let protect = patch.protect_shared_login.filter(|&p| p != v.protect_shared_login);
    if let Some(p) = protect { v.protect_shared_login = p }
    let had = v.panic_hotkey.clone();
    if let Some(k) = patch.panic_hotkey.as_deref()
        && parse_hotkey(k.trim()).is_ok_and(|p| crate::hotkeys::id_of(&p).is_some())
    {
        return Err(AppError::Invalid(tr!("{key} is set for two things. Give each its own key.", key = k.trim())));
    }
    if let Some(k) = patch.panic_hotkey {
        set_panic_hotkey(app, &had, k.trim())?;
        v.panic_hotkey = k.trim().to_owned();
    }
    if let Some(a) = patch.allow_public_networks { v.allow_public_networks = a }
    let remote_changed = patch.remote.is_some();
    if let Some(mut r) = patch.remote {
        r.pc_name = r.pc_name.trim().chars().take(48).collect();
        r.relay_url = crate::remote::validate_relay_url(&r.relay_url)?;
        v.remote = r;
    }
    let keys = [(&patch.toggle_hotkey, &mut v.toggle_hotkey), (&patch.tile_hotkey, &mut v.tile_hotkey), (&patch.minimize_hotkey, &mut v.minimize_hotkey), (&patch.next_client_hotkey, &mut v.next_client_hotkey), (&patch.prev_client_hotkey, &mut v.prev_client_hotkey)];
    let (mut rekey, mut changed) = (false, Vec::new());
    for (new, to) in keys {
        if let Some(k) = new {
            if k.trim() != to.as_str() {
                changed.push(k.trim());
            }
            *to = k.trim().to_owned();
            rekey = true;
        }
    }
    if rekey && let Err(e) = crate::hotkeys::try_change(app, Some(&v), None, &changed) {
        if v.panic_hotkey != had
            && let Err(e) = set_panic_hotkey(app, &v.panic_hotkey, &had)
        {
            log::warn!("could not roll back the panic hotkey: {e}");
        }
        return Err(e);
    }
    let rest = s.db.save_settings(&v);
    if rest.is_err() {
        if rekey {
            crate::hotkeys::sync(app);
        }
        if v.panic_hotkey != had
            && let Err(e) = set_panic_hotkey(app, &v.panic_hotkey, &had)
        {
            log::warn!("could not roll back the panic hotkey after a failed save: {e}");
        }
    }
    drop(change);
    rest?;
    match protect {
        Some(false) => s.multi.release_shared(),
        Some(true) if v.multi_instance => protect_running(s, &v),
        _ => {}
    }
    if let Some(on) = patch.keep_spots {
        s.tracker.keep_spots(on, None);
        if !on && let Err(e) = s.db.set_setting_value(crate::instances::SPOTS_KEY, None) {
            log::warn!("could not forget the layout spots: {e}");
        }
    }
    crate::browse::set_lock(v.lock_purchases);
    if patch.language.is_some() {
        crate::i18n::set(&v.language);
    }
    crate::tray::refresh(app);
    if let Some(u) = self_update {
        crate::self_update::switched(app, u);
    }
    if remote_changed {
        s.remote.notify_settings_changed();
    }
    Ok(v)
}

#[tauri::command(async)]
pub fn remote_status(app: AppHandle) -> Result<RemoteStatus> {
    crate::remote::status(&app)
}

#[tauri::command(async)]
pub fn remote_pair_start(app: AppHandle) -> Result<RemotePairSession> {
    crate::remote::pair_start(&app)
}

#[tauri::command]
pub fn remote_pair_cancel(app: AppHandle) {
    crate::remote::pair_cancel(&app);
}

#[tauri::command(async)]
pub fn remote_pair_approve(app: AppHandle, viewer_id: String, approve: bool, role: Option<RemoteRole>, sas: Option<String>) -> Result<()> {
    crate::remote::pair_approve(&app, &viewer_id, approve, role.unwrap_or(RemoteRole::Readonly), sas.as_deref())
}

#[tauri::command(async)]
pub fn tuner_status(s: State<'_, App>) -> Result<crate::instances::tuner::TunerStatus> {
    let load = crate::instances::tuner::load(&s.metrics, s.tuner.mode() != crate::model::TunerMode::Off);
    Ok(s.tuner.status(crate::instances::frames::status(), load))
}

#[tauri::command(async)]
pub fn tuner_log(s: State<'_, App>, before_id: Option<i64>, limit: u32) -> Result<Vec<crate::instances::tuner::TunerDecision>> {
    let rows = s.db.tuner_events(before_id, limit.clamp(1, 200))?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, detail)| serde_json::from_str::<crate::instances::tuner::TunerDecision>(&detail).ok().map(|d| crate::instances::tuner::TunerDecision { id, ..d }))
        .collect())
}

#[tauri::command]
pub fn tuner_forget(app: AppHandle, s: State<'_, App>) -> Result<()> {
    s.tuner.forget(&s.db, now_ms())?;
    let _ = app.emit("tuner://changed", ());
    let _ = app.emit("tuner://costs", ());
    Ok(())
}

const CHECK_LONGEST: Duration = Duration::from_secs(90);
const CHECK_STOPS: Duration = Duration::from_secs(5);

/// Runs a Quick check and returns when it ends; every user launch and benchmark is refused meanwhile.
#[tauri::command]
pub async fn tuner_check(app: AppHandle, s: State<'_, App>) -> Result<()> {
    if BENCHING.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(AppError::Invalid(tr!("A measurement is already running.")));
    }
    let _measuring = s.bulk.begin_measuring()?;
    s.tuner.ask_check().map_err(AppError::Invalid)?;
    let _ = app.emit("tuner://changed", ());
    let until = Instant::now() + CHECK_LONGEST;
    while s.tuner.running() && Instant::now() < until + CHECK_STOPS {
        if Instant::now() > until {
            s.tuner.stop();
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Ok(())
}

/// Starts Find my limit and returns once it is under way; the run then ends on its own or on Stop.
#[tauri::command]
pub async fn tuner_ramp_start(app: AppHandle, plan: crate::instances::tuner::RampPlan) -> Result<()> {
    if BENCHING.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(AppError::Invalid(tr!("A measurement is already running.")));
    }
    let (started, begun) = tokio::sync::oneshot::channel();
    tauri::async_runtime::spawn(crate::instances::tuner::ramp(app, plan, started));
    begun.await.unwrap_or_else(|_| Err(AppError::Invalid(tr!("Find my limit could not start."))))
}

#[tauri::command]
pub fn tuner_stop(s: State<'_, App>) {
    s.tuner.stop();
}

/// Puts a suggestion's pick to use for new alts in its game, or hides it for 24 hours.
#[tauri::command]
pub async fn tuner_suggestion(app: AppHandle, s: State<'_, App>, id: String, choice: crate::instances::tuner::SuggestionChoice) -> Result<()> {
    let gone = || AppError::Invalid(tr!("This suggestion is no longer there."));
    let g = s.tuner.suggestion(&id).ok_or_else(gone)?;
    match choice {
        crate::instances::tuner::SuggestionChoice::Dismiss => s.tuner.dismiss(&s, &id, now_ms()),
        crate::instances::tuner::SuggestionChoice::UseNew => {
            let universe = match g.universe_id {
                Some(u) => u,
                None => crate::launcher::universe_of(&s.api, g.place_id).await?.ok_or_else(|| AppError::Invalid(tr!("Roblox doesn't know this game, so the pick can't be kept.")))?,
            };
            let d = s.tuner.use_pick(&s, &g, universe, now_ms())?;
            crate::instances::tuner::keep(&s.db, &d);
        }
    }
    let _ = app.emit("tuner://changed", ());
    Ok(())
}

#[tauri::command(async)]
pub fn tuner_pick_remove(app: AppHandle, s: State<'_, App>, universe_id: i64) -> Result<()> {
    if !s.tuner.remove_pick(&s, universe_id) {
        return Err(AppError::Invalid(tr!("This game has no Tuner pick.")));
    }
    let _ = app.emit("tuner://changed", ());
    Ok(())
}

#[tauri::command(async)]
pub fn security_events(s: State<'_, App>) -> Result<Vec<SecurityEvent>> {
    s.db.security_events()
}

#[tauri::command(async)]
pub fn remote_device_revoke(app: AppHandle, device_id: String) -> Result<()> {
    crate::remote::device_revoke(&app, &device_id)
}

#[tauri::command(async)]
pub fn remote_device_update(app: AppHandle, device_id: String, label: Option<String>, role: Option<RemoteRole>) -> Result<()> {
    crate::remote::device_update(&app, &device_id, label, role)
}

#[tauri::command(async)]
pub fn remote_set_paused(app: AppHandle, paused: bool) -> Result<()> {
    crate::remote::set_paused(&app, paused)
}

#[tauri::command(async)]
pub fn remote_push_test(app: AppHandle, device_id: String) -> Result<()> {
    crate::remote::webpush::test(&app, &device_id)
}

#[tauri::command]
pub fn network_status(s: State<'_, App>) -> NetworkStatus {
    s.network.get()
}

#[cfg(test)]
mod tests {
    #[test]
    fn private_server_targets_are_not_shareable() {
        use crate::model::LaunchTarget as T;
        let yes = [T::Place { place_id: 1, launch_data: None }, T::Server { place_id: 1, job_id: "j".into() }, T::Universe { universe_id: 1 }, T::FollowUser { user_id: 1 }];
        let no = [
            T::PrivateLink { place_id: 1, link_code: "c".into() },
            T::PrivateAccess { place_id: 1, access_code: "c".into() },
            T::ShareLink { code: "c".into(), link_type: "Server".into() },
            T::ShareLinkV2 { code: "c".into() },
        ];
        assert!(yes.iter().all(crate::commands::shareable));
        assert!(!no.iter().any(crate::commands::shareable));
    }

    #[test]
    fn portable_settings_drop_this_pcs_own() {
        let v = crate::commands::portable_settings(serde_json::json!({ "remote": {}, "layoutMonitor": "x", "onboarded": true, "autoBackup": {}, "fpsCap": 20 }));
        assert_eq!(v, serde_json::json!({ "fpsCap": 20 }));
        let all = serde_json::to_string(&crate::commands::portable_settings(serde_json::to_value(crate::model::Settings::default()).unwrap())).unwrap().to_lowercase();
        for secret in ["remote", "relay", "webhook", "cookie", "password"] {
            assert!(!all.contains(secret), "{secret} would travel in a config file");
        }
    }

    #[test]
    fn changed_keys_are_the_differing_portable_ones() {
        let here = serde_json::json!({ "fpsCap": 60, "language": "en", "lowGraphics": false, "onboarded": true, "remote": { "enabled": false } });
        let file = serde_json::json!({ "fpsCap": 20, "language": "en", "lowGraphics": false, "onboarded": false, "remote": { "enabled": true }, "unknown": 1 });
        assert_eq!(crate::commands::changed_keys(&here, &file), ["fpsCap"]);
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        let path = std::env::temp_dir().join(format!("roalt-tail-{}.log", uuid::Uuid::new_v4()));
        assert!(crate::commands::tail(&path, 5).unwrap().is_empty());
        std::fs::write(&path, "a\nb\nc\nd\n").unwrap();
        assert_eq!(crate::commands::tail(&path, 2).unwrap(), ["c", "d"]);
        assert_eq!(crate::commands::tail(&path, 10).unwrap(), ["a", "b", "c", "d"]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn game_search_takes_2_to_50_characters() {
        assert_eq!(super::search_query("  blox fruits ").unwrap(), "blox fruits");
        assert!(super::search_query("ab").is_ok());
        assert!(super::search_query(&"é".repeat(50)).is_ok());
        for bad in ["", "a", "  a  "] {
            assert!(super::search_query(bad).is_err(), "{bad:?}");
        }
        assert!(super::search_query(&"a".repeat(51)).is_err());
    }

    #[test]
    fn memory_pressure_close_is_off_or_80_to_98() {
        let set = |p| super::apply_performance(&mut crate::model::Settings::default(), &crate::model::SettingsPatch { mem_pressure_close_pct: Some(p), ..Default::default() });
        for ok in [0, 80, 98] {
            assert!(set(ok).is_ok(), "{ok}");
        }
        for bad in [1, 79, 99, 100] {
            assert!(set(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn recovery_file_holds_only_a_code() {
        assert!(super::recovery_file_text("abc def 234").unwrap().contains("ABC-DEF-234"));
        for other in ["", "ABC-DEF-23", "ABC-DEF-230", "cookie=_|WARNING:-DO-NOT-SHARE", "ABC-DEF-234\nand more"] {
            assert!(matches!(super::recovery_file_text(other), Err(crate::error::AppError::Invalid(_))), "{other:?}");
        }
    }

    use super::{GameDetails, GameInfo, find_cookies, game_info_of, is_image, normalize_cookie, ram_accounts, shutdown_secs, close_at_secs, pending_close_at, CLOSE_AT_KEY, now_ms};

    #[test]
    fn servers_estimate_rounds_up_and_needs_a_size() {
        use super::servers_estimate;
        assert_eq!(servers_estimate(0, 12), Some(0));
        assert_eq!(servers_estimate(1, 12), Some(1));
        assert_eq!(servers_estimate(24, 12), Some(2));
        assert_eq!(servers_estimate(25, 12), Some(3));
        assert_eq!(servers_estimate(25, 0), None);
        assert_eq!(servers_estimate(-3, 12), Some(0));
    }

    fn roli(value: Option<i64>) -> crate::model::RolimonsItem {
        crate::model::RolimonsItem {
            name: String::new(),
            rap: None,
            value,
            demand: Some(2),
            trend: None,
            projected: false,
            hyped: false,
            rare: false,
            acronym: None,
        }
    }

    #[test]
    fn value_of_adds_copies_and_falls_back_to_rap() {
        use super::{Holdings, TOP_ITEMS, value_of};
        use crate::roblox_api::types::Holding;
        let hold = |asset_id, copies, rap| Holding { asset_id, name: format!("item {asset_id}"), copies, rap };
        let held = Holdings { fetched_at: 5, partial: false, items: vec![hold(1, 2, 100), hold(2, 1, 1_000), hold(3, 1, 50)] };

        let v = value_of(&held, None);
        assert_eq!((v.count, v.rap, v.value, v.fetched_at, v.partial), (4, 1_250, None, 5, false), "RAP of every copy; no value without Rolimons");
        assert_eq!(v.top.iter().map(|i| i.asset_id).collect::<Vec<_>>(), [2, 1, 3], "by worth each");

        let list = std::collections::HashMap::from([(1, roli(Some(900))), (2, roli(None))]);
        let v = value_of(&held, Some(&list));
        assert_eq!(v.value, Some(2 * 900 + 1_000 + 50));
        assert_eq!(v.rap, 1_250, "RAP stays Roblox's");
        assert_eq!(v.top.iter().map(|i| i.asset_id).collect::<Vec<_>>(), [2, 1, 3]);
        assert!(v.top[2].rolimons.is_none() && v.top[1].rolimons.as_ref().is_some_and(|r| r.value == Some(900)));

        let many = Holdings { fetched_at: 0, partial: true, items: (1..=15).map(|i| hold(i, 1, i * 10)).collect() };
        let v = value_of(&many, None);
        assert_eq!((v.top.len(), v.top[0].asset_id, v.count, v.partial), (TOP_ITEMS, 15, 15, true));
        assert!(!crate::model::Settings::default().rolimons_values, "Rolimons is off until turned on");
    }

    #[test]
    fn looks_keep_only_plain_colours() {
        use super::{checked_look, LOOK_MAX};
        use crate::model::Look;
        let look = |pairs: &[(&str, &str)]| Look { colors: pairs.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect(), ..Look::default() };
        let ok = checked_look(look(&[("ground", "#0A1B2C"), ("fg-2", "#ffffff")])).unwrap();
        assert_eq!(ok.colors["ground"], "#0a1b2c", "stored lower-case");
        for bad in [("ground", "red"), ("ground", "#12345"), ("ground", "#1234567"), ("Ground", "#000000"), ("", "#000000"), ("a b", "#000000"), ("--ground", "#000000x")] {
            assert!(checked_look(look(&[bad])).is_err(), "{bad:?}");
        }
        let many: Vec<(String, String)> = (0..=LOOK_MAX).map(|i| (format!("t{i}"), "#000000".to_string())).collect();
        assert!(checked_look(Look { colors: many.into_iter().collect(), ..Look::default() }).is_err(), "too many colours");
        assert!(checked_look(Look::default()).is_ok(), "no colours is the base");
    }

    #[test]
    fn knows_images_by_their_bytes() {
        assert!(is_image(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', 0]));
        assert!(is_image(&[0xff, 0xd8, 0xff, 0xe0]));
        assert!(is_image(b"GIF89a"));
        assert!(is_image(b"RIFF\0\0\0\0WEBPVP8 "));
        assert!(!is_image(b"RIFF\0\0\0\0WAVE"));
        assert!(!is_image(b"<svg></svg>"));
        assert!(!is_image(b""));
    }

    const W: &str = "_|WARNING:-DO-NOT-SHARE-THIS.--Sharing-this-will-allow-someone-to-log-in-as-you-and-to-steal-your-ROBUX-and-items.|_";

    #[test]
    fn finds_cookies_in_pasted_lists() {
        let (a, b) = (format!("{W}ABC123"), format!("{W}CAEaAh+/x="));
        let text = format!("user:pass:{a}
  {b}  
.ROBLOSECURITY={a};
\"{b}\", other
nothing here
{W}
{a} {b}");
        assert_eq!(find_cookies(&text), [a.clone(), b.clone()]);
        assert_eq!(find_cookies(&format!("{a}:user:pass")), std::slice::from_ref(&a));
        assert_eq!(find_cookies(&format!("{a}\u{201d}\u{200b}")), [a], "a smart quote or zero-width space ends it");
        assert!(find_cookies("no cookies").is_empty());
    }

    #[test]
    fn stored_settings_read_as_a_patch() {
        let json = serde_json::to_value(crate::model::Settings::default()).unwrap();
        let patch: crate::model::SettingsPatch = serde_json::from_value(json).unwrap();
        assert_eq!(patch.fps_cap, Some(crate::model::Settings::default().fps_cap));
        assert_eq!(patch.discord.map(|d| d.sign_in), Some(true));
    }

    #[test]
    fn reads_roblox_account_manager_json() {
        let json = br#"[{"SecurityToken":"tok","Username":"u","Alias":"farm","Description":"note","Group":"Default"},{"SecurityToken":"","Alias":null}]"#;
        let list = ram_accounts(json).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!((list[0].0.as_deref(), list[0].1.alias.as_str(), list[0].1.notes.as_str()), (Some("tok"), "farm", "note"));
        assert!(list[1].0.is_none() && list[1].1.alias.is_empty());
        assert!(list[0].1.group.is_empty() && list[1].1.group.is_empty(), "RAM's Default, or none, is no group");
        let grouped = ram_accounts(br#"[{"SecurityToken":"tok","Group":"Farm 1"}]"#).unwrap();
        assert_eq!(grouped[0].1.group, "Farm 1");
        let bom = [b"\xEF\xBB\xBF".as_slice(), b"[]"].concat();
        assert!(ram_accounts(&bom).unwrap().is_empty());
        assert!(ram_accounts(b"{}").is_err());
    }

    #[test]
    fn shutdown_delays() {
        let now = 1_000_000_000_000;
        assert_eq!(shutdown_secs(None, Some(3600), now).unwrap(), 3600);
        assert_eq!(shutdown_secs(Some(now + 5_000_000), Some(60), now).unwrap(), 60);
        assert_eq!(shutdown_secs(Some(now + 90_001), None, now).unwrap(), 91);
        for bad in [(None, None), (None, Some(59)), (Some(now - 1000), None), (Some(now + 59_000), None), (None, Some(7 * 24 * 3600 + 1))] {
            assert!(shutdown_secs(bad.0, bad.1, now).is_err(), "{bad:?}");
        }
        assert_eq!(shutdown_secs(None, Some(7 * 24 * 3600), now).unwrap(), 7 * 24 * 3600);
    }

    #[test]
    fn close_at_takes_one_minute_to_seven_days() {
        let now = 1_000_000_000_000;
        assert!(close_at_secs(None, Some(59), now).is_err());
        assert_eq!(close_at_secs(None, Some(60), now).unwrap(), 60);
        assert!(close_at_secs(None, None, now).is_err());
    }

    #[test]
    fn a_past_close_at_is_not_pending() {
        let db = crate::storage::Db::open_in_memory().unwrap();
        assert_eq!(pending_close_at(&db), None);
        db.set_setting_value(CLOSE_AT_KEY, Some(&(now_ms() - 1000).to_string())).unwrap();
        assert_eq!(pending_close_at(&db), None);
        let ahead = now_ms() + 60_000;
        db.set_setting_value(CLOSE_AT_KEY, Some(&ahead.to_string())).unwrap();
        assert_eq!(pending_close_at(&db), Some(ahead));
    }

    #[test]
    fn a_favourite_profile_settings_would_refuse_is_refused() {
        let v = crate::model::Settings::default();
        assert!(crate::performance::check(&crate::performance::Profile { fps_cap: Some(1), ..Default::default() }, &v).is_err());
        assert!(crate::performance::check(&crate::performance::Profile { fps_cap: Some(30), ..Default::default() }, &v).is_ok());
    }

    #[test]
    fn the_suggested_panic_hotkey_parses() {
        assert!(crate::model::Settings::default().panic_hotkey.is_empty(), "off until the user picks one");
        let k = "Ctrl+Shift+F12";
        assert!(k.parse::<tauri_plugin_global_shortcut::Shortcut>().is_ok(), "{k}");
        assert!("Ctrl+Shift+".parse::<tauri_plugin_global_shortcut::Shortcut>().is_err());
    }

    #[test]
    fn game_info_keeps_the_asked_place() {
        let g = GameDetails {
            universe_id: 994732206,
            root_place_id: 2753915549,
            name: "Blox Fruits".into(),
            creator: "Gamer Robot Inc".into(),
            playing: 193096,
            visits: 65079604670,
            max_players: 12,
            private_servers: true,
            ..Default::default()
        };
        let info = game_info_of(7449423635, g, Some("https://tr.rbxcdn.com/i".into()));
        let want = GameInfo {
            place_id: 7449423635,
            universe_id: 994732206,
            root_place_id: 2753915549,
            name: "Blox Fruits".into(),
            creator: "Gamer Robot Inc".into(),
            playing: 193096,
            visits: 65079604670,
            max_players: 12,
            icon_url: Some("https://tr.rbxcdn.com/i".into()),
            private_servers: true,
        };
        assert_eq!(info, want);
        assert_eq!(serde_json::from_str::<GameInfo>(&serde_json::to_string(&info).unwrap()).unwrap(), want);
    }

    #[test]
    fn cookie_input_forms() {
        for raw in ["abc123", " abc123 ", "\"abc123\"", ".ROBLOSECURITY=abc123;", "'.ROBLOSECURITY=abc123'"] {
            assert_eq!(normalize_cookie(raw).unwrap().expose(), "abc123", "{raw}");
        }
        assert!(normalize_cookie("").is_err());
        assert!(normalize_cookie("has space").is_err());
        assert!(normalize_cookie(".ROBLOSECURITY=").is_err());
    }

    #[test]
    fn csv_cells_are_quoted_and_never_formulas() {
        assert_eq!(super::csv_line(&["a", "b c", ""]), "a,b c,\r\n");
        assert_eq!(super::csv_line(&["say \"hi\", you", "two\nlines"]), "\"say \"\"hi\"\", you\",\"two\nlines\"\r\n");
        assert_eq!(super::csv_line(&["=1+1", "-5", "@x", "+1", "a=b"]), "'=1+1,'-5,'@x,'+1,a=b\r\n");
    }
}

#[cfg(test)]
mod swap_tests {
    use crate::error::AppError;

    #[test]
    fn swap_blocked_waits_for_browse_and_refuses_a_live_client() {
        assert!(super::swap_blocked(false, false).is_ok());
        assert!(matches!(super::swap_blocked(true, false), Err(AppError::Wait(_))));
        assert!(matches!(super::swap_blocked(true, true), Err(AppError::Wait(_))));
        assert!(matches!(super::swap_blocked(false, true), Err(AppError::Invalid(_))));
    }

    #[test]
    fn resign_target_refuses_another_user() {
        let u = super::AuthenticatedUser { id: 7, name: "other".into(), display_name: "Other".into() };
        assert!(super::resign_target(7, "bob", &u).is_ok());
        match super::resign_target(8, "bob", &u) {
            Err(AppError::Invalid(m)) => assert!(m.contains("other") && m.contains("bob"), "{m}"),
            r => panic!("{r:?}"),
        }
    }
}
