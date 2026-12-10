//! AI 计划与审批。
//!
//! 流程：`create`（AI/CLI）→ `approve`（GUI 用户）→ `consume`（CLI 执行前）
//! → `finish`。计划内容不可变，执行时必须匹配创建时的指纹。

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::Value;

use crate::AppState;
use crate::audit::{self, AuditEvent};
use crate::hash::fingerprint;
use crate::runner;
use crate::services;

pub const PLAN_TTL_SECONDS: i64 = 60 * 60;
pub const APPROVAL_TTL_SECONDS: i64 = 15 * 60;

static PLAN_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub id: String,
    pub deployment_id: String,
    pub kind: String,
    pub payload_json: String,
    pub diff_hash: String,
    pub risk: String,
    pub status: String,
    pub created_by: String,
    pub created_at: String,
    pub expires_at: i64,
    /// 执行结果摘要（成功输出或错误，最多 2000 字符，已脱敏）。
    pub result: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyResult {
    pub plan_id: String,
    pub kind: String,
    pub result: String,
}

pub struct PlanInput<'a> {
    pub deployment_id: &'a str,
    pub kind: &'a str,
    pub payload: Value,
    pub risk: &'a str,
    pub created_by: &'a str,
    pub ttl_seconds: i64,
}

const COLUMNS: &str = "id, deployment_id, kind, payload_json, diff_hash, risk, status, created_by, created_at, expires_at, result";

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn next_id(prefix: &str) -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    format!(
        "{prefix}-{millis}-{}",
        PLAN_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Plan> {
    Ok(Plan {
        id: row.get(0)?,
        deployment_id: row.get(1)?,
        kind: row.get(2)?,
        payload_json: row.get(3)?,
        diff_hash: row.get(4)?,
        risk: row.get(5)?,
        status: row.get(6)?,
        created_by: row.get(7)?,
        created_at: row.get(8)?,
        expires_at: row.get(9)?,
        result: row.get(10)?,
    })
}

/// 规范化 JSON：对象键排序，保证同一内容得到同一指纹。
pub fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys = map.keys().collect::<Vec<_>>();
            keys.sort();
            let body = keys
                .into_iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_default(),
                        canonical_json(&map[key])
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{body}}}")
        }
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",")
        ),
        other => other.to_string(),
    }
}

pub fn plan_fingerprint(kind: &str, deployment_id: &str, payload_json: &str) -> String {
    fingerprint(&format!("{kind}\0{deployment_id}\0{payload_json}"))
}

pub fn create(connection: &Connection, input: PlanInput<'_>) -> Result<Plan, String> {
    if input.deployment_id.trim().is_empty() {
        return Err("deployment_id 不能为空".to_string());
    }
    if input.kind.trim().is_empty() {
        return Err("计划类型不能为空".to_string());
    }
    let deployment_exists = connection
        .query_row(
            "SELECT 1 FROM deployments WHERE id = ?1",
            [input.deployment_id],
            |_| Ok(()),
        )
        .optional()
        .map_err(|error| format!("检查部署失败: {error}"))?
        .is_some();
    if !deployment_exists {
        return Err(format!("部署不存在: {}", input.deployment_id));
    }
    let payload_json = canonical_json(&input.payload);
    let diff_hash = plan_fingerprint(input.kind, input.deployment_id, &payload_json);
    let id = next_id("plan");
    let expires_at = now() + input.ttl_seconds.max(60);
    connection
        .execute(
            "INSERT INTO plans
                (id, deployment_id, kind, payload_json, diff_hash, risk, created_by, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                &id,
                input.deployment_id,
                input.kind,
                payload_json,
                diff_hash,
                input.risk,
                input.created_by,
                expires_at
            ],
        )
        .map_err(|error| format!("创建计划失败: {error}"))?;
    let plan = get(connection, &id)?;
    let _ = audit::record(
        connection,
        AuditEvent {
            actor: input.created_by,
            action: "plan.create",
            deployment_id: input.deployment_id,
            plan_id: &id,
            run_id: "",
            detail: serde_json::json!({
                "kind": input.kind,
                "risk": input.risk,
                "diffHash": diff_hash,
            }),
        },
    );
    Ok(plan)
}

pub fn get(connection: &Connection, plan_id: &str) -> Result<Plan, String> {
    connection
        .query_row(
            &format!("SELECT {COLUMNS} FROM plans WHERE id = ?1"),
            [plan_id],
            from_row,
        )
        .optional()
        .map_err(|error| format!("读取计划失败: {error}"))?
        .ok_or_else(|| format!("计划不存在: {plan_id}"))
}

pub fn list(
    connection: &Connection,
    status: Option<&str>,
    limit: i64,
) -> Result<Vec<Plan>, String> {
    let mut statement = connection
        .prepare(&format!(
            "SELECT {COLUMNS} FROM plans
             WHERE (?1 IS NULL OR status = ?1)
             ORDER BY created_at DESC
             LIMIT ?2"
        ))
        .map_err(|error| format!("读取计划失败: {error}"))?;
    let rows = statement
        .query_map(params![status, limit.clamp(1, 200)], from_row)
        .map_err(|error| format!("读取计划失败: {error}"))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|error| format!("读取计划失败: {error}"))
}

/// 用户批准计划；token 由 GUI 生成，数据库只保存指纹。
pub fn approve(
    connection: &Connection,
    plan_id: &str,
    token: &str,
    approved_by: &str,
    ttl_seconds: i64,
) -> Result<String, String> {
    if token.trim().len() < 8 {
        return Err("审批 token 太短".to_string());
    }
    let plan = get(connection, plan_id)?;
    let current = now();
    if plan.status != "pending" {
        return Err(format!("计划状态不是待审批: {}", plan.status));
    }
    if plan.expires_at <= current {
        return Err("计划已过期".to_string());
    }

    let approval_id = next_id("approval");
    let token_hash = fingerprint(token);
    let expires_at = current + ttl_seconds.max(60);
    let transaction = connection
        .unchecked_transaction()
        .map_err(|error| format!("开启事务失败: {error}"))?;
    transaction
        .execute(
            "INSERT INTO approvals (id, plan_id, token_hash, approved_by, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![&approval_id, plan_id, token_hash, approved_by, expires_at],
        )
        .map_err(|error| format!("保存审批失败: {error}"))?;
    let changed = transaction
        .execute(
            "UPDATE plans SET status = 'approved' WHERE id = ?1 AND status = 'pending'",
            [plan_id],
        )
        .map_err(|error| format!("更新计划状态失败: {error}"))?;
    if changed != 1 {
        return Err("计划已被其他审批修改".to_string());
    }
    transaction
        .commit()
        .map_err(|error| format!("提交审批失败: {error}"))?;

    let _ = audit::record(
        connection,
        AuditEvent {
            actor: approved_by,
            action: "plan.approve",
            deployment_id: &plan.deployment_id,
            plan_id,
            run_id: "",
            detail: serde_json::json!({"approvalId": approval_id, "expiresAt": expires_at}),
        },
    );
    Ok(approval_id)
}

pub fn reject(connection: &Connection, plan_id: &str, actor: &str) -> Result<(), String> {
    let plan = get(connection, plan_id)?;
    let transaction = connection
        .unchecked_transaction()
        .map_err(|error| format!("开启事务失败: {error}"))?;
    transaction
        .execute(
            "UPDATE approvals SET consumed_at = datetime('now')
             WHERE plan_id = ?1 AND consumed_at IS NULL",
            [plan_id],
        )
        .map_err(|error| format!("关闭审批失败: {error}"))?;
    let changed = transaction
        .execute(
            "UPDATE plans SET status = 'rejected'
             WHERE id = ?1 AND status IN ('pending', 'approved')",
            [plan_id],
        )
        .map_err(|error| format!("更新计划状态失败: {error}"))?;
    if changed != 1 {
        return Err("计划已执行或已关闭，不能再拒绝".to_string());
    }
    transaction
        .commit()
        .map_err(|error| format!("提交失败: {error}"))?;
    let _ = audit::record(
        connection,
        AuditEvent {
            actor,
            action: "plan.reject",
            deployment_id: &plan.deployment_id,
            plan_id,
            run_id: "",
            detail: serde_json::json!({}),
        },
    );
    Ok(())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

/// 校验 token 并原子消费审批；成功后计划进入 running。
pub fn consume(connection: &Connection, plan_id: &str, token: &str) -> Result<Plan, String> {
    let plan = get(connection, plan_id)?;
    let current = now();
    if plan.status != "approved" {
        return Err(format!("计划未获批准: {}", plan.status));
    }
    if plan.expires_at <= current {
        return Err("计划已过期".to_string());
    }
    let token_hash = fingerprint(token);

    let transaction = connection
        .unchecked_transaction()
        .map_err(|error| format!("开启事务失败: {error}"))?;
    let approval = transaction
        .query_row(
            "SELECT id, token_hash, expires_at
             FROM approvals
             WHERE plan_id = ?1 AND consumed_at IS NULL
             ORDER BY approved_at DESC
             LIMIT 1",
            [plan_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|error| format!("读取审批失败: {error}"))?
        .ok_or_else(|| "没有可用的审批记录".to_string())?;
    if approval.2 <= current {
        return Err("审批已过期".to_string());
    }
    if !constant_time_eq(approval.1.as_bytes(), token_hash.as_bytes()) {
        return Err("审批 token 不匹配".to_string());
    }
    let consumed = transaction
        .execute(
            "UPDATE approvals SET consumed_at = datetime('now')
             WHERE id = ?1 AND consumed_at IS NULL",
            [&approval.0],
        )
        .map_err(|error| format!("消费审批失败: {error}"))?;
    if consumed != 1 {
        return Err("审批已被使用".to_string());
    }
    let changed = transaction
        .execute(
            "UPDATE plans SET status = 'running' WHERE id = ?1 AND status = 'approved'",
            [plan_id],
        )
        .map_err(|error| format!("更新计划状态失败: {error}"))?;
    if changed != 1 {
        return Err("计划状态已变化".to_string());
    }
    transaction
        .commit()
        .map_err(|error| format!("提交失败: {error}"))?;

    let _ = audit::record(
        connection,
        AuditEvent {
            actor: "cli",
            action: "plan.consume",
            deployment_id: &plan.deployment_id,
            plan_id,
            run_id: "",
            detail: serde_json::json!({"approvalId": approval.0}),
        },
    );
    get(connection, plan_id)
}

pub fn finish(
    connection: &Connection,
    plan_id: &str,
    status: &str,
    detail: &str,
) -> Result<(), String> {
    if status != "succeeded" && status != "failed" {
        return Err("计划结果只能是 succeeded 或 failed".to_string());
    }
    let detail = crate::redact::text(detail);
    let detail = detail.chars().take(2000).collect::<String>();
    let changed = connection
        .execute(
            "UPDATE plans SET status = ?1, result = ?2 WHERE id = ?3 AND status = 'running'",
            params![status, &detail, plan_id],
        )
        .map_err(|error| format!("更新计划结果失败: {error}"))?;
    if changed != 1 {
        return Err("计划不在执行中，无法写结果".to_string());
    }
    let plan = get(connection, plan_id)?;
    let _ = audit::record(
        connection,
        AuditEvent {
            actor: "cli",
            action: "plan.finish",
            deployment_id: &plan.deployment_id,
            plan_id,
            run_id: "",
            detail: serde_json::json!({"status": status, "result": detail}),
        },
    );
    Ok(())
}

/// 维护窗口 `HH:MM-HH:MM`（可跨天）；空窗口不限制。
pub fn in_maintenance_window(window: &str, now: chrono::NaiveTime) -> Result<bool, String> {
    let window = window.trim();
    if window.is_empty() {
        return Ok(true);
    }
    let (start, end) = window
        .split_once('-')
        .ok_or_else(|| format!("维护窗口格式应为 HH:MM-HH:MM: {window}"))?;
    let parse = |value: &str| {
        chrono::NaiveTime::parse_from_str(value.trim(), "%H:%M")
            .map_err(|_| format!("维护窗口时间不合法: {value}"))
    };
    let start = parse(start)?;
    let end = parse(end)?;
    Ok(if start <= end {
        now >= start && now <= end
    } else {
        now >= start || now <= end
    })
}

/// 执行前的治理检查：能力开关、变更冻结、维护窗口。
fn check_apply_policy(state: &AppState, deployment_id: &str) -> Result<(), String> {
    let policy = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        services::policy::load(&connection, deployment_id)?
    };
    if !policy.allow_ai_apply {
        return Err("该部署未允许执行计划（策略 allowAiApply=false）".to_string());
    }
    if policy.frozen {
        return Err("该部署处于变更冻结状态（策略 frozen=true）".to_string());
    }
    if !in_maintenance_window(&policy.maintenance_window, chrono::Local::now().time())? {
        return Err(format!("当前不在维护窗口 {} 内", policy.maintenance_window));
    }
    Ok(())
}

/// 按部署策略回滚本次配置上传；策略关闭或没有配置时返回 None。
fn rollback_config_on_failure(
    state: &AppState,
    deployment_id: &str,
    applied: Option<&services::config::AppliedConfig>,
) -> Result<Option<String>, String> {
    let policy = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        services::policy::load(&connection, deployment_id)?
    };
    if !policy.rollback_config_on_failure {
        return Ok(None);
    }
    let Some(applied) = applied else {
        return Ok(None);
    };
    services::config::rollback_applied_config(state, deployment_id, &applied.files).map(Some)
}

/// 把目标主仓库重置到指定 commit，然后重新部署；回滚与晋级共用。
fn reset_and_deploy(
    state: &AppState,
    data_dir: &Path,
    deployment_id: &str,
    commit: &str,
    progress: &dyn Fn(&str),
) -> Result<Value, String> {
    if commit.len() < 7
        || !commit
            .chars()
            .all(|character| character.is_ascii_hexdigit())
    {
        return Err(format!("没有有效的 commit: {commit}"));
    }
    let target = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        runner::load_target(&connection, deployment_id)?
    };
    let base = target.remote_path.trim_end_matches(['/', '\\']);
    let args = vec![
        format!("--git-dir={base}/.git"),
        format!("--work-tree={base}"),
        "reset".to_string(),
        "--hard".to_string(),
        commit.to_string(),
    ];
    progress("重置代码");
    let (success, output) = runner::capture_target_command(&target, "git", &args)?;
    if !success {
        return Err(format!("代码重置失败: {}", output.trim()));
    }
    progress("重新部署");
    let deploy = services::deploy::run(state, data_dir, deployment_id, true)?;
    Ok(serde_json::json!({"git": output, "deploy": deploy}))
}

/// 失败后的统一处理：按策略回滚配置，再重建容器并做健康检查。
fn recover_after_failure(
    state: &AppState,
    deployment_id: &str,
    applied: Option<&services::config::AppliedConfig>,
    error: &str,
) -> String {
    match rollback_config_on_failure(state, deployment_id, applied) {
        Ok(Some(message)) => match services::deploy::recover(state, deployment_id) {
            Ok(transcript) => format!("{error}\n配置已回滚: {message}\n{transcript}"),
            Err(recovery) => {
                format!("{error}\n配置已回滚: {message}\n容器恢复失败: {recovery}")
            }
        },
        Ok(None) => error.to_string(),
        Err(rollback_error) => format!("{error}\n配置回滚失败: {rollback_error}"),
    }
}

fn execute(
    state: &AppState,
    data_dir: &Path,
    plan: &Plan,
    progress: &dyn Fn(&str),
) -> Result<String, String> {
    progress(&format!("开始执行 {}", plan.kind));
    match plan.kind.as_str() {
        "db.backup" => {
            progress("备份数据库");
            let result = services::database::backup(state, data_dir, &plan.deployment_id)?;
            serde_json::to_string(&result).map_err(|error| format!("结果编码失败: {error}"))
        }
        "db.migrate" => {
            let payload: Value = serde_json::from_str(&plan.payload_json).unwrap_or(Value::Null);
            let modules: Vec<String> = payload
                .get("modules")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_else(|| {
                    payload
                        .get("module")
                        .and_then(Value::as_str)
                        .map(|module| vec![module.to_string()])
                        .unwrap_or_default()
                });
            let backup = services::database::backup(state, data_dir, &plan.deployment_id)?;
            let mut outputs = Vec::new();
            if modules.is_empty() {
                progress("迁移全部模块");
                outputs.push(services::database::migrate(
                    state,
                    &plan.deployment_id,
                    None,
                )?);
            } else {
                let mut done = Vec::new();
                for module in &modules {
                    progress(&format!("迁移模块 {module}"));
                    let output =
                        services::database::migrate(state, &plan.deployment_id, Some(module))
                            .map_err(|error| {
                                format!(
                                    "模块 {module} 迁移失败: {error}\n已完成: {}",
                                    done.join(", ")
                                )
                            })?;
                    done.push(module.clone());
                    outputs.push(output);
                }
            }
            Ok(serde_json::json!({
                "backup": backup,
                "modules": modules,
                "outputs": outputs,
            })
            .to_string())
        }
        "db.seed" => {
            progress("上传并执行 seed");
            services::database::seed(state, data_dir, &plan.deployment_id)
        }
        "db.restore" => {
            let payload: Value = serde_json::from_str(&plan.payload_json).unwrap_or(Value::Null);
            let backup = payload
                .get("backup")
                .and_then(Value::as_str)
                .ok_or_else(|| "db.restore 缺少 backup（本地备份文件名）".to_string())?;
            progress(&format!("恢复备份 {backup}（先做快照）"));
            let result = services::database::restore(state, data_dir, &plan.deployment_id, backup)?;
            serde_json::to_string(&result).map_err(|error| format!("结果编码失败: {error}"))
        }
        "db.push" => {
            let payload: Value = serde_json::from_str(&plan.payload_json).unwrap_or(Value::Null);
            let file = payload
                .get("file")
                .and_then(Value::as_str)
                .ok_or_else(|| "db.push 缺少 file".to_string())?;
            let checksum = payload
                .get("checksum")
                .and_then(Value::as_str)
                .ok_or_else(|| "db.push 缺少 checksum".to_string())?;
            let tables: Vec<String> = payload
                .get("tables")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let result = services::database::push(
                state,
                data_dir,
                &plan.deployment_id,
                file,
                checksum,
                &tables,
            )?;
            progress("SQL 已提交");
            serde_json::to_string(&result).map_err(|error| format!("结果编码失败: {error}"))
        }
        "config" => {
            let payload: Value = serde_json::from_str(&plan.payload_json).unwrap_or(Value::Null);
            let backup = payload
                .get("backup")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            progress("生成配置");
            let generated =
                services::config::write_generated_config(state, data_dir, &plan.deployment_id)?;
            progress("上传配置并回读校验");
            let transcript = services::config::apply_generated_config(
                state,
                data_dir,
                &plan.deployment_id,
                backup,
            )?;
            Ok(serde_json::json!({
                "generated": generated,
                "transcript": transcript.transcript,
            })
            .to_string())
        }
        "sync" => {
            let payload: Value = serde_json::from_str(&plan.payload_json).unwrap_or(Value::Null);
            let item_ids = payload
                .get("items")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let transcript =
                services::sync::sync_items(state, data_dir, &plan.deployment_id, &item_ids)?;
            progress("同步完成");
            let _ = crate::release::record(state, &plan.deployment_id, "synced");
            Ok(transcript)
        }
        "deploy" => {
            let payload: Value = serde_json::from_str(&plan.payload_json).unwrap_or(Value::Null);
            let restart_php = payload
                .get("restartPhp")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let with_config = payload
                .get("config")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let run_preflight = payload
                .get("preflight")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let run_postflight = payload
                .get("postflight")
                .and_then(Value::as_bool)
                .unwrap_or(true);

            let mut transcript = String::new();
            if run_preflight {
                progress("预检");
                let report = services::deploy::preflight(state, &plan.deployment_id)?;
                transcript.push_str(&report.summary());
                if report.has_errors() {
                    return Err(format!("预检失败:\n{}", report.summary()));
                }
            }

            transcript.push_str(&services::config::prepare_runtime_assets(
                state,
                &plan.deployment_id,
            )?);
            let applied = if with_config {
                progress("生成配置");
                let _ =
                    services::config::write_generated_config(state, data_dir, &plan.deployment_id)?;
                progress("上传配置并回读校验");
                let applied = services::config::apply_generated_config(
                    state,
                    data_dir,
                    &plan.deployment_id,
                    true,
                )?;
                transcript.push_str(&applied.transcript);
                Some(applied)
            } else {
                None
            };

            progress("启动 / 更新容器");
            let outcome =
                match services::deploy::run(state, data_dir, &plan.deployment_id, restart_php) {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        progress("部署失败，检查是否需要回滚配置");
                        return Err(recover_after_failure(
                            state,
                            &plan.deployment_id,
                            applied.as_ref(),
                            &error,
                        ));
                    }
                };
            transcript.push_str(&outcome.transcript);

            if run_postflight {
                progress("后检");
                match services::deploy::postflight(state, &plan.deployment_id) {
                    Ok(report) => transcript.push_str(&report.summary()),
                    Err(error) => {
                        if let Ok(connection) = state.db.lock() {
                            let _ = connection.execute(
                                "UPDATE deployments
                                 SET status = 'warning', updated_at = datetime('now')
                                 WHERE id = ?1",
                                [&plan.deployment_id],
                            );
                        }
                        return Err(recover_after_failure(
                            state,
                            &plan.deployment_id,
                            applied.as_ref(),
                            &error,
                        ));
                    }
                }
            }

            let (config_hash, image_tag) = if with_config {
                (
                    services::config::generated_config_hash(data_dir, &plan.deployment_id)
                        .unwrap_or_default(),
                    services::config::generated_env_value(
                        data_dir,
                        &plan.deployment_id,
                        "PHP_IMAGE",
                    )
                    .unwrap_or_default(),
                )
            } else {
                (String::new(), String::new())
            };
            let _ = crate::release::record_details(
                state,
                &plan.deployment_id,
                "deployed",
                &config_hash,
                &image_tag,
            );
            Ok(serde_json::json!({
                "deploy": outcome,
                "transcript": transcript,
            })
            .to_string())
        }
        "release.promote" => {
            let payload: Value = serde_json::from_str(&plan.payload_json).unwrap_or(Value::Null);
            let release_id = payload
                .get("releaseId")
                .and_then(Value::as_str)
                .ok_or_else(|| "release.promote 缺少 releaseId".to_string())?;
            let source_deployment_id = payload
                .get("sourceDeploymentId")
                .and_then(Value::as_str)
                .ok_or_else(|| "release.promote 缺少 sourceDeploymentId".to_string())?;
            let release = {
                let connection = state
                    .db
                    .lock()
                    .map_err(|error| format!("数据库连接被占用: {error}"))?;
                let release = crate::release::get(&connection, release_id)?;
                if release.deployment_id != source_deployment_id {
                    return Err("发布记录不属于来源部署".to_string());
                }
                let same_project: i64 = connection
                    .query_row(
                        "SELECT COUNT(*) FROM deployments source
                         JOIN deployments target ON source.project_id = target.project_id
                         WHERE source.id = ?1 AND target.id = ?2",
                        [source_deployment_id, plan.deployment_id.as_str()],
                        |row| row.get(0),
                    )
                    .map_err(|error| format!("检查项目关系失败: {error}"))?;
                if same_project == 0 {
                    return Err("来源与目标部署不属于同一项目".to_string());
                }
                release
            };

            let outcome = reset_and_deploy(
                state,
                data_dir,
                &plan.deployment_id,
                &release.commit_sha,
                progress,
            )?;
            {
                let connection = state
                    .db
                    .lock()
                    .map_err(|error| format!("数据库连接被占用: {error}"))?;
                let _ = crate::release::create(
                    &connection,
                    &plan.deployment_id,
                    &release.commit_sha,
                    "",
                    "",
                    "",
                    "",
                    "promoted",
                );
            }
            Ok(serde_json::json!({
                "release": release,
                "target": outcome,
            })
            .to_string())
        }
        "release.rollback" => {
            let payload: Value = serde_json::from_str(&plan.payload_json).unwrap_or(Value::Null);
            let release_id = payload
                .get("releaseId")
                .and_then(Value::as_str)
                .ok_or_else(|| "release.rollback 缺少 releaseId".to_string())?;
            let release = {
                let connection = state
                    .db
                    .lock()
                    .map_err(|error| format!("数据库连接被占用: {error}"))?;
                if release_id == "latest" {
                    crate::release::latest(&connection, &plan.deployment_id)?
                        .ok_or_else(|| "当前部署没有发布记录".to_string())?
                } else {
                    crate::release::get(&connection, release_id)?
                }
            };
            if release.deployment_id != plan.deployment_id {
                return Err("发布记录不属于当前部署".to_string());
            }
            if release.commit_sha.len() < 7
                || !release.commit_sha.chars().all(|c| c.is_ascii_hexdigit())
            {
                return Err(format!("发布记录没有有效的 commit: {}", release.commit_sha));
            }
            let outcome = reset_and_deploy(
                state,
                data_dir,
                &plan.deployment_id,
                &release.commit_sha,
                progress,
            )?;
            {
                let connection = state
                    .db
                    .lock()
                    .map_err(|error| format!("数据库连接被占用: {error}"))?;
                let _ = crate::release::create(
                    &connection,
                    &plan.deployment_id,
                    &release.commit_sha,
                    "",
                    "",
                    "",
                    "",
                    "rolled_back",
                );
            }
            Ok(serde_json::json!({
                "release": release,
                "target": outcome,
            })
            .to_string())
        }
        other => Err(format!("暂不支持的计划类型: {other}")),
    }
}

/// 生成一次性审批 token：每次用 OS 随机种子的 SipHash，拼出 192 位十六进制。
pub fn make_token() -> String {
    use std::hash::{BuildHasher, Hasher};

    let mut parts = Vec::new();
    for _ in 0..3 {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u128(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0),
        );
        hasher.write_u32(std::process::id());
        parts.push(format!("{:016x}", hasher.finish()));
    }
    parts.join("")
}

/// 部署策略允许时自动批准计划并把 token 交给调用方；默认策略返回 None。
///
/// 这是给测试 / 虚拟机环境用的显式开关：开启后本地进程可以自批，
/// 生产部署必须保持关闭。
pub fn auto_approve(
    connection: &Connection,
    plan: &Plan,
    actor: &str,
) -> Result<Option<String>, String> {
    let policy = crate::services::policy::load(connection, &plan.deployment_id)?;
    if !policy.auto_approve_ai {
        return Ok(None);
    }
    let token = make_token();
    approve(connection, &plan.id, &token, actor, APPROVAL_TTL_SECONDS)?;
    Ok(Some(token))
}

#[derive(Debug, Clone)]
pub struct PlanDraft {
    pub kind: String,
    pub payload: Value,
    pub risk: String,
}

/// 在一个事务里创建整串计划：任一失败（含审计写入）全部回滚。
pub fn create_sequence(
    connection: &Connection,
    deployment_id: &str,
    created_by: &str,
    items: Vec<PlanDraft>,
) -> Result<Vec<Plan>, String> {
    if items.is_empty() {
        return Err("计划序列不能为空".to_string());
    }
    let transaction = connection
        .unchecked_transaction()
        .map_err(|error| format!("开启事务失败: {error}"))?;
    let mut plans = Vec::new();
    for item in items {
        let plan = create(
            &transaction,
            PlanInput {
                deployment_id,
                kind: &item.kind,
                payload: item.payload,
                risk: &item.risk,
                created_by,
                ttl_seconds: PLAN_TTL_SECONDS,
            },
        )?;
        plans.push(plan);
    }
    transaction
        .commit()
        .map_err(|error| format!("提交计划序列失败: {error}"))?;
    Ok(plans)
}

/// 为部署创建「回滚到上一版本」的计划；仍走正常审批。
pub fn create_rollback(state: &AppState, deployment_id: &str) -> Result<Plan, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    let current = crate::release::latest_deployed(&connection, deployment_id)?
        .ok_or_else(|| "当前部署没有发布记录".to_string())?;
    let previous = crate::release::previous_deployed(&connection, &current)?
        .ok_or_else(|| "没有更早的发布记录可回滚".to_string())?;
    create(
        &connection,
        PlanInput {
            deployment_id,
            kind: "release.rollback",
            payload: serde_json::json!({"releaseId": previous.id}),
            risk: "high",
            created_by: "gui",
            ttl_seconds: PLAN_TTL_SECONDS,
        },
    )
}

/// 从来源部署的某个发布创建「晋级到目标部署」的计划；仍走正常审批。
pub fn create_promotion(
    state: &AppState,
    source: &str,
    release_id: &str,
    target: &str,
    created_by: &str,
) -> Result<Plan, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    let source_deployment = crate::db::resolve_project_deployment(&connection, source)?
        .ok_or_else(|| format!("项目不存在: {source}"))?;
    let target_deployment = crate::db::resolve_project_deployment(&connection, target)?
        .ok_or_else(|| format!("项目不存在: {target}"))?;
    if source_deployment == target_deployment {
        return Err("来源与目标部署相同".to_string());
    }
    let same_project: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM deployments source
             JOIN deployments target ON source.project_id = target.project_id
             WHERE source.id = ?1 AND target.id = ?2",
            [&source_deployment, &target_deployment],
            |row| row.get(0),
        )
        .map_err(|error| format!("检查项目关系失败: {error}"))?;
    if same_project == 0 {
        return Err("来源与目标部署不属于同一项目".to_string());
    }
    let release = if release_id == "latest" {
        crate::release::latest_deployed(&connection, &source_deployment)?
            .ok_or_else(|| "来源部署没有发布记录".to_string())?
    } else {
        crate::release::get(&connection, release_id)?
    };
    if release.deployment_id != source_deployment {
        return Err("发布记录不属于来源部署".to_string());
    }
    create(
        &connection,
        PlanInput {
            deployment_id: &target_deployment,
            kind: "release.promote",
            payload: serde_json::json!({
                "releaseId": release.id,
                "sourceDeploymentId": source_deployment,
                "commit": release.commit_sha,
            }),
            risk: "high",
            created_by,
            ttl_seconds: PLAN_TTL_SECONDS,
        },
    )
}

/// 校验审批、执行计划并写回结果。
pub fn apply(
    state: &AppState,
    data_dir: &Path,
    plan_id: &str,
    token: &str,
) -> Result<ApplyResult, String> {
    apply_with_progress(state, data_dir, plan_id, token, &|_| {})
}

/// 带进度回调的执行；MCP 用它发 progress 通知。
pub fn apply_with_progress(
    state: &AppState,
    data_dir: &Path,
    plan_id: &str,
    token: &str,
    progress: &dyn Fn(&str),
) -> Result<ApplyResult, String> {
    apply_with(state, plan_id, token, |plan| {
        execute(state, data_dir, plan, progress)
    })
}

fn apply_with<F>(
    state: &AppState,
    plan_id: &str,
    token: &str,
    execute: F,
) -> Result<ApplyResult, String>
where
    F: FnOnce(&Plan) -> Result<String, String>,
{
    let plan = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        get(&connection, plan_id)?
    };
    check_apply_policy(state, &plan.deployment_id)?;
    let lock_owner = format!("apply:{plan_id}");
    {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        // 先拿跨进程锁再消费审批：拿不到锁时审批仍然有效，可以稍后重试。
        crate::lock::acquire(
            &connection,
            &plan.deployment_id,
            &lock_owner,
            plan_id,
            crate::lock::DEFAULT_TTL_SECONDS,
        )?;
    }

    let plan = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        match consume(&connection, plan_id, token) {
            Ok(plan) => plan,
            Err(error) => {
                let _ = crate::lock::release(&connection, &plan.deployment_id, &lock_owner);
                return Err(error);
            }
        }
    };

    let outcome = execute(&plan);

    let (status, detail) = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        let _ = crate::lock::release(&connection, &plan.deployment_id, &lock_owner);
        match &outcome {
            Ok(result) => {
                finish(&connection, plan_id, "succeeded", result)?;
                ("succeeded", result.clone())
            }
            Err(error) => {
                let _ = finish(&connection, plan_id, "failed", error);
                ("failed", error.clone())
            }
        }
    };

    crate::services::notify::plan_finished(state, &plan, status, &detail);
    if status == "failed" {
        return Err(detail);
    }
    Ok(ApplyResult {
        plan_id: plan.id,
        kind: plan.kind,
        result: detail,
    })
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
            "phadmin-plan-{millis}-{}.db",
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

    fn create_plan(connection: &Connection) -> Plan {
        create(
            connection,
            PlanInput {
                deployment_id: "deploy-1",
                kind: "db.backup",
                payload: serde_json::json!({"b": 2, "a": 1}),
                risk: "low",
                created_by: "test",
                ttl_seconds: 600,
            },
        )
        .expect("plan")
    }

    #[test]
    fn rejects_unknown_deployment() {
        let (path, connection) = temp_db();
        let error = create(
            &connection,
            PlanInput {
                deployment_id: "missing",
                kind: "db.backup",
                payload: serde_json::json!({}),
                risk: "low",
                created_by: "test",
                ttl_seconds: 60,
            },
        )
        .expect_err("unknown deployment");
        assert!(error.contains("部署不存在"));
        drop(connection);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn canonical_json_sorts_object_keys() {
        let left = canonical_json(&serde_json::json!({"b": 2, "a": 1}));
        let right = canonical_json(&serde_json::json!({"a": 1, "b": 2}));
        assert_eq!(left, right);
    }

    #[test]
    fn approval_is_bound_to_plan_and_consumed_once() {
        let (path, connection) = temp_db();
        let plan = create_plan(&connection);
        approve(&connection, &plan.id, "token-12345678", "gui", 600).expect("approve");

        let running = consume(&connection, &plan.id, "token-12345678").expect("consume");
        assert_eq!(running.status, "running");
        assert!(consume(&connection, &plan.id, "token-12345678").is_err());

        finish(&connection, &plan.id, "succeeded", "done").expect("finish");
        let finished = get(&connection, &plan.id).expect("get");
        assert_eq!(finished.status, "succeeded");
        assert_eq!(finished.result, "done");

        drop(connection);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn wrong_token_and_rejection_are_refused() {
        let (path, connection) = temp_db();
        let plan = create_plan(&connection);
        approve(&connection, &plan.id, "token-12345678", "gui", 600).expect("approve");
        assert!(consume(&connection, &plan.id, "token-87654321").is_err());

        reject(&connection, &plan.id, "gui").expect("reject");
        assert!(consume(&connection, &plan.id, "token-12345678").is_err());

        drop(connection);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn apply_takes_the_deployment_lock_and_records_result() {
        let (path, connection) = temp_db();
        let plan = create_plan(&connection);
        approve(&connection, &plan.id, "token-12345678", "gui", 600).expect("approve");
        let state = AppState::new(connection);

        let result = apply_with(&state, &plan.id, "token-12345678", |_| Ok("ok".to_string()))
            .expect("apply");
        assert_eq!(result.result, "ok");

        let connection = state.db.lock().expect("db");
        assert!(
            crate::lock::current(&connection, "deploy-1")
                .expect("lock")
                .is_none()
        );
        assert_eq!(get(&connection, &plan.id).expect("get").status, "succeeded");
        drop(connection);
        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn lock_conflict_does_not_consume_the_approval() {
        let (path, connection) = temp_db();
        let plan = create_plan(&connection);
        approve(&connection, &plan.id, "token-12345678", "gui", 600).expect("approve");
        let state = AppState::new(connection);
        let other = Connection::open(&path).expect("other connection");
        crate::lock::acquire(&other, "deploy-1", "other-owner", "run-x", 600).expect("hold lock");

        let error = apply_with(&state, &plan.id, "token-12345678", |_| Ok("ok".to_string()))
            .expect_err("lock conflict");
        assert!(error.contains("占用"));

        let connection = state.db.lock().expect("db");
        assert_eq!(get(&connection, &plan.id).expect("get").status, "approved");
        let open_approvals: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM approvals WHERE plan_id = ?1 AND consumed_at IS NULL",
                [&plan.id],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(open_approvals, 1);
        drop(connection);
        drop(other);
        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn rollback_plan_targets_the_previous_release() {
        let (path, connection) = temp_db();
        let first = crate::release::create(
            &connection,
            "deploy-1",
            "abc1234",
            "",
            "",
            "",
            "",
            "deployed",
        )
        .expect("first");
        let second = crate::release::create(
            &connection,
            "deploy-1",
            "def5678",
            "",
            "",
            "",
            "",
            "deployed",
        )
        .expect("second");
        let state = AppState::new(connection);

        let plan = create_rollback(&state, "deploy-1").expect("rollback plan");
        assert_eq!(plan.kind, "release.rollback");
        assert_eq!(plan.risk, "high");
        let payload: Value = serde_json::from_str(&plan.payload_json).expect("payload");
        assert_eq!(payload["releaseId"], first.id);
        assert_ne!(payload["releaseId"], second.id);

        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn auto_approve_requires_the_policy_and_returns_a_token() {
        let (path, connection) = temp_db();
        let plan = create_plan(&connection);
        assert_eq!(auto_approve(&connection, &plan, "cli").expect("off"), None);
        assert_eq!(get(&connection, &plan.id).expect("get").status, "pending");

        crate::services::policy::save(
            &connection,
            "deploy-1",
            &crate::services::policy::DeployPolicy {
                auto_approve_ai: true,
                ..Default::default()
            },
        )
        .expect("policy");
        let token = auto_approve(&connection, &plan, "cli")
            .expect("on")
            .expect("token");
        assert!(token.len() >= 32);
        assert_eq!(get(&connection, &plan.id).expect("get").status, "approved");
        consume(&connection, &plan.id, &token).expect("consume");

        drop(connection);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn maintenance_window_handles_day_and_overnight_ranges() {
        let at =
            |hour, minute| chrono::NaiveTime::from_hms_opt(hour, minute, 0).expect("valid time");
        assert!(in_maintenance_window("", at(12, 0)).expect("any"));
        assert!(in_maintenance_window("09:00-17:00", at(10, 0)).expect("inside"));
        assert!(in_maintenance_window("09:00-17:00", at(17, 0)).expect("end"));
        assert!(!in_maintenance_window("09:00-17:00", at(8, 59)).expect("outside"));
        assert!(in_maintenance_window("22:00-06:00", at(23, 0)).expect("overnight"));
        assert!(in_maintenance_window("22:00-06:00", at(2, 0)).expect("overnight"));
        assert!(!in_maintenance_window("22:00-06:00", at(12, 0)).expect("outside"));
        assert!(in_maintenance_window("bad", at(12, 0)).is_err());
    }

    #[test]
    fn frozen_policy_blocks_apply_without_consuming_the_approval() {
        let (path, connection) = temp_db();
        let plan = create_plan(&connection);
        approve(&connection, &plan.id, "token-12345678", "gui", 600).expect("approve");
        crate::services::policy::save(
            &connection,
            "deploy-1",
            &crate::services::policy::DeployPolicy {
                frozen: true,
                ..Default::default()
            },
        )
        .expect("policy");
        let state = AppState::new(connection);

        let error = apply_with(&state, &plan.id, "token-12345678", |_| Ok("ok".to_string()))
            .expect_err("frozen policy");
        assert!(error.contains("冻结"), "{error}");

        let connection = state.db.lock().expect("db");
        assert_eq!(get(&connection, &plan.id).expect("get").status, "approved");
        let open_approvals: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM approvals WHERE plan_id = ?1 AND consumed_at IS NULL",
                [&plan.id],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(open_approvals, 1);
        drop(connection);
        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn promotion_plan_requires_same_project_and_source_release() {
        let (path, connection) = temp_db();
        connection
            .execute_batch(
                "INSERT INTO servers (id, name, host, environment, status, latency)
                    VALUES ('s2', 's2', '127.0.0.1', 'test', 'running', '0');
                 INSERT INTO deployments (id, server_id, project_id, remote_path)
                    VALUES ('deploy-2', 's2', 'p1', '/tmp/deploy-2');
                 INSERT INTO projects (id, name, title) VALUES ('p2', 'p2', 'p2');
                 INSERT INTO deployments (id, server_id, project_id, remote_path)
                    VALUES ('deploy-3', 's1', 'p2', '/tmp/deploy-3');",
            )
            .expect("fixture");
        let release = crate::release::create(
            &connection,
            "deploy-1",
            "abc1234",
            "",
            "",
            "",
            "",
            "deployed",
        )
        .expect("release");
        let state = AppState::new(connection);

        let plan = create_promotion(&state, "deploy-1", &release.id, "deploy-2", "cli")
            .expect("promote plan");
        assert_eq!(plan.kind, "release.promote");
        assert_eq!(plan.deployment_id, "deploy-2");
        assert_eq!(plan.risk, "high");
        let payload: Value = serde_json::from_str(&plan.payload_json).expect("payload");
        assert_eq!(payload["releaseId"], release.id);
        assert_eq!(payload["sourceDeploymentId"], "deploy-1");
        assert_eq!(payload["commit"], "abc1234");

        assert!(create_promotion(&state, "deploy-1", &release.id, "deploy-3", "cli").is_err());
        assert!(create_promotion(&state, "deploy-1", &release.id, "deploy-1", "cli").is_err());
        assert!(create_promotion(&state, "deploy-2", &release.id, "deploy-1", "cli").is_err());

        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn plan_sequence_is_atomic() {
        let (path, connection) = temp_db();
        let draft = |kind: &str| PlanDraft {
            kind: kind.to_string(),
            payload: serde_json::json!({}),
            risk: "low".to_string(),
        };
        let plans = create_sequence(
            &connection,
            "deploy-1",
            "cli",
            vec![draft("db.backup"), draft("config")],
        )
        .expect("sequence");
        assert_eq!(plans.len(), 2);
        assert_eq!(
            list(&connection, Some("pending"), 10).expect("list").len(),
            2
        );

        let error = create_sequence(
            &connection,
            "deploy-1",
            "cli",
            vec![draft("db.backup"), draft("")],
        )
        .expect_err("invalid item");
        assert!(error.contains("计划类型"), "{error}");
        assert_eq!(
            list(&connection, Some("pending"), 10).expect("list").len(),
            2,
            "失败的序列不能留下半套计划"
        );

        drop(connection);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn executes_config_plan_against_filesystem_target() {
        let (path, connection) = temp_db();
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let remote = std::env::temp_dir().join(format!("phadmin-plan-config-remote-{millis}"));
        let data_dir = std::env::temp_dir().join(format!("phadmin-plan-config-data-{millis}"));
        std::fs::create_dir_all(&remote).expect("remote dir");
        connection
            .execute(
                "UPDATE servers SET kind = 'filesystem', host = '', username = '' WHERE id = 's1'",
                [],
            )
            .expect("server");
        connection
            .execute(
                "UPDATE deployments SET remote_path = ?1 WHERE id = 'deploy-1'",
                [remote.to_string_lossy().to_string()],
            )
            .expect("deployment");

        let plan = create(
            &connection,
            PlanInput {
                deployment_id: "deploy-1",
                kind: "config",
                payload: serde_json::json!({"backup": true}),
                risk: "medium",
                created_by: "test",
                ttl_seconds: 600,
            },
        )
        .expect("plan");
        approve(&connection, &plan.id, "token-12345678", "gui", 600).expect("approve");

        let state = AppState::new(connection);
        let result = apply(&state, &data_dir, &plan.id, "token-12345678").expect("apply");
        assert_eq!(result.kind, "config");
        assert!(remote.join(".env").is_file());
        assert!(remote.join("src/config/config.php").is_file());
        assert!(remote.join("docker/php/php.ini").is_file());
        let value: serde_json::Value = serde_json::from_str(&result.result).expect("result json");
        assert!(value.get("generated").is_some());
        assert!(value.get("transcript").is_some());

        drop(state);
        let _ = std::fs::remove_dir_all(remote);
        let _ = std::fs::remove_dir_all(data_dir);
        let _ = std::fs::remove_file(path);
    }
}
