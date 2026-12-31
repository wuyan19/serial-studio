//! SSH 设备管理层：注册表 + 每主机会话池 + 对 core 的 PortOpener 路由。
//!
//! 抽象定位:与 `device/`(远程 ss 设备)平行的**第二种非本机端口来源**——
//! "一台 SSH 设备 = 一个可寻址的端口提供方"(CLAUDE.md 的设备抽象),端点/实例是
//! 它的端口名。`CompositeOpener` 按复合键首段路由:本机 → serial,SSH 注册表 id →
//! 本模块,其余 → DeviceClientManager。会话懒建(首次 open 才连)、断连即弃
//! (dead 标记,下次 open 重建)——不常驻重连,与远程设备层的 eager 模式有意不同
//! (SSH 有认证开销且无需远端枚举)。
//!
//! 模块划分:
//! - `store.rs`   注册表/已知指纹持久化(ssh_hosts.json / ssh_known_hosts.json)
//! - `session.rs` 单主机 russh 连接:认证、命令循环、实例任务(PTY channel)
//! - `port_io.rs` PortIo 桥接(推→拉缓冲 + 命令通道写,镜像 device/port_io.rs)
//! - 本文件      管理器门面:注册表同步、会话池、open_blocking(CompositeOpener 入口)、
//!   实例键分配(纯函数)

mod recovered;
pub mod profile;
pub mod files;
pub mod port_io;
pub mod session;
pub mod store;
pub mod vault;
pub mod managed;
pub mod privileged;

pub use session::auth_label as auth_label_of;
pub use store::{SshAuthRecord, SshEndpointRecord, SshHostRecord};

use crate::discovery::{Origin, Recovery};
use serde::{Deserialize, Serialize};
use ss_core::{PortIo, SerialConfig, SerialError};
use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use port_io::{SshPortIo, SshSharedIo};
use session::{run_session, Target, SshCommand, SshSession};

fn compose_key(host_id: &str, name: &str) -> String {
    format!("{host_id}{}{name}", ss_core::PORT_KEY_SEP)
}

/// 分类错误 → SerialError::OpenFailed(message=文案,detail=JSON)。
fn open_failed(instance: &str, e: SshOpenError) -> SerialError {
    SerialError::OpenFailed {
        port: instance.to_string(),
        message: e.message(),
        detail: Some(e.to_detail()),
    }
}

/// open 命令回执等待上限:覆盖最慢的连接路径 + 通道/PTY 建立。最慢路径是绑定 MAC 的
/// 设备——临时地址(6s)不可达后回退配置地址(8s),再经找回地址重试(6s),合计 20s;
/// 必须大于 run_session 的最长连接耗时,否则回执超时后会话却在稍后建成,通道无人对账。
const OPEN_REPLY_TIMEOUT: Duration = Duration::from_secs(25);
/// "连接一次"选定的临时地址多久内没被消费就作废。
const ONCE_TTL: Duration = Duration::from_secs(60);

/// SSH open 失败的结构化分类(线格式 tag=kind/字段 camelCase,前端据此弹对应交互:
/// auth_failed → 重输密码闭环;host_key_unknown → 首连指纹确认;
/// host_key_changed → 红色警告确认)。经 SerialError::OpenFailed.detail(JSON 文本)
/// 穿越 core,server 层回执时解析为 ServerMsg::Error.ssh 字段。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SshOpenError {
    /// 认证失败(密码错/密钥不被接受)。method = 设备配置的认证方式。
    AuthFailed { method: String },
    /// 首连:服务器指纹未登记(需用户确认后 ssh_trust_host 记录再重开)。
    HostKeyUnknown {
        fingerprint: String,
        key_type: String,
    },
    /// 指纹变更(合法重装或中间人——由用户核对决断,UI 走严重警告样式)。
    HostKeyChanged {
        known: String,
        received: String,
        key_type: String,
    },
    /// 其它失败(网络/超时/通道)——freeform 文本,前端按普通错误 toast。
    Other { message: String },
}

impl SshOpenError {
    /// 人类可读文案(SerialError::OpenFailed.message 用;日志/Telnet/MCP 消费)。
    pub fn message(&self) -> String {
        match self {
            SshOpenError::AuthFailed { method } => format!("认证失败(方式={method})"),
            SshOpenError::HostKeyUnknown { fingerprint, key_type } => {
                format!("首次连接,服务器指纹未确认({key_type} {fingerprint})")
            }
            SshOpenError::HostKeyChanged { known, received, key_type } => format!(
                "服务器指纹已变更({key_type}):已信任 {known},现收到 {received}——若非你方重装请勿继续"
            ),
            SshOpenError::Other { message } => message.clone(),
        }
    }

    /// 构造 Other 变体的便捷方法。
    pub fn into_freeform(message: String) -> Self {
        SshOpenError::Other { message }
    }

    /// detail 字段编码(core 的 OpenFailed 只收不透明 JSON 字符串)。
    pub fn to_detail(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// detail 字段解码(server 回执侧)。
    pub fn from_detail(json: &str) -> Option<Self> {
        serde_json::from_str(json).ok()
    }
}

/// SSH 设备管理器。挂在 AppState(跨 ServiceSupervisor 热重启保留)。
pub struct SshManager {
    pub files: files::FileStore,
    /// 内存权威注册表(构造时读盘;save/remove 后同步)。
    registry: Mutex<Vec<SshHostRecord>>,
    /// hostId → 会话(懒建;dead 会话在下次 open 时替换)。
    sessions: Mutex<Vec<(String, Arc<SshSession>)>>,
    /// 实例别名(运行时,内存):实例全键 → 别名。实例是运行时产物,别名随实例
    /// 生灭——关闭/断开即失,不落盘(区别于端点定义别名,后者在注册表)。
    instance_aliases: Mutex<std::collections::HashMap<String, String>>,
    /// 地址找回(候选来源 + 通知出口)。装配点与 DeviceClientManager 共享同一实例。
    recovery: Recovery,
    offers: recovered::Offers,
    /// "连接一次":(hostId, 操作入口) → (临时地址, 选定时刻)。下一次连接消费,过期作废。
    once: Mutex<HashMap<(String, Origin), (Ipv4Addr, Instant)>>,
}

impl SshManager {
    /// 仅询问已有会话，绝不为查询地址建立新连接。
    pub async fn online_peer(&self, id: &str, host: &str, port: u16) -> Option<crate::discovery::Peer> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        {
            let sessions = self.sessions.lock().unwrap();
            let (_, session) = sessions.iter().find(|(key, _)| key == id)?;
            session.cmd_tx.send(SshCommand::Peer { reply }).ok()?;
        }
        let peer = tokio::time::timeout(Duration::from_secs(2), rx).await.ok()?.ok()??;
        self.registry.lock().unwrap().iter()
            .any(|r| r.id == id && r.host == host && r.port == port)
            .then_some(peer)
    }

    /// 读 ssh_hosts.json 构造(生产组装点)。
    pub fn from_registry() -> Self {
        Self {
            files: Default::default(),
            registry: Mutex::new(
                managed::load()
                    .into_iter()
                    .map(store::ensure_default_endpoints)
                    .collect(),
            ),
            sessions: Mutex::new(Vec::new()),
            instance_aliases: Mutex::new(std::collections::HashMap::new()),
            recovery: Recovery::local(),
            offers: Default::default(),
            once: Mutex::new(HashMap::new()),
        }
    }

    /// 注入地址找回服务(装配点共享实例;测试注入模拟发现结果)。
    pub fn with_recovery(mut self, recovery: Recovery) -> Self {
        self.recovery = recovery;
        self
    }

    pub fn recovery(&self) -> &Recovery {
        &self.recovery
    }

    /// "连接一次":用户在候选提示里选定地址后,下一次连接临时改拨该地址(不修改配置)。
    /// 选定后复核候选此刻仍解析到绑定的 MAC;连接时照常按原 host:port 核验主机密钥。
    pub fn connect_once(&self, host_id: &str, ip: Ipv4Addr) -> Result<(), String> {
        self.connect_once_for(host_id, ip, Origin::Session)
    }

    /// 仅由同一入口的下一次拨号消费，避免后台文件操作与终端互相取走临时地址。
    pub fn connect_once_for(&self, host_id: &str, ip: Ipv4Addr, origin: Origin) -> Result<(), String> {
        let record = self
            .registry_snapshot()
            .into_iter()
            .find(|r| r.id == host_id)
            .ok_or_else(|| format!("未知 SSH 设备: {host_id}"))?;
        let mac = record
            .mac
            .as_deref()
            .ok_or("该连接未绑定 MAC 地址,无法按地址找回")?;
        // 连接时照常按原 host:port 核验主机密钥——原目标没有信任记录就无从核验,
        // 提前说明,而不是让用户选完才失败。
        if store::known_fingerprint(&record.host, record.port).is_none() {
            return Err("该连接还没有受信任的主机指纹,无法核对找回地址的身份。请先按原地址连接并确认指纹".into());
        }
        self.recovery.confirm(mac, ip)?;
        self.once
            .lock()
            .unwrap()
            .insert((host_id.to_owned(), origin), (ip, Instant::now()));
        Ok(())
    }

    /// 桌面测试连接使用独立的一次性选择，不影响普通会话或远程测试请求。
    pub async fn test_connection(&self, record: SshHostRecord) -> Result<(), SshOpenError> {
        let target = self.dial(&record.id, Origin::Test);
        session::test_with_target(record, self.recovery(), target).await
    }

    fn dial(&self, id: &str, origin: Origin) -> recovered::Dial {
        recovered::Dial { target: self.take_target(id, origin), offers: Some(self.offers.clone()) }
    }

    /// 取走"连接一次"选定的临时地址(一次性;过期未用即作废)。
    fn take_target(&self, host_id: &str, origin: Origin) -> Target {
        self.once
            .lock()
            .unwrap()
            .remove(&(host_id.to_owned(), origin))
            .filter(|(_, at)| at.elapsed() <= ONCE_TTL)
            .map(|(ip, _)| Target::Once(ip))
            .unwrap_or(Target::Auto)
    }

    /// 空管理器(测试)。
    pub fn empty() -> Self {
        Self {
            files: Default::default(),
            registry: Mutex::new(Vec::new()),
            sessions: Mutex::new(Vec::new()),
            instance_aliases: Mutex::new(std::collections::HashMap::new()),
            recovery: Recovery::local(),
            offers: Default::default(),
            once: Mutex::new(HashMap::new()),
        }
    }

    /// 全量替换注册表(ssh_save 后调用)。端点缺失兜底默认 shell。
    /// 仅修改 MAC 时保留现有会话；其余变更/删除的设备同步终结其活会话——否则 ensure_session 持续返回旧连接,
    /// 新终端静默挂在旧 host/凭据上直到连接碰巧死亡。
    pub fn update_registry(&self, list: Vec<SshHostRecord>) {
        let new_list: Vec<SshHostRecord> = list
            .into_iter()
            .map(store::ensure_default_endpoints)
            .collect();
        // 三把锁各自独立短持,不嵌套(与读路径的加锁顺序无交叉)
        let old: std::collections::HashMap<String, SshHostRecord> = self
            .registry
            .lock()
            .unwrap()
            .iter()
            .map(|r| (r.id.clone(), r.clone()))
            .collect();
        let changed_or_removed: std::collections::HashSet<&String> = old
            .iter()
            .filter(|(id, r)| new_list.iter().all(|n| &n.id != *id || n != *r))
            .map(|(id, _)| id)
            .collect();
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|(id, s)| {
            if changed_or_removed.contains(id) {
                // MAC 只用于下次拨号。保留现有终端，但仍清除旧绑定的一次性选择。
                if let (Some(previous), Some(next)) = (old.get(id), new_list.iter().find(|n| &n.id == id)) {
                    let mut updated = previous.clone();
                    updated.mac.clone_from(&next.mac);
                    if &updated == next {
                        return true;
                    }
                }
                let _ = s.cmd_tx.send(SshCommand::Shutdown);
                tracing::info!("SSH 设备 {} 记录已变更/删除,终结既有会话", id);
                false
            } else {
                true
            }
        });
        drop(sessions);
        self.offers.invalidate(&changed_or_removed);
        // 目标已变,尚未消费的"连接一次"不再适用
        self.once
            .lock()
            .unwrap()
            .retain(|(id, _), _| !changed_or_removed.contains(id));
        *self.registry.lock().unwrap() = new_list;
    }

    /// 注册表快照(list 合并 / WS ssh_list / 路由判定用)。
    pub fn registry_snapshot(&self) -> Vec<SshHostRecord> {
        self.registry.lock().unwrap().clone()
    }

    /// 复合键首段是否为已注册 SSH 设备(CompositeOpener 路由判定)。
    pub fn has_host(&self, host_id: &str) -> bool {
        self.registry
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.id == host_id)
    }

    /// 注册表全部设备昵称(撞词检查用)。
    pub fn registry_nicknames(&self) -> Vec<String> {
        self.registry
            .lock()
            .unwrap()
            .iter()
            .filter_map(|r| {
                r.nickname
                    .as_deref()
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
            })
            .map(str::to_string)
            .collect()
    }

    /// 设备昵称查询(AddressResolver::nickname_of 双来源之一)。
    pub fn nickname_of(&self, dev_id: &str) -> Option<String> {
        self.registry
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.id == dev_id)
            .and_then(|r| r.nickname.as_deref())
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_string)
    }

    /// 设备昵称 → id 列表(AddressResolver 首段甄别;与 DeviceClientManager 同构)。
    pub fn ids_by_nickname(&self, nick: &str) -> Vec<String> {
        self.registry
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.nickname.as_deref().map(str::trim) == Some(nick))
            .map(|r| r.id.clone())
            .collect()
    }

    /// 注册表端点+内存实例别名的快照(AddressResolver 索引构建用)。
    /// 返回 (别名, 完整键) 对;实例别名是运行时的,随 rebuild 周期可见。
    pub fn alias_pairs(&self) -> Vec<(String, String)> {
        let reg = self.registry.lock().unwrap();
        let inst = self.instance_aliases.lock().unwrap();
        let mut pairs: Vec<(String, String)> = reg
            .iter()
            .flat_map(|r| {
                r.endpoints.iter().filter_map(|ep| {
                    ep.alias
                        .as_ref()
                        .map(|a| (a.clone(), compose_key(&r.id, &ep.name)))
                })
            })
            .collect();
        pairs.extend(inst.iter().map(|(k, a)| (a.clone(), k.clone())));
        pairs
    }

    /// 各设备端点真实名集合(小写)——别名"真实名恒优先"判据(AddressResolver 用)。
    pub fn device_real_leaves(
        &self,
    ) -> std::collections::HashMap<String, std::collections::HashSet<String>> {
        self.registry
            .lock()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r.id.clone(),
                    r.endpoints.iter().map(|e| e.name.to_lowercase()).collect(),
                )
            })
            .collect()
    }

    /// 实例别名查询(list 合并注入)。
    pub fn instance_alias_of(&self, instance_full_key: &str) -> Option<String> {
        self.instance_aliases
            .lock()
            .unwrap()
            .get(instance_full_key)
            .cloned()
    }

    /// 惰性回收实例别名:按谓词 retain(调用方传 manager 快照的成员判定——
    /// 已关实例的别名不再驻留内存表/寻址索引,实现"关闭即失"语义;回收时机为
    /// 下一次列表合并,非事件驱动,陈旧窗口只到下次 list)。
    pub fn retain_instance_aliases(&self, keep: impl Fn(&str) -> bool) {
        self.instance_aliases.lock().unwrap().retain(|k, _| keep(k));
    }

    /// 设置别名(端点优先,实例兜底)。端点命中写注册表(落盘);实例命中写内存表
    /// (运行时生灭)。二者都 miss 时报错(调用方 set_alias_and_notify 的 ssh 分支)。
    pub fn set_ssh_alias(
        &self,
        host_id: &str,
        name: &str,
        alias: Option<String>,
    ) -> Result<bool, String> {
        let trimmed = alias
            .filter(|a| !a.trim().is_empty())
            .map(|a| a.trim().to_string());
        let _edit=managed::EDIT.lock().unwrap();
        // 先试端点(注册表)
        {
            let mut list = self.registry.lock().unwrap().clone();
            if let Some(rec) = list.iter_mut().find(|r| r.id == host_id) {
                if let Some(ep) = rec.endpoints.iter_mut().find(|e| e.name == name) {
                    ep.alias = trimmed.clone();
                    if list.iter().any(|r|matches!(r.auth,SshAuthRecord::Password{..})){return Err("请先迁移 SSH 登录密码".into())}
                    store::validate_file()?;
                    store::save(&list)?;
                    *self.registry.lock().unwrap() = list;
                    return Ok(true);
                }
            }
        }
        // 再试实例(内存)
        let key = compose_key(host_id, name);
        let mut inst = self.instance_aliases.lock().unwrap();
        match trimmed {
            Some(a) => {
                inst.insert(key, a);
                Ok(true)
            }
            None => {
                inst.remove(&key);
                Ok(true) // 清除别名幂等成功(不存在也 OK)
            }
        }
    }

    /// CompositeOpener 入口(同步阻塞,manager 的 spawn_blocking 里调)。
    /// `rest` = 端点名或实例名(shell / shell@2);全键 `${hostId}::${rest}` 是命令路由键。
    pub fn open_blocking(
        &self,
        host_id: &str,
        rest: &str,
        config: &SerialConfig,
    ) -> Result<Box<dyn PortIo>, SerialError> {
        let record = self
            .registry_snapshot()
            .into_iter()
            .find(|r| r.id == host_id)
            .ok_or_else(|| SerialError::NotFound(format!("{host_id}::{rest}")))?;
        // 端点校验:实例名剥 @N 后必须是已定义端点
        let base = rest.split('@').next().unwrap_or(rest);
        if !record.endpoints.iter().any(|e| e.name == base) {
            return Err(open_failed(
                &format!("{host_id}::{rest}"),
                SshOpenError::into_freeform(format!("SSH 设备 {} 没有端点 {base}", record.label())),
            ));
        }
        let instance = format!("{host_id}::{rest}");
        let session = self.ensure_session(&record);

        let shared = Arc::new(SshSharedIo::new(port_io::read_timeout_of(config)));
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<Result<(), SshOpenError>>();
        session
            .cmd_tx
            .send(SshCommand::Open {
                instance: instance.clone(),
                shared: Arc::clone(&shared),
                reply: reply_tx,
            })
            .map_err(|_| {
                open_failed(
                    &instance,
                    SshOpenError::into_freeform("SSH 会话任务已退出".into()),
                )
            })?;
        // 分片等待:每 200ms 检查 dead(连接失败快速失败,不等满 20s)。deadline 兜底。
        let deadline = std::time::Instant::now() + OPEN_REPLY_TIMEOUT;
        loop {
            match reply_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Ok(())) => {
                    return Ok(Box::new(SshPortIo::new(
                        shared,
                        session.cmd_tx.clone(),
                        instance,
                    )))
                }
                Ok(Err(e)) => {
                    if session.dead.load(Ordering::Acquire) {
                        self.drop_session(host_id); // 连接级失败:清池,下次重建
                    }
                    return Err(open_failed(&instance, e));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if session.dead.load(Ordering::Acquire) {
                        self.drop_session(host_id);
                        return Err(open_failed(
                            &instance,
                            SshOpenError::into_freeform(
                                "SSH 连接失败(不可达或握手错误,详见服务端日志)".into(),
                            ),
                        ));
                    }
                    if std::time::Instant::now() >= deadline {
                        return Err(open_failed(
                            &instance,
                            SshOpenError::into_freeform(format!(
                                "打开超时({}秒)",
                                OPEN_REPLY_TIMEOUT.as_secs()
                            )),
                        ));
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(open_failed(
                        &instance,
                        SshOpenError::into_freeform("SSH 会话任务退出(回执通道关闭)".into()),
                    ));
                }
            }
        }
    }

    /// 信任服务器指纹(确认弹窗的"信任并连接"):直连一次,记录指纹即断,不动会话池。
    /// 返回记录的指纹(供 UI 回显)。
    pub fn trust_host_key_blocking(&self, host_id: &str) -> Result<String, String> {
        let rec = self
            .registry_snapshot()
            .into_iter()
            .find(|r| r.id == host_id)
            .ok_or_else(|| format!("未知 SSH 设备: {host_id}"))?;
        session::trust_host_key(rec)
    }

    /// PTY 尺寸变更(WS resize 动作 → 这里)。找不到会话/实例则静默(幂等)。
    pub fn resize_blocking(&self, host_id: &str, rest: &str, cols: u32, rows: u32) {
        let sessions = self.sessions.lock().unwrap().clone();
        if let Some(s) = sessions.iter().find(|(id, _)| id == host_id) {
            let _ = s.1.cmd_tx.send(SshCommand::Resize {
                instance: format!("{host_id}::{rest}"),
                cols,
                rows,
            });
        }
    }

    /// 取活会话;没有/已死则 spawn 新任务(russh 连接在任务内异步进行,命令排队)。
    /// 须在 tokio 上下文调用(spawn_blocking 内满足)。
    fn ensure_session(&self, record: &SshHostRecord) -> Arc<SshSession> {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(s) = sessions.iter().find(|(id, _)| id == &record.id) {
            if !s.1.dead.load(Ordering::Acquire) {
                return Arc::clone(&s.1);
            }
            sessions.retain(|(id, _)| id != &record.id); // 死会话清池
        }
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let dead = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pin = match &record.auth {
            SshAuthRecord::Shared { fingerprint, .. } | SshAuthRecord::Encrypted { fingerprint, .. } | SshAuthRecord::Credential { fingerprint, .. } => Some(fingerprint.clone()),
            _ => store::known_fingerprint(&record.host,record.port),
        };
        let peer = Arc::new(std::sync::OnceLock::new());
        let session = Arc::new(SshSession {
            peer: peer.clone(),
            cmd_tx: cmd_tx.clone(),
            dead: Arc::clone(&dead),
        });
        let rt = tokio::runtime::Handle::current();
        let recovery = self.recovery.clone();
        let target = self.dial(&record.id, Origin::Session);
        rt.spawn(run_session(
            record.clone(),
            pin,
            cmd_rx,
            dead,
            peer,
            recovery,
            target,
        ));
        sessions.push((record.id.clone(), Arc::clone(&session)));
        session
    }

    fn drop_session(&self, host_id: &str) {
        self.sessions
            .lock()
            .unwrap()
            .retain(|(id, _)| id != host_id);
    }
}

/// 实例键分配(纯函数,WS `ssh_next_instance` 用):给定该设备已占用的**全键**集合,
/// 返回下一个空闲实例的裸名。base 空闲 → base;否则取 `{base}@{n}` 最小空闲 n。
/// 取空闲而非单调递增:关掉 @2 后再新建复用 @2,避免长期运行序号无界增长
/// (与 UI 预览的"只增"略有差异——tab 已关即无混淆对象,复用无害)。
pub fn next_instance_key(host_id: &str, base: &str, occupied_full_keys: &[String]) -> String {
    let host_prefix = format!("{host_id}{}", ss_core::PORT_KEY_SEP);
    let base_key = format!("{host_prefix}{base}");
    let taken: HashSet<&str> = occupied_full_keys
        .iter()
        .filter(|k| {
            k.starts_with(&base_key)
                && k.len() > base_key.len()
                && k.as_bytes()[base_key.len()] == b'@'
        })
        .filter_map(|k| k.strip_prefix(&host_prefix))
        .collect();
    if !occupied_full_keys.contains(&base_key) {
        return base.to_string();
    }
    let mut n = 2u32;
    let mut cand = format!("{base}@{n}");
    while taken.contains(cand.as_str()) {
        n += 1;
        cand = format!("{base}@{n}");
    }
    cand
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(s: &str) -> String {
        s.to_string()
    }

    #[test]
    fn once_targets_are_isolated_and_expire_for_every_origin() {
        let manager = SshManager::empty();
        let origins = [Origin::Session, Origin::Test, Origin::Files, Origin::Exec];
        for origin in origins {
            let mut once = manager.once.lock().unwrap();
            once.insert(("host".into(), origin), (Ipv4Addr::LOCALHOST, Instant::now()));
            once.insert(("old".into(), origin), (Ipv4Addr::LOCALHOST, Instant::now() - ONCE_TTL - Duration::from_secs(1)));
        }
        for origin in origins {
            assert_eq!(manager.take_target("old", origin), Target::Auto);
            assert_eq!(manager.take_target("host", origin), Target::Once(Ipv4Addr::LOCALHOST));
            assert_eq!(manager.take_target("host", origin), Target::Auto);
        }
    }

    #[test]
    fn next_instance_first_is_base() {
        assert_eq!(next_instance_key("h", "shell", &[]), "shell");
        assert_eq!(
            next_instance_key("h", "shell", &[key("other::shell"), key("h::COM5")]),
            "shell"
        );
    }

    #[test]
    fn next_instance_appends_smallest_free() {
        let occ = vec![key("h::shell"), key("h::shell@2"), key("h::shell@3")];
        assert_eq!(next_instance_key("h", "shell", &occ), "shell@4");
        // 关掉 @2 → 复用最小空闲
        let occ = vec![key("h::shell"), key("h::shell@3")];
        assert_eq!(next_instance_key("h", "shell", &occ), "shell@2");
    }

    #[test]
    fn next_instance_ignores_other_hosts() {
        let occ = vec![key("h2::shell"), key("h2::shell@2"), key("h::shell")];
        assert_eq!(next_instance_key("h", "shell", &occ), "shell@2");
    }

    #[test]
    fn next_instance_cascaded_host_appends_smallest_free() {
        let occ = vec![
            key("remote::ssh::shell"),
            key("remote::ssh::shell@2"),
            key("remote::ssh::shell@3"),
        ];
        assert_eq!(next_instance_key("remote::ssh", "shell", &occ), "shell@4");
    }

    #[test]
    fn next_instance_cascaded_host_ignores_other_paths() {
        let occ = vec![
            key("remote::ssh::shell"),
            key("other::ssh::shell@2"),
            key("remote::other::shell@2"),
            key("remote::ssh::console@2"),
        ];
        assert_eq!(next_instance_key("remote::ssh", "shell", &occ), "shell@2");
    }

    #[test]
    fn next_instance_deeply_cascaded_host_reuses_gap() {
        let occ = vec![
            key("remote::child::ssh::console"),
            key("remote::child::ssh::console@2"),
            key("remote::child::ssh::console@4"),
        ];
        assert_eq!(
            next_instance_key("remote::child::ssh", "console", &occ),
            "console@3"
        );
    }

    /// open 端点校验:未定义端点 → OpenFailed(注册表语义,不碰网络)。
    #[test]
    fn open_unknown_endpoint_rejected() {
        let m = SshManager::empty();
        m.update_registry(vec![SshHostRecord {
            mac: None,
            sudo: None,
            allow_legacy_mac: false,
            id: "h1".into(),
            host: "192.0.2.1".into(),
            port: 22,
            username: "root".into(),
            nickname: None,
            auth: SshAuthRecord::Agent,
            endpoints: vec![SshEndpointRecord {
                name: "shell".into(),
                r#type: "shell".into(),
                alias: None,
            }],
        }]);
        let err = match m.open_blocking("h1", "exec:foo", &SerialConfig::default()) {
            Ok(_) => panic!("未定义端点应报错"),
            Err(e) => e,
        };
        assert!(matches!(err, SerialError::OpenFailed { .. }), "{err:?}");
        // 未知设备 → NotFound(CompositeOpener 路由前的兜底语义)
        let err = match m.open_blocking("nope", "shell", &SerialConfig::default()) {
            Ok(_) => panic!("未知设备应报错"),
            Err(e) => e,
        };
        assert!(matches!(err, SerialError::NotFound { .. }));
    }
}
