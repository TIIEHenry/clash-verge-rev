use anyhow::{Context as _, Result, ensure};
use base64::{
    Engine as _, alphabet,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
    prelude::BASE64_STANDARD,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub const PROFILE_KIND: &str = "clash-meta-profile";
pub const META_KIND: &str = "clash-meta-android-webdav-sync";
pub const TOMBSTONE_TTL_MS: i64 = 60 * 24 * 60 * 60 * 1_000;
pub const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_PROFILE_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_WIRE_BYTES: usize = 48 * 1024 * 1024;

fn profile_kind() -> String {
    PROFILE_KIND.into()
}
fn meta_kind() -> String {
    META_KIND.into()
}
const fn version() -> i32 {
    1
}
fn accept_all() -> String {
    "AcceptAll".into()
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileFile {
    pub path: String,
    pub content_base64: String,
}

impl ProfileFile {
    pub fn from_bytes(path: String, bytes: &[u8], previous: Option<&Self>) -> Self {
        let content_base64 = previous
            .filter(|file| file.path == path)
            .filter(|file| decode_file_content(&file.content_base64).is_ok_and(|old| old == bytes))
            .map_or_else(|| BASE64_STANDARD.encode(bytes), |file| file.content_base64.clone());
        Self { path, content_base64 }
    }
}

pub fn decode_file_content(content: &str) -> Result<Vec<u8>> {
    let compact: Vec<u8> = content.bytes().filter(|byte| !byte.is_ascii_whitespace()).collect();
    ensure!(compact.len() <= MAX_FILE_BYTES.div_ceil(3) * 4, "file_too_large");
    let decoder = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
    );
    let decoded = decoder.decode(compact).context("bad_base64")?;
    ensure!(decoded.len() <= MAX_FILE_BYTES, "file_too_large");
    Ok(decoded)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    #[serde(default = "profile_kind")]
    pub kind: String,
    #[serde(default = "version")]
    pub version: i32,
    pub uuid: String,
    pub name: String,
    #[serde(rename = "type")]
    pub profile_type: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub interval: i64,
    #[serde(default)]
    pub upload: i64,
    #[serde(default)]
    pub download: i64,
    #[serde(default)]
    pub total: i64,
    #[serde(default)]
    pub expire: i64,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub age_secret_key: Option<String>,
    #[serde(default)]
    pub files: Vec<ProfileFile>,
    #[serde(default)]
    pub sync_rev: i64,
    #[serde(default)]
    pub writer_id: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub uuid: String,
    #[serde(default)]
    pub upload: i64,
    #[serde(default)]
    pub download: i64,
    #[serde(default)]
    pub total: i64,
    #[serde(default)]
    pub expire: i64,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub writer_id: String,
}

impl From<&Profile> for Usage {
    fn from(p: &Profile) -> Self {
        Self {
            uuid: p.uuid.clone(),
            upload: p.upload,
            download: p.download,
            total: p.total,
            expire: p.expire,
            updated_at: p.updated_at,
            writer_id: p.writer_id.clone(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Tombstone {
    pub uuid: String,
    #[serde(default)]
    pub source: String,
    #[serde(default, rename = "type")]
    pub profile_type: String,
    #[serde(default)]
    pub deleted_at: i64,
    #[serde(default)]
    pub rev: i64,
    #[serde(default)]
    pub writer_id: String,
}

// Android-owned policy fields remain in the latest raw object on every CAS write.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Meta {
    #[serde(default = "meta_kind")]
    pub kind: String,
    #[serde(default = "version")]
    pub version: i32,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub profile_usage: Vec<Usage>,
    #[serde(default)]
    pub tombstones: Vec<Tombstone>,
    #[serde(flatten, skip_serializing)]
    pub android: AndroidMetaFields,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AppsStrategy {
    pub uuid: String,
    pub name: String,
    #[serde(default = "accept_all")]
    pub mode: String,
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub sync_rev: i64,
    #[serde(default)]
    pub writer_id: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AndroidMetaFields {
    #[serde(default = "accept_all")]
    pub access_control_mode: String,
    #[serde(default)]
    pub access_control_packages: Vec<String>,
    #[serde(default)]
    pub access_control_updated_at: i64,
    #[serde(default)]
    pub access_control_sync_rev: i64,
    #[serde(default)]
    pub access_control_writer_id: String,
    #[serde(default)]
    pub apps_strategies: Vec<AppsStrategy>,
    #[serde(default)]
    pub apps_strategy_tombstones: Vec<Tombstone>,
    #[serde(default)]
    pub active_apps_strategy: Option<String>,
    #[serde(default)]
    pub active_apps_strategy_updated_at: i64,
    #[serde(default)]
    pub active_apps_strategy_sync_rev: i64,
    #[serde(default)]
    pub active_apps_strategy_writer_id: String,
}

impl Default for Meta {
    fn default() -> Self {
        Self {
            kind: meta_kind(),
            version: 1,
            updated_at: 0,
            profile_usage: vec![],
            tombstones: vec![],
            android: AndroidMetaFields::default(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Wire<T> {
    pub value: T,
    pub raw: Value,
}

pub fn has_v1_header(raw: &Value, kind: &str) -> bool {
    raw.get("kind").and_then(Value::as_str) == Some(kind)
        && raw.get("version").and_then(Value::as_i64) == Some(i64::from(version()))
}

pub fn parse_profile(bytes: &[u8]) -> Result<Wire<Profile>> {
    ensure!(bytes.len() <= MAX_WIRE_BYTES, "profile_wire_too_large");
    let raw: Value = serde_json::from_slice(bytes).context("broken_profile")?;
    ensure!(raw.is_object(), "broken_profile");
    ensure!(has_v1_header(&raw, PROFILE_KIND), "bad_version");
    let p: Profile = serde_json::from_value(raw.clone()).context("broken_profile")?;
    ensure!(!p.uuid.trim().is_empty() && !p.name.trim().is_empty(), "broken_profile");
    Ok(Wire { value: p, raw })
}

pub fn parse_meta(bytes: &[u8]) -> Result<Wire<Meta>> {
    ensure!(bytes.len() <= MAX_WIRE_BYTES, "meta_too_large");
    let raw: Value = serde_json::from_slice(bytes).context("broken_meta")?;
    ensure!(raw.is_object(), "broken_meta");
    ensure!(has_v1_header(&raw, META_KIND), "bad_version");
    let value: Meta = serde_json::from_value(raw.clone()).context("broken_meta")?;
    Ok(Wire { value, raw })
}

pub fn encode_against<T: Serialize>(known: &T, latest_raw: &Value) -> Result<Vec<u8>> {
    ensure!(latest_raw.is_object(), "invalid_raw_object");
    let known = serde_json::to_value(known)?;
    Ok(serde_json::to_vec(&preserve_known(latest_raw, &known))?)
}

fn preserve_known(previous: &Value, known: &Value) -> Value {
    let Some(known_object) = known.as_object() else {
        return known.clone();
    };
    let mut out = previous.as_object().cloned().unwrap_or_default();
    out.remove("_syncPreserved");
    for (key, value) in known_object {
        let old = out.get(key).cloned().unwrap_or(Value::Null);
        let next = if let Some(items) = value.as_array() {
            let identity = if key == "files" { "path" } else { "uuid" };
            let old_items = old.as_array();
            Value::Array(
                items
                    .iter()
                    .map(|item| {
                        let id = item.get(identity);
                        let previous_item = old_items
                            .and_then(|items| items.iter().find(|old| id.is_some() && old.get(identity) == id))
                            .unwrap_or(&Value::Null);
                        if id.is_some() {
                            preserve_known(previous_item, item)
                        } else {
                            item.clone()
                        }
                    })
                    .collect(),
            )
        } else if value.is_object() {
            preserve_known(&old, value)
        } else {
            value.clone()
        };
        out.insert(key.clone(), next);
    }
    Value::Object(out)
}

pub fn empty_raw() -> Value {
    Value::Object(Map::new())
}

pub fn safe_asset_path(path: &str) -> Result<&str> {
    ensure!(
        !path.is_empty()
            && !path.contains('\\')
            && !path.contains(':')
            && !path.contains('\0')
            && !path.starts_with('/'),
        "bad_asset_path"
    );
    ensure!(
        path.split('/').all(|p| !p.is_empty() && p != "." && p != ".."),
        "bad_asset_path"
    );
    ensure!(
        path == "config.yaml" || path.starts_with("providers/"),
        "unsupported_asset_path"
    );
    Ok(path)
}

pub fn decode_assets(profile: &Profile) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut assets = BTreeMap::new();
    let mut total = 0usize;
    for file in &profile.files {
        safe_asset_path(&file.path)?;
        let bytes = decode_file_content(&file.content_base64)?;
        ensure!(bytes.len() <= MAX_FILE_BYTES, "file_too_large");
        total = total.checked_add(bytes.len()).context("profile_too_large")?;
        ensure!(total <= MAX_PROFILE_BYTES, "profile_too_large");
        ensure!(
            assets.insert(file.path.clone(), bytes).is_none(),
            "duplicate_asset_path"
        );
    }
    ensure!(assets.contains_key("config.yaml"), "missing_config");
    Ok(assets)
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeferredReason {
    UnsupportedType,
    AgeDecryptionUnavailable,
    InvalidSnapshot,
    ServiceProviderSeedUnavailable,
}

pub fn apply_support(profile: &Profile, service_mode: bool) -> Result<(), DeferredReason> {
    if !matches!(profile.profile_type.as_str(), "File" | "Url" | "External") {
        return Err(DeferredReason::UnsupportedType);
    }
    if profile.age_secret_key.as_ref().is_some_and(|key| !key.is_empty()) {
        return Err(DeferredReason::AgeDecryptionUnavailable);
    }
    let assets = decode_assets(profile).map_err(|_| DeferredReason::InvalidSnapshot)?;
    let config: serde_yaml_ng::Value =
        serde_yaml_ng::from_slice(assets.get("config.yaml").ok_or(DeferredReason::InvalidSnapshot)?)
            .map_err(|_| DeferredReason::InvalidSnapshot)?;
    if !config.is_mapping() {
        return Err(DeferredReason::InvalidSnapshot);
    }
    let has_http_provider = ["proxy-providers", "rule-providers"].iter().any(|section| {
        config
            .get(*section)
            .and_then(serde_yaml_ng::Value::as_mapping)
            .is_some_and(|providers| {
                providers.values().any(|provider| {
                    provider.get("url").and_then(serde_yaml_ng::Value::as_str).is_some()
                        && provider
                            .get("type")
                            .and_then(serde_yaml_ng::Value::as_str)
                            .unwrap_or("http")
                            .eq_ignore_ascii_case("http")
                })
            })
    });
    if service_mode && has_http_provider {
        return Err(DeferredReason::ServiceProviderSeedUnavailable);
    }
    if profile.profile_type == "Url" {
        let url = reqwest::Url::parse(&profile.source).map_err(|_| DeferredReason::InvalidSnapshot)?;
        if !matches!(url.scheme(), "https" | "http") {
            return Err(DeferredReason::UnsupportedType);
        }
    }
    Ok(())
}
