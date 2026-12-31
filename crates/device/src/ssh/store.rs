//! SSH 设备注册表持久化：配置目录 ssh_hosts.json + known_hosts.json。
//!
//! 与 remotes_store 同构：进程内锁串行化 fs、损坏回退空、全量覆盖写。
//! 字段 serde 用 camelCase 与前端 TS `SshHost` 对齐（WS 线上 JSON 直通）。
//! 工作台密码由系统凭据库管理，旧 Password 仅用于兼容读取和本地录入。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// 进程内串行化所有 ssh_hosts.json / known_hosts.json 的 fs 访问。
static LOCK: Mutex<()> = Mutex::new(());

/// 认证方式（判别联合，线上 tag="type"、字段 camelCase——与前端 TS 对齐）。
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum SshAuthRecord {
    Key {
        key_path: String,
    },
    Agent,
    Auto {
        #[serde(default)]
        keys: Vec<String>,
        #[serde(default)]
        identities_only: bool,
    },
    Config {
        alias: String,
    },
    // Desktop enrollment leaves the pin empty until a verified save.
    Shared {
        credential_id: String,
        #[serde(default)]
        fingerprint: String,
    },
    Encrypted {
        key_path: String,
        credential_id: String,
        #[serde(default)]
        fingerprint: String,
    },
    Password {
        password: String,
    },
    Credential {
        credential_id: String,
        fingerprint: String,
    },
}

impl std::fmt::Debug for SshAuthRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(super::session::auth_label(self))
    }
}

/// 端点定义：设备上一个可打开的会话目标（v1 仅 shell）。
/// alias 由 set_alias_and_notify 的 ssh 分支写入（与串口别名同一入口）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SshEndpointRecord {
    pub name: String,
    pub r#type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SudoRef {
    pub id: String,
    pub fingerprint: String,
}

/// 一台 SSH 设备（注册表条目）。id 即复合键首段（devId）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SshHostRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    pub id: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    pub auth: SshAuthRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sudo: Option<SudoRef>,
    #[serde(
        default,
        rename = "allowLegacyMac",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub allow_legacy_mac: bool,
    #[serde(default)]
    pub endpoints: Vec<SshEndpointRecord>,
}

impl SshHostRecord {
    /// 展示名：昵称优先，回退 user@host。
    pub fn label(&self) -> String {
        self.nickname
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("{}@{}", self.username, self.host))
    }
}

/// 注册表兜底：端点缺失/为空时视作一个默认 shell（兼容手编文件与旧数据）。
pub fn ensure_default_endpoints(mut rec: SshHostRecord) -> SshHostRecord {
    if rec.endpoints.iter().all(|e| e.name.is_empty()) {
        rec.endpoints = vec![SshEndpointRecord {
            name: "shell".into(),
            r#type: "shell".into(),
            alias: None,
        }];
    }
    rec
}

fn hosts_file(dir: &Path) -> PathBuf {
    dir.join("ssh_hosts.json")
}

fn known_file(dir: &Path) -> PathBuf {
    dir.join("ssh_known_hosts.json")
}

/// 读 ssh_hosts.json（不存在/损坏 → 空）。
pub fn load() -> Vec<SshHostRecord> {
    let _g = LOCK.lock().expect("ssh store lock poisoned");
    crate::config::config_dir()
        .map(|d| {
            std::fs::read_to_string(hosts_file(&d))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default()
        })
        .unwrap_or_default()
}

pub(super) fn validate_file() -> Result<(), String> {
    let path = hosts_file(&crate::config::config_dir().ok_or("无法定位配置目录")?);
    match std::fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(bytes) if serde_json::from_slice::<Vec<SshHostRecord>>(&bytes).is_ok() => Ok(()),
        _ => Err("SSH 注册表损坏或不可读，拒绝覆盖".into()),
    }
}

/// 全量写 ssh_hosts.json（内存权威整张覆盖，前端 save 全量）。
pub fn save(list: &[SshHostRecord]) -> Result<(), String> {
    let _g = LOCK.lock().expect("ssh store lock poisoned");
    let dir = crate::config::config_dir().ok_or("无法定位配置目录")?;
    write_json(&hosts_file(&dir), list)
}

fn write_json(path: &Path, value: &(impl Serialize + ?Sized)) -> Result<(), String> {
    let json = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    let tmp = path.with_file_name(format!(".ssh-{}.tmp", uuid::Uuid::new_v4()));
    let result = std::fs::write(&tmp, json).and_then(|_| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result.map_err(|e| format!("写入 {} 失败: {e}", path.display()))
}

/// 在同一把存储锁内核验旧、新地址。只在用户确认后登记本次核验过的指纹。
pub(super) fn save_recovered(old: &SshHostRecord, fp: &str, new_host: &str) -> Result<(), String> {
    let _g = LOCK.lock().unwrap();
    let dir = crate::config::config_dir().ok_or("无法定位配置目录")?;
    let hosts = hosts_file(&dir);
    let known = known_file(&dir);
    let read = |path: &Path| std::fs::read(path).map_err(|e| format!("无法读取 {}: {e}", path.display()));
    let mut disk: Vec<SshHostRecord> = serde_json::from_slice(&read(&hosts)?).map_err(|_| "SSH 注册表损坏")?;
    if disk.iter().any(|r| r.id != old.id && r.host == new_host && r.port == old.port && r.username == old.username) {
        return Err("磁盘上已存在相同 SSH 连接".into());
    }
    let current = disk.iter_mut().find(|r| r.id == old.id).ok_or("SSH 连接已删除")?;
    if ensure_default_endpoints(current.clone()) != *old {
        return Err("磁盘上的 SSH 配置已变化，请重新加载".into());
    }
    current.host = new_host.to_owned();
    let mut pins: HashMap<String, String> = serde_json::from_slice(&read(&known)?).map_err(|_| "SSH 指纹表损坏")?;
    if pins.get(&known_host_key(&old.host, old.port)).map(String::as_str) != Some(fp) {
        return Err("原地址的主机指纹已变化，未保存".into());
    }
    let key = known_host_key(new_host, old.port);
    if let Some(existing) = pins.get(&key) {
        if existing != fp { return Err("新 IP 已登记其他主机指纹，未修改配置".into()); }
        return write_json(&hosts, &disk);
    }
    pins.insert(key.clone(), fp.into());
    write_json(&known, &pins)?;
    if let Err(error) = write_json(&hosts, &disk) {
        pins.remove(&key);
        write_json(&known, &pins).map_err(|e| format!("{error}；撤销新地址指纹失败：{e}"))?;
        return Err(error);
    }
    Ok(())
}

/// 已信任的服务器指纹表：`host:port` → `SHA256:...`（TOFU，见 session.rs）。
pub fn load_known_hosts() -> HashMap<String, String> {
    let _g = LOCK.lock().expect("ssh store lock poisoned");
    crate::config::config_dir()
        .map(|d| {
            std::fs::read_to_string(known_file(&d))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default()
        })
        .unwrap_or_default()
}

fn save_known_hosts(map: &HashMap<String, String>) -> Result<(), String> {
    let dir = crate::config::config_dir().ok_or("无法定位配置目录")?;
    let json = serde_json::to_string_pretty(map).map_err(|e| e.to_string())?;
    std::fs::write(known_file(&dir), json)
        .map_err(|e| format!("写入 ssh_known_hosts.json 失败: {e}"))
}

pub fn known_host_key(host: &str, port: u16) -> String {
    format!("{host}:{port}")
}

/// 查询已信任指纹（None = 首次连接）。
pub fn known_fingerprint(host: &str, port: u16) -> Option<String> {
    let _g = LOCK.lock().expect("ssh store lock poisoned");
    load_known_hosts_locked()
        .get(&known_host_key(host, port))
        .cloned()
}

/// First enrollment cannot silently replace an existing pin.
pub fn trust_first(host: &str, port: u16, fp: &str) -> Result<(), String> {
    let _g = LOCK.lock().unwrap();
    let mut map = load_known_hosts_locked();
    let key = known_host_key(host, port);
    if let Some(old) = map.get(&key) {
        return if old == fp {
            Ok(())
        } else {
            Err("主机指纹已变化".into())
        };
    }
    if !fp.starts_with("SHA256:") {
        return Err("无效指纹".into());
    }
    map.insert(key, fp.into());
    save_known_hosts(&map)
}

/// 记住指纹（TOFU 首连 / 显式信任）。
pub fn remember_fingerprint(host: &str, port: u16, fingerprint: &str) -> Result<(), String> {
    let _g = LOCK.lock().expect("ssh store lock poisoned");
    let mut map = load_known_hosts_locked();
    map.insert(known_host_key(host, port), fingerprint.to_string());
    save_known_hosts(&map)
}

fn load_known_hosts_locked() -> HashMap<String, String> {
    crate::config::config_dir()
        .map(|d| {
            std::fs::read_to_string(known_file(&d))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(id: &str, host: &str, auth: SshAuthRecord) -> SshHostRecord {
        SshHostRecord {
            mac: None,
            sudo: None,
            allow_legacy_mac: false,
            id: id.into(),
            host: host.into(),
            port: 22,
            username: "root".into(),
            nickname: None,
            auth,
            endpoints: vec![],
        }
    }

    /// 线上 JSON（前端 camelCase 口径）可无损反序列化——线协议契约。
    #[test]
    fn wire_camel_case_roundtrip() {
        let json = r#"{"id":"u1","host":"192.168.1.9","port":2222,"username":"pi","nickname":"网关","auth":{"type":"key","keyPath":"~/.ssh/id_ed25519"},"endpoints":[{"name":"shell","type":"shell","alias":"控制台"}]}"#;
        let r: SshHostRecord = serde_json::from_str(json).unwrap();
        assert_eq!(
            r.auth,
            SshAuthRecord::Key {
                key_path: "~/.ssh/id_ed25519".into()
            }
        );
        assert_eq!(r.endpoints[0].alias.as_deref(), Some("控制台"));
        let back = serde_json::to_string(&r).unwrap();
        assert!(back.contains("\"keyPath\""), "序列化保持 camelCase: {back}");
    }

    #[test]
    fn discovery_binding_is_desktop_only() {
        let mut record = rec("test", "node.local", SshAuthRecord::Agent);
        assert!(serde_json::to_value(&record).unwrap().get("mac").is_none());
        record.mac = Some("02:00:00:00:00:11".into());
        let saved: SshHostRecord =
            serde_json::from_value(serde_json::to_value(&record).unwrap()).unwrap();
        let desktop = crate::ssh::managed::desktop_summary(vec![saved.clone()]);
        assert_eq!(desktop[0].mac, record.mac);
        assert!(crate::ssh::managed::summary(vec![saved])[0].mac.is_none());
    }

    #[test]
    fn legacy_mac_is_opt_in_and_round_trips() {
        let mut record = rec("legacy", "example.test", SshAuthRecord::Agent);
        let saved = serde_json::to_value(&record).unwrap();
        assert!(saved.get("allowLegacyMac").is_none());
        assert!(
            !serde_json::from_value::<SshHostRecord>(saved)
                .unwrap()
                .allow_legacy_mac
        );
        record.allow_legacy_mac = true;
        let saved = serde_json::to_value(&record).unwrap();
        assert_eq!(saved["allowLegacyMac"], true);
        assert!(
            serde_json::from_value::<SshHostRecord>(saved)
                .unwrap()
                .allow_legacy_mac
        );
    }

    #[test]
    fn password_auth_shape() {
        let json = r#"{"id":"u2","host":"h","port":22,"username":"a","auth":{"type":"password","password":"pw"}}"#;
        let r: SshHostRecord = serde_json::from_str(json).unwrap();
        assert_eq!(
            r.auth,
            SshAuthRecord::Password {
                password: "pw".into()
            }
        );
        assert!(
            r.endpoints.is_empty(),
            "端点缺失走 ensure_default_endpoints 兜底"
        );
        let fixed = ensure_default_endpoints(r);
        assert_eq!(fixed.endpoints[0].name, "shell");
    }

    #[test]
    fn label_prefers_nickname() {
        let mut r = rec("u3", "10.0.0.5", SshAuthRecord::Agent);
        assert_eq!(r.label(), "root@10.0.0.5");
        r.nickname = Some("车间网关".into());
        assert_eq!(r.label(), "车间网关");
    }
}
