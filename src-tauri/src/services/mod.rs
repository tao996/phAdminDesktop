//! 可被 GUI（Tauri command）与 CLI 共用的服务层。
//!
//! 这里不依赖 Tauri 类型；命令层只做参数校验、路径解析和结果转换。

pub mod config;
pub mod containers;
pub mod database;
pub mod deploy;
pub mod local_database;
pub mod notify;
pub mod policy;
pub mod sync;
