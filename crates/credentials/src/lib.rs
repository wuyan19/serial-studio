//! Device-independent password registry. Only public metadata goes to disk.
pub mod vault;
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf, sync::Mutex};
use uuid::Uuid;
use zeroize::Zeroizing;

pub struct SensitiveInput(Zeroizing<String>);
impl std::fmt::Debug for SensitiveInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}
impl SensitiveInput {
    pub fn new(value: String) -> Result<Self, String> {
        Self::checked(Zeroizing::new(value))
    }
    fn checked(s: Zeroizing<String>) -> Result<Self, String> {
        if s.is_empty() || s.len() > 2560 || s.chars().any(char::is_control) {
            return Err("密码为空、过长或包含控制符".into());
        }
        Ok(Self(s))
    }
    pub fn into_protected(self) -> Zeroizing<String> {
        self.0
    }
}
fn confirm() -> bool {
    true
}
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    Interactive,
    Login,
    Sudo,
    KeyPassphrase,
}

fn original_purposes() -> Vec<Purpose> {
    vec![Purpose::Interactive]
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Credential {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default = "confirm")]
    pub require_confirmation: bool,
    #[serde(default)]
    pub purposes: Vec<Purpose>,
}
impl Credential {
    fn key(&self) -> Result<String, String> {
        let id = Uuid::parse_str(&self.id).map_err(|_| "凭据 ID 无效")?;
        Ok(format!("SerialStudio/credentials/{id}"))
    }
}
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnverifiedPolicy {
    pub allow_list: bool,
    pub allow_auto: bool,
}

#[derive(Serialize, Deserialize)]
struct Index {
    version: u32,
    credentials: Vec<Credential>,
    #[serde(default)]
    unverified: UnverifiedPolicy,
}
pub struct Registry(PathBuf);
static EDIT: Mutex<()> = Mutex::new(());
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && name.len() <= 128
        && !name.chars().any(char::is_control)
}
impl Registry {
    pub fn new(dir: PathBuf) -> Self {
        Self(dir.join("credentials.json"))
    }
    pub fn list(&self) -> Result<Vec<Credential>, String> {
        Ok(self.index()?.credentials)
    }
    pub fn snapshot(&self) -> Result<(Vec<Credential>, UnverifiedPolicy), String> {
        let index = self.index()?;
        Ok((index.credentials, index.unverified))
    }
    pub fn set_policy(&self, policy: UnverifiedPolicy) -> Result<(), String> {
        let _lock = EDIT.lock().unwrap();
        let mut index = self.index()?;
        index.unverified = policy;
        self.write_index(index)
    }
    fn index(&self) -> Result<Index, String> {
        match fs::read(&self.0) {
            Ok(raw) => {
                let mut i: Index = serde_json::from_slice(&raw).map_err(|_| "密码目录损坏")?;
                if i.version == 1 {
                    for row in &mut i.credentials {
                        row.purposes = original_purposes();
                    }
                } else if i.version != 2 || i.credentials.iter().any(|row| row.purposes.is_empty())
                {
                    return Err("不支持的密码目录版本".into());
                }
                Ok(i)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Index {
                version: 2,
                credentials: vec![],
                unverified: Default::default(),
            }),
            Err(_) => Err("无法读取密码目录".into()),
        }
    }
    fn write_index(&self, mut index: Index) -> Result<(), String> {
        // Old binaries must reject SSH-only entries instead of treating them as interactive.
        index.version = 2;
        let tmp = self.0.with_extension(Uuid::new_v4().to_string());
        let bytes = serde_json::to_vec_pretty(&index).unwrap();
        if fs::write(&tmp, bytes)
            .and_then(|_| fs::rename(&tmp, &self.0))
            .is_err()
        {
            let _ = fs::remove_file(tmp);
            return Err("无法更新密码目录".into());
        }
        Ok(())
    }
    pub fn save(
        &self,
        id: Option<&str>,
        name: String,
        description: String,
        require_confirmation: bool,
        secret: Option<&SensitiveInput>,
    ) -> Result<Credential, String> {
        self.save_for(id, name, description, require_confirmation, secret, None)
    }
    pub fn save_for(
        &self,
        id: Option<&str>,
        name: String,
        description: String,
        require_confirmation: bool,
        secret: Option<&SensitiveInput>,
        purposes: Option<Vec<Purpose>>,
    ) -> Result<Credential, String> {
        let _lock = EDIT.lock().unwrap();
        if purposes.as_ref().is_some_and(Vec::is_empty) {
            return Err("请选择至少一个用途".into());
        }
        if !valid_name(&name)
            || description.len() > 512
            || description.chars().any(char::is_control)
        {
            return Err("名称或说明无效".into());
        }
        let mut index = self.index()?;
        let rows = &mut index.credentials;
        if rows
            .iter()
            .any(|c| c.name == name && Some(c.id.as_str()) != id)
        {
            return Err("名称已存在".into());
        }
        let old = match id {
            Some(id) => Some(
                rows.iter()
                    .find(|c| c.id == id)
                    .ok_or("密码已删除")?
                    .clone(),
            ),
            None if secret.is_none() => return Err("缺少密码".into()),
            None => None,
        };
        let row = Credential {
            purposes: purposes.unwrap_or_else(|| {
                old.as_ref()
                    .map(|r| r.purposes.clone())
                    .unwrap_or_else(original_purposes)
            }),
            id: id
                .map(str::to_owned)
                .unwrap_or_else(|| Uuid::new_v4().to_string()),
            name,
            description,
            require_confirmation,
        };
        let key = row.key()?;
        let backup = if secret.is_some() && old.is_some() {
            Some(vault::read(&key)?)
        } else {
            None
        };
        if let Some(s) = secret {
            vault::put(&key, &s.0, false)?
        }
        rows.retain(|c| c.id != row.id);
        rows.push(row.clone());
        if let Err(e) = self.write_index(index) {
            if let Some(previous) = backup {
                vault::put(&key, &previous, false)?
            } else if old.is_none() {
                vault::remove(&key)?
            }
            return Err(e);
        }
        Ok(row)
    }
    pub fn delete(&self, id: &str) -> Result<(), String> {
        let _lock = EDIT.lock().unwrap();
        let mut index = self.index()?;
        let rows = &mut index.credentials;
        let row = rows
            .iter()
            .find(|r| r.id == id)
            .ok_or("密码不存在")?
            .clone();
        let key = row.key()?;
        let backup = vault::read(&key)?;
        vault::remove(&key)?;
        rows.retain(|r| r.id != id);
        if let Err(e) = self.write_index(index) {
            vault::put(&key, &backup, false)?;
            return Err(e);
        }
        Ok(())
    }
    pub fn permitted(&self, id: &str, purpose: Purpose) -> Result<Credential, String> {
        self.list()?
            .into_iter()
            .find(|r| r.id == id && r.purposes.contains(&purpose))
            .ok_or_else(|| "密码不可用或未授权此用途".into())
    }
    pub fn resolve_for(&self, id: &str, purpose: Purpose) -> Result<SensitiveInput, String> {
        let row = self.permitted(id, purpose)?;
        self.resolve_checked(&row)
    }
    pub fn resolve(&self, row: &Credential) -> Result<SensitiveInput, String> {
        if !row.purposes.contains(&Purpose::Interactive) {
            return Err("未授权交互代填".into());
        }
        self.resolve_checked(row)
    }
    fn resolve_checked(&self, row: &Credential) -> Result<SensitiveInput, String> {
        let _lock = EDIT.lock().unwrap();
        if !self.list()?.contains(row) {
            return Err("凭据已变化".into());
        }
        SensitiveInput::checked(vault::read(&row.key()?)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_index_defaults_to_private_and_policy_round_trips() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let registry = Registry::new(dir.clone());
        fs::write(&registry.0, br#"{"version":1,"credentials":[{"id":"old","name":"example","description":"","require_confirmation":false}]}"#).unwrap();
        let (_, policy) = registry.snapshot().unwrap();
        assert!(!policy.allow_list && !policy.allow_auto);
        let old = registry.permitted("old", Purpose::Interactive).unwrap();
        assert!(!old.require_confirmation);
        assert!(registry.permitted("old", Purpose::Login).is_err());
        registry
            .set_policy(UnverifiedPolicy {
                allow_auto: true,
                allow_list: false,
            })
            .unwrap();
        let (_, policy) = Registry::new(dir.clone()).snapshot().unwrap();
        assert!(!policy.allow_list && policy.allow_auto);
        assert_eq!(registry.index().unwrap().version, 2);
        fs::write(
            &registry.0,
            br#"{"version":2,"credentials":[{"id":"bad","name":"example","description":""}]}"#,
        )
        .unwrap();
        assert!(registry.list().is_err());
        fs::remove_file(registry.0).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
