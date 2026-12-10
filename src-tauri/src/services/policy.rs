//! 部署策略：控制失败后的处理方式。
//!
//! 策略存在 `deployment_policies.policy_json`；缺失或字段缺省时使用安全默认值。

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeployPolicy {
    /// 部署失败时是否恢复本次上传前的配置。
    pub rollback_config_on_failure: bool,
    /// 是否允许 AI/CLI 在创建计划后自动批准并拿到一次性 token。
    /// 默认关闭；只应在测试 / 虚拟机部署上开启。
    pub auto_approve_ai: bool,
    /// 是否允许执行该部署的计划；关闭后 apply 直接拒绝。
    pub allow_ai_apply: bool,
    /// 变更冻结：拒绝所有 apply。
    pub frozen: bool,
    /// 维护窗口 `HH:MM-HH:MM`（可跨天）；空表示不限。
    pub maintenance_window: String,
}

impl Default for DeployPolicy {
    fn default() -> Self {
        Self {
            rollback_config_on_failure: true,
            auto_approve_ai: false,
            allow_ai_apply: true,
            frozen: false,
            maintenance_window: String::new(),
        }
    }
}

pub fn parse(raw: &str) -> DeployPolicy {
    let value: serde_json::Value = serde_json::from_str(raw).unwrap_or_default();
    DeployPolicy {
        rollback_config_on_failure: value
            .get("rollbackConfigOnFailure")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true),
        auto_approve_ai: value
            .get("autoApproveAi")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        allow_ai_apply: value
            .get("allowAiApply")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true),
        frozen: value
            .get("frozen")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        maintenance_window: value
            .get("maintenanceWindow")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string(),
    }
}

pub fn load(connection: &Connection, deployment_id: &str) -> Result<DeployPolicy, String> {
    let raw: Option<String> = connection
        .query_row(
            "SELECT policy_json FROM deployment_policies WHERE deployment_id = ?1",
            [deployment_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("读取部署策略失败: {error}"))?;
    Ok(raw.as_deref().map(parse).unwrap_or_default())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentPolicyView {
    pub deployment_id: String,
    pub project_name: String,
    pub server_name: String,
    pub policy: DeployPolicy,
}

/// 所有部署的策略；没有配置过的用默认值。
pub fn list_all(connection: &Connection) -> Result<Vec<DeploymentPolicyView>, String> {
    let mut statement = connection
        .prepare(
            "SELECT d.id, p.name, s.name, COALESCE(dp.policy_json, '{}')
             FROM deployments d
             JOIN projects p ON p.id = d.project_id
             JOIN servers s ON s.id = d.server_id
             LEFT JOIN deployment_policies dp ON dp.deployment_id = d.id
             ORDER BY p.name, s.name",
        )
        .map_err(|error| format!("读取部署策略失败: {error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok(DeploymentPolicyView {
                deployment_id: row.get(0)?,
                project_name: row.get(1)?,
                server_name: row.get(2)?,
                policy: parse(&row.get::<_, String>(3)?),
            })
        })
        .map_err(|error| format!("读取部署策略失败: {error}"))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|error| format!("读取部署策略失败: {error}"))
}

pub fn save(
    connection: &Connection,
    deployment_id: &str,
    policy: &DeployPolicy,
) -> Result<(), String> {
    let exists: Option<i64> = connection
        .query_row(
            "SELECT 1 FROM deployments WHERE id = ?1",
            [deployment_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("检查部署失败: {error}"))?;
    if exists.is_none() {
        return Err(format!("部署不存在: {deployment_id}"));
    }
    let json =
        serde_json::to_string(policy).map_err(|error| format!("编码部署策略失败: {error}"))?;
    connection
        .execute(
            "INSERT INTO deployment_policies (deployment_id, policy_json)
             VALUES (?1, ?2)
             ON CONFLICT(deployment_id) DO UPDATE SET
                policy_json = excluded.policy_json,
                updated_at = datetime('now')",
            params![deployment_id, json],
        )
        .map_err(|error| format!("保存部署策略失败: {error}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection() -> Connection {
        let connection = Connection::open_in_memory().expect("memory db");
        crate::db::migrate(&connection).expect("migrate");
        connection
            .execute_batch(
                "INSERT INTO servers (id, name, host, environment, status, latency)
                    VALUES ('s1', 's1', '127.0.0.1', 'test', 'running', '0');
                 INSERT INTO projects (id, name, title) VALUES ('p1', 'p1', 'p1');
                 INSERT INTO deployments (id, server_id, project_id, remote_path)
                    VALUES ('deploy-1', 's1', 'p1', '/tmp/deploy-1');",
            )
            .expect("fixture");
        connection
    }

    #[test]
    fn missing_row_uses_safe_defaults() {
        let connection = connection();
        assert_eq!(
            load(&connection, "deploy-1").expect("load"),
            DeployPolicy::default()
        );
        assert!(DeployPolicy::default().rollback_config_on_failure);
        assert!(!DeployPolicy::default().auto_approve_ai);
    }

    #[test]
    fn parses_stored_policy_and_ignores_bad_json() {
        assert!(!parse(r#"{"rollbackConfigOnFailure":false}"#).rollback_config_on_failure);
        assert!(parse(r#"{"autoApproveAi":true}"#).auto_approve_ai);
        assert!(parse("not json").rollback_config_on_failure);
        assert!(!parse("not json").auto_approve_ai);
        assert!(parse("{}").rollback_config_on_failure);
        assert!(!parse("{}").auto_approve_ai);
    }

    #[test]
    fn saves_and_reloads_policy() {
        let connection = connection();
        save(
            &connection,
            "deploy-1",
            &DeployPolicy {
                rollback_config_on_failure: false,
                auto_approve_ai: true,
                ..Default::default()
            },
        )
        .expect("save");
        let loaded = load(&connection, "deploy-1").expect("load");
        assert!(!loaded.rollback_config_on_failure);
        assert!(loaded.auto_approve_ai);
        save(&connection, "deploy-1", &DeployPolicy::default()).expect("save again");
        assert!(
            load(&connection, "deploy-1")
                .expect("load")
                .rollback_config_on_failure
        );
    }

    #[test]
    fn lists_all_deployments_with_defaults() {
        let connection = connection();
        let rows = list_all(&connection).expect("list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].deployment_id, "deploy-1");
        assert!(!rows[0].policy.auto_approve_ai);

        save(
            &connection,
            "deploy-1",
            &DeployPolicy {
                auto_approve_ai: true,
                ..Default::default()
            },
        )
        .expect("save");
        let rows = list_all(&connection).expect("list");
        assert!(rows[0].policy.auto_approve_ai);
        assert!(save(&connection, "missing", &DeployPolicy::default()).is_err());
    }
}
