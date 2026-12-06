use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::State;

use crate::AppState;
use crate::db;
use crate::deploy_context;
use crate::runner;

const SETTING_PREFIX: &str = "environment:";

/// 一次只读探测：只输出 KEY=value，避免解析本地化/人类可读文本。
/// 用 `set +e`，缺工具时也要把其它结果带回来。
/// 占位符 @@PATH@@ 会替换成 shell_quote 后的远程目录。
const PROBE: &str = r#"set +e
if [ -r /etc/os-release ]; then . /etc/os-release; fi
echo "OS_ID=${ID:-unknown}"
echo "OS_NAME=${PRETTY_NAME:-${NAME:-unknown}}"
echo "OS_VERSION=${VERSION_ID:-unknown}"
echo "OS_FAMILY=${ID_LIKE:-$ID}"
echo "KERNEL=$(uname -srm)"
echo "ARCH=$(uname -m)"
echo "SHELL=$(readlink -f /bin/sh 2>/dev/null || echo /bin/sh)"
echo "USER_NAME=$(id -un 2>/dev/null || echo unknown)"
echo "IS_ROOT=$([ "$(id -u)" = 0 ] && echo yes || echo no)"
echo "HAS_SUDO=$(command -v sudo >/dev/null 2>&1 && echo yes || echo no)"
echo "GIT_VERSION=$(git --version 2>/dev/null | sed -n 's/^git version //p')"
echo "GIT_DASH_C=$(git -C / --version >/dev/null 2>&1 && echo yes || echo no)"
echo "DOCKER_VERSION=$(docker --version 2>/dev/null | sed -n 's/^Docker version \([^,]*\).*/\1/p')"
echo "DOCKER_DAEMON=$(docker info >/dev/null 2>&1 && echo yes || echo no)"
echo "COMPOSE_V2=$(docker compose version --short 2>/dev/null)"
echo "COMPOSE_V1=$(docker-compose --version 2>/dev/null | sed -n 's/^docker-compose version \([^,]*\).*/\1/p')"
echo "NGINX_VERSION=$(nginx -v 2>&1 | sed -n 's/^nginx version: nginx\///p')"
echo "CERTBOT_VERSION=$(certbot --version 2>/dev/null | sed -n 's/^certbot //p')"
echo "MEMORY_TOTAL_MB=$(free -m 2>/dev/null | sed -n '2p' | tr -s ' ' | cut -d' ' -f2)"
echo "DISK_FREE_KB=$(df -Pk @@PATH@@ 2>/dev/null | sed -n '2p' | tr -s ' ' | cut -d' ' -f4)"
echo "REMOTE_PATH_EXISTS=$(test -d @@PATH@@ && echo yes || echo no)"
echo "REMOTE_PATH_WRITABLE=$([ -d @@PATH@@ ] && [ -w @@PATH@@ ] && echo yes || echo no)"
"#;

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentWarning {
    /// error：会直接导致部署/同步失败；warn：可能出问题；info：提示。
    pub level: String,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentReport {
    pub deployment_id: String,
    pub checked_at: i64,
    pub os_id: String,
    pub os_name: String,
    pub os_version: String,
    pub os_family: String,
    pub kernel: String,
    pub arch: String,
    pub shell: String,
    pub user: String,
    pub is_root: bool,
    pub has_sudo: bool,
    pub git_version: Option<String>,
    /// 旧版 git（如 CentOS 7 的 1.8.3.1）没有 `-C`；同步命令已改用 `cd` 兼容。
    pub git_dash_c: bool,
    pub docker_version: Option<String>,
    pub docker_daemon: bool,
    pub compose_v2: Option<String>,
    pub compose_v1: Option<String>,
    /// v2 / v1 / none
    pub compose: String,
    /// 按环境选出的 compose 调用方式：`docker compose` 或 `docker-compose`。
    pub compose_command: Option<String>,
    pub nginx_version: Option<String>,
    pub certbot_version: Option<String>,
    pub memory_total_mb: Option<u64>,
    pub disk_free_mb: Option<u64>,
    pub remote_path_exists: bool,
    pub remote_path_writable: bool,
    pub warnings: Vec<EnvironmentWarning>,
    pub transcript: String,
}

fn parse_probe(deployment_id: &str, checked_at: i64, output: &str) -> EnvironmentReport {
    let mut fields = std::collections::HashMap::new();
    for line in output.lines() {
        if let Some((key, value)) = line.split_once('=') {
            fields.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    let value = |key: &str| {
        fields
            .get(key)
            .map(String::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let non_empty = |key: &str| {
        let value = value(key);
        (!value.is_empty()).then_some(value)
    };
    let number = |key: &str| value(key).parse::<u64>().ok();

    let git_version = non_empty("GIT_VERSION");
    let docker_version = non_empty("DOCKER_VERSION");
    let compose_v2 = non_empty("COMPOSE_V2");
    let compose_v1 = non_empty("COMPOSE_V1");
    let (compose, compose_command) = if compose_v2.is_some() {
        ("v2".to_string(), Some("docker compose".to_string()))
    } else if compose_v1.is_some() {
        ("v1".to_string(), Some("docker-compose".to_string()))
    } else {
        ("none".to_string(), None)
    };

    let is_root = value("IS_ROOT") == "yes";
    let has_sudo = value("HAS_SUDO") == "yes";
    let docker_daemon = value("DOCKER_DAEMON") == "yes";
    let remote_path_exists = value("REMOTE_PATH_EXISTS") == "yes";
    let remote_path_writable = value("REMOTE_PATH_WRITABLE") == "yes";
    let memory_total_mb = number("MEMORY_TOTAL_MB").filter(|value| *value > 0);
    let disk_free_mb = number("DISK_FREE_KB").map(|kb| kb / 1024);
    let nginx_version = non_empty("NGINX_VERSION");
    let certbot_version = non_empty("CERTBOT_VERSION");

    let mut warnings = Vec::new();
    let mut push = |level: &str, code: &str, message: String| {
        warnings.push(EnvironmentWarning {
            level: level.to_string(),
            code: code.to_string(),
            message,
        });
    };

    if git_version.is_none() {
        push(
            "error",
            "git-missing",
            "未检测到 git：bundle / git 同步项会直接失败".to_string(),
        );
    } else if !value("GIT_DASH_C").eq("yes") {
        push(
            "warn",
            "git-old",
            format!(
                "git {} 不支持 `-C`（1.8.5 之前）：同步已改用 cd 兼容写法，但建议升级 git",
                git_version.as_deref().unwrap_or("")
            ),
        );
    }

    match (&docker_version, docker_daemon) {
        (None, _) => push(
            "error",
            "docker-missing",
            "未检测到 docker：部署、容器、数据库备份都会失败".to_string(),
        ),
        (Some(version), false) => push(
            "error",
            "docker-daemon",
            format!("docker {version} 已安装但守护进程未运行（systemctl start docker）"),
        ),
        _ => {}
    }

    match compose.as_str() {
        "none" if docker_version.is_some() => push(
            "error",
            "compose-missing",
            "docker compose 不可用：需要 compose v2 插件（docker-compose-plugin）".to_string(),
        ),
        "v1" => push(
            "warn",
            "compose-v1",
            format!(
                "只检测到 docker-compose {}（v1 已停止维护），建议安装 compose v2 插件",
                compose_v1.as_deref().unwrap_or("")
            ),
        ),
        _ => {}
    }

    if !is_root && !has_sudo {
        push(
            "warn",
            "user-privilege",
            format!(
                "当前用户 {} 不是 root 且没有 sudo：docker / nginx / 证书操作可能失败",
                value("USER_NAME")
            ),
        );
    }

    if let Some(total) = memory_total_mb
        && total < 512
    {
        push(
            "warn",
            "memory-low",
            format!("内存只有 {total} MB，MySQL + PHP 容器可能无法启动"),
        );
    }

    if let Some(free) = disk_free_mb
        && free < 2048
    {
        push(
            "warn",
            "disk-low",
            format!("项目目录剩余空间只有 {free} MB，部署或备份可能失败"),
        );
    }

    if !remote_path_exists {
        push(
            "info",
            "remote-path-missing",
            "远程项目目录不存在：部署时会自动创建".to_string(),
        );
    } else if !remote_path_writable {
        push(
            "warn",
            "remote-path-readonly",
            "远程项目目录不可写：上传配置 / 同步会失败".to_string(),
        );
    }

    if nginx_version.is_none() {
        push(
            "info",
            "nginx-missing",
            "未检测到宿主机 nginx：宿主机发布与 SSL 不可用（容器内 nginx 不受影响）".to_string(),
        );
    }

    // 面板按 error → warn → info 展示，先排好序，前端不用再排。
    warnings.sort_by_key(|item| match item.level.as_str() {
        "error" => 0,
        "warn" => 1,
        _ => 2,
    });

    EnvironmentReport {
        deployment_id: deployment_id.to_string(),
        checked_at,
        os_id: value("OS_ID"),
        os_name: value("OS_NAME"),
        os_version: value("OS_VERSION"),
        os_family: value("OS_FAMILY"),
        kernel: value("KERNEL"),
        arch: value("ARCH"),
        shell: value("SHELL"),
        user: value("USER_NAME"),
        is_root,
        has_sudo,
        git_version,
        git_dash_c: value("GIT_DASH_C") == "yes",
        docker_version,
        docker_daemon,
        compose_v2,
        compose_v1,
        compose,
        compose_command,
        nginx_version,
        certbot_version,
        memory_total_mb,
        disk_free_mb,
        remote_path_exists,
        remote_path_writable,
        warnings,
        transcript: output.to_string(),
    }
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[tauri::command]
pub fn detect_environment(
    state: State<'_, AppState>,
    deployment_id: String,
) -> Result<EnvironmentReport, String> {
    let context = deploy_context::load_state(&state, &deployment_id)?;
    if context.target.kind != "ssh" {
        return Err("本地文件目标无需环境检测（仅 SSH 服务器支持）".to_string());
    }

    let script = PROBE.replace("@@PATH@@", &shell_quote(&context.remote_path));
    let (_, output) =
        runner::capture_target_command(&context.target, "sh", &["-lc".to_string(), script])?;
    if !output.contains("OS_ID=") {
        return Err(format!(
            "环境检测没有返回结果（ssh 可达但 shell 执行失败）：\n{}",
            output.trim()
        ));
    }

    let report = parse_probe(&deployment_id, now_millis(), &output);
    if let Ok(connection) = state.db.lock() {
        let key = format!("{SETTING_PREFIX}{deployment_id}");
        let payload = serde_json::to_string(&report)
            .map_err(|error| format!("序列化环境报告失败: {error}"))?;
        db::set_setting(&connection, &key, &payload)?;
    }
    Ok(report)
}

#[tauri::command]
pub fn load_environment(
    state: State<'_, AppState>,
    deployment_id: String,
) -> Result<Option<EnvironmentReport>, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    let key = format!("{SETTING_PREFIX}{deployment_id}");
    let Some(payload) = db::get_setting(&connection, &key)? else {
        return Ok(None);
    };
    match serde_json::from_str::<EnvironmentReport>(&payload) {
        Ok(report) => Ok(Some(report)),
        // 结构过期的旧缓存当作没有，重新检测即可。
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> &'static str {
        r#"OS_ID=centos
OS_NAME=CentOS Linux 7 (Core)
OS_VERSION=7
OS_FAMILY=rhel fedora
KERNEL=Linux 3.10.0-957.el7.x86_64 x86_64
ARCH=x86_64
SHELL=/usr/bin/bash
USER_NAME=root
IS_ROOT=yes
HAS_SUDO=yes
GIT_VERSION=1.8.3.1
GIT_DASH_C=no
DOCKER_VERSION=24.0.7
DOCKER_DAEMON=yes
COMPOSE_V2=2.21.0
COMPOSE_V1=
NGINX_VERSION=1.20.1
CERTBOT_VERSION=5.10.0
MEMORY_TOTAL_MB=1756
DISK_FREE_KB=29520400
REMOTE_PATH_EXISTS=yes
REMOTE_PATH_WRITABLE=yes
"#
    }

    #[test]
    fn parses_probe_fields() {
        let report = parse_probe("aliyun-boyu", 1_700_000_000_000, sample());
        assert_eq!(report.os_id, "centos");
        assert_eq!(report.os_name, "CentOS Linux 7 (Core)");
        assert_eq!(report.os_version, "7");
        assert_eq!(report.arch, "x86_64");
        assert_eq!(report.user, "root");
        assert!(report.is_root);
        assert_eq!(report.git_version.as_deref(), Some("1.8.3.1"));
        assert!(!report.git_dash_c);
        assert_eq!(report.docker_version.as_deref(), Some("24.0.7"));
        assert!(report.docker_daemon);
        assert_eq!(report.compose, "v2");
        assert_eq!(report.compose_command.as_deref(), Some("docker compose"));
        assert_eq!(report.memory_total_mb, Some(1756));
        assert_eq!(report.disk_free_mb, Some(28_828));
        assert!(report.remote_path_exists && report.remote_path_writable);
        // 老 git 只提示，不阻塞。
        let codes: Vec<_> = report
            .warnings
            .iter()
            .map(|item| item.code.as_str())
            .collect();
        assert!(codes.contains(&"git-old"));
        assert!(!codes.contains(&"git-missing"));
    }

    #[test]
    fn prefers_compose_v2_and_falls_back_to_v1() {
        let mut output = sample().replace("COMPOSE_V2=2.21.0", "COMPOSE_V2=");
        output.push_str("COMPOSE_V1=1.29.2\n");
        let report = parse_probe("d", 0, &output);
        assert_eq!(report.compose, "v1");
        assert_eq!(report.compose_command.as_deref(), Some("docker-compose"));

        let none = parse_probe(
            "d",
            0,
            &sample().replace("COMPOSE_V2=2.21.0", "COMPOSE_V2="),
        );
        assert_eq!(none.compose, "none");
        assert!(none.compose_command.is_none());
    }

    #[test]
    fn reports_missing_docker_as_error() {
        let output = sample()
            .replace("DOCKER_VERSION=24.0.7", "DOCKER_VERSION=")
            .replace("DOCKER_DAEMON=yes", "DOCKER_DAEMON=no")
            .replace("COMPOSE_V2=2.21.0", "COMPOSE_V2=");
        let report = parse_probe("d", 0, &output);
        assert!(report.docker_version.is_none());
        assert!(!report.docker_daemon);
        assert_eq!(report.compose, "none");
        let levels: Vec<_> = report
            .warnings
            .iter()
            .filter(|item| item.code == "docker-missing")
            .map(|item| item.level.as_str())
            .collect();
        assert_eq!(levels, vec!["error"]);
        // 没有 docker 时不再额外报 compose 缺失。
        assert!(
            !report
                .warnings
                .iter()
                .any(|item| item.code == "compose-missing")
        );
    }

    #[test]
    fn warns_on_low_resources_and_missing_path() {
        let output = sample()
            .replace("MEMORY_TOTAL_MB=1756", "MEMORY_TOTAL_MB=256")
            .replace("DISK_FREE_KB=29520400", "DISK_FREE_KB=102400")
            .replace("REMOTE_PATH_EXISTS=yes", "REMOTE_PATH_EXISTS=no");
        let report = parse_probe("d", 0, &output);
        let codes: Vec<_> = report
            .warnings
            .iter()
            .map(|item| item.code.as_str())
            .collect();
        assert!(codes.contains(&"memory-low"));
        assert!(codes.contains(&"disk-low"));
        assert!(codes.contains(&"remote-path-missing"));
    }

    #[test]
    fn probe_quotes_remote_path() {
        let script = PROBE.replace("@@PATH@@", &shell_quote("/data/my app"));
        assert!(script.contains("df -Pk '/data/my app'"));
        assert!(!script.contains("@@PATH@@"));
    }
}
