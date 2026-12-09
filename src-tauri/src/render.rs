use std::fs;
use std::process::Command;

use serde::Serialize;
use tauri::{AppHandle, Manager, State};

use crate::AppState;
use crate::services::config::{
    GeneratedFiles, config_overrides, deployment_vars, env_value, generated_dir, nginx_context,
    render_env_template, render_nginx, render_template,
};

#[tauri::command]
pub fn render_config_preview(
    state: State<'_, AppState>,
    deployment_id: String,
) -> Result<String, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    let (project, remote_path, nginx_port) = connection
        .query_row(
            "SELECT p.name, d.remote_path, d.nginx_port
             FROM deployments d
             JOIN projects p ON p.id = d.project_id
             WHERE d.id = ?1",
            [&deployment_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .map_err(|error| format!("部署不存在: {error}"))?;
    let mysql_password = env_value(
        &connection,
        state.secrets.as_ref(),
        &deployment_id,
        "MYSQL_PASSWORD",
    )?;
    let redis_password = env_value(
        &connection,
        state.secrets.as_ref(),
        &deployment_id,
        "REDIS_PASSWORD",
    )?;
    let template = crate::templates::resolve(&connection, ".env")?;
    Ok(render_env_template(
        &template,
        &project,
        &remote_path,
        nginx_port,
        &mysql_password,
        &redis_password,
        &crate::deploy_context::project_network(&project),
    ))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplatePreview {
    pub content: String,
    pub unresolved: Vec<String>,
}

#[tauri::command]
pub fn preview_template(
    state: State<'_, AppState>,
    path: String,
    deployment_id: Option<String>,
) -> Result<TemplatePreview, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    let content = crate::templates::resolve(&connection, &path)?;
    let mut vars = match deployment_id.as_deref() {
        Some(deployment_id) => deployment_vars(&connection, state.secrets.as_ref(), deployment_id)?,
        None => crate::templates::empty_vars(),
    };
    if path == "src/config/config.php"
        && let Some(deployment_id) = deployment_id.as_deref()
    {
        vars.insert(
            "CONFIG_OVERRIDES",
            config_overrides(&connection, deployment_id)?,
        );
    }
    let (content, unresolved) = crate::templates::render(&content, &vars);
    Ok(TemplatePreview {
        content,
        unresolved,
    })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectFilePreview {
    pub path: String,
    pub content: String,
    pub overridden: bool,
}

#[tauri::command]
pub fn preview_project_files(
    state: State<'_, AppState>,
    deployment_id: String,
) -> Result<Vec<ProjectFilePreview>, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    let vars = deployment_vars(&connection, state.secrets.as_ref(), &deployment_id)?;
    let mut config_vars = vars.clone();
    config_vars.insert(
        "CONFIG_OVERRIDES",
        config_overrides(&connection, &deployment_id)?,
    );

    let mut files = Vec::new();
    for (path, vars) in [
        (".env", &vars),
        ("docker-compose.yaml", &vars),
        ("src/config/config.php", &config_vars),
        ("docker/mysql/my.cnf", &vars),
        ("docker/nginx/sites/default.conf", &vars),
        ("docker/php/php.ini", &vars),
    ] {
        let rendered = render_template(&connection, path, vars)?;
        let overridden = crate::db::get_deployment_file(&connection, &deployment_id, path)?;
        files.push(ProjectFilePreview {
            path: path.to_string(),
            content: overridden.clone().unwrap_or(rendered),
            overridden: overridden.is_some(),
        });
    }
    for path in crate::templates::custom_paths(&connection)? {
        let rendered = render_template(&connection, &path, &vars)?;
        let overridden = crate::db::get_deployment_file(&connection, &deployment_id, &path)?;
        files.push(ProjectFilePreview {
            content: overridden.clone().unwrap_or(rendered),
            overridden: overridden.is_some(),
            path,
        });
    }

    Ok(files)
}

#[tauri::command]
pub fn save_project_file(
    state: State<'_, AppState>,
    deployment_id: String,
    path: String,
    content: String,
) -> Result<(), String> {
    let path = crate::templates::normalize_path(&path)?;
    if content.len() > 1024 * 1024 {
        return Err("文件内容超过 1 MB 限制".to_string());
    }
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    crate::db::save_deployment_file(&connection, &deployment_id, &path, &content)
}

#[tauri::command]
pub fn reset_project_file(
    state: State<'_, AppState>,
    deployment_id: String,
    path: String,
) -> Result<(), String> {
    let path = crate::templates::normalize_path(&path)?;
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    crate::db::delete_deployment_file(&connection, &deployment_id, &path)
}

#[tauri::command]
pub fn render_nginx_preview(
    state: State<'_, AppState>,
    deployment_id: String,
) -> Result<String, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    let context = nginx_context(&connection, &deployment_id)?;
    Ok(render_nginx(
        &context.domains,
        context.nginx_port,
        context.ssl,
    ))
}

#[tauri::command]
pub fn render_config_php_preview(
    state: State<'_, AppState>,
    deployment_id: String,
) -> Result<String, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    let mut vars = deployment_vars(&connection, state.secrets.as_ref(), &deployment_id)?;
    vars.insert(
        "CONFIG_OVERRIDES",
        config_overrides(&connection, &deployment_id)?,
    );
    render_template(&connection, "src/config/config.php", &vars)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeneratedStatus {
    pub directory: String,
    pub exists: bool,
    pub env_changed: bool,
    pub nginx_changed: bool,
    pub compose_changed: bool,
    pub config_changed: bool,
}

#[tauri::command]
pub fn generated_config_status(
    app: AppHandle,
    state: State<'_, AppState>,
    deployment_id: String,
) -> Result<GeneratedStatus, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    let nginx = nginx_context(&connection, &deployment_id)?;
    let directory = generated_dir(
        &app.path()
            .app_data_dir()
            .map_err(|error| format!("获取数据目录失败: {error}"))?,
        &deployment_id,
    );
    let env_path = directory.join(".env");
    let nginx_path = directory.join("nginx.conf");
    let compose_path = directory.join("docker-compose.yaml");
    let config_path = directory.join("config.php");
    let exists =
        env_path.exists() || nginx_path.exists() || compose_path.exists() || config_path.exists();
    let vars = deployment_vars(&connection, state.secrets.as_ref(), &deployment_id)?;
    let mut config_vars = vars.clone();
    config_vars.insert(
        "CONFIG_OVERRIDES",
        config_overrides(&connection, &deployment_id)?,
    );

    let expected_env =
        crate::templates::render(&crate::templates::resolve(&connection, ".env")?, &vars).0;
    let expected_compose = crate::templates::render(
        &crate::templates::resolve(&connection, "docker-compose.yaml")?,
        &vars,
    )
    .0;
    let expected_config = render_template(&connection, "src/config/config.php", &config_vars)?;

    let env_changed = fs::read_to_string(&env_path)
        .map(|value| value != expected_env)
        .unwrap_or(true);
    let nginx_changed = fs::read_to_string(&nginx_path)
        .map(|value| value != render_nginx(&nginx.domains, nginx.nginx_port, nginx.ssl))
        .unwrap_or(true);
    let compose_changed = fs::read_to_string(&compose_path)
        .map(|value| value != expected_compose)
        .unwrap_or(true);
    let config_changed = fs::read_to_string(&config_path)
        .map(|value| value != expected_config)
        .unwrap_or(true);

    Ok(GeneratedStatus {
        directory: directory.to_string_lossy().to_string(),
        exists,
        env_changed,
        nginx_changed,
        compose_changed,
        config_changed,
    })
}

#[tauri::command]
pub fn render_compose_preview(state: State<'_, AppState>) -> Result<String, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    crate::templates::resolve(&connection, "docker-compose.yaml")
}

#[tauri::command]
pub fn open_generated_dir(app: AppHandle, deployment_id: String) -> Result<(), String> {
    let directory = generated_dir(
        &app.path()
            .app_data_dir()
            .map_err(|error| format!("获取数据目录失败: {error}"))?,
        &deployment_id,
    );
    if !directory.exists() {
        return Err("生成目录不存在，请先生成配置".to_string());
    }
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
    Ok(())
}

#[tauri::command(async)]
pub fn write_generated_config(
    app: AppHandle,
    state: State<'_, AppState>,
    deployment_id: String,
) -> Result<GeneratedFiles, String> {
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("获取数据目录失败: {error}"))?;
    crate::services::config::write_generated_config(state.inner(), &data_dir, &deployment_id)
}

#[cfg(test)]
mod tests {
    #[test]
    fn compose_uses_external_project_network() {
        let compose =
            crate::templates::builtin_content("docker-compose.yaml").expect("builtin compose");
        assert!(compose.contains("external: true"));
        // 不允许回退到共享网络：共用网络会让服务名 alias 互相抢解析。
        assert!(!compose.contains("phalcon-shared"));
        assert!(compose.contains("${DOCKER_NETWORK:?"));
    }

    #[test]
    fn compose_template_has_expected_services() {
        let compose =
            crate::templates::builtin_content("docker-compose.yaml").expect("builtin compose");
        assert!(compose.contains("nginx:"));
        assert!(compose.contains("php:"));
        assert!(compose.contains("mysql:"));
        assert!(compose.contains("redis:"));
    }
}
