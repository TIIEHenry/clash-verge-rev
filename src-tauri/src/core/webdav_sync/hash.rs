use super::models::{Profile, ProfileFile, Usage};
use sha2::{Digest as _, Sha256};
use std::cmp::Ordering;

pub fn utf16_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

pub fn normalize_source(source: &str) -> &str {
    source
        .trim_matches(|c| {
            matches!(c, '\u{0009}'..='\u{000d}' | '\u{001c}'..='\u{0020}'
        | '\u{00a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}'
        | '\u{202f}' | '\u{205f}' | '\u{3000}')
        })
        .trim_end_matches('/')
}

pub fn sha256(bytes: impl AsRef<[u8]>) -> String {
    hex(&Sha256::digest(bytes.as_ref()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn files_fingerprint(files: &[ProfileFile]) -> String {
    let mut files: Vec<_> = files.iter().collect();
    files.sort_by(|a, b| utf16_cmp(&a.path, &b.path));
    let mut digest = Sha256::new();
    for file in files {
        digest.update(file.path.as_bytes());
        digest.update([0]);
        digest.update(file.content_base64.as_bytes());
        digest.update([0]);
    }
    hex(&digest.finalize())
}

pub fn content_hash(p: &Profile) -> String {
    sha256(
        [
            p.name.as_str(),
            p.profile_type.as_str(),
            normalize_source(&p.source),
            &p.interval.to_string(),
            p.age_secret_key.as_deref().unwrap_or_default(),
            &files_fingerprint(&p.files),
        ]
        .join("\0"),
    )
}

pub fn body_fingerprint(p: &Profile) -> String {
    sha256(
        [
            content_hash(p),
            p.sync_rev.to_string(),
            p.writer_id.clone(),
            p.updated_at.to_string(),
        ]
        .join("\0"),
    )
}

pub fn usage_hash(p: &Usage) -> String {
    sha256(
        [p.upload, p.download, p.total, p.expire]
            .map(|v| v.to_string())
            .join("\0"),
    )
}

pub fn compare_profiles(a: &Profile, b: &Profile) -> Ordering {
    a.sync_rev
        .cmp(&b.sync_rev)
        .then(a.updated_at.cmp(&b.updated_at))
        .then_with(|| utf16_cmp(&a.writer_id, &b.writer_id))
        .then_with(|| content_hash(a).cmp(&content_hash(b)))
}

pub fn compare_usage(a: &Usage, b: &Usage) -> Ordering {
    a.updated_at
        .cmp(&b.updated_at)
        .then_with(|| utf16_cmp(&a.writer_id, &b.writer_id))
        .then_with(|| usage_hash(a).cmp(&usage_hash(b)))
}
