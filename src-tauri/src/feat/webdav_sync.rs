use crate::{
    config::{Config, webdav_sync as store},
    core::{
        CoreManager,
        manager::RunningMode,
        webdav_sync::{
            hash::{body_fingerprint, content_hash, normalize_source},
            merge::{
                MergeResult, matches_tombstone, merge_profiles, merge_tombstones, merge_usage, profile_identity,
                tombstone_beats,
            },
            models::{
                DeferredReason, Meta, PROFILE_KIND, Profile, Tombstone, Wire, apply_support, empty_raw, encode_against,
                has_v1_header, parse_meta, parse_profile,
            },
            transport::WebdavClient,
        },
    },
};
use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

static OP_LOCK: Mutex<()> = Mutex::const_new(());
static CANCEL: LazyLock<parking_lot::Mutex<CancellationToken>> =
    LazyLock::new(|| parking_lot::Mutex::new(CancellationToken::new()));
static DEFERRED: Mutex<Vec<WebdavSyncDeferred>> = Mutex::const_new(Vec::new());

#[derive(Clone, Debug, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WebdavSyncSettings {
    pub url: String,
    pub username: String,
    pub remote_path: String,
    pub password_set: bool,
    pub allow_private_http: bool,
    pub auto_sync: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WebdavSyncSettingsInput {
    pub url: String,
    pub username: String,
    pub remote_path: String,
    pub password: Option<String>,
    pub allow_private_http: bool,
    #[serde(default)]
    pub auto_sync: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WebdavSyncProfile {
    pub uuid: String,
    pub name: String,
    pub profile_type: String,
    pub source: String,
    pub local_uid: Option<String>,
    pub supported: bool,
    pub reason: Option<String>,
    pub has_providers: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WebdavSyncDeferred {
    pub uuid: String,
    pub name: String,
    pub reason: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WebdavSyncInspection {
    pub remote_profiles: Vec<WebdavSyncProfile>,
    pub local_profiles: Vec<WebdavSyncProfile>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WebdavSyncReport {
    pub downloaded: u32,
    pub uploaded: u32,
    pub removed: u32,
    pub deferred: Vec<WebdavSyncDeferred>,
    pub saved_but_not_applied: bool,
    pub message: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WebdavSyncStatus {
    pub busy: bool,
    pub last_read_at: Option<String>,
    pub last_success_at: Option<String>,
    pub last_error: Option<String>,
    pub managed_profiles: u32,
    pub pending_push: bool,
    pub deferred: Vec<WebdavSyncDeferred>,
}

pub async fn get_webdav_sync_settings() -> Result<WebdavSyncSettings> {
    let settings = store::load_settings().await?;
    Ok(WebdavSyncSettings {
        url: settings.url,
        username: settings.username,
        remote_path: settings.remote_path,
        password_set: !settings.password_sealed.is_empty(),
        allow_private_http: settings.allow_private_http,
        auto_sync: settings.auto_sync,
    })
}

pub async fn save_webdav_sync_settings(input: WebdavSyncSettingsInput) -> Result<WebdavSyncSettings> {
    let mut settings = store::load_settings().await?;
    let url = input.url.trim().trim_end_matches('/').to_string();
    let username = input.username.trim().to_string();
    let remote_path = format!("/{}", input.remote_path.trim().trim_matches('/'));
    if !url.is_empty() {
        crate::core::webdav_sync::transport::folder_url(&url, &remote_path, input.allow_private_http)?;
    }
    if settings.url != url
        || settings.username != username
        || settings.remote_path != remote_path
        || settings.endpoint_id.is_empty()
    {
        settings.endpoint_id = store::new_uuid()?;
    }
    settings.url = url;
    settings.username = username;
    settings.remote_path = remote_path;
    settings.allow_private_http = input.allow_private_http;
    settings.auto_sync = input.auto_sync;
    if let Some(password) = input.password {
        settings.password_sealed = if password.is_empty() {
            String::new()
        } else {
            crate::config::encrypt_data(&password)
                .map_err(|_| anyhow::anyhow!("Cannot encrypt the synchronization password"))?
        };
    }
    cancel_webdav_sync().await?;
    let _operation_guard = OP_LOCK.lock().await;
    store::save_settings(&settings).await?;
    DEFERRED.lock().await.clear();
    super::webdav_sync_scheduler::settings_changed();
    get_webdav_sync_settings().await
}

pub async fn get_webdav_sync_status() -> Result<WebdavSyncStatus> {
    let settings = store::load_settings().await?;
    let state = store::load_state(&settings).await?;
    let pending_push = state.has_pending_push();
    Ok(WebdavSyncStatus {
        busy: OP_LOCK.try_lock().is_err(),
        last_read_at: state.last_read_at,
        last_success_at: state.last_success_at,
        last_error: state.last_error,
        managed_profiles: state
            .bindings
            .values()
            .filter(|b| !b.deleted && !b.needs_relink)
            .count()
            .try_into()?,
        pending_push,
        deferred: DEFERRED.lock().await.clone(),
    })
}

pub async fn cancel_webdav_sync() -> Result<()> {
    {
        let mut token = CANCEL.lock();
        token.cancel();
        *token = CancellationToken::new();
    }
    let _drained = OP_LOCK.lock().await;
    Ok(())
}
pub async fn invalidate_webdav_sync_after_restore() -> Result<()> {
    store::invalidate_after_restore().await
}
pub async fn begin_webdav_sync_restore() -> Result<()> {
    store::begin_restore().await
}

fn client(settings: &store::Settings) -> Result<WebdavClient> {
    WebdavClient::new(
        &settings.url,
        &settings.remote_path,
        settings.username.clone(),
        settings.password()?,
        settings.allow_private_http,
    )
}
fn active_token() -> CancellationToken {
    CANCEL.lock().clone()
}
async fn network<T>(token: &CancellationToken, future: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::select! { () = token.cancelled() => anyhow::bail!("sync_cancelled"), result = future => result }
}
fn service_mode() -> bool {
    matches!(*CoreManager::global().get_running_mode(), RunningMode::Service)
}
fn summary(p: &Profile, uid: Option<String>) -> WebdavSyncProfile {
    let reason = apply_support(p, service_mode())
        .err()
        .map(|reason| format!("{reason:?}"));
    WebdavSyncProfile {
        uuid: p.uuid.clone(),
        name: p.name.clone(),
        profile_type: p.profile_type.clone(),
        source: p.source.clone(),
        local_uid: uid,
        supported: reason.is_none(),
        reason,
        has_providers: p.files.iter().any(|file| file.path.starts_with("providers/")),
    }
}
fn defer(report: &mut WebdavSyncReport, p: &Profile, reason: impl ToString) {
    report.deferred.push(WebdavSyncDeferred {
        uuid: p.uuid.clone(),
        name: p.name.clone(),
        reason: reason.to_string(),
    });
}

struct Remote {
    profiles: Vec<Wire<Profile>>,
    meta: Wire<Meta>,
    etags: BTreeMap<String, String>,
    unreadable: Vec<WebdavSyncDeferred>,
    meta_found: bool,
    known_uuids: BTreeSet<String>,
}

fn conflicting_identities(remote: &[Wire<Profile>], state: &store::SyncState) -> BTreeSet<String> {
    let mut by_uuid = BTreeMap::new();
    let mut conflicts = BTreeSet::new();
    let remote = remote.iter().map(|wire| (wire.value.uuid.as_str(), &wire.value));
    let local = state
        .bindings
        .values()
        .map(|binding| (binding.sync_uuid.as_str(), &binding.profile));
    for (uuid, profile) in remote.chain(local) {
        let identity = profile_identity(profile);
        if let Some(previous) = by_uuid.insert(uuid, identity.clone())
            && previous != identity
        {
            conflicts.insert(previous);
            conflicts.insert(identity);
        }
    }
    conflicts
}

fn select_remote(
    remote: &mut Remote,
    uuids: &[String],
    state: &store::SyncState,
    service_mode: bool,
) -> BTreeSet<String> {
    let mut identities = BTreeSet::new();
    let conflicts = conflicting_identities(&remote.profiles, state);
    remote.unreadable.retain(|profile| uuids.contains(&profile.uuid));
    for uuid in uuids {
        if let Some(wire) = remote.profiles.iter().find(|wire| wire.value.uuid == *uuid) {
            let identity = profile_identity(&wire.value);
            let reason = if conflicts.contains(&identity) {
                Some("RemoteIdentityConflict".into())
            } else {
                apply_support(&wire.value, service_mode)
                    .err()
                    .map(|reason| format!("{reason:?}"))
            };
            if let Some(reason) = reason {
                remote.unreadable.push(WebdavSyncDeferred {
                    uuid: uuid.clone(),
                    name: wire.value.name.clone(),
                    reason,
                });
            } else {
                identities.insert(identity);
            }
        } else if !remote.unreadable.iter().any(|profile| profile.uuid == *uuid) {
            remote.unreadable.push(WebdavSyncDeferred {
                uuid: uuid.clone(),
                name: uuid.clone(),
                reason: "MissingRemoteProfile".into(),
            });
        }
    }
    remote
        .profiles
        .retain(|wire| identities.contains(&profile_identity(&wire.value)));
    identities
}

fn remote_profile_id(name: &str) -> Result<&str> {
    name.strip_suffix(".json")
        .filter(|uuid| store::validate_id(uuid).is_ok())
        .context("InvalidProfileFilename")
}

fn parse_remote_profile(body: &[u8], uuid: &str) -> Result<Wire<Profile>> {
    let wire = parse_profile(body).context("UnreadableRemoteProfile")?;
    ensure!(wire.value.uuid == uuid, "UnreadableRemoteProfile");
    Ok(wire)
}

fn cached_profile_matches(wire: &Wire<Profile>, uuid: &str) -> bool {
    wire.value.uuid == uuid && has_v1_header(&wire.raw, PROFILE_KIND)
}

fn normalize_cache_etag(etag: &str) -> Option<&str> {
    let value = etag.trim();
    let value = value
        .strip_prefix("W/")
        .or_else(|| value.strip_prefix("w/"))
        .map_or(value, str::trim);
    if value == "*" {
        return None;
    }
    let opaque = if let Some(quoted) = value.strip_prefix('"') {
        quoted.strip_suffix('"')?
    } else {
        value
    };
    (!opaque.is_empty() && !opaque.bytes().any(|byte| byte == b'"' || byte <= 0x20 || byte == 0x7f)).then_some(opaque)
}

fn matching_get_etag<'a>(listed: Option<&str>, cached: Option<&'a str>) -> Option<&'a str> {
    let cached = cached?;
    (normalize_cache_etag(listed?)? == normalize_cache_etag(cached)?).then_some(cached)
}

fn tombstone_conflicts(tombstone: &Tombstone, profile: &Profile) -> bool {
    if tombstone.uuid != profile.uuid {
        return false;
    }
    let source = normalize_source(&tombstone.source);
    match tombstone.profile_type.as_str() {
        "" | "Url" | "External" if !source.is_empty() => profile_identity(profile) != format!("src:{source}"),
        "File" => profile_identity(profile) != format!("id:{}", profile.uuid),
        _ => false,
    }
}

fn merged_deletion(
    profile: &Profile,
    selected: Option<&BTreeSet<String>>,
    merged: &MergeResult,
    remote: &[Wire<Profile>],
    service_mode: bool,
) -> std::result::Result<bool, DeferredReason> {
    let identity = profile_identity(profile);
    if selected.is_some_and(|identities| !identities.contains(&identity))
        || merged.profiles.iter().any(|kept| profile_identity(kept) == identity)
    {
        return Ok(false);
    }
    let representative = merged.aliases.get(&profile.uuid);
    let aliases = remote.iter().filter(|wire| {
        profile_identity(&wire.value) == identity
            && representative.is_some_and(|id| merged.aliases.get(&wire.value.uuid) == Some(id))
    });
    let mut deferred = None;
    for t in &merged.tombstones {
        if !tombstone_beats(t, profile) || !aliases.clone().all(|wire| tombstone_beats(t, &wire.value)) {
            continue;
        }
        if matches_tombstone(t, profile) {
            return Ok(true);
        }
        for wire in aliases.clone().filter(|wire| matches_tombstone(t, &wire.value)) {
            match apply_support(&wire.value, service_mode) {
                Ok(()) => return Ok(true),
                Err(reason) => deferred = Some(reason),
            }
        }
    }
    deferred.map_or(Ok(false), Err)
}

fn runtime_needs_apply(current: Option<&str>, saved: &str, pending: bool, changed: bool) -> bool {
    current == Some(saved) && (pending || changed)
}

async fn download(settings: &store::Settings, client: &WebdavClient, token: &CancellationToken) -> Result<Remote> {
    let snapshot = network(token, client.read_snapshot()).await?;
    store::ensure_scope(settings).await?;
    let cached = store::load_state(settings).await?;
    let mut remote = Remote {
        profiles: vec![],
        meta_found: snapshot.meta.is_some(),
        meta: match snapshot.meta {
            Some(meta) => parse_meta(&meta.body)?,
            None => Wire {
                value: Meta::default(),
                raw: empty_raw(),
            },
        },
        etags: BTreeMap::new(),
        unreadable: vec![],
        known_uuids: cached.published_uuids.clone(),
    };
    for entry in snapshot
        .entries
        .into_iter()
        .filter(|entry| !entry.collection && entry.name.ends_with(".json"))
    {
        let name = format!("profiles/{}", entry.name);
        let expected_uuid = match remote_profile_id(&entry.name) {
            Ok(uuid) => uuid,
            Err(error) => {
                remote.unreadable.push(WebdavSyncDeferred {
                    uuid: entry.name,
                    name: String::new(),
                    reason: error.to_string(),
                });
                continue;
            }
        };
        remote.known_uuids.insert(expected_uuid.into());
        if let Some(etag) = matching_get_etag(
            entry.etag.as_deref(),
            cached.remote_etags.get(&name).map(String::as_str),
        ) && let Some(wire) = cached.remote_profiles.get(&name)
            && cached_profile_matches(wire, expected_uuid)
        {
            remote.profiles.push(wire.clone());
            remote.etags.insert(name, etag.to_owned());
            continue;
        }
        let Some(got) = network(token, client.get(&name)).await? else {
            continue;
        };
        match parse_remote_profile(&got.body, expected_uuid) {
            Ok(wire) => {
                if let Some(etag) = got.etag {
                    remote.etags.insert(name, etag);
                }
                remote.profiles.push(wire);
            }
            Err(error) => remote.unreadable.push(WebdavSyncDeferred {
                uuid: expected_uuid.into(),
                name: String::new(),
                reason: error.to_string(),
            }),
        }
    }
    store::update_state(settings, |state| {
        state.remote_profiles = remote
            .profiles
            .iter()
            .map(|wire| (format!("profiles/{}.json", wire.value.uuid), wire.clone()))
            .collect();
        state.remote_etags = remote.etags.clone();
        state
            .published_uuids
            .extend(remote.profiles.iter().map(|wire| wire.value.uuid.clone()));
        state.last_read_at = Some(store::now_ms().to_string());
        state.rebase_required = false;
        Ok(())
    })
    .await?;
    Ok(remote)
}

pub async fn inspect_webdav_sync() -> Result<WebdavSyncInspection> {
    let _operation = OP_LOCK.lock().await;
    ensure!(
        !super::webdav_sync_scheduler::is_paused(),
        "Synchronization is paused during restore or shutdown"
    );
    let token = active_token();
    let settings = store::load_settings().await?;
    let remote = download(&settings, &client(&settings)?, &token).await?;
    let state = store::load_state(&settings).await?;
    let mut local_profiles = vec![];
    let profiles = Config::profiles().await.data_arc();
    for item in profiles
        .items
        .iter()
        .flatten()
        .filter(|item| matches!(item.itype.as_deref(), Some("local" | "remote")))
    {
        let Some(uid) = item.uid.as_deref() else { continue };
        let binding = state.bindings.get(uid).filter(|binding| !binding.deleted);
        match store::export_item(item, binding).await {
            Ok(mut profile) => {
                if binding.is_none_or(|binding| binding.needs_relink) {
                    profile.uuid.clear();
                }
                local_profiles.push(summary(&profile, Some(uid.into())));
            }
            Err(error) => local_profiles.push(WebdavSyncProfile {
                uuid: String::new(),
                name: item.name.as_deref().unwrap_or(uid).into(),
                profile_type: item.itype.as_deref().unwrap_or_default().into(),
                source: item.url.as_deref().unwrap_or_default().into(),
                local_uid: Some(uid.into()),
                supported: false,
                reason: Some(error.to_string()),
                has_providers: false,
            }),
        }
    }
    let remote_profiles = remote
        .profiles
        .iter()
        .map(|wire| {
            let identity = profile_identity(&wire.value);
            summary(
                &wire.value,
                state
                    .bindings
                    .values()
                    .find(|binding| {
                        !binding.deleted && !binding.needs_relink && profile_identity(&binding.profile) == identity
                    })
                    .map(|binding| binding.uid.clone()),
            )
        })
        .chain(remote.unreadable.iter().map(|profile| WebdavSyncProfile {
            uuid: profile.uuid.clone(),
            name: if profile.name.is_empty() {
                profile.uuid.clone()
            } else {
                profile.name.clone()
            },
            profile_type: String::new(),
            source: String::new(),
            local_uid: None,
            supported: false,
            reason: Some(profile.reason.clone()),
            has_providers: false,
        }))
        .collect();
    Ok(WebdavSyncInspection {
        remote_profiles,
        local_profiles,
    })
}

pub async fn pull_webdav_sync(uuids: Vec<String>) -> Result<WebdavSyncReport> {
    Box::pin(run(Operation::Pull(uuids))).await
}
pub async fn push_webdav_sync(uids: Vec<String>) -> Result<WebdavSyncReport> {
    Box::pin(run(Operation::Push(uids))).await
}
pub async fn sync_webdav_sync() -> Result<WebdavSyncReport> {
    Box::pin(run(Operation::Sync)).await
}
enum Operation {
    Pull(Vec<String>),
    Push(Vec<String>),
    Sync,
}

async fn run(operation: Operation) -> Result<WebdavSyncReport> {
    let _operation_guard = OP_LOCK.lock().await;
    ensure!(
        !super::webdav_sync_scheduler::is_paused(),
        "Synchronization is paused during restore or shutdown"
    );
    let settings = store::load_settings().await?;
    let token = active_token();
    let result = Box::pin(execute(&settings, &token, operation)).await;
    match &result {
        Ok(report) => {
            *DEFERRED.lock().await = report.deferred.clone();
            store::update_state(&settings, |state| {
                state.last_error = (report.saved_but_not_applied || state.runtime_pending)
                    .then(|| "Configuration was saved; the running core still needs an apply attempt".into());
                state.last_success_at = Some(store::now_ms().to_string());
                Ok(())
            })
            .await?;
        }
        Err(error) => {
            let detail = error.to_string();
            let _ = store::update_state(&settings, |state| {
                state.last_error = Some(detail);
                Ok(())
            })
            .await;
        }
    }
    result
}

async fn execute(
    settings: &store::Settings,
    token: &CancellationToken,
    operation: Operation,
) -> Result<WebdavSyncReport> {
    store::recover(settings).await?;
    let client = client(settings)?;
    let mut remote = download(settings, &client, token).await?;
    let service_mode = service_mode();
    let selected = match &operation {
        Operation::Pull(uuids) if !uuids.is_empty() => {
            let state = store::load_state(settings).await?;
            Some(select_remote(&mut remote, uuids, &state, service_mode))
        }
        _ => None,
    };
    let enroll = if let Operation::Push(uids) = &operation {
        uids.as_slice()
    } else {
        &[]
    };
    let mut local = store::snapshot(settings, enroll, selected.as_ref(), service_mode).await?;
    let remote_profiles: Vec<_> = remote.profiles.iter().map(|wire| wire.value.clone()).collect();
    if selected.is_some() {
        let belongs_to_scope = |tombstone: &Tombstone| {
            !local
                .profiles
                .iter()
                .chain(&remote_profiles)
                .any(|profile| tombstone_conflicts(tombstone, profile))
        };
        local.tombstones.retain(belongs_to_scope);
        remote.meta.value.tombstones.retain(belongs_to_scope);
    }
    let merged = merge_profiles(
        &local.profiles,
        &remote_profiles,
        &local.usage,
        &remote.meta.value.profile_usage,
        &local.tombstones,
        &remote.meta.value.tombstones,
        store::now_ms(),
    )?;
    let report = WebdavSyncReport {
        deferred: remote.unreadable.clone(),
        ..Default::default()
    };
    let raw_by_uuid: BTreeMap<_, _> = remote
        .profiles
        .iter()
        .map(|wire| (wire.value.uuid.clone(), wire.raw.clone()))
        .collect();
    let mut round = SyncRound {
        settings,
        token,
        client,
        remote,
        local,
        merged,
        report,
        raw_by_uuid,
        selected,
    };
    if !matches!(operation, Operation::Pull(_)) {
        round.publish().await?;
    }
    if !matches!(operation, Operation::Push(_)) {
        round.apply_profiles(&operation).await?;
        round.apply_deletions().await?;
    }
    let mut report = round.report;
    report
        .deferred
        .sort_by(|a, b| (&a.uuid, &a.reason).cmp(&(&b.uuid, &b.reason)));
    report
        .deferred
        .dedup_by(|a, b| a.uuid == b.uuid && a.reason == b.reason);
    report.message = format!(
        "{} saved, {} published, {} removed, {} deferred",
        report.downloaded,
        report.uploaded,
        report.removed,
        report.deferred.len()
    );
    Ok(report)
}

struct SyncRound<'a> {
    settings: &'a store::Settings,
    token: &'a CancellationToken,
    client: WebdavClient,
    remote: Remote,
    local: store::ExportSnapshot,
    merged: MergeResult,
    report: WebdavSyncReport,
    raw_by_uuid: BTreeMap<String, serde_json::Value>,
    selected: Option<BTreeSet<String>>,
}

impl SyncRound<'_> {
    async fn publish(&mut self) -> Result<()> {
        let settings = self.settings;
        let token = self.token;
        let (client, remote, merged, report, raw_by_uuid) = (
            &self.client,
            &self.remote,
            &mut self.merged,
            &mut self.report,
            &mut self.raw_by_uuid,
        );
        ensure!(!token.is_cancelled(), "sync_cancelled");
        network(token, client.ensure_write_collections()).await?;
        let probe = format!(
            "_cas-{}-{}.json",
            store::client_id().await?,
            crate::utils::help::get_uid("p")
        );
        let writer = network(token, client.verify_conditions(&probe)).await?;
        for desired in &mut merged.profiles {
            if remote.unreadable.iter().any(|bad| bad.uuid == desired.uuid) {
                continue;
            }
            if let Err(reason) = apply_support(desired, service_mode()) {
                defer(report, desired, format!("{reason:?}"));
                continue;
            }
            let name = format!("profiles/{}.json", desired.uuid);
            let baseline = remote.profiles.iter().find(|wire| wire.value.uuid == desired.uuid);
            if baseline.is_some_and(|wire| body_fingerprint(&wire.value) == body_fingerprint(desired)) {
                continue;
            }
            store::ensure_scope(settings).await?;
            let desired_snapshot = desired.clone();
            let local_raw = store::raw_profile(&desired.uuid).await?;
            let published = network(
                token,
                writer.update(&name, !remote.known_uuids.contains(&desired.uuid), |latest| {
                    let fresh = latest.map(|object| parse_profile(&object.body)).transpose()?;
                    let winner = if let Some(fresh) = &fresh {
                        ensure!(
                            crate::core::webdav_sync::merge::profile_identity(&fresh.value)
                                == crate::core::webdav_sync::merge::profile_identity(&desired_snapshot),
                            "remote_identity_changed"
                        );
                        merge_profiles(
                            std::slice::from_ref(&desired_snapshot),
                            std::slice::from_ref(&fresh.value),
                            &[],
                            &[],
                            &[],
                            &[],
                            store::now_ms(),
                        )?
                        .profiles
                        .into_iter()
                        .next()
                        .context("profile_deleted")?
                    } else {
                        desired_snapshot.clone()
                    };
                    encode_against(&winner, fresh.as_ref().map_or(&local_raw, |wire| &wire.raw))
                }),
            )
            .await?;
            let published_wire = parse_profile(&published.body)?;
            raw_by_uuid.insert(published_wire.value.uuid.clone(), published_wire.raw);
            *desired = published_wire.value;
            store::update_state(settings, |state| {
                state.published_uuids.insert(desired.uuid.clone());
                Ok(())
            })
            .await?;
            report.uploaded += 1;
        }
        let mut meta = remote.meta.value.clone();
        meta.updated_at = store::now_ms();
        meta.profile_usage = merge_usage(&remote.meta.value.profile_usage, &merged.usage);
        meta.tombstones = merge_tombstones(
            remote.meta.value.tombstones.iter().chain(&merged.tombstones).cloned(),
            store::now_ms(),
        );
        let meta_changed = meta.profile_usage != remote.meta.value.profile_usage
            || meta.tombstones != remote.meta.value.tombstones
            || report.uploaded > 0;
        if meta_changed {
            let intended = meta.clone();
            let published = network(
                token,
                writer.update("_sync.json", !remote.meta_found, |latest| {
                    let fresh = latest.map(|object| parse_meta(&object.body)).transpose()?;
                    let mut merged = intended.clone();
                    if let Some(fresh) = &fresh {
                        merged.profile_usage = merge_usage(&intended.profile_usage, &fresh.value.profile_usage);
                        merged.tombstones = merge_tombstones(
                            intended.tombstones.iter().chain(&fresh.value.tombstones).cloned(),
                            store::now_ms(),
                        );
                    }
                    encode_against(&merged, fresh.as_ref().map_or(&remote.meta.raw, |wire| &wire.raw))
                }),
            )
            .await?;
            meta = parse_meta(&published.body)?.value;
        }
        merged.tombstones = meta.tombstones.clone();
        merged.usage = meta.profile_usage.clone();
        merged.profiles.retain(|profile| {
            !meta
                .tombstones
                .iter()
                .any(|tombstone| matches_tombstone(tombstone, profile) && tombstone_beats(tombstone, profile))
        });
        for wire in &remote.profiles {
            let p = &wire.value;
            if apply_support(p, service_mode()).is_err() {
                continue;
            }
            if !meta
                .tombstones
                .iter()
                .any(|t| matches_tombstone(t, p) && tombstone_beats(t, p))
            {
                continue;
            }
            if merged.profiles.iter().any(|kept| {
                crate::core::webdav_sync::merge::profile_identity(kept)
                    == crate::core::webdav_sync::merge::profile_identity(p)
            }) {
                continue;
            }
            let name = format!("profiles/{}.json", p.uuid);
            let Some(fresh) = network(token, client.get(&name)).await? else {
                continue;
            };
            let current = parse_profile(&fresh.body)?;
            ensure!(
                crate::core::webdav_sync::merge::profile_identity(&current.value)
                    == crate::core::webdav_sync::merge::profile_identity(p),
                "remote_identity_changed"
            );
            if apply_support(&current.value, service_mode()).is_err() {
                continue;
            }
            if meta
                .tombstones
                .iter()
                .any(|t| matches_tombstone(t, &current.value) && tombstone_beats(t, &current.value))
            {
                network(
                    token,
                    writer.delete(&name, fresh.etag.as_deref().context("untrusted_etag")?),
                )
                .await?;
                report.removed += 1;
            }
        }
        self.acknowledge_published(&meta).await
    }

    async fn acknowledge_published(&self, meta: &Meta) -> Result<()> {
        let (settings, local, merged, report) = (self.settings, &self.local, &self.merged, &self.report);
        store::update_state(settings, |state| {
            for binding in state.bindings.values_mut().filter(|binding| !binding.needs_relink) {
                if let Some(observed) = merged.profiles.iter().find(|p| {
                    crate::core::webdav_sync::merge::profile_identity(p)
                        == crate::core::webdav_sync::merge::profile_identity(&binding.profile)
                }) {
                    binding.observed_revision = binding.observed_revision.max(observed.sync_rev);
                }
                if let Some(snapshot) = local.profiles.iter().find(|p| {
                    crate::core::webdav_sync::merge::profile_identity(p)
                        == crate::core::webdav_sync::merge::profile_identity(&binding.profile)
                }) && content_hash(snapshot) == content_hash(&binding.profile)
                    && local.revisions.get(&binding.uid) == Some(&binding.local_revision)
                    && !report.deferred.iter().any(|d| d.uuid == snapshot.uuid)
                {
                    binding.dirty = false;
                }
                if binding.deleted
                    && local.revisions.get(&binding.uid) == Some(&binding.local_revision)
                    && meta
                        .tombstones
                        .iter()
                        .any(|t| matches_tombstone(t, &binding.profile) && tombstone_beats(t, &binding.profile))
                {
                    binding.dirty = false;
                }
            }
            state.tombstones = merge_tombstones(
                meta.tombstones.iter().cloned().chain(
                    state
                        .tombstones
                        .iter()
                        .filter(|t| !local.tombstones.contains(t))
                        .cloned(),
                ),
                store::now_ms(),
            );
            Ok(())
        })
        .await
    }

    async fn apply_profiles(&mut self, operation: &Operation) -> Result<()> {
        let (settings, token, local, merged, report, raw_by_uuid) = (
            self.settings,
            self.token,
            &self.local,
            &self.merged,
            &mut self.report,
            &self.raw_by_uuid,
        );
        let runtime_pending = store::load_state(settings).await?.runtime_pending;
        let mut apply_current = self.selected.is_none() && runtime_pending;
        for p in &merged.profiles {
            if let Err(reason) = apply_support(p, service_mode()) {
                defer(report, p, format!("{reason:?}"));
                continue;
            }
            ensure!(!token.is_cancelled(), "sync_cancelled");
            store::ensure_scope(settings).await?;
            let raw = raw_by_uuid.get(&p.uuid).cloned().unwrap_or_else(empty_raw);
            let wire = Wire { value: p.clone(), raw };
            match store::apply_remote(
                settings,
                &wire,
                merged.usage.iter().find(|usage| usage.uuid == p.uuid),
                &local.signatures,
                matches!(operation, Operation::Pull(_)),
            )
            .await
            {
                Ok((uid, changed)) => {
                    if changed {
                        report.downloaded += 1;
                    }
                    if !apply_current {
                        let profiles = Config::profiles().await.data_arc();
                        apply_current =
                            runtime_needs_apply(profiles.current.as_deref(), &uid, runtime_pending, changed);
                    }
                    crate::core::handle::Handle::notify_profile_changed(&uid);
                }
                Err(error) => defer(report, p, error),
            }
        }
        if apply_current {
            let mut applied = false;
            match CoreManager::global().update_config_forced().await {
                Ok(outcome) if outcome.is_valid() => {
                    crate::core::handle::Handle::refresh_clash();
                    applied = true;
                }
                _ => report.saved_but_not_applied = true,
            }
            store::update_state(settings, |state| {
                state.runtime_pending = !applied;
                Ok(())
            })
            .await?;
        }
        if self.selected.is_none() || report.downloaded > 0 {
            let _ = crate::core::timer::Timer::global().refresh().await;
        }
        Ok(())
    }

    async fn apply_deletions(&mut self) -> Result<()> {
        let (settings, local, merged, report) = (self.settings, &self.local, &self.merged, &mut self.report);
        let state = store::load_state(settings).await?;
        let service_mode = service_mode();
        for binding in state
            .bindings
            .values()
            .filter(|binding| !binding.deleted && !binding.needs_relink)
        {
            match merged_deletion(
                &binding.profile,
                self.selected.as_ref(),
                merged,
                &self.remote.profiles,
                service_mode,
            ) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(reason) => {
                    defer(report, &binding.profile, format!("{reason:?}"));
                    continue;
                }
            }
            let identity = profile_identity(&binding.profile);
            if let Err(error) = state.active_binding_for_identity(&identity) {
                defer(report, &binding.profile, error);
                continue;
            }
            let Some(revision) = local.revisions.get(&binding.uid).copied() else {
                defer(
                    report,
                    &binding.profile,
                    "The local profile was linked after synchronization started",
                );
                continue;
            };
            ensure!(!self.token.is_cancelled(), "sync_cancelled");
            store::ensure_scope(settings).await?;
            match Box::pin(store::with_remote_origin(
                binding.uid.clone(),
                revision,
                Box::pin(crate::cmd::delete_profile(binding.uid.clone())),
            ))
            .await
            {
                Ok(()) => {
                    store::update_state(settings, |state| {
                        state.bindings.remove(&binding.uid);
                        Ok(())
                    })
                    .await?;
                    report.removed += 1;
                }
                Err(error) => defer(report, &binding.profile, error),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::webdav_sync::models::{ProfileFile, Usage};

    fn profile(uuid: &str, source: &str) -> Wire<Profile> {
        let raw = serde_json::json!({
            "kind": PROFILE_KIND,
            "version": 1,
            "uuid": uuid,
            "name": uuid,
            "type": "Url",
            "source": source,
            "files": [ProfileFile::from_bytes("config.yaml".into(), b"{}", None)]
        });
        Wire {
            value: serde_json::from_value(raw.clone()).unwrap(),
            raw,
        }
    }

    fn remote(profiles: Vec<Wire<Profile>>) -> Remote {
        Remote {
            profiles,
            meta: Wire {
                value: Meta::default(),
                raw: empty_raw(),
            },
            etags: BTreeMap::new(),
            unreadable: vec![],
            meta_found: true,
            known_uuids: BTreeSet::new(),
        }
    }

    #[test]
    fn selective_pull_keeps_only_present_readable_identities_and_their_aliases() {
        let selected = profile("remote-a", "https://example.test/sub");
        let alias = profile("remote-alias", "https://example.test/sub/");
        let unrelated = profile("remote-b", "https://example.test/other");
        let mut remote = remote(vec![selected, alias, unrelated]);
        remote.unreadable.push(WebdavSyncDeferred {
            uuid: "unreadable".into(),
            name: String::new(),
            reason: parse_remote_profile(b"{}", "unreadable").unwrap_err().to_string(),
        });
        remote.known_uuids.insert("gone".into());
        let identities = select_remote(
            &mut remote,
            &["remote-alias".into(), "gone".into(), "unreadable".into()],
            &store::SyncState::default(),
            false,
        );
        assert_eq!(identities, BTreeSet::from(["src:https://example.test/sub".into()]));
        assert_eq!(
            remote
                .profiles
                .iter()
                .map(|wire| wire.value.uuid.as_str())
                .collect::<Vec<_>>(),
            ["remote-a", "remote-alias"]
        );
        assert_eq!(remote.unreadable[0].reason, "UnreadableRemoteProfile");
        assert_eq!(remote.unreadable[1].uuid, "gone");
        assert_eq!(remote.unreadable[1].reason, "MissingRemoteProfile");
        let wrong_source = Tombstone {
            uuid: "remote-a".into(),
            source: "https://example.test/other".into(),
            profile_type: "Url".into(),
            ..Tombstone::default()
        };
        assert!(tombstone_conflicts(&wrong_source, &remote.profiles[0].value));
    }

    #[test]
    fn selective_pull_excludes_conflicts_with_unselected_remote_or_local_aliases() {
        let mut state = store::SyncState::default();
        for (uid, uuid, source) in [
            ("local-a", "a", "https://example.test/x"),
            ("local-b", "b", "https://example.test/y"),
            ("local-d", "d", "https://example.test/q"),
        ] {
            let profile = profile(uuid, source).value;
            state.bindings.insert(
                uid.into(),
                store::Binding {
                    uid: uid.into(),
                    sync_uuid: profile.uuid.clone(),
                    usage: Usage::from(&profile),
                    profile,
                    dirty: false,
                    deleted: false,
                    applied_fingerprint: None,
                    local_revision: 0,
                    needs_relink: false,
                    observed_revision: 0,
                },
            );
        }
        let mut remote = remote(vec![
            profile("a", "https://example.test/y"),
            profile("c", "https://example.test/y"),
            profile("d", "https://example.test/r"),
            profile("f", "https://example.test/q"),
            profile("safe", "https://example.test/safe"),
        ]);
        let selected = select_remote(&mut remote, &["c".into(), "f".into(), "safe".into()], &state, false);
        assert_eq!(selected, BTreeSet::from(["src:https://example.test/safe".into()]));
        assert_eq!(remote.profiles.len(), 1);
        assert_eq!(remote.profiles[0].value.uuid, "safe");
        assert_eq!(
            remote
                .unreadable
                .iter()
                .map(|entry| (entry.uuid.as_str(), entry.reason.as_str()))
                .collect::<Vec<_>>(),
            [("c", "RemoteIdentityConflict"), ("f", "RemoteIdentityConflict")]
        );
    }

    #[test]
    fn remote_entry_uses_one_suffix_and_does_not_reuse_a_legacy_unmarked_cache() {
        assert_eq!(remote_profile_id("remote-a.json").unwrap(), "remote-a");
        assert_eq!(
            remote_profile_id("remote-a.json.json").unwrap_err().to_string(),
            "InvalidProfileFilename"
        );
        let mut cached = profile("remote-a", "https://example.test/sub");
        let body = serde_json::to_vec(&cached.raw).unwrap();
        assert_eq!(
            parse_remote_profile(&body, "remote-b").unwrap_err().to_string(),
            "UnreadableRemoteProfile"
        );
        assert!(cached_profile_matches(&cached, "remote-a"));
        assert!(!cached_profile_matches(&cached, "remote-b"));
        cached.raw.as_object_mut().unwrap().remove("version");
        assert!(!cached_profile_matches(&cached, "remote-a"));
    }

    #[test]
    fn read_cache_matches_dav_etag_wrappers_and_keeps_the_original_get_header() {
        let quoted = r#""Aa:1&amp;""#;
        assert_eq!(matching_get_etag(Some("Aa:1&amp;"), Some(quoted)), Some(quoted));
        assert_eq!(matching_get_etag(Some(r#"w/"Aa:1&amp;""#), Some(quoted)), Some(quoted));
        let weak = r#"W/"Aa:1&amp;""#;
        assert_eq!(matching_get_etag(Some("Aa:1&amp;"), Some(weak)), Some(weak));
        for invalid in [
            "",
            "W/",
            r#""""#,
            r#""Aa"#,
            r#"Aa""#,
            r#""Aa","Aa""#,
            "A a",
            "A\na",
            "*",
        ] {
            assert_eq!(matching_get_etag(Some(invalid), Some(invalid)), None);
        }
        for changed in [None, Some("aa:1&amp;"), Some("Aa:1&")] {
            assert_eq!(matching_get_etag(changed, Some(quoted)), None);
        }
        assert_eq!(matching_get_etag(Some("Aa:1&amp;"), None), None);
    }

    #[test]
    fn uuid_only_tombstone_on_one_alias_deletes_the_matching_local_identity() {
        let local = profile("local", "https://example.test/sub").value;
        let unrelated = profile("remote-alias", "https://example.test/other").value;
        let representative = profile("representative", "https://example.test/sub");
        let alias = profile("remote-alias", "https://example.test/sub");
        let merged = merge_profiles(
            std::slice::from_ref(&local),
            &[representative.value.clone(), alias.value.clone()],
            &[],
            &[],
            &[],
            &[Tombstone {
                uuid: alias.value.uuid.clone(),
                deleted_at: 100,
                rev: 1,
                ..Tombstone::default()
            }],
            100,
        )
        .unwrap();
        let mut remote = [representative, alias];
        let selected = BTreeSet::from([profile_identity(&local)]);
        assert_eq!(
            merged_deletion(&local, Some(&selected), &merged, &remote, false),
            Ok(true)
        );
        assert_eq!(
            merged_deletion(&unrelated, Some(&selected), &merged, &remote, false),
            Ok(false)
        );
        remote[1].value.age_secret_key = Some("unavailable".into());
        assert_eq!(
            merged_deletion(&local, Some(&selected), &merged, &remote, false),
            Err(DeferredReason::AgeDecryptionUnavailable)
        );
    }

    #[test]
    fn selective_pull_retries_pending_runtime_only_after_saving_the_current_profile() {
        assert!(runtime_needs_apply(Some("current"), "current", true, false));
        assert!(!runtime_needs_apply(Some("current"), "other", true, false));
        assert!(!runtime_needs_apply(Some("current"), "current", false, false));
        assert!(runtime_needs_apply(Some("current"), "current", false, true));
    }
}
