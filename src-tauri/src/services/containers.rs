use std::collections::BTreeMap;

use tauri::State;

use crate::AppState;
use crate::runner;

/// 对照 compose 文件声明的服务与当前运行的服务，算出需要补起的服务。
pub(crate) fn missing_services(declared: &[String], running: &[String]) -> Vec<String> {
    declared
        .iter()
        .filter(|service| !running.iter().any(|running| running == *service))
        .cloned()
        .collect()
}

/// 解析 `docker compose ps --format '{{.Service}}|{{.Name}}|{{.Networks}}'`。
fn parse_service_networks(output: &str) -> BTreeMap<String, Vec<String>> {
    let mut map = BTreeMap::new();
    for line in output.lines() {
        let mut parts = line.split('|');
        let (Some(service), Some(_name), Some(networks)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let service = service.trim();
        if service.is_empty() {
            continue;
        }
        let networks = networks
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .collect();
        map.insert(service.to_string(), networks);
    }
    map
}

/// 从 `docker compose config --format json` 读出每个服务期望加入的网络（已解析 `${VAR}`）。
fn expected_service_networks(config_json: &str) -> Result<BTreeMap<String, Vec<String>>, String> {
    let value: serde_json::Value = serde_json::from_str(config_json)
        .map_err(|error| format!("解析 compose 配置失败: {error}"))?;
    let networks = value.get("networks").and_then(|value| value.as_object());
    let services = value
        .get("services")
        .and_then(|value| value.as_object())
        .ok_or_else(|| "compose 配置缺少 services".to_string())?;

    let mut map = BTreeMap::new();
    for (service, config) in services {
        let mut names = Vec::new();
        if let Some(entries) = config.get("networks").and_then(|value| value.as_object()) {
            for key in entries.keys() {
                let resolved = networks
                    .and_then(|networks| networks.get(key))
                    .and_then(|network| network.get("name"))
                    .and_then(|name| name.as_str())
                    .unwrap_or(key);
                names.push(resolved.to_string());
            }
        }
        map.insert(service.clone(), names);
    }
    Ok(map)
}

/// 运行中的容器没有加入 compose 期望的网络（典型：compose 改了外部网络名，旧容器还在旧网络）。
fn network_drift(
    expected: &BTreeMap<String, Vec<String>>,
    running: &BTreeMap<String, Vec<String>>,
) -> Vec<String> {
    let mut drifted = Vec::new();
    for (service, expected_networks) in expected {
        if expected_networks.is_empty() {
            continue;
        }
        let Some(actual) = running.get(service) else {
            continue;
        };
        if expected_networks
            .iter()
            .any(|network| !actual.iter().any(|value| value == network))
        {
            drifted.push(service.clone());
        }
    }
    drifted
}

/// compose 里声明为 external 的网络需要预先存在，`up -d` 不会创建它们。
fn external_networks(config_json: &str) -> Result<Vec<String>, String> {
    let value: serde_json::Value = serde_json::from_str(config_json)
        .map_err(|error| format!("解析 compose 配置失败: {error}"))?;
    let mut names = Vec::new();
    if let Some(networks) = value.get("networks").and_then(|value| value.as_object()) {
        for (key, config) in networks {
            if config
                .get("external")
                .and_then(|value| value.as_bool())
                .unwrap_or(false)
            {
                let name = config
                    .get("name")
                    .and_then(|value| value.as_str())
                    .unwrap_or(key);
                names.push(name.to_string());
            }
        }
    }
    Ok(names)
}

fn compose_config_json(target: &runner::Target) -> Result<String, String> {
    let (success, output) = runner::capture_target_command(
        target,
        "docker",
        &[
            "compose".to_string(),
            "config".to_string(),
            "--format".to_string(),
            "json".to_string(),
        ],
    )?;
    if !success {
        return Err(format!("读取 compose 配置失败: {}", output.trim()));
    }
    Ok(extract_json_object(&output).unwrap_or(&output).to_string())
}

/// docker compose 的 warning 会混在 JSON 前面，截取第一个 `{` 到最后一个 `}`。
fn extract_json_object(output: &str) -> Option<&str> {
    let start = output.find('{')?;
    let end = output.rfind('}')?;
    (end > start).then_some(&output[start..=end])
}

fn detect_network_drift(target: &runner::Target, config_json: &str) -> Result<Vec<String>, String> {
    let (ps_ok, ps_output) = runner::capture_target_command(
        target,
        "docker",
        &[
            "compose".to_string(),
            "ps".to_string(),
            "--format".to_string(),
            "{{.Service}}|{{.Name}}|{{.Networks}}".to_string(),
        ],
    )?;
    if !ps_ok {
        return Err(format!("读取容器网络失败: {}", ps_output.trim()));
    }
    Ok(network_drift(
        &expected_service_networks(config_json)?,
        &parse_service_networks(&ps_output),
    ))
}

/// compose 的 warning 和正常输出混在一起，只保留合法的服务名。
fn parse_service_names(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line.starts_with('-')
                && line.chars().all(|character| {
                    character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.')
                })
        })
        .map(str::to_string)
        .collect()
}

pub(crate) fn compose_services(
    target: &runner::Target,
    args: &[&str],
) -> Result<Vec<String>, String> {
    let args: Vec<String> = args.iter().map(|value| value.to_string()).collect();
    let (success, output) = runner::capture_target_command(target, "docker", &args)?;
    if !success {
        return Err(format!(
            "读取服务列表失败（docker {}）：{}",
            args.join(" "),
            output.trim()
        ));
    }
    Ok(parse_service_names(&output))
}

/// 补齐未运行服务：以 docker-compose.yaml 为准，把缺失/停止的容器重新拉起。
///
/// 与 `docker compose start` 的区别：start 只能启动已存在的容器；容器被 `rm` 掉之后
/// 必须 `up -d <服务>` 才会重新创建。
#[tauri::command(async)]
pub fn ensure_services(
    state: State<'_, AppState>,
    deployment_id: String,
) -> Result<String, String> {
    let target = {
        let connection = state
            .db
            .lock()
            .map_err(|error| format!("数据库连接被占用: {error}"))?;
        runner::load_target(&connection, &deployment_id)?
    };
    ensure_services_for(&target)
}

pub(crate) fn ensure_services_for(target: &runner::Target) -> Result<String, String> {
    let declared = compose_services(target, &["compose", "config", "--services"])?;
    if declared.is_empty() {
        return Err("docker-compose.yaml 没有声明任何服务".to_string());
    }
    let running = compose_services(target, &["compose", "ps", "--services"])?;
    let missing = missing_services(&declared, &running);

    let mut transcript = format!(
        "声明服务 {}: {}\n运行中 {}: {}\n",
        declared.len(),
        declared.join(", "),
        running.len(),
        running.join(", "),
    );

    let drifted = match compose_config_json(target) {
        Ok(config_json) => {
            // compose 里 external 的网络必须预先存在，up -d 不会自动创建。
            for network in external_networks(&config_json).unwrap_or_default() {
                crate::deploy::ensure_docker_network(target, &network)?;
            }
            match detect_network_drift(target, &config_json) {
                Ok(drifted) => drifted,
                Err(error) => {
                    transcript.push_str(&format!("跳过网络一致性检查: {error}\n"));
                    Vec::new()
                }
            }
        }
        Err(error) => {
            // 旧版 compose 不支持这些输出格式时只补服务，跳过一致性检查。
            transcript.push_str(&format!("跳过网络一致性检查: {error}\n"));
            Vec::new()
        }
    };
    if !drifted.is_empty() {
        transcript.push_str(&format!(
            "网络与 docker-compose.yaml 不一致: {}\n（compose 的 up -d 不会迁移已存在容器，需要 --force-recreate）\n",
            drifted.join(", "),
        ));
    }

    // 按 compose 声明顺序合并「未运行」与「网络不一致」的服务。
    let targets: Vec<String> = declared
        .iter()
        .filter(|service| missing.contains(service) || drifted.contains(service))
        .cloned()
        .collect();

    if targets.is_empty() {
        transcript.push_str("所有服务都在运行，且网络与 compose 一致\n");
        return Ok(transcript);
    }

    let force = !drifted.is_empty();
    transcript.push_str(&format!(
        "{} {}: {}\n",
        if force { "重建" } else { "未运行" },
        targets.len(),
        targets.join(", "),
    ));

    let mut args = vec!["compose".to_string(), "up".to_string(), "-d".to_string()];
    if force {
        args.push("--force-recreate".to_string());
    }
    args.extend(targets.iter().cloned());
    transcript.push_str(&format!("$ docker {}\n", args.join(" ")));
    let (success, output) = runner::capture_target_command(target, "docker", &args)?;
    transcript.push_str(&output);
    if !success {
        return Err(format!(
            "补齐服务失败: {}\n{}",
            targets.join(", "),
            output.trim()
        ));
    }

    // 只有 php 被重建、而 nginx 没被重建时，才需要让 nginx 重新解析上游。
    let nginx_recreated = targets.iter().any(|service| service == "nginx");
    let php_started = targets.iter().any(|service| service == "php");
    if php_started && !nginx_recreated && declared.iter().any(|service| service == "nginx") {
        let (reloaded, reload_output) = runner::capture_target_command(
            target,
            "docker",
            &[
                "compose".to_string(),
                "exec".to_string(),
                "-T".to_string(),
                "nginx".to_string(),
                "nginx".to_string(),
                "-s".to_string(),
                "reload".to_string(),
            ],
        )?;
        transcript.push_str(&reload_output);
        if !reloaded {
            return Err(format!(
                "服务已补齐（{}），但 nginx 重载失败: {}",
                targets.join(", "),
                reload_output.trim()
            ));
        }
        transcript.push_str("nginx 已重载\n");
    }

    transcript.push_str(&format!("已补齐: {}\n", targets.join(", ")));
    Ok(transcript)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn finds_services_that_are_not_running() {
        let declared = owned(&["mysql", "nginx", "php", "redis"]);
        let running = owned(&["mysql", "nginx"]);
        assert_eq!(
            missing_services(&declared, &running),
            owned(&["php", "redis"])
        );
    }

    #[test]
    fn reports_nothing_when_all_services_run() {
        let declared = owned(&["mysql", "nginx", "php"]);
        assert!(missing_services(&declared, &declared).is_empty());
    }

    #[test]
    fn keeps_declared_order_and_ignores_extra_running() {
        let declared = owned(&["php", "nginx"]);
        let running = owned(&["nginx", "php", "mysql"]);
        assert!(missing_services(&declared, &running).is_empty());
    }

    fn config_json() -> &'static str {
        r#"{
            "name": "phalcon-admin",
            "networks": {"backend": {"name": "phalcon-shared", "external": true}},
            "services": {
                "mysql": {"networks": {"backend": null}},
                "nginx": {"networks": {"backend": null}},
                "php": {"networks": {"backend": null}},
                "redis": {"networks": {"backend": null}}
            }
        }"#
    }

    #[test]
    fn resolves_service_networks_from_compose_config() {
        let expected = expected_service_networks(config_json()).expect("config");
        assert_eq!(expected["php"], owned(&["phalcon-shared"]));
        assert_eq!(expected["mysql"], owned(&["phalcon-shared"]));
    }

    #[test]
    fn parses_compose_ps_networks() {
        let running = parse_service_networks(
            "mysql|boyu-mysql|phalcon-shared\nphp|boyu-php|phalcon-shared,other\n",
        );
        assert_eq!(running["mysql"], owned(&["phalcon-shared"]));
        assert_eq!(running["php"], owned(&["phalcon-shared", "other"]));
    }

    #[test]
    fn parses_service_names_and_ignores_compose_warnings() {
        let output = "mysql\nphp\nnginx\ntime=\"2026-12-09T07:42:52Z\" level=warning msg=\"version is obsolete\"\n";
        assert_eq!(parse_service_names(output), vec!["mysql", "php", "nginx"]);
    }

    #[test]
    fn extracts_json_after_compose_warnings() {
        let output = "time=\"2026-12-09T07:42:52Z\" level=warning msg=\"version is obsolete\"\n{\"services\":{}}\n";
        assert_eq!(extract_json_object(output), Some("{\"services\":{}}"));
    }

    #[test]
    fn detects_containers_left_on_old_network() {
        let expected = expected_service_networks(config_json()).expect("config");
        let running = parse_service_networks(
            "mysql|boyu-mysql|phalcon-admin_backend\nnginx|boyu-nginx|phalcon-admin_backend\n",
        );
        assert_eq!(
            network_drift(&expected, &running),
            owned(&["mysql", "nginx"])
        );
    }

    #[test]
    fn reports_no_drift_when_networks_match() {
        let expected = expected_service_networks(config_json()).expect("config");
        let running = parse_service_networks(
            "mysql|boyu-mysql|phalcon-shared\nphp|boyu-php|phalcon-shared\n",
        );
        assert!(network_drift(&expected, &running).is_empty());
    }

    #[test]
    fn lists_external_networks_to_create() {
        assert_eq!(
            external_networks(config_json()).expect("networks"),
            owned(&["phalcon-shared"])
        );
    }

    /// 真机验证：删掉容器后能被补回来。
    /// `cargo test --lib ensure_services_restarts_removed_container -- --ignored`
    #[test]
    #[ignore = "needs local docker compose + alpine image"]
    fn ensure_services_restarts_removed_container() {
        use std::process::Command;

        fn run(dir: &std::path::Path, args: &[&str]) -> String {
            let output = Command::new("docker")
                .current_dir(dir)
                .args(args)
                .output()
                .expect("start docker");
            assert!(
                output.status.success(),
                "docker {:?} failed:\n{}\n{}",
                args,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).to_string()
        }

        let dir = std::env::temp_dir().join(format!("phadmin-ensure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(
            dir.join("docker-compose.yaml"),
            "services:\n  keeper:\n    image: alpine:3.22\n    command: sleep 600\n  sleeper:\n    image: alpine:3.22\n    command: sleep 600\n",
        )
        .expect("compose file");

        run(&dir, &["compose", "up", "-d"]);
        run(&dir, &["compose", "rm", "-s", "-f", "sleeper"]);

        let target = runner::Target {
            remote_path: dir.to_string_lossy().to_string(),
            kind: "filesystem".to_string(),
            host: String::new(),
            port: 22,
            username: String::new(),
            key_path: String::new(),
            password: None,
            passphrase: None,
        };

        let transcript = ensure_services_for(&target).expect("ensure services");
        assert!(transcript.contains("未运行 1: sleeper"), "{transcript}");
        assert!(transcript.contains("已补齐: sleeper"), "{transcript}");
        let running = run(&dir, &["compose", "ps", "--services"]);
        assert!(
            running.lines().any(|line| line.trim() == "sleeper"),
            "{running}"
        );

        let again = ensure_services_for(&target).expect("ensure again");
        assert!(again.contains("所有服务都在运行"), "{again}");

        run(&dir, &["compose", "down", "-v"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
