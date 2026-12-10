//! 最小 MCP server（stdio）：把已有的只读 / 计划 / 执行能力暴露给 AI 客户端。
//!
//! 协议是 JSON-RPC 2.0，一行一条消息；stdout 只写协议消息，诊断写 stderr。
//! 工具与 CLI 共用同一套 service 层，不在这里直接拼 shell 或 SQL。

use std::cell::{Cell, RefCell};
use std::io::{BufRead, Write};
use std::path::Path;

use serde_json::{Value, json};

use crate::AppState;

const PROTOCOL_VERSION: &str = "2025-06-18";
/// 每次 MCP 会话最多执行多少次写工具（apply_plan）；0 表示不限。
const DEFAULT_WRITE_LIMIT: u32 = 10;

fn write_limit() -> u32 {
    std::env::var("PHADMIN_MCP_MAX_WRITES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_WRITE_LIMIT)
}

#[cfg(test)]
fn ignore(_: Value) {}

/// MCP 的可选进度通知：请求带 `_meta.progressToken` 时才发送。
struct Progress<'a> {
    token: Option<Value>,
    current: Cell<u64>,
    send: &'a dyn Fn(Value),
}

impl Progress<'_> {
    #[cfg(test)]
    fn disabled() -> Progress<'static> {
        Progress {
            token: None,
            current: Cell::new(0),
            send: &ignore,
        }
    }

    fn report(&self, message: &str) {
        let Some(token) = &self.token else {
            return;
        };
        let progress = self.current.get() + 1;
        self.current.set(progress);
        (self.send)(json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": {
                "progressToken": token,
                "progress": progress,
                "message": message
            }
        }));
    }
}

#[derive(Debug)]
struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn method_not_found(method: &str) -> Self {
        Self::new(-32601, format!("未知方法: {method}"))
    }

    fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(-32602, message)
    }
}

/// CLI 入口：`phadmin-cli mcp`。
pub fn run() -> Result<(), String> {
    let state = crate::cli::open_cli_write_state()?;
    let data_dir = crate::cli::app_data_dir()?;
    serve(
        &state,
        &data_dir,
        std::io::stdin().lock(),
        std::io::stdout().lock(),
    )
}

fn serve<R: BufRead, W: Write>(
    state: &AppState,
    data_dir: &Path,
    input: R,
    output: W,
) -> Result<(), String> {
    serve_with_limit(state, data_dir, input, output, write_limit())
}

fn serve_with_limit<R: BufRead, W: Write>(
    state: &AppState,
    data_dir: &Path,
    input: R,
    output: W,
    limit: u32,
) -> Result<(), String> {
    let output = RefCell::new(output);
    let mut writes = 0u32;
    for line in input.lines() {
        let line = line.map_err(|error| format!("读取 MCP 输入失败: {error}"))?;
        if line.trim().is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(error) => {
                write_message(
                    &mut *output.borrow_mut(),
                    &json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": {"code": -32700, "message": format!("JSON 解析失败: {error}")}
                    }),
                )?;
                continue;
            }
        };
        let id = request.get("id").cloned();
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let params = request.get("params").cloned().unwrap_or(Value::Null);
        let progress_token = params
            .get("_meta")
            .and_then(|meta| meta.get("progressToken"))
            .cloned();
        let send = |message: Value| {
            if let Ok(mut output) = output.try_borrow_mut() {
                let _ = write_message(&mut *output, &message);
            }
        };
        let progress = Progress {
            token: progress_token,
            current: Cell::new(0),
            send: &send,
        };
        let mut blocked: Option<Value> = None;
        if method == "tools/call"
            && params.get("name").and_then(Value::as_str) == Some("apply_plan")
        {
            if limit > 0 && writes >= limit {
                blocked = Some(json!({
                    "content": [{
                        "type": "text",
                        "text": format!(
                            "本次 MCP 会话的写操作已达上限（{limit} 次）；请结束会话后重试，或用 PHADMIN_MCP_MAX_WRITES 调整"
                        )
                    }],
                    "isError": true
                }));
            } else {
                writes += 1;
            }
        }
        let outcome = match blocked {
            Some(result) => Ok(result),
            None => handle(state, data_dir, &method, &params, &progress),
        };
        drop(progress);

        // 通知（没有 id）不应答。
        let Some(id) = id else {
            continue;
        };
        let response = match outcome {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": error.code, "message": error.message}
            }),
        };
        write_message(&mut *output.borrow_mut(), &response)?;
    }
    Ok(())
}

fn write_message<W: Write>(output: &mut W, message: &Value) -> Result<(), String> {
    let text = serde_json::to_string(message).map_err(|error| format!("编码失败: {error}"))?;
    writeln!(output, "{text}").map_err(|error| format!("写入 MCP 输出失败: {error}"))?;
    output
        .flush()
        .map_err(|error| format!("刷新 MCP 输出失败: {error}"))
}

fn handle(
    state: &AppState,
    data_dir: &Path,
    method: &str,
    params: &Value,
    progress: &Progress,
) -> Result<Value, RpcError> {
    match method {
        "initialize" => Ok(json!({
            "protocolVersion": params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL_VERSION),
            "capabilities": {"tools": {}, "resources": {}},
            "serverInfo": {"name": "phadmin-cli", "version": env!("CARGO_PKG_VERSION")},
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tool_definitions()})),
        "tools/call" => call_tool(state, data_dir, params, progress),
        "resources/list" => Ok(json!({"resources": resource_definitions()})),
        "resources/read" => read_resource(state, params),
        "notifications/initialized" | "notifications/cancelled" => Ok(Value::Null),
        other => Err(RpcError::method_not_found(other)),
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "projects",
            "description": "列出项目、服务器、状态、远程路径与部署 ID。",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false},
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "diagnose",
            "description": "采集项目诊断：HTTP、容器、应用/PHP/Nginx 日志与本地规则。",
            "inputSchema": {
                "type": "object",
                "properties": {"project": {"type": "string", "description": "项目名或部署 ID"}},
                "required": ["project"],
                "additionalProperties": false
            },
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "migration_status",
            "description": "读取各模块迁移版本与待执行版本（只读）。",
            "inputSchema": {
                "type": "object",
                "properties": {"project": {"type": "string"}},
                "required": ["project"],
                "additionalProperties": false
            },
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "migration_plan",
            "description": "列出待执行迁移文件与高风险写法（只读）。",
            "inputSchema": {
                "type": "object",
                "properties": {"project": {"type": "string"}},
                "required": ["project"],
                "additionalProperties": false
            },
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "config_status",
            "description": "对比本地生成配置与线上同名文件（只读）。",
            "inputSchema": {
                "type": "object",
                "properties": {"project": {"type": "string"}},
                "required": ["project"],
                "additionalProperties": false
            },
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "release_list",
            "description": "列出项目的发布记录。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": {"type": "string"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200}
                },
                "required": ["project"],
                "additionalProperties": false
            },
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "plan_create",
            "description": "创建 AI 计划；只写本地 SQLite。若部署策略开启 autoApproveAi，会同时返回一次性 approvalToken；执行前必须先向用户说明意图并确认。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": {"type": "string"},
                    "kind": {"type": "string", "description": "db.backup / db.migrate / db.restore / db.seed / db.push / sync / deploy / config / release.rollback"},
                    "payload": {"type": "object"},
                    "risk": {"type": "string", "enum": ["low", "medium", "high"]}
                },
                "required": ["project", "kind"],
                "additionalProperties": false
            }
        },
        {
            "name": "plan_create_sequence",
            "description": "在一个事务里创建整串 AI 计划（任一失败全部回滚）；只写本地 SQLite，执行仍需审批。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": {"type": "string"},
                    "items": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "kind": {"type": "string"},
                                "payload": {"type": "object"},
                                "risk": {"type": "string", "enum": ["low", "medium", "high"]}
                            },
                            "required": ["kind"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["project", "items"],
                "additionalProperties": false
            }
        },
        {
            "name": "plan_list",
            "description": "列出计划，可按状态过滤。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": {"type": "string"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200}
                },
                "additionalProperties": false
            },
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "plan_show",
            "description": "读取单个计划。",
            "inputSchema": {
                "type": "object",
                "properties": {"planId": {"type": "string"}},
                "required": ["planId"],
                "additionalProperties": false
            },
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "apply_plan",
            "description": "执行已批准的计划；必须带一次性 token。调用前先向用户说明本次操作意图并确认。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "planId": {"type": "string"},
                    "approval": {"type": "string", "description": "一次性审批 token"}
                },
                "required": ["planId", "approval"],
                "additionalProperties": false
            },
            "annotations": {"destructiveHint": true}
        }
    ])
}

fn resource_definitions() -> Value {
    json!([
        {
            "uri": "phadmin://projects",
            "name": "项目与部署",
            "description": "项目、服务器、状态、远程路径、部署 ID",
            "mimeType": "application/json"
        },
        {
            "uri": "phadmin://plans/pending",
            "name": "待审批计划",
            "description": "pending 状态的 AI 计划",
            "mimeType": "application/json"
        }
    ])
}

fn call_tool(
    state: &AppState,
    data_dir: &Path,
    params: &Value,
    progress: &Progress,
) -> Result<Value, RpcError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("缺少工具名"))?;
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    match run_tool(state, data_dir, name, &arguments, progress) {
        Ok(text) => Ok(json!({
            "content": [{"type": "text", "text": text}],
            "isError": false
        })),
        Err(message) => Ok(json!({
            "content": [{"type": "text", "text": message}],
            "isError": true
        })),
    }
}

fn pretty(value: &Value) -> Result<String, String> {
    serde_json::to_string_pretty(value).map_err(|error| format!("输出失败: {error}"))
}

fn string_arg(arguments: &Value, name: &str) -> Result<String, String> {
    arguments
        .get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("缺少参数 {name}"))
}

fn resolve_deployment(connection: &rusqlite::Connection, project: &str) -> Result<String, String> {
    crate::db::resolve_project_deployment(connection, project)?
        .ok_or_else(|| format!("项目不存在: {project}"))
}

fn run_tool(
    state: &AppState,
    data_dir: &Path,
    name: &str,
    arguments: &Value,
    progress: &Progress,
) -> Result<String, String> {
    match name {
        "projects" => {
            let connection = state
                .db
                .lock()
                .map_err(|error| format!("数据库连接被占用: {error}"))?;
            let rows = crate::db::list_project_deployments(&connection)?;
            let items = rows
                .iter()
                .map(|row| {
                    json!({
                        "project": row.project_name,
                        "deploymentId": row.deployment_id,
                        "server": row.server_name,
                        "status": row.status,
                        "remotePath": row.remote_path,
                    })
                })
                .collect::<Vec<_>>();
            pretty(&json!(items))
        }
        "diagnose" => {
            let project = string_arg(arguments, "project")?;
            progress.report("采集诊断（HTTP / 容器 / 日志）");
            let connection = state
                .db
                .lock()
                .map_err(|error| format!("数据库连接被占用: {error}"))?;
            let deployment_id = resolve_deployment(&connection, &project)?;
            let report = crate::diagnostics::collect_for_connection(&connection, &deployment_id)?;
            let value =
                serde_json::to_value(&report).map_err(|error| format!("编码失败: {error}"))?;
            pretty(&value)
        }
        "migration_status" => {
            let project = string_arg(arguments, "project")?;
            progress.report("读取迁移状态");
            let deployment_id = {
                let connection = state
                    .db
                    .lock()
                    .map_err(|error| format!("数据库连接被占用: {error}"))?;
                resolve_deployment(&connection, &project)?
            };
            let status = crate::services::database::migration_status(state, &deployment_id)?;
            pretty(&serde_json::to_value(status).map_err(|error| format!("编码失败: {error}"))?)
        }
        "migration_plan" => {
            let project = string_arg(arguments, "project")?;
            progress.report("扫描迁移文件与风险");
            let deployment_id = {
                let connection = state
                    .db
                    .lock()
                    .map_err(|error| format!("数据库连接被占用: {error}"))?;
                resolve_deployment(&connection, &project)?
            };
            let plan = crate::services::database::migration_plan(state, &deployment_id)?;
            pretty(&serde_json::to_value(plan).map_err(|error| format!("编码失败: {error}"))?)
        }
        "config_status" => {
            let project = string_arg(arguments, "project")?;
            progress.report("对比本地生成配置与线上文件");
            let deployment_id = {
                let connection = state
                    .db
                    .lock()
                    .map_err(|error| format!("数据库连接被占用: {error}"))?;
                resolve_deployment(&connection, &project)?
            };
            let statuses =
                crate::services::config::remote_config_status(state, data_dir, &deployment_id)?;
            pretty(&serde_json::to_value(statuses).map_err(|error| format!("编码失败: {error}"))?)
        }
        "release_list" => {
            let project = string_arg(arguments, "project")?;
            let limit = arguments.get("limit").and_then(Value::as_i64).unwrap_or(20);
            let connection = state
                .db
                .lock()
                .map_err(|error| format!("数据库连接被占用: {error}"))?;
            let deployment_id = resolve_deployment(&connection, &project)?;
            let releases = crate::release::list(&connection, &deployment_id, limit)?;
            pretty(&serde_json::to_value(releases).map_err(|error| format!("编码失败: {error}"))?)
        }
        "plan_create" => {
            let project = string_arg(arguments, "project")?;
            let kind = string_arg(arguments, "kind")?;
            let payload = arguments
                .get("payload")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if !payload.is_object() {
                return Err("payload 必须是 JSON 对象".to_string());
            }
            let risk = arguments
                .get("risk")
                .and_then(Value::as_str)
                .unwrap_or("low")
                .to_string();
            let connection = state
                .db
                .lock()
                .map_err(|error| format!("数据库连接被占用: {error}"))?;
            let deployment_id = resolve_deployment(&connection, &project)?;
            progress.report("创建计划");
            let plan = crate::plan::create(
                &connection,
                crate::plan::PlanInput {
                    deployment_id: &deployment_id,
                    kind: &kind,
                    payload,
                    risk: &risk,
                    created_by: "mcp",
                    ttl_seconds: crate::plan::PLAN_TTL_SECONDS,
                },
            )?;
            let token = crate::plan::auto_approve(&connection, &plan, "mcp")?;
            if token.is_some() {
                progress.report("自动批准并生成一次性 token");
            }
            let value = match token {
                Some(token) => json!({
                    "plan": plan,
                    "autoApproved": true,
                    "approvalToken": token,
                    "notice": "先向用户说明本次操作意图并确认，再调用 apply_plan。",
                }),
                None => json!({
                    "plan": plan,
                    "autoApproved": false,
                    "notice": "请在桌面端 AI 操作中心批准，再用审批生成的 token 调用 apply_plan。",
                }),
            };
            pretty(&value)
        }
        "plan_create_sequence" => {
            let project = string_arg(arguments, "project")?;
            let items = arguments
                .get("items")
                .and_then(Value::as_array)
                .ok_or_else(|| "缺少 items 数组".to_string())?;
            let mut drafts = Vec::new();
            for item in items {
                let kind = item
                    .get("kind")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "每个步骤需要 kind".to_string())?;
                drafts.push(crate::plan::PlanDraft {
                    kind: kind.to_string(),
                    payload: item.get("payload").cloned().unwrap_or_else(|| json!({})),
                    risk: item
                        .get("risk")
                        .and_then(Value::as_str)
                        .unwrap_or("low")
                        .to_string(),
                });
            }
            let connection = state
                .db
                .lock()
                .map_err(|error| format!("数据库连接被占用: {error}"))?;
            let deployment_id = resolve_deployment(&connection, &project)?;
            let plans = crate::plan::create_sequence(&connection, &deployment_id, "mcp", drafts)?;
            pretty(&serde_json::to_value(plans).map_err(|error| format!("编码失败: {error}"))?)
        }
        "plan_list" => {
            let status = arguments.get("status").and_then(Value::as_str);
            let limit = arguments.get("limit").and_then(Value::as_i64).unwrap_or(20);
            let connection = state
                .db
                .lock()
                .map_err(|error| format!("数据库连接被占用: {error}"))?;
            let plans = crate::plan::list(&connection, status, limit)?;
            pretty(&serde_json::to_value(plans).map_err(|error| format!("编码失败: {error}"))?)
        }
        "plan_show" => {
            let plan_id = string_arg(arguments, "planId")?;
            let connection = state
                .db
                .lock()
                .map_err(|error| format!("数据库连接被占用: {error}"))?;
            let plan = crate::plan::get(&connection, &plan_id)?;
            pretty(&serde_json::to_value(plan).map_err(|error| format!("编码失败: {error}"))?)
        }
        "apply_plan" => {
            let plan_id = string_arg(arguments, "planId")?;
            let approval = string_arg(arguments, "approval")?;
            let result = crate::plan::apply_with_progress(
                state,
                data_dir,
                &plan_id,
                &approval,
                &|message| progress.report(message),
            )?;
            pretty(&serde_json::to_value(result).map_err(|error| format!("编码失败: {error}"))?)
        }
        other => Err(format!("未知工具: {other}")),
    }
}

fn read_resource(state: &AppState, params: &Value) -> Result<Value, RpcError> {
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("缺少 uri"))?;
    let text = match uri {
        "phadmin://projects" => {
            let connection = state
                .db
                .lock()
                .map_err(|error| RpcError::new(-32000, format!("数据库连接被占用: {error}")))?;
            let rows = crate::db::list_project_deployments(&connection)
                .map_err(|error| RpcError::new(-32000, error))?;
            let items = rows
                .iter()
                .map(|row| {
                    json!({
                        "project": row.project_name,
                        "deploymentId": row.deployment_id,
                        "server": row.server_name,
                        "status": row.status,
                        "remotePath": row.remote_path,
                    })
                })
                .collect::<Vec<_>>();
            pretty(&json!(items)).map_err(|error| RpcError::new(-32000, error))?
        }
        "phadmin://plans/pending" => {
            let connection = state
                .db
                .lock()
                .map_err(|error| RpcError::new(-32000, format!("数据库连接被占用: {error}")))?;
            let plans = crate::plan::list(&connection, Some("pending"), 50)
                .map_err(|error| RpcError::new(-32000, error))?;
            let value = serde_json::to_value(plans)
                .map_err(|error| RpcError::new(-32000, format!("编码失败: {error}")))?;
            pretty(&value).map_err(|error| RpcError::new(-32000, error))?
        }
        other => return Err(RpcError::new(-32002, format!("未知资源: {other}"))),
    };
    Ok(json!({
        "contents": [{"uri": uri, "mimeType": "application/json", "text": text}]
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    use crate::secrets::MemoryStore;

    use super::*;

    fn test_state() -> AppState {
        let connection = rusqlite::Connection::open_in_memory().expect("memory db");
        crate::db::migrate(&connection).expect("migrate");
        connection
            .execute_batch(
                "INSERT INTO servers (id, name, host, environment, status, latency, kind, port, username)
                    VALUES ('s1', 's1', '', 'test', 'running', '0', 'filesystem', 0, '');
                 INSERT INTO projects (id, name, title) VALUES ('p1', 'demo', 'demo');
                 INSERT INTO deployments (id, server_id, project_id, remote_path)
                    VALUES ('deploy-1', 's1', 'p1', 'C:/tmp/deploy-1');",
            )
            .expect("fixture");
        AppState {
            db: Mutex::new(connection),
            runs: Mutex::new(HashMap::new()),
            canceled: Mutex::new(HashSet::new()),
            syncs: Mutex::new(HashSet::new()),
            secrets: Arc::new(MemoryStore::default()),
            tunnels: Mutex::new(HashMap::new()),
        }
    }

    fn call(state: &AppState, method: &str, params: Value) -> Result<Value, RpcError> {
        handle(
            state,
            Path::new("C:/tmp/phadmin-data"),
            method,
            &params,
            &Progress::disabled(),
        )
    }

    #[test]
    fn initialize_reports_capabilities() {
        let state = test_state();
        let result = call(
            &state,
            "initialize",
            json!({"protocolVersion": "2025-03-26"}),
        )
        .expect("initialize");
        assert_eq!(result["protocolVersion"], "2025-03-26");
        assert!(result["capabilities"]["tools"].is_object());
        assert!(result["capabilities"]["resources"].is_object());
    }

    #[test]
    fn lists_tools_with_annotations() {
        let state = test_state();
        let result = call(&state, "tools/list", json!({})).expect("tools");
        let tools = result["tools"].as_array().expect("tools array");
        let projects = tools
            .iter()
            .find(|tool| tool["name"] == "projects")
            .expect("projects tool");
        assert_eq!(projects["annotations"]["readOnlyHint"], true);
        let apply = tools
            .iter()
            .find(|tool| tool["name"] == "apply_plan")
            .expect("apply tool");
        assert_eq!(apply["annotations"]["destructiveHint"], true);
    }

    #[test]
    fn calls_projects_and_creates_plans() {
        let state = test_state();
        let result = call(
            &state,
            "tools/call",
            json!({"name": "projects", "arguments": {}}),
        )
        .expect("projects");
        assert_eq!(result["isError"], false);
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("demo")
        );

        let created = call(
            &state,
            "tools/call",
            json!({
                "name": "plan_create",
                "arguments": {"project": "demo", "kind": "db.backup", "risk": "low"}
            }),
        )
        .expect("plan create");
        assert_eq!(created["isError"], false);
        let text = created["content"][0]["text"].as_str().expect("text");
        assert!(text.contains("\"kind\": \"db.backup\""));

        let listed = call(
            &state,
            "tools/call",
            json!({"name": "plan_list", "arguments": {"status": "pending"}}),
        )
        .expect("plan list");
        assert!(
            listed["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("db.backup")
        );
    }

    #[test]
    fn plan_create_returns_a_token_when_policy_allows() {
        let state = test_state();
        {
            let connection = state.db.lock().expect("db");
            crate::services::policy::save(
                &connection,
                "deploy-1",
                &crate::services::policy::DeployPolicy {
                    auto_approve_ai: true,
                    ..Default::default()
                },
            )
            .expect("policy");
        }
        let result = call(
            &state,
            "tools/call",
            json!({
                "name": "plan_create",
                "arguments": {"project": "demo", "kind": "db.backup"}
            }),
        )
        .expect("call");
        let text = result["content"][0]["text"].as_str().expect("text");
        assert!(text.contains("\"autoApproved\": true"));
        assert!(text.contains("\"approvalToken\""));
    }

    #[test]
    fn creates_plan_sequences_atomically() {
        let state = test_state();
        let result = call(
            &state,
            "tools/call",
            json!({
                "name": "plan_create_sequence",
                "arguments": {
                    "project": "demo",
                    "items": [{"kind": "db.backup"}, {"kind": "config", "risk": "medium"}]
                }
            }),
        )
        .expect("call");
        assert_eq!(result["isError"], false);
        let text = result["content"][0]["text"].as_str().expect("text");
        assert!(text.contains("db.backup"));
        assert!(text.contains("config"));

        let count = |state: &AppState| {
            let connection = state.db.lock().expect("db");
            crate::plan::list(&connection, None, 100)
                .expect("list")
                .len()
        };
        let before = count(&state);
        let result = call(
            &state,
            "tools/call",
            json!({
                "name": "plan_create_sequence",
                "arguments": {
                    "project": "demo",
                    "items": [{"kind": "db.backup"}, {"kind": ""}]
                }
            }),
        )
        .expect("call");
        assert_eq!(result["isError"], true);
        assert_eq!(count(&state), before, "失败的序列不能留下半套计划");
    }

    #[test]
    fn tool_errors_are_returned_as_content() {
        let state = test_state();
        let result = call(
            &state,
            "tools/call",
            json!({"name": "plan_show", "arguments": {"planId": "missing"}}),
        )
        .expect("tool call");
        assert_eq!(result["isError"], true);
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("计划不存在")
        );
    }

    #[test]
    fn reads_resources_and_rejects_unknown() {
        let state = test_state();
        let result = call(
            &state,
            "resources/read",
            json!({"uri": "phadmin://projects"}),
        )
        .expect("resource");
        assert_eq!(result["contents"][0]["mimeType"], "application/json");
        assert!(
            result["contents"][0]["text"]
                .as_str()
                .unwrap()
                .contains("demo")
        );
        let error = call(&state, "resources/read", json!({"uri": "phadmin://nope"}))
            .expect_err("unknown resource");
        assert_eq!(error.code, -32002);
    }

    #[test]
    fn emits_progress_notifications_for_tool_calls() {
        let state = test_state();
        let input = Cursor::new(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"plan_create\",\"arguments\":{\"project\":\"demo\",\"kind\":\"db.backup\"},\"_meta\":{\"progressToken\":\"p-1\"}}}\n",
        );
        let mut output = Vec::new();
        serve(&state, Path::new("C:/tmp/phadmin-data"), input, &mut output).expect("serve");
        let text = String::from_utf8(output).expect("utf8");
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.iter().any(|line| {
            line.contains("\"method\":\"notifications/progress\"")
                && line.contains("\"progressToken\":\"p-1\"")
        }));
        assert!(lines.last().expect("response").contains("\"id\":1"));
    }

    #[test]
    fn limits_write_tool_calls_per_session() {
        let state = test_state();
        let input = Cursor::new(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"apply_plan\",\"arguments\":{\"planId\":\"missing\",\"approval\":\"token\"}}}\n\
             {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"apply_plan\",\"arguments\":{\"planId\":\"missing\",\"approval\":\"token\"}}}\n",
        );
        let mut output = Vec::new();
        serve_with_limit(
            &state,
            Path::new("C:/tmp/phadmin-data"),
            input,
            &mut output,
            1,
        )
        .expect("serve");
        let text = String::from_utf8(output).expect("utf8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("计划不存在"));
        assert!(lines[1].contains("上限"));
    }

    #[test]
    fn serves_lines_and_skips_notifications() {
        let state = test_state();
        let input = Cursor::new(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\
             {\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n\
             {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"nope\"}\n",
        );
        let mut output = Vec::new();
        serve(&state, Path::new("C:/tmp/phadmin-data"), input, &mut output).expect("serve");
        let text = String::from_utf8(output).expect("utf8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("\"id\":1"));
        assert!(lines[1].contains("-32601"));
    }

    #[test]
    fn unknown_method_is_an_error() {
        let state = test_state();
        let error = call(&state, "nope", json!({})).expect_err("unknown");
        assert_eq!(error.code, -32601);
    }
}
