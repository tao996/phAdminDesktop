//! 部署策略：控制失败后的处理方式。
//!
//! 策略存在 `deployment_policies.policy_json`；缺失或字段缺省时使用安全默认值。

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeployPolicy {
    /// 部署失败时是否恢复本次上传前的配置。
    pub rollback_config_on_failure: bool,
    /// 是否允许 AI/CLI 在创建计划后自动批准并拿到一次性 token。
    /// 默认关闭；只应在测试 / 虚拟机部署上开启。
    pub auto_approve_ai: bool,
}

impl Default for DeployPolicy {
    fn default() -> Self {
        Self {
            rollback_config_on_failure: true,
            auto_approve_ai: false,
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

pub fn save(
    connection: &Connection,
    deployment_id: &str,
    policy: &DeployPolicy,
) -> Result<(), String> {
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
}
