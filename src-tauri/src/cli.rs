use std::env;
use std::fs;
use std::path::PathBuf;

use chrono::{DateTime, Local};

use crate::db;
use crate::diagnostics::{self, DiagnosticReport};
use crate::{AppState, plan, services};

const HELP: &str = r#"PhAdmin Desktop 诊断命令行

用法:
  phadmin-cli projects
  phadmin-cli schema
  phadmin-cli db backups <项目>
  phadmin-cli db backup <项目>
  phadmin-cli db status <项目>
  phadmin-cli db plan <项目>
  phadmin-cli db migrate-plan <项目> [--module 名称] [--risk low|medium|high]
  phadmin-cli db pull <项目> [--tables a,b] [--limit N]
  phadmin-cli db push-plan <项目> --file 相对路径 --tables a,b [--risk high]
  phadmin-cli db local <项目>
  phadmin-cli db local-set <项目> --database 库名 [--host H] [--port P] [--user U] [--password P]
  phadmin-cli db import <项目> --file 相对路径 --tables a,b
  phadmin-cli db local-dump <项目> --tables a,b --mode seed|patch --output 相对路径
  phadmin-cli db prune-backups <项目> --keep N
  phadmin-cli plan create <项目> <类型> [--payload JSON] [--risk low|medium|high] [--auto-approve]
  phadmin-cli plan create-sequence <项目> --items JSON
  phadmin-cli plan list [--status 状态] [--limit N]
  phadmin-cli plan show <plan_id>
  phadmin-cli apply <plan_id> --approval <token>
  phadmin-cli config generate <项目>
  phadmin-cli config status <项目>
  phadmin-cli policy show <项目>
  phadmin-cli policy set <项目> [--rollback-config true|false] [--auto-approve-ai true|false] [--allow-ai-apply true|false] [--frozen true|false] [--maintenance-window HH:MM-HH:MM]
  phadmin-cli notify show
  phadmin-cli notify set --webhook <url>
  phadmin-cli notify clear
  phadmin-cli notify test
  phadmin-cli release list <项目> [--limit N]
  phadmin-cli release show <release_id>
  phadmin-cli release diff <release_id> [--against <release_id>]
  phadmin-cli release promote-plan <来源项目> <release_id|latest> --to <目标项目>
  phadmin-cli audit list [--deployment 项目] [--plan plan_id] [--limit N]
  phadmin-cli audit export [--format json|markdown] [--output 文件]
  phadmin-cli diagnose <项目或部署ID> [--format markdown|json] [--output 文件]
  phadmin-cli error <项目或部署ID>     diagnose 的别名
  phadmin-cli logs <项目> [--source app|php|nginx|nginx-error]
  phadmin-cli containers <项目>
  phadmin-cli export <项目> [--output 文件]
  phadmin-cli mcp

说明:
  - 默认只读；plan create / apply / db backup 会写本地 SQLite 或本地备份文件
  - apply 必须带 GUI 审批后得到的一次性 token
  - config generate 只写本地生成目录；config status 对比线上文件，不修改
  - config 计划的 payload 可写 {"backup":false} 关闭上传前备份
  - policy set 只改本地 SQLite；部署失败默认回滚本次配置
  - autoApproveAi 仅供测试/虚拟机：开启后 plan create --auto-approve 可拿到一次性 token
  - notify 的 webhook URL 存系统凭据管理器；计划结束时会 POST 事件
  - db status / db plan 只读：迁移版本、待执行文件与高风险写法提示
  - db pull 只读导出到本地并按列名脱敏；db push-plan 只创建计划，执行需要审批
  - db import 把 pull 的 SQL 导入本机 MySQL（只写本地，不需要审批）
  - 日志在输出前会脱敏 password/token/secret 等字段
  - 规则只分析最近 120 分钟日志
  - 可用 PHADMIN_DB 环境变量指定数据库路径
  - mcp 以 stdio 启动 MCP server，供 Claude Code / Codex / Cursor 接入
"#;

pub(crate) fn app_data_dir() -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    {
        let base = env::var_os("APPDATA").ok_or_else(|| "未找到 APPDATA 环境变量".to_string())?;
        return Ok(PathBuf::from(base).join("cn.gu19.phadmin.desktop"));
    }
    #[cfg(target_os = "macos")]
    {
        let home = env::var_os("HOME").ok_or_else(|| "未找到 HOME 环境变量".to_string())?;
        return Ok(PathBuf::from(home).join("Library/Application Support/cn.gu19.phadmin.desktop"));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let base = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("HOME")
                    .map(PathBuf::from)
                    .map(|home| home.join(".local/share"))
            })
            .ok_or_else(|| "未找到 XDG_DATA_HOME/HOME 环境变量".to_string())?;
        return Ok(base.join("cn.gu19.phadmin.desktop"));
    }
    #[allow(unreachable_code)]
    Err("当前平台不支持命令行诊断".to_string())
}

fn database_path() -> Result<PathBuf, String> {
    if let Some(path) = env::var_os("PHADMIN_DB") {
        return Ok(PathBuf::from(path));
    }
    Ok(app_data_dir()?.join("phadmin.db"))
}

fn timestamp(value: i64) -> String {
    DateTime::from_timestamp(value, 0)
        .map(|time| {
            time.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| value.to_string())
}

fn project_list() -> Result<String, String> {
    let path = database_path()?;
    if !path.is_file() {
        return Err(format!(
            "数据库不存在: {}\n请先启动一次 PhAdmin Desktop",
            path.display()
        ));
    }
    let connection =
        db::open_read_only(&path).map_err(|error| format!("打开数据库失败: {error}"))?;
    let rows = db::list_project_deployments(&connection)?;
    let mut output = String::from("项目\t服务器\t状态\t远程路径\t部署 ID\n");
    for row in rows {
        output.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\n",
            row.project_name, row.server_name, row.status, row.remote_path, row.deployment_id
        ));
    }
    Ok(output)
}

fn schema_info() -> Result<String, String> {
    let path = database_path()?;
    if !path.is_file() {
        return Err(format!(
            "数据库不存在: {}\n请先启动一次 PhAdmin Desktop",
            path.display()
        ));
    }
    let connection =
        db::open_read_only(&path).map_err(|error| format!("打开数据库失败: {error}"))?;
    match db::schema_version(&connection) {
        Ok(version) => Ok(format!(
            "数据库 schema 版本: {version}\nCLI 期望版本: {}\n状态: {}",
            db::SCHEMA_VERSION,
            if version == db::SCHEMA_VERSION {
                "一致"
            } else {
                "不一致，请先启动桌面端完成升级"
            }
        )),
        Err(_) => Ok(format!(
            "数据库 schema 版本: 未知（旧库）\nCLI 期望版本: {}\n状态: 请先启动桌面端完成升级",
            db::SCHEMA_VERSION
        )),
    }
}

fn open_cli_read_connection() -> Result<rusqlite::Connection, String> {
    let path = database_path()?;
    if !path.is_file() {
        return Err(format!(
            "数据库不存在: {}\n请先启动一次 PhAdmin Desktop",
            path.display()
        ));
    }
    db::open_read_only(&path).map_err(|error| format!("打开数据库失败: {error}"))
}

fn open_cli_state() -> Result<AppState, String> {
    let connection = open_cli_read_connection()?;
    let version = db::schema_version(&connection)?;
    if version != db::SCHEMA_VERSION {
        return Err(format!(
            "数据库 schema 版本不一致（数据库 {version}，CLI {}），请先启动桌面端完成升级",
            db::SCHEMA_VERSION
        ));
    }
    Ok(AppState::new(connection))
}

pub(crate) fn open_cli_write_state() -> Result<AppState, String> {
    let path = database_path()?;
    if !path.is_file() {
        return Err(format!(
            "数据库不存在: {}\n请先启动一次 PhAdmin Desktop",
            path.display()
        ));
    }
    let connection = db::open_rw(&path).map_err(|error| format!("打开数据库失败: {error}"))?;
    let version = db::schema_version(&connection)?;
    if version != db::SCHEMA_VERSION {
        return Err(format!(
            "数据库 schema 版本不一致（数据库 {version}，CLI {}），请先启动桌面端完成升级",
            db::SCHEMA_VERSION
        ));
    }
    Ok(AppState::new(connection))
}

fn run_db(args: &[String]) -> Result<(), String> {
    let usage = "用法: phadmin-cli db backups|backup|status|plan|migrate-plan|pull|push-plan|local|local-set|import|local-dump|prune-backups <项目>";
    let action = args
        .first()
        .map(String::as_str)
        .ok_or_else(|| usage.to_string())?;
    let target = args
        .get(1)
        .map(String::as_str)
        .ok_or_else(|| usage.to_string())?;
    let deployment_id = {
        let connection = open_cli_read_connection()?;
        resolve_project(&connection, target)?
    };
    let data_dir = app_data_dir()?;
    match action {
        "backups" => {
            let entries = services::database::list_backups(&data_dir, &deployment_id)?;
            if entries.is_empty() {
                println!("暂无备份");
            }
            for entry in entries {
                println!("{}\t{}\t{}", entry.name, entry.bytes, entry.path);
            }
            Ok(())
        }
        "backup" => {
            let state = open_cli_state()?;
            let result = services::database::backup(&state, &data_dir, &deployment_id)?;
            println!("{}\t{}", result.path, result.bytes);
            Ok(())
        }
        "status" => {
            let state = open_cli_state()?;
            let status = services::database::migration_status(&state, &deployment_id)?;
            println!(
                "部署\t{}\n目标\t{}\nscope\t当前版本\t可用版本\t待执行",
                status.deployment_id, status.target
            );
            for scope in &status.scopes {
                println!(
                    "{}\t{}\t{}\t{}",
                    scope.scope,
                    if scope.current.is_empty() {
                        "-"
                    } else {
                        &scope.current
                    },
                    if scope.available.is_empty() {
                        "-".to_string()
                    } else {
                        scope.available.join(",")
                    },
                    if scope.pending.is_empty() {
                        "-".to_string()
                    } else {
                        scope.pending.join(",")
                    }
                );
            }
            println!("待执行版本合计: {}", status.pending_total);
            Ok(())
        }
        "plan" => {
            let state = open_cli_state()?;
            let plan = services::database::migration_plan(&state, &deployment_id)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&plan)
                    .map_err(|error| format!("输出失败: {error}"))?
            );
            Ok(())
        }
        "migrate-plan" => {
            let mut module: Option<String> = None;
            let mut risk: Option<String> = None;
            let mut index = 2;
            while index < args.len() {
                match args[index].as_str() {
                    "--module" | "--m" => {
                        index += 1;
                        module = Some(args.get(index).ok_or("--module 需要名称")?.clone());
                    }
                    "--risk" => {
                        index += 1;
                        let value = args.get(index).ok_or("--risk 需要值")?.clone();
                        if !["low", "medium", "high"].contains(&value.as_str()) {
                            return Err(format!("--risk 只能是 low/medium/high: {value}"));
                        }
                        risk = Some(value);
                    }
                    other => return Err(format!("未知参数: {other}\n{usage}")),
                }
                index += 1;
            }

            let state = open_cli_write_state()?;
            let migration = services::database::migration_plan(&state, &deployment_id)?;
            let selected: Vec<&services::database::MigrationVersionPlan> = migration
                .versions
                .iter()
                .filter(|version| {
                    module.as_deref().is_none_or(|name| {
                        version.scope == format!("module:{name}")
                            || version.scope == format!("project:{name}")
                    })
                })
                .collect();
            if selected.is_empty() {
                return Err(match module {
                    Some(module) => format!("模块 {module} 没有待执行的迁移版本"),
                    None => "没有待执行的迁移版本".to_string(),
                });
            }

            let mut modules: Vec<String> = selected
                .iter()
                .map(|version| {
                    version
                        .scope
                        .split_once(':')
                        .map(|(_, name)| name.to_string())
                        .unwrap_or_else(|| version.scope.clone())
                })
                .collect();
            modules.sort();
            modules.dedup();
            let versions: Vec<String> = selected
                .iter()
                .map(|version| format!("{}@{}", version.scope, version.version))
                .collect();
            let risks = selected
                .iter()
                .flat_map(|version| version.risks.iter())
                .collect::<Vec<_>>();
            let high = risks.iter().filter(|risk| risk.level == "high").count();
            let medium = risks.iter().filter(|risk| risk.level == "medium").count();
            let risk = risk.unwrap_or_else(|| {
                if high > 0 {
                    "high".to_string()
                } else {
                    "medium".to_string()
                }
            });

            let created = {
                let connection = state
                    .db
                    .lock()
                    .map_err(|error| format!("数据库连接被占用: {error}"))?;
                plan::create(
                    &connection,
                    plan::PlanInput {
                        deployment_id: &deployment_id,
                        kind: "db.migrate",
                        payload: serde_json::json!({
                            "modules": modules,
                            "versions": versions,
                            "riskSummary": {"high": high, "medium": medium},
                        }),
                        risk: &risk,
                        created_by: "cli",
                        ttl_seconds: plan::PLAN_TTL_SECONDS,
                    },
                )?
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&created)
                    .map_err(|error| format!("输出失败: {error}"))?
            );
            Ok(())
        }
        "pull" => {
            let mut tables: Vec<String> = Vec::new();
            let mut limit: u64 = 100;
            let mut index = 2;
            while index < args.len() {
                match args[index].as_str() {
                    "--tables" => {
                        index += 1;
                        tables = args
                            .get(index)
                            .ok_or("--tables 需要逗号分隔的表名")?
                            .split(',')
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .map(str::to_string)
                            .collect();
                    }
                    "--limit" => {
                        index += 1;
                        limit = args
                            .get(index)
                            .ok_or("--limit 需要数字")?
                            .parse()
                            .map_err(|_| "--limit 必须是数字".to_string())?;
                    }
                    other => return Err(format!("未知参数: {other}\n{usage}")),
                }
                index += 1;
            }
            let state = open_cli_state()?;
            let manifest =
                services::database::pull(&state, &data_dir, &deployment_id, &tables, limit)?;
            println!("拉取目录: {}", manifest.directory);
            println!(
                "数据库: {}\t表: {}\t行数上限: {}",
                manifest.database,
                manifest.tables.len(),
                manifest.limit
            );
            for table in &manifest.tables {
                println!(
                    "{}\t{} 行\t{} 字节\t{}",
                    table.table, table.rows, table.bytes, table.sha256
                );
            }
            if !manifest.masked_columns.is_empty() {
                println!("已脱敏列: {}", manifest.masked_columns.join(", "));
            }
            Ok(())
        }
        "push-plan" => {
            let mut file: Option<String> = None;
            let mut tables: Vec<String> = Vec::new();
            let mut risk: Option<String> = None;
            let mut index = 2;
            while index < args.len() {
                match args[index].as_str() {
                    "--file" => {
                        index += 1;
                        file = Some(args.get(index).ok_or("--file 需要相对路径")?.clone());
                    }
                    "--tables" => {
                        index += 1;
                        tables = args
                            .get(index)
                            .ok_or("--tables 需要逗号分隔的表名")?
                            .split(',')
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .map(str::to_string)
                            .collect();
                    }
                    "--risk" => {
                        index += 1;
                        let value = args.get(index).ok_or("--risk 需要值")?.clone();
                        if !["low", "medium", "high"].contains(&value.as_str()) {
                            return Err(format!("--risk 只能是 low/medium/high: {value}"));
                        }
                        risk = Some(value);
                    }
                    other => return Err(format!("未知参数: {other}\n{usage}")),
                }
                index += 1;
            }
            let file = file.ok_or_else(|| usage.to_string())?;
            let sql = services::database::read_push_sql(&data_dir, &deployment_id, &file)?;
            let checksum = services::database::sha256_hex(sql.as_bytes());
            let statements = services::database::validate_push_sql(&sql, &tables)?;

            let state = open_cli_write_state()?;
            let created = {
                let connection = state
                    .db
                    .lock()
                    .map_err(|error| format!("数据库连接被占用: {error}"))?;
                plan::create(
                    &connection,
                    plan::PlanInput {
                        deployment_id: &deployment_id,
                        kind: "db.push",
                        payload: serde_json::json!({
                            "file": file,
                            "checksum": checksum,
                            "tables": tables,
                            "statements": statements,
                        }),
                        risk: risk.as_deref().unwrap_or("high"),
                        created_by: "cli",
                        ttl_seconds: plan::PLAN_TTL_SECONDS,
                    },
                )?
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&created)
                    .map_err(|error| format!("输出失败: {error}"))?
            );
            Ok(())
        }
        "local" => {
            let state = open_cli_state()?;
            let connection = state
                .db
                .lock()
                .map_err(|error| format!("数据库连接被占用: {error}"))?;
            match services::local_database::show(
                &connection,
                state.secrets.as_ref(),
                &deployment_id,
            )? {
                Some(info) => println!(
                    "{}",
                    serde_json::to_string_pretty(&info)
                        .map_err(|error| format!("输出失败: {error}"))?
                ),
                None => println!("未配置本地数据库：db local-set <项目> --database <库名>"),
            }
            Ok(())
        }
        "local-set" => {
            let mut host: Option<String> = None;
            let mut port: Option<u16> = None;
            let mut user: Option<String> = None;
            let mut password: Option<String> = None;
            let mut database: Option<String> = None;
            let mut index = 2;
            while index < args.len() {
                match args[index].as_str() {
                    "--host" => {
                        index += 1;
                        host = Some(args.get(index).ok_or("--host 需要值")?.clone());
                    }
                    "--port" => {
                        index += 1;
                        port = Some(
                            args.get(index)
                                .ok_or("--port 需要数字")?
                                .parse()
                                .map_err(|_| "--port 必须是数字".to_string())?,
                        );
                    }
                    "--user" => {
                        index += 1;
                        user = Some(args.get(index).ok_or("--user 需要值")?.clone());
                    }
                    "--password" => {
                        index += 1;
                        password = Some(args.get(index).ok_or("--password 需要值")?.clone());
                    }
                    "--database" => {
                        index += 1;
                        database = Some(args.get(index).ok_or("--database 需要值")?.clone());
                    }
                    other => return Err(format!("未知参数: {other}\n{usage}")),
                }
                index += 1;
            }
            let database = database.ok_or_else(|| usage.to_string())?;
            let state = open_cli_write_state()?;
            let connection = state
                .db
                .lock()
                .map_err(|error| format!("数据库连接被占用: {error}"))?;
            let existing = services::local_database::load(&connection, &deployment_id)?;
            let config = services::local_database::LocalDatabase {
                host: host
                    .or_else(|| existing.as_ref().map(|value| value.host.clone()))
                    .unwrap_or_else(|| "127.0.0.1".to_string()),
                port: port
                    .or_else(|| existing.as_ref().map(|value| value.port))
                    .unwrap_or(3306),
                user: user
                    .or_else(|| existing.as_ref().map(|value| value.user.clone()))
                    .unwrap_or_else(|| "root".to_string()),
                database,
            };
            let info = services::local_database::save(
                &connection,
                state.secrets.as_ref(),
                &deployment_id,
                &config,
                password.as_deref(),
            )?;
            println!(
                "{}",
                serde_json::to_string_pretty(&info)
                    .map_err(|error| format!("输出失败: {error}"))?
            );
            Ok(())
        }
        "import" => {
            let mut file: Option<String> = None;
            let mut tables: Vec<String> = Vec::new();
            let mut index = 2;
            while index < args.len() {
                match args[index].as_str() {
                    "--file" => {
                        index += 1;
                        file = Some(args.get(index).ok_or("--file 需要相对路径")?.clone());
                    }
                    "--tables" => {
                        index += 1;
                        tables = args
                            .get(index)
                            .ok_or("--tables 需要逗号分隔的表名")?
                            .split(',')
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .map(str::to_string)
                            .collect();
                    }
                    other => return Err(format!("未知参数: {other}\n{usage}")),
                }
                index += 1;
            }
            let file = file.ok_or_else(|| usage.to_string())?;
            let state = open_cli_state()?;
            let result = services::local_database::import(
                &state,
                &data_dir,
                &deployment_id,
                &file,
                &tables,
            )?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result)
                    .map_err(|error| format!("输出失败: {error}"))?
            );
            Ok(())
        }
        "local-dump" => {
            let mut tables: Vec<String> = Vec::new();
            let mut mode = "patch".to_string();
            let mut output: Option<String> = None;
            let mut index = 2;
            while index < args.len() {
                match args[index].as_str() {
                    "--tables" => {
                        index += 1;
                        tables = args
                            .get(index)
                            .ok_or("--tables 需要逗号分隔的表名")?
                            .split(',')
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .map(str::to_string)
                            .collect();
                    }
                    "--mode" => {
                        index += 1;
                        let value = args.get(index).ok_or("--mode 需要 seed/patch")?.clone();
                        if value != "seed" && value != "patch" {
                            return Err(format!("--mode 只能是 seed/patch: {value}"));
                        }
                        mode = value;
                    }
                    "--output" => {
                        index += 1;
                        output = Some(args.get(index).ok_or("--output 需要相对路径")?.clone());
                    }
                    other => return Err(format!("未知参数: {other}\n{usage}")),
                }
                index += 1;
            }
            let output = output.ok_or_else(|| usage.to_string())?;
            let state = open_cli_state()?;
            let result = services::local_database::dump(
                &state,
                &data_dir,
                &deployment_id,
                &tables,
                &mode,
                &output,
            )?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result)
                    .map_err(|error| format!("输出失败: {error}"))?
            );
            Ok(())
        }
        "prune-backups" => {
            let mut keep: Option<usize> = None;
            let mut index = 2;
            while index < args.len() {
                match args[index].as_str() {
                    "--keep" => {
                        index += 1;
                        keep = Some(
                            args.get(index)
                                .ok_or("--keep 需要数字")?
                                .parse()
                                .map_err(|_| "--keep 必须是数字".to_string())?,
                        );
                    }
                    other => return Err(format!("未知参数: {other}\n{usage}")),
                }
                index += 1;
            }
            let keep = keep.ok_or_else(|| usage.to_string())?;
            let removed = services::database::prune_backups(&data_dir, &deployment_id, keep)?;
            println!("已删除 {removed} 份本地备份，保留最近 {keep} 份");
            Ok(())
        }
        other => Err(format!("未知 db 操作: {other}\n{usage}")),
    }
}

fn parse_json_arg(raw: &str, name: &str) -> Result<serde_json::Value, String> {
    raw.parse::<serde_json::Value>()
        .map_err(|error| format!("{name} 不是合法 JSON: {error}"))
}

fn run_plan(args: &[String]) -> Result<(), String> {
    let usage = "用法:
  phadmin-cli plan create <项目> <类型> [--payload JSON] [--risk low|medium|high] [--auto-approve]
  phadmin-cli plan create-sequence <项目> --items JSON
  phadmin-cli plan list [--status 状态] [--limit N]
  phadmin-cli plan show <plan_id>";
    let action = args
        .first()
        .map(String::as_str)
        .ok_or_else(|| usage.to_string())?;
    match action {
        "create" => {
            let target = args.get(1).ok_or_else(|| usage.to_string())?;
            let kind = args.get(2).ok_or_else(|| usage.to_string())?;
            let mut payload = serde_json::json!({});
            let mut risk = "low".to_string();
            let mut auto_approve_requested = false;
            let mut index = 3;
            while index < args.len() {
                match args[index].as_str() {
                    "--payload" => {
                        index += 1;
                        let raw = args.get(index).ok_or("--payload 需要 JSON")?;
                        payload = parse_json_arg(raw, "--payload")?;
                    }
                    "--risk" => {
                        index += 1;
                        risk = args.get(index).ok_or("--risk 需要值")?.clone();
                    }
                    "--auto-approve" => auto_approve_requested = true,
                    other => return Err(format!("未知参数: {other}\n{usage}")),
                }
                index += 1;
            }
            let state = open_cli_write_state()?;
            let deployment_id = {
                let connection = state
                    .db
                    .lock()
                    .map_err(|error| format!("数据库连接被占用: {error}"))?;
                db::resolve_project_deployment(&connection, target)?
                    .ok_or_else(|| format!("项目不存在: {target}"))?
            };
            let connection = state
                .db
                .lock()
                .map_err(|error| format!("数据库连接被占用: {error}"))?;
            let created = plan::create(
                &connection,
                plan::PlanInput {
                    deployment_id: &deployment_id,
                    kind,
                    payload,
                    risk: &risk,
                    created_by: "cli",
                    ttl_seconds: plan::PLAN_TTL_SECONDS,
                },
            )?;
            if auto_approve_requested {
                let token = plan::auto_approve(&connection, &created, "cli")?.ok_or_else(|| {
                    "该部署未开启 autoApproveAi：请先在桌面端审批，或 policy set 开启（仅测试环境）"
                        .to_string()
                })?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "plan": created,
                        "autoApproved": true,
                        "approvalToken": token,
                        "notice": "先向用户说明操作意图并确认，再执行 apply。",
                    }))
                    .map_err(|error| format!("输出失败: {error}"))?
                );
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&created)
                        .map_err(|error| format!("输出失败: {error}"))?
                );
            }
            Ok(())
        }
        "create-sequence" => {
            let target = args.get(1).ok_or_else(|| usage.to_string())?;
            let mut items: Option<Vec<plan::PlanDraft>> = None;
            let mut index = 2;
            while index < args.len() {
                match args[index].as_str() {
                    "--items" => {
                        index += 1;
                        let raw = args.get(index).ok_or("--items 需要 JSON 数组")?;
                        let value = parse_json_arg(raw, "--items")?;
                        let array = value.as_array().ok_or("--items 必须是 JSON 数组")?;
                        let mut drafts = Vec::new();
                        for item in array {
                            let kind = item
                                .get("kind")
                                .and_then(serde_json::Value::as_str)
                                .ok_or("每个步骤需要 kind")?;
                            drafts.push(plan::PlanDraft {
                                kind: kind.to_string(),
                                payload: item
                                    .get("payload")
                                    .cloned()
                                    .unwrap_or_else(|| serde_json::json!({})),
                                risk: item
                                    .get("risk")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("low")
                                    .to_string(),
                            });
                        }
                        items = Some(drafts);
                    }
                    other => return Err(format!("未知参数: {other}\n{usage}")),
                }
                index += 1;
            }
            let items = items.ok_or_else(|| usage.to_string())?;
            let state = open_cli_write_state()?;
            let connection = state
                .db
                .lock()
                .map_err(|error| format!("数据库连接被占用: {error}"))?;
            let deployment_id = resolve_project(&connection, target)?;
            let plans = plan::create_sequence(&connection, &deployment_id, "cli", items)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&plans)
                    .map_err(|error| format!("输出失败: {error}"))?
            );
            Ok(())
        }
        "list" => {
            let mut status: Option<String> = None;
            let mut limit = 20i64;
            let mut index = 1;
            while index < args.len() {
                match args[index].as_str() {
                    "--status" => {
                        index += 1;
                        status = Some(args.get(index).ok_or("--status 需要值")?.clone());
                    }
                    "--limit" => {
                        index += 1;
                        limit = args
                            .get(index)
                            .ok_or("--limit 需要数字")?
                            .parse()
                            .map_err(|_| "--limit 必须是数字".to_string())?;
                    }
                    other => return Err(format!("未知参数: {other}\n{usage}")),
                }
                index += 1;
            }
            let connection = open_cli_read_connection()?;
            let plans = plan::list(&connection, status.as_deref(), limit)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&plans)
                    .map_err(|error| format!("输出失败: {error}"))?
            );
            Ok(())
        }
        "show" => {
            let plan_id = args.get(1).ok_or_else(|| usage.to_string())?;
            let connection = open_cli_read_connection()?;
            let found = plan::get(&connection, plan_id)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&found)
                    .map_err(|error| format!("输出失败: {error}"))?
            );
            Ok(())
        }
        other => Err(format!("未知 plan 操作: {other}\n{usage}")),
    }
}

fn resolve_project(connection: &rusqlite::Connection, target: &str) -> Result<String, String> {
    db::resolve_project_deployment(connection, target)?
        .ok_or_else(|| format!("项目不存在: {target}"))
}

fn run_config(args: &[String]) -> Result<(), String> {
    let usage = "用法: phadmin-cli config generate|status <项目>";
    let action = args
        .first()
        .map(String::as_str)
        .ok_or_else(|| usage.to_string())?;
    let target = args
        .get(1)
        .map(String::as_str)
        .ok_or_else(|| usage.to_string())?;
    let state = open_cli_state()?;
    let data_dir = app_data_dir()?;
    let deployment_id = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        resolve_project(&connection, target)?
    };
    match action {
        "generate" => {
            let files =
                services::config::write_generated_config(&state, &data_dir, &deployment_id)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&files)
                    .map_err(|error| format!("输出失败: {error}"))?
            );
        }
        "status" => {
            let statuses =
                services::config::remote_config_status(&state, &data_dir, &deployment_id)?;
            println!("文件\t存在\t有变化");
            for status in statuses {
                println!("{}\t{}\t{}", status.file, status.exists, status.changed);
            }
        }
        other => return Err(format!("未知 config 操作: {other}\n{usage}")),
    }
    Ok(())
}

fn run_policy(args: &[String]) -> Result<(), String> {
    let usage = "用法: phadmin-cli policy show <项目> | policy set <项目> [--rollback-config true|false] [--auto-approve-ai true|false] [--allow-ai-apply true|false] [--frozen true|false] [--maintenance-window HH:MM-HH:MM]";
    let action = args
        .first()
        .map(String::as_str)
        .ok_or_else(|| usage.to_string())?;
    let target = args
        .get(1)
        .map(String::as_str)
        .ok_or_else(|| usage.to_string())?;
    match action {
        "show" => {
            let connection = open_cli_read_connection()?;
            let deployment_id = resolve_project(&connection, target)?;
            let policy = services::policy::load(&connection, &deployment_id)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&policy)
                    .map_err(|error| format!("输出失败: {error}"))?
            );
        }
        "set" => {
            let mut rollback: Option<bool> = None;
            let mut auto_approve: Option<bool> = None;
            let mut allow_ai_apply: Option<bool> = None;
            let mut frozen: Option<bool> = None;
            let mut maintenance_window: Option<String> = None;
            let mut index = 2;
            while index < args.len() {
                let flag = args[index].as_str();
                match flag {
                    "--rollback-config" | "--auto-approve-ai" | "--allow-ai-apply" | "--frozen" => {
                        index += 1;
                        let raw = args.get(index).ok_or(format!("{flag} 需要 true/false"))?;
                        let value = match raw.as_str() {
                            "true" => true,
                            "false" => false,
                            other => return Err(format!("{flag} 只能是 true/false: {other}")),
                        };
                        match flag {
                            "--rollback-config" => rollback = Some(value),
                            "--auto-approve-ai" => auto_approve = Some(value),
                            "--allow-ai-apply" => allow_ai_apply = Some(value),
                            _ => frozen = Some(value),
                        }
                    }
                    "--maintenance-window" => {
                        index += 1;
                        maintenance_window = Some(
                            args.get(index)
                                .ok_or("--maintenance-window 需要 HH:MM-HH:MM（传空字符串清除）")?
                                .clone(),
                        );
                    }
                    other => return Err(format!("未知参数: {other}\n{usage}")),
                }
                index += 1;
            }
            if rollback.is_none()
                && auto_approve.is_none()
                && allow_ai_apply.is_none()
                && frozen.is_none()
                && maintenance_window.is_none()
            {
                return Err(usage.to_string());
            }
            let state = open_cli_write_state()?;
            let connection = state
                .db
                .lock()
                .map_err(|error| format!("数据库连接被占用: {error}"))?;
            let deployment_id = resolve_project(&connection, target)?;
            let mut policy = services::policy::load(&connection, &deployment_id)?;
            if let Some(value) = rollback {
                policy.rollback_config_on_failure = value;
            }
            if let Some(value) = auto_approve {
                policy.auto_approve_ai = value;
            }
            if let Some(value) = allow_ai_apply {
                policy.allow_ai_apply = value;
            }
            if let Some(value) = frozen {
                policy.frozen = value;
            }
            if let Some(value) = maintenance_window {
                policy.maintenance_window = value.trim().to_string();
            }
            services::policy::save(&connection, &deployment_id, &policy)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&policy)
                    .map_err(|error| format!("输出失败: {error}"))?
            );
        }
        other => return Err(format!("未知 policy 操作: {other}\n{usage}")),
    }
    Ok(())
}

fn run_notify(args: &[String]) -> Result<(), String> {
    let usage = "用法: phadmin-cli notify show|set --webhook <url>|clear|test";
    let action = args
        .first()
        .map(String::as_str)
        .ok_or_else(|| usage.to_string())?;
    let state = open_cli_state()?;
    match action {
        "show" => {
            let configured = services::notify::webhook(&state)?.is_some();
            println!("webhook: {}", if configured { "已配置" } else { "未配置" });
        }
        "set" => {
            let mut url: Option<String> = std::env::var("PHADMIN_WEBHOOK_URL").ok();
            let mut index = 1;
            while index < args.len() {
                match args[index].as_str() {
                    "--webhook" => {
                        index += 1;
                        url = Some(args.get(index).ok_or("--webhook 需要 URL")?.clone());
                    }
                    other => return Err(format!("未知参数: {other}\n{usage}")),
                }
                index += 1;
            }
            let url = url.ok_or_else(|| usage.to_string())?;
            services::notify::set_webhook(&state, Some(&url))?;
            println!("webhook: 已保存");
        }
        "clear" => {
            services::notify::set_webhook(&state, None)?;
            println!("webhook: 已清除");
        }
        "test" => {
            let url =
                services::notify::webhook(&state)?.ok_or_else(|| "未配置 webhook".to_string())?;
            services::notify::send(
                &url,
                &serde_json::json!({"event": "test", "source": "phadmin-cli"}),
            )?;
            println!("webhook: 测试消息已发送");
        }
        other => return Err(format!("未知 notify 操作: {other}\n{usage}")),
    }
    Ok(())
}

fn run_apply(args: &[String]) -> Result<(), String> {
    let usage = "用法: phadmin-cli apply <plan_id> --approval <token>";
    let plan_id = args.first().ok_or_else(|| usage.to_string())?;
    let mut token: Option<String> = None;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--approval" => {
                index += 1;
                token = Some(args.get(index).ok_or("--approval 需要 token")?.clone());
            }
            other => return Err(format!("未知参数: {other}\n{usage}")),
        }
        index += 1;
    }
    let token = token.ok_or_else(|| usage.to_string())?;
    let state = open_cli_write_state()?;
    let data_dir = app_data_dir()?;
    let result = plan::apply(&state, &data_dir, plan_id, &token)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).map_err(|error| format!("输出失败: {error}"))?
    );
    Ok(())
}

fn run_release(args: &[String]) -> Result<(), String> {
    let usage = "用法:
  phadmin-cli release list <项目> [--limit N]
  phadmin-cli release show <release_id>
  phadmin-cli release diff <release_id> [--against <release_id>]
  phadmin-cli release promote-plan <来源项目> <release_id|latest> --to <目标项目>";
    let action = args
        .first()
        .map(String::as_str)
        .ok_or_else(|| usage.to_string())?;
    let connection = open_cli_read_connection()?;
    match action {
        "list" => {
            let target = args.get(1).ok_or_else(|| usage.to_string())?;
            let mut limit = 20i64;
            let mut index = 2;
            while index < args.len() {
                match args[index].as_str() {
                    "--limit" => {
                        index += 1;
                        limit = args
                            .get(index)
                            .ok_or("--limit 需要数字")?
                            .parse()
                            .map_err(|_| "--limit 必须是数字".to_string())?;
                    }
                    other => return Err(format!("未知参数: {other}\n{usage}")),
                }
                index += 1;
            }
            let deployment_id = db::resolve_project_deployment(&connection, target)?
                .ok_or_else(|| format!("项目不存在: {target}"))?;
            let releases = crate::release::list(&connection, &deployment_id, limit)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&releases)
                    .map_err(|error| format!("输出失败: {error}"))?
            );
            Ok(())
        }
        "show" => {
            let release_id = args.get(1).ok_or_else(|| usage.to_string())?;
            let release = crate::release::get(&connection, release_id)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&release)
                    .map_err(|error| format!("输出失败: {error}"))?
            );
            Ok(())
        }
        "diff" => {
            let release_id = args.get(1).ok_or_else(|| usage.to_string())?;
            let mut against: Option<String> = None;
            let mut index = 2;
            while index < args.len() {
                match args[index].as_str() {
                    "--against" => {
                        index += 1;
                        against = Some(args.get(index).ok_or("--against 需要 release_id")?.clone());
                    }
                    other => return Err(format!("未知参数: {other}\n{usage}")),
                }
                index += 1;
            }
            let to = crate::release::get(&connection, release_id)?;
            let from = match against {
                Some(id) => crate::release::get(&connection, &id)?,
                None => crate::release::previous(&connection, &to)?
                    .ok_or_else(|| "没有更早的发布记录可对比；可用 --against 指定".to_string())?,
            };
            if from.deployment_id != to.deployment_id {
                return Err("两个发布记录不属于同一部署".to_string());
            }
            let diff = crate::release::diff(from, to);
            println!(
                "{}",
                serde_json::to_string_pretty(&diff)
                    .map_err(|error| format!("输出失败: {error}"))?
            );
            Ok(())
        }
        "promote-plan" => {
            let source = args.get(1).ok_or_else(|| usage.to_string())?;
            let release_id = args.get(2).ok_or_else(|| usage.to_string())?;
            let mut target: Option<String> = None;
            let mut index = 3;
            while index < args.len() {
                match args[index].as_str() {
                    "--to" => {
                        index += 1;
                        target = Some(args.get(index).ok_or("--to 需要目标项目")?.clone());
                    }
                    other => return Err(format!("未知参数: {other}\n{usage}")),
                }
                index += 1;
            }
            let target = target.ok_or_else(|| usage.to_string())?;
            drop(connection);
            let state = open_cli_write_state()?;
            let created = plan::create_promotion(&state, source, release_id, &target, "cli")?;
            println!(
                "{}",
                serde_json::to_string_pretty(&created)
                    .map_err(|error| format!("输出失败: {error}"))?
            );
            Ok(())
        }
        other => Err(format!("未知 release 操作: {other}\n{usage}")),
    }
}

fn run_audit(args: &[String]) -> Result<(), String> {
    let usage = "用法: phadmin-cli audit list|export [--deployment 项目] [--plan plan_id] [--limit N] [--format json|markdown] [--output 文件]";
    let action = args
        .first()
        .map(String::as_str)
        .ok_or_else(|| usage.to_string())?;
    let mut deployment: Option<String> = None;
    let mut plan_id: Option<String> = None;
    let mut limit = 100i64;
    let mut format = "json".to_string();
    let mut output: Option<String> = None;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--deployment" => {
                index += 1;
                deployment = Some(args.get(index).ok_or("--deployment 需要项目")?.clone());
            }
            "--plan" => {
                index += 1;
                plan_id = Some(args.get(index).ok_or("--plan 需要 plan_id")?.clone());
            }
            "--limit" => {
                index += 1;
                limit = args
                    .get(index)
                    .ok_or("--limit 需要数字")?
                    .parse()
                    .map_err(|_| "--limit 必须是数字".to_string())?;
            }
            "--format" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or("--format 需要 json/markdown")?
                    .to_lowercase();
                if value != "json" && value != "markdown" {
                    return Err("--format 只能是 json 或 markdown".to_string());
                }
                format = value;
            }
            "--output" | "-o" => {
                index += 1;
                output = Some(args.get(index).ok_or("--output 需要文件路径")?.clone());
            }
            other => return Err(format!("未知参数: {other}\n{usage}")),
        }
        index += 1;
    }

    let connection = open_cli_read_connection()?;
    let deployment_id = match deployment {
        Some(target) => Some(resolve_project(&connection, &target)?),
        None => None,
    };
    let records = crate::audit::list(
        &connection,
        deployment_id.as_deref(),
        plan_id.as_deref(),
        limit,
    )?;
    match action {
        "list" => println!(
            "{}",
            serde_json::to_string_pretty(&records).map_err(|error| format!("输出失败: {error}"))?
        ),
        "export" => {
            let content = if format == "markdown" {
                crate::audit::markdown(&records)
            } else {
                format!(
                    "{}\n",
                    serde_json::to_string_pretty(&records)
                        .map_err(|error| format!("输出失败: {error}"))?
                )
            };
            write_output(&content, output.as_deref())?;
        }
        other => return Err(format!("未知 audit 操作: {other}\n{usage}")),
    }
    Ok(())
}

fn resolve_deployment(connection: &rusqlite::Connection, query: &str) -> Result<String, String> {
    if let Some(id) = db::resolve_project_deployment(connection, query)? {
        return Ok(id);
    }
    let rows = db::list_project_deployments(connection)?;
    let names = rows
        .iter()
        .map(|row| format!("{} ({})", row.project_name, row.server_name))
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!("项目不存在: {query}\n可用项目: {names}"))
}

fn collect(query: &str) -> Result<DiagnosticReport, String> {
    let path = database_path()?;
    if !path.is_file() {
        return Err(format!(
            "数据库不存在: {}\n请先启动一次 PhAdmin Desktop",
            path.display()
        ));
    }
    let connection =
        db::open_read_only(&path).map_err(|error| format!("打开数据库失败: {error}"))?;
    let deployment_id = resolve_deployment(&connection, query)?;
    diagnostics::collect_for_connection(&connection, &deployment_id)
}

fn markdown(report: &DiagnosticReport) -> String {
    let mut output = String::new();
    output.push_str(&format!(
        "# PhAdmin 诊断：{} ({})\n\n",
        report.project_name, report.deployment_id
    ));
    output.push_str(&format!(
        "- 服务器: {} ({})\n- 生成时间: {}\n",
        report.server_name,
        report.server_host,
        timestamp(report.generated_at)
    ));
    output.push_str(&format!(
        "- HTTP: {}\n- 容器: {}/{} running\n- 规则窗口: 最近 {} 分钟\n- 脱敏: {} 处\n\n",
        report
            .http_status
            .map(|status| status.to_string())
            .unwrap_or_else(|| "未采集".to_string()),
        report
            .containers
            .iter()
            .filter(|container| container.state == "running")
            .count(),
        report.containers.len(),
        report.findings_window_minutes,
        report.redactions
    ));

    output.push_str("## 发现\n\n");
    if report.findings.is_empty() {
        output.push_str("未发现已知错误模式。\n\n");
    }
    for finding in &report.findings {
        output.push_str(&format!(
            "### [{}] {} ({})\n\n{}\n\n",
            finding.severity.to_uppercase(),
            finding.title,
            finding.code,
            finding.detail
        ));
        for evidence in &finding.evidence {
            output.push_str(&format!("```\n{evidence}\n```\n"));
        }
        output.push('\n');
    }

    if !report.errors.is_empty() {
        output.push_str("## 采集失败项\n\n");
        for error in &report.errors {
            output.push_str(&format!("- {error}\n"));
        }
        output.push('\n');
    }

    if !report.runs.is_empty() {
        output.push_str("## 最近任务\n\n");
        for run in &report.runs {
            output.push_str(&format!(
                "- `{}` {} {}\n",
                run.status,
                run.command,
                run.args.join(" ")
            ));
        }
        output.push('\n');
    }

    output.push_str("## 日志\n\n");
    for log in &report.logs {
        output.push_str(&format!(
            "### {}{}\n\n```\n{}\n```\n\n",
            log.source,
            if log.truncated { "（已截断）" } else { "" },
            log.content
        ));
    }
    output
}

fn write_output(content: &str, output: Option<&str>) -> Result<(), String> {
    match output {
        Some(path) => {
            fs::write(path, content).map_err(|error| format!("写入 {path} 失败: {error}"))
        }
        None => {
            print!("{content}");
            Ok(())
        }
    }
}

struct Options {
    target: String,
    format: String,
    output: Option<String>,
    source: Option<String>,
}

fn parse_options(args: &[String], allow_source: bool) -> Result<Options, String> {
    let mut target = None;
    let mut format = "markdown".to_string();
    let mut output = None;
    let mut source = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "--format" => {
                index += 1;
                format = args
                    .get(index)
                    .ok_or_else(|| "--format 需要 markdown 或 json".to_string())?
                    .to_lowercase();
                if format != "markdown" && format != "json" {
                    return Err("--format 只能是 markdown 或 json".to_string());
                }
            }
            "--output" | "-o" => {
                index += 1;
                output = Some(
                    args.get(index)
                        .ok_or_else(|| "--output 需要文件路径".to_string())?
                        .to_string(),
                );
            }
            "--source" if allow_source => {
                index += 1;
                source = Some(
                    args.get(index)
                        .ok_or_else(|| "--source 需要 app/php/nginx/nginx-error".to_string())?
                        .to_string(),
                );
            }
            "--help" | "-h" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            value if value.starts_with('-') => {
                return Err(format!("未知参数: {value}\n\n{HELP}"));
            }
            value => {
                if target.is_some() {
                    return Err(format!("只能指定一个项目: {value}"));
                }
                target = Some(value.to_string());
            }
        }
        index += 1;
    }
    Ok(Options {
        target: target.ok_or_else(|| format!("缺少项目参数\n\n{HELP}"))?,
        format,
        output,
        source,
    })
}

fn run_diagnose(args: &[String]) -> Result<(), String> {
    let options = parse_options(args, false)?;
    let report = collect(&options.target)?;
    let content = if options.format == "json" {
        serde_json::to_string_pretty(&report).map_err(|error| format!("生成 JSON 失败: {error}"))?
    } else {
        markdown(&report)
    };
    write_output(&content, options.output.as_deref())
}

fn run_logs(args: &[String]) -> Result<(), String> {
    let options = parse_options(args, true)?;
    let report = collect(&options.target)?;
    let source = options.source.unwrap_or_else(|| "app".to_string());
    let log = report
        .logs
        .iter()
        .find(|log| log.source == source)
        .ok_or_else(|| format!("没有采集到 {source} 日志"))?;
    write_output(&log.content, options.output.as_deref())
}

fn run_containers(args: &[String]) -> Result<(), String> {
    let options = parse_options(args, false)?;
    let report = collect(&options.target)?;
    let mut content = String::from("服务\t状态\t镜像\t详情\n");
    for container in &report.containers {
        content.push_str(&format!(
            "{}\t{}\t{}\t{}\n",
            container.service, container.state, container.image, container.status
        ));
    }
    write_output(&content, options.output.as_deref())
}

fn run_export(args: &[String]) -> Result<(), String> {
    let mut args = args.to_vec();
    if !args.iter().any(|arg| arg == "--output" || arg == "-o") {
        let target = args
            .first()
            .cloned()
            .unwrap_or_else(|| "diagnose".to_string());
        args.push("--output".to_string());
        args.push(format!("{target}-diagnose.md"));
    }
    run_diagnose(&args)
}

/// CLI 入口；由 console binary 调用，失败时返回可打印的错误。
pub fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(command) = args.first() else {
        print!("{HELP}");
        return Ok(());
    };
    let rest = &args[1..];
    match command.as_str() {
        "projects" => print!("{}", project_list()?),
        "schema" => print!("{}", schema_info()?),
        "db" => run_db(rest)?,
        "plan" => run_plan(rest)?,
        "apply" => run_apply(rest)?,
        "config" => run_config(rest)?,
        "policy" => run_policy(rest)?,
        "notify" => run_notify(rest)?,
        "release" => run_release(rest)?,
        "audit" => run_audit(rest)?,
        "diagnose" | "error" => run_diagnose(rest)?,
        "logs" => run_logs(rest)?,
        "containers" => run_containers(rest)?,
        "export" => run_export(rest)?,
        "mcp" => crate::mcp::run()?,
        "help" | "--help" | "-h" => print!("{HELP}"),
        "--version" | "-V" => println!("phadmin-cli {}", env!("CARGO_PKG_VERSION")),
        _ => return Err(format!("未知命令: {command}\n\n{HELP}")),
    }
    Ok(())
}
