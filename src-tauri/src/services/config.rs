//! 配置渲染、生成与上传。
//!
//! 从 `render.rs` / `config_apply.rs` 下沉，供 Tauri 命令、计划执行器和 CLI 共用。
//! 本模块不依赖 Tauri 类型：调用方只负责解析数据目录。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::OptionalExtension;
use serde::Serialize;
use serde_json::Value;

use crate::AppState;
use crate::runner::{self, Target};
use crate::secrets::SecretStore;

/// 生成目录里需要回读校验的根文件（`config.php` 上传到 `src/config/config.php`）。
pub(crate) const FILES: &[&str] = &[".env", "nginx.conf", "docker-compose.yaml", "config.php"];

/// 生成目录里的文件名 → 项目内目标路径。
pub(crate) fn remote_relative(file: &str) -> &str {
    if file == "config.php" {
        "src/config/config.php"
    } else {
        file
    }
}

pub(crate) fn generated_dir(data_dir: &Path, deployment_id: &str) -> PathBuf {
    data_dir.join("generated").join(deployment_id)
}

pub(crate) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// 项目内相对路径在目标机上的绝对路径。
pub(crate) fn destination_for(target: &Target, file: &str) -> String {
    if target.kind == "filesystem" {
        PathBuf::from(target.remote_path.trim_end_matches(['/', '\\']))
            .join(file)
            .to_string_lossy()
            .to_string()
    } else {
        format!("{}/{}", target.remote_path.trim_end_matches('/'), file)
    }
}

/// 覆盖前备份；原文件不存在时返回 None。
pub(crate) fn backup_existing(
    target: &Target,
    destination: &str,
    millis: u128,
) -> Result<Option<String>, String> {
    let backup = format!("{destination}.bak-{millis}");
    if target.kind == "filesystem" {
        let path = Path::new(destination);
        if !path.exists() {
            return Ok(None);
        }
        fs::copy(path, &backup).map_err(|error| format!("备份 {destination} 失败: {error}"))?;
        return Ok(Some(backup));
    }

    let quoted = shell_quote(destination);
    let script = format!(
        "if [ -f {quoted} ]; then cp -a {quoted} {quoted}.bak-{millis} && echo phadmin-backed-up; fi"
    );
    let (success, output) =
        runner::capture_target_command(target, "sh", &["-lc".to_string(), script])?;
    if !success {
        return Err(format!("备份 {destination} 失败: {}", output.trim()));
    }
    Ok(output.contains("phadmin-backed-up").then_some(backup))
}

pub(crate) fn env_value(
    connection: &rusqlite::Connection,
    store: &dyn SecretStore,
    deployment_id: &str,
    key: &str,
) -> Result<String, String> {
    Ok(crate::env_vars::resolve(connection, store, deployment_id, key)?.unwrap_or_default())
}

/// 部署渲染变量：模板里的 {{KEY}} 按这里替换。
pub(crate) fn deployment_vars(
    connection: &rusqlite::Connection,
    store: &dyn SecretStore,
    deployment_id: &str,
) -> Result<HashMap<&'static str, String>, String> {
    let context = crate::deploy_context::load(connection, deployment_id)?;
    let mut vars = crate::templates::empty_vars();
    let env_or = |key: &str, fallback: &str| -> Result<String, String> {
        let value = env_value(connection, store, deployment_id, key)?;
        Ok(if value.trim().is_empty() {
            fallback.to_string()
        } else {
            value
        })
    };

    vars.insert("APP_NAME", env_or("APP_NAME", &context.project)?);
    vars.insert("PROJECT_NAME", context.project.clone());
    for key in ["PROJECT_PATH", "REMOTE_PATH"] {
        vars.insert(key, context.remote_path.clone());
    }
    vars.insert(
        "DATA_PATH_HOST",
        env_or("DATA_PATH_HOST", &context.remote_path)?,
    );
    vars.insert("TZ", env_or("TZ", "Asia/Shanghai")?);
    vars.insert("NGINX_PORT", context.nginx_port.to_string());
    vars.insert(
        "DOCKER_NETWORK",
        crate::deploy_context::project_network(&context.project),
    );
    vars.insert("MYSQL_USER", env_or("MYSQL_USER", &context.project)?);
    vars.insert(
        "MYSQL_DATABASE",
        env_or("MYSQL_DATABASE", &format!("{}_db", context.project))?,
    );
    vars.insert(
        "MYSQL_PASSWORD",
        env_value(connection, store, deployment_id, "MYSQL_PASSWORD")?,
    );
    vars.insert(
        "REDIS_PASSWORD",
        env_value(connection, store, deployment_id, "REDIS_PASSWORD")?,
    );
    vars.insert("NGINX_IMAGE", "nginx:stable-alpine".to_string());
    vars.insert("PHP_IMAGE", "authus/phalcon:5.23.0".to_string());
    vars.insert("MYSQL_IMAGE", "mysql:8.1.0".to_string());
    vars.insert("REDIS_IMAGE", "redis:7.2-alpine".to_string());
    Ok(vars)
}

pub(crate) fn render_template(
    connection: &rusqlite::Connection,
    path: &str,
    vars: &HashMap<&'static str, String>,
) -> Result<String, String> {
    let template = crate::templates::resolve(connection, path)?;
    let (rendered, unresolved) = crate::templates::render(&template, vars);
    if !unresolved.is_empty() {
        return Err(format!(
            "模板 {path} 存在未定义的变量: {}",
            unresolved.join(", ")
        ));
    }
    Ok(rendered)
}

#[cfg(test)]
pub(crate) fn render_env(project: &str, remote_path: &str, nginx_port: i64) -> String {
    render_env_template(
        crate::templates::builtin_content(".env").expect("builtin env"),
        project,
        remote_path,
        nginx_port,
        "",
        "",
        &crate::deploy_context::project_network(project),
    )
}

pub(crate) fn render_env_template(
    template: &str,
    project: &str,
    remote_path: &str,
    nginx_port: i64,
    mysql_password: &str,
    redis_password: &str,
    docker_network: &str,
) -> String {
    template
        .replace("{{TZ}}", "Asia/Shanghai")
        .replace("{{APP_NAME}}", project)
        .replace("{{DATA_PATH_HOST}}", remote_path)
        .replace("{{NGINX_PORT}}", &nginx_port.to_string())
        .replace("{{DOCKER_NETWORK}}", docker_network)
        .replace("{{MYSQL_PASSWORD}}", mysql_password)
        .replace("{{MYSQL_USER}}", project)
        .replace("{{MYSQL_DATABASE}}", project)
        .replace("{{REDIS_PASSWORD}}", redis_password)
        .replace("{{NGINX_IMAGE}}", "nginx:stable-alpine")
        .replace("{{PHP_IMAGE}}", "authus/phalcon:5.23.0")
        .replace("{{MYSQL_IMAGE}}", "mysql:8.1.0")
        .replace("{{REDIS_IMAGE}}", "redis:7.2-alpine")
}

pub(crate) fn render_nginx(domains: &[String], nginx_port: i64, ssl: bool) -> String {
    let server_name = domains.join(" ");
    let primary = domains.first().cloned().unwrap_or_default();
    let mut config = format!(
        r#"# Auto-generated by PhAdmin Desktop for: {server_name}
server {{
    listen 80;
    server_name {server_name};

    proxy_http_version 1.1;
    proxy_read_timeout 120;

    proxy_set_header Host $http_host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_set_header X-Forwarded-Host $host;
    proxy_set_header X-Forwarded-Proto $scheme;
    proxy_set_header X-Forwarded-Port $server_port;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection $http_upgrade;

    location / {{
        proxy_pass http://127.0.0.1:{nginx_port};
    }}
}}
"#
    );

    if ssl {
        config.push_str(&format!(
            r#"
server {{
    listen 443 ssl http2;
    server_name {server_name};

    ssl_certificate     /etc/nginx/ssl/{primary}.pem;
    ssl_certificate_key /etc/nginx/ssl/{primary}.key;
    ssl_protocols       TLSv1.2 TLSv1.3;
    ssl_ciphers         HIGH:!aNULL:!MD5;

    proxy_http_version 1.1;
    proxy_read_timeout 120;

    proxy_set_header Host $http_host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_set_header X-Forwarded-Host $host;
    proxy_set_header X-Forwarded-Proto $scheme;
    proxy_set_header X-Forwarded-Port $server_port;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection $http_upgrade;

    location / {{
        proxy_pass http://127.0.0.1:{nginx_port};
    }}
}}
"#
        ));
    }

    config
}

/// 项目 Nginx 反向代理需要的端口、SSL 与域名（含 `deployments.domain` 回退）。
pub(crate) struct NginxContext {
    pub nginx_port: i64,
    pub ssl: bool,
    pub domains: Vec<String>,
}

pub(crate) fn nginx_context(
    connection: &rusqlite::Connection,
    deployment_id: &str,
) -> Result<NginxContext, String> {
    let (nginx_port, ssl, domain): (i64, i64, String) = connection
        .query_row(
            "SELECT nginx_port, ssl, domain FROM deployments WHERE id = ?1",
            [deployment_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|error| format!("部署不存在: {error}"))?;

    let mut domains = Vec::new();
    let mut statement = connection
        .prepare("SELECT domain FROM domains WHERE deployment_id = ?1 ORDER BY sort")
        .map_err(|error| format!("读取域名失败: {error}"))?;
    let rows = statement
        .query_map([deployment_id], |row| row.get::<_, String>(0))
        .map_err(|error| format!("读取域名失败: {error}"))?;
    for row in rows {
        domains.push(row.map_err(|error| format!("读取域名失败: {error}"))?);
    }
    if domains.is_empty() && !domain.trim().is_empty() {
        domains.push(domain);
    }
    if domains.is_empty() {
        domains.push("example.com".to_string());
    }

    Ok(NginxContext {
        nginx_port,
        ssl: ssl != 0,
        domains,
    })
}

fn php_string(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn php_literal(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => php_string(value),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(php_literal).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(items) => format!(
            "[{}]",
            items
                .iter()
                .map(|(key, value)| format!("{} => {}", php_string(key), php_literal(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn load_config_json(
    connection: &rusqlite::Connection,
    deployment_id: &str,
) -> Result<String, String> {
    connection
        .query_row(
            "SELECT COALESCE(config_json, '{}') FROM deployment_settings WHERE deployment_id = ?1",
            [deployment_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| format!("读取配置失败: {error}"))
        .map(|value| value.unwrap_or_else(|| "{}".to_string()))
}

pub(crate) fn config_overrides(
    connection: &rusqlite::Connection,
    deployment_id: &str,
) -> Result<String, String> {
    let config_php = crate::db::load_config_php(connection, deployment_id)?;
    if !config_php.trim().is_empty() {
        return Ok(config_php);
    }
    let config_json = load_config_json(connection, deployment_id)?;
    let value = serde_json::from_str(&config_json).unwrap_or(Value::Object(Default::default()));
    Ok(php_literal(&value))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeneratedFiles {
    pub directory: String,
    pub env_path: String,
    pub nginx_path: String,
    pub compose_path: String,
    pub config_path: String,
}

/// 渲染全部配置到 `<data_dir>/generated/<deployment_id>/`。
pub fn write_generated_config(
    state: &AppState,
    data_dir: &Path,
    deployment_id: &str,
) -> Result<GeneratedFiles, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    let nginx = nginx_context(&connection, deployment_id)?;

    let directory = generated_dir(data_dir, deployment_id);
    fs::create_dir_all(&directory).map_err(|error| format!("创建生成目录失败: {error}"))?;
    let env_path = directory.join(".env");
    let nginx_path = directory.join("nginx.conf");
    let compose_path = directory.join("docker-compose.yaml");
    let config_path = directory.join("config.php");
    let vars = deployment_vars(&connection, state.secrets.as_ref(), deployment_id)?;

    let env_content = render_template(&connection, ".env", &vars)?;

    let mut config_vars = vars.clone();
    config_vars.insert(
        "CONFIG_OVERRIDES",
        config_overrides(&connection, deployment_id)?,
    );

    fs::write(&env_path, env_content).map_err(|error| format!("写入 .env 失败: {error}"))?;
    fs::write(
        &nginx_path,
        render_nginx(&nginx.domains, nginx.nginx_port, nginx.ssl),
    )
    .map_err(|error| format!("写入 nginx.conf 失败: {error}"))?;
    fs::write(
        &compose_path,
        render_template(&connection, "docker-compose.yaml", &vars)?,
    )
    .map_err(|error| format!("写入 docker-compose.yaml 失败: {error}"))?;
    fs::write(
        &config_path,
        render_template(&connection, "src/config/config.php", &config_vars)?,
    )
    .map_err(|error| format!("写入 config.php 失败: {error}"))?;

    for relative in [
        "docker/mysql/my.cnf",
        "docker/nginx/sites/default.conf",
        "docker/php/php.ini",
    ] {
        let target_path = directory.join(relative);
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent).map_err(|error| format!("创建目录失败: {error}"))?;
        }
        fs::write(&target_path, render_template(&connection, relative, &vars)?)
            .map_err(|error| format!("写入 {relative} 失败: {error}"))?;
    }

    // 自定义模板：按用户指定路径渲染，并记录清单供上传阶段使用。
    let custom_paths = crate::templates::custom_paths(&connection)?;
    for relative in &custom_paths {
        let target_path = directory.join(relative);
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent).map_err(|error| format!("创建目录失败: {error}"))?;
        }
        fs::write(&target_path, render_template(&connection, relative, &vars)?)
            .map_err(|error| format!("写入 {relative} 失败: {error}"))?;
    }
    fs::write(
        directory.join("template-manifest.json"),
        serde_json::to_vec(&custom_paths).map_err(|error| format!("写入模板清单失败: {error}"))?,
    )
    .map_err(|error| format!("写入模板清单失败: {error}"))?;

    // 用户在文件预览中保存的最终内容覆盖生成结果。
    for (relative, content) in crate::db::list_deployment_files(&connection, deployment_id)? {
        let target_path = if relative == "src/config/config.php" {
            directory.join("config.php")
        } else {
            directory.join(&relative)
        };
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent).map_err(|error| format!("创建目录失败: {error}"))?;
        }
        fs::write(&target_path, content)
            .map_err(|error| format!("写入 {relative} 失败: {error}"))?;
    }

    Ok(GeneratedFiles {
        directory: directory.to_string_lossy().to_string(),
        env_path: env_path.to_string_lossy().to_string(),
        nginx_path: nginx_path.to_string_lossy().to_string(),
        compose_path: compose_path.to_string_lossy().to_string(),
        config_path: config_path.to_string_lossy().to_string(),
    })
}

fn remote_content(target: &Target, destination: &str) -> Result<Option<String>, String> {
    if target.kind == "filesystem" {
        return Ok(fs::read_to_string(destination).ok());
    }
    let (success, output) =
        runner::capture_target_command(target, "cat", &[destination.to_string()])?;
    Ok(success.then_some(output))
}

/// 本次上传的目标；回滚时按逆序恢复。
#[derive(Debug, Clone)]
pub struct AppliedFile {
    pub destination: String,
    pub backup: Option<String>,
}

/// 一次配置上传的结果：transcript 给界面，files 留给失败后的策略回滚。
#[derive(Debug, Clone)]
pub struct AppliedConfig {
    pub transcript: String,
    pub files: Vec<AppliedFile>,
}

fn restore_uploaded(target: &Target, uploaded: &[AppliedFile]) -> (usize, Vec<String>) {
    let mut restored = 0;
    let mut errors = Vec::new();
    for file in uploaded.iter().rev() {
        let result = match &file.backup {
            Some(backup) => {
                if target.kind == "filesystem" {
                    fs::copy(backup, &file.destination)
                        .map(|_| ())
                        .map_err(|error| format!("恢复 {} 失败: {error}", file.destination))
                } else {
                    let script = format!(
                        "cp -a {} {}",
                        shell_quote(backup),
                        shell_quote(&file.destination)
                    );
                    runner::capture_target_command(target, "sh", &["-lc".to_string(), script])
                        .and_then(|(success, output)| {
                            if success {
                                Ok(())
                            } else {
                                Err(format!("恢复 {} 失败: {}", file.destination, output.trim()))
                            }
                        })
                }
            }
            None => {
                if target.kind == "filesystem" {
                    fs::remove_file(&file.destination)
                        .map_err(|error| format!("删除 {} 失败: {error}", file.destination))
                } else {
                    runner::capture_target_command(
                        target,
                        "rm",
                        &["-f".to_string(), file.destination.clone()],
                    )
                    .and_then(|(success, output)| {
                        if success {
                            Ok(())
                        } else {
                            Err(format!("删除 {} 失败: {}", file.destination, output.trim()))
                        }
                    })
                }
            }
        };
        match result {
            Ok(()) => restored += 1,
            Err(error) => errors.push(error),
        }
    }
    (restored, errors)
}

/// 上传已生成的配置并逐文件回读校验；失败时恢复本次已覆盖的文件。
pub fn apply_generated_config(
    state: &AppState,
    data_dir: &Path,
    deployment_id: &str,
    backup: bool,
) -> Result<AppliedConfig, String> {
    let target = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        runner::load_target(&connection, deployment_id)?
    };
    let source_dir = generated_dir(data_dir, deployment_id);

    for file in FILES {
        let path = source_dir.join(file);
        if !path.is_file() {
            return Err(format!("缺少生成文件 {}，请先生成本地配置", path.display()));
        }
    }
    for relative in [
        "docker/mysql/my.cnf",
        "docker/nginx/sites/default.conf",
        "docker/php/php.ini",
    ] {
        let path = source_dir.join(relative);
        if !path.is_file() {
            return Err(format!("缺少生成文件 {}，请先生成本地配置", path.display()));
        }
    }

    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    runner::ensure_target_dir(&target, &target.remote_path)?;

    let mut transcript = String::new();
    let mut uploaded: Vec<AppliedFile> = Vec::new();
    let outcome = (|| -> Result<(), String> {
        let mut upload = |relative: &str, source: &Path| -> Result<(), String> {
            let destination = destination_for(&target, relative);
            if let Some(parent) = Path::new(&destination).parent() {
                runner::ensure_target_dir(&target, &parent.to_string_lossy())?;
            }
            let backup_path = if backup {
                backup_existing(&target, &destination, millis)?
            } else {
                None
            };
            if let Some(backup_path) = &backup_path {
                transcript.push_str(&format!(
                    "$ backup {relative} -> {}\n",
                    Path::new(backup_path)
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_else(|| backup_path.clone())
                ));
            }
            // 先登记再上传：上传中途失败也要把目标恢复。
            uploaded.push(AppliedFile {
                destination: destination.clone(),
                backup: backup_path,
            });
            runner::upload_to_target(&target, source, &destination)?;
            let local = fs::read_to_string(source)
                .map_err(|error| format!("读取本地 {relative} 失败: {error}"))?;
            let remote = remote_content(&target, &destination)?;
            if remote.as_deref() != Some(local.as_str()) {
                return Err(format!("{relative} 上传后校验失败"));
            }
            transcript.push_str(&format!(
                "$ upload {relative} -> {destination}\n$ verify {relative}: content matches\n"
            ));
            Ok(())
        };

        for file in FILES {
            upload(remote_relative(file), &source_dir.join(file))?;
        }
        // 容器运行配置：模板渲染后按项目内路径上传，同样回读校验。
        for relative in [
            "docker/mysql/my.cnf",
            "docker/nginx/sites/default.conf",
            "docker/php/php.ini",
        ] {
            upload(relative, &source_dir.join(relative))?;
        }
        // 自定义模板：write_generated_config 写入清单，按路径原样上传。
        if let Ok(manifest) = fs::read_to_string(source_dir.join("template-manifest.json")) {
            let paths: Vec<String> = serde_json::from_str(&manifest).unwrap_or_default();
            for relative in &paths {
                upload(relative, &source_dir.join(relative))?;
            }
        }
        Ok(())
    })();

    match outcome {
        Ok(()) => Ok(AppliedConfig {
            transcript,
            files: uploaded,
        }),
        Err(error) => {
            let (restored, errors) = restore_uploaded(&target, &uploaded);
            let mut message = format!("{error}\n已回滚 {restored} 个文件");
            if !errors.is_empty() {
                message.push_str(&format!(
                    "；{} 个回滚失败: {}",
                    errors.len(),
                    errors.join("; ")
                ));
            }
            Err(message)
        }
    }
}

/// 部署失败后按策略恢复本次配置上传前的文件。
pub fn rollback_applied_config(
    state: &AppState,
    deployment_id: &str,
    files: &[AppliedFile],
) -> Result<String, String> {
    let target = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        runner::load_target(&connection, deployment_id)?
    };
    let (restored, errors) = restore_uploaded(&target, files);
    if !errors.is_empty() {
        return Err(format!(
            "已恢复 {restored} 个文件；{} 个失败: {}",
            errors.len(),
            errors.join("; ")
        ));
    }
    Ok(format!("已恢复 {restored} 个文件"))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteFileStatus {
    pub file: String,
    pub exists: bool,
    pub changed: bool,
}

/// 对比生成目录与线上同名文件（只覆盖四个根文件）。
pub fn remote_config_status(
    state: &AppState,
    data_dir: &Path,
    deployment_id: &str,
) -> Result<Vec<RemoteFileStatus>, String> {
    let target = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        runner::load_target(&connection, deployment_id)?
    };
    let source_dir = generated_dir(data_dir, deployment_id);

    let mut statuses = Vec::new();
    for file in FILES {
        let local = fs::read_to_string(source_dir.join(file)).unwrap_or_default();
        let destination = destination_for(&target, remote_relative(file));
        let remote = remote_content(&target, &destination)?;
        statuses.push(RemoteFileStatus {
            file: file.to_string(),
            exists: remote.is_some(),
            changed: remote.as_deref() != Some(local.as_str()),
        });
    }
    Ok(statuses)
}

/// 生成目录内容的稳定指纹，用于发布记录。
pub fn generated_config_hash(data_dir: &Path, deployment_id: &str) -> Result<String, String> {
    let directory = generated_dir(data_dir, deployment_id);
    if !directory.is_dir() {
        return Ok(String::new());
    }
    let mut files = Vec::new();
    collect_files(&directory, &mut files)?;
    files.sort();
    let mut content = String::new();
    for path in files {
        let relative = path
            .strip_prefix(&directory)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let value = fs::read_to_string(&path)
            .map_err(|error| format!("读取 {} 失败: {error}", path.display()))?;
        content.push_str(&relative);
        content.push('\0');
        content.push_str(&value);
        content.push('\0');
    }
    Ok(crate::hash::fingerprint(&content))
}

fn collect_files(directory: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
    for entry in fs::read_dir(directory).map_err(|error| format!("读取生成目录失败: {error}"))?
    {
        let entry = entry.map_err(|error| format!("读取生成文件失败: {error}"))?;
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, files)?;
        } else if path.is_file() {
            files.push(path);
        }
    }
    Ok(())
}

/// 读取生成目录里 `.env` 的值（只读，用于发布记录等）。
pub fn generated_env_value(data_dir: &Path, deployment_id: &str, key: &str) -> Option<String> {
    let content = fs::read_to_string(generated_dir(data_dir, deployment_id).join(".env")).ok()?;
    content.lines().find_map(|line| {
        let (name, value) = line.trim().split_once('=')?;
        (name.trim() == key).then(|| value.trim().to_string())
    })
}

/// 从项目仓库的示例文件补齐运行配置，并创建日志 / 存储目录。
pub fn prepare_runtime_assets(state: &AppState, deployment_id: &str) -> Result<String, String> {
    let target = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        runner::load_target(&connection, deployment_id)?
    };
    runner::ensure_target_dir(&target, &target.remote_path)?;
    let mut transcript = String::new();

    if target.kind == "filesystem" {
        let root = Path::new(target.remote_path.trim_end_matches(['/', '\\']));
        let pairs = [
            (
                "docker/nginx/sites/default.example.conf",
                "docker/nginx/sites/default.conf",
            ),
            ("docker/php/php.prod.ini", "docker/php/php.ini"),
            ("docker/mysql/my.example.cnf", "docker/mysql/my.cnf"),
        ];
        for (source, destination) in pairs {
            let source = root.join(source);
            let destination = root.join(destination);
            if !destination.exists() && source.is_file() {
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent).map_err(|error| format!("创建目录失败: {error}"))?;
                }
                fs::copy(&source, &destination)
                    .map_err(|error| format!("复制 {} 失败: {error}", source.display()))?;
                transcript.push_str(&format!(
                    "copy {} -> {}\n",
                    source.display(),
                    destination.display()
                ));
            }
        }
        for directory in [
            "docker/log/nginx",
            "docker/log/php",
            "docker/log/mysql",
            "src/storage",
        ] {
            fs::create_dir_all(root.join(directory))
                .map_err(|error| format!("创建 {directory} 失败: {error}"))?;
        }
    } else {
        let root = shell_quote(target.remote_path.trim());
        let script = format!(
            "set -e\ncd {root}\n[ -f docker/nginx/sites/default.conf ] || cp docker/nginx/sites/default.example.conf docker/nginx/sites/default.conf 2>/dev/null || true\n[ -f docker/php/php.ini ] || cp docker/php/php.prod.ini docker/php/php.ini 2>/dev/null || true\n[ -f docker/mysql/my.cnf ] || cp docker/mysql/my.example.cnf docker/mysql/my.cnf 2>/dev/null || true\nmkdir -p docker/log/nginx docker/log/php docker/log/mysql src/storage\n"
        );
        let (success, output) =
            runner::capture_target_command(&target, "sh", &["-lc".to_string(), script])?;
        if !success {
            return Err(format!("准备运行目录失败: {}", output.trim()));
        }
        transcript.push_str(&output);
    }
    Ok(transcript)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::secrets::MemoryStore;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

    fn temp_test_dir(label: &str) -> PathBuf {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "phadmin-config-{label}-{millis}-{}",
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn test_state(remote_path: &Path) -> AppState {
        let connection = rusqlite::Connection::open_in_memory().expect("memory db");
        crate::db::migrate(&connection).expect("migrate");
        connection
            .execute_batch(&format!(
                "INSERT INTO servers (id, name, host, environment, status, latency, kind, port, username)
                    VALUES ('s1', 's1', '', 'test', 'running', '0', 'filesystem', 0, '');
                 INSERT INTO projects (id, name, title) VALUES ('p1', 'demo', 'demo');
                 INSERT INTO deployments (id, server_id, project_id, remote_path, nginx_port, domain)
                    VALUES ('deploy-1', 's1', 'p1', '{}', 8071, 'demo.example.com');
                 INSERT INTO deployment_settings (deployment_id, config_json)
                    VALUES ('deploy-1', '{{\"app\":{{\"debug\":true}}}}');",
                remote_path.to_string_lossy().replace('\'', "''")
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
    fn renders_env_without_placeholders() {
        let env = render_env("demo", "/data/demo", 8071);
        assert!(env.contains("APP_NAME=demo"));
        assert!(env.contains("NGINX_PORT=8071"));
        assert!(env.contains("DATA_PATH_HOST=/data/demo"));
        assert!(env.contains("PHP_IMAGE=authus/phalcon:5.23.0"));
        assert!(env.contains("DOCKER_NETWORK=demo-net"));
        assert!(!env.contains("{{"));
    }

    #[test]
    fn renders_env_secrets_from_env_vars() {
        let env = render_env_template(
            crate::templates::builtin_content(".env").expect("builtin env"),
            "demo",
            "/data/demo",
            8071,
            "mysql-secret",
            "redis-secret",
            "shared-net",
        );
        assert!(env.contains("MYSQL_PASSWORD=mysql-secret"));
        assert!(env.contains("REDIS_PASSWORD=redis-secret"));
        // 网络名由渲染器按项目生成（已做字符清洗），模板只放占位符。
        assert!(env.contains("DOCKER_NETWORK=shared-net"));
    }

    #[test]
    fn env_value_prefers_keychain_for_secret_rows() {
        let mut connection = rusqlite::Connection::open_in_memory().expect("open memory db");
        crate::db::migrate(&connection).expect("migrate");
        crate::db::seed_if_empty(&mut connection).expect("seed");
        let deployment_id: String = connection
            .query_row(
                "SELECT id FROM deployments ORDER BY id LIMIT 1",
                [],
                |row| row.get(0),
            )
            .expect("deployment");
        let account = crate::secrets::account(&deployment_id, "MYSQL_PASSWORD");
        connection
            .execute(
                "INSERT INTO env_vars (id, deployment_id, key, value, is_secret, secret_ref)
                 VALUES ('env-1', ?1, 'MYSQL_PASSWORD', NULL, 1, ?2)",
                rusqlite::params![&deployment_id, &account],
            )
            .expect("insert secret row");

        let store = MemoryStore::default();
        store.set(&account, "s3cret").expect("set");
        assert_eq!(
            env_value(&connection, &store, &deployment_id, "MYSQL_PASSWORD").expect("value"),
            "s3cret"
        );
        assert_eq!(
            env_value(&connection, &store, &deployment_id, "REDIS_PASSWORD").expect("missing"),
            ""
        );
    }

    #[test]
    fn renders_nginx_with_ssl() {
        let nginx = render_nginx(&["demo.example.com".to_string()], 8071, true);
        assert!(nginx.contains("server_name demo.example.com;"));
        assert!(nginx.contains("proxy_pass http://127.0.0.1:8071;"));
        assert!(nginx.contains("listen 443 ssl http2;"));
        assert!(nginx.contains("/etc/nginx/ssl/demo.example.com.pem"));
    }

    #[test]
    fn renders_config_php_literal() {
        let template =
            crate::templates::builtin_content("src/config/config.php").expect("builtin config");
        let value = serde_json::from_str(r#"{"app":{"debug":true,"name":"demo"},"list":[1,"x"]}"#)
            .expect("json");
        let php = template.replace("{{CONFIG_OVERRIDES}}", &php_literal(&value));
        assert!(php.contains("'debug' => true"));
        assert!(php.contains("'name' => 'demo'"));
        assert!(php.contains("'list' => [1, 'x']"));
        assert!(!php.contains("{{CONFIG_OVERRIDES}}"));
    }

    #[test]
    fn writes_generated_files_into_data_dir() {
        let data_dir = temp_test_dir("data");
        let remote = temp_test_dir("remote");
        let state = test_state(&remote);

        let files = write_generated_config(&state, &data_dir, "deploy-1").expect("generate");
        for path in [
            &files.env_path,
            &files.nginx_path,
            &files.compose_path,
            &files.config_path,
        ] {
            assert!(Path::new(path).is_file(), "{path}");
        }
        assert!(files.directory.ends_with("deploy-1"));
        let env = fs::read_to_string(&files.env_path).expect("env");
        assert!(env.contains("APP_NAME=demo"));
        assert!(!env.contains("{{"));
        let compose = fs::read_to_string(&files.compose_path).expect("compose");
        assert!(compose.contains("${DOCKER_NETWORK"));
        assert!(!compose.contains("{{"));
        let nginx = fs::read_to_string(&files.nginx_path).expect("nginx");
        assert!(nginx.contains("server_name demo.example.com;"));

        let directory = Path::new(&files.directory);
        assert!(directory.join("docker/php/php.ini").is_file());
        assert!(directory.join("docker/mysql/my.cnf").is_file());
        assert!(directory.join("docker/nginx/sites/default.conf").is_file());
        assert!(directory.join("template-manifest.json").is_file());

        let _ = fs::remove_dir_all(data_dir);
        let _ = fs::remove_dir_all(remote);
    }

    #[test]
    fn applies_generated_files_with_backups_and_verification() {
        let data_dir = temp_test_dir("data");
        let remote = temp_test_dir("remote");
        let state = test_state(&remote);
        write_generated_config(&state, &data_dir, "deploy-1").expect("generate");

        let applied =
            apply_generated_config(&state, &data_dir, "deploy-1", true).expect("first apply");
        let transcript = applied.transcript;
        assert!(transcript.contains("$ verify .env: content matches"));
        assert!(transcript.contains("$ verify docker/php/php.ini: content matches"));
        assert_eq!(applied.files.len(), 7);
        let env = fs::read_to_string(remote.join(".env")).expect("remote env");
        assert!(env.contains("APP_NAME=demo"));
        assert!(remote.join("src/config/config.php").is_file());
        assert!(remote.join("docker/php/php.ini").is_file());

        let applied =
            apply_generated_config(&state, &data_dir, "deploy-1", true).expect("second apply");
        assert!(applied.transcript.contains("$ backup .env -> .env.bak-"));

        let _ = fs::remove_dir_all(data_dir);
        let _ = fs::remove_dir_all(remote);
    }

    #[test]
    fn failed_apply_restores_already_uploaded_files() {
        let data_dir = temp_test_dir("data");
        let remote = temp_test_dir("remote");
        let state = test_state(&remote);
        write_generated_config(&state, &data_dir, "deploy-1").expect("generate");
        apply_generated_config(&state, &data_dir, "deploy-1", true).expect("first apply");
        let original_env = fs::read_to_string(remote.join(".env")).expect("env");

        // 让后面要上传的 docker/php 目录无法创建：同名路径变成普通文件。
        fs::remove_dir_all(remote.join("docker/php")).expect("remove php dir");
        fs::write(remote.join("docker/php"), "conflict").expect("conflict file");

        let env_path = generated_dir(&data_dir, "deploy-1").join(".env");
        fs::write(&env_path, "APP_NAME=changed\n").expect("changed env");

        let error = apply_generated_config(&state, &data_dir, "deploy-1", true)
            .expect_err("apply must fail");
        assert!(error.contains("已回滚"), "{error}");
        assert_eq!(
            fs::read_to_string(remote.join(".env")).expect("restored env"),
            original_env
        );

        let _ = fs::remove_dir_all(data_dir);
        let _ = fs::remove_dir_all(remote);
    }

    #[test]
    fn policy_rollback_restores_a_successful_upload() {
        let data_dir = temp_test_dir("data");
        let remote = temp_test_dir("remote");
        let state = test_state(&remote);
        write_generated_config(&state, &data_dir, "deploy-1").expect("generate");
        apply_generated_config(&state, &data_dir, "deploy-1", true).expect("first apply");
        let original_env = fs::read_to_string(remote.join(".env")).expect("env");

        let env_path = generated_dir(&data_dir, "deploy-1").join(".env");
        fs::write(&env_path, "APP_NAME=changed\n").expect("changed env");
        let applied =
            apply_generated_config(&state, &data_dir, "deploy-1", true).expect("second apply");
        assert_eq!(
            fs::read_to_string(remote.join(".env")).expect("new env"),
            "APP_NAME=changed\n"
        );

        let message =
            rollback_applied_config(&state, "deploy-1", &applied.files).expect("rollback");
        assert!(message.contains("已恢复 7 个文件"));
        assert_eq!(
            fs::read_to_string(remote.join(".env")).expect("restored env"),
            original_env
        );

        let _ = fs::remove_dir_all(data_dir);
        let _ = fs::remove_dir_all(remote);
    }

    #[test]
    fn config_hash_changes_with_generated_content() {
        let data_dir = temp_test_dir("hash-data");
        let remote = temp_test_dir("hash-remote");
        let state = test_state(&remote);
        write_generated_config(&state, &data_dir, "deploy-1").expect("generate");
        let first = generated_config_hash(&data_dir, "deploy-1").expect("hash");
        assert_eq!(first.len(), 16);
        assert_eq!(
            generated_env_value(&data_dir, "deploy-1", "PHP_IMAGE").as_deref(),
            Some("authus/phalcon:5.23.0")
        );
        assert_eq!(generated_env_value(&data_dir, "deploy-1", "MISSING"), None);

        {
            let connection = state.db.lock().expect("db");
            crate::db::save_deployment_file(&connection, "deploy-1", ".env", "APP_NAME=override\n")
                .expect("override");
        }
        write_generated_config(&state, &data_dir, "deploy-1").expect("regenerate");
        let second = generated_config_hash(&data_dir, "deploy-1").expect("hash");
        assert_ne!(first, second);

        let _ = fs::remove_dir_all(data_dir);
        let _ = fs::remove_dir_all(remote);
    }

    #[test]
    fn remote_status_reports_missing_and_changed_files() {
        let data_dir = temp_test_dir("data");
        let remote = temp_test_dir("remote");
        let state = test_state(&remote);
        write_generated_config(&state, &data_dir, "deploy-1").expect("generate");

        let statuses =
            remote_config_status(&state, &data_dir, "deploy-1").expect("status before upload");
        assert!(
            statuses
                .iter()
                .all(|status| !status.exists && status.changed)
        );

        apply_generated_config(&state, &data_dir, "deploy-1", false).expect("apply");
        let statuses =
            remote_config_status(&state, &data_dir, "deploy-1").expect("status after upload");
        assert!(
            statuses
                .iter()
                .all(|status| status.exists && !status.changed)
        );

        let _ = fs::remove_dir_all(data_dir);
        let _ = fs::remove_dir_all(remote);
    }
}
