use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::AppState;
use crate::env_vars;
use crate::runner;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseBackup {
    pub path: String,
    pub bytes: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupEntry {
    pub name: String,
    pub path: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreResult {
    pub snapshot_path: String,
    pub bytes: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationScopeStatus {
    pub scope: String,
    pub path: String,
    pub current: String,
    pub available: Vec<String>,
    pub pending: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationStatus {
    pub deployment_id: String,
    pub target: String,
    pub scopes: Vec<MigrationScopeStatus>,
    pub pending_total: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationRisk {
    pub file: String,
    pub line: u32,
    pub level: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationVersionPlan {
    pub scope: String,
    pub version: String,
    pub files: Vec<String>,
    pub risks: Vec<MigrationRisk>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationPlan {
    pub deployment_id: String,
    pub pending_total: usize,
    pub versions: Vec<MigrationVersionPlan>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PullTable {
    pub table: String,
    pub file: String,
    pub rows: usize,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PullManifest {
    pub deployment_id: String,
    pub database: String,
    pub directory: String,
    pub limit: u64,
    pub masked_columns: Vec<String>,
    pub tables: Vec<PullTable>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PushResult {
    pub file: String,
    pub statements: usize,
    pub bytes: usize,
    pub tables: Vec<String>,
}

/// 迁移文件里的高风险写法；只做提示，不替代人工审查。
const RISK_PATTERN: &str = "DROP TABLE|TRUNCATE|dropTable|dropColumn|dropIndex|->drop\\(|addIndex|addColumn|modifyColumn|alterColumn|execute\\(|ALTER TABLE|DELETE FROM|UNIQUE";

pub fn backup_directory(data_dir: &Path, deployment_id: &str) -> Result<PathBuf, String> {
    let directory = data_dir.join("backups").join(deployment_id);
    fs::create_dir_all(&directory).map_err(|error| format!("创建备份目录失败: {error}"))?;
    Ok(directory)
}

pub fn list_backups(data_dir: &Path, deployment_id: &str) -> Result<Vec<BackupEntry>, String> {
    let directory = backup_directory(data_dir, deployment_id)?;
    let mut entries = Vec::new();
    for entry in fs::read_dir(&directory).map_err(|error| format!("读取备份目录失败: {error}"))?
    {
        let entry = entry.map_err(|error| format!("读取备份失败: {error}"))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if !(name.ends_with(".sql") || name.ends_with(".sql.gz")) {
            continue;
        }
        let metadata = entry
            .metadata()
            .map_err(|error| format!("读取备份信息失败: {error}"))?;
        entries.push(BackupEntry {
            name,
            path: entry.path().to_string_lossy().to_string(),
            bytes: metadata.len(),
        });
    }
    entries.sort_by(|a, b| b.name.cmp(&a.name));
    Ok(entries)
}

/// 只保留最近 `keep` 份本地备份（按文件名时间戳倒序），返回删除数量。
pub fn prune_backups(data_dir: &Path, deployment_id: &str, keep: usize) -> Result<usize, String> {
    let directory = backup_directory(data_dir, deployment_id)?;
    let mut entries: Vec<PathBuf> = fs::read_dir(&directory)
        .map_err(|error| format!("读取备份目录失败: {error}"))?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .map(|name| {
                        let name = name.to_string_lossy();
                        name.ends_with(".sql") || name.ends_with(".sql.gz")
                    })
                    .unwrap_or(false)
        })
        .collect();
    entries.sort_by(|left, right| right.file_name().cmp(&left.file_name()));
    let keep = keep.max(1);
    let mut removed = 0;
    for path in entries.into_iter().skip(keep) {
        fs::remove_file(&path).map_err(|error| format!("删除 {} 失败: {error}", path.display()))?;
        removed += 1;
    }
    Ok(removed)
}

fn mysql_connection(
    state: &AppState,
    deployment_id: &str,
) -> Result<(runner::Target, String, String, String), String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    let target = runner::load_target(&connection, deployment_id)?;
    let project_name = connection
        .query_row(
            "SELECT p.name
             FROM deployments d
             JOIN projects p ON p.id = d.project_id
             WHERE d.id = ?1",
            [deployment_id],
            |row| row.get::<_, String>(0),
        )
        .map_err(|error| format!("项目不存在: {error}"))?;
    let env = |key: &str| -> Result<String, String> {
        Ok(
            env_vars::resolve(&connection, state.secrets.as_ref(), deployment_id, key)?
                .unwrap_or_default(),
        )
    };
    let user = env("MYSQL_USER")?;
    let database = env("MYSQL_DATABASE")?;
    Ok((
        target,
        if user.is_empty() {
            project_name.clone()
        } else {
            user
        },
        env("MYSQL_PASSWORD")?,
        if database.is_empty() {
            project_name
        } else {
            database
        },
    ))
}

fn mysqldump_args(user: &str, password: &str, database: &str) -> Vec<String> {
    let mut args = vec![
        "compose".to_string(),
        "exec".to_string(),
        "-T".to_string(),
        "mysql".to_string(),
        "mysqldump".to_string(),
        "--single-transaction".to_string(),
        "--quick".to_string(),
        "--skip-lock-tables".to_string(),
        "-u".to_string(),
        user.to_string(),
    ];
    if !password.is_empty() {
        args.push(format!("-p{password}"));
    }
    args.push(database.to_string());
    args
}

pub fn backup(
    state: &AppState,
    data_dir: &Path,
    deployment_id: &str,
) -> Result<DatabaseBackup, String> {
    let (target, user, password, database) = mysql_connection(state, deployment_id)?;

    let args = mysqldump_args(&user, &password, &database);
    let (success, stdout, stderr) = runner::capture_target_stdout(&target, "docker", &args)?;
    if !success {
        return Err(format!("mysqldump 失败: {}", stderr.trim()));
    }
    if stdout.is_empty() {
        return Err("mysqldump 输出为空".to_string());
    }

    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let directory = backup_directory(data_dir, deployment_id)?;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(&stdout)
        .map_err(|error| format!("压缩备份失败: {error}"))?;
    let compressed = encoder
        .finish()
        .map_err(|error| format!("压缩备份失败: {error}"))?;
    let path = directory.join(format!("{millis}.sql.gz"));
    fs::write(&path, &compressed).map_err(|error| format!("写入备份失败: {error}"))?;
    Ok(DatabaseBackup {
        path: path.to_string_lossy().to_string(),
        bytes: compressed.len(),
    })
}

fn read_backup_sql(directory: &Path, name: &str) -> Result<(PathBuf, Vec<u8>), String> {
    if name.contains('/')
        || name.contains('\\')
        || !(name.ends_with(".sql") || name.ends_with(".sql.gz"))
    {
        return Err("非法备份文件名".to_string());
    }
    let path = directory.join(name);
    let raw = fs::read(&path).map_err(|error| format!("读取备份失败: {error}"))?;
    let sql = if name.ends_with(".gz") {
        let mut decoder = GzDecoder::new(raw.as_slice());
        let mut decoded = Vec::new();
        decoder
            .read_to_end(&mut decoded)
            .map_err(|error| format!("解压备份失败: {error}"))?;
        decoded
    } else {
        raw
    };
    Ok((path, sql))
}

pub fn restore(
    state: &AppState,
    data_dir: &Path,
    deployment_id: &str,
    name: &str,
) -> Result<RestoreResult, String> {
    let directory = backup_directory(data_dir, deployment_id)?;
    let (_, sql) = read_backup_sql(&directory, name)?;
    let snapshot = backup(state, data_dir, deployment_id)?;
    let (target, user, password, database) = mysql_connection(state, deployment_id)?;

    let mut args = vec![
        "compose".to_string(),
        "exec".to_string(),
        "-T".to_string(),
        "mysql".to_string(),
        "mysql".to_string(),
        "-u".to_string(),
        user,
    ];
    if !password.is_empty() {
        args.push(format!("-p{password}"));
    }
    args.push(database);
    let (success, stderr) = runner::run_target_with_stdin(&target, "docker", &args, &sql)?;
    if !success {
        return Err(format!("恢复失败: {}", stderr.trim()));
    }
    Ok(RestoreResult {
        snapshot_path: snapshot.path,
        bytes: sql.len(),
    })
}

pub fn download(
    data_dir: &Path,
    download_dir: &Path,
    deployment_id: &str,
    name: &str,
) -> Result<String, String> {
    if name.contains('/')
        || name.contains('\\')
        || !(name.ends_with(".sql") || name.ends_with(".sql.gz"))
    {
        return Err("非法备份文件名".to_string());
    }
    let source = backup_directory(data_dir, deployment_id)?.join(name);
    if !source.exists() {
        return Err(format!("备份不存在: {name}"));
    }
    fs::create_dir_all(download_dir).map_err(|error| format!("创建下载目录失败: {error}"))?;
    let destination = download_dir.join(name);
    fs::copy(&source, &destination).map_err(|error| format!("导出备份失败: {error}"))?;
    Ok(destination.to_string_lossy().to_string())
}

/// 在服务器执行结构迁移（`php artisan migration r`）。
///
/// `module` 非空时只迁移该 scope（`--m=<module>`），避免无关模块的
/// 数据库连接失败阻塞本应用的迁移。
pub fn migrate(
    state: &AppState,
    deployment_id: &str,
    module: Option<&str>,
) -> Result<String, String> {
    let context = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        crate::deploy_context::load(&connection, deployment_id)?
    };
    if context.target.kind == "filesystem" {
        return Err("filesystem 目标没有容器，数据库运维命令不可用".to_string());
    }
    let args = migration_args(module)?;
    // 迁移要在 php 容器里执行；项目停着时先把 compose 声明的服务补齐。
    let ready = crate::services::containers::ensure_services_for(&context.target)?;
    let (success, output) = runner::capture_target_command(&context.target, "docker", &args)?;
    if !success {
        return Err(format!("迁移失败: {}\n{ready}", output.trim()));
    }
    Ok(format!("{ready}\n{output}"))
}

/// 上传 `data_dir/db/<deployment>/` 下的 SQL，再执行 `artisan db:seed --dir=/var/www/db`。
pub fn seed(state: &AppState, data_dir: &Path, deployment_id: &str) -> Result<String, String> {
    let context = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        crate::deploy_context::load(&connection, deployment_id)?
    };
    if context.target.kind == "filesystem" {
        return Err("filesystem 目标没有容器，数据库运维命令不可用".to_string());
    }

    let local_dir = data_dir.join("db").join(deployment_id);
    let mut transcript = String::new();
    let remote_dir = format!("{}/src/db", context.remote_path);
    if local_dir.is_dir() {
        let mut files = fs::read_dir(&local_dir)
            .map_err(|error| format!("读取 seed 目录失败: {error}"))?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| path.extension().map(|ext| ext == "sql").unwrap_or(false))
            .collect::<Vec<_>>();
        files.sort();
        if !files.is_empty() {
            runner::ensure_target_dir(&context.target, &remote_dir)?;
        }
        for file in files {
            let name = file
                .file_name()
                .map(|value| value.to_string_lossy().to_string())
                .unwrap_or_default();
            let destination = format!("{remote_dir}/{name}");
            runner::upload_to_target(&context.target, &file, &destination)?;
            transcript.push_str(&format!("上传 {name}\n"));
        }
    }

    let args = [
        "compose",
        "exec",
        "-T",
        "php",
        "php",
        "artisan",
        "db:seed",
        "--dir=/var/www/db",
    ]
    .map(str::to_string)
    .to_vec();
    let (success, output) = runner::capture_target_command(&context.target, "docker", &args)?;
    if !success {
        return Err(format!("Seed 失败: {}", output.trim()));
    }
    transcript.push_str(&output);
    Ok(transcript)
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// 版本号按数字段比较：1.0.10 > 1.0.9。
pub fn version_key(version: &str) -> Vec<u64> {
    version
        .trim()
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

fn sort_versions(versions: &mut [String]) {
    versions.sort_by_key(|version| version_key(version));
}

fn pending_versions(available: &[String], current: &str) -> Vec<String> {
    let current = version_key(current);
    available
        .iter()
        .filter(|version| version_key(version) > current)
        .cloned()
        .collect()
}

fn parse_scope_line(line: &str) -> Option<MigrationScopeStatus> {
    let mut parts = line.split('|');
    if parts.next()? != "SCOPE" {
        return None;
    }
    let scope = parts.next()?.trim();
    if scope.is_empty() {
        return None;
    }
    let current = parts.next().unwrap_or("").trim().to_string();
    let mut available: Vec<String> = parts
        .next()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect();
    sort_versions(&mut available);
    let pending = pending_versions(&available, &current);
    Some(MigrationScopeStatus {
        scope: scope.to_string(),
        path: String::new(),
        current,
        available,
        pending,
    })
}

fn local_scopes(root: &Path) -> Result<Vec<MigrationScopeStatus>, String> {
    let mut scopes = Vec::new();
    for (kind, base) in [
        ("module", root.join("src/App/Modules")),
        ("project", root.join("src/App/Projects")),
    ] {
        let Ok(entries) = fs::read_dir(&base) else {
            continue;
        };
        for entry in entries.flatten() {
            let directory = entry.path().join("data/migration");
            if !directory.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let current = fs::read_to_string(directory.join(".phalcon/migration-version"))
                .map(|value| value.trim().to_string())
                .unwrap_or_default();
            let mut available = Vec::new();
            for version_entry in
                fs::read_dir(&directory).map_err(|error| format!("读取迁移目录失败: {error}"))?
            {
                let version_entry =
                    version_entry.map_err(|error| format!("读取迁移版本失败: {error}"))?;
                if !version_entry.path().is_dir() {
                    continue;
                }
                let version = version_entry.file_name().to_string_lossy().to_string();
                if version.split('.').all(|part| part.parse::<u64>().is_ok()) {
                    available.push(version);
                }
            }
            sort_versions(&mut available);
            let pending = pending_versions(&available, &current);
            scopes.push(MigrationScopeStatus {
                scope: format!("{kind}:{name}"),
                path: directory.to_string_lossy().to_string(),
                current,
                available,
                pending,
            });
        }
    }
    scopes.sort_by(|left, right| left.scope.cmp(&right.scope));
    Ok(scopes)
}

fn remote_scope_script(root: &str) -> String {
    format!(
        r#"root={root}
for base in "$root"/src/App/Modules/*/data/migration "$root"/src/App/Projects/*/data/migration; do
  [ -d "$base" ] || continue
  case "$base" in
    */Modules/*) kind=module ;;
    *) kind=project ;;
  esac
  rest=${{base#"$root"/src/App/}}
  name=$(echo "$rest" | cut -d/ -f2)
  current=""
  [ -f "$base/.phalcon/migration-version" ] && current=$(tr -d '\r\n' < "$base/.phalcon/migration-version")
  versions=$(find "$base" -mindepth 1 -maxdepth 1 -type d -printf '%f\n' | grep -E '^[0-9]+(\.[0-9]+)*$' | sort -V | paste -sd, -)
  echo "SCOPE|$kind:$name|$current|$versions"
done
"#,
        root = shell_quote(root)
    )
}

fn status_for(
    context: &crate::deploy_context::DeploymentContext,
) -> Result<Vec<MigrationScopeStatus>, String> {
    if context.target.kind == "filesystem" {
        return local_scopes(Path::new(&context.remote_path));
    }
    let script = remote_scope_script(&context.remote_path);
    let (success, output) =
        runner::capture_target_command(&context.target, "sh", &["-lc".to_string(), script])?;
    if !success {
        return Err(format!("读取迁移状态失败: {}", output.trim()));
    }
    let mut scopes: Vec<MigrationScopeStatus> =
        output.lines().filter_map(parse_scope_line).collect();
    scopes.sort_by(|left, right| left.scope.cmp(&right.scope));
    Ok(scopes)
}

/// 各迁移 scope 的文件版本、已执行版本与待执行版本。
pub fn migration_status(state: &AppState, deployment_id: &str) -> Result<MigrationStatus, String> {
    let context = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        crate::deploy_context::load(&connection, deployment_id)?
    };
    let scopes = status_for(&context)?;
    let pending_total = scopes.iter().map(|scope| scope.pending.len()).sum();
    Ok(MigrationStatus {
        deployment_id: deployment_id.to_string(),
        target: context.target.kind.clone(),
        scopes,
        pending_total,
    })
}

fn classify_risk(text: &str) -> &'static str {
    let lower = text.to_ascii_lowercase();
    if [
        "drop table",
        "truncate",
        "delete from",
        "droptable",
        "dropcolumn",
        "dropindex",
    ]
    .iter()
    .any(|pattern| lower.contains(pattern))
    {
        "high"
    } else if [
        "alter table",
        "unique",
        "addindex",
        "addcolumn",
        "modifycolumn",
        "altercolumn",
        "execute(",
    ]
    .iter()
    .any(|pattern| lower.contains(pattern))
    {
        "medium"
    } else {
        "info"
    }
}

const RISK_NEEDLES: &[&str] = &[
    "drop table",
    "truncate",
    "droptable",
    "dropcolumn",
    "dropindex",
    "->drop(",
    "addindex",
    "addcolumn",
    "modifycolumn",
    "altercolumn",
    "execute(",
    "alter table",
    "delete from",
    "unique",
];

fn line_is_risky(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    RISK_NEEDLES.iter().any(|needle| lower.contains(needle))
}

fn scope_base(root: &str, scope: &str) -> Result<String, String> {
    let (kind, name) = scope
        .split_once(':')
        .ok_or_else(|| format!("非法 scope: {scope}"))?;
    let base = match kind {
        "module" => format!(
            "{}/src/App/Modules/{name}/data/migration",
            root.trim_end_matches(['/', '\\'])
        ),
        "project" => format!(
            "{}/src/App/Projects/{name}/data/migration",
            root.trim_end_matches(['/', '\\'])
        ),
        other => return Err(format!("未知 scope 类型: {other}")),
    };
    Ok(base)
}

fn local_version_plan(
    root: &Path,
    scope: &str,
    version: &str,
) -> Result<MigrationVersionPlan, String> {
    let directory = PathBuf::from(scope_base(&root.to_string_lossy(), scope)?).join(version);
    let mut files = Vec::new();
    let mut risks = Vec::new();
    for entry in fs::read_dir(&directory).map_err(|error| format!("读取迁移目录失败: {error}"))?
    {
        let entry = entry.map_err(|error| format!("读取迁移文件失败: {error}"))?;
        if !entry.path().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        files.push(name.clone());
        let content = fs::read_to_string(entry.path()).unwrap_or_default();
        for (index, line) in content.lines().enumerate() {
            if line_is_risky(line) {
                risks.push(MigrationRisk {
                    file: name.clone(),
                    line: (index + 1) as u32,
                    level: classify_risk(line).to_string(),
                    text: line.trim().chars().take(200).collect(),
                });
            }
        }
    }
    files.sort();
    Ok(MigrationVersionPlan {
        scope: scope.to_string(),
        version: version.to_string(),
        files,
        risks,
    })
}

fn remote_version_plan(
    target: &runner::Target,
    root: &str,
    scope: &str,
    version: &str,
) -> Result<MigrationVersionPlan, String> {
    let directory = format!("{}/{version}", scope_base(root, scope)?);
    let script = format!(
        r#"dir={dir}
for f in "$dir"/*; do
  [ -f "$f" ] || continue
  echo "FILE|$(basename "$f")"
done
grep -nHE '{pattern}' "$dir"/* 2>/dev/null | head -80 | sed 's/^/RISK|/'
"#,
        dir = shell_quote(&directory),
        pattern = RISK_PATTERN
    );
    let (success, output) =
        runner::capture_target_command(target, "sh", &["-lc".to_string(), script])?;
    if !success {
        return Err(format!("读取迁移文件失败: {}", output.trim()));
    }

    let mut files = Vec::new();
    let mut risks = Vec::new();
    for line in output.lines() {
        if let Some(name) = line.strip_prefix("FILE|") {
            files.push(name.to_string());
        } else if let Some(body) = line.strip_prefix("RISK|") {
            let mut parts = body.splitn(3, ':');
            let file = parts.next().unwrap_or("");
            let line_number = parts
                .next()
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            let text = parts.next().unwrap_or("").trim();
            risks.push(MigrationRisk {
                file: file.rsplit('/').next().unwrap_or(file).to_string(),
                line: line_number,
                level: classify_risk(text).to_string(),
                text: text.chars().take(200).collect(),
            });
        }
    }
    files.sort();
    Ok(MigrationVersionPlan {
        scope: scope.to_string(),
        version: version.to_string(),
        files,
        risks,
    })
}

/// 待执行迁移的文件清单与高风险写法提示。
pub fn migration_plan(state: &AppState, deployment_id: &str) -> Result<MigrationPlan, String> {
    let context = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        crate::deploy_context::load(&connection, deployment_id)?
    };
    let scopes = status_for(&context)?;
    let mut versions = Vec::new();
    for scope in &scopes {
        for version in &scope.pending {
            versions.push(if context.target.kind == "filesystem" {
                local_version_plan(Path::new(&context.remote_path), &scope.scope, version)?
            } else {
                remote_version_plan(&context.target, &context.remote_path, &scope.scope, version)?
            });
        }
    }
    Ok(MigrationPlan {
        deployment_id: deployment_id.to_string(),
        pending_total: versions.len(),
        versions,
    })
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::new();
    for chunk in input.chunks(3) {
        let first = chunk[0];
        let second = *chunk.get(1).unwrap_or(&0);
        let third = *chunk.get(2).unwrap_or(&0);
        output.push(TABLE[(first >> 2) as usize] as char);
        output.push(TABLE[(((first & 0b11) << 4) | (second >> 4)) as usize] as char);
        output.push(if chunk.len() > 1 {
            TABLE[(((second & 0b1111) << 2) | (third >> 6)) as usize] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            TABLE[(third & 0b111111) as usize] as char
        } else {
            '='
        });
    }
    output
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn remote_sql_script(remote_path: &str, sql: &str) -> String {
    format!(
        "cd {root}\nset -a\n. ./.env\nset +a\ndocker compose exec -T -e MYSQL_PWD=\"$MYSQL_PASSWORD\" mysql mysql -u\"$MYSQL_USER\" -D\"$MYSQL_DATABASE\" -N -B --raw -e \"$(printf '%s' '{encoded}' | base64 -d)\"\n",
        root = shell_quote(remote_path),
        encoded = base64_encode(sql.as_bytes()),
    )
}

#[derive(Debug, Clone, PartialEq)]
struct ColumnMeta {
    name: String,
    data_type: String,
}

/// 列名命中这些关键字时按敏感数据脱敏。
fn is_sensitive_column(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    [
        "PASSWORD",
        "SECRET",
        "TOKEN",
        "PRIVATE_KEY",
        "APP_KEY",
        "PHONE",
        "MOBILE",
        "EMAIL",
        "ID_CARD",
        "IDENTITY",
        "BANK_CARD",
    ]
    .iter()
    .any(|needle| upper.contains(needle))
}

/// 脱敏值必须能写回原列，因此返回的是“最终 SQL 文本”的表达式：
/// 字符串/时间带引号，数字直接给 0。
fn mask_literal(data_type: &str) -> &'static str {
    match data_type.to_ascii_lowercase().as_str() {
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "decimal"
        | "numeric" | "float" | "double" | "real" | "bit" => "0",
        "year" => "1970",
        "date" => "'''1970-01-01'''",
        "datetime" | "timestamp" => "'''1970-01-01 00:00:00'''",
        "time" => "'''00:00:00'''",
        "binary" | "varbinary" | "blob" | "tinyblob" | "mediumblob" | "longblob" => "''''''",
        _ => "'''***'''",
    }
}

/// 生成逐行 `INSERT INTO ... VALUES (...);` 的 SELECT；敏感列输出脱敏值。
fn insert_select(table: &str, columns: &[ColumnMeta], limit: u64) -> String {
    let table_quoted = format!("`{}`", table.replace('`', "``"));
    let column_list = columns
        .iter()
        .map(|column| format!("`{}`", column.name.replace('`', "``")))
        .collect::<Vec<_>>()
        .join(", ");
    let prefix = format!("INSERT INTO {table_quoted} ({column_list}) VALUES (");
    let values = columns
        .iter()
        .map(|column| {
            let quoted = format!("`{}`", column.name.replace('`', "``"));
            if is_sensitive_column(&column.name) {
                format!(
                    "IF({quoted} IS NULL, 'NULL', {})",
                    mask_literal(&column.data_type)
                )
            } else {
                format!("COALESCE(QUOTE({quoted}), 'NULL')")
            }
        })
        .collect::<Vec<_>>()
        .join(", ', ', ");
    format!(
        "SELECT CONCAT('{}', {}, ');') FROM {}{};",
        prefix.replace('\'', "''"),
        values,
        table_quoted,
        if limit > 0 {
            format!(" LIMIT {limit}")
        } else {
            String::new()
        }
    )
}

fn is_dump_noise(line: &str) -> bool {
    line.starts_with("time=") || line.starts_with("level=warning") || line.trim().is_empty()
}

fn parse_column_metadata(output: &str) -> BTreeMap<String, Vec<ColumnMeta>> {
    let mut grouped: BTreeMap<String, Vec<ColumnMeta>> = BTreeMap::new();
    for line in output.lines() {
        if is_dump_noise(line) {
            continue;
        }
        let mut parts = line.split('\t');
        let (Some(table), Some(column)) = (parts.next(), parts.next()) else {
            continue;
        };
        let extra = parts.next().unwrap_or("");
        let data_type = parts.next().unwrap_or("").to_string();
        if table.is_empty() || column.is_empty() {
            continue;
        }
        if extra.contains("VIRTUAL GENERATED") || extra.contains("STORED GENERATED") {
            continue;
        }
        grouped
            .entry(table.to_string())
            .or_default()
            .push(ColumnMeta {
                name: column.to_string(),
                data_type,
            });
    }
    grouped
}

fn split_dump_output(output: &str) -> Result<Vec<(String, String)>, String> {
    let mut files: Vec<(String, String)> = Vec::new();
    let mut current: Option<(String, String)> = None;
    for line in output.lines() {
        if let Some(table) = line.strip_prefix("@@PHADMIN_TABLE ") {
            if let Some(entry) = current.take() {
                files.push(entry);
            }
            current = Some((table.trim().to_string(), String::new()));
            continue;
        }
        if line.trim() == "@@PHADMIN_END" {
            if let Some(entry) = current.take() {
                files.push(entry);
            }
            continue;
        }
        let Some((_, content)) = current.as_mut() else {
            continue;
        };
        if is_dump_noise(line) {
            continue;
        }
        if line.starts_with("ERROR") {
            return Err(line.trim().to_string());
        }
        content.push_str(line);
        content.push('\n');
    }
    if let Some(entry) = current.take() {
        files.push(entry);
    }
    Ok(files)
}

fn sanitize_file_name(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "table".to_string()
    } else {
        sanitized
    }
}

/// 生产 → 本地：按表白名单 / 行数上限导出 INSERT 语句，敏感列脱敏。
pub fn pull(
    state: &AppState,
    data_dir: &Path,
    deployment_id: &str,
    tables: &[String],
    limit: u64,
) -> Result<PullManifest, String> {
    let (target, _user, _password, database) = mysql_connection(state, deployment_id)?;
    if target.kind == "filesystem" {
        return Err("filesystem 目标没有容器，数据库运维命令不可用".to_string());
    }

    let meta_sql = "SELECT c.table_name, c.column_name, c.extra, c.data_type FROM information_schema.columns c JOIN information_schema.tables t ON t.table_schema = c.table_schema AND t.table_name = c.table_name WHERE c.table_schema = DATABASE() AND t.table_type = 'BASE TABLE' ORDER BY c.table_name, c.ordinal_position";
    let (success, output) = runner::capture_target_command(
        &target,
        "sh",
        &[
            "-lc".to_string(),
            remote_sql_script(&target.remote_path, meta_sql),
        ],
    )?;
    if !success {
        return Err(format!("读取表结构失败: {}", output.trim()));
    }
    let mut columns = parse_column_metadata(&output);
    if columns.is_empty() {
        return Err("数据库没有可拉取的表".to_string());
    }
    if !tables.is_empty() {
        for table in tables {
            if !columns.contains_key(table) {
                return Err(format!("表不存在或没有可拉取列: {table}"));
            }
        }
        columns.retain(|table, _| tables.iter().any(|requested| requested == table));
    }

    let mut script = format!(
        "cd {}\nset -a\n. ./.env\nset +a\nrun_sql() {{\n  docker compose exec -T -e MYSQL_PWD=\"$MYSQL_PASSWORD\" mysql mysql -u\"$MYSQL_USER\" -D\"$MYSQL_DATABASE\" -N -B --raw -e \"$1\"\n}}\n",
        shell_quote(&target.remote_path)
    );
    for (table, table_columns) in &columns {
        let sql = insert_select(table, table_columns, limit);
        script.push_str(&format!(
            "echo '@@PHADMIN_TABLE {table}'\nrun_sql \"$(printf '%s' '{}' | base64 -d)\"\n",
            base64_encode(sql.as_bytes())
        ));
    }
    script.push_str("echo '@@PHADMIN_END'\n");
    let (success, output) =
        runner::capture_target_command(&target, "sh", &["-lc".to_string(), script])?;
    let files = match split_dump_output(&output) {
        Ok(files) => files,
        Err(error) => return Err(format!("拉取失败: {error}")),
    };
    if !success {
        return Err(format!("拉取失败: {}", output.trim()));
    }

    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let directory = data_dir
        .join("db")
        .join(deployment_id)
        .join("pull")
        .join(millis.to_string());
    fs::create_dir_all(&directory).map_err(|error| format!("创建拉取目录失败: {error}"))?;

    let mut masked_columns: Vec<String> = columns
        .values()
        .flatten()
        .filter(|column| is_sensitive_column(&column.name))
        .map(|column| column.name.clone())
        .collect();
    masked_columns.sort();
    masked_columns.dedup();

    let mut pulled = Vec::new();
    for (table, content) in files {
        if content.trim().is_empty() {
            continue;
        }
        let file = format!("{}.sql", sanitize_file_name(&table));
        fs::write(directory.join(&file), content.as_bytes())
            .map_err(|error| format!("写入 {file} 失败: {error}"))?;
        pulled.push(PullTable {
            table,
            file,
            rows: content.lines().count(),
            bytes: content.len() as u64,
            sha256: sha256_hex(content.as_bytes()),
        });
    }
    let manifest = PullManifest {
        deployment_id: deployment_id.to_string(),
        database,
        directory: directory.to_string_lossy().to_string(),
        limit,
        masked_columns,
        tables: pulled,
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    fs::write(
        directory.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).map_err(|error| format!("写入清单失败: {error}"))?,
    )
    .map_err(|error| format!("写入清单失败: {error}"))?;
    Ok(manifest)
}

pub(crate) fn local_sql_path(
    data_dir: &Path,
    deployment_id: &str,
    file: &str,
) -> Result<PathBuf, String> {
    let normalized = file.trim().replace('\\', "/");
    if normalized.is_empty() || normalized.starts_with('/') || normalized.contains(':') {
        return Err("SQL 文件必须是项目数据目录下的相对路径".to_string());
    }
    if normalized
        .split('/')
        .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return Err("SQL 文件路径不能包含 . 或 ..".to_string());
    }
    Ok(data_dir.join("db").join(deployment_id).join(normalized))
}

pub fn read_push_sql(data_dir: &Path, deployment_id: &str, file: &str) -> Result<String, String> {
    let path = local_sql_path(data_dir, deployment_id, file)?;
    fs::read_to_string(&path)
        .map_err(|error| format!("读取 SQL 文件失败 {}: {error}", path.display()))
}

/// 按分号拆分 SQL，跳过注释并正确处理字符串 / 反引号里的分号。
pub fn split_sql_statements(sql: &str) -> Vec<String> {
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut chars = sql.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(character) = chars.next() {
        if let Some(active) = quote {
            current.push(character);
            if character == '\\' {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            } else if character == active {
                quote = None;
            }
            continue;
        }
        match character {
            '\'' | '"' | '`' => {
                quote = Some(character);
                current.push(character);
            }
            '-' if chars.peek() == Some(&'-') => {
                for next in chars.by_ref() {
                    if next == '\n' {
                        break;
                    }
                }
                current.push('\n');
            }
            '#' => {
                for next in chars.by_ref() {
                    if next == '\n' {
                        break;
                    }
                }
                current.push('\n');
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '*' && chars.peek() == Some(&'/') {
                        chars.next();
                        break;
                    }
                }
                current.push(' ');
            }
            ';' => {
                let statement = current.trim().to_string();
                if !statement.is_empty() {
                    statements.push(statement);
                }
                current.clear();
            }
            _ => current.push(character),
        }
    }
    let statement = current.trim().to_string();
    if !statement.is_empty() {
        statements.push(statement);
    }
    statements
}

fn insert_target(statement: &str) -> Option<String> {
    let mut expect_table = false;
    for token in statement.split_whitespace() {
        if expect_table {
            return Some(
                token
                    .split('(')
                    .next()
                    .unwrap_or(token)
                    .trim_matches('`')
                    .to_string(),
            );
        }
        if token.eq_ignore_ascii_case("INTO") {
            expect_table = true;
        }
    }
    None
}

/// 只允许往白名单表 INSERT / REPLACE，防止计划夹带 DDL 或其它语句。
pub fn validate_push_sql(sql: &str, allowed_tables: &[String]) -> Result<usize, String> {
    if allowed_tables.is_empty() {
        return Err("push 必须提供表白名单".to_string());
    }
    let statements = split_sql_statements(sql);
    for statement in &statements {
        let upper = statement.to_ascii_uppercase();
        if !(upper.starts_with("INSERT") || upper.starts_with("REPLACE")) {
            return Err(format!(
                "只允许 INSERT / REPLACE 语句: {}",
                statement.chars().take(60).collect::<String>()
            ));
        }
        let table = insert_target(statement).ok_or_else(|| {
            format!(
                "无法解析目标表: {}",
                statement.chars().take(60).collect::<String>()
            )
        })?;
        if !allowed_tables.iter().any(|allowed| allowed == &table) {
            return Err(format!("表不在白名单: {table}"));
        }
    }
    Ok(statements.len())
}

/// 本地 SQL → 生产：校验 checksum / 表白名单后，在一个事务里执行。
pub fn push(
    state: &AppState,
    data_dir: &Path,
    deployment_id: &str,
    file: &str,
    checksum: &str,
    allowed_tables: &[String],
) -> Result<PushResult, String> {
    let sql = read_push_sql(data_dir, deployment_id, file)?;
    let actual = sha256_hex(sql.as_bytes());
    if actual != checksum {
        return Err(format!(
            "SQL 文件已变化（计划 {checksum}，当前 {actual}），请重新创建计划"
        ));
    }
    let statements = validate_push_sql(&sql, allowed_tables)?;
    if statements == 0 {
        return Err("SQL 文件没有可执行的语句".to_string());
    }

    let (target, user, password, database) = mysql_connection(state, deployment_id)?;
    if target.kind == "filesystem" {
        return Err("filesystem 目标没有容器，数据库运维命令不可用".to_string());
    }
    let wrapped = format!("SET autocommit=0;\nSTART TRANSACTION;\n{sql}\nCOMMIT;\n");
    let mut args = vec![
        "compose".to_string(),
        "exec".to_string(),
        "-T".to_string(),
        "mysql".to_string(),
        "mysql".to_string(),
        "-u".to_string(),
        user,
    ];
    if !password.is_empty() {
        args.push(format!("-p{password}"));
    }
    args.push(database);
    let (success, stderr) =
        runner::run_target_with_stdin(&target, "docker", &args, wrapped.as_bytes())?;
    if !success {
        return Err(format!("执行失败（事务已回滚）: {}", stderr.trim()));
    }

    let mut tables = allowed_tables.to_vec();
    tables.sort();
    tables.dedup();
    Ok(PushResult {
        file: file.to_string(),
        statements,
        bytes: sql.len(),
        tables,
    })
}

fn migration_args(module: Option<&str>) -> Result<Vec<String>, String> {
    let mut args = [
        "compose",
        "exec",
        "-T",
        "php",
        "php",
        "artisan",
        "migration",
        "r",
    ]
    .map(str::to_string)
    .to_vec();
    if let Some(module) = module {
        if module.is_empty()
            || !module.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '_' | '-')
            })
        {
            return Err(format!("模块名不合法: {module}"));
        }
        args.push("--m".to_string());
        args.push(module.to_string());
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::sync::{Arc, Mutex};

    use crate::secrets::MemoryStore;

    #[test]
    fn builds_migration_args_with_optional_module() {
        assert_eq!(
            migration_args(None)
                .expect("args")
                .last()
                .map(String::as_str),
            Some("r")
        );
        let args = migration_args(Some("tao")).expect("args");
        assert_eq!(
            &args[args.len() - 2..],
            &["--m".to_string(), "tao".to_string()]
        );
        assert!(migration_args(Some("tao; rm -rf /")).is_err());
    }

    #[test]
    fn builds_mysqldump_args_with_optional_password() {
        let args = mysqldump_args("demo", "secret", "demo");
        assert!(args.contains(&"-psecret".to_string()));
        assert_eq!(args.last().map(String::as_str), Some("demo"));
        assert!(
            !mysqldump_args("demo", "", "demo")
                .iter()
                .any(|arg| arg.starts_with("-p"))
        );
    }

    #[test]
    fn rejects_backup_names_with_path_separators() {
        let data_dir = std::env::temp_dir().join("phadmin-download-test");
        assert!(download(&data_dir, &data_dir, "deploy", "../x.sql").is_err());
        assert!(download(&data_dir, &data_dir, "deploy", "x.txt").is_err());
    }

    #[test]
    fn reads_plain_and_gzipped_backups() {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let directory = std::env::temp_dir().join(format!("phadmin-backup-read-{millis}"));
        fs::create_dir_all(&directory).expect("temp dir");
        fs::write(directory.join("a.sql"), b"SELECT 1;").expect("plain backup");
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(b"SELECT 2;").expect("gzip");
        fs::write(directory.join("b.sql.gz"), encoder.finish().expect("gzip")).expect("gz backup");

        assert_eq!(
            read_backup_sql(&directory, "a.sql").expect("plain").1,
            b"SELECT 1;"
        );
        assert_eq!(
            read_backup_sql(&directory, "b.sql.gz").expect("gz").1,
            b"SELECT 2;"
        );
        assert!(read_backup_sql(&directory, "../a.sql").is_err());
        assert!(read_backup_sql(&directory, "missing.sql").is_err());

        fs::remove_dir_all(directory).expect("cleanup");
    }

    #[test]
    fn prunes_old_local_backups() {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let data_dir = std::env::temp_dir().join(format!("phadmin-prune-{millis}"));
        let directory = backup_directory(&data_dir, "deploy-1").expect("backup dir");
        for name in ["1.sql.gz", "2.sql.gz", "3.sql.gz", "note.txt"] {
            fs::write(directory.join(name), b"x").expect("file");
        }

        assert_eq!(prune_backups(&data_dir, "deploy-1", 2).expect("prune"), 1);
        let remaining: Vec<String> = fs::read_dir(&directory)
            .expect("read")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        assert!(remaining.contains(&"2.sql.gz".to_string()));
        assert!(remaining.contains(&"3.sql.gz".to_string()));
        assert!(remaining.contains(&"note.txt".to_string()));
        assert!(!remaining.contains(&"1.sql.gz".to_string()));

        fs::remove_dir_all(data_dir).expect("cleanup");
    }

    #[test]
    fn sorts_versions_numerically() {
        assert!(version_key("1.0.10") > version_key("1.0.9"));
        let status =
            parse_scope_line("SCOPE|module:tao|1.0.0|1.0.10,1.0.1,1.0.0").expect("scope line");
        assert_eq!(status.available, vec!["1.0.0", "1.0.1", "1.0.10"]);
        assert_eq!(status.pending, vec!["1.0.1", "1.0.10"]);
        assert!(parse_scope_line("noise").is_none());
        assert!(parse_scope_line("SCOPE||1.0.0|1.0.1").is_none());
    }

    fn migration_state(root: &Path) -> AppState {
        let connection = rusqlite::Connection::open_in_memory().expect("memory db");
        crate::db::migrate(&connection).expect("migrate");
        connection
            .execute_batch(&format!(
                "INSERT INTO servers (id, name, host, environment, status, latency, kind, port, username)
                    VALUES ('s1', 's1', '', 'test', 'running', '0', 'filesystem', 0, '');
                 INSERT INTO projects (id, name, title) VALUES ('p1', 'demo', 'demo');
                 INSERT INTO deployments (id, server_id, project_id, remote_path)
                    VALUES ('deploy-1', 's1', 'p1', '{}');",
                root.to_string_lossy().replace('\'', "''")
            ))
            .expect("fixture");
        AppState {
            db: Mutex::new(connection),
            runs: Mutex::new(HashMap::new()),
            canceled: Mutex::new(HashSet::new()),
            syncs: Mutex::new(HashSet::new()),
            secrets: Arc::new(MemoryStore::default()),
            tunnels: Mutex::new(HashMap::new()),
        }
    }

    #[test]
    fn migration_status_and_plan_scan_local_versions() {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("phadmin-migration-{millis}"));
        let migration = root.join("src/App/Modules/tao/data/migration");
        fs::create_dir_all(migration.join(".phalcon")).expect("dirs");
        fs::write(migration.join(".phalcon/migration-version"), "1.0.0").expect("version");
        for version in ["1.0.0", "1.0.1", "1.0.10"] {
            fs::create_dir_all(migration.join(version)).expect("version dir");
        }
        fs::write(
            migration.join("1.0.1/tao_demo.php"),
            "<?php\n$this->table('x');\n$sql = 'DROP TABLE x';\n$index = 'addIndex';\n",
        )
        .expect("migration file");
        fs::write(
            migration.join("1.0.10/tao_page.php"),
            "<?php\n// ALTER TABLE tao_page\n",
        )
        .expect("migration file");

        let state = migration_state(&root);
        let status = migration_status(&state, "deploy-1").expect("status");
        assert_eq!(status.scopes.len(), 1);
        assert_eq!(status.scopes[0].current, "1.0.0");
        assert_eq!(status.scopes[0].pending, vec!["1.0.1", "1.0.10"]);
        assert_eq!(status.pending_total, 2);

        let plan = migration_plan(&state, "deploy-1").expect("plan");
        assert_eq!(plan.pending_total, 2);
        let first = &plan.versions[0];
        assert_eq!(first.version, "1.0.1");
        assert_eq!(first.files, vec!["tao_demo.php"]);
        assert!(first.risks.iter().any(|risk| risk.level == "high"));
        assert!(first.risks.iter().any(|risk| risk.level == "medium"));
        assert!(
            plan.versions[1]
                .risks
                .iter()
                .any(|risk| risk.level == "medium")
        );

        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn base64_encodes_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn builds_masked_insert_select() {
        let columns = vec![
            column("id", "int"),
            column("password", "varchar"),
            column("email_at", "int"),
            column("name", "varchar"),
        ];
        let sql = insert_select("tao_user", &columns, 5);
        assert!(sql.starts_with(
            "SELECT CONCAT('INSERT INTO `tao_user` (`id`, `password`, `email_at`, `name`) VALUES (', "
        ));
        assert!(sql.contains("COALESCE(QUOTE(`id`), 'NULL')"));
        assert!(sql.contains("IF(`password` IS NULL, 'NULL', '''***''')"));
        assert!(sql.contains("IF(`email_at` IS NULL, 'NULL', 0)"));
        assert!(sql.ends_with("FROM `tao_user` LIMIT 5;"));
        assert!(insert_select("t", &columns, 0).ends_with("FROM `t`;"));
    }

    fn column(name: &str, data_type: &str) -> ColumnMeta {
        ColumnMeta {
            name: name.to_string(),
            data_type: data_type.to_string(),
        }
    }

    #[test]
    fn parses_column_metadata_and_skips_generated() {
        let output = "time=\"x\" level=warning msg=\"noise\"\ntao_user\tid\t\tint\ntao_user\tfull_name\tVIRTUAL GENERATED\tvarchar\ntao_user\tcreated_at\tDEFAULT_GENERATED\tdatetime\n";
        let grouped = parse_column_metadata(output);
        assert_eq!(
            grouped["tao_user"],
            vec![column("id", "int"), column("created_at", "datetime")]
        );
    }

    #[test]
    fn splits_dump_output_by_table_and_reports_errors() {
        let output = "@@PHADMIN_TABLE a\nINSERT INTO `a` VALUES (1);\n@@PHADMIN_TABLE b\nINSERT INTO `b` VALUES (2);\n@@PHADMIN_END\n";
        let files = split_dump_output(output).expect("files");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].0, "a");
        assert!(files[0].1.contains("INSERT INTO `a`"));
        assert!(
            split_dump_output("@@PHADMIN_TABLE a\nERROR 1146 (42S02): Table missing\n").is_err()
        );
    }

    #[test]
    fn splits_sql_respecting_strings_and_comments() {
        let sql = "INSERT INTO t VALUES ('a;b'); -- comment ;\nINSERT INTO t VALUES (\"c;d\");";
        let statements = split_sql_statements(sql);
        assert_eq!(statements.len(), 2);
        assert!(statements[0].contains("'a;b'"));
    }

    #[test]
    fn push_validation_allows_whitelisted_insert_only() {
        let allowed = vec!["tao_user".to_string()];
        let sql = "INSERT INTO `tao_user` (`id`) VALUES (1);\nREPLACE INTO tao_user VALUES (2);";
        assert_eq!(validate_push_sql(sql, &allowed).expect("ok"), 2);
        assert!(validate_push_sql("DROP TABLE tao_user;", &allowed).is_err());
        assert!(validate_push_sql("INSERT INTO other VALUES (1);", &allowed).is_err());
        assert!(validate_push_sql(sql, &[]).is_err());
        // 字符串里的关键字不影响判断
        assert_eq!(
            validate_push_sql("INSERT INTO tao_user VALUES ('DROP TABLE x;');", &allowed)
                .expect("string"),
            1
        );
    }

    #[test]
    fn local_sql_path_rejects_escape() {
        let dir = std::env::temp_dir();
        assert!(local_sql_path(&dir, "deploy", "../x.sql").is_err());
        assert!(local_sql_path(&dir, "deploy", "C:/x.sql").is_err());
        assert!(
            local_sql_path(&dir, "deploy", "pull/1/a.sql")
                .expect("ok")
                .ends_with("a.sql")
        );
    }

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
