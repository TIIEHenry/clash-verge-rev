use super::{WebdavSyncReport, get_webdav_sync_settings, get_webdav_sync_status};
use crate::{
    core::notification::{FrontendEvent, NotificationSystem},
    process::AsyncHandler,
};
use anyhow::{Context as _, Result};
use clash_verge_logging::{Type, logging};
use std::{
    collections::BTreeMap,
    future::Future,
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Mutex, Notify},
    time::Instant,
};

const PUSH_DEBOUNCE: Duration = Duration::from_secs(8);
const PULL_INTERVAL: Duration = Duration::from_secs(15 * 60);

#[derive(Default)]
struct Scheduler {
    started: AtomicBool,
    exiting: AtomicBool,
    restoring: AtomicBool,
    restore_failed: AtomicBool,
    runtime_retry: AtomicBool,
    generation: AtomicU64,
    changes: AtomicU64,
    changed: Notify,
    restore_lock: Mutex<()>,
}

fn scheduler() -> &'static Scheduler {
    static SCHEDULER: OnceLock<Scheduler> = OnceLock::new();
    SCHEDULER.get_or_init(Scheduler::default)
}

pub fn start() {
    let state = scheduler();
    if !state.started.swap(true, Ordering::AcqRel) {
        AsyncHandler::spawn(move || async { Box::pin(run()).await });
    }
}

/// Called only after the source change and its dirty revision are durable.
pub fn wake() {
    let state = scheduler();
    state.changes.fetch_add(1, Ordering::AcqRel);
    state.changed.notify_one();
}

pub fn settings_changed() {
    let state = scheduler();
    state.generation.fetch_add(1, Ordering::AcqRel);
    state.changed.notify_one();
}

/// A manual save succeeded, but the current runtime still needs a pure-pull retry.
pub fn retry_runtime() {
    let state = scheduler();
    state.runtime_retry.store(true, Ordering::Release);
    state.changed.notify_one();
}

pub fn stop() {
    pause_runner();
    AsyncHandler::spawn(move || async { cancel_for_exit().await });
}

pub async fn suspend() {
    pause_runner();
    cancel_for_exit().await;
}

fn pause_runner() {
    let state = scheduler();
    state.exiting.store(true, Ordering::Release);
    state.generation.fetch_add(1, Ordering::AcqRel);
    state.changed.notify_one();
}

async fn cancel_for_exit() {
    if let Err(error) = super::cancel_webdav_sync().await {
        logging!(warn, Type::Config, "Failed to stop WebDAV sync: {error:#}");
    }
}

pub fn resume() {
    let state = scheduler();
    state.exiting.store(false, Ordering::Release);
    state.generation.fetch_add(1, Ordering::AcqRel);
    state.changed.notify_one();
}

pub fn is_paused() -> bool {
    let state = scheduler();
    state.exiting.load(Ordering::Acquire)
        || state.restoring.load(Ordering::Acquire)
        || state.restore_failed.load(Ordering::Acquire)
}

pub async fn notify_status() {
    match get_webdav_sync_status().await {
        Ok(status) => emit_status(status),
        Err(error) => logging!(warn, Type::Config, "Failed to read WebDAV sync status: {error:#}"),
    }
}

pub async fn run_notified<T>(operation: impl Future<Output = Result<T>>) -> Result<T> {
    if let Ok(mut status) = get_webdav_sync_status().await {
        status.busy = true;
        emit_status(status);
    }
    let result = operation.await;
    notify_status().await;
    result
}

fn emit_status(status: super::WebdavSyncStatus) {
    if let Some(app_handle) = crate::APP_HANDLE.get() {
        NotificationSystem::send_event(app_handle.clone(), FrontendEvent::WebdavSyncStatusChanged { status });
    }
}

/// Restoration owns cancellation before taking the profile write lock.
pub async fn restoring<T>(restore: impl Future<Output = Result<T>>) -> Result<T> {
    let state = scheduler();
    let _restore = state.restore_lock.lock().await;
    state.restoring.store(true, Ordering::Release);
    state.generation.fetch_add(1, Ordering::AcqRel);
    state.changed.notify_one();
    if let Err(error) = super::cancel_webdav_sync().await {
        state.restoring.store(false, Ordering::Release);
        state.changed.notify_one();
        return Err(error).context("Failed to pause WebDAV sync before restoration");
    }
    if let Err(error) = super::begin_webdav_sync_restore().await {
        state.restore_failed.store(true, Ordering::Release);
        state.restoring.store(false, Ordering::Release);
        state.changed.notify_one();
        return Err(error).context("Failed to persist the WebDAV restoration boundary");
    }
    let profile_write = crate::config::profiles::PROFILE_WRITE_LOCK.lock().await;
    let restored = restore.await;
    let invalidated = super::invalidate_webdav_sync_after_restore().await;
    drop(profile_write);
    state.restore_failed.store(invalidated.is_err(), Ordering::Release);
    state.restoring.store(false, Ordering::Release);
    state.generation.fetch_add(1, Ordering::AcqRel);
    state.changed.notify_one();
    notify_status().await;
    match (restored, invalidated) {
        (Err(error), reset) => {
            if let Err(reset_error) = reset {
                logging!(
                    error,
                    Type::Config,
                    "Failed to reset WebDAV sync after restoration: {reset_error:#}"
                );
            }
            Err(error)
        }
        (Ok(_), Err(error)) => Err(error).context("Restored files, but could not invalidate WebDAV sync state"),
        (Ok(value), Ok(())) => Ok(value),
    }
}

async fn run() {
    let state = scheduler();
    let mut generation = state.generation.load(Ordering::Acquire);
    let mut changes = state.changes.load(Ordering::Acquire);
    let mut next_pull = Instant::now();
    let mut next_push = None;
    let mut failures = 0u32;
    let mut cooldowns: BTreeMap<String, Option<Instant>> = BTreeMap::new();
    loop {
        if state.exiting.load(Ordering::Acquire) {
            state.changed.notified().await;
            continue;
        }
        let observed_generation = state.generation.load(Ordering::Acquire);
        if observed_generation != generation {
            generation = observed_generation;
            next_pull = Instant::now();
            next_push = None;
            failures = 0;
        }
        let observed_changes = state.changes.load(Ordering::Acquire);
        if observed_changes != changes {
            changes = observed_changes;
            next_push = Some(Instant::now() + PUSH_DEBOUNCE);
            failures = 0;
        }
        if state.runtime_retry.swap(false, Ordering::AcqRel) {
            next_pull = Instant::now() + PUSH_DEBOUNCE;
        }
        if state.restoring.load(Ordering::Acquire) || state.restore_failed.load(Ordering::Acquire) {
            state.changed.notified().await;
            continue;
        }
        let Some(settings) = automation_settings().await else {
            continue;
        };
        let scope = crate::core::webdav_sync::hash::sha256(format!(
            "{}\0{}\0{}",
            settings.url, settings.username, settings.remote_path
        ));
        cooldowns.retain(|_, deadline| deadline.is_none_or(|deadline| deadline > Instant::now()));
        if cooldowns.get(&scope) == Some(&None) {
            state.changed.notified().await;
            continue;
        }
        let status = match get_webdav_sync_status().await {
            Ok(status) => status,
            Err(error) => {
                logging!(warn, Type::Config, "Failed to read WebDAV sync state: {error:#}");
                wait_for_change(PULL_INTERVAL).await;
                continue;
            }
        };
        if status.pending_push {
            next_push.get_or_insert_with(|| Instant::now() + PUSH_DEBOUNCE);
        } else {
            next_push = None;
        }
        let mut deadline = next_push.map_or(next_pull, |push| push.min(next_pull));
        if let Some(Some(not_before)) = cooldowns.get(&scope) {
            deadline = deadline.max(*not_before);
        }
        tokio::select! {
            () = state.changed.notified() => continue,
            () = tokio::time::sleep_until(deadline) => {},
        }
        if generation != state.generation.load(Ordering::Acquire)
            || state.exiting.load(Ordering::Acquire)
            || state.restoring.load(Ordering::Acquire)
        {
            continue;
        }
        let push = next_push.is_some_and(|deadline| deadline <= Instant::now());
        let result = run_notified(Box::pin(async {
            if push {
                Box::pin(super::sync_webdav_sync()).await
            } else {
                Box::pin(super::pull_webdav_sync(Vec::new())).await
            }
        }))
        .await;
        // Cancellation/settings can advance generation while the final status is emitted.
        // A received Retry-After still belongs to this scope and must survive that change.
        record_cooldown(&mut cooldowns, &scope, &result, Instant::now());
        if generation != state.generation.load(Ordering::Acquire) {
            continue;
        }
        schedule_result(result, push, &mut failures, &mut next_pull, &mut next_push);
    }
}

async fn automation_settings() -> Option<super::WebdavSyncSettings> {
    let settings = match get_webdav_sync_settings().await {
        Ok(settings) => settings,
        Err(error) => {
            logging!(warn, Type::Config, "Failed to read WebDAV sync settings: {error:#}");
            wait_for_change(PULL_INTERVAL).await;
            return None;
        }
    };
    if !settings.auto_sync
        || settings.url.trim().is_empty()
        || settings.username.trim().is_empty()
        || !settings.password_set
    {
        scheduler().changed.notified().await;
        return None;
    }
    Some(settings)
}

fn record_cooldown(
    cooldowns: &mut BTreeMap<String, Option<Instant>>,
    scope: &str,
    result: &Result<WebdavSyncReport>,
    now: Instant,
) {
    if let Err(error) = result
        && let Some(failure) = error.downcast_ref::<crate::core::webdav_sync::transport::DavFailure>()
        && failure.status == Some(429)
        && let Some(delay) = retry_after_delay(failure.retry_after.as_deref(), chrono::Utc::now())
    {
        let deadline = now.checked_add(delay);
        cooldowns
            .entry(scope.to_owned())
            .and_modify(|old| *old = old.zip(deadline).map(|(a, b)| a.max(b)))
            .or_insert(deadline);
    }
}

fn schedule_result(
    result: Result<WebdavSyncReport>,
    push: bool,
    failures: &mut u32,
    next_pull: &mut Instant,
    next_push: &mut Option<Instant>,
) {
    *next_pull = Instant::now() + PULL_INTERVAL;
    match result {
        Ok(WebdavSyncReport {
            deferred,
            saved_but_not_applied,
            ..
        }) if deferred.is_empty() && !saved_but_not_applied => {
            *failures = 0;
            *next_push = None;
        }
        Ok(report) => {
            *failures = failures.saturating_add(1);
            if push && !report.saved_but_not_applied {
                *next_push = Some(Instant::now() + retry_delay(*failures));
            } else {
                *next_push = None;
                *next_pull = Instant::now() + retry_delay(*failures);
            }
        }
        Err(error) => {
            logging!(warn, Type::Config, "Automatic WebDAV sync failed: {error:#}");
            *failures = failures.saturating_add(1);
            if push {
                *next_push = Some(Instant::now() + retry_delay(*failures));
            } else {
                *next_pull = Instant::now() + retry_delay(*failures);
            }
        }
    }
}

fn retry_after_delay(value: Option<&str>, now: chrono::DateTime<chrono::Utc>) -> Option<Duration> {
    let value = value?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    chrono::DateTime::parse_from_rfc2822(value).ok().map(|deadline| {
        (deadline.with_timezone(&chrono::Utc) - now)
            .to_std()
            .unwrap_or_default()
    })
}

const fn retry_delay(failures: u32) -> Duration {
    if failures <= 3 { PUSH_DEBOUNCE } else { PULL_INTERVAL }
}

async fn wait_for_change(wait: Duration) {
    tokio::select! {
        () = scheduler().changed.notified() => {},
        () = tokio::time::sleep(wait) => {},
    }
}

#[cfg(test)]
mod tests {
    use super::{PUSH_DEBOUNCE, record_cooldown, retry_after_delay, schedule_result};
    use crate::{core::webdav_sync::transport::DavFailure, feat::WebdavSyncReport};
    use std::{collections::BTreeMap, time::Duration};
    use tokio::time::Instant;

    #[test]
    fn retry_after_uses_seconds_or_http_date_without_retrying_early() {
        let epoch = chrono::DateTime::UNIX_EPOCH;
        assert_eq!(retry_after_delay(Some("120"), epoch), Some(Duration::from_secs(120)));
        assert_eq!(
            retry_after_delay(Some("Sun, 06 Nov 1994 08:49:37 GMT"), epoch),
            Some(Duration::from_secs(784_111_777))
        );
        assert_eq!(retry_after_delay(Some("invalid"), epoch), None);
    }

    #[test]
    fn cooldown_keeps_each_scope_and_does_not_shorten_an_existing_deadline() {
        let mut cooldowns = BTreeMap::new();
        let now = Instant::now();
        let failed = |seconds: &str| {
            Err(DavFailure {
                code: "rate_limited",
                status: Some(429),
                retry_after: Some(seconds.to_owned()),
            }
            .into())
        };
        record_cooldown(&mut cooldowns, "first", &failed("120"), now);
        record_cooldown(&mut cooldowns, "second", &failed("30"), now);
        record_cooldown(&mut cooldowns, "first", &failed("3"), now);
        assert_eq!(cooldowns["first"], Some(now + Duration::from_secs(120)));
        assert_eq!(cooldowns["second"], Some(now + Duration::from_secs(30)));
    }

    #[test]
    fn runtime_apply_failure_retries_with_a_pull_even_after_a_push() {
        let mut failures = 0;
        let mut next_pull = Instant::now();
        let mut next_push = Some(next_pull);
        let before = Instant::now();
        let report = WebdavSyncReport {
            saved_but_not_applied: true,
            ..Default::default()
        };
        schedule_result(Ok(report), true, &mut failures, &mut next_pull, &mut next_push);
        assert_eq!(failures, 1);
        assert_eq!(next_push, None);
        assert!(next_pull >= before + PUSH_DEBOUNCE);
        assert!(next_pull <= Instant::now() + PUSH_DEBOUNCE);
    }
}
