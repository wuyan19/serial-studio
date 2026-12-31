//! Desktop registry boundary. Never serialize stored passwords to IPC or WS.
use super::{store, vault, SshAuthRecord as Auth, SshHostRecord as Host, SshManager};
use std::sync::Mutex;
use zeroize::Zeroizing;

pub(super) static EDIT: Mutex<()> = Mutex::new(());

fn same(a: &Host, b: &Host) -> bool {
    a.id == b.id && a.host == b.host && a.port == b.port && a.username == b.username
}

pub fn local_only(r: &Host) -> bool {
    r.sudo.is_some() || !matches!(r.auth, Auth::Key { .. } | Auth::Agent)
}
pub fn summary(mut hosts: Vec<Host>) -> Vec<Host> {
    for r in &mut hosts {
        r.mac = None;
        r.sudo = None;
        match r.auth {
            Auth::Shared { .. } | Auth::Encrypted { .. } => {
                r.auth = Auth::Password {
                    password: String::new(),
                }
            }
            Auth::Config { .. } | Auth::Auto { .. } => r.auth = Auth::Agent,
            _ => {}
        }
    }
    desktop_summary(hosts)
}
pub fn desktop_summary(mut hosts: Vec<Host>) -> Vec<Host> {
    for r in &mut hosts {
        if matches!(r.auth, Auth::Credential { .. } | Auth::Password { .. }) {
            r.auth = Auth::Password {
                password: String::new(),
            };
        }
    }
    hosts
}

/// Test a desktop draft without modifying the registry, vault, trust store or session pool.
/// A returned fingerprint requires a separate, explicit one-time confirmation.
pub async fn test_draft(
    manager: &SshManager,
    mut draft: Host,
    verified: Option<String>,
) -> Result<Option<String>, String> {
    if draft.host.trim().is_empty() || draft.username.trim().is_empty() || draft.port == 0 {
        return Err("请填写主机、端口和用户名".into());
    }
    let hosts = manager.registry_snapshot();
    let previous = hosts.iter().find(|h| same(h, &draft));
    let unchanged = previous.is_some_and(|h| h.auth == draft.auth);
    match &mut draft.auth {
        Auth::Password { password } if password.is_empty() => {
            draft.auth = previous
                .filter(|h| matches!(h.auth, Auth::Credential { .. }))
                .ok_or("仅可在原设备上使用旧版密码")?
                .auth.clone();
        }
        Auth::Credential { .. } | Auth::Password { .. } => {
            return Err("请选择密码管理中的登录密码".into());
        }
        Auth::Shared { fingerprint, .. } | Auth::Encrypted { fingerprint, .. } if !unchanged => {
            // Never accept a draft's self-reported credential binding.
            let Some(fp) = &verified else {
                let seen = super::session::probe_key(&draft).await?;
                if store::known_fingerprint(&draft.host, draft.port).is_some_and(|old| old != seen) {
                    return Err("主机指纹已变化，已停止测试，请核对主机身份".into());
                }
                return Ok(Some(seen));
            };
            fingerprint.clone_from(fp);
        }
        _ => {}
    }
    super::session::test_draft(&draft, verified.as_deref()).await
}

fn discard(r: &Host) {
    if let Auth::Credential {
        credential_id,
        fingerprint,
    } = &r.auth
    {
        if vault::remove(r, fingerprint, credential_id).is_err() {
            tracing::warn!("无法删除旧 SSH 凭据，请检查系统凭据库");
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
            if r.sudo.is_some() && previous.and_then(|p| p.sudo.as_ref()) != r.sudo.as_ref() {
                let binding = r.sudo.as_mut().unwrap();
                vault::registry()?.permitted(&binding.id, ss_credentials::Purpose::Sudo)?;
                let fp = verified.ok_or("请先核验 sudo 主机指纹")?;
                store::trust_first(&r.host, r.port, fp)?;
                binding.fingerprint = fp.to_owned();
            }
            if previous.is_none_or(|p| p.auth != r.auth) {
                use ss_credentials::Purpose;
                match &r.auth {
                    Auth::Config { alias } => {
                        super::profile::checked(alias, r)?;
                    }
                    Auth::Shared { credential_id, .. } | Auth::Encrypted { credential_id, .. } => {
                        let purpose = if matches!(r.auth, Auth::Shared { .. }) {
                            Purpose::Login
                        } else {
                            Purpose::KeyPassphrase
                        };
                        vault::registry()?.permitted(credential_id, purpose)?;
                        let fp = verified.ok_or("请先核验主机指纹")?;
                        store::trust_first(&r.host, r.port, fp)?;
                        if vault::fingerprint(r)? != fp {
                            return Err("指纹已变更".into());
                        }
                        if let Auth::Shared { fingerprint, .. }
                        | Auth::Encrypted { fingerprint, .. } = &mut r.auth
                        {
                            *fingerprint = fp.into();
                        }
                    }
                    _ => {}
                }
            }
            match &mut r.auth {
                Auth::Password { password } if password.is_empty() => {
                    r.auth = previous
                        .filter(|p| matches!(p.auth, Auth::Credential { .. } | Auth::Password { .. }))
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
        save_registry(&hosts)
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
    let hosts = upgrade(store::load());
    let pending = hosts.iter().filter(|r| matches!(r.auth, Auth::Password { .. })).count();
    if pending > 0 {
        tracing::warn!(pending, "部分 SSH 旧密码未迁移，已禁用对应登录。请检查主机指纹和系统凭据库");
    }
    hosts
}

// An empty Password in memory stands for a disabled, pending legacy login.
// Preserve its disk value only for the exact same device and account.
pub(super) fn save_registry(hosts: &[Host]) -> Result<(), String> {
    if !hosts.iter().any(|r| matches!(r.auth, Auth::Password { .. })) {
        return store::save(hosts);
    }
    let mut disk = store::load();
    let mut output = hosts.to_vec();
    let result = (|| {
        for r in &mut output {
            if !matches!(r.auth, Auth::Password { .. }) {
                continue;
            }
            let original = disk
                .iter_mut()
                .find(|o| same(o, r))
                .filter(|o| matches!(o.auth, Auth::Password { .. }))
                .ok_or("旧 SSH 密码记录已变化，请重新加载")?;
            std::mem::swap(&mut r.auth, &mut original.auth);
        }
        store::save(&output)
    })();
    summary_legacy(output);
    summary_legacy(disk);
    result
}

// Persist the new index and SSH references before removing legacy Windows entries.
// On failure the old binding remains usable. Never infer sharing from equal secrets.
fn upgrade(mut hosts: Vec<Host>) -> Vec<Host> {
    use ss_credentials::{Purpose, SensitiveInput};
    let Ok(reg) = vault::registry() else {
        return summary_legacy(hosts);
    };
    // Strip plaintext before cloning or returning the registry, even on rollback.
    let passwords = hosts
        .iter_mut()
        .map(|r| match &mut r.auth {
            Auth::Password { password } => Some(Zeroizing::new(std::mem::take(password))),
            _ => None,
        })
        .collect::<Vec<_>>();
    let mut ids = std::collections::HashSet::new();
    if hosts.iter().any(|r| r.id.is_empty() || !ids.insert(&r.id)) {
        tracing::error!("SSH 设备 ID 无效或重复，已暂停密码迁移");
        return hosts;
    }
    let mut next = hosts.clone();
    let mut created = vec![];
    for (r, mut password) in next.iter_mut().zip(passwords) {
        let Ok(fp) = vault::fingerprint(r) else {
            continue;
        };
        let mut sources = Vec::new();
        if let Auth::Credential {
            credential_id,
            fingerprint,
        } = &r.auth
        {
            if fingerprint == &fp {
                sources.push((Some(credential_id.clone()), Purpose::Login, "登录"))
            }
        } else if password.is_some() {
            sources.push((None, Purpose::Login, "登录"));
        }
        if r.sudo.is_none() {
            sources.push((Some("sudo".into()), Purpose::Sudo, "sudo"))
        }
        for (key, purpose, label) in sources {
            let Some(mut raw) = (match &key {
                Some(key) => vault::read(r, &fp, key).ok(),
                None => password.take(),
            }) else {
                continue;
            };
            let Ok(secret) = SensitiveInput::new(std::mem::take(&mut raw)) else {
                continue;
            };
            let suffix = uuid::Uuid::new_v4().simple().to_string();
            let name = format!(
                "SSH {} {} {}",
                r.host.chars().take(24).collect::<String>(),
                label,
                &suffix[..8]
            );
            let Ok(row) = reg.save_for(
                None,
                name,
                String::new(),
                true,
                Some(&secret),
                Some(vec![purpose]),
            ) else {
                continue;
            };
            if !reg.resolve_for(&row.id, purpose).is_ok_and(|stored| {
                stored.into_protected().as_str() == secret.into_protected().as_str()
            }) {
                let _ = reg.delete(&row.id);
                continue;
            }
            created.push((row.id.clone(), r.clone(), fp.clone(), key));
            if purpose == Purpose::Login {
                r.auth = Auth::Shared {
                    credential_id: row.id,
                    fingerprint: fp.clone(),
                };
            } else {
                r.sudo = Some(store::SudoRef {
                    id: row.id,
                    fingerprint: fp.clone(),
                });
            }
        }
    }
    if created.is_empty() {
        return hosts;
    }
    if save_registry(&next).is_err() {
        for (id, _, _, _) in created {
            let _ = reg.delete(&id);
        }
        return hosts;
    }
    for (_, r, fp, key) in created {
        let Some(key) = key else { continue };
        if vault::remove(&r, &fp, &key).is_err() {
            tracing::warn!("旧 SSH 凭据清理失败")
        }
    }
    next
}

pub fn references(manager: &SshManager) -> Vec<(String, ss_credentials::Purpose, String, String)> {
    use ss_credentials::Purpose;
    let mut out = vec![];
    for host in manager.registry_snapshot() {
        let label = host.label();
        match host.auth {
            Auth::Shared { credential_id, .. } => {
                out.push((credential_id, Purpose::Login, label.clone(), host.id.clone()))
            }
            Auth::Encrypted { credential_id, .. } => {
                out.push((credential_id, Purpose::KeyPassphrase, label.clone(), host.id.clone()))
            }
            _ => {}
        }
        if let Some(binding) = host.sudo {
            out.push((binding.id, Purpose::Sudo, label, host.id))
        }
    }
    out
}
pub fn with_registry_lock<T>(f: impl FnOnce() -> T) -> T {
    let _lock = EDIT.lock().unwrap();
    f()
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
    mut hosts: Vec<Host>,
    desktop: bool,
    verified: Option<&str>,
) -> Result<(), String> {
    let _edit = EDIT.lock().unwrap();
    let old = manager.registry_snapshot();
    store::validate_file()?;
    for host in &mut hosts {
        if desktop {
            crate::discovery::normalize(&mut host.mac)?;
        } else {
            host.mac = old.iter().find(|r| r.id == host.id && r.host == host.host)
                .and_then(|r| r.mac.clone());
        }
    }
    if hosts
        .iter()
        .any(|r| matches!(r.auth, Auth::Credential { .. }))
    {
        return Err("管理接口不接受外部凭据引用".into());
    }
    if !desktop
        && (hosts.iter().any(local_only)
            || old
                .iter()
                .any(|r| local_only(r) || vault::sudo_configured(r)))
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
    let enrollments = hosts
        .iter()
        .filter(|r| {
            (r.sudo.is_some() && !old.iter().any(|o| same(o, r) && o.sudo == r.sudo))
                || match &r.auth {
                    Auth::Password { password } => !password.is_empty(),
                    Auth::Shared { .. } | Auth::Encrypted { .. } => {
                        !old.iter().any(|o| same(o, r) && o.auth == r.auth)
                    }
                    _ => false,
                }
        })
        .count();
    if enrollments > 1 {
        return Err("每次只能核验一台 SSH 设备".into());
    }
    let saved = commit(&old, hosts, verified)?;
    manager.update_registry(upgrade(saved));
    Ok(())
}
