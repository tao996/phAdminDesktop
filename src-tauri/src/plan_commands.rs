//! AI 计划的 GUI 命令层；审批动作只从这里（桌面端）发起。

use tauri::State;

use crate::AppState;
use crate::plan::{self, APPROVAL_TTL_SECONDS, Plan};

#[tauri::command]
pub fn list_pending_plans(state: State<'_, AppState>) -> Result<Vec<Plan>, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    plan::list(&connection, Some("pending"), 50)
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
