//! 命令参数与日志脱敏。
//!
//! AI 可以读取运行日志，因此凡是可能进入日志/数据库的文本，都要先经过这里。
//! 规则故意偏保守：宁可多遮一层，也不能把密码、token 或私钥写出去。

use regex::Regex;
use std::sync::OnceLock;

const MASK: &str = "***";

struct Redactor {
    private_key: Regex,
    bearer: Regex,
    authorization: Regex,
    key_value: Regex,
}

fn redactor() -> &'static Redactor {
    static CELL: OnceLock<Redactor> = OnceLock::new();
    CELL.get_or_init(|| Redactor {
        private_key: Regex::new(
            r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----",
        )
        .expect("valid private key regex"),
        bearer: Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]+").expect("valid bearer regex"),
        authorization: Regex::new(r"(?im)(authorization\s*[:=]\s*).+$")
            .expect("valid authorization regex"),
        key_value: Regex::new(
            r#"(?i)((?:password|passwd|pwd|secret|token|api[_-]?key|private[_-]?key|access[_-]?key|client[_-]?secret)"?\s*[:=]\s*"?)([^"\s,;&]+)"#,
        )
        .expect("valid key/value regex"),
    })
}

/// 对一段普通文本脱敏（多行也可以）。
pub fn text(value: &str) -> String {
    let rules = redactor();
    let value = rules.private_key.replace_all(value, "[private key]");
    let value = rules.bearer.replace_all(&value, "Bearer ***");
    let value = rules.authorization.replace_all(&value, "${1}***");
    rules.key_value.replace_all(&value, "${1}***").to_string()
}

/// 对命令参数脱敏后再保存/展示。
///
/// 除了通用规则，还会处理 MySQL 客户端的 `-p<password>` 形式；只有确认是
/// `mysql` / `mysqldump` 命令时才遮，避免把 `docker run -p 8080:80` 的端口藏掉。
pub fn args(program: &str, args: &[String]) -> Vec<String> {
    let mysql_client =
        program == "docker" && args.iter().any(|arg| arg == "mysql" || arg == "mysqldump");
    args.iter()
        .map(|arg| {
            if mysql_client && arg.starts_with("-p") && arg.len() > 2 {
                format!("-p{MASK}")
            } else {
                text(arg)
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn masks_password_pairs() {
        assert_eq!(text("password=abc123"), "password=***");
        assert_eq!(text("MYSQL_PASSWORD: hunter2"), "MYSQL_PASSWORD: ***");
        assert_eq!(text(r#"{"token":"xyz.123"}"#), r#"{"token":"***"}"#);
    }

    #[test]
    fn masks_authorization_and_bearer() {
        assert_eq!(
            text("Authorization: Bearer abc.def.ghi"),
            "Authorization: ***"
        );
        assert_eq!(text("header Bearer abc.def"), "header Bearer ***");
    }

    #[test]
    fn masks_private_key_block() {
        let value =
            "before\n-----BEGIN RSA PRIVATE KEY-----\nMIIE\n-----END RSA PRIVATE KEY-----\nafter";
        let masked = text(value);
        assert!(masked.contains("[private key]"));
        assert!(!masked.contains("MIIE"));
    }

    #[test]
    fn masks_mysql_password_but_not_docker_port() {
        let mysql = strings(&[
            "compose",
            "exec",
            "-T",
            "mysql",
            "mysqldump",
            "-uroot",
            "-psecret",
            "demo",
        ]);
        assert!(args("docker", &mysql).contains(&"-p***".to_string()));

        let docker_run = strings(&["run", "--rm", "-p", "8080:80", "phpmyadmin"]);
        let masked = args("docker", &docker_run);
        assert!(masked.contains(&"8080:80".to_string()));
        assert!(masked.contains(&"-p".to_string()));
    }

    #[test]
    fn keeps_ordinary_text() {
        assert_eq!(text("deploy succeeded in 12s"), "deploy succeeded in 12s");
    }
}
