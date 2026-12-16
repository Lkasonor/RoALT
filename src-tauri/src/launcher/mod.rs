pub mod authenticode;
pub mod bulk;
pub mod client;
pub mod client_settings;
pub mod flags;
pub mod links;
pub mod target;
pub mod update;
pub mod uri;

use serde_json::Value;
use uuid::Uuid;

use crate::App;
use crate::error::{AppError, Result};
use crate::instances::tuner::TunerPick;
use crate::model::{FlagScope, FpsSource, Gpu, LaunchInfo, LaunchTarget, TunerMode};
use crate::roblox_api::Client;
use crate::roblox_api::types::{ShareLinkResolution, ShareLinkV2, ShareTarget};
use crate::vault::{Secret, cookie_aad};

// Roblox's limit on launch data, in bytes.
const MAX_LAUNCH_DATA: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Join {
    Game { place_id: i64, launch_data: Option<String> },
    Job { place_id: i64, job_id: String },
    // Share-link and privateServerLinkCode joins send only the link code.
    Private { place_id: i64, link_code: Option<String>, access_code: Option<String> },
    Follow { user_id: i64 },
}

impl Join {
    pub fn place_id(&self) -> Option<i64> {
        match self {
            Join::Game { place_id, .. } | Join::Job { place_id, .. } | Join::Private { place_id, .. } => Some(*place_id),
            Join::Follow { .. } => None,
        }
    }
}

pub async fn resolve(
    api: &Client,
    account_id: i64,
    cookie: &Secret,
    target: &LaunchTarget,
) -> Result<(Join, Option<String>)> {
    let mut warning = None;
    let join = match target.clone() {
        LaunchTarget::Place { place_id, launch_data } => Join::Game { place_id, launch_data },
        LaunchTarget::Server { place_id, job_id } => Join::Job { place_id, job_id },
        LaunchTarget::PrivateLink { place_id, link_code } => {
            Join::Private { place_id, link_code: Some(link_code), access_code: None }
        }
        LaunchTarget::PrivateAccess { place_id, access_code } => {
            Join::Private { place_id, link_code: None, access_code: Some(access_code) }
        }
        LaunchTarget::ShareLink { code, link_type } => {
            let (join, expired) =
                share_join(api, api.resolve_share_link(account_id, cookie, &code, &link_type).await?).await?;
            warning = expired.then(expired_warning);
            join
        }
        LaunchTarget::ShareLinkV2 { code } => {
            let v = api.resolve_share_link_v2(account_id, cookie, &code).await?;
            warning = is_status(&v.status, "Expired").then(expired_warning);
            v2_join(v)?
        }
        LaunchTarget::Universe { universe_id } => {
            Join::Game { place_id: root_place(api, universe_id).await?, launch_data: None }
        }
        LaunchTarget::FollowUser { user_id } => Join::Follow { user_id },
    };
    let (join, dropped) = cap_launch_data(join);
    Ok((join, warning.or_else(|| dropped.then(|| tr!("The link's launch data is over Roblox's 200-byte limit and was left out.")))))
}

fn expired_warning() -> String {
    tr!("This share link has expired, so Roblox may refuse the join.")
}

const MAX_ARGS_LEN: usize = 512;
const MAX_ARGS: usize = 32;

// A bootstrapper may hand these arguments to a shell.
pub fn launch_args(text: &str) -> Result<Vec<String>> {
    let invalid = |why: String| Err(AppError::Invalid(why));
    if text.chars().count() > MAX_ARGS_LEN {
        return invalid(tr!("Launch arguments can be at most {max} characters.", max = MAX_ARGS_LEN));
    }
    if let Some(c) = text.chars().find(|&c| c.is_control() && !matches!(c, ' ' | '\t') || "\"'&|<>^".contains(c)) {
        return invalid(if c.is_control() {
            tr!("Launch arguments can't contain line breaks or control characters.")
        } else {
            tr!("Launch arguments can't contain {char}.", char = c)
        });
    }
    let args: Vec<String> = text.split_whitespace().map(str::to_owned).collect();
    if args.len() > MAX_ARGS {
        return invalid(tr!("Launch arguments can be at most {max} words.", max = MAX_ARGS));
    }
    if args.iter().any(|a| a.to_ascii_lowercase().starts_with("roblox-player:")) {
        return invalid(tr!("Launch arguments can't contain another roblox-player: link."));
    }
    Ok(args)
}

fn args_for(s: &App, account_id: i64) -> Result<Vec<String>> {
    let own = s.db.effective(account_id)?.launch_args;
    launch_args(&own.map_or_else(|| s.db.settings().map(|v| v.launch_args), Ok)?)
}

pub async fn launch(s: &App, account_id: i64, target: &LaunchTarget, fps_cap: Option<u32>, pick: Option<TunerPick>) -> Result<LaunchInfo> {
    let held = client_settings::LOCK.lock().await;
    let cookie = account_cookie(s, account_id)?;
    let (exe, production, self_updates) = update::launch_client(s).await?;
    let args = args_for(s, account_id)?;
    let (join, warning) = resolve(&s.api, account_id, &cookie, target).await?;
    let (join, warning) = through_start_place(&s.api, account_id, &cookie, join, warning).await;
    let rules = s.db.game_rules()?;
    let global = s.db.settings()?;
    let tuned = global.tuner.mode != TunerMode::Off;
    let universe_id = match join.place_id() {
        Some(place_id) if wants_universe(!rules.is_empty(), tuned, || s.tuner.has_picks(s)) => {
            universe_of(&s.api, place_id).await.inspect_err(|e| log::info!("game of place {place_id} unknown, no game rule or Tuner pick: {e}")).ok().flatten()
        }
        _ => None,
    };
    let account = s.db.effective(account_id)?;
    let rule = universe_id.and_then(|u| rules.get(&u)).map(|r| &r.profile);
    let settings = crate::performance::layered(&global, rule, account.profile.as_ref());
    let stored = universe_id.filter(|_| tuned).and_then(|u| s.tuner.launch_pick(s, u));
    let pick = tuner_layer(pick, stored, account.full_quality || s.db.main_account()? == Some(account_id));
    let gpu = picked_gpu(settings.gpu, pick.gpu.filter(|_| crate::instances::gpu::pair().is_some()));
    let (exe, mods_skipped) = tokio::task::block_in_place(|| crate::mods::runtime::prepare(s, exe, self_updates, gpu));
    let warning = match (warning, mods_skipped) {
        (w, None) => w,
        (None, Some(m)) => Some(tr!("Modpacks weren't applied: {why}", why = m)),
        (Some(w), Some(m)) => Some(format!("{w} {}", tr!("Modpacks weren't applied: {why}", why = m))),
    };
    // Roblox can rotate the cookie in any answer, and the old one stops working.
    let assertion = s
        .api
        .client_assertion(account_id, &account_cookie(s, account_id)?)
        .await
        .inspect_err(|e| log::warn!("client assertion for account {account_id} failed, ticket fetched without it: {e}"))
        .ok();
    let ticket = s.api.authentication_ticket(account_id, &account_cookie(s, account_id)?, assertion.as_ref()).await?;
    let (browser_tracker_id, started_at) = (uri::new_browser_tracker_id(), crate::commands::now_ms());
    let place = uri::PlaceLaunch { join: &join, browser_tracker_id, join_attempt_id: Uuid::new_v4() };
    let own_cap = s.db.account(account_id)?.fps_cap;
    let (fps, fps_source) = fps_layers(
        [
            (FpsSource::Explicit, fps_cap),
            (FpsSource::Own, own_cap),
            (FpsSource::Profile, account.profile.as_ref().and_then(|p| p.fps_cap)),
            (FpsSource::Rule, rule.and_then(|p| p.fps_cap)),
            (FpsSource::Group, account.fps_cap),
        ],
        global.fps_cap,
    );
    let (fps, fps_source) = picked_fps(fps, fps_source, pick.fps_cap);
    let full_quality = account.full_quality;
    let undo = client_settings::apply(&s.db, Some(account_id), fps, settings.low_graphics && !full_quality);
    let (fps_in_force, fps_source) =
        if fps > 0 && undo.is_some() { (Some(u16::try_from(fps).unwrap_or(u16::MAX)), fps_source) } else { (None, FpsSource::Roblox) };
    let lighter = (settings.lighter_rendering && !full_quality).then_some(&settings.render_flags);
    let custom = match settings.custom_flags_scope {
        FlagScope::Global => &settings.custom_flags,
        FlagScope::Account => &account.custom_flags,
    };
    let set = flags::launch_set(lighter, custom);
    let flags = match (set.is_empty(), exe.bootstrapper) {
        (true, _) => None,
        (false, true) => {
            log::info!("FFlags skipped for account {account_id}: a bootstrapper manages Roblox's flags");
            None
        }
        (false, false) => flags::apply_for(Some(account_id), &exe.path, &set),
    };
    let waiting = undo.is_some() || flags.is_some();
    let put_back = move |undo: Option<client_settings::Undo>| {
        if let Some(undo) = undo {
            undo.put_back();
        }
        if let Some(flags) = flags {
            flags.put_back();
        }
    };
    let since = std::time::SystemTime::now();
    let started = client::start(Some(account_id), &exe, &uri::player_uri(&ticket, started_at, &place, production), &args);
    match &started {
        Ok((pid, pid_start)) if waiting => {
            // A bootstrapper exits by design; only the log tells.
            let client = (!exe.bootstrapper).then_some((*pid, *pid_start));
            tauri::async_runtime::spawn(async move {
                let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let keeping = undo.map(|undo| {
                    let stop = stop.clone();
                    tokio::task::spawn_blocking(move || undo.keep_until(&stop))
                });
                client_settings::wait_until_read(browser_tracker_id, since, client).await;
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
                let undo = match keeping {
                    Some(k) => k.await.inspect_err(|e| log::warn!("Roblox settings: keeping this launch's values failed: {e}")).ok(),
                    None => None,
                };
                if let Err(e) = tokio::task::spawn_blocking(move || put_back(undo)).await {
                    log::warn!("Roblox settings: putting the user's own back failed: {e}");
                }
                drop(held);
            });
        }
        _ => put_back(undo),
    }
    let (pid, pid_start) = started?;
    update::note_started(s, &exe, production, pid, pid_start);

    log::info!(
        "launched account {account_id} (pid {pid}, bootstrapper: {}, {} extra argument(s), Roblox processes running now: {}, lighter rendering: {}, custom FFlags: {}, full quality: {})",
        exe.bootstrapper,
        args.len(),
        crate::instances::process::roblox_processes().len(),
        settings.lighter_rendering,
        custom.len(),
        account.full_quality,
    );
    Ok(LaunchInfo {
        account_id,
        pid,
        browser_tracker_id,
        place_id: join.place_id(),
        started_at,
        via_bootstrapper: exe.bootstrapper,
        warning,
        fps_cap,
        fps_in_force,
        fps_source,
        pid_start: Some(pid_start),
        universe_id,
        gpu: crate::mods::lanes::of(&exe.path),
    })
}

fn wants_universe(rules: bool, tuned: bool, picks: impl FnOnce() -> bool) -> bool {
    rules || (tuned && picks())
}

fn tuner_layer(asked: Option<TunerPick>, stored: Option<TunerPick>, excluded: bool) -> TunerPick {
    if excluded { TunerPick::default() } else { asked.or(stored).unwrap_or_default() }
}

fn picked_fps(fps: u32, source: FpsSource, pick: Option<u16>) -> (u32, FpsSource) {
    match pick.filter(|&p| p > 0 && fps == 0) {
        Some(p) => (u32::from(p), FpsSource::Tuner),
        None => (fps, source),
    }
}

fn picked_gpu(layered: Gpu, pick: Option<Gpu>) -> Gpu {
    match (layered, pick) {
        (Gpu::Auto, Some(p)) => p,
        _ => layered,
    }
}

fn fps_layers(layers: [(FpsSource, Option<u32>); 5], global: u32) -> (u32, FpsSource) {
    let (fps, source) = layers.into_iter().find_map(|(source, fps)| Some((fps?, source))).unwrap_or((global, FpsSource::Global));
    (fps, if fps == 0 { FpsSource::Roblox } else { source })
}

pub async fn launch_check(s: &App, account_id: i64, target: &LaunchTarget) -> Result<()> {
    let cookie = account_cookie(s, account_id)?;
    client::find()?;
    args_for(s, account_id)?;
    resolve(&s.api, account_id, &cookie, target).await?;
    let assertion = s.api.client_assertion(account_id, &account_cookie(s, account_id)?).await.ok();
    s.api.authentication_ticket(account_id, &account_cookie(s, account_id)?, assertion.as_ref()).await.map(drop)
}

pub(crate) fn account_cookie(s: &App, account_id: i64) -> Result<Secret> {
    let (user_id, blob) = s.db.account_cookie(account_id)?;
    s.vault.decrypt_secret(&cookie_aad(user_id), &blob)
}

enum ShareKind {
    Server,
    Invite,
    Game,
    Profile,
}

async fn share_join(api: &Client, r: ShareLinkResolution) -> Result<(Join, bool)> {
    let filled = [
        (ShareKind::Server, r.private_server_invite_data),
        (ShareKind::Invite, r.experience_invite_data),
        (ShareKind::Invite, r.notification_experience_invite_data),
        (ShareKind::Game, r.screenshot_invite_data),
        (ShareKind::Game, r.experience_details_invite_data),
        (ShareKind::Game, r.experience_affiliate_data),
        (ShareKind::Game, r.experience_event_data),
        (ShareKind::Profile, r.profile_link_resolution_response_data),
    ];
    let Some((kind, t)) = filled.into_iter().find_map(|(kind, t)| Some((kind, t?))) else {
        return Err(AppError::Invalid(tr!("This share link doesn't lead to a game or a player.")));
    };
    if is_status(&t.status, "Invalid") {
        return Err(no_longer_valid());
    }
    // As the website does: an invite joins its server only while it is Valid.
    let job = match kind {
        ShareKind::Invite if t.status.is_none() || is_status(&t.status, "Valid") => code(t.instance_id.clone()),
        _ => None,
    };
    let expired = is_status(&t.status, "Expired");
    let join = match (kind, job) {
        (ShareKind::Server, _) => Join::Private {
            place_id: share_place(api, &t).await?,
            link_code: Some(code(t.link_code).ok_or_else(no_longer_valid)?),
            access_code: None,
        },
        (ShareKind::Invite, Some(job_id)) => Join::Job { place_id: share_place(api, &t).await?, job_id },
        (ShareKind::Profile, _) => Join::Follow { user_id: t.user_id.ok_or_else(no_longer_valid)? },
        (ShareKind::Invite | ShareKind::Game, _) => {
            let data = t.launch_data.clone().filter(|d| !d.is_empty());
            let launch_data = data.or_else(|| text(t.join_data.as_ref()?.get("launchData")?));
            Join::Game { place_id: share_place(api, &t).await?, launch_data }
        }
    };
    Ok((join, expired))
}

fn v2_join(v: ShareLinkV2) -> Result<Join> {
    if is_status(&v.status, "Invalid") {
        return Err(no_longer_valid());
    }
    match (v.link_type.as_deref(), v.target_id) {
        (Some("Experience"), Some(place_id)) => {
            Ok(Join::Game { place_id, launch_data: v.custom_data.as_ref().and_then(text) })
        }
        _ => Err(AppError::Invalid(tr!("This share link doesn't lead to a game."))),
    }
}

async fn share_place(api: &Client, t: &ShareTarget) -> Result<i64> {
    match (t.place_id, t.universe_id) {
        (Some(place_id), _) => Ok(place_id),
        (None, Some(universe_id)) => root_place(api, universe_id).await,
        (None, None) => Err(no_longer_valid()),
    }
}

// Roblox refuses direct joins to a sub-place with "Allow direct access" off.
static START_INSTEAD: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<i64, Option<i64>>>> =
    std::sync::LazyLock::new(Default::default);

pub(crate) async fn through_start_place(
    api: &Client,
    account_id: i64,
    cookie: &Secret,
    join: Join,
    warning: Option<String>,
) -> (Join, Option<String>) {
    let (place_id, launch_data) = match &join {
        Join::Game { place_id, launch_data } => (*place_id, launch_data.clone()),
        Join::Job { place_id, .. } => (*place_id, None),
        _ => return (join, warning),
    };
    let Some(start) = start_place_instead(api, account_id, cookie, place_id).await else { return (join, warning) };
    log::info!("place {place_id} refuses direct joins: account {account_id} goes through start place {start}");
    let note = tr!("This game only lets players into that place through its start place, so the account starts there.");
    (Join::Game { place_id: start, launch_data }, Some(warning.map_or_else(|| note.clone(), |w| format!("{w} {note}"))))
}

async fn start_place_instead(api: &Client, account_id: i64, cookie: &Secret, place_id: i64) -> Option<i64> {
    let cache = || START_INSTEAD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(known) = cache().get(&place_id) {
        return *known;
    }
    let found = async {
        let Some(universe_id) = universe_of(api, place_id).await? else { return Ok(None) };
        let start = root_place(api, universe_id).await?;
        Ok::<_, AppError>((start != place_id && api.join_refused(account_id, cookie, place_id).await?).then_some(start))
    };
    match found.await {
        Ok(start) => *cache().entry(place_id).or_insert(start),
        Err(e) => {
            log::info!("could not tell whether place {place_id} takes direct joins, launched as asked: {e}");
            None
        }
    }
}

static UNIVERSE_OF: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<i64, Option<i64>>>> = std::sync::LazyLock::new(Default::default);

/// The game of `place_id` when it was looked up before.
pub(crate) fn known_universe(place_id: i64) -> Option<i64> {
    UNIVERSE_OF.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&place_id).copied().flatten()
}

pub(crate) async fn universe_of(api: &Client, place_id: i64) -> Result<Option<i64>> {
    let cache = || UNIVERSE_OF.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(known) = cache().get(&place_id) {
        return Ok(*known);
    }
    let found = api.place_universe(place_id).await?;
    cache().insert(place_id, found);
    Ok(found)
}

pub(crate) async fn root_place(api: &Client, universe_id: i64) -> Result<i64> {
    let mut found = api.universe_root_places(&[universe_id]).await?;
    let place = found.remove(&universe_id).map(|(place_id, _)| place_id);
    place.ok_or_else(|| AppError::Invalid(tr!("This game no longer exists.")))
}

fn cap_launch_data(join: Join) -> (Join, bool) {
    match join {
        Join::Game { place_id, launch_data: Some(d) } if d.len() > MAX_LAUNCH_DATA => {
            log::warn!("launch data of {} bytes dropped (limit {MAX_LAUNCH_DATA})", d.len());
            (Join::Game { place_id, launch_data: None }, true)
        }
        join => (join, false),
    }
}

fn code(v: Option<String>) -> Option<String> {
    v.filter(|c| !c.is_empty() && c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-'))
}

fn text(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()).filter(|s| !s.is_empty()),
        v => Some(v.to_string()),
    }
}

fn is_status(status: &Option<String>, want: &str) -> bool {
    status.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(want))
}

fn no_longer_valid() -> AppError {
    AppError::Invalid(tr!("This share link is no longer valid."))
}

#[cfg(test)]
mod tests {
    use super::{FpsSource, Gpu, TunerPick, fps_layers, launch_args, picked_fps, picked_gpu, tuner_layer, wants_universe};

    #[test]
    fn the_strongest_set_fps_layer_wins() {
        use FpsSource::*;
        let all = [Explicit, Own, Profile, Rule, Group];
        for (i, source) in all.into_iter().enumerate() {
            let layers = std::array::from_fn(|k| (all[k], (k >= i).then_some(10 * (k as u32 + 1))));
            assert_eq!(fps_layers(layers, 60), (10 * (i as u32 + 1), source), "{source:?} beats every weaker layer");
        }
        assert_eq!(fps_layers(all.map(|s| (s, None)), 60), (60, Global));
        assert_eq!(fps_layers(all.map(|s| (s, None)), 0), (0, Roblox), "nothing set keeps Roblox's own setting");
        let off = [(Explicit, None), (Own, Some(0)), (Profile, Some(30)), (Rule, None), (Group, Some(20))];
        assert_eq!(fps_layers(off, 60), (0, Roblox), "an own 0 still wins and means Roblox's setting");
    }

    #[test]
    fn a_tuner_pick_fills_only_knobs_the_user_left_unset() {
        use FpsSource::*;
        let all = [Explicit, Own, Profile, Rule, Group];
        assert_eq!(picked_fps(0, Roblox, Some(20)), (20, Tuner), "every layer, global included, left it unset");
        assert_eq!(picked_fps(60, Global, Some(20)), (60, Global), "a global cap beats the pick");
        for source in all {
            assert_eq!(picked_fps(30, source, Some(10)), (30, source), "{source:?} beats the pick");
        }
        assert_eq!(picked_fps(0, Roblox, None), (0, Roblox));
        assert_eq!(picked_fps(0, Roblox, Some(0)), (0, Roblox));
        assert_eq!(picked_gpu(Gpu::Auto, Some(Gpu::PowerSaving)), Gpu::PowerSaving);
        assert_eq!(picked_gpu(Gpu::HighPerformance, Some(Gpu::PowerSaving)), Gpu::HighPerformance, "a chosen card is kept");
        assert_eq!(picked_gpu(Gpu::Auto, None), Gpu::Auto);
    }

    fn launched(explicit: Option<u32>, own: Option<u32>, global: u32, asked: Option<TunerPick>, stored: Option<TunerPick>, excluded: bool) -> (u32, FpsSource) {
        use FpsSource::*;
        let (fps, source) = fps_layers([(Explicit, explicit), (Own, own), (Profile, None), (Rule, None), (Group, None)], global);
        picked_fps(fps, source, tuner_layer(asked, stored, excluded).fps_cap)
    }

    #[test]
    fn a_kept_pick_fills_in_after_every_user_layer_and_never_for_main_or_full_quality() {
        let stored = Some(TunerPick { fps_cap: Some(20), gpu: Some(Gpu::PowerSaving) });
        let asked = Some(TunerPick { fps_cap: Some(60), gpu: None });
        assert_eq!(launched(None, None, 0, None, stored, false), (20, FpsSource::Tuner));
        assert_eq!(launched(None, None, 30, None, stored, false), (30, FpsSource::Global), "the Balanced preset's global 30 beats the pick");
        assert_eq!(launched(None, Some(45), 0, None, stored, false), (45, FpsSource::Own));
        assert_eq!(launched(Some(50), None, 0, None, stored, false), (50, FpsSource::Explicit));
        assert_eq!(launched(None, Some(0), 0, None, stored, false), (20, FpsSource::Tuner), "an own 0 is Roblox's setting, which is unset");
        assert_eq!(launched(None, None, 0, None, stored, true), (0, FpsSource::Roblox), "MAIN and full-quality accounts get no pick");
        assert_eq!(launched(None, None, 0, asked, stored, false), (60, FpsSource::Tuner), "Find my limit's own step asks first");
        assert_eq!(tuner_layer(asked, stored, true), TunerPick::default());
        assert_eq!(picked_gpu(Gpu::Auto, tuner_layer(None, stored, false).gpu), Gpu::PowerSaving);
        assert_eq!(picked_gpu(Gpu::HighPerformance, tuner_layer(None, stored, false).gpu), Gpu::HighPerformance);
        assert_eq!(picked_gpu(Gpu::Auto, tuner_layer(None, stored, true).gpu), Gpu::Auto);
    }

    #[test]
    fn a_rejoin_of_a_picked_alt_looks_its_game_up_and_resolves_to_the_tuner_again() {
        assert!(wants_universe(false, true, || true), "picks alone, in Auto or Watch, look the game up");
        assert!(!wants_universe(false, false, || true), "with the Tuner off, picks don't");
        assert!(!wants_universe(false, true, || false));
        assert!(wants_universe(true, false, || false), "game rules always do");
        let stored = Some(TunerPick { fps_cap: Some(20), gpu: None });
        assert_eq!(launched(None, None, 0, None, stored, false), (20, FpsSource::Tuner));
    }

    #[tokio::test]
    async fn a_known_places_game_comes_from_the_cache() {
        super::UNIVERSE_OF.lock().unwrap().insert(5, Some(77));
        let api = crate::roblox_api::Client::new(std::sync::Arc::new(|_, _| {}));
        assert_eq!(super::universe_of(&api, 5).await.unwrap(), Some(77));
    }

    #[test]
    fn launch_args_are_plain_words() {
        assert_eq!(launch_args("").unwrap(), Vec::<String>::new());
        assert_eq!(launch_args("  --fps 60\t-x  ").unwrap(), ["--fps", "60", "-x"]);
        assert_eq!(launch_args(r"-path=C:\Games\x %TEMP%").unwrap().len(), 2);
        for bad in ["a\"b", "it's", "a & b", "a|b", "a > b", "a < b", "a^b", "a\nb", "a\rb", "x\u{0}"] {
            assert!(launch_args(bad).is_err(), "{bad:?}");
        }
        assert!(launch_args("ROBLOX-PLAYER:1+launchmode:play").is_err());
        assert!(launch_args("-x roblox-player:1").is_err());
        assert!(launch_args("--not-roblox-player:1").is_ok(), "only a word starting with it");
        assert!(launch_args(&"x ".repeat(33)).is_err(), "33 words");
        assert!(launch_args(&"x".repeat(513)).is_err());
        assert!(launch_args(&"x".repeat(512)).is_ok());
        let e = launch_args("secret&").unwrap_err().to_string();
        assert!(!e.contains("secret") && e.contains('&'), "{e}");
    }
}
