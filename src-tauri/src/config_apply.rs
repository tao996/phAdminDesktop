use std::collections::BTreeMap;
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tauri::{AppHandle, Manager, State};

use crate::AppState;
use crate::runner;
use crate::services::config::{FILES, backup_existing, destination_for, shell_quote};

#[tauri::command(async)]
pub fn apply_generated_config(
    app: AppHandle,
    state: State<'_, AppState>,
    deployment_id: String,
    backup: bool,
) -> Result<String, String> {
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("获取数据目录失败: {error}"))?;
    crate::services::config::apply_generated_config(
        state.inner(),
        &data_dir,
        &deployment_id,
        backup,
    )
    .map(|applied| applied.transcript)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteFileStatus {
    pub file: String,
    pub exists: bool,
    pub changed: bool,
}

#[tauri::command]
pub fn remote_config_status(
    app: AppHandle,
    state: State<'_, AppState>,
    deployment_id: String,
) -> Result<Vec<RemoteFileStatus>, String> {
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("获取数据目录失败: {error}"))?;
    let statuses =
        crate::services::config::remote_config_status(state.inner(), &data_dir, &deployment_id)?;
    Ok(statuses
        .into_iter()
        .map(|status| RemoteFileStatus {
            file: status.file,
            exists: status.exists,
            changed: status.changed,
        })
        .collect())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigBackup {
    pub name: String,
    pub file: String,
}

#[tauri::command]
pub fn list_config_backups(
    state: State<'_, AppState>,
    deployment_id: String,
) -> Result<Vec<ConfigBackup>, String> {
    let target = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        runner::load_target(&connection, &deployment_id)?
    };
    let mut names = Vec::new();
    if target.kind == "filesystem" {
        if let Ok(entries) = fs::read_dir(target.remote_path.trim_end_matches(['/', '\\'])) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.contains(".bak-") {
                    names.push(name);
                }
            }
        }
    } else {
        let args = vec![
            target.remote_path.trim_end_matches('/').to_string(),
            "-maxdepth".to_string(),
            "1".to_string(),
            "-type".to_string(),
            "f".to_string(),
            "-name".to_string(),
            "*.bak-*".to_string(),
            "-printf".to_string(),
            "%f\\n".to_string(),
        ];
        let (success, output) = runner::capture_target_command(&target, "find", &args)?;
        if success {
            names.extend(output.lines().map(|line| line.trim().to_string()));
        }
    }
    names.sort();
    names.reverse();
    Ok(names
        .into_iter()
        .filter_map(|name| {
            let file = name.split(".bak-").next()?.to_string();
            FILES
                .contains(&file.as_str())
                .then_some(ConfigBackup { name, file })
        })
        .collect())
}

#[tauri::command]
pub fn restore_config_backup(
    state: State<'_, AppState>,
    deployment_id: String,
    backup_name: String,
) -> Result<String, String> {
    let target = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        runner::load_target(&connection, &deployment_id)?
    };
    let file = backup_name
        .split(".bak-")
        .next()
        .unwrap_or_default()
        .to_string();
    if !FILES.contains(&file.as_str()) || !backup_name.contains(".bak-") {
        return Err("非法的备份文件名".to_string());
    }
    let backup = destination_for(&target, &backup_name);
    let destination = destination_for(&target, &file);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let _ = backup_existing(&target, &destination, millis)?;

    if target.kind == "filesystem" {
        fs::copy(&backup, &destination).map_err(|error| format!("恢复失败: {error}"))?;
    } else {
        let script = format!(
            "cp -a {} {}",
            shell_quote(&backup),
            shell_quote(&destination)
        );
        let (success, output) =
            runner::capture_target_command(&target, "sh", &["-lc".to_string(), script])?;
        if !success {
            return Err(format!("恢复失败: {}", output.trim()));
        }
    }
    Ok(format!("restored {file} from {backup_name}"))
}

#[tauri::command(async)]
pub fn prepare_runtime_assets(
    state: State<'_, AppState>,
    deployment_id: String,
) -> Result<String, String> {
    crate::services::config::prepare_runtime_assets(state.inner(), &deployment_id)
}

#[tauri::command]
pub fn prune_config_backups(
    state: State<'_, AppState>,
    deployment_id: String,
    keep: u32,
) -> Result<usize, String> {
    let keep = keep.clamp(1, 100) as usize;
    let target = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        runner::load_target(&connection, &deployment_id)?
    };
    let mut names = Vec::new();
    if target.kind == "filesystem" {
        if let Ok(entries) = fs::read_dir(target.remote_path.trim_end_matches(['/', '\\'])) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.contains(".bak-") {
                    names.push(name);
                }
            }
        }
    } else {
        let args = vec![
            target.remote_path.trim_end_matches('/').to_string(),
            "-maxdepth".to_string(),
            "1".to_string(),
            "-type".to_string(),
            "f".to_string(),
            "-name".to_string(),
            "*.bak-*".to_string(),
            "-printf".to_string(),
            "%f\\n".to_string(),
        ];
        let (success, output) = runner::capture_target_command(&target, "find", &args)?;
        if success {
            names.extend(output.lines().map(|line| line.trim().to_string()));
        }
    }

    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for name in names {
        if let Some(file) = name.split(".bak-").next()
            && FILES.contains(&file)
        {
            groups.entry(file.to_string()).or_default().push(name);
        }
    }
    let mut removed = 0;
    for (_, mut backups) in groups {
        backups.sort();
        backups.reverse();
        for name in backups.into_iter().skip(keep) {
            if target.kind == "filesystem" {
                fs::remove_file(destination_for(&target, &name))
                    .map_err(|error| format!("删除 {name} 失败: {error}"))?;
            } else {
                let (success, output) = runner::capture_target_command(
                    &target,
                    "rm",
                    &["-f".to_string(), destination_for(&target, &name)],
                )?;
                if !success {
                    return Err(format!("删除 {name} 失败: {}", output.trim()));
                }
            }
            removed += 1;
        }
    }
    Ok(removed)
}
