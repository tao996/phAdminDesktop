//! 无界面的部署步骤执行（compose up / nginx reload / php restart / 健康检查）。
//!
//! 配置生成与上传是独立步骤；本服务只负责把已同步的代码跑起来。
//! 调用方（计划执行器）必须已经持有 deployment 写锁。

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::params;
use serde::Serialize;

use crate::AppState;
use crate::deploy::build_plan;
use crate::runner;
use crate::services::sync::record_run;

static DEPLOY_COUNTER: AtomicU64 = AtomicU64::new(1);

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightCheck {
    pub name: String,
    /// ok / warn / error
    pub level: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PreflightReport {
    pub checks: Vec<PreflightCheck>,
}

impl PreflightReport {
    fn push(&mut self, name: &str, level: &str, detail: String) {
        self.checks.push(PreflightCheck {
            name: name.to_string(),
            level: level.to_string(),
            detail,
        });
    }

    pub fn errors(&self) -> Vec<&PreflightCheck> {
        self.checks
            .iter()
            .filter(|check| check.level == "error")
            .collect()
    }

    pub fn has_errors(&self) -> bool {
        !self.errors().is_empty()
    }

    pub fn summary(&self) -> String {
        let mut lines = String::from("预检:\n");
        for check in &self.checks {
            lines.push_str(&format!(
                "[{}] {}: {}\n",
                check.level, check.name, check.detail
            ));
        }
        lines
    }
}

/// 缺少的必需密码（`MYSQL_PASSWORD` / `REDIS_PASSWORD`）。
pub fn missing_required_secrets(
    state: &AppState,
    deployment_id: &str,
) -> Result<Vec<String>, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    let mut missing = Vec::new();
    for key in crate::env_vars::REQUIRED_SECRETS {
        let value =
            crate::env_vars::resolve(&connection, state.secrets.as_ref(), deployment_id, key)?;
        if value.unwrap_or_default().trim().is_empty() {
            missing.push((*key).to_string());
        }
    }
    Ok(missing)
}

fn parse_df_available_mb(output: &str) -> Option<u64> {
    output.lines().skip(1).find_map(|line| {
        let columns: Vec<&str> = line.split_whitespace().collect();
        columns.get(3)?.parse().ok()
    })
}

/// 部署前检查：必需密钥、域名、目标目录可写、磁盘空间。
pub fn preflight(state: &AppState, deployment_id: &str) -> Result<PreflightReport, String> {
    let (target, context) = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        (
            runner::load_target(&connection, deployment_id)?,
            crate::deploy_context::load(&connection, deployment_id)?,
        )
    };
    let mut report = PreflightReport::default();

    {
        let missing = missing_required_secrets(state, deployment_id)?;
        for key in crate::env_vars::REQUIRED_SECRETS {
            if missing.iter().any(|missing_key| missing_key == key) {
                report.push(
                    "secrets",
                    "error",
                    format!("缺少必需密钥 {key}（在项目配置的环境变量里填写）"),
                );
            } else {
                report.push("secrets", "ok", format!("{key} 已配置"));
            }
        }
    }

    if context.domains.is_empty() {
        report.push(
            "domain",
            "warn",
            "未配置域名：宿主机 Nginx / SSL 不可用".to_string(),
        );
    } else {
        report.push("domain", "ok", context.domains.join(", "));
    }

    let writable = runner::ensure_target_dir(&target, &target.remote_path).and_then(|_| {
        if target.kind == "filesystem" {
            let probe = Path::new(&target.remote_path).join(".phadmin-write-test");
            std::fs::write(&probe, b"ok").map_err(|error| format!("目录不可写: {error}"))?;
            let _ = std::fs::remove_file(&probe);
            Ok(())
        } else {
            let script = format!("test -w {}", shell_quote(target.remote_path.trim()));
            let (success, output) =
                runner::capture_target_command(&target, "sh", &["-lc".to_string(), script])?;
            if success {
                Ok(())
            } else {
                Err(format!("目录不可写: {}", output.trim()))
            }
        }
    });
    match writable {
        Ok(()) => report.push("remotePath", "ok", target.remote_path.clone()),
        Err(error) => report.push("remotePath", "error", error),
    }

    if target.kind != "filesystem" {
        let (success, output) = runner::capture_target_command(
            &target,
            "df",
            &["-Pm".to_string(), target.remote_path.clone()],
        )?;
        if !success {
            report.push("disk", "warn", format!("磁盘检查失败: {}", output.trim()));
        } else {
            match parse_df_available_mb(&output) {
                Some(mb) if mb < 256 => report.push("disk", "error", format!("可用空间仅 {mb} MB")),
                Some(mb) if mb < 1024 => {
                    report.push("disk", "warn", format!("可用空间 {mb} MB，建议清理"))
                }
                Some(mb) => report.push("disk", "ok", format!("可用空间 {mb} MB")),
                None => report.push("disk", "warn", "无法解析 df 输出".to_string()),
            }
        }
    }

    Ok(report)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PostflightReport {
    pub declared: Vec<String>,
    pub running: Vec<String>,
}

impl PostflightReport {
    pub fn summary(&self) -> String {
        format!(
            "后检: 声明 {} 个服务，运行中 {} 个（{}）\n",
            self.declared.len(),
            self.running.len(),
            self.running.join(", ")
        )
    }
}

/// 部署后检查：compose 声明的服务必须全部在运行。
pub fn postflight(state: &AppState, deployment_id: &str) -> Result<PostflightReport, String> {
    let target = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        runner::load_target(&connection, deployment_id)?
    };
    let declared = crate::services::containers::compose_services(
        &target,
        &["compose", "config", "--services"],
    )?;
    if declared.is_empty() {
        return Err("docker-compose.yaml 没有声明任何服务".to_string());
    }
    let running =
        crate::services::containers::compose_services(&target, &["compose", "ps", "--services"])?;
    let missing = crate::services::containers::missing_services(&declared, &running);
    if !missing.is_empty() {
        return Err(format!("后检失败：服务未运行: {}", missing.join(", ")));
    }
    Ok(PostflightReport { declared, running })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeployOutcome {
    pub deploy_run_id: String,
    pub status: String,
    pub transcript: String,
}

fn millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

/// 执行容器编排步骤；失败时已经把状态写回数据库，并返回带 transcript 的错误。
pub fn run(
    state: &AppState,
    data_dir: &Path,
    deployment_id: &str,
    restart_php: bool,
) -> Result<DeployOutcome, String> {
    let (target, nginx_port, network) = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        let target = runner::load_target(&connection, deployment_id)?;
        let nginx_port: i64 = connection
            .query_row(
                "SELECT nginx_port FROM deployments WHERE id = ?1",
                [deployment_id],
                |row| row.get(0),
            )
            .map_err(|error| format!("部署不存在: {error}"))?;
        let context = crate::deploy_context::load(&connection, deployment_id)?;
        let network = crate::deploy_context::project_network(&context.project);
        (target, nginx_port, network)
    };
    crate::deploy::ensure_docker_network(&target, &network)?;
    // `compose up -d` 不会迁移已存在容器的网络；先按 compose 期望对齐，
    // 否则 nginx 可能留在旧网络，解析不到 php（vbox 实测）。
    let aligned = crate::services::containers::ensure_services_for(&target)?;

    let steps = build_plan(restart_php, nginx_port);
    let deploy_run_id = format!(
        "deploy-{}-{}",
        millis(),
        DEPLOY_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let plan_json =
        serde_json::to_string(&steps).map_err(|error| format!("部署计划编码失败: {error}"))?;
    {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        connection
            .execute(
                "INSERT INTO deploy_runs (id, deployment_id, status, plan_json)
                 VALUES (?1, ?2, 'running', ?3)",
                params![&deploy_run_id, deployment_id, plan_json],
            )
            .map_err(|error| format!("创建部署记录失败: {error}"))?;
    }

    let mut transcript = String::from("对齐容器网络:\n");
    transcript.push_str(&aligned);
    for (index, step) in steps.iter().enumerate() {
        transcript.push_str(&format!(
            "▶ [{}/{}] {}\n$ {} {}\n",
            index + 1,
            steps.len(),
            step.title,
            step.program,
            step.args.join(" ")
        ));
        let run_id = format!("run-{}-{index}", millis());
        let (success, output) = runner::capture_target_command(&target, &step.program, &step.args)?;
        transcript.push_str(&output);
        if !output.ends_with('\n') {
            transcript.push('\n');
        }
        let status = if success { "succeeded" } else { "failed" };
        record_run(
            state,
            data_dir,
            deployment_id,
            &run_id,
            &step.program,
            &serde_json::json!(&step.args),
            status,
            &output,
            if success { None } else { Some(output.trim()) },
        );
        if let Ok(connection) = state.db.lock() {
            let _ = connection.execute(
                "UPDATE runs
                 SET deploy_run_id = ?1, step_key = ?2, step_title = ?3
                 WHERE id = ?4",
                params![&deploy_run_id, &step.key, &step.title, &run_id],
            );
        }

        if !success {
            let error = format!("步骤失败: {} ({status})", step.title);
            if let Ok(connection) = state.db.lock() {
                let _ = connection.execute(
                    "UPDATE deploy_runs SET status = 'failed', ended_at = datetime('now'), error_summary = ?1
                     WHERE id = ?2",
                    params![&error, &deploy_run_id],
                );
                let _ = connection.execute(
                    "UPDATE deployments SET status = 'warning', updated_at = datetime('now') WHERE id = ?1",
                    [deployment_id],
                );
            }
            return Err(format!("{error}\n{transcript}"));
        }
    }

    {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        connection
            .execute(
                "UPDATE deploy_runs SET status = 'succeeded', ended_at = datetime('now')
                 WHERE id = ?1",
                [&deploy_run_id],
            )
            .map_err(|error| format!("更新部署记录失败: {error}"))?;
        connection
            .execute(
                "UPDATE deployments
                 SET status = 'running', last_deploy = datetime('now'), updated_at = datetime('now')
                 WHERE id = ?1",
                [deployment_id],
            )
            .map_err(|error| format!("更新部署状态失败: {error}"))?;
    }

    Ok(DeployOutcome {
        deploy_run_id,
        status: "succeeded".to_string(),
        transcript,
    })
}

/// 部署失败且配置已回滚后，用回滚后的配置重建容器并做健康检查。
pub fn recover(state: &AppState, deployment_id: &str) -> Result<String, String> {
    let (target, nginx_port) = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        let target = runner::load_target(&connection, deployment_id)?;
        let nginx_port: i64 = connection
            .query_row(
                "SELECT nginx_port FROM deployments WHERE id = ?1",
                [deployment_id],
                |row| row.get(0),
            )
            .map_err(|error| format!("部署不存在: {error}"))?;
        (target, nginx_port)
    };

    let mut transcript = String::from("重建容器并恢复服务:\n");
    let args = ["compose", "up", "-d", "--force-recreate"]
        .map(str::to_string)
        .to_vec();
    let (success, output) = runner::capture_target_command(&target, "docker", &args)?;
    transcript.push_str(&output);
    if !success {
        return Err(format!("重建容器失败: {}\n{transcript}", output.trim()));
    }

    let args = ["compose", "exec", "-T", "nginx", "nginx", "-s", "reload"]
        .map(str::to_string)
        .to_vec();
    let (success, output) = runner::capture_target_command(&target, "docker", &args)?;
    transcript.push_str(&output);
    if !success {
        return Err(format!("重载 Nginx 失败: {}\n{transcript}", output.trim()));
    }

    if nginx_port > 0 {
        let args = vec![
            "-fsS".to_string(),
            "--max-time".to_string(),
            "10".to_string(),
            "--retry".to_string(),
            "5".to_string(),
            "--retry-delay".to_string(),
            "2".to_string(),
            "--retry-connrefused".to_string(),
            format!("http://127.0.0.1:{nginx_port}/"),
        ];
        let (success, output) = runner::capture_target_command(&target, "curl", &args)?;
        if !success {
            return Err(format!(
                "恢复后健康检查失败: {}\n{transcript}",
                output.trim()
            ));
        }
        transcript.push_str("健康检查通过\n");
    }
    Ok(transcript)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use crate::secrets::MemoryStore;

    fn temp_test_dir(label: &str) -> PathBuf {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("phadmin-deploy-{label}-{millis}"));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn test_state(remote: &Path) -> AppState {
        let connection = rusqlite::Connection::open_in_memory().expect("memory db");
        crate::db::migrate(&connection).expect("migrate");
        connection
            .execute_batch(&format!(
                "INSERT INTO servers (id, name, host, environment, status, latency, kind, port, username)
                    VALUES ('s1', 's1', '', 'test', 'running', '0', 'filesystem', 0, '');
                 INSERT INTO projects (id, name, title) VALUES ('p1', 'demo', 'demo');
                 INSERT INTO deployments (id, server_id, project_id, remote_path, nginx_port)
                    VALUES ('deploy-1', 's1', 'p1', '{}', 8071);",
                remote.to_string_lossy().replace('\'', "''")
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
    fn parses_df_available_space() {
        let output = "Filesystem     1024-blocks    Used Available Capacity Mounted on\n/dev/sda1          1024000  400000    624000      40% /\n";
        assert_eq!(parse_df_available_mb(output), Some(624000));
        assert_eq!(parse_df_available_mb("garbage"), None);
    }

    #[test]
    fn detects_missing_required_secrets() {
        let remote = temp_test_dir("secrets");
        let state = test_state(&remote);
        assert_eq!(
            missing_required_secrets(&state, "deploy-1")
                .expect("missing")
                .len(),
            2
        );
        {
            let connection = state.db.lock().expect("db");
            connection
                .execute(
                    "INSERT INTO env_vars (id, deployment_id, key, value, is_secret)
                     VALUES ('e1', 'deploy-1', 'MYSQL_PASSWORD', 'pw', 0),
                            ('e2', 'deploy-1', 'REDIS_PASSWORD', 'rp', 0)",
                    [],
                )
                .expect("env vars");
        }
        assert!(
            missing_required_secrets(&state, "deploy-1")
                .expect("missing")
                .is_empty()
        );
        std::fs::remove_dir_all(remote).expect("cleanup");
    }

    #[test]
    fn preflight_reports_missing_secrets_then_passes() {
        let remote = temp_test_dir("preflight");
        let state = test_state(&remote);

        let report = preflight(&state, "deploy-1").expect("preflight");
        assert!(report.has_errors());
        assert_eq!(report.errors().len(), 2);
        assert!(report.summary().contains("MYSQL_PASSWORD"));

        {
            let connection = state.db.lock().expect("db");
            connection
                .execute(
                    "INSERT INTO env_vars (id, deployment_id, key, value, is_secret)
                     VALUES ('e1', 'deploy-1', 'MYSQL_PASSWORD', 'pw', 0),
                            ('e2', 'deploy-1', 'REDIS_PASSWORD', 'rp', 0)",
                    [],
                )
                .expect("env vars");
        }
        let report = preflight(&state, "deploy-1").expect("preflight");
        assert!(!report.has_errors(), "{}", report.summary());
        assert!(report.summary().contains("remotePath"));
        assert!(report.summary().contains("[warn] domain"));

        std::fs::remove_dir_all(remote).expect("cleanup");
    }
}
