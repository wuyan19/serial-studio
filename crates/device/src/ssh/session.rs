//! 单台 SSH 设备的连接会话：一条 russh 连接(懒建) + 每实例一条 PTY channel。
//!
//! 生命周期与 DeviceClient 同构:命令循环任务持有 russh Handle(异步侧),同步侧
//! (manager 的 spawn_blocking)经 std mpsc 发命令、等回执——open_blocking /
//! SshPortIo::write 都不碰异步 API。**实例任务**独占 Channel(wait 需 &mut,写与
//! resize 经实例内命令通道串行化,select 无借用冲突),channel 数据 → SshSharedIo
//! 推→拉缓冲(port_io.rs)。连接断(命令失败)→ dead 置位 + 全部实例 shared 置
//! closed → 上层 drainer 标 disconnected → reopen 时 SshManager 重建整条会话
//! (新连接),与"USB 拔插后重开"同模型。
//!
//! Host key 校验:TOFU——首连指纹记入 ssh_known_hosts.json;已记录且不匹配则
//! 拒绝(check_server_key 返 false,日志带两端指纹),下次连接仍拒绝直到人工清除。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use russh::client::{self, Handle};
use russh::keys::agent::client::AgentClient;
use russh::keys::ssh_key::HashAlg;
use russh::keys::{load_secret_key, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{Channel, ChannelMsg};

use super::port_io::SshSharedIo;
use super::store::{self, SshAuthRecord, SshHostRecord};
use super::SshOpenError;

/// 会话级命令(同步侧 → 命令循环)。实例级操作转发给实例任务(见 InstanceCmd)。
pub(crate) enum SshCommand {
    /// 打开一个实例(channel + PTY + shell)。shared 由调用方创建,回执成功后
    /// SshPortIo 即可读;失败信息映射 SerialError::OpenFailed 口径。
    Open {
        instance: String,
        shared: Arc<SshSharedIo>,
        reply: std::sync::mpsc::Sender<Result<(), SshOpenError>>,
    },
    Write {
        instance: String,
        data: Vec<u8>,
        reply: std::sync::mpsc::Sender<std::io::Result<()>>,
    },
    /// 关闭实例(SshPortIo drop 触发):移出实例表 → 实例任务收尾。
    CloseInstance { instance: String },
    /// PTY 尺寸变更(xterm fit → window_change)。
    Resize {
        instance: String,
        cols: u32,
        rows: u32,
    },
    /// 终结整个会话(注册表变更/删除设备):走统一收尾——标 dead + disconnect +
    /// 实例级联关闭。终端表现为断开(USB 拔插模型),reopen 按新记录重建。
    Shutdown,
}

/// 实例内命令(命令循环 → 实例任务)。
enum InstanceCmd {
    Data(Vec<u8>, std::sync::mpsc::Sender<std::io::Result<()>>),
    Resize(u32, u32),
}

/// 一台设备的会话句柄(同步侧持有)。dead = 连接已断,open_blocking 据此重建。
pub(crate) struct SshSession {
    pub(crate) cmd_tx: tokio::sync::mpsc::UnboundedSender<SshCommand>,
    pub(crate) dead: Arc<AtomicBool>,
}

/// 连接总预算(TCP + 握手 + 认证),超时报 OpenFailed。
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// 建连 + 认证 + 命令循环。连接失败:dead 置位 + **排空在途命令**(Open 立即回执
/// 失败原因,调用方不等满超时),随后任务退出。
pub(crate) async fn run_session(
    record: SshHostRecord,
    pin: Option<String>,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<SshCommand>,
    dead: Arc<AtomicBool>,
) {
    let handle = match connect_pinned(&record, pin).await {
        Ok(h) => h,
        Err(e) => {
            dead.store(true, Ordering::Release);
            tracing::warn!(
                "SSH 设备 {}({}) 连接失败: {}",
                record.label(),
                record.id,
                e.message()
            );
            while let Ok(cmd) = cmd_rx.try_recv() {
                if let SshCommand::Open { reply, .. } = cmd {
                    let _ = reply.send(Err(e.clone()));
                }
            }
            return;
        }
    };
    command_loop(handle, record, &mut cmd_rx, dead).await
}

// ===== host key(TOFU,三态) =====
//
// 策略:已记录且匹配 → 放行;未记录(首连) → 拒绝并报 HostKeyUnknown(前端确认后
// 经 ssh_trust_host 记录再重开);已记录但不同 → 拒绝并报 HostKeyChanged(合法重装
// 或中间人,由用户核对决断)。check_server_key 只能返回 bool,分类经共享槽
// `classified` 带回 connect_and_auth(russh 的 UnknownKey 错误本身不带指纹)。

pub(crate) struct HostKeyChecker {
    pin: Option<String>,
    host: String,
    port: u16,
    /// 拒绝原因分类槽(首连/变更时由 check_server_key 写入)。
    classified: Arc<std::sync::Mutex<Option<SshOpenError>>>,
}

fn fingerprint_of(pk: &PublicKeyOrCertificate) -> String {
    match pk {
        PublicKeyOrCertificate::PublicKey { key, .. } => key.fingerprint(HashAlg::Sha256),
        PublicKeyOrCertificate::Certificate(c) => c.public_key().fingerprint(HashAlg::Sha256),
    }
    .to_string()
}

/// 算法名(展示用,如 ED25519 / RSA)。
fn key_type_of(pk: &PublicKeyOrCertificate) -> String {
    let alg = match pk {
        PublicKeyOrCertificate::PublicKey { key, .. } => key.algorithm(),
        PublicKeyOrCertificate::Certificate(c) => c.public_key().algorithm(),
    };
    alg.as_str().to_string()
}

async fn connect_ssh<H: client::Handler<Error = russh::Error> + Send + 'static>(
    record: &SshHostRecord,
    checker: H,
) -> Result<client::Handle<H>, russh::Error> {
    let config = client_config(record);
    let socket = crate::endpoint::connect(&record.host, record.port).await?;
    if config.nodelay {
        let _ = socket.set_nodelay(true);
    }
    client::connect_stream(config, socket, checker).await
}

fn client_config(record: &SshHostRecord) -> Arc<client::Config> {
    let mut config = client::Config {
        inactivity_timeout: None,
        ..Default::default()
    };
    if record.allow_legacy_mac {
        config.preferred.mac.to_mut().push(russh::mac::HMAC_SHA1);
    }
    Arc::new(config)
}

/// 信任并记录服务器指纹(确认弹窗的"信任并连接"):无锁定直连一次,记录即断。
/// 只做 KEX 阶段的 host key 交换,不认证、不开通道。返回指纹供回显。
pub fn trust_host_key(record: SshHostRecord) -> Result<String, String> {
    trust_verified(record, None)
}

pub fn trust_verified(record: SshHostRecord, expected: Option<&str>) -> Result<String, String> {
    let seen = Arc::new(std::sync::Mutex::new(None));
    let rt = tokio::runtime::Handle::try_current()
        .map_err(|_| "无 tokio 运行时(内部错误)".to_string())?;
    rt.block_on(async {
        let checker = TrustAndRecordChecker {
            seen: Arc::clone(&seen),
        };
        let handle = tokio::time::timeout(CONNECT_TIMEOUT, connect_ssh(&record, checker))
            .await
            .map_err(|_| format!("连接 {}:{} 超时", record.host, record.port))?
            .map_err(|e| format!("连接失败: {e}"))?;
        let _ = handle
            .disconnect(russh::Disconnect::ByApplication, "trusted", "Serial Studio")
            .await;
        let Some((fp, _kt)) = seen.lock().unwrap().clone() else {
            return Err("未完成密钥交换(未取得指纹)".to_string());
        };
        if expected.is_some_and(|expected| expected != fp) {
            return Err("主机指纹与确认时不一致，拒绝保存".into());
        }
        store::remember_fingerprint(&record.host, record.port, &fp)
            .map_err(|e| format!("写入 known_hosts 失败: {e}"))?;
        tracing::info!(
            "SSH {}:{} 指纹已经用户确认并记录: {fp}",
            record.host,
            record.port
        );
        Ok(fp)
    })
}

/// 设备测试连接(管理弹窗「测试」):建连 + host key 校验 + 认证,随即断开。
/// 不经过会话池(不创建/复用 SshSession)——测试是只读探测,不留连接。
pub async fn test_connection(record: SshHostRecord) -> Result<(), SshOpenError> {
    let handle = connect_and_auth(&record).await?;
    let _ = handle
        .disconnect(russh::Disconnect::ByApplication, "test ok", "Serial Studio")
        .await;
    Ok(())
}

impl client::Handler for HostKeyChecker {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let fp = fingerprint_of(key);
        let kt = key_type_of(key);
        match store::known_fingerprint(&self.host, self.port) {
            Some(known) if known == fp && self.pin.as_ref().is_none_or(|pin| pin == &fp) => {
                Ok(true)
            }
            None => {
                tracing::info!(
                    "SSH 首连 {}:{} 指纹未登记({kt} {fp}),拒绝待确认",
                    self.host,
                    self.port
                );
                *self.classified.lock().unwrap() = Some(SshOpenError::HostKeyUnknown {
                    fingerprint: fp,
                    key_type: kt,
                });
                Ok(false)
            }
            Some(known) => {
                tracing::error!(
                    "SSH 主机指纹变更(疑似中间人)! {}:{} 已信任 {known},现收到 {fp} —— 拒绝连接",
                    self.host,
                    self.port
                );
                *self.classified.lock().unwrap() = Some(SshOpenError::HostKeyChanged {
                    known,
                    received: fp,
                    key_type: kt,
                });
                Ok(false)
            }
        }
    }
}

/// 无条件信任并记录的 checker(ssh_trust_host 用:用户已确认,直连记录即断)。
struct TrustAndRecordChecker {
    seen: Arc<std::sync::Mutex<Option<(String, String)>>>, // (fingerprint, key_type)
}

impl client::Handler for TrustAndRecordChecker {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        *self.seen.lock().unwrap() = Some((fingerprint_of(key), key_type_of(key)));
        Ok(true)
    }
}

/// Key exchange only. Never authenticate or persist a fingerprint.
pub async fn probe_key(record: &SshHostRecord) -> Result<String, String> {
    let seen = Arc::new(std::sync::Mutex::new(None));
    let checker = TrustAndRecordChecker { seen: seen.clone() };
    let handle = tokio::time::timeout(CONNECT_TIMEOUT, connect_ssh(record, checker))
        .await
        .map_err(|_| "指纹探测超时")?
        .map_err(|_| "SSH 密钥交换失败")?;
    let _ = handle
        .disconnect(russh::Disconnect::ByApplication, "done", "")
        .await;
    let fp = seen.lock().unwrap().take().ok_or("未取得指纹")?;
    Ok(fp.0)
}

#[tokio::test]
#[ignore = "requires SS_TEST_LOCAL_HOST and SSH on port 22"]
async fn measure_local_ssh() {
    let record = SshHostRecord {
        host: std::env::var("SS_TEST_LOCAL_HOST").unwrap(),
        id: "probe".into(),
        port: 22,
        username: String::new(),
        nickname: None,
        auth: store::SshAuthRecord::Agent,
        sudo: None,
        allow_legacy_mac: false,
        endpoints: vec![],
    };
    let seen = Arc::new(std::sync::Mutex::new(None));
    let checker = TrustAndRecordChecker { seen: seen.clone() };
    let start = std::time::Instant::now();
    // Key exchange only. Never authenticate or persist a fingerprint.
    let handle = tokio::time::timeout(CONNECT_TIMEOUT, connect_ssh(&record, checker))
        .await
        .unwrap()
        .unwrap();
    assert!(seen.lock().unwrap().is_some());
    println!("SSH key exchange {:?}", start.elapsed());
    let _ = handle
        .disconnect(russh::Disconnect::ByApplication, "done", "")
        .await;
}

// ===== 连接与认证 =====

pub(crate) async fn connect_and_auth(
    record: &SshHostRecord,
) -> Result<Handle<HostKeyChecker>, SshOpenError> {
    let pin = match &record.auth {
        SshAuthRecord::Shared { fingerprint, .. }
        | SshAuthRecord::Encrypted { fingerprint, .. }
        | SshAuthRecord::Credential { fingerprint, .. } => Some(fingerprint.clone()),
        _ => None,
    };
    connect_pinned(record, pin).await
}

pub(crate) async fn connect_pinned(
    record: &SshHostRecord,
    pin: Option<String>,
) -> Result<Handle<HostKeyChecker>, SshOpenError> {
    let profile = if let SshAuthRecord::Config { alias } = &record.auth {
        Some(super::profile::checked(alias, record).map_err(SshOpenError::into_freeform)?)
    } else {
        None
    };
    let classified = Arc::new(std::sync::Mutex::new(None));
    let r = tokio::time::timeout(CONNECT_TIMEOUT, async {
        let checker = HostKeyChecker {
            pin,
            host: record.host.clone(),
            port: record.port,
            classified: Arc::clone(&classified),
        };
        let mut handle = connect_ssh(record, checker).await.map_err(|error| {
            let hint = match &error {
                russh::Error::NoCommonAlgo {
                    kind: russh::AlgorithmKind::Mac,
                    theirs,
                    ..
                } if !record.allow_legacy_mac && theirs.iter().any(|mac| mac == "hmac-sha1") => {
                    "。可在此 SSH 设备的编辑页面开启「允许旧版 MAC（hmac-sha1）」后重试。"
                }
                _ => "",
            };
            SshOpenError::into_freeform(format!(
                "连接 {}:{} 失败: {error}{hint}",
                record.host, record.port
            ))
        })?;
        if !authenticate(&mut handle, record, profile).await? {
            return Err(SshOpenError::AuthFailed {
                method: auth_label(&record.auth).to_string(),
            });
        }
        Ok(handle)
    })
    .await;
    match r {
        Ok(Ok(h)) => Ok(h),
        Ok(Err(e)) => {
            let cls = classified.lock().unwrap().take();
            Err(cls.unwrap_or(e))
        }
        Err(_) => Err(classified.lock().unwrap().take().unwrap_or_else(|| {
            SshOpenError::into_freeform(format!(
                "连接 {}:{} 超时({}秒)",
                record.host,
                record.port,
                CONNECT_TIMEOUT.as_secs()
            ))
        })),
    }
}

/// 认证方式短标签(状态展示/MCP serial_status 用)。pub:跨模块消费。
pub fn auth_label(auth: &SshAuthRecord) -> &'static str {
    match auth {
        SshAuthRecord::Auto { .. } => "自动",
        SshAuthRecord::Config { .. } => "SSH Config",
        SshAuthRecord::Shared { .. } => "密码",
        SshAuthRecord::Encrypted { .. } | SshAuthRecord::Key { .. } => "密钥",
        SshAuthRecord::Agent => "Agent",
        SshAuthRecord::Password { .. } | SshAuthRecord::Credential { .. } => "密码",
    }
}

/// `~` 展开到用户主目录(load_secret_key 不展开)。
fn expand_tilde(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_default();
        if !home.is_empty() {
            return format!("{home}{}{rest}", std::path::MAIN_SEPARATOR);
        }
    }
    p.to_string()
}

async fn authenticate(
    handle: &mut Handle<HostKeyChecker>,
    record: &SshHostRecord,
    profile: Option<super::profile::Profile>,
) -> Result<bool, SshOpenError> {
    use ss_credentials::Purpose;
    let user = record.username.as_str();
    let resolve = |id: &str, fp: &str, purpose| {
        if super::vault::fingerprint(record).as_deref() != Ok(fp) {
            return Err(SshOpenError::into_freeform("凭据绑定不匹配".into()));
        }
        super::vault::registry()
            .and_then(|reg| reg.resolve_for(id, purpose))
            .map(|s| s.into_protected())
            .map_err(SshOpenError::into_freeform)
    };
    match &record.auth {
        SshAuthRecord::Shared {
            credential_id,
            fingerprint,
        } => {
            let secret = resolve(credential_id, fingerprint, Purpose::Login)?;
            handle
                .authenticate_password(user, secret.as_str())
                .await
                .map(|r| r.success())
                .map_err(|_| SshOpenError::into_freeform("SSH 认证失败".into()))
        }
        SshAuthRecord::Encrypted {
            credential_id,
            fingerprint,
            key_path,
        } => {
            let secret = resolve(credential_id, fingerprint, Purpose::KeyPassphrase)?;
            let key = load_secret_key(expand_tilde(key_path), Some(secret.as_str()))
                .map_err(|_| SshOpenError::into_freeform("无法解密私钥".into()))?;
            let hash = handle
                .best_supported_rsa_hash()
                .await
                .map_err(|_| SshOpenError::into_freeform("密钥协商失败".into()))?
                .flatten();
            handle
                .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
                .await
                .map(|r| r.success())
                .map_err(|_| SshOpenError::into_freeform("密钥认证失败".into()))
        }
        SshAuthRecord::Credential {
            credential_id,
            fingerprint,
        } => {
            if uuid::Uuid::parse_str(credential_id).is_err()
                || super::vault::fingerprint(record).as_ref() != Ok(fingerprint)
            {
                return Err(SshOpenError::into_freeform("凭据绑定不匹配".into()));
            }
            let secret = super::vault::read(record, fingerprint, credential_id)
                .map_err(SshOpenError::into_freeform)?;
            let result = handle
                .authenticate_password(user, secret.as_str())
                .await
                .map_err(|_| SshOpenError::into_freeform("SSH 认证失败".into()))?;
            Ok(result.success())
        }
        SshAuthRecord::Password { password } => {
            if password.is_empty() {
                return Err(SshOpenError::into_freeform(
                    "旧密码未迁移，请在本机核验指纹并重新录入".into(),
                ));
            }
            let r = handle
                .authenticate_password(user, password.clone())
                .await
                .map_err(|_| SshOpenError::into_freeform("SSH 认证失败".into()))?;
            Ok(r.success())
        }
        SshAuthRecord::Key { key_path } => {
            let key = load_secret_key(expand_tilde(key_path), None).map_err(|e| {
                SshOpenError::into_freeform(format!("读取密钥 {key_path} 失败: {e}"))
            })?;
            let hash = handle
                .best_supported_rsa_hash()
                .await
                .map_err(|e| SshOpenError::into_freeform(e.to_string()))?
                .flatten();
            let r = handle
                .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
                .await
                .map_err(|e| SshOpenError::into_freeform(e.to_string()))?;
            Ok(r.success())
        }
        SshAuthRecord::Agent | SshAuthRecord::Auto { .. } | SshAuthRecord::Config { .. } => {
            if !matches!(record.auth, SshAuthRecord::Agent) {
                let mut plan = profile.unwrap_or_default();
                if let SshAuthRecord::Auto {
                    keys,
                    identities_only,
                } = &record.auth
                {
                    plan.keys = keys.clone();
                    plan.identities_only = *identities_only;
                }
                if plan.keys.is_empty() {
                    plan.keys = ["id_ed25519", "id_ecdsa", "id_rsa"]
                        .iter()
                        .map(|file| format!("~/.ssh/{file}"))
                        .collect();
                }
                for path in &plan.keys {
                    let Ok(key) = load_secret_key(expand_tilde(path), None) else {
                        continue;
                    };
                    let hash = handle
                        .best_supported_rsa_hash()
                        .await
                        .map_err(|_| SshOpenError::into_freeform("密钥协商失败".into()))?
                        .flatten();
                    if handle
                        .authenticate_publickey(
                            user,
                            PrivateKeyWithHashAlg::new(Arc::new(key), hash),
                        )
                        .await
                        .map_err(|_| SshOpenError::into_freeform("密钥认证失败".into()))?
                        .success()
                    {
                        return Ok(true);
                    }
                }
                if plan.identities_only {
                    return Ok(false);
                }
            }
            // Keep existing Pageant setups working and support the Windows OpenSSH agent.
            #[cfg(windows)]
            let mut agent = {
                let pageant_first = matches!(record.auth, SshAuthRecord::Agent);
                let mut selected = None;
                for pageant in [pageant_first, !pageant_first] {
                    let result = if pageant {
                        AgentClient::connect_pageant().await.map(|c| c.dynamic())
                    } else {
                        AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent")
                            .await
                            .map(|c| c.dynamic())
                    };
                    if let Ok(client) = result {
                        selected = Some(client);
                        break;
                    }
                }
                selected.ok_or_else(|| {
                    SshOpenError::into_freeform("无法连接 Windows OpenSSH Agent 或 Pageant".into())
                })?
            };
            #[cfg(not(windows))]
            let mut agent = AgentClient::connect_env().await.map_err(|e| {
                SshOpenError::into_freeform(format!("无法连接 SSH Agent(SSH_AUTH_SOCK): {e}"))
            })?;
            let identities = agent
                .request_identities()
                .await
                .map_err(|e| SshOpenError::into_freeform(format!("Agent 列举身份失败: {e}")))?;
            if identities.is_empty() {
                return Err(SshOpenError::into_freeform(
                    "SSH Agent 中没有可用密钥(先 ssh-add)".into(),
                ));
            }
            for id in identities {
                let pk = id.public_key().clone().into_owned();
                let hash = handle
                    .best_supported_rsa_hash()
                    .await
                    .map_err(|e| SshOpenError::into_freeform(e.to_string()))?
                    .flatten();
                if handle
                    .authenticate_publickey_with(user, pk, hash, &mut agent)
                    .await
                    .map_err(|e| SshOpenError::into_freeform(e.to_string()))?
                    .success()
                {
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }
}

// ===== 命令循环 =====

/// 命令循环:路由会话级命令到实例任务。连接级错误 → 标 dead + 关全部实例。
async fn command_loop(
    handle: Handle<HostKeyChecker>,
    record: SshHostRecord,
    cmd_rx: &mut tokio::sync::mpsc::UnboundedReceiver<SshCommand>,
    dead: Arc<AtomicBool>,
) {
    let mut instances: HashMap<String, tokio::sync::mpsc::UnboundedSender<InstanceCmd>> =
        HashMap::new();
    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            SshCommand::Open {
                instance,
                shared,
                reply,
            } => {
                let r = match handle.channel_open_session().await {
                    Ok(mut channel) => match open_pty_shell(&mut channel).await {
                        Ok(()) => {
                            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                            tokio::spawn(instance_task(channel, shared, rx));
                            instances.insert(instance.clone(), tx);
                            tracing::info!(
                                "SSH 实例就绪 {} :: {} ({}@{}:{})",
                                record.id,
                                instance,
                                record.username,
                                record.host,
                                record.port
                            );
                            Ok(())
                        }
                        Err(e) => Err(SshOpenError::into_freeform(format!(
                            "请求 PTY/shell 失败: {e}"
                        ))),
                    },
                    Err(e) => Err(SshOpenError::into_freeform(format!("打开通道失败: {e}"))),
                };
                let failed = r.is_err();
                let _ = reply.send(r);
                if failed && handle.is_closed() {
                    break; // 连接已死 → 走统一收尾
                }
            }
            SshCommand::Write {
                instance,
                data,
                reply,
            } => {
                match instances.get(&instance) {
                    Some(tx) => {
                        if tx.send(InstanceCmd::Data(data, reply)).is_err() {
                            instances.remove(&instance); // 实例任务已退:清理映射
                        }
                    }
                    None => {
                        // 实例不在(已断开):直接回执错误,别让写侧等满 4s
                        let _ = reply.send(Err(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            format!("SSH 实例 {instance} 不在本会话(已断开?)"),
                        )));
                    }
                }
            }
            SshCommand::CloseInstance { instance } => {
                instances.remove(&instance); // drop tx → 实例任务收尾
            }
            SshCommand::Resize {
                instance,
                cols,
                rows,
            } => {
                if let Some(tx) = instances.get(&instance) {
                    let _ = tx.send(InstanceCmd::Resize(cols, rows));
                }
            }
            SshCommand::Shutdown => break, // 设备记录变更/删除 → 统一收尾
        }
    }
    // 统一收尾:命令通道关闭(会话被重建/进程退出)或连接死亡
    dead.store(true, Ordering::Release);
    let _ = handle
        .disconnect(russh::Disconnect::ByApplication, "bye", "Serial Studio")
        .await;
}

/// 请求 PTY(80×24 初始,后续 resize 跟随) + 交互 shell。
async fn open_pty_shell(channel: &mut Channel<client::Msg>) -> Result<(), russh::Error> {
    channel
        .request_pty(false, "xterm-256color", 80, 24, 0, 0, &[])
        .await?;
    channel.request_shell(true).await?;
    Ok(())
}

/// 实例任务:独占 Channel。写/resize 经 InstanceCmd(select 内不触碰 channel,
/// 借用无冲突);通道数据 → shared.push;通道结束/命令源消失 → shared 置 closed。
async fn instance_task(
    mut channel: Channel<client::Msg>,
    shared: Arc<SshSharedIo>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<InstanceCmd>,
) {
    let done = std::sync::Arc::new(AtomicBool::new(false));
    let closer = |done: &AtomicBool| {
        // 幂等:首个关闭原因生效
        if !done.swap(true, Ordering::AcqRel) {
            shared.close_with_error(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "SSH 会话已结束",
            ));
        }
    };
    loop {
        let cmd = tokio::select! {
            biased;
            c = rx.recv() => match c {
                Some(c) => c,
                None => break, // 命令源消失(实例关闭) → 收尾
            },
            msg = channel.wait() => {
                match msg {
                    Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                        shared.push(&data);
                        continue;
                    }
                    Some(_) => continue, // XonXoff / ExitStatus 等控制消息,忽略
                    None => break, // 通道关闭(Eof/Close/断连)
                }
            }
        };
        // select 之外串行执行 channel 写——&mut 借用无冲突
        match cmd {
            InstanceCmd::Data(data, reply) => {
                let r = channel.data_bytes(data).await.map_err(|e| {
                    std::io::Error::new(std::io::ErrorKind::ConnectionReset, e.to_string())
                });
                let _ = reply.send(r);
            }
            InstanceCmd::Resize(cols, rows) => {
                let _ = channel.window_change(cols, rows, 0, 0).await;
            }
        }
    }
    closer(&done);
}
