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
}
