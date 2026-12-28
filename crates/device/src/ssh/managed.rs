//! Desktop registry boundary. Never serialize stored passwords to IPC or WS.
use super::{store, vault, SshAuthRecord as Auth, SshHostRecord as Host, SshManager};
use std::sync::Mutex;
use zeroize::Zeroizing;

pub(super) static EDIT: Mutex<()> = Mutex::new(());

fn same(a: &Host, b: &Host) -> bool {
    a.id == b.id && a.host == b.host && a.port == b.port && a.username == b.username
}

pub fn summary(mut hosts: Vec<Host>) -> Vec<Host> {
    for r in &mut hosts {
        if matches!(r.auth, Auth::Credential { .. } | Auth::Password { .. }) {
            r.auth = Auth::Password {
                password: String::new(),
            };
        }
    }
    hosts
}

fn discard(r: &Host) {
    if let Auth::Credential {
        credential_id,
        fingerprint,
    } = &r.auth
    {
        if vault::remove(r, fingerprint, credential_id).is_err() {
            tracing::warn!("无法删除旧 SSH 凭据，请检查 Windows 凭据管理器");
        }
    }
}

fn commit(old: &[Host], mut hosts: Vec<Host>, verified: Option<&str>) -> Result<Vec<Host>, String> {
    let mut fresh = Vec::new();
    let result = (|| {
        let mut ids = std::collections::HashSet::new();
        for r in &mut hosts {
            if r.id.is_empty() || !ids.insert(r.id.clone()) {
                return Err("设备 ID 无效或重复".into());
            }
            let previous = old.iter().find(|o| same(o, r));
            if matches!(r.auth, Auth::Credential { .. })
                && previous.is_none_or(|p| p.auth != r.auth)
            {
                return Err("禁止导入凭据引用".into());
            }
            match &mut r.auth {
                Auth::Password { password } if password.is_empty() => {
                    r.auth = previous
                        .filter(|p| matches!(p.auth, Auth::Credential { .. }))
                        .ok_or("请先核验主机指纹并设置登录密码")?
                        .auth
                        .clone();
                }
                Auth::Password { password } => {
                    let secret = Zeroizing::new(std::mem::take(password));
                    if let Some(fp) = verified {
                        store::trust_first(&r.host, r.port, fp)?
                    }
                    let fingerprint = vault::fingerprint(r)?;
                    if verified.is_some_and(|fp| fp != fingerprint) {
                        return Err("指纹已变化".into());
                    }
                    let credential_id = uuid::Uuid::new_v4().to_string();
                    r.auth = Auth::Credential {
                        credential_id: credential_id.clone(),
                        fingerprint: fingerprint.clone(),
                    };
                    fresh.push(r.clone());
                    vault::put(r, &fingerprint, &credential_id, &secret)?;
                }
                _ => {}
            }
        }
        store::save(&hosts)
    })();
    if let Err(err) = result {
        fresh.iter().for_each(discard);
        return Err(err);
    }
    for o in old {
        if !hosts.iter().any(|r| same(o, r) && o.auth == r.auth) {
            discard(o)
        }
        if !hosts.iter().any(|r| same(o, r)) {
            if let Ok(fp) = vault::fingerprint(o) {
                let _ = vault::remove(o, &fp, "sudo");
            }
        }
    }
    Ok(hosts)
}

pub(super) fn load() -> Vec<Host> {
    let _edit = EDIT.lock().unwrap();
    let hosts = store::load();
    if !hosts
        .iter()
        .any(|r| matches!(r.auth, Auth::Password { .. }))
    {
        return hosts;
    }
    match commit(&hosts, hosts.clone(), None) {
        Ok(saved) => saved,
        Err(_) => {
            tracing::error!("SSH 密码迁移失败，已禁用旧密码。检查凭据库和主机指纹");
            summary_legacy(hosts)
        }
    }
}

fn summary_legacy(mut hosts: Vec<Host>) -> Vec<Host> {
    for r in &mut hosts {
        if let Auth::Password { password } = &mut r.auth {
            use zeroize::Zeroize;
            password.zeroize();
        }
    }
    hosts
}

pub fn save(
    manager: &SshManager,
    hosts: Vec<Host>,
    desktop: bool,
    verified: Option<&str>,
) -> Result<(), String> {
    let _edit = EDIT.lock().unwrap();
    let old = manager.registry_snapshot();
    store::validate_file()?;
    if hosts
        .iter()
        .any(|r| matches!(r.auth, Auth::Credential { .. }))
    {
        return Err("管理接口不接受外部凭据引用".into());
    }
    if !desktop
        && (hosts
            .iter()
            .any(|r| matches!(r.auth, Auth::Password { .. } | Auth::Credential { .. }))
            || old.iter().any(|r| {
                matches!(r.auth, Auth::Password { .. } | Auth::Credential { .. })
                    || vault::sudo_configured(r)
            }))
    {
        return Err("含凭据的设备只能在本机主窗口管理".into());
    }
    if hosts
        .iter()
        .any(|r| matches!(&r.auth,Auth::Password{password} if !password.is_empty()))
        && verified.is_none()
    {
        return Err("请先确认登录主机指纹".into());
    }
    let saved = commit(&old, hosts, verified)?;
    manager.update_registry(saved);
    Ok(())
}
