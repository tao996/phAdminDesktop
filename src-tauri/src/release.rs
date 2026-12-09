//! 发布版本记录：线上当前是什么 commit，以及回滚目标。

use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::AppState;

static RELEASE_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Release {
    pub id: String,
    pub deployment_id: String,
    pub commit_sha: String,
    pub bundle_hash: String,
    pub config_hash: String,
    pub migration_version: String,
    pub image_tag: String,
    pub status: String,
    pub created_at: String,
}

const COLUMNS: &str = "id, deployment_id, commit_sha, bundle_hash, config_hash, migration_version, image_tag, status, created_at";

fn next_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    format!(
        "release-{millis}-{}",
        RELEASE_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Release> {
    Ok(Release {
        id: row.get(0)?,
        deployment_id: row.get(1)?,
        commit_sha: row.get(2)?,
        bundle_hash: row.get(3)?,
        config_hash: row.get(4)?,
        migration_version: row.get(5)?,
        image_tag: row.get(6)?,
        status: row.get(7)?,
        created_at: row.get(8)?,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn create(
    connection: &Connection,
    deployment_id: &str,
    commit_sha: &str,
    bundle_hash: &str,
    config_hash: &str,
    migration_version: &str,
    image_tag: &str,
    status: &str,
) -> Result<Release, String> {
    if deployment_id.trim().is_empty() {
        return Err("deployment_id 不能为空".to_string());
    }
    let id = next_id();
    connection
        .execute(
            "INSERT INTO releases
                (id, deployment_id, commit_sha, bundle_hash, config_hash,
                 migration_version, image_tag, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                &id,
                deployment_id,
                commit_sha,
                bundle_hash,
                config_hash,
                migration_version,
                image_tag,
                status
            ],
        )
        .map_err(|error| format!("写入发布记录失败: {error}"))?;
    get(connection, &id)
}

pub fn get(connection: &Connection, release_id: &str) -> Result<Release, String> {
    connection
        .query_row(
            &format!("SELECT {COLUMNS} FROM releases WHERE id = ?1"),
            [release_id],
            from_row,
        )
        .optional()
        .map_err(|error| format!("读取发布记录失败: {error}"))?
        .ok_or_else(|| format!("发布记录不存在: {release_id}"))
}

pub fn list(
    connection: &Connection,
    deployment_id: &str,
    limit: i64,
) -> Result<Vec<Release>, String> {
    let mut statement = connection
        .prepare(&format!(
            "SELECT {COLUMNS} FROM releases
             WHERE deployment_id = ?1
             ORDER BY created_at DESC, id DESC
             LIMIT ?2"
        ))
        .map_err(|error| format!("读取发布记录失败: {error}"))?;
    let rows = statement
        .query_map(params![deployment_id, limit.clamp(1, 200)], from_row)
        .map_err(|error| format!("读取发布记录失败: {error}"))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|error| format!("读取发布记录失败: {error}"))
}

pub fn latest(connection: &Connection, deployment_id: &str) -> Result<Option<Release>, String> {
    connection
        .query_row(
            &format!(
                "SELECT {COLUMNS} FROM releases
                 WHERE deployment_id = ?1
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1"
            ),
            [deployment_id],
            from_row,
        )
        .optional()
        .map_err(|error| format!("读取发布记录失败: {error}"))
}

/// 本地仓库 HEAD；未配置本地仓库或 git 失败时返回空字符串。
pub fn local_head(state: &AppState) -> String {
    let local_path = state.db.lock().ok().and_then(|connection| {
        connection
            .query_row(
                "SELECT value FROM settings WHERE key = 'local_repo_path'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
    });
    let Some(local_path) = local_path else {
        return String::new();
    };
    Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(local_path)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_default()
}

/// 在同步 / 部署成功后记录一条发布。
pub fn record(state: &AppState, deployment_id: &str, status: &str) -> Result<Release, String> {
    record_details(state, deployment_id, status, "", "")
}

/// 带配置指纹 / 镜像标签的发布记录；空字符串表示未采集。
pub fn record_details(
    state: &AppState,
    deployment_id: &str,
    status: &str,
    config_hash: &str,
    image_tag: &str,
) -> Result<Release, String> {
    let commit = local_head(state);
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    create(
        &connection,
        deployment_id,
        &commit,
        "",
        config_hash,
        "",
        image_tag,
        status,
    )
}

/// 当前线上版本：最近一条已部署/已回滚记录（忽略仅同步的记录）。
pub fn latest_deployed(
    connection: &Connection,
    deployment_id: &str,
) -> Result<Option<Release>, String> {
    connection
        .query_row(
            &format!(
                "SELECT {COLUMNS} FROM releases
                 WHERE deployment_id = ?1 AND status IN ('deployed', 'rolled_back')
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1"
            ),
            [deployment_id],
            from_row,
        )
        .optional()
        .map_err(|error| format!("读取发布记录失败: {error}"))
}

/// 比 `release` 更早的一条已部署/已回滚记录。
pub fn previous_deployed(
    connection: &Connection,
    release: &Release,
) -> Result<Option<Release>, String> {
    connection
        .query_row(
            &format!(
                "SELECT {COLUMNS} FROM releases
                 WHERE deployment_id = ?1
                   AND status IN ('deployed', 'rolled_back')
                   AND (created_at < ?2 OR (created_at = ?2 AND id < ?3))
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1"
            ),
            params![&release.deployment_id, &release.created_at, &release.id],
            from_row,
        )
        .optional()
        .map_err(|error| format!("读取发布记录失败: {error}"))
}

/// 同一 deployment 里比 `release` 更早的一条记录。
pub fn previous(connection: &Connection, release: &Release) -> Result<Option<Release>, String> {
    connection
        .query_row(
            &format!(
                "SELECT {COLUMNS} FROM releases
                 WHERE deployment_id = ?1
                   AND (created_at < ?2 OR (created_at = ?2 AND id < ?3))
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1"
            ),
            params![&release.deployment_id, &release.created_at, &release.id],
            from_row,
        )
        .optional()
        .map_err(|error| format!("读取发布记录失败: {error}"))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseChange {
    pub field: String,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseDiff {
    pub from: Release,
    pub to: Release,
    pub changes: Vec<ReleaseChange>,
}

pub fn diff(from: Release, to: Release) -> ReleaseDiff {
    let mut changes = Vec::new();
    {
        let mut push = |field: &str, left: &str, right: &str| {
            if left != right {
                changes.push(ReleaseChange {
                    field: field.to_string(),
                    from: left.to_string(),
                    to: right.to_string(),
                });
            }
        };
        push("status", &from.status, &to.status);
        push("commitSha", &from.commit_sha, &to.commit_sha);
        push("bundleHash", &from.bundle_hash, &to.bundle_hash);
        push("configHash", &from.config_hash, &to.config_hash);
        push(
            "migrationVersion",
            &from.migration_version,
            &to.migration_version,
        );
        push("imageTag", &from.image_tag, &to.image_tag);
        push("createdAt", &from.created_at, &to.created_at);
    }
    ReleaseDiff { from, to, changes }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_db() -> (PathBuf, Connection) {
        static TEST_DB: AtomicU64 = AtomicU64::new(1);
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "phadmin-release-{millis}-{}.db",
            TEST_DB.fetch_add(1, Ordering::Relaxed)
        ));
        let connection = Connection::open(&path).expect("connection");
        crate::db::migrate(&connection).expect("schema");
        connection
            .execute_batch(
                "INSERT INTO servers (id, name, host, environment, status, latency)
                    VALUES ('s1', 's1', '127.0.0.1', 'test', 'running', '0');
                 INSERT INTO projects (id, name, title) VALUES ('p1', 'p1', 'p1');
                 INSERT INTO deployments (id, server_id, project_id, remote_path)
                    VALUES ('deploy-1', 's1', 'p1', '/tmp/deploy-1');",
            )
            .expect("fixture");
        (path, connection)
    }

    #[test]
    fn creates_lists_and_reads_releases() {
        let (path, connection) = temp_db();
        let first = create(
            &connection,
            "deploy-1",
            "abc1234",
            "b1",
            "c1",
            "1.0.2",
            "php:5.23",
            "deployed",
        )
        .expect("first");
        let second =
            create(&connection, "deploy-1", "def5678", "", "", "", "", "synced").expect("second");

        let rows = list(&connection, "deploy-1", 10).expect("list");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, second.id);
        assert_eq!(rows[1].id, first.id);
        assert_eq!(
            get(&connection, &first.id).expect("get").commit_sha,
            "abc1234"
        );
        assert_eq!(
            latest(&connection, "deploy-1")
                .expect("latest")
                .expect("some")
                .commit_sha,
            "def5678"
        );

        drop(connection);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn finds_previous_release_and_diffs_fields() {
        let (path, connection) = temp_db();
        let first = create(
            &connection,
            "deploy-1",
            "abc1234",
            "",
            "c1",
            "",
            "php:5.23",
            "deployed",
        )
        .expect("first");
        let second = create(
            &connection,
            "deploy-1",
            "def5678",
            "",
            "c2",
            "",
            "php:5.23",
            "deployed",
        )
        .expect("second");

        let earlier = previous(&connection, &second)
            .expect("previous")
            .expect("some");
        assert_eq!(earlier.id, first.id);

        let diff = diff(earlier, second);
        assert!(diff.changes.iter().any(|change| change.field == "commitSha"
            && change.from == "abc1234"
            && change.to == "def5678"));
        assert!(
            diff.changes
                .iter()
                .any(|change| change.field == "configHash")
        );
        assert!(!diff.changes.iter().any(|change| change.field == "imageTag"));

        let synced =
            create(&connection, "deploy-1", "fff0000", "", "", "", "", "synced").expect("synced");
        assert_eq!(
            latest_deployed(&connection, "deploy-1")
                .expect("latest deployed")
                .expect("some")
                .id,
            diff.to.id
        );
        assert_ne!(synced.id, diff.to.id);
        assert_eq!(
            previous_deployed(&connection, &diff.to)
                .expect("previous deployed")
                .expect("some")
                .id,
            first.id
        );

        drop(connection);
        let _ = std::fs::remove_file(path);
    }
}
