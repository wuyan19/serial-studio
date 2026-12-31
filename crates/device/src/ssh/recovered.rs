//! 找回后的显式保存。前端只回传短期确认码，地址、身份和指纹均取自成功的 SSH 拨号。
use super::{
    managed, session::Target, store, vault, SshAuthRecord as Auth, SshHostRecord as Host,
    SshManager,
};
use std::{
    collections::{HashMap, HashSet},
    net::Ipv4Addr,
    sync::{atomic::Ordering, Arc, Mutex},
    time::{Duration, Instant},
};

pub(super) struct Dial {
    pub target: Target,
    pub offers: Option<Offers>,
}

#[derive(Clone, Default)]
pub(super) struct Offers(Arc<Mutex<HashMap<String, Offer>>>);

struct Offer {
    token: String,
    original: Host,
    ip: Ipv4Addr,
    fingerprint: String,
    at: Instant,
}

impl Offers {
    pub(super) fn invalidate(&self, changed: &HashSet<&String>) {
        self.0.lock().unwrap().retain(|id, _| !changed.contains(id));
    }

    pub(super) fn issue(&self, host: &Host, ip: Ipv4Addr, fp: &str) -> Option<String> {
        // Config 的目标由外部文件决定；旧凭据以 host 为存储键，不能直接改址。
        if host.mac.is_none()
            || matches!(
                host.auth,
                Auth::Config { .. } | Auth::Credential { .. } | Auth::Password { .. }
            )
        {
            return None;
        }
        let token = uuid::Uuid::new_v4().to_string();
        self.0.lock().unwrap().insert(
            host.id.clone(),
            Offer {
                token: token.clone(),
                original: host.clone(),
                ip,
                fingerprint: fp.into(),
                at: Instant::now(),
            },
        );
        Some(token)
    }
}

impl SshManager {
    /// 桌面确认入口。与普通编辑串行化，保留已通过新地址建立的终端。
    pub fn save_recovered(&self, id: &str, token: &str) -> Result<(), String> {
        let _edit = managed::EDIT.lock().unwrap();
        let mut offers = self.offers.0.lock().unwrap();
        let offer = offers
            .get(id)
            .filter(|o| o.token == token && o.at.elapsed() < Duration::from_secs(300))
            .ok_or("找回提示已失效，请重新连接")?;
        let mut list = self.registry_snapshot();
        let old = &offer.original;
        let new_host = offer.ip.to_string();
        if list.iter().any(|r| {
            r.id != id && r.host == new_host && r.port == old.port && r.username == old.username
        }) {
            return Err("相同地址、端口和用户名的 SSH 连接已存在".into());
        }
        let entry = list
            .iter_mut()
            .find(|r| r.id == id && **r == *old)
            .ok_or("SSH 配置已变化，请重新连接")?;
        if entry
            .sudo
            .as_ref()
            .is_some_and(|s| s.fingerprint != offer.fingerprint)
            || (entry.sudo.is_none() && vault::sudo_configured(entry))
        {
            return Err("sudo 凭据绑定需要重新核对，请在编辑页修改地址".into());
        }
        entry.host = new_host;
        let sessions = self.sessions.lock().unwrap();
        if let Some((_, active)) = sessions
            .iter()
            .find(|(key, s)| key == id && !s.dead.load(Ordering::Acquire))
        {
            if active
                .peer
                .get()
                .is_none_or(|p| p.remote().ip() != offer.ip || p.remote().port() != old.port)
            {
                return Err("当前终端连接与找回的地址不一致，请重新核对".into());
            }
        }
        store::save_recovered(old, &offer.fingerprint, &entry.host)?;
        *self.registry.lock().unwrap() = list;
        drop(sessions);
        self.once.lock().unwrap().retain(|(key, _), _| key != id);
        offers.remove(id);
        Ok(())
    }
}
