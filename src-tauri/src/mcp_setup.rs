//! MCP 运行时自检与客户端接入。
//!
//! 客户端配置只写已知的标准位置；修改已有文件前先备份 `.bak-<millis>`。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tauri::AppHandle;

use crate::diagnostic_tools::cli_command_path;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientSetupResult {
    pub client: String,
    pub message: String,
}

fn millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

fn home_dir() -> Result<PathBuf, String> {
    if let Some(home) = std::env::var_os("USERPROFILE") {
        return Ok(PathBuf::from(home));
    }
    if let Some(home) = std::env::var_os("HOME") {
        return Ok(PathBuf::from(home));
    }
    Err("无法确定用户主目录".to_string())
}

fn backup(path: &Path) -> Result<(), String> {
    if path.is_file() {
        let target = PathBuf::from(format!("{}.bak-{}", path.display(), millis()));
        fs::copy(path, target).map_err(|error| format!("备份 {} 失败: {error}", path.display()))?;
    }
    Ok(())
}

fn write_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("创建目录失败: {error}"))?;
    }
    fs::write(path, content).map_err(|error| format!("写入 {} 失败: {error}", path.display()))
}

fn run_command(program: &str, args: &[String]) -> Result<String, String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|error| format!("无法运行 {program}（请先安装）: {error}"))?;
    if output.status.success() {
        return Ok(format!("{program} 执行成功"));
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    Err(format!(
        "{program} 执行失败: {}",
        if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        }
    ))
}

fn toml_string(value: &str) -> String {
    if value.contains('\'') {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        format!("'{value}'")
    }
}

fn yaml_string(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn dsh_home() -> Result<PathBuf, String> {
    if let Some(home) = std::env::var_os("DSH_HOME") {
        return Ok(PathBuf::from(home));
    }
    home_dir().map(|home| home.join(".dsh"))
}

fn find_dsh_patch(root: &Path) -> Option<PathBuf> {
    fn walk(directory: &Path, depth: usize, out: &mut Option<PathBuf>) {
        if depth == 0 || out.is_some() {
            return;
        }
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            if path.is_dir() {
                walk(&path, depth - 1, out);
            } else if out.is_none()
                && matches!(
                    path.file_name().and_then(|name| name.to_str()),
                    Some("cordis.patch.yml") | Some("cordis.yml")
                )
            {
                *out = Some(path);
            }
        }
    }
    let mut found = None;
    walk(&root.join("profiles"), 4, &mut found);
    found
}

/// 去掉 JSONC 的注释（字符串内的 // 和 /* 不动）。
fn strip_jsonc(input: &str) -> String {
    let mut output = String::new();
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    while let Some(character) = chars.next() {
        if in_string {
            output.push(character);
            if character == '\\' {
                if let Some(next) = chars.next() {
                    output.push(next);
                }
            } else if character == '"' {
                in_string = false;
            }
            continue;
        }
        match character {
            '"' => {
                in_string = true;
                output.push(character);
            }
            '/' if chars.peek() == Some(&'/') => {
                for next in chars.by_ref() {
                    if next == '\n' {
                        output.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '*' && chars.peek() == Some(&'/') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => output.push(character),
        }
    }
    output
}

/// 去掉对象 / 数组结尾的尾逗号。
fn strip_trailing_commas(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut output = String::new();
    let mut in_string = false;
    let mut index = 0;
    while index < chars.len() {
        let character = chars[index];
        if in_string {
            output.push(character);
            if character == '\\' && index + 1 < chars.len() {
                output.push(chars[index + 1]);
                index += 2;
                continue;
            }
            if character == '"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if character == '"' {
            in_string = true;
            output.push(character);
            index += 1;
            continue;
        }
        if character == ',' {
            let mut next = index + 1;
            while next < chars.len() && chars[next].is_whitespace() {
                next += 1;
            }
            if next < chars.len() && (chars[next] == '}' || chars[next] == ']') {
                index += 1;
                continue;
            }
        }
        output.push(character);
        index += 1;
    }
    output
}

fn parse_jsonc(input: &str) -> Result<serde_json::Value, String> {
    let cleaned = strip_trailing_commas(&strip_jsonc(input));
    serde_json::from_str(&cleaned).map_err(|error| format!("解析 JSONC 失败: {error}"))
}

fn object_field<'a>(value: &'a mut serde_json::Value, key: &str) -> &'a mut serde_json::Value {
    if !value.is_object() {
        *value = serde_json::json!({});
    }
    let map = value.as_object_mut().expect("object");
    if !map.contains_key(key) {
        map.insert(key.to_string(), serde_json::json!({}));
    }
    let field = map.get_mut(key).expect("field");
    if !field.is_object() {
        *field = serde_json::json!({});
    }
    field
}

fn configure_opencode(home: &Path, cli: &str) -> Result<String, String> {
    let directory = home.join(".config").join("opencode");
    let path = ["opencode.jsonc", "opencode.json"]
        .iter()
        .map(|name| directory.join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| directory.join("opencode.jsonc"));
    let content = fs::read_to_string(&path).unwrap_or_default();
    let mut value: serde_json::Value = if content.trim().is_empty() {
        serde_json::json!({})
    } else {
        parse_jsonc(&content)?
    };
    let servers = object_field(object_field(&mut value, "mcp"), "servers");
    servers.as_object_mut().expect("servers object").insert(
        "phadmin".to_string(),
        serde_json::json!({"type": "local", "command": [cli, "mcp"]}),
    );
    backup(&path)?;
    write_file(
        &path,
        &format!(
            "{}\n",
            serde_json::to_string_pretty(&value)
                .map_err(|error| format!("编码 OpenCode 配置失败: {error}"))?
        ),
    )?;
    Ok(format!("已写入 {}", path.display()))
}

/// 执行某个客户端的 MCP 接入（命令或写配置）。
#[tauri::command]
pub fn mcp_client_setup(app: AppHandle, client: String) -> Result<ClientSetupResult, String> {
    let cli = cli_command_path(&app)?;
    let cli_text = cli.to_string_lossy().to_string();
    let home = home_dir()?;

    let message = match client.as_str() {
        "opencode-v2" => run_command(
            "opencode",
            &[
                "mcp".to_string(),
                "add".to_string(),
                "phadmin".to_string(),
                "--global".to_string(),
                "--".to_string(),
                cli_text.clone(),
                "mcp".to_string(),
            ],
        )?,
        "opencode-v1" => configure_opencode(&home, &cli_text)?,
        "claude" => run_command(
            "claude",
            &[
                "mcp".to_string(),
                "add".to_string(),
                "phadmin".to_string(),
                "-s".to_string(),
                "user".to_string(),
                "--".to_string(),
                cli_text.clone(),
                "mcp".to_string(),
            ],
        )?,
        "cursor" => {
            let directory = home.join(".cursor");
            if !directory.is_dir() {
                return Err("请先安装 Cursor".to_string());
            }
            let path = directory.join("mcp.json");
            let content = fs::read_to_string(&path).unwrap_or_default();
            let mut value: serde_json::Value = if content.trim().is_empty() {
                serde_json::json!({})
            } else {
                serde_json::from_str(&content)
                    .map_err(|error| format!("解析 Cursor 配置失败: {error}"))?
            };
            value["mcpServers"]["phadmin"] = serde_json::json!({
                "command": cli_text,
                "args": ["mcp"],
            });
            backup(&path)?;
            write_file(
                &path,
                &format!(
                    "{}\n",
                    serde_json::to_string_pretty(&value)
                        .map_err(|error| format!("编码 Cursor 配置失败: {error}"))?
                ),
            )?;
            format!("已写入 {}", path.display())
        }
        "codex" => {
            let directory = home.join(".codex");
            if !directory.is_dir() {
                return Err("请先安装 Codex".to_string());
            }
            let path = directory.join("config.toml");
            let mut content = fs::read_to_string(&path).unwrap_or_default();
            if content.contains("[mcp_servers.phadmin]") {
                format!("{} 已包含 phadmin", path.display())
            } else {
                backup(&path)?;
                if !content.is_empty() && !content.ends_with('\n') {
                    content.push('\n');
                }
                content.push_str(&format!(
                    "\n[mcp_servers.phadmin]\ncommand = {}\nargs = ['mcp']\n",
                    toml_string(&cli_text)
                ));
                write_file(&path, &content)?;
                format!("已写入 {}", path.display())
            }
        }
        "deepseek" => {
            let patch = find_dsh_patch(&dsh_home()?).ok_or_else(|| {
                "未找到 DeepSeek Harness profile 配置，请先安装并初始化 DSH".to_string()
            })?;
            let mut content = fs::read_to_string(&patch).unwrap_or_default();
            if content.contains("mcp-phadmin") {
                format!("{} 已包含 phadmin", patch.display())
            } else {
                backup(&patch)?;
                content.push_str(&format!(
                    "\n- insert:\n    - id: mcp-phadmin\n      name: '@deepseek-ai/dsh-mcp-client'\n      config:\n        serverName: phadmin\n        transport: stdio\n        command: {}\n        args: ['mcp']\n",
                    yaml_string(&cli_text)
                ));
                write_file(&patch, &content)?;
                format!("已写入 {}", patch.display())
            }
        }
        other => return Err(format!("未知客户端: {other}")),
    };

    Ok(ClientSetupResult { client, message })
}

/// 启动一次 MCP server（initialize + tools/list）验证可用性。
#[tauri::command]
pub fn mcp_self_check(app: AppHandle) -> Result<String, String> {
    use std::io::Write;
    use std::process::Stdio;

    let cli = cli_command_path(&app)?;
    let mut child = Command::new(&cli)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("启动 MCP server 失败: {error}"))?;
    {
        let stdin = child
            .stdin
            .as_mut()
            .ok_or_else(|| "无法写入 MCP server".to_string())?;
        for message in [
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": "2025-06-18", "clientInfo": {"name": "phadmin-desktop", "version": "0"}}
            }),
            serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        ] {
            writeln!(stdin, "{message}")
                .map_err(|error| format!("写入 MCP server 失败: {error}"))?;
        }
    }
    drop(child.stdin.take());
    let output = child
        .wait_with_output()
        .map_err(|error| format!("等待 MCP server 失败: {error}"))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() < 2 {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "MCP server 无响应: {}",
            if stderr.trim().is_empty() {
                text.trim()
            } else {
                stderr.trim()
            }
        ));
    }
    let response: serde_json::Value =
        serde_json::from_str(lines[1]).map_err(|error| format!("MCP 响应不是 JSON: {error}"))?;
    let count = response
        .pointer("/result/tools")
        .and_then(|value| value.as_array())
        .map(Vec::len)
        .unwrap_or(0);
    Ok(format!("MCP server 正常：{count} 个工具"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_toml_and_yaml_paths() {
        assert_eq!(toml_string(r"C:\tools\cli.exe"), r"'C:\tools\cli.exe'");
        assert!(toml_string("a'b").starts_with('"'));
        assert_eq!(yaml_string(r"C:\a b"), r"'C:\a b'");
        assert_eq!(yaml_string("it's"), "'it''s'");
    }

    #[test]
    fn parses_jsonc_with_comments_and_trailing_commas() {
        let value = parse_jsonc("{\n  // comment\n  \"a\": 1, /* block */\n  \"b\": [1, 2,],\n}")
            .expect("jsonc");
        assert_eq!(value["a"], 1);
        assert_eq!(value["b"][1], 2);
        assert!(parse_jsonc("{").is_err());
    }

    #[test]
    fn finds_dsh_patch_file() {
        let root = std::env::temp_dir().join(format!("phadmin-dsh-{}", millis()));
        let profile = root.join("profiles").join("web");
        fs::create_dir_all(&profile).expect("dirs");
        fs::write(profile.join("cordis.patch.yml"), "- insert: []\n").expect("write");
        assert_eq!(
            find_dsh_patch(&root).expect("found"),
            profile.join("cordis.patch.yml")
        );
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn writes_phadmin_into_opencode_jsonc() {
        let home = std::env::temp_dir().join(format!("phadmin-opencode-{}", millis()));
        let directory = home.join(".config").join("opencode");
        fs::create_dir_all(&directory).expect("dirs");
        fs::write(
            directory.join("opencode.jsonc"),
            "{\n  // keep\n  \"model\": \"x\",\n  \"mcp\": {\"servers\": {\"browse\": {\"type\": \"local\"}}},\n}\n",
        )
        .expect("write");
        let message = configure_opencode(&home, r"C:\cli.exe").expect("configure");
        assert!(message.contains("opencode.jsonc"));
        let value =
            parse_jsonc(&fs::read_to_string(directory.join("opencode.jsonc")).expect("read"))
                .expect("parse");
        assert_eq!(value["model"], "x");
        assert_eq!(value["mcp"]["servers"]["browse"]["type"], "local");
        assert_eq!(
            value["mcp"]["servers"]["phadmin"]["command"][0],
            r"C:\cli.exe"
        );
        fs::remove_dir_all(home).expect("cleanup");
    }
}
