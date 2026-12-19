use super::{
    Config, IProfiles, PrfExtra, PrfItem, PrfOption,
    prfitem::{build_merge_profile, build_script_profile, from_groups, from_proxies, from_rules},
    profiles::save_profiles,
};
use crate::{
    core::webdav_sync::{
        hash::{body_fingerprint, content_hash, sha256},
        merge::{plan_identity_change, profile_identity},
        models::{
            Profile, ProfileFile, Tombstone, Usage, Wire, decode_assets, decode_file_content, encode_against,
            parse_profile,
        },
    },
    utils::{dirs, help},
};
use anyhow::{Context as _, Result, ensure};
use base64::{Engine as _, prelude::BASE64_STANDARD};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};
use tokio::{fs, sync::Mutex};

static STATE_LOCK: Mutex<()> = Mutex::const_new(());
tokio::task_local! { static REMOTE_ORIGIN: (String, u64); }

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub url: String,
    pub username: String,
    pub remote_path: String,
    pub password_sealed: String,
    pub endpoint_id: String,
    pub allow_private_http: bool,
    pub auto_sync: bool,
}

impl Settings {
    pub fn scope_key(&self) -> String {
        sha256(format!("{}\0{}\0{}", self.endpoint_id, self.username, self.remote_path))
    }
    pub fn password(&self) -> Result<String> {
        if self.password_sealed.is_empty() {
            return Ok(String::new());
        }
        super::decrypt_data(&self.password_sealed)
            .map_err(|_| anyhow::anyhow!("Cannot decrypt the synchronization password; enter it again"))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Binding {
    pub uid: String,
    pub sync_uuid: String,
    pub profile: Profile,
    pub usage: Usage,
    pub dirty: bool,
    #[serde(default)]
    pub deleted: bool,
    pub applied_fingerprint: Option<String>,
    #[serde(default)]
    pub local_revision: u64,
    #[serde(default)]
    pub needs_relink: bool,
    #[serde(default)]
    pub observed_revision: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SyncState {
    pub scope_key: String,
    pub revision: u64,
    pub bindings: BTreeMap<String, Binding>,
    pub remote_profiles: BTreeMap<String, Wire<Profile>>,
    pub remote_etags: BTreeMap<String, String>,
    pub tombstones: Vec<Tombstone>,
    pub last_read_at: Option<String>,
    pub last_success_at: Option<String>,
    pub last_error: Option<String>,
    pub rebase_required: bool,
    pub runtime_pending: bool,
    pub published_uuids: BTreeSet<String>,
    pub restore_epoch: String,
}

impl SyncState {
    pub fn has_pending_push(&self) -> bool {
        self.bindings
            .values()
            .any(|binding| !binding.needs_relink && binding.dirty)
    }

    pub fn active_binding_for_identity(&self, identity: &str) -> Result<Option<&Binding>> {
        let mut candidates = self.bindings.values().filter(|binding| {
            !binding.deleted && !binding.needs_relink && profile_identity(&binding.profile) == identity
        });
        let first = candidates.next();
        ensure!(candidates.next().is_none(), "AmbiguousLocalBinding");
        Ok(first)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct PortableBinding {
    pub uid: String,
    pub sync_uuid: String,
}

pub fn storage_root() -> Result<PathBuf> {
    Ok(dirs::app_home_dir()?.join("webdav-sync"))
}
pub fn asset_root() -> Result<PathBuf> {
    Ok(dirs::app_profiles_dir()?.join("webdav-sync"))
}
pub fn asset_dir(uuid: &str) -> Result<PathBuf> {
    validate_id(uuid)?;
    Ok(asset_root()?.join(uuid))
}
fn state_path(settings: &Settings) -> Result<PathBuf> {
    Ok(storage_root()?
        .join("scopes")
        .join(settings.scope_key())
        .join("state.json"))
}
fn journal_path(settings: &Settings) -> Result<PathBuf> {
    Ok(state_path(settings)?.with_file_name("commit.json"))
}

pub fn validate_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "invalid_sync_id"
    );
    Ok(())
}

pub fn new_uuid() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("random_identity_failed"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let h: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    ))
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub async fn load_settings() -> Result<Settings> {
    let path = storage_root()?.join("settings.json");
    match fs::read(&path).await {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).context("Cannot read synchronization settings")?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Settings {
            remote_path: "/clash-meta".into(),
            ..Settings::default()
        }),
        Err(err) => Err(err.into()),
    }
}

pub async fn save_settings(settings: &Settings) -> Result<()> {
    let _guard = STATE_LOCK.lock().await;
    atomic_json(&storage_root()?.join("settings.json"), settings).await
}

pub async fn load_state(settings: &Settings) -> Result<SyncState> {
    let epoch = restore_epoch().await?;
    match fs::read(state_path(settings)?).await {
        Ok(bytes) => {
            let mut state: SyncState = serde_json::from_slice(&bytes)
                .context("Cannot read synchronization state; existing data was preserved")?;
            ensure!(state.scope_key == settings.scope_key(), "sync_scope_mismatch");
            if state.restore_epoch != epoch {
                reset_restored_state(&mut state);
                state.restore_epoch = epoch;
            }
            Ok(state)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(SyncState {
            scope_key: settings.scope_key(),
            restore_epoch: epoch,
            ..SyncState::default()
        }),
        Err(err) => Err(err.into()),
    }
}

pub async fn ensure_scope(settings: &Settings) -> Result<()> {
    let current = load_settings().await?;
    ensure!(
        current.endpoint_id == settings.endpoint_id
            && current.url == settings.url
            && current.username == settings.username
            && current.remote_path == settings.remote_path
            && current.password_sealed == settings.password_sealed
            && current.allow_private_http == settings.allow_private_http
            && current.auto_sync == settings.auto_sync,
        "sync_scope_changed"
    );
    Ok(())
}

pub async fn update_state<F, T>(settings: &Settings, edit: F) -> Result<T>
where
    F: FnOnce(&mut SyncState) -> Result<T>,
{
    let _guard = STATE_LOCK.lock().await;
    ensure_scope(settings).await?;
    let mut state = load_state(settings).await?;
    let result = edit(&mut state)?;
    state.revision = state.revision.checked_add(1).context("sync_revision_overflow")?;
    atomic_json(&state_path(settings)?, &state).await?;
    Ok(result)
}

pub async fn client_id() -> Result<String> {
    let _guard = STATE_LOCK.lock().await;
    let path = storage_root()?.join("device.json");
    if fs::try_exists(&path).await? {
        let id: String = serde_json::from_slice(&fs::read(path).await?)?;
        ensure!(
            id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "bad_device_identity"
        );
        return Ok(id);
    }
    let id = new_uuid()?.replace('-', "")[..8].to_string();
    atomic_json(&path, &id).await?;
    Ok(id)
}

pub async fn note_change(uid: &str) -> Result<()> {
    if REMOTE_ORIGIN.try_with(|_| ()).is_ok() {
        return Ok(());
    }
    let settings = load_settings().await?;
    if settings.endpoint_id.is_empty() {
        return Ok(());
    }
    let changed = update_state(&settings, |state| {
        if let Some(binding) = state
            .bindings
            .get_mut(uid)
            .filter(|binding| !binding.needs_relink && !binding.deleted)
        {
            binding.dirty = true;
            binding.local_revision = binding
                .local_revision
                .checked_add(1)
                .context("sync_revision_overflow")?;
            return Ok(true);
        }
        Ok(false)
    })
    .await?;
    if changed {
        crate::feat::webdav_sync_scheduler::wake();
    }
    Ok(())
}

pub async fn note_deleted(uid: &str) -> Result<()> {
    if REMOTE_ORIGIN.try_with(|_| ()).is_ok() {
        return Ok(());
    }
    let settings = load_settings().await?;
    if settings.endpoint_id.is_empty() {
        return Ok(());
    }
    let writer = client_id().await?;
    let changed = update_state(&settings, |state| {
        if state.bindings.get(uid).is_some_and(|binding| binding.needs_relink) {
            state.bindings.remove(uid);
            return Ok(false);
        }
        let Some(binding) = state.bindings.get_mut(uid) else {
            return Ok(false);
        };
        binding.deleted = true;
        binding.dirty = true;
        binding.local_revision = binding
            .local_revision
            .checked_add(1)
            .context("sync_revision_overflow")?;
        state.tombstones.push(Tombstone {
            uuid: binding.sync_uuid.clone(),
            source: binding.profile.source.clone(),
            profile_type: binding.profile.profile_type.clone(),
            deleted_at: now_ms().max(binding.profile.updated_at),
            rev: binding.profile.sync_rev.max(binding.observed_revision),
            writer_id: writer,
        });
        Ok(true)
    })
    .await?;
    if changed {
        crate::feat::webdav_sync_scheduler::wake();
    }
    Ok(())
}

pub async fn with_remote_origin<F: std::future::Future>(uid: String, revision: u64, future: F) -> F::Output {
    REMOTE_ORIGIN.scope((uid, revision), future).await
}

pub async fn check_remote_delete(uid: &str) -> Result<()> {
    let Ok((expected_uid, revision)) = REMOTE_ORIGIN.try_with(Clone::clone) else {
        return Ok(());
    };
    let settings = load_settings().await?;
    let _guard = STATE_LOCK.lock().await;
    let state = load_state(&settings).await?;
    ensure!(
        uid == expected_uid
            && state
                .bindings
                .get(uid)
                .is_some_and(|b| !b.deleted && !b.needs_relink && b.local_revision == revision),
        "A local edit occurred while synchronization was running"
    );
    Ok(())
}

pub async fn asset_dir_for_uid(uid: &str) -> Result<Option<PathBuf>> {
    let settings = load_settings().await?;
    let state = load_state(&settings).await?;
    state
        .bindings
        .get(uid)
        .filter(|b| !b.deleted)
        .map(|b| asset_dir(&b.sync_uuid))
        .transpose()
}

pub async fn export_portable_bindings() -> Result<Vec<PortableBinding>> {
    let settings = load_settings().await?;
    let state = load_state(&settings).await?;
    Ok(state
        .bindings
        .into_values()
        .filter(|b| !b.deleted)
        .map(|b| PortableBinding {
            uid: b.uid,
            sync_uuid: b.sync_uuid,
        })
        .collect())
}

pub async fn restore_portable_bindings(bindings: Vec<PortableBinding>) -> Result<()> {
    let settings = load_settings().await?;
    let mut imported = vec![];
    for binding in bindings {
        validate_id(&binding.uid)?;
        let body = fs::read(asset_dir(&binding.sync_uuid)?.join("profile.json")).await?;
        let wire = parse_profile(&body)?;
        ensure!(wire.value.uuid == binding.sync_uuid, "portable_identity_mismatch");
        imported.push(Binding {
            uid: binding.uid,
            sync_uuid: binding.sync_uuid,
            usage: Usage::from(&wire.value),
            profile: wire.value,
            dirty: false,
            deleted: false,
            applied_fingerprint: None,
            local_revision: 0,
            needs_relink: true,
            observed_revision: 0,
        });
    }
    update_state(&settings, |state| {
        state.bindings.clear();
        for b in imported {
            state.bindings.insert(b.uid.clone(), b);
        }
        state.rebase_required = true;
        Ok(())
    })
    .await
}

pub async fn invalidate_after_restore() -> Result<()> {
    let settings = load_settings().await?;
    update_state(&settings, |state| {
        reset_restored_state(state);
        Ok(())
    })
    .await?;
    let pending = storage_root()?.join("restore-pending.json");
    if fs::try_exists(&pending).await? {
        fs::remove_file(pending).await?;
    }
    Ok(())
}

fn reset_restored_state(state: &mut SyncState) {
    state.remote_profiles.clear();
    state.published_uuids.clear();
    state.remote_etags.clear();
    state.tombstones.clear();
    state.last_read_at = None;
    state.last_success_at = None;
    state.last_error = None;
    state.rebase_required = true;
    state.runtime_pending = false;
    for binding in state.bindings.values_mut() {
        binding.dirty = false;
        binding.deleted = false;
        binding.applied_fingerprint = None;
        binding.needs_relink = true;
        binding.profile.sync_rev = 0;
        binding.profile.updated_at = 0;
        binding.profile.writer_id.clear();
        binding.observed_revision = 0;
    }
}

async fn restore_epoch() -> Result<String> {
    match fs::read(storage_root()?.join("restore-epoch.json")).await {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).context("broken_restore_epoch")?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error.into()),
    }
}

pub async fn begin_restore() -> Result<()> {
    let _guard = STATE_LOCK.lock().await;
    let epoch = new_uuid()?;
    atomic_json(&storage_root()?.join("restore-epoch.json"), &epoch).await?;
    atomic_json(&storage_root()?.join("restore-pending.json"), &epoch).await
}

pub struct ExportSnapshot {
    pub profiles: Vec<Profile>,
    pub usage: Vec<Usage>,
    pub tombstones: Vec<Tombstone>,
    pub signatures: BTreeMap<String, String>,
    pub revisions: BTreeMap<String, u64>,
}

fn validate_enrollment<'a>(profiles: &IProfiles, state: &SyncState, enroll: &'a [String]) -> Result<BTreeSet<&'a str>> {
    let enrolling: BTreeSet<_> = enroll.iter().map(String::as_str).collect();
    for &uid in &enrolling {
        let item = profiles.get_item(uid)?;
        ensure!(is_sync_profile(item), "unsupported_local_profile");
        let identity = local_identity(item, state.bindings.get(uid).filter(|binding| !binding.deleted));
        for other in profiles.items.iter().flatten().filter(|item| is_sync_profile(item)) {
            let Some(other_uid) = other.uid.as_deref() else {
                continue;
            };
            let other_binding = state.bindings.get(other_uid).filter(|binding| !binding.deleted);
            if other_uid != uid
                && (enrolling.contains(other_uid) || other_binding.is_some_and(|binding| !binding.needs_relink))
            {
                ensure!(
                    local_identity(other, other_binding) != identity,
                    "DuplicateLocalEnrollment"
                );
            }
        }
    }
    Ok(enrolling)
}

pub async fn snapshot(
    settings: &Settings,
    enroll: &[String],
    selected: Option<&BTreeSet<String>>,
    service_mode: bool,
) -> Result<ExportSnapshot> {
    let writer = client_id().await?;
    let _profiles_guard = super::profiles::PROFILE_WRITE_LOCK.lock().await;
    let _state_guard = STATE_LOCK.lock().await;
    ensure_scope(settings).await?;
    ensure!(
        !fs::try_exists(journal_path(settings)?).await?,
        "sync_recovery_required"
    );
    let mut state = load_state(settings).await?;
    ensure!(
        !state.rebase_required || enroll.is_empty(),
        "Read the remote endpoint before exporting restored profiles"
    );
    let profiles = Config::profiles().await.data_arc();
    let enrolling = validate_enrollment(&profiles, &state, enroll)?;
    let mut out = ExportSnapshot {
        profiles: vec![],
        usage: vec![],
        tombstones: vec![],
        signatures: BTreeMap::new(),
        revisions: state
            .bindings
            .iter()
            .filter(|(_, binding)| selected.is_none() && binding.deleted && !binding.needs_relink)
            .map(|(uid, binding)| (uid.clone(), binding.local_revision))
            .collect(),
    };
    for item in profiles.items.iter().flatten().filter(|item| is_sync_profile(item)) {
        let Some(uid) = item.uid.as_deref() else { continue };
        let original = state.bindings.get(uid).filter(|b| !b.deleted).cloned();
        let explicit = enrolling.contains(uid);
        if !explicit && original.as_ref().is_none_or(|b| b.needs_relink) {
            continue;
        }
        if selected.is_some_and(|identities| {
            let identity = local_identity(item, original.as_ref());
            !identities.contains(&identity)
                || original
                    .as_ref()
                    .is_some_and(|binding| profile_identity(&binding.profile) != identity)
        }) {
            continue;
        }
        let mut p = export_item(item, original.as_ref()).await?;
        if explicit {
            crate::core::webdav_sync::models::apply_support(&p, service_mode)
                .map_err(|reason| anyhow::anyhow!("{reason:?}"))?;
        }
        out.signatures.insert(uid.into(), content_hash(&p));
        let mut usage = original.as_ref().map_or_else(|| Usage::from(&p), |b| b.usage.clone());
        let changed = original
            .as_ref()
            .is_some_and(|b| content_hash(&b.profile) != content_hash(&p));
        let usage_changed = original.as_ref().is_some_and(|b| {
            (b.profile.upload, b.profile.download, b.profile.total, b.profile.expire)
                != (p.upload, p.download, p.total, p.expire)
        });
        if changed {
            p.sync_rev = p
                .sync_rev
                .max(original.as_ref().map_or(0, |binding| binding.observed_revision))
                .checked_add(1)
                .context("bad_revision")?;
            p.updated_at = now_ms().max(p.updated_at);
            p.writer_id = writer.clone();
        }
        if let Some(old) = &original
            && let Some(change) = plan_identity_change(&old.profile, &p, &new_uuid()?, &writer, now_ms())?
        {
            p = change.profile;
            if !old.needs_relink {
                state.tombstones.push(change.tombstone);
            }
        }
        if original.is_none() || usage_changed {
            usage = Usage::from(&p);
            usage.updated_at = now_ms().max(usage.updated_at);
            usage.writer_id = writer.clone();
        }
        usage.uuid = p.uuid.clone();
        let local_revision = original.as_ref().map_or(1, |binding| binding.local_revision);
        out.revisions.insert(uid.into(), local_revision);
        let raw = if let Some(previous) = &original {
            raw_profile(&previous.sync_uuid).await?
        } else {
            serde_json::json!({})
        };
        let directory = asset_dir(&p.uuid)?;
        for file in &p.files {
            if crate::core::webdav_sync::models::safe_asset_path(&file.path).is_ok() {
                atomic_bytes(&directory.join(&file.path), &decode_file_content(&file.content_base64)?).await?;
            }
        }
        atomic_bytes(&directory.join("profile.json"), &encode_against(&p, &raw)?).await?;
        state.bindings.insert(
            uid.into(),
            Binding {
                uid: uid.into(),
                sync_uuid: p.uuid.clone(),
                profile: p.clone(),
                usage: usage.clone(),
                dirty: original.as_ref().is_none_or(|b| b.dirty || b.needs_relink) || changed || usage_changed,
                deleted: false,
                applied_fingerprint: original.as_ref().and_then(|b| b.applied_fingerprint.clone()),
                local_revision,
                needs_relink: false,
                observed_revision: original
                    .as_ref()
                    .map_or(p.sync_rev, |binding| binding.observed_revision.max(p.sync_rev)),
            },
        );
        out.profiles.push(p);
        out.usage.push(usage);
    }
    out.tombstones = state.tombstones.clone();
    state.revision = state.revision.checked_add(1).context("sync_revision_overflow")?;
    atomic_json(&state_path(settings)?, &state).await?;
    Ok(out)
}

fn is_sync_profile(item: &PrfItem) -> bool {
    matches!(item.itype.as_deref(), Some("local" | "remote"))
}

fn local_identity(item: &PrfItem, binding: Option<&Binding>) -> String {
    let source = if item.itype.as_deref() == Some("remote") {
        item.url.as_deref().unwrap_or_default()
    } else if let Some(binding) = binding.filter(|b| b.profile.profile_type == "External") {
        &binding.profile.source
    } else {
        ""
    };
    let source = crate::core::webdav_sync::hash::normalize_source(source);
    if source.is_empty() {
        let uid = binding.map_or_else(|| item.uid.as_deref().unwrap_or_default(), |b| b.sync_uuid.as_str());
        format!("id:{uid}")
    } else {
        format!("src:{source}")
    }
}

pub async fn export_item(item: &PrfItem, binding: Option<&Binding>) -> Result<Profile> {
    let uid = item.uid.as_deref().context("missing_profile_uid")?;
    let file = item.file.as_deref().context("missing_profile_file")?;
    validate_id(uid)?;
    ensure!(!file.contains('/') && !file.contains('\\'), "bad_profile_path");
    let path = dirs::app_profiles_dir()?.join(file);
    let bytes = read_regular(&path).await?;
    let mut p = if let Some(binding) = binding {
        binding.profile.clone()
    } else {
        Profile {
            kind: crate::core::webdav_sync::models::PROFILE_KIND.into(),
            version: 1,
            uuid: new_uuid()?,
            name: String::new(),
            profile_type: "File".into(),
            source: String::new(),
            interval: 0,
            upload: 0,
            download: 0,
            total: 0,
            expire: 0,
            created_at: now_ms(),
            updated_at: now_ms(),
            age_secret_key: None,
            files: vec![],
            sync_rev: 0,
            writer_id: String::new(),
        }
    };
    p.name = item.name.as_deref().unwrap_or(uid).to_string();
    if item.itype.as_deref() == Some("remote") {
        p.profile_type = "Url".into();
        p.source = item.url.as_deref().unwrap_or_default().to_string();
    } else if p.profile_type != "External" {
        p.profile_type = "File".into();
        p.source.clear();
    }
    let minutes = item.option.as_ref().and_then(|o| o.update_interval).unwrap_or(0);
    if binding.is_none() || u64::try_from(p.interval / 60_000).ok() != Some(minutes) {
        p.interval = i64::try_from(minutes)?.checked_mul(60_000).context("bad_interval")?;
    }
    if let Some(extra) = item.extra {
        p.upload = extra.upload.try_into()?;
        p.download = extra.download.try_into()?;
        p.total = extra.total.try_into()?;
        if u64::try_from(p.expire / 1_000).ok() != Some(extra.expire) {
            p.expire = i64::try_from(extra.expire)?.checked_mul(1_000).context("bad_expiry")?;
        }
    }
    let mut files = BTreeMap::new();
    for original in &p.files {
        if original.path != "config.yaml" && !original.path.starts_with("providers/") {
            files.insert(original.path.clone(), original.clone());
        }
    }
    if binding.is_none() {
        for (path, content) in
            crate::enhance::provider_projection::collect_profile_provider_assets(&bytes, &dirs::app_home_dir()?)?
        {
            files.insert(path.clone(), ProfileFile::from_bytes(path, &content, None));
        }
    }
    files.insert(
        "config.yaml".into(),
        ProfileFile::from_bytes(
            "config.yaml".into(),
            &bytes,
            p.files.iter().find(|file| file.path == "config.yaml"),
        ),
    );
    if let Some(binding) = binding {
        let root = asset_dir(&binding.sync_uuid)?;
        if let Some(previous) = binding.profile.files.iter().find(|file| file.path == "config.yaml") {
            crate::enhance::provider_projection::validate_provider_asset_sources(
                &decode_file_content(&previous.content_base64)?,
                &bytes,
            )?;
        }
        if let Some(runtime) = Config::runtime().await.data_arc().config.as_ref() {
            for (path, content) in crate::enhance::provider_projection::collect_projected_provider_assets(
                &bytes,
                runtime,
                &root,
                &dirs::app_home_dir()?,
                &binding.sync_uuid,
            )? {
                atomic_bytes(&root.join(path), &content).await?;
            }
        }
        files.extend(read_provider_files(&root, &p.files).await?);
    }
    p.files = files.into_values().collect();
    Ok(p)
}

async fn read_provider_files(root: &Path, previous: &[ProfileFile]) -> Result<BTreeMap<String, ProfileFile>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![root.join("providers")];
    while let Some(directory) = pending.pop() {
        if !fs::try_exists(&directory).await? {
            continue;
        }
        ensure!(
            !fs::symlink_metadata(&directory).await?.file_type().is_symlink(),
            "symlink_provider_asset"
        );
        let mut entries = fs::read_dir(&directory).await?;
        while let Some(entry) = entries.next_entry().await? {
            let metadata = entry.file_type().await?;
            ensure!(!metadata.is_symlink(), "symlink_provider_asset");
            if metadata.is_dir() {
                pending.push(entry.path());
                continue;
            }
            ensure!(metadata.is_file(), "invalid_provider_asset");
            let path = entry.path().strip_prefix(root)?.to_string_lossy().replace('\\', "/");
            crate::core::webdav_sync::models::safe_asset_path(&path)?;
            files.insert(
                path.clone(),
                ProfileFile::from_bytes(
                    path.clone(),
                    &read_regular(&entry.path()).await?,
                    previous.iter().find(|file| file.path == path),
                ),
            );
        }
    }
    Ok(files)
}

pub async fn raw_profile(uuid: &str) -> Result<serde_json::Value> {
    match fs::read(asset_dir(uuid)?.join("profile.json")).await {
        Ok(bytes) => Ok(parse_profile(&bytes)?.raw),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::json!({})),
        Err(error) => Err(error.into()),
    }
}

async fn read_regular(path: &Path) -> Result<Vec<u8>> {
    ensure_controlled_parent(path).await?;
    let metadata = fs::symlink_metadata(path).await?;
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "invalid_profile_asset"
    );
    ensure!(
        metadata.len() <= crate::core::webdav_sync::models::MAX_FILE_BYTES as u64,
        "file_too_large"
    );
    Ok(fs::read(path).await?)
}

#[derive(Clone, Serialize, Deserialize)]
struct JournalWrite {
    path: String,
    content_base64: String,
}
#[derive(Serialize, Deserialize)]
struct CommitJournal {
    scope_key: String,
    before: IProfiles,
    profiles: IProfiles,
    state: SyncState,
    writes: Vec<JournalWrite>,
    #[serde(default)]
    removals: Vec<String>,
}

pub async fn recover(settings: &Settings) -> Result<()> {
    if fs::try_exists(storage_root()?.join("restore-pending.json")).await? {
        invalidate_after_restore().await?;
    }
    let _config_guard = Config::lock_config_write().await;
    let _profiles_guard = super::profiles::PROFILE_WRITE_LOCK.lock().await;
    let _state_guard = STATE_LOCK.lock().await;
    let path = journal_path(settings)?;
    if !fs::try_exists(&path).await? {
        return Ok(());
    }
    ensure_scope(settings).await?;
    let journal: CommitJournal =
        serde_json::from_slice(&fs::read(&path).await?).context("broken_sync_commit_journal")?;
    if journal.state.restore_epoch != restore_epoch().await? {
        fs::rename(
            &path,
            path.with_file_name(format!("commit-pre-restore-{}.json", new_uuid()?)),
        )
        .await?;
        return Ok(());
    }
    ensure!(journal.scope_key == settings.scope_key(), "sync_scope_mismatch");
    let profiles = Config::profiles().await;
    let current = profiles_without_selections(&profiles.data_arc())?;
    ensure!(
        current == profiles_without_selections(&journal.before)?
            || current == profiles_without_selections(&journal.profiles)?,
        "New local edits prevent synchronization recovery; the journal was preserved"
    );
    finish_journal(settings, journal).await
}

async fn finish_journal(settings: &Settings, journal: CommitJournal) -> Result<()> {
    let root = dirs::app_profiles_dir()?;
    for write in &journal.writes {
        ensure!(
            !write.path.starts_with('/')
                && !write.path.contains('\\')
                && !write.path.contains(':')
                && write
                    .path
                    .split('/')
                    .all(|part| !part.is_empty() && part != "." && part != ".."),
            "bad_journal_path"
        );
        atomic_bytes(&root.join(&write.path), &BASE64_STANDARD.decode(&write.content_base64)?).await?;
    }
    for relative in &journal.removals {
        ensure!(
            relative.starts_with("webdav-sync/")
                && !relative.contains('\\')
                && !relative.contains(':')
                && relative
                    .split('/')
                    .all(|part| !part.is_empty() && part != "." && part != ".."),
            "bad_journal_path"
        );
        let path = root.join(relative);
        if !fs::try_exists(&path).await? {
            continue;
        }
        ensure_controlled_parent(&path).await?;
        match fs::remove_file(path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Config::profiles()
        .await
        .with_data_modify(|current| async move {
            let mut profiles = journal.profiles;
            for item in profiles.items.iter_mut().flatten() {
                if let Some(previous) = current.items.iter().flatten().find(|previous| previous.uid == item.uid) {
                    item.selected = previous.selected.clone();
                    item.proxy_chains = previous.proxy_chains.clone();
                }
            }
            save_profiles(&profiles).await?;
            atomic_json(&state_path(settings)?, &journal.state).await?;
            Ok::<_, anyhow::Error>((profiles, ()))
        })
        .await?;
    fs::remove_file(journal_path(settings)?).await?;
    Ok(())
}

fn profiles_without_selections(profiles: &IProfiles) -> Result<serde_json::Value> {
    let mut profiles = profiles.clone();
    for item in profiles.items.iter_mut().flatten() {
        item.selected = None;
    }
    Ok(serde_json::to_value(profiles)?)
}

fn apply_target<'a>(state: &'a SyncState, profiles: &IProfiles, profile: &Profile) -> Result<Option<&'a str>> {
    let identity = profile_identity(profile);
    ensure!(
        !state
            .bindings
            .values()
            .any(|binding| { binding.sync_uuid == profile.uuid && profile_identity(&binding.profile) != identity }),
        "RemoteIdentityConflict"
    );
    if let Some(binding) = state.active_binding_for_identity(&identity)? {
        let item = profiles.get_item(&binding.uid)?;
        ensure!(
            is_sync_profile(item) && local_identity(item, Some(binding)) == identity,
            "LocalIdentityChanged"
        );
        return Ok(Some(&binding.uid));
    }
    for item in profiles.items.iter().flatten().filter(|item| is_sync_profile(item)) {
        let Some(uid) = item.uid.as_deref() else { continue };
        let binding = state.bindings.get(uid).filter(|binding| !binding.deleted);
        ensure!(
            uid != profile.uuid
                && local_identity(item, binding) != identity
                && binding.is_none_or(|binding| profile_identity(&binding.profile) != identity),
            "UnlinkedLocalProfile"
        );
    }
    Ok(None)
}

pub async fn apply_remote(
    settings: &Settings,
    wire: &Wire<Profile>,
    usage: Option<&Usage>,
    signatures: &BTreeMap<String, String>,
    preserve_dirty: bool,
) -> Result<(String, bool)> {
    let _config_guard = Config::lock_config_write().await;
    let _profiles_guard = super::profiles::PROFILE_WRITE_LOCK.lock().await;
    let _state_guard = STATE_LOCK.lock().await;
    ensure_scope(settings).await?;
    ensure!(
        !fs::try_exists(journal_path(settings)?).await?,
        "sync_recovery_required"
    );
    let p = &wire.value;
    validate_id(&p.uuid)?;
    let assets = decode_assets(p)?;
    let yaml: serde_yaml_ng::Value = serde_yaml_ng::from_slice(assets.get("config.yaml").context("missing_config")?)?;
    ensure!(yaml.is_mapping(), "invalid_yaml_snapshot");
    let mut state = load_state(settings).await?;
    ensure!(
        !state
            .tombstones
            .iter()
            .any(|t| crate::core::webdav_sync::merge::matches_tombstone(t, p)
                && crate::core::webdav_sync::merge::tombstone_beats(t, p)),
        "A local deletion occurred while synchronization was running"
    );
    let before = (**Config::profiles().await.data_arc()).clone();
    let uid = apply_target(&state, &before, p)?.map_or_else(|| help::get_uid("W"), str::to_owned);
    let existing = before.get_item(&uid).ok();
    if let Some(item) = existing {
        let fresh = export_item(item, state.bindings.get(&uid)).await?;
        ensure!(
            signatures
                .get(&uid)
                .is_some_and(|expected| *expected == content_hash(&fresh)),
            "local_profile_changed"
        );
    }
    let changed = existing.is_none()
        || state
            .bindings
            .get(&uid)
            .is_none_or(|b| b.applied_fingerprint.as_deref() != Some(&body_fingerprint(p)))
        || existing.is_some_and(|item| {
            item.extra.is_none_or(|extra| {
                (
                    extra.upload as i128,
                    extra.download as i128,
                    extra.total as i128,
                    extra.expire as i128,
                ) != (
                    p.upload as i128,
                    p.download as i128,
                    p.total as i128,
                    (p.expire / 1000) as i128,
                )
            })
        });
    let mut profiles = before.clone();
    let (main, mut helpers) = candidate(p, &uid, existing)?;
    let items = profiles.items.get_or_insert_with(Vec::new);
    if let Some(index) = items.iter().position(|item| item.uid.as_deref() == Some(&uid)) {
        items[index] = main.clone();
    } else {
        items.push(main.clone());
    }
    items.append(&mut helpers);
    let mut writes = vec![];
    let removals = state
        .bindings
        .get(&uid)
        .filter(|binding| binding.sync_uuid == p.uuid)
        .map_or_else(Vec::new, |binding| {
            binding
                .profile
                .files
                .iter()
                .filter(|file| {
                    file.path.starts_with("providers/") && !p.files.iter().any(|next| next.path == file.path)
                })
                .map(|file| format!("webdav-sync/{}/{}", p.uuid, file.path))
                .collect()
        });
    for (path, bytes) in assets {
        writes.push(JournalWrite {
            path: format!("webdav-sync/{}/{path}", p.uuid),
            content_base64: BASE64_STANDARD.encode(bytes),
        });
    }
    writes.push(JournalWrite {
        path: format!("webdav-sync/{}/profile.json", p.uuid),
        content_base64: BASE64_STANDARD.encode(encode_against(p, &wire.raw)?),
    });
    writes.push(JournalWrite {
        path: main.file.as_deref().context("missing_profile_file")?.into(),
        content_base64: BASE64_STANDARD.encode(decode_file_content(
            &p.files
                .iter()
                .find(|file| file.path == "config.yaml")
                .context("missing_config")?
                .content_base64,
        )?),
    });
    for item in profiles.items.iter_mut().flatten() {
        if let Some(data) = item.file_data.take() {
            writes.push(JournalWrite {
                path: item.file.as_deref().context("missing_helper_file")?.into(),
                content_base64: BASE64_STANDARD.encode(data.as_bytes()),
            });
        }
    }
    let local_revision = state.bindings.get(&uid).map_or(0, |binding| binding.local_revision);
    let dirty = preserve_dirty && state.bindings.get(&uid).is_some_and(|binding| binding.dirty);
    state.bindings.insert(
        uid.clone(),
        Binding {
            uid: uid.clone(),
            sync_uuid: p.uuid.clone(),
            profile: p.clone(),
            usage: usage.cloned().unwrap_or_else(|| Usage::from(p)),
            dirty,
            deleted: false,
            applied_fingerprint: Some(body_fingerprint(p)),
            local_revision,
            needs_relink: false,
            observed_revision: p.sync_rev,
        },
    );
    if changed && profiles.current.as_deref() == Some(uid.as_str()) {
        state.runtime_pending = true;
    }
    state.revision = state.revision.checked_add(1).context("sync_revision_overflow")?;
    let journal = CommitJournal {
        scope_key: settings.scope_key(),
        before,
        profiles,
        state,
        writes,
        removals,
    };
    atomic_json(&journal_path(settings)?, &journal).await?;
    finish_journal(settings, journal).await?;
    Ok((uid, changed))
}

fn candidate(p: &Profile, uid: &str, existing: Option<&PrfItem>) -> Result<(PrfItem, Vec<PrfItem>)> {
    let mut main = existing.cloned().unwrap_or_default();
    main.uid = Some(uid.into());
    main.file.get_or_insert_with(|| format!("{uid}.yaml").into());
    main.name = Some(p.name.clone().into());
    main.itype = Some(if p.profile_type == "Url" { "remote" } else { "local" }.into());
    main.url = if p.profile_type == "Url" {
        Some(p.source.clone().into())
    } else {
        None
    };
    main.extra = Some(PrfExtra {
        upload: p.upload.try_into()?,
        download: p.download.try_into()?,
        total: p.total.try_into()?,
        expire: (p.expire / 1_000).try_into()?,
    });
    main.updated = Some(usize::try_from(now_ms() / 1_000)?);
    let option = main.option.get_or_insert_with(PrfOption::default);
    option.update_interval = Some(u64::try_from(p.interval)? / 60_000);
    option.allow_auto_update = Some(p.profile_type == "Url" && p.interval > 0);
    let mut helpers = vec![];
    for (slot, helper) in [
        (&mut option.merge, build_merge_profile(None)),
        (&mut option.script, build_script_profile(None)),
        (&mut option.rules, from_rules()),
        (&mut option.proxies, from_proxies()),
        (&mut option.groups, from_groups()),
    ] {
        if slot.is_none() {
            *slot = helper.uid.clone();
            helpers.push(helper);
        }
    }
    Ok((main, helpers))
}

pub async fn atomic_json<T: Serialize + Sync>(path: &Path, value: &T) -> Result<()> {
    atomic_bytes(path, &serde_json::to_vec(value)?).await
}
async fn atomic_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    use tokio::io::AsyncWriteExt as _;
    let parent = path.parent().context("missing_parent_directory")?;
    fs::create_dir_all(parent).await?;
    ensure_controlled_parent(path).await?;
    ensure!(
        !fs::symlink_metadata(parent).await?.file_type().is_symlink(),
        "symlink_sync_directory"
    );
    let pending = path.with_extension("sync-pending");
    if fs::try_exists(&pending).await? {
        ensure!(
            !fs::symlink_metadata(&pending).await?.file_type().is_symlink(),
            "symlink_sync_file"
        );
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&pending).await?;
    file.write_all(bytes).await?;
    file.sync_all().await?;
    drop(file);
    fs::rename(pending, path).await?;
    #[cfg(unix)]
    fs::File::open(parent).await?.sync_all().await?;
    Ok(())
}

async fn ensure_controlled_parent(path: &Path) -> Result<()> {
    let root = dirs::app_profiles_dir()?;
    let Some(parent) = path.parent().filter(|parent| parent.starts_with(&root)) else {
        return Ok(());
    };
    let mut cursor = root.clone();
    ensure!(
        !fs::symlink_metadata(&cursor).await?.file_type().is_symlink(),
        "symlink_profile_root"
    );
    for component in parent.strip_prefix(&root)?.components() {
        ensure!(matches!(component, std::path::Component::Normal(_)), "bad_asset_path");
        cursor.push(component);
        ensure!(
            !fs::symlink_metadata(&cursor).await?.file_type().is_symlink(),
            "symlink_provider_asset"
        );
    }
    if fs::try_exists(path).await? {
        ensure!(
            !fs::symlink_metadata(path).await?.file_type().is_symlink(),
            "symlink_provider_asset"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshot_candidate_keeps_enhancement_references_without_selecting_a_profile() {
        let p = parse_profile(br#"{"kind":"clash-meta-profile","version":1,"uuid":"sync-a","name":"Imported","type":"Url","source":"https://example.test/sub","interval":900001,"expire":1234567}"#).unwrap().value;
        let existing = PrfItem {
            uid: Some("local-id".into()),
            file: Some("local-id.yaml".into()),
            option: Some(PrfOption {
                merge: Some("existing-merge".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (item, helpers) = candidate(&p, "local-id", Some(&existing)).unwrap();
        assert_eq!(item.option.as_ref().unwrap().merge.as_deref(), Some("existing-merge"));
        assert_eq!(helpers.len(), 4);
        assert_eq!(item.uid.as_deref(), Some("local-id"));
        assert_eq!(item.option.as_ref().unwrap().update_interval, Some(15));
        assert!(helpers.iter().all(|helper| helper.file_data.is_some()));
        let untouched_selection = IProfiles::default();
        assert!(untouched_selection.current.is_none());
    }

    #[test]
    fn matching_local_duplicates_require_one_explicit_link_and_keep_the_other_copy_unlinked() {
        let wire = parse_profile(br#"{"kind":"clash-meta-profile","version":1,"uuid":"remote","name":"Remote","type":"Url","source":"https://example.test/sub"}"#).unwrap();
        let p = &wire.value;
        let local = |uid: &str| PrfItem {
            uid: Some(uid.into()),
            itype: Some("remote".into()),
            url: Some("https://example.test/sub/".into()),
            ..PrfItem::default()
        };
        let mut profiles = IProfiles {
            items: Some(vec![local("copy-a"), local("copy-b")]),
            ..IProfiles::default()
        };
        let mut state = SyncState::default();
        assert_eq!(
            apply_target(&state, &profiles, p).unwrap_err().to_string(),
            "UnlinkedLocalProfile"
        );
        assert_eq!(
            validate_enrollment(&profiles, &state, &["copy-a".into(), "copy-b".into()])
                .unwrap_err()
                .to_string(),
            "DuplicateLocalEnrollment"
        );
        assert!(validate_enrollment(&profiles, &state, &["copy-b".into()]).is_ok());
        let mut binding = Binding {
            uid: "copy-b".into(),
            sync_uuid: p.uuid.clone(),
            profile: p.clone(),
            usage: Usage::from(p),
            dirty: true,
            deleted: false,
            applied_fingerprint: None,
            local_revision: 0,
            needs_relink: true,
            observed_revision: 0,
        };
        state.bindings.insert("copy-b".into(), binding.clone());
        assert!(!state.has_pending_push());
        assert!(apply_target(&state, &profiles, p).is_err());
        binding.needs_relink = false;
        state.bindings.insert("copy-b".into(), binding.clone());
        assert!(state.has_pending_push());
        assert_eq!(apply_target(&state, &profiles, p).unwrap(), Some("copy-b"));
        assert!(validate_enrollment(&profiles, &state, &["copy-a".into()]).is_err());

        let mut different = p.clone();
        different.source = "https://example.test/other".into();
        assert_eq!(
            apply_target(&state, &profiles, &different).unwrap_err().to_string(),
            "RemoteIdentityConflict"
        );

        profiles.get_item_mut("copy-b").unwrap().url = Some(different.source.into());
        assert_eq!(
            apply_target(&state, &profiles, p).unwrap_err().to_string(),
            "LocalIdentityChanged"
        );
        binding.uid = "copy-a".into();
        state.bindings.insert("copy-a".into(), binding);
        assert_eq!(
            state
                .active_binding_for_identity(&profile_identity(p))
                .unwrap_err()
                .to_string(),
            "AmbiguousLocalBinding"
        );
        assert_eq!(
            apply_target(&state, &profiles, p).unwrap_err().to_string(),
            "AmbiguousLocalBinding"
        );
    }
}
