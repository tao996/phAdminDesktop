//! 数据库备份/恢复的 Tauri 命令层；实际逻辑在 `services::database`。

use std::path::PathBuf;

use tauri::{AppHandle, Manager, State};

use crate::AppState;
use crate::services::database::{self, BackupEntry, DatabaseBackup, RestoreResult};

fn app_data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map_err(|error| format!("获取数据目录失败: {error}"))
}

#[tauri::command]
pub fn list_database_backups(
    app: AppHandle,
    deployment_id: String,
) -> Result<Vec<BackupEntry>, String> {
    database::list_backups(&app_data_dir(&app)?, &deployment_id)
}

#[tauri::command]
pub fn restore_database_backup(
    app: AppHandle,
    state: State<'_, AppState>,
    deployment_id: String,
    name: String,
) -> Result<RestoreResult, String> {
    database::restore(state.inner(), &app_data_dir(&app)?, &deployment_id, &name)
}

#[tauri::command]
pub fn download_database_backup(
    app: AppHandle,
    deployment_id: String,
    name: String,
) -> Result<String, String> {
    let download_dir = app
        .path()
        .download_dir()
        .map_err(|error| format!("获取下载目录失败: {error}"))?;
    database::download(&app_data_dir(&app)?, &download_dir, &deployment_id, &name)
}

#[tauri::command]
pub fn backup_database(
    app: AppHandle,
    state: State<'_, AppState>,
    deployment_id: String,
) -> Result<DatabaseBackup, String> {
    database::backup(state.inner(), &app_data_dir(&app)?, &deployment_id)
}
