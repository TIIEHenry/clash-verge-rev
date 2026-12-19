use anyhow::{Context as _, Result, bail, ensure};
use md5::{Digest as _, Md5};
use serde_yaml_ng::{Mapping, Value};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::Write as _,
    path::{Component, Path, PathBuf},
};

use crate::core::webdav_sync::models::{MAX_FILE_BYTES, MAX_PROFILE_BYTES};

pub(crate) const RUNTIME_PREFIX: &str = "webdav-sync/runtime";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

struct DeclaredProvider {
    section: &'static str,
    name: Value,
    kind: String,
    url: Option<String>,
    source: String,
    portable: String,
}

fn declarations(config: &Mapping) -> Result<Vec<DeclaredProvider>> {
    let mut declared = Vec::new();
    for (section, prefix) in [("proxy-providers", "proxies"), ("rule-providers", "rules")] {
        let Some(providers) = config.get(section).and_then(Value::as_mapping) else {
            continue;
        };
        for (name, provider) in providers {
            ensure!(name.as_str().is_some(), "invalid_provider_name");
            let Some(provider) = provider.as_mapping() else {
                continue;
            };
            let url = provider.get("url").and_then(Value::as_str).map(str::to_owned);
            let kind = provider.get("type").and_then(Value::as_str).unwrap_or("http");
            if !matches!(kind, "file" | "http") {
                continue;
            }
            let source = match provider
                .get("path")
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty())
            {
                Some(path) => relative_path(path)?,
                None => match &url {
                    Some(url) => format!("{prefix}/{}", hex(&Md5::digest(url.as_bytes()))),
                    None => continue,
                },
            };
            declared.push(DeclaredProvider {
                section,
                name: name.clone(),
                kind: kind.into(),
                url,
                portable: format!("providers/{source}"),
                source,
            });
        }
    }
    let mut owners = BTreeMap::new();
    for provider in &declared {
        if let Some((kind, url)) = owners.insert(&provider.portable, (&provider.kind, &provider.url)) {
            ensure!(
                kind == &provider.kind && url == &provider.url,
                "Ambiguous provider snapshot: different sources require separate provider paths"
            );
        }
    }
    Ok(declared)
}

fn relative_path(raw: &str) -> Result<String> {
    ensure!(
        !raw.is_empty() && !raw.contains(['\\', ':', '\0']) && !raw.starts_with('/'),
        "invalid_provider_path"
    );
    let mut parts = Vec::new();
    for part in raw.split('/') {
        match part {
            "." => {}
            "" | ".." => bail!("invalid_provider_path"),
            part => parts.push(part),
        }
    }
    ensure!(!parts.is_empty(), "invalid_provider_path");
    Ok(parts.join("/"))
}

fn regular_path(root: &Path, relative: &str) -> Result<PathBuf> {
    let relative = relative_path(relative)?;
    ensure!(
        !fs::symlink_metadata(root)?.file_type().is_symlink(),
        "symlink_provider_asset"
    );
    let root = fs::canonicalize(root)?;
    let mut path = root.clone();
    for component in Path::new(&relative).components() {
        ensure!(matches!(component, Component::Normal(_)), "invalid_provider_path");
        path.push(component);
        let metadata =
            fs::symlink_metadata(&path).with_context(|| format!("Provider asset is unavailable: {relative}"))?;
        ensure!(!metadata.file_type().is_symlink(), "symlink_provider_asset");
    }
    let canonical = fs::canonicalize(&path)?;
    ensure!(
        canonical.starts_with(&root) && canonical.is_file(),
        "invalid_provider_asset"
    );
    Ok(canonical)
}

fn check_asset_root(assets: &Path, app_root: &Path) -> Result<()> {
    let root = fs::canonicalize(app_root)?;
    ensure!(
        fs::canonicalize(assets)?.starts_with(&root),
        "provider_asset_outside_application"
    );
    let relative = assets
        .strip_prefix(app_root)
        .context("provider_asset_outside_application")?;
    let mut current = root;
    for component in relative.components() {
        ensure!(matches!(component, Component::Normal(_)), "invalid_provider_path");
        current.push(component);
        ensure!(
            !fs::symlink_metadata(&current)?.file_type().is_symlink(),
            "symlink_provider_asset"
        );
    }
    Ok(())
}

fn read_asset(root: &Path, relative: &str) -> Result<Vec<u8>> {
    let path = regular_path(root, relative)?;
    ensure!(
        fs::metadata(&path)?.len() <= MAX_FILE_BYTES as u64,
        "provider_asset_too_large"
    );
    let bytes = fs::read(path)?;
    ensure!(bytes.len() <= MAX_FILE_BYTES, "provider_asset_too_large");
    Ok(bytes)
}

fn check_total(files: &BTreeMap<String, Vec<u8>>) -> Result<()> {
    let size = files.values().try_fold(0usize, |total, bytes| {
        total.checked_add(bytes.len()).context("provider_assets_too_large")
    })?;
    ensure!(size <= MAX_PROFILE_BYTES, "provider_assets_too_large");
    Ok(())
}

fn provider_identity(provider: &DeclaredProvider) -> String {
    let mut hash = Sha256::new();
    for value in [
        provider.section,
        provider.name.as_str().unwrap_or_default(),
        &provider.kind,
        provider.url.as_deref().unwrap_or_default(),
        &provider.source,
    ] {
        hash.update(value.as_bytes());
        hash.update([0]);
    }
    hex(&hash.finalize())
}

fn source_unchanged(provider: &DeclaredProvider, current: &Mapping) -> bool {
    current.get("type").and_then(Value::as_str).unwrap_or("http") == provider.kind
        && current.get("url").and_then(Value::as_str) == provider.url.as_deref()
}

fn compatible_sources(previous: &Mapping, current: &Mapping) -> Result<()> {
    let previous = declarations(previous)?;
    for provider in declarations(current)? {
        ensure!(
            previous
                .iter()
                .any(|old| old.portable == provider.portable && provider_identity(old) == provider_identity(&provider)),
            "Synchronized provider source changed; acquire a snapshot for the new source before sharing or activating it"
        );
    }
    Ok(())
}

pub(crate) fn validate_provider_asset_sources(previous_yaml: &[u8], current_yaml: &[u8]) -> Result<()> {
    compatible_sources(
        &serde_yaml_ng::from_slice(previous_yaml)?,
        &serde_yaml_ng::from_slice(current_yaml)?,
    )
}

/// Collects existing desktop caches using Android's portable provider path convention.
pub(crate) fn collect_profile_provider_assets(
    config_yaml: &[u8],
    source_root: &Path,
) -> Result<Vec<(String, Vec<u8>)>> {
    let config: Mapping = serde_yaml_ng::from_slice(config_yaml)?;
    let mut files = BTreeMap::new();
    for provider in declarations(&config)? {
        let bytes = read_asset(source_root, &provider.source)?;
        if let Some(previous) = files.insert(provider.portable, bytes.clone()) {
            ensure!(previous == bytes, "provider_asset_collision");
        }
    }
    check_total(&files)?;
    Ok(files.into_iter().collect())
}

fn write_seed(root: &Path, relative: &str, bytes: &[u8]) -> Result<()> {
    let relative = relative_path(relative)?;
    let mut parent = fs::canonicalize(root)?;
    let path = Path::new(&relative);
    for component in path.parent().context("invalid_provider_path")?.components() {
        ensure!(matches!(component, Component::Normal(_)), "invalid_provider_path");
        parent.push(component);
        match fs::symlink_metadata(&parent) {
            Ok(metadata) => ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "invalid_provider_runtime_directory"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => fs::create_dir(&parent)?,
            Err(error) => return Err(error.into()),
        }
    }
    let target = parent.join(path.file_name().context("invalid_provider_path")?);
    if target.exists() {
        read_asset(root, &relative)?;
        return Ok(());
    }
    let temporary = target.with_extension("seed-tmp");
    if let Ok(metadata) = fs::symlink_metadata(&temporary) {
        ensure!(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "invalid_provider_seed_file"
        );
        fs::remove_file(&temporary)?;
    }
    let result = (|| {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        match fs::hard_link(&temporary, &target) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error.into()),
        }
    })();
    let _ = fs::remove_file(temporary);
    result
}

/// Projects shared providers after enhancement without changing shared YAML or asset bytes.
pub(crate) fn project_profile_providers(
    original: &Mapping,
    runtime: &mut Mapping,
    assets: &Path,
    app_root: &Path,
    uuid: &str,
) -> Result<()> {
    check_asset_root(assets, app_root)?;
    ensure!(
        !uuid.is_empty()
            && uuid
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "invalid_sync_id"
    );
    let provenance: Mapping = serde_yaml_ng::from_slice(&read_asset(assets, "config.yaml")?)?;
    compatible_sources(&provenance, original)?;
    let mut files = BTreeMap::new();
    for provider in declarations(original)? {
        let Some(current) = runtime
            .get_mut(provider.section)
            .and_then(Value::as_mapping_mut)
            .and_then(|providers| providers.get_mut(&provider.name))
            .and_then(Value::as_mapping_mut)
        else {
            continue;
        };
        let original_path = original[provider.section][&provider.name].get("path");
        if !source_unchanged(&provider, current) || current.get("path") != original_path {
            continue;
        }
        let bytes = read_asset(assets, &provider.portable)?;
        let destination = format!(
            "{RUNTIME_PREFIX}/{uuid}/{}/{}/{}",
            provider_identity(&provider),
            hex(&Sha256::digest(&bytes)),
            provider.portable
        );
        files.insert(provider.portable.clone(), bytes.clone());
        check_total(&files)?;
        write_seed(app_root, &destination, &bytes)?;
        current.insert("path".into(), Value::String(destination));
    }
    Ok(())
}

/// Reads only providers still owned by the original shared declaration, excluding script additions.
pub(crate) fn collect_projected_provider_assets(
    config_yaml: &[u8],
    runtime: &Mapping,
    assets: &Path,
    app_root: &Path,
    uuid: &str,
) -> Result<Vec<(String, Vec<u8>)>> {
    check_asset_root(assets, app_root)?;
    let config: Mapping = serde_yaml_ng::from_slice(config_yaml)?;
    let provenance: Mapping = serde_yaml_ng::from_slice(&read_asset(assets, "config.yaml")?)?;
    compatible_sources(&provenance, &config)?;
    let mut files = BTreeMap::new();
    for provider in declarations(&config)? {
        let Some(current) = runtime
            .get(provider.section)
            .and_then(Value::as_mapping)
            .and_then(|providers| providers.get(&provider.name))
            .and_then(Value::as_mapping)
        else {
            continue;
        };
        if !source_unchanged(&provider, current) {
            continue;
        }
        let Some(path) = current.get("path").and_then(Value::as_str) else {
            continue;
        };
        let prefix = format!("{RUNTIME_PREFIX}/{uuid}/{}/", provider_identity(&provider));
        let Some(tail) = path.strip_prefix(&prefix) else {
            continue;
        };
        let Some((version, portable)) = tail.split_once('/') else {
            continue;
        };
        if version.len() != 64 || !version.bytes().all(|byte| byte.is_ascii_hexdigit()) || portable != provider.portable
        {
            continue;
        }
        let bytes = read_asset(app_root, path)?;
        if bytes != read_asset(assets, &provider.portable)? {
            files.insert(provider.portable, bytes);
        }
    }
    check_total(&files)?;
    Ok(files.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires WEBDAV_MIHOMO_SMOKE_BINARY pointing to a native mihomo executable"]
    async fn native_sidecar_loads_the_seeded_http_provider_offline() -> Result<()> {
        use std::{
            net::TcpListener,
            process::{Child, Command, Stdio},
            time::Duration,
        };
        struct ChildGuard(Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let binary =
            std::env::var_os("WEBDAV_MIHOMO_SMOKE_BINARY").context("WEBDAV_MIHOMO_SMOKE_BINARY is required")?;
        let controller = TcpListener::bind("127.0.0.1:0")?;
        let controller_port = controller.local_addr()?.port();
        let unavailable = TcpListener::bind("127.0.0.1:0")?;
        let unavailable_port = unavailable.local_addr()?.port();
        let root = std::env::temp_dir().join(format!("verge-native-provider-{}", std::process::id()));
        let assets = root.join("profiles/webdav-sync/native");
        fs::create_dir_all(assets.join("providers/providers"))?;
        let source = format!(
            "mixed-port: 0\nmode: rule\nlog-level: warning\nexternal-controller: 127.0.0.1:{controller_port}\ntun:\n  enable: false\ndns:\n  enable: false\nproxy-providers:\n  offline:\n    type: http\n    url: http://127.0.0.1:{unavailable_port}/unavailable.yaml\n    path: providers/offline.yaml\n    interval: 86400\nproxy-groups:\n  - name: Shared\n    type: select\n    use: [offline]\nrules: [\"MATCH,DIRECT\"]\n"
        );
        let seed = b"proxies:\n  - name: OfflineSeed\n    type: http\n    server: 127.0.0.1\n    port: 9\n";
        fs::write(assets.join("config.yaml"), &source)?;
        fs::write(assets.join("providers/providers/offline.yaml"), seed)?;
        let original: Mapping = serde_yaml_ng::from_str(&source)?;
        let mut runtime = original.clone();
        project_profile_providers(&original, &mut runtime, &assets, &root, "native")?;
        let config = root.join("runtime.yaml");
        fs::write(&config, serde_yaml_ng::to_string(&runtime)?)?;
        let log = fs::File::create(root.join("native.log"))?;
        drop(controller);
        drop(unavailable);
        let mut child = ChildGuard(
            Command::new(&binary)
                .args(["-d"])
                .arg(&root)
                .arg("-f")
                .arg(&config)
                .stdout(Stdio::from(log.try_clone()?))
                .stderr(Stdio::from(log))
                .spawn()?,
        );
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(300))
            .build()?;
        let mut loaded = None;
        for _ in 0..40 {
            if child.0.try_wait()?.is_some() {
                break;
            }
            if let Ok(response) = client
                .get(format!("http://127.0.0.1:{controller_port}/providers/proxies/offline"))
                .send()
                .await
                && let Ok(provider) = response.json::<serde_json::Value>().await
                && provider
                    .get("proxies")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|proxies| proxies.iter().any(|proxy| proxy["name"] == "OfflineSeed"))
            {
                loaded = Some(provider);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let provider = loaded.with_context(|| {
            format!(
                "Native provider was not usable offline: {}",
                fs::read_to_string(root.join("native.log")).unwrap_or_default()
            )
        })?;
        assert_eq!(provider["vehicleType"], "HTTP");
        assert_eq!(fs::read(assets.join("config.yaml"))?, source.as_bytes());
        assert_eq!(fs::read(assets.join("providers/providers/offline.yaml"))?, seed);
        eprintln!(
            "Native HTTP provider loaded OfflineSeed from the synchronized snapshot; source bytes were preserved"
        );
        drop(child);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn offline_projection_preserves_source_and_only_reads_declared_identity() -> Result<()> {
        let root = std::env::temp_dir().join(format!("verge-provider-projection-{}", std::process::id()));
        let assets = root.join("profiles/shared");
        fs::create_dir_all(assets.join("providers/providers"))?;
        let source = b"proxy-providers:\n  source:\n    type: http\n    url: https://example.com/p\n    path: ./providers/p.yaml\n";
        fs::write(assets.join("config.yaml"), source)?;
        fs::write(assets.join("providers/providers/p.yaml"), b"proxies: []\n")?;
        let original: Mapping = serde_yaml_ng::from_slice(source)?;
        let mut runtime = original.clone();
        project_profile_providers(&original, &mut runtime, &assets, &root, "shared")?;
        let path = runtime["proxy-providers"]["source"]["path"]
            .as_str()
            .context("missing path")?;
        assert_eq!(fs::read(root.join(path))?, b"proxies: []\n");
        assert_eq!(fs::read(assets.join("config.yaml"))?, source);
        fs::write(root.join(path), b"proxies: [updated]\n")?;
        assert_eq!(
            collect_projected_provider_assets(source, &runtime, &assets, &root, "shared")?,
            vec![("providers/providers/p.yaml".into(), b"proxies: [updated]\n".to_vec())]
        );
        runtime["proxy-providers"]["source"]["url"] = Value::String("https://another.example/p".into());
        assert!(collect_projected_provider_assets(source, &runtime, &assets, &root, "shared")?.is_empty());
        let changed = b"proxy-providers:\n  source:\n    type: http\n    url: https://another.example/p\n    path: ./providers/p.yaml\n";
        assert!(validate_provider_asset_sources(source, changed).is_err());
        let changed: Mapping = serde_yaml_ng::from_slice(changed)?;
        assert!(project_profile_providers(&changed, &mut changed.clone(), &assets, &root, "shared").is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn portable_paths_match_mihomo_md5_defaults_and_reject_escapes() -> Result<()> {
        let config: Mapping = serde_yaml_ng::from_str(
            "rule-providers:\n  automatic:\n    type: http\n    url: https://example.com/r.yaml\n",
        )?;
        assert_eq!(
            declarations(&config)?[0].portable,
            "providers/rules/43b3ef16c7940de6708ab9064ef0e71e"
        );
        for path in [
            "../outside",
            "/outside",
            "C:/outside",
            "\\\\server/share",
            "providers/../outside",
        ] {
            assert!(relative_path(path).is_err());
        }
        let collision: Mapping = serde_yaml_ng::from_str(
            "proxy-providers:\n  a:\n    type: http\n    url: https://one.example/p\n    path: shared.yaml\n  b:\n    type: http\n    url: https://two.example/p\n    path: shared.yaml\n",
        )?;
        assert!(declarations(&collision).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn provider_symlinks_are_not_read() -> Result<()> {
        let root = std::env::temp_dir().join(format!("verge-provider-symlink-{}", std::process::id()));
        fs::create_dir_all(&root)?;
        fs::write(root.join("outside"), b"private")?;
        std::os::unix::fs::symlink(root.join("outside"), root.join("linked"))?;
        assert!(read_asset(&root, "linked").is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
