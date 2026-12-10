//! Webhook 通知：计划完成时把事件 POST 到用户配置的地址。
//!
//! URL 可能带 token，因此存 OS 凭据管理器，不落 SQLite。
//! 发送用系统 curl（支持 https）；失败只写 stderr，不影响计划结果。

use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::Value;

use crate::AppState;

const WEBHOOK_ACCOUNT: &str = "notify/webhook";

pub fn webhook(state: &AppState) -> Result<Option<String>, String> {
    state.secrets.get(WEBHOOK_ACCOUNT)
}

pub fn set_webhook(state: &AppState, url: Option<&str>) -> Result<(), String> {
    match url {
        Some(url) => {
            validate_url(url)?;
            state.secrets.set(WEBHOOK_ACCOUNT, url.trim())
        }
        None => state.secrets.delete(WEBHOOK_ACCOUNT),
    }
}

pub fn validate_url(url: &str) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("webhook 地址不能为空".to_string());
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("webhook 地址必须以 http:// 或 https:// 开头".to_string());
    }
    Ok(())
}

pub fn send(url: &str, payload: &Value) -> Result<(), String> {
    validate_url(url)?;
    let body = serde_json::to_vec(payload).map_err(|error| format!("编码通知失败: {error}"))?;
    let mut child = Command::new("curl")
        .args([
            "-fsS",
            "-m",
            "10",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "--data-binary",
            "@-",
            url.trim(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("启动 curl 失败: {error}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(&body)
            .map_err(|error| format!("写入通知失败: {error}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("等待 curl 失败: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "webhook 发送失败: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

/// 计划结束时通知；未配置 webhook 或发送失败都不影响计划结果。
pub fn plan_finished(state: &AppState, plan: &crate::plan::Plan, status: &str, detail: &str) {
    let Some(url) = webhook(state).ok().flatten() else {
        return;
    };
    let payload = serde_json::json!({
        "event": "plan.finish",
        "planId": plan.id,
        "kind": plan.kind,
        "deploymentId": plan.deployment_id,
        "status": status,
        "result": crate::redact::text(detail),
    });
    if let Err(error) = send(&url, &payload) {
        eprintln!("通知发送失败: {error}");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::{Arc, Mutex};

    use crate::secrets::MemoryStore;

    use super::*;

    fn test_state() -> AppState {
        let connection = rusqlite::Connection::open_in_memory().expect("memory db");
        crate::db::migrate(&connection).expect("migrate");
        AppState {
            db: Mutex::new(connection),
            runs: Mutex::new(HashMap::new()),
            canceled: Mutex::new(HashSet::new()),
            syncs: Mutex::new(HashSet::new()),
            secrets: Arc::new(MemoryStore::default()),
            tunnels: Mutex::new(HashMap::new()),
        }
    }

    #[test]
    fn validates_http_urls() {
        assert!(validate_url("https://example.com/hook").is_ok());
        assert!(validate_url("http://127.0.0.1:8080/hook").is_ok());
        assert!(validate_url("").is_err());
        assert!(validate_url("ftp://example.com").is_err());
        assert!(validate_url("example.com/hook").is_err());
    }

    #[test]
    fn stores_webhook_in_the_secret_store() {
        let state = test_state();
        assert_eq!(webhook(&state).expect("webhook"), None);
        set_webhook(&state, Some("https://example.com/hook")).expect("set");
        assert_eq!(
            webhook(&state).expect("webhook"),
            Some("https://example.com/hook".to_string())
        );
        assert!(set_webhook(&state, Some("ftp://example.com")).is_err());
        set_webhook(&state, None).expect("clear");
        assert_eq!(webhook(&state).expect("webhook"), None);
    }

    /// 真机：需要本机 curl。`cargo test posts_webhook -- --ignored`
    #[test]
    #[ignore = "needs curl"]
    fn posts_webhook_to_a_local_listener() {
        use std::io::Read;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buffer = [0u8; 8192];
            let read = stream.read(&mut buffer).expect("read");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .expect("write");
            String::from_utf8_lossy(&buffer[..read]).to_string()
        });

        send(
            &format!("http://{address}/hook"),
            &serde_json::json!({"event": "test"}),
        )
        .expect("send");
        let request = handle.join().expect("join");
        assert!(request.starts_with("POST /hook"));
        assert!(request.contains("\"event\":\"test\""));
    }
}
