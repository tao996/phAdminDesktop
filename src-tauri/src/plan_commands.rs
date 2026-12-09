//! AI 计划的 GUI 命令层；审批动作只从这里（桌面端）发起。

use tauri::{Manager, State};

use crate::AppState;
use crate::plan::{self, APPROVAL_TTL_SECONDS, ApplyResult, Plan};

#[tauri::command]
pub fn list_plans(
    state: State<'_, AppState>,
    status: Option<String>,
    limit: Option<u32>,
) -> Result<Vec<Plan>, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    plan::list(
        &connection,
        status.as_deref(),
        i64::from(limit.unwrap_or(100).clamp(1, 200)),
    )
}

#[tauri::command]
pub fn create_rollback_plan(
    state: State<'_, AppState>,
    deployment_id: String,
) -> Result<Plan, String> {
    plan::create_rollback(state.inner(), &deployment_id)
}

#[tauri::command]
pub fn list_audit_events(
    state: State<'_, AppState>,
    deployment_id: Option<String>,
    plan_id: Option<String>,
    limit: Option<u32>,
) -> Result<Vec<crate::audit::AuditRecord>, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    crate::audit::list(
        &connection,
        deployment_id.as_deref(),
        plan_id.as_deref(),
        i64::from(limit.unwrap_or(100)),
    )
}

#[tauri::command]
pub fn list_deploy_policies(
    state: State<'_, AppState>,
) -> Result<Vec<crate::services::policy::DeploymentPolicyView>, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    crate::services::policy::list_all(&connection)
}

#[tauri::command]
pub fn save_deploy_policy(
    state: State<'_, AppState>,
    deployment_id: String,
    policy: crate::services::policy::DeployPolicy,
) -> Result<(), String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    crate::services::policy::save(&connection, &deployment_id, &policy)
}

#[tauri::command]
pub fn approve_plan(
    state: State<'_, AppState>,
    plan_id: String,
    token: String,
) -> Result<String, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    plan::approve(&connection, &plan_id, &token, "gui", APPROVAL_TTL_SECONDS)
}

#[tauri::command]
pub fn reject_plan(state: State<'_, AppState>, plan_id: String) -> Result<(), String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    plan::reject(&connection, &plan_id, "gui")
}

/// 在桌面端直接执行已批准的计划；长任务放到后台线程，避免阻塞 UI。
#[tauri::command(async)]
pub fn apply_plan(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    plan_id: String,
    token: String,
) -> Result<ApplyResult, String> {
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("获取数据目录失败: {error}"))?;
    plan::apply(state.inner(), &data_dir, &plan_id, &token)
}
