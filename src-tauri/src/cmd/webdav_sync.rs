use super::{CmdResult, WithErrorCode as _};
use crate::feat::{
    self, WebdavSyncInspection, WebdavSyncReport, WebdavSyncSettings, WebdavSyncSettingsInput, WebdavSyncStatus,
};

#[tauri::command]
#[specta::specta]
pub async fn get_webdav_sync_settings() -> CmdResult<WebdavSyncSettings> {
    feat::get_webdav_sync_settings()
        .await
        .with_error_code("WEBDAV_SYNC_SETTINGS_FAILED")
}
#[tauri::command]
#[specta::specta]
pub async fn save_webdav_sync_settings(input: WebdavSyncSettingsInput) -> CmdResult<WebdavSyncSettings> {
    feat::save_webdav_sync_settings(input)
        .await
        .with_error_code("WEBDAV_SYNC_SETTINGS_FAILED")
}
#[tauri::command]
#[specta::specta]
pub async fn get_webdav_sync_status() -> CmdResult<WebdavSyncStatus> {
    feat::get_webdav_sync_status()
        .await
        .with_error_code("WEBDAV_SYNC_STATUS_FAILED")
}
#[tauri::command]
#[specta::specta]
pub async fn inspect_webdav_sync() -> CmdResult<WebdavSyncInspection> {
    feat::webdav_sync_scheduler::run_notified(feat::inspect_webdav_sync())
        .await
        .with_error_code("WEBDAV_SYNC_INSPECT_FAILED")
}
#[tauri::command]
#[specta::specta]
pub async fn pull_webdav_sync(uuids: Vec<String>) -> CmdResult<WebdavSyncReport> {
    manual_report(feat::pull_webdav_sync(uuids))
        .await
        .with_error_code("WEBDAV_SYNC_PULL_FAILED")
}
#[tauri::command]
#[specta::specta]
pub async fn push_webdav_sync(uids: Vec<String>) -> CmdResult<WebdavSyncReport> {
    manual_report(feat::push_webdav_sync(uids))
        .await
        .with_error_code("WEBDAV_SYNC_PUSH_FAILED")
}
#[tauri::command]
#[specta::specta]
pub async fn sync_webdav_sync() -> CmdResult<WebdavSyncReport> {
    manual_report(feat::sync_webdav_sync())
        .await
        .with_error_code("WEBDAV_SYNC_FAILED")
}

async fn manual_report(
    future: impl std::future::Future<Output = anyhow::Result<WebdavSyncReport>> + Send,
) -> anyhow::Result<WebdavSyncReport> {
    let report = Box::pin(feat::webdav_sync_scheduler::run_notified(future)).await?;
    if report.saved_but_not_applied {
        feat::webdav_sync_scheduler::retry_runtime();
    }
    Ok(report)
}
