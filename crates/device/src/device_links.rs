//! Desktop inventory only. References do not change routing, trust or access.
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fs, path::Path, sync::Mutex};

static LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Device {
    pub id: String,
    pub name: String,
    #[serde(
        default,
        rename = "primaryHost",
        skip_serializing_if = "Option::is_none"
    )]
    pub primary_host: Option<String>,
    #[serde(default, rename = "alternateHosts")]
    pub alternate_hosts: Vec<String>,
    pub members: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Inventory {
    version: u32,
    devices: Vec<Device>,
}

fn normalized(host: &str) -> String {
    let value = host.trim().trim_end_matches('.');
    value
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|_| value.to_ascii_lowercase())
}

fn validate(devices: &[Device]) -> Result<(), String> {
    let mut ids = HashSet::new();
    let mut members = HashSet::new();
    for d in devices {
        if uuid::Uuid::parse_str(&d.id).is_err() || !ids.insert(&d.id) {
            return Err("设备标识无效或重复".into());
        }
        if d.name.trim().is_empty()
            || d.name.chars().count() > 256
            || d.name.chars().any(char::is_control)
            || d.members.is_empty()
        {
            return Err("请填写设备名称并至少选择一条连接".into());
        }
        if let Some(primary) = &d.primary_host {
            let mut names = HashSet::new();
            for host in std::iter::once(primary).chain(&d.alternate_hosts) {
                let name = normalized(host);
                if name.is_empty()
                    || name.len() > 255
                    || name
                        .chars()
                        .any(|c| c.is_whitespace() || c.is_control() || "/@?#".contains(c))
                    || !names.insert(name)
                {
                    return Err("设备地址无效或重复".into());
                }
            }
            if d.members
                .iter()
                .filter(|k| k.starts_with("service:"))
                .count()
                > 1
            {
                return Err("一台设备最多使用一个远程服务".into());
            }
        } else if !d.alternate_hosts.is_empty() {
            return Err("缺少主地址".into());
        }
        for key in &d.members {
            if !matches!(key.split_once(':'), Some(("ssh" | "service", id)) if !id.trim().is_empty())
                || !members.insert(key)
            {
                return Err("连接标识无效或已归属其他设备".into());
            }
        }
    }
    Ok(())
}

fn read(path: &Path) -> Result<Vec<Device>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(_) => return Err("读取设备关联失败".into()),
    };
    let inventory: Inventory = serde_json::from_slice(&bytes).map_err(|_| "设备关联文件已损坏")?;
    if !matches!(inventory.version, 1 | 2)
        || (inventory.version == 1 && inventory.devices.iter().any(|d| d.primary_host.is_some()))
    {
        return Err("不支持此设备关联文件版本".into());
    }
    validate(&inventory.devices)?;
    Ok(inventory.devices)
}

fn write(path: &Path, devices: Vec<Device>) -> Result<(), String> {
    validate(&devices)?;
    let old = read(path)?;
    for d in &devices {
        // Unreviewed v1 entries may shrink or have a service ID adopted during handshake.
        let previous = old.iter().find(|o| o.id == d.id);
        if d.primary_host.is_none()
            && !previous.is_some_and(|o| {
                o.primary_host.is_none()
                    && d.members.len() <= o.members.len()
                    && d.members
                        .iter()
                        .filter(|k| k.starts_with("ssh:"))
                        .all(|k| o.members.contains(k))
            })
        {
            return Err("请先确认设备主地址".into());
        }
    }
    if path.exists() {
        let raw = fs::read(path).map_err(|_| "读取旧清单失败")?;
        if serde_json::from_slice::<Inventory>(&raw)
            .map_err(|_| "读取旧清单失败")?
            .version
            == 1
        {
            let backup = path.with_extension("v1.bak");
            if backup.exists() {
                if fs::read(backup).ok().as_ref() != Some(&raw) {
                    return Err("旧清单备份冲突".into());
                }
            } else {
                fs::write(backup, raw).map_err(|_| "备份旧清单失败")?;
            }
        }
    }
    let data = serde_json::to_vec_pretty(&Inventory {
        version: 2,
        devices,
    })
    .map_err(|_| "无法编码设备关联")?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, data)
        .and_then(|_| fs::rename(&tmp, path))
        .map_err(|_| "保存设备关联失败".into())
}

pub fn load() -> Result<Vec<Device>, String> {
    let _guard = LOCK.lock().unwrap();
    read(
        &crate::config::config_dir()
            .ok_or("无法定位配置目录")?
            .join("device-links.json"),
    )
}

pub fn save(devices: Vec<Device>) -> Result<(), String> {
    let _guard = LOCK.lock().unwrap();
    let path = crate::config::config_dir()
        .ok_or("无法定位配置目录")?
        .join("device-links.json");
    let old = read(&path)?;
    let mut hosts = std::collections::HashMap::new();
    for h in crate::ssh::store::load() {
        hosts.insert(format!("ssh:{}", h.id), h.host);
    }
    for r in crate::remotes_store::load() {
        hosts.insert(format!("service:{}", r.id), r.host);
    }
    for d in &devices {
        let Some(primary) = &d.primary_host else {
            continue;
        };
        if old.contains(d) {
            continue;
        }
        for key in &d.members {
            if let Some(host) = hosts.get(key) {
                if !std::iter::once(primary)
                    .chain(&d.alternate_hosts)
                    .any(|a| normalized(a) == normalized(host))
                {
                    return Err("连接地址不属于此设备，请核对同机地址".into());
                }
            } else if !old.iter().any(|o| o.id == d.id && o.members.contains(key)) {
                return Err("连接尚未保存，请刷新后重试".into());
            }
        }
    }
    write(&path, devices)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn migrate_only_on_write() {
        let path = std::env::temp_dir().join(format!("{}.json", uuid::Uuid::new_v4()));
        let raw = r#"{"version":1,"devices":[{"id":"00000000-0000-0000-0000-000000000000","name":"lab","members":["service:a","service:b"]}]}"#;
        fs::write(&path, raw).unwrap();
        let mut list = read(&path).unwrap();
        let backup = path.with_extension("v1.bak");
        assert!(!backup.exists());
        list[0].primary_host = Some("Eddie.local.".into());
        assert!(write(&path, list.clone()).is_err());
        list[0].members.pop();
        list[0].alternate_hosts.push("eddie.local".into());
        assert!(write(&path, list.clone()).is_err());
        list[0].alternate_hosts.clear();
        write(&path, list.clone()).unwrap();
        assert_eq!(read(&path).unwrap(), list);
        assert_eq!(fs::read_to_string(&backup).unwrap(), raw);
        fs::remove_file(backup).unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn links_are_optional_typed_and_exclusive() {
        let path = std::env::temp_dir().join(format!("{}.json", uuid::Uuid::new_v4()));
        assert!(read(&path).unwrap().is_empty());
        let d = Device {
            id: uuid::Uuid::new_v4().to_string(),
            name: "Eddie".into(),
            primary_host: Some("eddie.local".into()),
            alternate_hosts: vec![],
            members: vec!["ssh:a".into(), "service:a".into()],
        };
        write(&path, vec![d.clone()]).unwrap();
        let mut other = d.clone();
        other.id = uuid::Uuid::new_v4().to_string();
        assert!(write(&path, vec![d.clone(), other]).is_err());
        assert_eq!(read(&path).unwrap(), vec![d]);
        for invalid in [
            r#"{"version":3,"devices":[]}"#,
            r#"{"version":1,"devices":[{"id":"00000000-0000-0000-0000-000000000000","name":"a","members":["ssh:a"],"password":"forbidden"}]}"#,
            "{",
        ] {
            fs::write(&path, invalid).unwrap();
            assert!(read(&path).is_err());
        }
        fs::remove_file(path).unwrap();
    }
}
