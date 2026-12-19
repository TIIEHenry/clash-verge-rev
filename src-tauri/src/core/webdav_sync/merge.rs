use super::{
    hash::{compare_profiles, compare_usage, normalize_source, utf16_cmp},
    models::{Profile, TOMBSTONE_TTL_MS, Tombstone, Usage},
};
use anyhow::{Context as _, Result, ensure};
use std::collections::{BTreeMap, BTreeSet};

pub fn profile_identity(p: &Profile) -> String {
    let source = normalize_source(&p.source);
    if matches!(p.profile_type.as_str(), "Url" | "External") && !source.is_empty() {
        format!("src:{source}")
    } else {
        format!("id:{}", p.uuid)
    }
}

fn tombstone_key(t: &Tombstone) -> String {
    let source = normalize_source(&t.source);
    if matches!(t.profile_type.as_str(), "Url" | "External") && !source.is_empty() {
        format!("src:{source}")
    } else {
        format!("id:{}", t.uuid)
    }
}

pub fn matches_tombstone(t: &Tombstone, p: &Profile) -> bool {
    if !t.uuid.trim().is_empty() && t.uuid == p.uuid {
        return true;
    }
    if !matches!(p.profile_type.as_str(), "Url" | "External") {
        return false;
    }
    let source = normalize_source(&p.source);
    !source.is_empty()
        && normalize_source(&t.source) == source
        && (t.profile_type.trim().is_empty() || matches!(t.profile_type.as_str(), "Url" | "External"))
}

pub const fn tombstone_beats(t: &Tombstone, p: &Profile) -> bool {
    if t.rev != p.sync_rev {
        t.rev > p.sync_rev
    } else {
        t.deleted_at >= p.updated_at
    }
}

pub fn merge_tombstones(items: impl IntoIterator<Item = Tombstone>, now: i64) -> Vec<Tombstone> {
    let mut kept = BTreeMap::<String, Tombstone>::new();
    for t in items {
        if t.deleted_at <= 0 || i128::from(now) - i128::from(t.deleted_at) > i128::from(TOMBSTONE_TTL_MS) {
            continue;
        }
        let key = tombstone_key(&t);
        let replace = kept
            .get(&key)
            .is_none_or(|old| (t.rev, t.deleted_at) > (old.rev, old.deleted_at));
        if replace {
            kept.insert(key, t);
        }
    }
    kept.into_values().collect()
}

#[derive(Debug)]
pub struct MergeResult {
    pub profiles: Vec<Profile>,
    pub usage: Vec<Usage>,
    pub tombstones: Vec<Tombstone>,
    pub aliases: BTreeMap<String, String>,
}

pub fn merge_profiles(
    local: &[Profile],
    remote: &[Profile],
    local_usage: &[Usage],
    remote_usage: &[Usage],
    local_tombstones: &[Tombstone],
    remote_tombstones: &[Tombstone],
    now: i64,
) -> Result<MergeResult> {
    let mut identity_by_uuid = BTreeMap::new();
    let mut grouped = BTreeMap::<String, Vec<&Profile>>::new();
    for p in local.iter().chain(remote) {
        let identity = profile_identity(p);
        if let Some(previous) = identity_by_uuid.insert(p.uuid.clone(), identity.clone()) {
            ensure!(previous == identity, "identity_conflict");
        }
        grouped.entry(identity).or_default().push(p);
    }
    let mut tombstones = merge_tombstones(local_tombstones.iter().chain(remote_tombstones).cloned(), now);
    let mut profiles = vec![];
    let mut usage = vec![];
    let mut aliases = BTreeMap::new();
    for (identity, all) in grouped {
        // UUID selection precedes conflict ranking and considers remote aliases first.
        let remote_candidates: Vec<_> = remote.iter().filter(|p| profile_identity(p) == identity).collect();
        let representative = if remote_candidates.is_empty() {
            &all
        } else {
            &remote_candidates
        }
        .iter()
        .max_by(|a, b| {
            a.updated_at
                .cmp(&b.updated_at)
                .then_with(|| utf16_cmp(&a.uuid, &b.uuid))
        })
        .context("empty_identity_group")?;
        let mut winner = (*all
            .iter()
            .copied()
            .reduce(|left, right| {
                if compare_profiles(right, left).is_gt() {
                    right
                } else {
                    left
                }
            })
            .context("empty_identity_group")?)
        .clone();
        winner.uuid = representative.uuid.clone();
        if let Some(created) = all.iter().map(|p| p.created_at).filter(|at| *at > 0).min() {
            winner.created_at = created;
        }
        for p in &all {
            aliases.insert(p.uuid.clone(), winner.uuid.clone());
        }
        let matched = |t: &Tombstone| all.iter().any(|p| matches_tombstone(t, p));
        if let Some(t) = tombstones
            .iter()
            .filter(|t| matched(t))
            .max_by_key(|t| (t.rev, t.deleted_at))
        {
            if tombstone_beats(t, &winner) {
                continue;
            }
            tombstones.retain(|t| !matched(t));
        }
        let uuids: BTreeSet<_> = all.iter().map(|p| p.uuid.as_str()).collect();
        let explicit: Vec<_> = local_usage
            .iter()
            .chain(remote_usage)
            .filter(|u| uuids.contains(u.uuid.as_str()))
            .collect();
        let fallback: Vec<_> = all
            .iter()
            .filter(|p| !explicit.iter().any(|u| u.uuid == p.uuid))
            .map(|p| Usage::from(*p))
            .collect();
        let mut best = explicit
            .into_iter()
            .chain(fallback.iter())
            .max_by(|a, b| compare_usage(a, b))
            .context("missing_usage")?
            .clone();
        best.uuid = winner.uuid.clone();
        winner.upload = best.upload;
        winner.download = best.download;
        winner.total = best.total;
        winner.expire = best.expire;
        profiles.push(winner);
        usage.push(best);
    }
    profiles.sort_by(|a, b| utf16_cmp(&a.uuid, &b.uuid));
    usage.sort_by(|a, b| utf16_cmp(&a.uuid, &b.uuid));
    tombstones.sort_by(|a, b| utf16_cmp(&a.uuid, &b.uuid));
    Ok(MergeResult {
        profiles,
        usage,
        tombstones,
        aliases,
    })
}

pub fn merge_usage(local: &[Usage], remote: &[Usage]) -> Vec<Usage> {
    let mut out = BTreeMap::<String, Usage>::new();
    for u in local.iter().chain(remote) {
        if out.get(&u.uuid).is_none_or(|old| compare_usage(u, old).is_gt()) {
            out.insert(u.uuid.clone(), u.clone());
        }
    }
    let mut out: Vec<_> = out.into_values().collect();
    out.sort_by(|a, b| utf16_cmp(&a.uuid, &b.uuid));
    out
}

pub struct IdentityChange {
    pub profile: Profile,
    pub tombstone: Tombstone,
}

pub fn plan_identity_change(
    previous: &Profile,
    next: &Profile,
    new_uuid: &str,
    writer: &str,
    now: i64,
) -> Result<Option<IdentityChange>> {
    let mut projected = next.clone();
    projected.uuid = previous.uuid.clone();
    if profile_identity(previous) == profile_identity(&projected) {
        return Ok(None);
    }
    ensure!(
        !new_uuid.trim().is_empty() && new_uuid != previous.uuid,
        "identity_conflict"
    );
    let rev = previous
        .sync_rev
        .max(next.sync_rev)
        .checked_add(1)
        .context("bad_revision")?;
    let at = now.max(previous.updated_at).max(next.updated_at);
    projected.uuid = new_uuid.into();
    projected.sync_rev = rev;
    projected.updated_at = at;
    projected.writer_id = writer.into();
    Ok(Some(IdentityChange {
        profile: projected,
        tombstone: Tombstone {
            uuid: previous.uuid.clone(),
            source: previous.source.clone(),
            profile_type: previous.profile_type.clone(),
            deleted_at: at,
            rev: previous.sync_rev,
            writer_id: writer.into(),
        },
    }))
}
