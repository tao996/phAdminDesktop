//! 本地开发库：把 `db pull` 导出的 SQL 导入本机 MySQL。
//!
//! 连接信息存 `settings`（不含密码），密码存 OS 凭据管理器。

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::db;
use crate::secrets::SecretStore;

const SETTING_PREFIX: &str = "local_database:";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocalDatabase {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub database: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalDatabaseInfo {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub database: String,
    pub has_password: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportResult {
    pub file: String,
    pub database: String,
    pub statements: usize,
    pub bytes: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalDump {
    pub file: String,
    pub path: String,
    pub tables: Vec<String>,
    pub mode: String,
    pub bytes: u64,
    pub sha256: String,
}

fn setting_key(deployment_id: &str) -> String {
    format!("{SETTING_PREFIX}{deployment_id}")
}

fn password_account(deployment_id: &str) -> String {
    format!("local-database/{deployment_id}")
}

fn validate(config: &LocalDatabase) -> Result<(), String> {
    if config.host.trim().is_empty() {
        return Err("本地数据库 host 不能为空".to_string());
    }
    if config.port == 0 {
        return Err("本地数据库端口不合法".to_string());
    }
    if config.user.trim().is_empty() {
        return Err("本地数据库用户名不能为空".to_string());
    }
    validate_identifier(&config.database)
}

fn validate_identifier(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 64
        || !value.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '_' || character == '-'
        })
    {
        return Err(format!(
            "数据库名不合法（字母/数字/下划线/短横线）: {value}"
        ));
    }
    Ok(())
}

fn validate_table_name(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 64
        || !value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '$' | '-')
        })
    {
        return Err(format!("表名不合法: {value}"));
    }
    Ok(())
}

pub fn load(connection: &Connection, deployment_id: &str) -> Result<Option<LocalDatabase>, String> {
    let Some(raw) = db::get_setting(connection, &setting_key(deployment_id))? else {
        return Ok(None);
    };
    serde_json::from_str(&raw)
        .map(Some)
        .map_err(|error| format!("本地数据库配置损坏: {error}"))
}

pub fn show(
    connection: &Connection,
    store: &dyn SecretStore,
    deployment_id: &str,
) -> Result<Option<LocalDatabaseInfo>, String> {
    let Some(config) = load(connection, deployment_id)? else {
        return Ok(None);
    };
    let has_password = store.get(&password_account(deployment_id))?.is_some();
    Ok(Some(LocalDatabaseInfo {
        host: config.host,
        port: config.port,
        user: config.user,
        database: config.database,
        has_password,
    }))
}

pub fn save(
    connection: &Connection,
    store: &dyn SecretStore,
    deployment_id: &str,
    config: &LocalDatabase,
    password: Option<&str>,
) -> Result<LocalDatabaseInfo, String> {
    validate(config)?;
    let raw = serde_json::to_string(config)
        .map_err(|error| format!("编码本地数据库配置失败: {error}"))?;
    db::set_setting(connection, &setting_key(deployment_id), &raw)?;
    if let Some(password) = password {
        if password.is_empty() {
            store.delete(&password_account(deployment_id))?;
        } else {
            store.set(&password_account(deployment_id), password)?;
        }
    }
    show(connection, store, deployment_id)?.ok_or_else(|| "保存本地数据库配置失败".to_string())
}

fn run_mysql(
    config: &LocalDatabase,
    password: &str,
    args: &[String],
    stdin: Option<&[u8]>,
) -> Result<(), String> {
    let mut command = Command::new("mysql");
    command
        .arg("--protocol=TCP")
        .arg("-h")
        .arg(config.host.trim())
        .arg("-P")
        .arg(config.port.to_string())
        .arg("-u")
        .arg(config.user.trim())
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if !password.is_empty() {
        // 不把密码放进 argv。
        command.env("MYSQL_PWD", password);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("启动 mysql 失败（需要本机 mysql 客户端）: {error}"))?;
    if let Some(input) = stdin
        && let Some(mut pipe) = child.stdin.take()
    {
        pipe.write_all(input)
            .map_err(|error| format!("写入 mysql 失败: {error}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("等待 mysql 失败: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(if stderr.trim().is_empty() {
            format!("mysql 退出码 {:?}", output.status.code())
        } else {
            stderr.trim().to_string()
        });
    }
    Ok(())
}

/// 把项目数据目录下的一份 SQL 导入本地库；只允许白名单表的 INSERT / REPLACE。
pub fn import(
    state: &AppState,
    data_dir: &Path,
    deployment_id: &str,
    file: &str,
    allowed_tables: &[String],
) -> Result<ImportResult, String> {
    let (config, password) = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        let config = load(&connection, deployment_id)?
            .ok_or_else(|| "未配置本地数据库：先执行 db local-set".to_string())?;
        validate(&config)?;
        let password = state
            .secrets
            .get(&password_account(deployment_id))?
            .unwrap_or_default();
        (config, password)
    };

    let sql = crate::services::database::read_push_sql(data_dir, deployment_id, file)?;
    let statements = crate::services::database::validate_push_sql(&sql, allowed_tables)?;
    if statements == 0 {
        return Err("SQL 文件没有可执行的语句".to_string());
    }

    let create = format!(
        "CREATE DATABASE IF NOT EXISTS `{}`",
        config.database.replace('`', "``")
    );
    run_mysql(&config, &password, &["-e".to_string(), create], None)
        .map_err(|error| format!("创建本地数据库失败: {error}"))?;

    let wrapped = format!("SET autocommit=0;\nSTART TRANSACTION;\n{sql}\nCOMMIT;\n");
    run_mysql(
        &config,
        &password,
        std::slice::from_ref(&config.database),
        Some(wrapped.as_bytes()),
    )
    .map_err(|error| format!("导入失败（事务已回滚）: {error}"))?;

    Ok(ImportResult {
        file: file.to_string(),
        database: config.database,
        statements,
        bytes: sql.len(),
    })
}

/// 把本机 MySQL 的指定表导出成 SQL：seed 模式用 REPLACE（幂等），patch 模式用 INSERT。
pub fn dump(
    state: &AppState,
    data_dir: &Path,
    deployment_id: &str,
    tables: &[String],
    mode: &str,
    output: &str,
) -> Result<LocalDump, String> {
    if mode != "seed" && mode != "patch" {
        return Err("mode 只能是 seed 或 patch".to_string());
    }
    for table in tables {
        validate_table_name(table)?;
    }
    let (config, password) = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        let config = load(&connection, deployment_id)?
            .ok_or_else(|| "未配置本地数据库：先执行 db local-set".to_string())?;
        validate(&config)?;
        let password = state
            .secrets
            .get(&password_account(deployment_id))?
            .unwrap_or_default();
        (config, password)
    };

    let path = crate::services::database::local_sql_path(data_dir, deployment_id, output)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("创建目录失败: {error}"))?;
    }
    let file =
        File::create(&path).map_err(|error| format!("创建 {} 失败: {error}", path.display()))?;

    let mut command = Command::new("mysqldump");
    command
        .arg("--protocol=TCP")
        .arg("-h")
        .arg(config.host.trim())
        .arg("-P")
        .arg(config.port.to_string())
        .arg("-u")
        .arg(config.user.trim())
        .args([
            "--no-create-info",
            "--complete-insert",
            "--skip-extended-insert",
            "--single-transaction",
            "--skip-lock-tables",
            "--no-tablespaces",
        ]);
    if mode == "seed" {
        command.arg("--replace");
    }
    command.arg(&config.database);
    for table in tables {
        command.arg(table);
    }
    if !password.is_empty() {
        // 不把密码放进 argv。
        command.env("MYSQL_PWD", &password);
    }
    let result = command
        .stdout(Stdio::from(file))
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("启动 mysqldump 失败（需要本机 mysql 客户端）: {error}"))?;
    if !result.status.success() {
        let _ = fs::remove_file(&path);
        return Err(format!(
            "mysqldump 失败: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        ));
    }
    let bytes = fs::read(&path).map_err(|error| format!("读取导出文件失败: {error}"))?;
    Ok(LocalDump {
        file: output.to_string(),
        path: path.to_string_lossy().to_string(),
        tables: tables.to_vec(),
        mode: mode.to_string(),
        bytes: bytes.len() as u64,
        sha256: crate::services::database::sha256_hex(&bytes),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::secrets::MemoryStore;

    use super::*;

    fn test_state() -> AppState {
        let connection = Connection::open_in_memory().expect("memory db");
        crate::db::migrate(&connection).expect("migrate");
        connection
            .execute_batch(
                "INSERT INTO servers (id, name, host, environment, status, latency, kind, port, username)
                    VALUES ('s1', 's1', '', 'test', 'running', '0', 'filesystem', 0, '');
                 INSERT INTO projects (id, name, title) VALUES ('p1', 'demo', 'demo');
                 INSERT INTO deployments (id, server_id, project_id, remote_path)
                    VALUES ('deploy-1', 's1', 'p1', 'C:/tmp/deploy-1');",
            )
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

    fn config(database: &str) -> LocalDatabase {
        LocalDatabase {
            host: "127.0.0.1".to_string(),
            port: 3306,
            user: "root".to_string(),
            database: database.to_string(),
        }
    }

    #[test]
    fn validates_database_identifiers() {
        assert!(validate_identifier("demo_db").is_ok());
        assert!(validate_identifier("demo-db-2").is_ok());
        assert!(validate_identifier("").is_err());
        assert!(validate_identifier("demo db").is_err());
        assert!(validate_identifier("demo;drop").is_err());
        assert!(validate(&config("demo")).is_ok());
        assert!(validate(&config("../x")).is_err());
    }

    #[test]
    fn saves_and_shows_local_database_without_password_in_sqlite() {
        let state = test_state();
        let store = MemoryStore::default();
        {
            let connection = state.db.lock().expect("db");
            let info = save(
                &connection,
                &store,
                "deploy-1",
                &config("demo"),
                Some("s3cret"),
            )
            .expect("save");
            assert!(info.has_password);
            let raw = db::get_setting(&connection, &setting_key("deploy-1"))
                .expect("setting")
                .expect("some");
            assert!(!raw.contains("s3cret"));
            let loaded = load(&connection, "deploy-1").expect("load").expect("some");
            assert_eq!(loaded.database, "demo");
        }
        assert!(store.contains(&password_account("deploy-1")));
        let state2 = test_state();
        {
            let connection = state2.db.lock().expect("db");
            save(&connection, &store, "deploy-1", &config("demo"), Some(""))
                .expect("clear password");
        }
        assert!(!store.contains(&password_account("deploy-1")));
    }

    /// 真机导入：需要本机 MySQL（Laragon 等）。
    /// `cargo test imports_into_local_mysql -- --ignored`
    #[test]
    #[ignore = "needs a local MySQL server"]
    fn imports_into_local_mysql() {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let database = format!("phadmin_import_test_{millis}");
        let data_dir = std::env::temp_dir().join(format!("phadmin-local-import-{millis}"));
        let file_dir = data_dir.join("db").join("deploy-1").join("push");
        std::fs::create_dir_all(&file_dir).expect("dirs");
        std::fs::write(
            file_dir.join("row.sql"),
            "INSERT INTO `phadmin_import_test` (`id`, `note`) VALUES (1, 'hello');\n",
        )
        .expect("sql file");

        let state = test_state();
        {
            let connection = state.db.lock().expect("db");
            let store = MemoryStore::default();
            save(&connection, &store, "deploy-1", &config(&database), None).expect("save");
        }

        // 建一个临时表，导入只允许 DML。
        let bootstrap = format!(
            "DROP DATABASE IF EXISTS `{database}`; CREATE DATABASE `{database}`; CREATE TABLE `{database}`.`phadmin_import_test` (id INT PRIMARY KEY, note VARCHAR(50));"
        );
        let output = Command::new("mysql")
            .args([
                "--protocol=TCP",
                "-h",
                "127.0.0.1",
                "-P",
                "3306",
                "-uroot",
                "-e",
                &bootstrap,
            ])
            .output()
            .expect("bootstrap mysql");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );

        let result = import(
            &state,
            &data_dir,
            "deploy-1",
            "push/row.sql",
            &["phadmin_import_test".to_string()],
        )
        .expect("import");
        assert_eq!(result.database, database);
        assert_eq!(result.statements, 1);

        let output = Command::new("mysql")
            .args([
                "--protocol=TCP",
                "-h",
                "127.0.0.1",
                "-P",
                "3306",
                "-uroot",
                "-N",
                "-e",
                &format!("SELECT note FROM `{database}`.`phadmin_import_test` WHERE id = 1"),
            ])
            .output()
            .expect("verify mysql");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "hello");

        let _ = Command::new("mysql")
            .args([
                "--protocol=TCP",
                "-h",
                "127.0.0.1",
                "-P",
                "3306",
                "-uroot",
                "-e",
                &format!("DROP DATABASE `{database}`"),
            ])
            .output();
        let _ = std::fs::remove_dir_all(data_dir);
    }

    fn run_mysql(sql: &str) {
        let output = Command::new("mysql")
            .args([
                "--protocol=TCP",
                "-h",
                "127.0.0.1",
                "-P",
                "3306",
                "-uroot",
                "-e",
                sql,
            ])
            .output()
            .expect("mysql");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// 真机导出：需要本机 MySQL（Laragon 等）。
    /// `cargo test dumps_local_tables -- --ignored`
    #[test]
    #[ignore = "needs a local MySQL server"]
    fn dumps_local_tables_as_seed_and_patch_sql() {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let database = format!("phadmin_dump_test_{millis}");
        let data_dir = std::env::temp_dir().join(format!("phadmin-local-dump-{millis}"));
        std::fs::create_dir_all(&data_dir).expect("data dir");
        let state = test_state();
        {
            let connection = state.db.lock().expect("db");
            let store = MemoryStore::default();
            save(&connection, &store, "deploy-1", &config(&database), None).expect("save");
        }
        run_mysql(&format!(
            "DROP DATABASE IF EXISTS `{database}`; CREATE DATABASE `{database}`; CREATE TABLE `{database}`.`t` (id INT PRIMARY KEY, note VARCHAR(50)); INSERT INTO `{database}`.`t` VALUES (1, 'a'), (2, 'b');"
        ));

        let seed = dump(
            &state,
            &data_dir,
            "deploy-1",
            &["t".to_string()],
            "seed",
            "seed/t.sql",
        )
        .expect("seed dump");
        let content = std::fs::read_to_string(&seed.path).expect("seed file");
        assert!(content.contains("REPLACE INTO"), "{content}");

        let patch = dump(
            &state,
            &data_dir,
            "deploy-1",
            &["t".to_string()],
            "patch",
            "push/t.sql",
        )
        .expect("patch dump");
        let content = std::fs::read_to_string(&patch.path).expect("patch file");
        assert!(content.contains("INSERT INTO"), "{content}");
        assert!(!content.contains("REPLACE INTO"), "{content}");

        assert!(
            dump(
                &state,
                &data_dir,
                "deploy-1",
                &["../x".to_string()],
                "patch",
                "x.sql"
            )
            .is_err()
        );
        assert!(dump(&state, &data_dir, "deploy-1", &[], "bad", "x.sql").is_err());

        run_mysql(&format!("DROP DATABASE `{database}`"));
        let _ = std::fs::remove_dir_all(data_dir);
    }
}
