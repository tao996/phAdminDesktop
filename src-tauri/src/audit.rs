//! 审计事件：AI / GUI / CLI 的所有写操作都应留下记录。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::Value;

static AUDIT_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditRecord {
    pub id: String,
    pub actor: String,
    pub action: String,
    pub deployment_id: String,
    pub plan_id: String,
    pub run_id: String,
    pub detail_json: String,
    pub created_at: String,
}

pub struct AuditEvent<'a> {
    pub actor: &'a str,
    pub action: &'a str,
    pub deployment_id: &'a str,
    pub plan_id: &'a str,
    pub run_id: &'a str,
    pub detail: Value,
}

/// 写入一条审计事件并返回 ID。
pub fn record(connection: &Connection, event: AuditEvent<'_>) -> Result<String, String> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let id = format!(
        "audit-{millis}-{}",
        AUDIT_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let detail = serde_json::to_string(&event.detail).unwrap_or_else(|_| "{}".to_string());
    connection
        .execute(
            "INSERT INTO audit_events
                (id, actor, action, deployment_id, plan_id, run_id, detail_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                &id,
                event.actor,
                event.action,
                event.deployment_id,
                event.plan_id,
                event.run_id,
                detail
            ],
        )
        .map_err(|error| format!("写入审计日志失败: {error}"))?;
    Ok(id)
}

/// 最近审计事件；可按 deployment / plan 过滤。
pub fn list(
    connection: &Connection,
    deployment_id: Option<&str>,
    plan_id: Option<&str>,
    limit: i64,
) -> Result<Vec<AuditRecord>, String> {
    let mut statement = connection
        .prepare(
            "SELECT id, actor, action, deployment_id, plan_id, run_id, detail_json, created_at
             FROM audit_events
             WHERE (?1 IS NULL OR deployment_id = ?1)
               AND (?2 IS NULL OR plan_id = ?2)
             ORDER BY created_at DESC, id DESC
             LIMIT ?3",
        )
        .map_err(|error| format!("读取审计日志失败: {error}"))?;
    let rows = statement
        .query_map(
            params![deployment_id, plan_id, limit.clamp(1, 500)],
            |row| {
                Ok(AuditRecord {
                    id: row.get(0)?,
                    actor: row.get(1)?,
                    action: row.get(2)?,
                    deployment_id: row.get(3)?,
                    plan_id: row.get(4)?,
                    run_id: row.get(5)?,
                    detail_json: row.get(6)?,
                    created_at: row.get(7)?,
                })
            },
        )
        .map_err(|error| format!("读取审计日志失败: {error}"))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|error| format!("读取审计日志失败: {error}"))
}

/// 审计事件的 Markdown 导出（列表 + 每条 detail）。
pub fn markdown(records: &[AuditRecord]) -> String {
    let mut output = String::from("# PhAdmin 审计事件\n\n");
    output.push_str("| 时间 | 动作 | 执行者 | 部署 | 计划 | 任务 |\n");
    output.push_str("|---|---|---|---|---|---|\n");
    for record in records {
        let field = |value: &str| {
            if value.is_empty() {
                "-".to_string()
            } else {
                value.to_string()
            }
        };
        output.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            record.created_at,
            record.action,
            record.actor,
            field(&record.deployment_id),
            field(&record.plan_id),
            field(&record.run_id),
        ));
    }
    output.push_str("\n## 详情\n\n");
    for record in records {
        output.push_str(&format!(
            "### {} · {}\n\n```json\n{}\n```\n\n",
            record.action, record.created_at, record.detail_json
        ));
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn records_and_reads_back_an_event() {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("phadmin-audit-{millis}.db"));
        let connection = Connection::open(&path).expect("connection");
        crate::db::migrate(&connection).expect("schema");

        let id = record(
            &connection,
            AuditEvent {
                actor: "test",
                action: "deploy.start",
                deployment_id: "deploy-1",
                plan_id: "plan-1",
                run_id: "run-1",
                detail: serde_json::json!({"steps": 3}),
            },
        )
        .expect("record");

        let (action, detail): (String, String) = connection
            .query_row(
                "SELECT action, detail_json FROM audit_events WHERE id = ?1",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read");
        assert_eq!(action, "deploy.start");
        assert!(detail.contains("\"steps\":3"));

        let events = list(&connection, Some("deploy-1"), Some("plan-1"), 10).expect("list");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].action, "deploy.start");
        assert!(
            list(&connection, Some("other"), None, 10)
                .expect("list")
                .is_empty()
        );

        let events = list(&connection, None, None, 10).expect("list");
        let markdown = markdown(&events);
        assert!(markdown.contains("# PhAdmin 审计事件"));
        assert!(markdown.contains("deploy.start"));
        assert!(markdown.contains("\"steps\":3"));

        drop(connection);
        let _ = std::fs::remove_file(path);
    }
}
