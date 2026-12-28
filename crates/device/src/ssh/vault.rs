//! Device-specific login and sudo compatibility, plus explicit desktop migration.
use super::{store, SshHostRecord};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

const UNAVAILABLE: &str = "凭据不存在、绑定已变更或系统凭据库不可用";
pub(crate) fn target(r: &SshHostRecord, fp: &str, purpose: &str) -> String {
    let binding = serde_json::to_vec(&(&r.id, &r.host, r.port, &r.username, fp, purpose)).unwrap();
    format!("SerialStudio/ssh/{:x}", Sha256::digest(binding))
}

pub(crate) fn fingerprint(r: &SshHostRecord) -> Result<String, String> {
    store::known_fingerprint(&r.host, r.port)
        .ok_or_else(|| "请先测试连接并确认主机指纹，再保存密码".into())
}

pub(crate) fn read(
    r: &SshHostRecord,
    fp: &str,
    purpose: &str,
) -> Result<Zeroizing<String>, String> {
    backend::read(&target(r, fp, purpose))
}
pub(crate) fn put(r: &SshHostRecord, fp: &str, purpose: &str, value: &str) -> Result<(), String> {
    if value.is_empty() || value.contains(['\r', '\n', '\0']) || value.len() > 2560 {
        return Err("密码为空、过长或含控制符".into());
    }
    let key = target(r, fp, purpose);
    backend::put(&key, value, false)?;
    if backend::read(&key)?.as_str() != value {
        return Err(UNAVAILABLE.into());
    }
    Ok(())
}
pub(crate) fn remove(r: &SshHostRecord, fp: &str, purpose: &str) -> Result<(), String> {
    backend::remove(&target(r, fp, purpose))
}
pub fn sudo_configured(r: &SshHostRecord) -> bool {
    fingerprint(r).is_ok_and(|fp| read(r, &fp, "sudo").is_ok())
}
pub fn set_sudo(r: &SshHostRecord, expected: &str, password: Option<String>) -> Result<(), String> {
    let secret = password.map(Zeroizing::new);
    let fp = fingerprint(r)?;
    if fp != expected {
        return Err("指纹已变更".into());
    }
    match secret {
        Some(s) => put(r, &fp, "sudo", &s),
        None => remove(r, &fp, "sudo"),
    }
}

/// Short-lived test enrollment. Never persist this credential across Windows logon sessions.
#[cfg(windows)]
pub fn temporary_sudo(r: &SshHostRecord, fp: &str, value: &str) -> Result<impl Drop, String> {
    struct Cleanup(String);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = backend::remove(&self.0);
        }
    }
    if uuid::Uuid::parse_str(&r.id).is_err()
        || fingerprint(r)? != fp
        || value.is_empty()
        || value.contains(['\n', '\r', '\0'])
    {
        return Err("临时凭据无效".into());
    }
    let key = target(r, fp, "sudo");
    if backend::read(&key).is_ok() {
        return Err("禁止覆盖已有凭据".into());
    }
    backend::put(&key, value, true)?;
    Ok(Cleanup(key))
}

use ss_credentials::vault as backend;

/// Explicit desktop opt-in. Never expand the scope of an existing device credential in place.
pub fn copy_to_global(
    r: &SshHostRecord,
    expected: &str,
    source: &str,
    name: String,
) -> Result<(), String> {
    let fp = fingerprint(r)?;
    if fp != expected {
        return Err("主机指纹已变化".into());
    }
    let purpose = match (source, &r.auth) {
        ("sudo", _) => "sudo",
        (
            "login",
            super::SshAuthRecord::Credential {
                fingerprint,
                credential_id,
            },
        ) if fingerprint == &fp => credential_id.as_str(),
        _ => return Err("没有可复制的凭据".into()),
    };
    let mut value = read(r, &fp, purpose)?;
    let secret = ss_credentials::SensitiveInput::new(std::mem::take(&mut value))?;
    let registry =
        ss_credentials::Registry::new(crate::config::config_dir().ok_or("配置目录不可用")?);
    registry.save(None, name, String::new(), true, Some(&secret))?;
    Ok(())
}
