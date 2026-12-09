//! 审计事件：AI / GUI / CLI 的所有写操作都应留下记录。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, params};
use serde_json::Value;

static AUDIT_COUNTER: AtomicU64 = AtomicU64::new(1);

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

        drop(connection);
        let _ = std::fs::remove_file(path);
    }
}
