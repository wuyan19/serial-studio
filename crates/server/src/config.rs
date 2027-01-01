//! SS 宿主目录选择。DR 有独立的旧目录回退规则。
pub use ss_device::config::{config_dir, Storage, CONFIG_DIR_ENV};

pub fn studio() -> Result<Storage, String> {
    let dir = std::env::var_os(CONFIG_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| dirs::config_dir().map(|base| base.join("serial-studio")))
        .ok_or("无法定位配置目录")?;
    Storage::open(dir)
}
