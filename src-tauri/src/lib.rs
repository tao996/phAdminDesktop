mod audit;
mod cli;
mod commands;
mod config_apply;
mod database;
mod db;
mod db_ops;
mod deploy;
mod deploy_context;
mod diagnostic_tools;
mod diagnostics;
mod env_vars;
mod environment;
mod ftp_browser;
mod hash;
mod host_nginx;
mod lock;
mod mcp;
mod mcp_setup;
mod models;
mod plan;
mod plan_commands;
mod project_create;
mod project_ops;
mod redact;
mod release;
mod render;
mod runner;
mod secrets;
mod services;
mod templates;

use std::collections::{HashMap, HashSet};
use std::process::Child;
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use tauri::Manager;

pub struct AppState {
    pub db: Mutex<Connection>,
    pub runs: Mutex<HashMap<String, Arc<Mutex<Child>>>>,
    pub canceled: Mutex<HashSet<String>>,
    pub syncs: Mutex<HashSet<String>>,
    pub secrets: Arc<dyn secrets::SecretStore>,
    pub tunnels: Mutex<HashMap<String, project_ops::Tunnel>>,
}

impl AppState {
    /// GUI 与 CLI 共用同一套进程状态；锁和任务队列仍在进程内，
    /// 跨进程互斥由 SQLite 的 deployment 锁负责。
    pub fn new(connection: Connection) -> Self {
        Self {
            db: Mutex::new(connection),
            runs: Mutex::new(HashMap::new()),
            canceled: Mutex::new(HashSet::new()),
            syncs: Mutex::new(HashSet::new()),
            secrets: secrets::system_store(),
            tunnels: Mutex::new(HashMap::new()),
        }
    }
}

/// 控制台诊断入口，供 phadmin-cli 复用同一套数据库/SSH/脱敏逻辑。
pub fn cli_run() -> Result<(), String> {
    cli::run()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            #[cfg(target_os = "windows")]
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.with_webview(|webview| unsafe {
                    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Settings;
                    if let Ok(core) = webview.controller().CoreWebView2()
                        && let Ok(settings) = core.Settings()
                    {
                        let settings: ICoreWebView2Settings = settings;
                        let _ = settings.SetAreDefaultContextMenusEnabled(false);
                    }
                });
            }

            let data_dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data_dir)?;
            let connection = db::open(&data_dir.join("phadmin.db"))?;
            app.manage(AppState::new(connection));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::load_workspace,
            commands::load_deployment_config,
            commands::latest_release,
            commands::create_server,
            project_create::create_project,
            project_create::get_project_config,
            project_create::update_project,
            commands::get_server_config,
            commands::update_server,
            commands::count_server_references,
            commands::delete_server,
            templates::list_templates,
            templates::get_template,
            templates::save_template,
            templates::reset_template,
            render::preview_template,
            render::preview_project_files,
            render::save_project_file,
            render::reset_project_file,
            commands::open_app_data_dir,
            commands::get_local_repo_path,
            commands::set_local_repo_path,
            commands::set_deployment_status,
            commands::recreate_service,
            services::containers::ensure_services,
            commands::upload_project_file,
            commands::read_remote_project_file,
            ftp_browser::list_local_ftp_dir,
            ftp_browser::list_remote_ftp_dir,
            ftp_browser::upload_ftp_entry,
            ftp_browser::download_ftp_entry,
            ftp_browser::delete_ftp_entry,
            commands::list_application_logs,
            commands::read_application_log,
            commands::prune_application_logs,
            diagnostics::collect_diagnostics,
            diagnostic_tools::diagnostic_cli_info,
            diagnostic_tools::diagnostic_cli_status,
            diagnostic_tools::install_diagnostic_cli,
            diagnostic_tools::add_diagnostic_cli_to_path,
            diagnostic_tools::write_export_file,
            mcp_setup::mcp_client_setup,
            mcp_setup::mcp_self_check,
            env_vars::list_env_vars,
            env_vars::set_env_var,
            env_vars::delete_env_var,
            commands::sync_git_item,
            commands::sync_bundle_item,
            commands::sync_ftp_item,
            render::render_config_preview,
            render::render_nginx_preview,
            render::render_compose_preview,
            render::render_config_php_preview,
            render::write_generated_config,
            render::generated_config_status,
            render::open_generated_dir,
            config_apply::apply_generated_config,
            config_apply::remote_config_status,
            config_apply::list_config_backups,
            config_apply::restore_config_backup,
            config_apply::prepare_runtime_assets,
            config_apply::prune_config_backups,
            database::backup_database,
            database::download_database_backup,
            database::list_database_backups,
            database::restore_database_backup,
            db_ops::migrate_database,
            db_ops::migration_status,
            db_ops::seed_database,
            db_ops::open_seed_directory,
            db_ops::install_backup_cron,
            db_ops::remove_backup_cron,
            db_ops::list_remote_backups,
            host_nginx::publish_nginx_config,
            host_nginx::remove_nginx_config,
            host_nginx::reload_host_nginx,
            host_nginx::read_nginx_log,
            host_nginx::check_server,
            environment::detect_environment,
            environment::load_environment,
            host_nginx::enable_ssl,
            project_ops::reset_project,
            project_ops::generate_git_deploy_key,
            project_ops::start_ssh_tunnel,
            project_ops::stop_ssh_tunnel,
            project_ops::list_ssh_tunnels,
            project_ops::start_phpmyadmin,
            project_ops::stop_phpmyadmin,
            project_ops::load_phpmyadmin,
            commands::list_runs,
            commands::list_deploy_runs,
            commands::read_run_log,
            plan_commands::list_plans,
            plan_commands::list_audit_events,
            plan_commands::list_deploy_policies,
            plan_commands::save_deploy_policy,
            plan_commands::create_rollback_plan,
            plan_commands::approve_plan,
            plan_commands::reject_plan,
            plan_commands::apply_plan,
            deploy::start_deploy,
            deploy::preview_deploy_plan,
            runner::run_command,
            runner::cancel_run,
            runner::get_containers
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
