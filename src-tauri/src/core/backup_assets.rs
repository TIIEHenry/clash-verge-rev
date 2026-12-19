use crate::{
    config::webdav_sync::PortableBinding,
    core::webdav_sync::models::{MAX_FILE_BYTES, MAX_PROFILE_BYTES, MAX_WIRE_BYTES},
};
use anyhow::{Context as _, Result, ensure};
use clash_verge_backup_archive::BackupWriter;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
};
use zip::ZipArchive;

pub(crate) const BINDINGS_FILE: &str = "profiles/webdav-sync-bindings.json";
const MAX_BACKUP_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_BACKUP_ENTRIES: usize = 10_000;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PortableManifest {
    version: u32,
    bindings: Vec<PortableBinding>,
}

fn validate_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "Invalid portable profile identity"
    );
    Ok(())
}

fn path_parts(name: &str) -> Result<Vec<&str>> {
    ensure!(
        !name.is_empty() && !name.starts_with('/') && !name.contains(['\\', ':', '\0']),
        "Invalid backup entry path"
    );
    let name = name.strip_suffix('/').unwrap_or(name);
    let parts: Vec<_> = name.split('/').collect();
    ensure!(
        parts
            .iter()
            .all(|part| !part.is_empty() && *part != "." && *part != ".."),
        "Invalid backup entry path"
    );
    Ok(parts)
}

fn portable_entry(name: &str) -> Result<()> {
    let parts = path_parts(name)?;
    if parts.len() == 1 {
        ensure!(
            matches!(
                parts[0],
                "config.yaml" | "verge.yaml" | "profiles.yaml" | "dns_config.yaml" | "profiles"
            ),
            "Backup contains private or unsupported application state"
        );
    } else {
        ensure!(parts[0] == "profiles", "Backup contains private synchronization state");
        if parts[1] == "webdav-sync" {
            if parts.len() >= 3 {
                validate_id(parts[2])?;
            }
            if parts.len() >= 4 {
                ensure!(
                    (parts.len() == 4 && matches!(parts[3], "profile.json" | "config.yaml")) || parts[3] == "providers",
                    "Backup contains non-portable synchronization state"
                );
            }
        } else {
            ensure!(parts.len() == 2, "Backup contains unsupported nested profile assets");
        }
    }
    Ok(())
}

fn regular_file(root: &Path, relative: &str) -> Result<PathBuf> {
    ensure!(
        !fs::symlink_metadata(root)?.file_type().is_symlink(),
        "Backup assets cannot contain symbolic links"
    );
    let root = fs::canonicalize(root)?;
    let mut current = root.clone();
    for part in path_parts(relative)? {
        current.push(part);
        let metadata = fs::symlink_metadata(&current)?;
        ensure!(
            !metadata.file_type().is_symlink(),
            "Backup assets cannot contain symbolic links"
        );
    }
    ensure!(
        current.is_file() && fs::canonicalize(&current)?.starts_with(root),
        "Invalid backup asset"
    );
    Ok(current)
}

pub(crate) fn append_sync_assets<W: Write + Seek>(
    archive: &mut BackupWriter<W>,
    profiles_root: &Path,
    bindings: Vec<PortableBinding>,
) -> Result<()> {
    let mut uuids = HashSet::new();
    let mut uids = HashSet::new();
    for binding in &bindings {
        validate_id(&binding.uid)?;
        validate_id(&binding.sync_uuid)?;
        ensure!(
            uids.insert(&binding.uid) && uuids.insert(&binding.sync_uuid),
            "Ambiguous portable profile association"
        );
        let prefix = format!("webdav-sync/{}", binding.sync_uuid);
        let mut files = vec![format!("{prefix}/profile.json"), format!("{prefix}/config.yaml")];
        let providers = profiles_root.join(&prefix).join("providers");
        let mut pending = vec![providers];
        while let Some(directory) = pending.pop() {
            match fs::symlink_metadata(&directory) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
                Ok(metadata) => ensure!(
                    metadata.is_dir() && !metadata.file_type().is_symlink(),
                    "Invalid backup provider directory"
                ),
            }
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                let metadata = entry.file_type()?;
                ensure!(!metadata.is_symlink(), "Backup assets cannot contain symbolic links");
                if metadata.is_dir() {
                    pending.push(entry.path());
                } else {
                    ensure!(metadata.is_file(), "Invalid backup provider asset");
                    files.push(
                        entry
                            .path()
                            .strip_prefix(profiles_root)?
                            .to_str()
                            .context("Invalid backup asset encoding")?
                            .replace('\\', "/"),
                    );
                }
            }
        }
        let mut total = 0usize;
        files.sort();
        for relative in files {
            let path = regular_file(profiles_root, &relative)?;
            let limit = if relative.ends_with("/profile.json") {
                MAX_WIRE_BYTES
            } else {
                MAX_FILE_BYTES
            };
            ensure!(
                fs::metadata(&path)?.len() <= limit as u64,
                "Backup profile asset is too large"
            );
            let bytes = fs::read(path)?;
            ensure!(bytes.len() <= limit, "Backup profile asset is too large");
            if !relative.ends_with("/profile.json") {
                total = total.checked_add(bytes.len()).context("Backup profile is too large")?;
                ensure!(total <= MAX_PROFILE_BYTES, "Backup profile is too large");
            }
            archive.start_file(&format!("profiles/{relative}"))?.write_all(&bytes)?;
        }
    }
    serde_json::to_writer(
        archive.start_file(BINDINGS_FILE)?,
        &PortableManifest { version: 1, bindings },
    )?;
    Ok(())
}

fn safe_destination(root: &Path, name: &str, directory: bool) -> Result<PathBuf> {
    let parts = path_parts(name)?;
    let mut destination = root.to_path_buf();
    for (index, part) in parts.iter().enumerate() {
        destination.push(part);
        let is_directory = index + 1 < parts.len() || directory;
        match fs::symlink_metadata(&destination) {
            Ok(metadata) => ensure!(
                !metadata.file_type().is_symlink()
                    && if is_directory {
                        metadata.is_dir()
                    } else {
                        metadata.is_file()
                    },
                "Restore destination contains an incompatible file or symbolic link"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if is_directory {
                    fs::create_dir(&destination)?;
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(destination)
}

fn inspect_backup<R: Read + Seek>(zip: &mut ZipArchive<R>) -> Result<Option<Vec<PortableBinding>>> {
    ensure!(zip.len() <= MAX_BACKUP_ENTRIES, "Backup contains too many files");
    let mut seen = HashSet::new();
    let mut total = 0u64;
    let mut manifest = None;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index)?;
        let name = entry.name()?.into_owned();
        portable_entry(&name)?;
        ensure!(
            entry.enclosed_name().is_some() && seen.insert(name.trim_end_matches('/').to_lowercase()),
            "Invalid or duplicated backup entry"
        );
        ensure!(
            entry.unix_mode().is_none_or(|mode| mode & 0o170000 != 0o120000),
            "Backup cannot contain symbolic links"
        );
        total = total.checked_add(entry.size()).context("Backup is too large")?;
        ensure!(
            total <= MAX_BACKUP_BYTES && entry.size() <= MAX_WIRE_BYTES as u64,
            "Backup is too large"
        );
        if name == BINDINGS_FILE {
            ensure!(
                entry.size() <= MAX_FILE_BYTES as u64,
                "Backup associations are too large"
            );
            let parsed: PortableManifest = serde_json::from_reader(&mut entry)?;
            ensure!(parsed.version == 1, "Unsupported portable backup version");
            let mut uids = HashSet::new();
            let mut uuids = HashSet::new();
            for binding in &parsed.bindings {
                validate_id(&binding.uid)?;
                validate_id(&binding.sync_uuid)?;
                ensure!(
                    uids.insert(&binding.uid) && uuids.insert(&binding.sync_uuid),
                    "Ambiguous portable profile association"
                );
            }
            manifest = Some(parsed.bindings);
        }
    }
    if let Some(bindings) = &manifest {
        for binding in bindings {
            for file in ["profile.json", "config.yaml"] {
                ensure!(
                    seen.contains(&format!("profiles/webdav-sync/{}/{file}", binding.sync_uuid).to_lowercase()),
                    "Portable association has no matching archived source assets"
                );
            }
        }
    }
    Ok(manifest)
}

pub(crate) fn validate_portable_backup<R: Read + Seek>(zip: &mut ZipArchive<R>, root: &Path) -> Result<()> {
    inspect_backup(zip)?;
    if !root.exists() {
        return Ok(());
    }
    let root = fs::canonicalize(root)?;
    for index in 0..zip.len() {
        let entry = zip.by_index(index)?;
        let name = entry.name()?.into_owned();
        let parts = path_parts(&name)?;
        let mut target = root.clone();
        for (position, part) in parts.iter().enumerate() {
            target.push(part);
            let is_directory = position + 1 < parts.len() || entry.is_dir();
            match fs::symlink_metadata(&target) {
                Ok(metadata) => ensure!(
                    !metadata.file_type().is_symlink()
                        && if is_directory {
                            metadata.is_dir()
                        } else {
                            metadata.is_file()
                        },
                    "Restore destination contains an incompatible file or symbolic link"
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

pub(crate) fn extract_portable_backup<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    root: &Path,
) -> Result<Option<Vec<PortableBinding>>> {
    validate_portable_backup(zip, root)?;
    let manifest = inspect_backup(zip)?;
    fs::create_dir_all(root)?;
    let root = fs::canonicalize(root)?;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index)?;
        let name = entry.name()?.into_owned();
        let target = safe_destination(&root, &name, entry.is_dir())?;
        if entry.is_dir() {
            continue;
        }
        let temporary = target.with_extension("restore-tmp");
        let mut output = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
        let copied = std::io::copy(&mut (&mut entry).take(MAX_WIRE_BYTES as u64 + 1), &mut output)?;
        ensure!(copied <= MAX_WIRE_BYTES as u64, "Backup entry is too large");
        output.sync_all()?;
        drop(output);
        fs::rename(&temporary, target)?;
    }
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use zip::{ZipWriter, write::SimpleFileOptions};

    #[test]
    fn restore_rejects_device_credentials_and_traversal_before_writing() -> Result<()> {
        for name in [
            "webdav-sync/device.json",
            "webdav-sync/settings.json",
            "profiles/webdav-sync/id/state.json",
            "profiles/../verge.yaml",
        ] {
            let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
            zip.start_file(name, SimpleFileOptions::default())?;
            zip.write_all(b"private")?;
            let mut zip = ZipArchive::new(zip.finish()?)?;
            let root = std::env::temp_dir().join(format!("verge-private-restore-{}", std::process::id()));
            assert!(extract_portable_backup(&mut zip, &root).is_err());
            assert!(!root.exists());
        }
        Ok(())
    }

    #[test]
    fn portable_backup_keeps_nested_assets_and_only_binding_ids() -> Result<()> {
        let root = std::env::temp_dir().join(format!("verge-portable-backup-{}", std::process::id()));
        fs::create_dir_all(root.join("webdav-sync/shared/providers/rules"))?;
        fs::write(root.join("webdav-sync/shared/config.yaml"), b"rules: []\n")?;
        fs::write(root.join("webdav-sync/shared/profile.json"), b"{}")?;
        fs::write(root.join("webdav-sync/shared/providers/rules/r.yaml"), b"payload: []\n")?;
        fs::write(root.join("webdav-sync/shared/state.json"), b"private")?;
        let mut zip = BackupWriter::new(Cursor::new(Vec::new()))?;
        append_sync_assets(
            &mut zip,
            &root,
            vec![PortableBinding {
                uid: "local".into(),
                sync_uuid: "shared".into(),
            }],
        )?;
        let mut zip = ZipArchive::new(zip.finish()?)?;
        let names: Vec<_> = zip
            .file_names()
            .map(|name| name.map(|name| name.into_owned()))
            .collect::<zip::result::ZipResult<_>>()?;
        assert!(names.contains(&"profiles/webdav-sync/shared/providers/rules/r.yaml".into()));
        assert!(!names.iter().any(|name| name.contains("state.json")));
        let mut manifest = String::new();
        zip.by_name(BINDINGS_FILE)?.read_to_string(&mut manifest)?;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&manifest)?,
            serde_json::json!({"version":1,"bindings":[{"uid":"local","syncUuid":"shared"}]})
        );
        let restored = root.join("restored");
        assert!(extract_portable_backup(&mut zip, &restored)?.is_some());
        assert_eq!(
            fs::read(restored.join("profiles/webdav-sync/shared/providers/rules/r.yaml"))?,
            b"payload: []\n"
        );
        let mut missing = ZipWriter::new(Cursor::new(Vec::new()));
        missing.start_file(BINDINGS_FILE, SimpleFileOptions::default())?;
        missing.write_all(manifest.as_bytes())?;
        let mut missing = ZipArchive::new(missing.finish()?)?;
        assert!(validate_portable_backup(&mut missing, &restored).is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
