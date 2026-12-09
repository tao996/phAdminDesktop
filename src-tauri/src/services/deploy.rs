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

    let mut transcript = String::new();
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
