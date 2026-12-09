use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::Serialize;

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
}
