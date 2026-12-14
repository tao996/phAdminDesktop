//! 代码同步（git / bundle / ftp）的无界面实现，供 `sync` 计划执行。
//!
//! GUI 的 git 同步仍保留流式实现；本模块是给 CLI / 计划执行器用的阻塞版本，
//! 复用同样的目标路径、bundle 脚本与 FTP 规则。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, params};

use crate::AppState;
use crate::runner;

static RUN_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct SyncItem {
    pub id: String,
    pub method: String,
    pub name: String,
    pub path: String,
    pub repo: String,
    pub branch: String,
    pub excludes: Vec<String>,
}

fn next_run_id(prefix: &str) -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    format!(
        "{prefix}-{millis}-{}",
        RUN_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// 远端 bundle 同步脚本。
///
/// 不能用 `git -C`：CentOS 7 自带的 git 1.8.3.1 没有该选项（线上 aliyun 实测），
/// 因此先 `cd` 到目标目录再执行 git。
pub(crate) fn remote_bundle_sync_script(bundle: &str, dest: &str, branch: &str) -> String {
    let dest = dest.trim_end_matches('/');
    let parent = Path::new(dest)
        .parent()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "/tmp".to_string());
    format!(
        "set -e\ntrap \"rm -f {bundle}\" EXIT\nif [ -d {git_dir} ]; then\n  cd {dest}\n  git fetch {bundle} {branch}\n  if ! git merge --ff-only FETCH_HEAD; then\n    echo '远程仓库历史与本地不一致，强制对齐到本地提交'\n    git reset --hard FETCH_HEAD\n  fi\nelse\n  mkdir -p {parent}\n  git clone -b {branch} {bundle} {dest}\nfi\n",
        bundle = shell_quote(bundle),
        git_dir = shell_quote(&format!("{dest}/.git")),
        dest = shell_quote(dest),
        branch = shell_quote(branch.trim()),
        parent = shell_quote(&parent),
    )
}

fn path_excluded(relative: &str, excludes: &[String]) -> bool {
    excludes.iter().any(|pattern| {
        let pattern = pattern.trim().trim_matches('/');
        !pattern.is_empty() && (relative == pattern || relative.starts_with(&format!("{pattern}/")))
    })
}

fn copy_tree(source: &Path, destination: &Path, excludes: &[String]) -> Result<usize, String> {
    fs::create_dir_all(destination).map_err(|error| format!("创建目录失败: {error}"))?;
    let mut copied = 0;
    for entry in fs::read_dir(source).map_err(|error| format!("读取目录失败: {error}"))? {
        let entry = entry.map_err(|error| format!("读取目录项失败: {error}"))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if path_excluded(&name, excludes) {
            continue;
        }
        let source_path = entry.path();
        let destination_path = destination.join(&name);
        let metadata =
            fs::symlink_metadata(&source_path).map_err(|error| format!("读取文件失败: {error}"))?;
        if metadata.is_dir() {
            copied += copy_tree(&source_path, &destination_path, excludes)?;
        } else if metadata.is_file() {
            fs::copy(&source_path, &destination_path)
                .map_err(|error| format!("复制文件失败: {error}"))?;
            copied += 1;
        }
    }
    Ok(copied)
}

/// 统计源目录里的文件数与字节数，用于同步结果提示。
fn tree_stats(path: &Path) -> Result<(usize, u64), String> {
    let mut files = 0usize;
    let mut bytes = 0u64;
    for entry in fs::read_dir(path).map_err(|error| format!("读取源目录失败: {error}"))? {
        let entry = entry.map_err(|error| format!("读取源目录项失败: {error}"))?;
        let entry_path = entry.path();
        let metadata =
            fs::symlink_metadata(&entry_path).map_err(|error| format!("读取文件失败: {error}"))?;
        if metadata.is_dir() {
            let (nested_files, nested_bytes) = tree_stats(&entry_path)?;
            files += nested_files;
            bytes += nested_bytes;
        } else if metadata.is_file() {
            files += 1;
            bytes += metadata.len();
        }
    }
    Ok((files, bytes))
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn run_git(dir: Option<&Path>, args: &[String]) -> Result<String, String> {
    let mut command = Command::new("git");
    command.args(args);
    if let Some(dir) = dir {
        // 用 current_dir 代替 `git -C`：旧版 git（含 Git for Windows）没有 -C，
        // 且 worktree 里 `.git` 是文件，`--git-dir` 方式会失败。
        command.current_dir(dir);
    }
    let output = command
        .output()
        .map_err(|error| format!("启动 git 失败: {error}"))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if output.status.success() {
        Ok(text)
    } else {
        Err(if text.trim().is_empty() {
            format!("git 退出码 {:?}", output.status.code())
        } else {
            text
        })
    }
}

fn sync_target_path(target: &runner::Target, path: &str) -> String {
    let base = target.remote_path.trim_end_matches(['/', '\\']);
    if path.trim().is_empty() {
        base.to_string()
    } else if target.kind == "filesystem" {
        PathBuf::from(base)
            .join(path.trim())
            .to_string_lossy()
            .to_string()
    } else {
        format!(
            "{}/{}",
            base.trim_end_matches('/'),
            path.trim().trim_start_matches('/')
        )
    }
}

pub fn load_items(connection: &Connection, deployment_id: &str) -> Result<Vec<SyncItem>, String> {
    let mut statement = connection
        .prepare(
            "SELECT id, method, name, path, repo, branch, excludes_json
             FROM sync_items WHERE deployment_id = ?1 ORDER BY sort, id",
        )
        .map_err(|error| format!("读取同步项失败: {error}"))?;
    let rows = statement
        .query_map([deployment_id], |row| {
            let excludes_json: String = row.get(6)?;
            Ok(SyncItem {
                id: row.get(0)?,
                method: row.get(1)?,
                name: row.get(2)?,
                path: row.get(3)?,
                repo: row.get(4)?,
                branch: row.get(5)?,
                excludes: serde_json::from_str(&excludes_json).unwrap_or_default(),
            })
        })
        .map_err(|error| format!("读取同步项失败: {error}"))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|error| format!("读取同步项失败: {error}"))
}

pub fn load_item(
    connection: &Connection,
    deployment_id: &str,
    item_id: &str,
) -> Result<SyncItem, String> {
    load_items(connection, deployment_id)?
        .into_iter()
        .find(|item| item.id == item_id)
        .ok_or_else(|| format!("同步项不存在: {item_id}"))
}

struct ItemLock<'a> {
    state: &'a AppState,
    key: String,
}

impl<'a> ItemLock<'a> {
    fn acquire(state: &'a AppState, key: String) -> Result<Self, String> {
        let mut syncs = state
            .syncs
            .lock()
            .map_err(|error| format!("同步锁被占用: {error}"))?;
        if !syncs.insert(key.clone()) {
            return Err("该同步项正在执行".to_string());
        }
        Ok(Self { state, key })
    }
}

impl Drop for ItemLock<'_> {
    fn drop(&mut self) {
        if let Ok(mut syncs) = self.state.syncs.lock() {
            syncs.remove(&self.key);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record_run(
    state: &AppState,
    data_dir: &Path,
    deployment_id: &str,
    run_id: &str,
    command: &str,
    args: &serde_json::Value,
    status: &str,
    output: &str,
    error: Option<&str>,
) {
    let log_dir = data_dir.join("logs");
    let _ = fs::create_dir_all(&log_dir);
    let log_path = log_dir.join(format!("{run_id}.log"));
    let _ = fs::write(&log_path, crate::redact::text(output));

    if let Ok(connection) = state.db.lock() {
        let _ = connection.execute(
            "INSERT INTO runs
                (id, deployment_id, command, args_json, status, exit_code,
                 started_at, ended_at, log_path, error_summary)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, datetime('now'), datetime('now'), ?7, ?8)",
            params![
                run_id,
                deployment_id,
                command,
                args.to_string(),
                status,
                if status == "succeeded" { 0 } else { 1 },
                log_path.to_string_lossy().to_string(),
                error.map(crate::redact::text)
            ],
        );
    }
}

/// git 同步要执行的参数；GUI（流式执行）与计划执行器（阻塞执行）共用同一套逻辑。
pub(crate) fn git_sync_args(
    target: &runner::Target,
    item: &SyncItem,
) -> Result<Vec<String>, String> {
    if item.method != "git" {
        return Err(format!("当前同步项不是 git，method={}", item.method));
    }
    let target_text = sync_target_path(target, &item.path);
    let git_dir = format!("{}/.git", target_text.trim_end_matches('/'));
    if runner::target_path_exists(target, &git_dir)? {
        // 兼容旧版 git：不使用 `git -C`（部分服务器 git 不支持），
        // 通过 --git-dir / --work-tree 指定仓库目录。
        let repo_root = target_text.trim_end_matches('/');
        return Ok(vec![
            format!("--git-dir={repo_root}/.git"),
            format!("--work-tree={repo_root}"),
            "pull".to_string(),
            "--ff-only".to_string(),
        ]);
    }
    if item.repo.trim().is_empty() {
        return Err("同步项没有配置 repo，无法 clone".to_string());
    }
    let parent = Path::new(&target_text)
        .parent()
        .map(|value| value.to_string_lossy().to_string())
        .ok_or_else(|| "无法确定同步项目标父目录".to_string())?;
    runner::ensure_target_dir(target, &parent)?;
    Ok(vec![
        "clone".to_string(),
        "--depth=1".to_string(),
        "-b".to_string(),
        if item.branch.trim().is_empty() {
            "main".to_string()
        } else {
            item.branch.trim().to_string()
        },
        item.repo.trim().to_string(),
        target_text,
    ])
}

fn sync_git_item(
    state: &AppState,
    data_dir: &Path,
    deployment_id: &str,
    item: &SyncItem,
) -> Result<String, String> {
    let _lock = ItemLock::acquire(state, format!("{deployment_id}:{}:git", item.id))?;
    let target = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        runner::load_target(&connection, deployment_id)?
    };
    let args = git_sync_args(&target, item)?;

    let run_id = next_run_id("git");
    let (success, output) = runner::capture_target_command(&target, "git", &args)?;
    let status = if success { "succeeded" } else { "failed" };
    record_run(
        state,
        data_dir,
        deployment_id,
        &run_id,
        "git",
        &serde_json::json!(&args),
        status,
        &output,
        if success { None } else { Some(output.trim()) },
    );
    if !success {
        return Err(format!("git 同步失败: {}", output.trim()));
    }
    Ok(format!("$ git {}\n{output}", args.join(" ")))
}

fn sync_bundle_item(
    state: &AppState,
    data_dir: &Path,
    deployment_id: &str,
    item: &SyncItem,
) -> Result<String, String> {
    let _lock = ItemLock::acquire(state, format!("{deployment_id}:{}:bundle", item.id))?;
    if item.method != "bundle" {
        return Err(format!("当前同步项不是 bundle，method={}", item.method));
    }

    let (kind, local_path, remote_path) = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        connection
            .query_row(
                "SELECT s.kind,
                        COALESCE(NULLIF(p.local_path, ''),
                                 (SELECT value FROM settings WHERE key = 'local_repo_path'), ''),
                        d.remote_path
                 FROM deployments d
                 JOIN projects p ON p.id = d.project_id
                 JOIN servers s ON s.id = d.server_id
                 WHERE d.id = ?1",
                [deployment_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .map_err(|error| format!("部署不存在: {error}"))?
    };

    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let bundle_path = data_dir.join("tmp").join(format!("bundle-{millis}.bundle"));
    if let Some(parent) = bundle_path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("创建临时目录失败: {error}"))?;
    }

    let result = (|| -> Result<String, String> {
        let target = {
            let connection = state
                .db
                .lock()
                .map_err(|error| format!("数据库连接被占用: {error}"))?;
            runner::load_target(&connection, deployment_id)?
        };
        if local_path.trim().is_empty() {
            return Err("未配置本地仓库路径：请在设置中填写「本地仓库」".to_string());
        }
        let source = if item.path.trim().is_empty() {
            PathBuf::from(&local_path)
        } else {
            PathBuf::from(&local_path).join(item.path.trim())
        };
        let dest = if item.path.trim().is_empty() {
            PathBuf::from(&remote_path)
        } else {
            PathBuf::from(&remote_path).join(item.path.trim())
        };
        if !source.join(".git").exists() {
            return Err(format!("本地源不是 git 仓库: {}", source.display()));
        }
        if source.join(".git/shallow").exists() {
            return Err(format!(
                "本地仓库是浅克隆，bundle 会缺少历史对象；请先执行 git -C {} fetch --unshallow",
                source.display()
            ));
        }
        if kind == "filesystem"
            && let Some(parent) = dest.parent()
        {
            fs::create_dir_all(parent).map_err(|error| format!("创建目标父目录失败: {error}"))?;
        }

        let branch = if item.branch.trim().is_empty() {
            "main".to_string()
        } else {
            item.branch.trim().to_string()
        };
        let mut transcript = String::new();
        let mut run = |dir: &Path, args: Vec<String>| -> Result<(), String> {
            transcript.push_str(&format!(
                "$ cd {} && git {}\n",
                dir.display(),
                args.join(" ")
            ));
            let output = run_git(Some(dir), &args)?;
            transcript.push_str(&output);
            if !output.ends_with('\n') {
                transcript.push('\n');
            }
            Ok(())
        };

        let bundle_text = bundle_path.to_string_lossy().to_string();
        run(
            &source,
            vec![
                "bundle".to_string(),
                "create".to_string(),
                bundle_text.clone(),
                branch.clone(),
            ],
        )?;

        if kind == "filesystem" {
            if dest.join(".git").exists() {
                run(
                    &dest,
                    vec!["fetch".to_string(), bundle_text.clone(), branch.clone()],
                )?;
                run(
                    &dest,
                    vec![
                        "merge".to_string(),
                        "--ff-only".to_string(),
                        "FETCH_HEAD".to_string(),
                    ],
                )?;
            } else {
                let clone_to = std::path::absolute(&dest).unwrap_or_else(|_| dest.clone());
                let parent = clone_to
                    .parent()
                    .filter(|value| !value.as_os_str().is_empty())
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("."));
                run(
                    &parent,
                    vec![
                        "clone".to_string(),
                        "-b".to_string(),
                        branch.clone(),
                        bundle_text,
                        clone_to.to_string_lossy().to_string(),
                    ],
                )?;
            }
        } else {
            let remote_bundle = format!("/tmp/phadmin-bundle-{millis}.bundle");
            runner::upload_to_target(&target, &bundle_path, &remote_bundle)?;
            transcript.push_str(&format!(
                "$ scp {} -> {}\n",
                bundle_path.display(),
                remote_bundle
            ));

            let dest_text = if item.path.trim().is_empty() {
                target.remote_path.trim_end_matches('/').to_string()
            } else {
                format!(
                    "{}/{}",
                    target.remote_path.trim_end_matches('/'),
                    item.path.trim().trim_start_matches('/')
                )
            };
            runner::ensure_target_dir(&target, &dest_text)?;
            let script = remote_bundle_sync_script(&remote_bundle, &dest_text, &branch);
            transcript.push_str(&format!(
                "$ ssh {} 'cd {} && git fetch/merge'\n",
                target.host, dest_text
            ));
            let (success, output) =
                runner::capture_target_command(&target, "sh", &["-lc".to_string(), script])?;
            transcript.push_str(&output);
            if !success {
                return Err(format!("远程 bundle 同步失败: {}", output.trim()));
            }
        }

        Ok(transcript)
    })();

    let _ = fs::remove_file(&bundle_path);

    let (status, output, error) = match result {
        Ok(output) => ("succeeded", output, None),
        Err(error) => ("failed", String::new(), Some(error)),
    };
    let run_id = next_run_id("bundle");
    record_run(
        state,
        data_dir,
        deployment_id,
        &run_id,
        "git bundle",
        &serde_json::json!(["bundle", item.id]),
        status,
        &output,
        error.as_deref(),
    );
    match error {
        Some(error) => Err(format!("{error}\n{output}")),
        None => Ok(output),
    }
}

fn sync_ftp_item(
    state: &AppState,
    data_dir: &Path,
    deployment_id: &str,
    item: &SyncItem,
) -> Result<String, String> {
    let _lock = ItemLock::acquire(state, format!("{deployment_id}:{}:ftp", item.id))?;
    if item.method != "ftp" {
        return Err(format!("当前同步项不是 ftp，method={}", item.method));
    }

    let (local_path, remote_path) = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        connection
            .query_row(
                "SELECT COALESCE(NULLIF(p.local_path, ''),
                                 (SELECT value FROM settings WHERE key = 'local_repo_path'), ''),
                        d.remote_path
                 FROM deployments d
                 JOIN projects p ON p.id = d.project_id
                 WHERE d.id = ?1",
                [deployment_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .map_err(|error| format!("部署不存在: {error}"))?
    };
    let target = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        runner::load_target(&connection, deployment_id)?
    };

    // 失败时也保留 transcript：终端能看到真正执行的命令和 scp 输出。
    let mut transcript = String::new();
    let result: Result<(), String> = (|| {
        if local_path.trim().is_empty() {
            return Err("未配置本地仓库路径：请在设置中填写「本地仓库」".to_string());
        }
        let source = if item.path.trim().is_empty() {
            PathBuf::from(&local_path)
        } else {
            PathBuf::from(&local_path).join(item.path.trim())
        };
        if !source.is_dir() {
            return Err(format!("本地源目录不存在: {}", source.display()));
        }

        if target.kind == "filesystem" {
            let dest = if item.path.trim().is_empty() {
                PathBuf::from(&remote_path)
            } else {
                PathBuf::from(&remote_path).join(item.path.trim())
            };
            transcript.push_str(&format!(
                "$ copy {} -> {}\n",
                source.display(),
                dest.display()
            ));
            let copied = copy_tree(&source, &dest, &item.excludes)?;
            transcript.push_str(&format!("同步完成：{copied} 个文件\n"));
            return Ok(());
        }

        let dest = if item.path.trim().is_empty() {
            target.remote_path.trim_end_matches('/').to_string()
        } else {
            format!(
                "{}/{}",
                target.remote_path.trim_end_matches('/'),
                item.path.trim().trim_start_matches('/')
            )
        };
        let parent = Path::new(&dest)
            .parent()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|| "/tmp".to_string());
        runner::ensure_target_dir(&target, &parent)?;

        // scp 的目标目录已存在时会把源目录整个放进去，必须用 `<源>/.` 复制内容。
        let (files, bytes) = tree_stats(&source)?;
        transcript.push_str(&format!(
            "$ scp -r {} -> {}\n",
            runner::directory_upload_source(&source).display(),
            dest
        ));
        let warnings = runner::upload_dir_to_target(&target, &source, &dest)?;
        if !warnings.is_empty() {
            transcript.push_str(&warnings);
            transcript.push('\n');
        }
        if !item.excludes.is_empty() {
            transcript.push_str("注意：SSH 目标不支持 excludes，已上传源目录的全部内容\n");
        }
        transcript.push_str(&format!(
            "同步完成：{files} 个文件（{}）已上传\n",
            human_bytes(bytes)
        ));
        Ok(())
    })();

    let error = result.err();
    let status = if error.is_some() {
        "failed"
    } else {
        "succeeded"
    };
    let run_id = next_run_id("ftp");
    record_run(
        state,
        data_dir,
        deployment_id,
        &run_id,
        "ftp sync",
        &serde_json::json!(["ftp", item.id]),
        status,
        &transcript,
        error.as_deref(),
    );
    match error {
        Some(error) => Err(format!("{error}\n{transcript}")),
        None => Ok(transcript),
    }
}

fn sync_item(
    state: &AppState,
    data_dir: &Path,
    deployment_id: &str,
    item: &SyncItem,
) -> Result<String, String> {
    match item.method.as_str() {
        "git" => sync_git_item(state, data_dir, deployment_id, item),
        "bundle" => sync_bundle_item(state, data_dir, deployment_id, item),
        "ftp" => sync_ftp_item(state, data_dir, deployment_id, item),
        other => Err(format!("不支持的同步方式: {other}")),
    }
}

/// 按顺序同步；`item_ids` 为空表示全部同步项。任一失败即中止。
pub fn sync_items(
    state: &AppState,
    data_dir: &Path,
    deployment_id: &str,
    item_ids: &[String],
) -> Result<String, String> {
    let items = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        load_items(&connection, deployment_id)?
    };
    let selected = if item_ids.is_empty() {
        items
    } else {
        let mut selected = Vec::new();
        for id in item_ids {
            let item = items
                .iter()
                .find(|item| &item.id == id)
                .cloned()
                .ok_or_else(|| format!("同步项不存在: {id}"))?;
            selected.push(item);
        }
        selected
    };
    if selected.is_empty() {
        return Err("没有可同步的项".to_string());
    }

    let mut transcript = String::new();
    for item in selected {
        transcript.push_str(&format!(
            "=== 同步 {}（{}）===\n",
            if item.name.is_empty() {
                &item.id
            } else {
                &item.name
            },
            item.method
        ));
        match sync_item(state, data_dir, deployment_id, &item) {
            Ok(output) => {
                transcript.push_str(&output);
                if !transcript.ends_with('\n') {
                    transcript.push('\n');
                }
            }
            Err(error) => {
                return Err(format!("{transcript}同步失败: {error}"));
            }
        }
    }
    Ok(transcript)
}

/// 单项同步，供 GUI 命令层调用；返回完整 transcript。
pub fn sync_one(
    state: &AppState,
    data_dir: &Path,
    deployment_id: &str,
    item_id: &str,
) -> Result<String, String> {
    sync_items(state, data_dir, deployment_id, &[item_id.to_string()])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_bundle_script_runs_git_without_dash_c() {
        let script =
            remote_bundle_sync_script("/tmp/phadmin-bundle-1.bundle", "/data/boyu", "main");
        // CentOS 7 的 git 1.8.3.1 不支持 -C，脚本必须 cd 后执行。
        assert!(!script.contains("git -C"));
        assert!(script.contains("cd '/data/boyu'"));
        assert!(script.contains("git fetch '/tmp/phadmin-bundle-1.bundle' 'main'"));
        assert!(script.contains("git merge --ff-only FETCH_HEAD"));
        assert!(script.contains("git clone -b 'main' '/tmp/phadmin-bundle-1.bundle' '/data/boyu'"));
        assert!(script.contains("mkdir -p '/data'"));
    }

    #[test]
    fn remote_bundle_script_quotes_paths_with_spaces() {
        let script = remote_bundle_sync_script("/tmp/a b.bundle", "/data/my project", "main");
        assert!(script.contains("'/tmp/a b.bundle'"));
        assert!(script.contains("'/data/my project'"));
    }

    #[test]
    fn remote_bundle_script_ignores_trailing_slash() {
        let script = remote_bundle_sync_script("/tmp/a.bundle", "/data/boyu/", "main");
        assert!(script.contains("cd '/data/boyu'"));
        assert!(script.contains("[ -d '/data/boyu/.git' ]"));
        assert!(!script.contains("/data/boyu//.git"));
    }

    #[test]
    fn git_args_choose_clone_or_pull_for_existing_repo() {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("phadmin-sync-args-{millis}"));
        fs::create_dir_all(&dir).expect("temp dir");
        let target = runner::Target {
            remote_path: dir.to_string_lossy().to_string(),
            kind: "filesystem".to_string(),
            host: String::new(),
            port: 0,
            username: String::new(),
            key_path: String::new(),
            password: None,
            passphrase: None,
        };
        let item = SyncItem {
            id: "item-1".to_string(),
            method: "git".to_string(),
            name: String::new(),
            path: String::new(),
            repo: "git@example.com:demo.git".to_string(),
            branch: "main".to_string(),
            excludes: Vec::new(),
        };

        let args = git_sync_args(&target, &item).expect("clone args");
        assert_eq!(args.first().map(String::as_str), Some("clone"));
        assert!(args.contains(&"git@example.com:demo.git".to_string()));

        fs::create_dir_all(dir.join(".git")).expect("fake repo");
        let args = git_sync_args(&target, &item).expect("pull args");
        assert!(args.contains(&"pull".to_string()));
        assert!(args.iter().any(|arg| arg.starts_with("--git-dir=")));

        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn human_bytes_formats_units() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1024), "1.0 KB");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(1024 * 1024), "1.0 MB");
    }

    #[test]
    fn tree_stats_counts_nested_files_and_bytes() {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("phadmin-tree-stats-{millis}"));
        fs::create_dir_all(root.join("views/open")).expect("create dirs");
        fs::write(root.join("index.php"), b"12345").expect("write file");
        fs::write(root.join("views/open/terms.phtml"), b"123").expect("write nested file");

        let (files, bytes) = tree_stats(&root).expect("stats");
        assert_eq!(files, 2);
        assert_eq!(bytes, 8);

        fs::remove_dir_all(&root).expect("cleanup");
    }
}
