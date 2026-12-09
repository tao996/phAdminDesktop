//! deployment 级跨进程写锁。
//!
//! GUI 与 CLI 可能同时操作同一个 deployment，进程内的 `Mutex` 不够，锁必须
//! 落在 SQLite 里。锁带过期时间，进程崩溃后不会永久占住。

use rusqlite::{Connection, OptionalExtension, params};

/// 默认锁时长：部署步骤最长 30 分钟，留足余量。
pub const DEFAULT_TTL_SECONDS: i64 = 6 * 60 * 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockInfo {
    pub deployment_id: String,
    pub owner: String,
    pub run_id: String,
    pub acquired_at: i64,
    pub expires_at: i64,
}

/// 获取锁；同一 owner 可续期，过期锁可被抢占。
pub fn acquire(
    connection: &Connection,
    deployment_id: &str,
    owner: &str,
    run_id: &str,
    ttl_seconds: i64,
) -> Result<LockInfo, String> {
    if deployment_id.trim().is_empty() {
        return Err("deployment_id 不能为空".to_string());
    }
    if owner.trim().is_empty() {
        return Err("锁 owner 不能为空".to_string());
    }
    let now = chrono::Utc::now().timestamp();
    let expires_at = now + ttl_seconds.max(60);
    let changed = connection
        .execute(
            "INSERT INTO deployment_locks
                (deployment_id, owner, run_id, acquired_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(deployment_id) DO UPDATE SET
                owner = excluded.owner,
                run_id = excluded.run_id,
                acquired_at = excluded.acquired_at,
                expires_at = excluded.expires_at
             WHERE deployment_locks.expires_at <= ?4
                OR deployment_locks.owner = excluded.owner",
            params![deployment_id, owner, run_id, now, expires_at],
        )
        .map_err(|error| format!("获取部署锁失败: {error}"))?;
    if changed == 0 {
        return match current(connection, deployment_id)? {
            Some(lock) => Err(format!(
                "项目正在被其他任务占用（owner={}, run={}, 到期时间={}）",
                lock.owner, lock.run_id, lock.expires_at
            )),
            None => Err("项目正在被其他任务占用".to_string()),
        };
    }
    Ok(LockInfo {
        deployment_id: deployment_id.to_string(),
        owner: owner.to_string(),
        run_id: run_id.to_string(),
        acquired_at: now,
        expires_at,
    })
}

/// 读取当前锁（没有则返回 `None`）。
pub fn current(connection: &Connection, deployment_id: &str) -> Result<Option<LockInfo>, String> {
    connection
        .query_row(
            "SELECT deployment_id, owner, run_id, acquired_at, expires_at
             FROM deployment_locks
             WHERE deployment_id = ?1",
            [deployment_id],
            |row| {
                Ok(LockInfo {
                    deployment_id: row.get(0)?,
                    owner: row.get(1)?,
                    run_id: row.get(2)?,
                    acquired_at: row.get(3)?,
                    expires_at: row.get(4)?,
                })
            },
        )
        .optional()
        .map_err(|error| format!("读取部署锁失败: {error}"))
}

/// 释放锁；只有 owner 匹配才会删除。
pub fn release(connection: &Connection, deployment_id: &str, owner: &str) -> Result<bool, String> {
    let removed = connection
        .execute(
            "DELETE FROM deployment_locks WHERE deployment_id = ?1 AND owner = ?2",
            params![deployment_id, owner],
        )
        .map_err(|error| format!("释放部署锁失败: {error}"))?;
    Ok(removed > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_db() -> PathBuf {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("phadmin-lock-{}-{millis}.db", std::process::id()))
    }

    #[test]
    fn lock_is_exclusive_across_connections_and_can_expire() {
        let path = temp_db();
        let first = Connection::open(&path).expect("first connection");
        crate::db::migrate(&first).expect("schema");
        first
            .execute_batch(
                "INSERT INTO servers (id, name, host, environment, status, latency)
                    VALUES ('s1', 's1', '127.0.0.1', 'test', 'running', '0');
                 INSERT INTO projects (id, name, title) VALUES ('p1', 'p1', 'p1');
                 INSERT INTO deployments (id, server_id, project_id, remote_path)
                    VALUES ('deploy-1', 's1', 'p1', '/tmp/deploy-1');",
            )
            .expect("deployment fixture");
        let second = Connection::open(&path).expect("second connection");

        acquire(&first, "deploy-1", "owner-a", "run-a", 60).expect("first lock");
        assert!(
            acquire(&second, "deploy-1", "owner-b", "run-b", 60).is_err(),
            "second owner must not get the lock"
        );
        assert!(
            acquire(&second, "deploy-1", "owner-a", "run-a", 60).is_ok(),
            "same owner may renew"
        );

        second
            .execute(
                "UPDATE deployment_locks SET expires_at = 0 WHERE deployment_id = 'deploy-1'",
                [],
            )
            .expect("expire lock");
        let lock_b = acquire(&second, "deploy-1", "owner-b", "run-b", 60).expect("takeover");
        assert_eq!(lock_b.owner, "owner-b");

        assert!(!release(&first, "deploy-1", "owner-a").expect("wrong owner release"));
        assert!(release(&second, "deploy-1", "owner-b").expect("release"));
        assert!(current(&second, "deploy-1").expect("read lock").is_none());

        drop(first);
        drop(second);
        let _ = std::fs::remove_file(path);
    }
}
