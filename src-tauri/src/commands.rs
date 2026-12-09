use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::OptionalExtension;
use serde::Serialize;
use tauri::{AppHandle, Manager, State};

use crate::AppState;
use crate::db;
use crate::models::{DeployRunRecord, DeploymentConfig, RunRecord, Server, ServerInput, Workspace};
use crate::runner;

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn target_relative_path(target: &runner::Target, relative: &str) -> String {
    if target.kind == "filesystem" {
        PathBuf::from(target.remote_path.trim_end_matches(['/', '\\']))
            .join(relative)
            .to_string_lossy()
            .to_string()
    } else {
        format!(
            "{}/{}",
            target.remote_path.trim_end_matches('/'),
            relative.trim_start_matches('/')
        )
    }
}

fn read_target_text(target: &runner::Target, path: &str) -> Result<String, String> {
    if target.kind == "filesystem" {
        return fs::read_to_string(path).map_err(|error| format!("读取 {path} 失败: {error}"));
    }
    let (success, output) = runner::capture_target_command(target, "cat", &[path.to_string()])?;
    if !success {
        return Err(format!("读取 {path} 失败: {}", output.trim()));
    }
    Ok(output)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplicationLogFile {
    pub name: String,
    pub size: u64,
    pub modified: i64,
}

#[tauri::command]
pub fn load_workspace(state: State<'_, AppState>) -> Result<Workspace, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    db::load_workspace(&connection).map_err(|error| format!("读取工作区失败: {error}"))
}

#[tauri::command]
pub fn create_server(state: State<'_, AppState>, input: ServerInput) -> Result<Server, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    db::create_server(&connection, &input)
}

#[tauri::command]
pub fn get_server_config(
    state: State<'_, AppState>,
    server_id: String,
) -> Result<crate::models::ServerConfig, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    db::load_server_config(&connection, &server_id)
}

#[tauri::command]
pub fn update_server(
    state: State<'_, AppState>,
    server_id: String,
    input: ServerInput,
) -> Result<Server, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    db::update_server(&connection, &server_id, &input)
}

#[tauri::command]
pub fn count_server_references(
    state: State<'_, AppState>,
    server_id: String,
) -> Result<i64, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    db::count_server_references(&connection, &server_id)
}

#[tauri::command]
pub fn delete_server(state: State<'_, AppState>, server_id: String) -> Result<(), String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    db::delete_server(&connection, &server_id)
}

#[tauri::command(async)]
pub fn recreate_service(
    state: State<'_, AppState>,
    deployment_id: String,
    service: String,
) -> Result<String, String> {
    if service != "all" && !matches!(service.as_str(), "nginx" | "php" | "mysql" | "redis") {
        return Err(format!("不支持重建的服务: {service}"));
    }
    let target = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        runner::load_target(&connection, &deployment_id)?
    };

    let mut args = vec![
        "compose".to_string(),
        "up".to_string(),
        "-d".to_string(),
        "--force-recreate".to_string(),
    ];
    if service != "all" {
        args.push("--no-deps".to_string());
        args.push(service.clone());
    }
    let (success, output) = runner::capture_target_command(&target, "docker", &args)?;
    if !success {
        return Err(format!("重建 {service} 失败: {}", output.trim()));
    }
    let mut transcript = output;

    // php（或全部服务）重建后容器 IP 会变化，Nginx 必须重新解析上游。
    if service == "php" || service == "all" {
        let (reloaded, reload_output) = runner::capture_target_command(
            &target,
            "docker",
            &[
                "compose".to_string(),
                "exec".to_string(),
                "-T".to_string(),
                "nginx".to_string(),
                "nginx".to_string(),
                "-s".to_string(),
                "reload".to_string(),
            ],
        )?;
        transcript.push_str(&reload_output);
        if !reloaded {
            return Err(format!(
                "php 已重建，但 Nginx 重载失败: {}",
                reload_output.trim()
            ));
        }
    }

    Ok(transcript)
}

#[tauri::command(async)]
pub fn upload_project_file(
    state: State<'_, AppState>,
    deployment_id: String,
    path: String,
    content: String,
) -> Result<String, String> {
    let relative = crate::templates::normalize_path(&path)?;
    if content.len() > 1024 * 1024 {
        return Err("文件内容超过 1 MB 限制".to_string());
    }
    let target = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        runner::load_target(&connection, &deployment_id)?
    };
    let destination = target_relative_path(&target, &relative);
    if let Some(parent) = Path::new(&destination).parent() {
        runner::ensure_target_dir(&target, &parent.to_string_lossy())?;
    }
    runner::upload_text_to_target(&target, &destination, &content)?;
    let remote = read_target_text(&target, &destination)?;
    if remote != content {
        return Err(format!("{relative} 上传后校验失败"));
    }
    Ok(format!(
        "$ upload {relative} -> {destination}\n$ verify {relative}: content matches"
    ))
}

#[tauri::command(async)]
pub fn read_remote_project_file(
    state: State<'_, AppState>,
    deployment_id: String,
    path: String,
) -> Result<String, String> {
    let relative = crate::templates::normalize_path(&path)?;
    let target = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        runner::load_target(&connection, &deployment_id)?
    };
    let destination = target_relative_path(&target, &relative);
    let content = read_target_text(&target, &destination)?;
    if content.len() > 2 * 1024 * 1024 {
        return Err("文件超过 2 MB，无法在预览中打开".to_string());
    }
    Ok(content)
}

fn tail_text(content: &str, limit: usize) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(limit);
    lines[start..].join("\n")
}

#[tauri::command(async)]
pub fn list_application_logs(
    state: State<'_, AppState>,
    deployment_id: String,
) -> Result<Vec<ApplicationLogFile>, String> {
    let target = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        runner::load_target(&connection, &deployment_id)?
    };
    let directory = target_relative_path(&target, "src/storage/logs");
    let mut files = Vec::new();
    if target.kind == "filesystem" {
        match fs::read_dir(&directory) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let metadata = match entry.metadata() {
                        Ok(value) if value.is_file() => value,
                        _ => continue,
                    };
                    let name = entry.file_name().to_string_lossy().to_string();
                    if !name.ends_with(".log") {
                        continue;
                    }
                    let modified = metadata
                        .modified()
                        .ok()
                        .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
                        .map(|value| value.as_secs() as i64)
                        .unwrap_or(0);
                    files.push(ApplicationLogFile {
                        name,
                        size: metadata.len(),
                        modified,
                    });
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("读取日志目录失败: {error}")),
        }
    } else {
        let script = format!(
            "find {} -maxdepth 1 -type f -name '*.log' -printf '%f\\t%s\\t%T@\\n'",
            shell_quote(&directory)
        );
        let (success, output) =
            runner::capture_target_command(&target, "sh", &["-lc".to_string(), script])?;
        if !success {
            return Err(format!("读取日志目录失败: {}", output.trim()));
        }
        for line in output.lines() {
            let mut parts = line.split('\t');
            let (Some(name), Some(size), Some(modified)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let Ok(size) = size.parse::<u64>() else {
                continue;
            };
            let modified = modified
                .parse::<f64>()
                .map(|value| value as i64)
                .unwrap_or(0);
            files.push(ApplicationLogFile {
                name: name.to_string(),
                size,
                modified,
            });
        }
    }
    files.sort_by_key(|file| std::cmp::Reverse(file.modified));
    Ok(files)
}

#[tauri::command(async)]
pub fn read_application_log(
    state: State<'_, AppState>,
    deployment_id: String,
    name: String,
) -> Result<String, String> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return Err("日志文件名不正确".to_string());
    }
    let target = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        runner::load_target(&connection, &deployment_id)?
    };
    let relative = format!("src/storage/logs/{name}");
    let path = target_relative_path(&target, &relative);
    if target.kind == "filesystem" {
        let content =
            fs::read_to_string(&path).map_err(|error| format!("读取日志 {name} 失败: {error}"))?;
        return Ok(tail_text(&content, 500));
    }
    let (success, output) = runner::capture_target_command(
        &target,
        "tail",
        &["-n".to_string(), "500".to_string(), path],
    )?;
    if !success {
        return Err(format!("读取日志 {name} 失败: {}", output.trim()));
    }
    Ok(output)
}

#[tauri::command(async)]
pub fn prune_application_logs(
    state: State<'_, AppState>,
    deployment_id: String,
    keep_days: u32,
) -> Result<Vec<String>, String> {
    let keep_days = keep_days.clamp(1, 365);
    let target = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        runner::load_target(&connection, &deployment_id)?
    };
    let directory = target_relative_path(&target, "src/storage/logs");
    let mut removed = Vec::new();

    if target.kind == "filesystem" {
        let cutoff = SystemTime::now()
            .checked_sub(Duration::from_secs(u64::from(keep_days) * 86400))
            .unwrap_or(UNIX_EPOCH);
        match fs::read_dir(&directory) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let metadata = match entry.metadata() {
                        Ok(value) if value.is_file() => value,
                        _ => continue,
                    };
                    let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
                    if modified >= cutoff {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().to_string();
                    if !name.ends_with(".log") {
                        continue;
                    }
                    fs::remove_file(entry.path())
                        .map_err(|error| format!("删除日志 {name} 失败: {error}"))?;
                    removed.push(name);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("读取日志目录失败: {error}")),
        }
    } else {
        let script = format!(
            "find {} -maxdepth 1 -type f -name '*.log' -mtime +{} -printf '%f\\n' -delete",
            shell_quote(&directory),
            keep_days
        );
        let (success, output) =
            runner::capture_target_command(&target, "sh", &["-lc".to_string(), script])?;
        if !success {
            return Err(format!("清理日志失败: {}", output.trim()));
        }
        removed.extend(
            output
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string),
        );
    }

    removed.sort();
    Ok(removed)
}

#[tauri::command]
pub fn set_deployment_status(
    state: State<'_, AppState>,
    deployment_id: String,
    status: String,
) -> Result<(), String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    db::set_deployment_status(&connection, &deployment_id, &status)
}

#[tauri::command]
pub fn get_local_repo_path(state: State<'_, AppState>) -> Result<Option<String>, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    db::get_setting(&connection, "local_repo_path")
}

#[tauri::command]
pub fn set_local_repo_path(state: State<'_, AppState>, path: String) -> Result<(), String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    db::set_setting(&connection, "local_repo_path", path.trim())
}

#[tauri::command]
pub fn open_app_data_dir(app: AppHandle) -> Result<String, String> {
    let directory = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("获取数据目录失败: {error}"))?;
    std::fs::create_dir_all(&directory).map_err(|error| format!("创建数据目录失败: {error}"))?;

    #[cfg(target_os = "windows")]
    {
        Command::new("explorer")
            .arg(&directory)
            .spawn()
            .map_err(|error| format!("打开目录失败: {error}"))?;
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(&directory)
            .spawn()
            .map_err(|error| format!("打开目录失败: {error}"))?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(&directory)
            .spawn()
            .map_err(|error| format!("打开目录失败: {error}"))?;
    }

    Ok(directory.to_string_lossy().to_string())
}

#[tauri::command]
pub fn list_runs(
    state: State<'_, AppState>,
    deployment_id: String,
    limit: Option<u32>,
) -> Result<Vec<RunRecord>, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    let limit = i64::from(limit.unwrap_or(50).clamp(1, 200));
    db::list_runs(&connection, &deployment_id, limit)
        .map_err(|error| format!("读取任务历史失败: {error}"))
}

#[tauri::command]
pub fn read_run_log(state: State<'_, AppState>, run_id: String) -> Result<String, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    let log_path: Option<String> = connection
        .query_row(
            "SELECT log_path FROM runs WHERE id = ?1",
            [&run_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("读取任务日志路径失败: {error}"))?
        .flatten();

    let path = log_path.ok_or_else(|| "该任务没有日志文件".to_string())?;
    std::fs::read_to_string(&path).map_err(|error| format!("读取日志文件失败: {error}"))
}

#[tauri::command]
pub fn list_deploy_runs(
    state: State<'_, AppState>,
    deployment_id: String,
    limit: Option<u32>,
) -> Result<Vec<DeployRunRecord>, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    let limit = i64::from(limit.unwrap_or(20).clamp(1, 100));
    db::list_deploy_runs(&connection, &deployment_id, limit)
        .map_err(|error| format!("读取部署历史失败: {error}"))
}

#[tauri::command]
pub fn load_deployment_config(
    state: State<'_, AppState>,
    deployment_id: String,
) -> Result<DeploymentConfig, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    db::load_deployment_config(&connection, &deployment_id)
        .map_err(|error| format!("读取部署配置失败: {error}"))
}

#[tauri::command]
pub fn latest_release(
    state: State<'_, AppState>,
    deployment_id: String,
) -> Result<Option<crate::release::Release>, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    crate::release::latest_deployed(&connection, &deployment_id)
}

#[tauri::command]
pub fn sync_git_item(
    app: AppHandle,
    state: State<'_, AppState>,
    deployment_id: String,
    item_id: String,
) -> Result<String, String> {
    let lock_key = format!("{deployment_id}:{item_id}:git");
    {
        let mut syncs = state
            .syncs
            .lock()
            .map_err(|error| format!("同步锁被占用: {error}"))?;
        if !syncs.insert(lock_key.clone()) {
            return Err("该同步项正在执行".to_string());
        }
    }

    let result = (|| -> Result<String, String> {
        let args = {
            let connection = state
                .db
                .lock()
                .map_err(|error| format!("数据库连接被占用: {error}"))?;
            let target = runner::load_target(&connection, &deployment_id)?;
            let item = crate::services::sync::load_item(&connection, &deployment_id, &item_id)?;
            crate::services::sync::git_sync_args(&target, &item)?
        };

        runner::run_command(app.clone(), state, deployment_id, "git".to_string(), args)
    })();

    match result {
        Ok(run_id) => {
            let cleanup_app = app.clone();
            let cleanup_run_id = run_id.clone();
            thread::spawn(move || {
                loop {
                    thread::sleep(Duration::from_millis(200));
                    let state = cleanup_app.state::<AppState>();
                    let status = state.db.lock().ok().and_then(|connection| {
                        connection
                            .query_row(
                                "SELECT status FROM runs WHERE id = ?1",
                                [&cleanup_run_id],
                                |row| row.get::<_, String>(0),
                            )
                            .ok()
                    });
                    if status.as_deref() != Some("running") {
                        if let Ok(mut syncs) = state.syncs.lock() {
                            syncs.remove(&lock_key);
                        }
                        break;
                    }
                }
            });
            Ok(run_id)
        }
        Err(error) => {
            if let Ok(mut syncs) = app.state::<AppState>().syncs.lock() {
                syncs.remove(&lock_key);
            }
            Err(error)
        }
    }
}

#[tauri::command(async)]
pub fn sync_bundle_item(
    app: AppHandle,
    state: State<'_, AppState>,
    deployment_id: String,
    item_id: String,
) -> Result<String, String> {
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("获取数据目录失败: {error}"))?;
    crate::services::sync::sync_one(state.inner(), &data_dir, &deployment_id, &item_id)
}

#[tauri::command(async)]
pub fn sync_ftp_item(
    app: AppHandle,
    state: State<'_, AppState>,
    deployment_id: String,
    item_id: String,
) -> Result<String, String> {
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("获取数据目录失败: {error}"))?;
    crate::services::sync::sync_one(state.inner(), &data_dir, &deployment_id, &item_id)
}
