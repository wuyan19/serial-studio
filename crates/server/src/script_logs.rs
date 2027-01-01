//! 脚本日志落盘:是否落盘(settings 开关)与落到哪(时间戳文件名)的策略唯一归属。
//!
//! core 只收 `Option<PathBuf>`(引擎层不感知配置目录/设置);ws/mcp/tauri 三个执行
//! 入口统一经 [`log_file_for`] 取路径,开关语义单一真相。文件不自动清理(用户自管,
//! 见 settings::script_log_to_disk 注释);目录经 UI「打开目录」或 [`dir`] 定位。

use crate::settings;
use std::path::PathBuf;

pub use device_service::log_path::{dir,run_log_path};

/// 开关开 → 生成本次运行的日志路径;关 → None。三个执行入口共用的唯一策略点,
/// 每次运行时读 settings(改动立即生效,无需重启,与 ws_host/port 语义不同)。
pub fn log_file_for(port: &str, script_name: Option<&str>) -> Option<PathBuf> {
    if settings::load().script_log_to_disk {
        run_log_path(port, script_name)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// 开关关 → None(默认);开关开 → Some。与 mcp.rs 脚本库测试共用同一
    /// SERIAL_STUDIO_CONFIG_DIR 目录(全程 set 同一路径,幂等,不在测试间来回切换环境变量;
    /// settings.json 与 scripts.json 文件名不同,互不踩)。生产环境不设此变量。
    /// ⚠ 勿让共用此目录的测试走 create_state():它会经 instance_id() 在 settings.json
    /// 缺 instance_id 时回写整个文件,与本测试的写/断言并发互踩。现有测试均用手搓
    /// make_state(不经 instance_id),保持这一约定。
    #[test]
    fn log_file_for_follows_toggle() {
        let dir = std::env::temp_dir().join("ss-mcp-test-scripts");
        std::env::set_var(crate::config::CONFIG_DIR_ENV, &dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 关(默认/文件缺失)
        std::fs::write(dir.join("settings.json"), "{}").unwrap();
        assert!(log_file_for("COM5", None).is_none(), "开关关应返 None");
        // 开
        std::fs::write(dir.join("settings.json"), r#"{"script_log_to_disk":true}"#).unwrap();
        assert!(log_file_for("COM5", None).is_some(), "开关开应返路径");
    }
}
