//! 单台远程设备的连接客户端:一条 WS 到远端 ss,管理该设备全部端口的
//! 打开/写入/关闭/别名转发与数据帧分发。
//!
//! 状态机:Connecting → Connected(reader + writer + watchdog)→ 断开 → 退避重连
//! (1s×2^n ±20% jitter,cap 30s;连接成功即归零)。断开时:广播 Offline、关闭本设备
//! 全部在用端口的 IO 状态(read 返 Err → drainer 走断开路径)、清在途回执;远端
//! release_all 自动释放远端占有,无需显式 close。
//!
//! 对外只暴露同步入口(open_blocking 等,在 manager 的 spawn_blocking 里调),
//! 与异步会话经 unbounded 命令通道 + std mpsc 回执交互。命令通道由 writer 独占
//! 消费(单写者保序:open/write/close 同通道,close 不走旁路)。
//!
//! 地址找回(绑定 MAC 的设备):连接在**网络层**失败(无地址/超时/拒绝/无路由)时,在
//! 现有重连周期内查已有发现结果(不发起扫描)。远程服务的连接身份就是 URL 里的主机,
//! 无法在发送敏感信息前验证"原服务",所以首版只提示候选、由用户核对后修改目标,
//! 不自动切换;等待用户选择期间暂停自动重试。

use std::io;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use ss_core::{RemoteDevice, SerialConfig, SerialError};
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use crate::discovery::{original_ips, Kind, Notice, Origin, Peer, Plan, Recovery};
use crate::protocol::{parse_data_frame, ClientMsg, DeviceStateView, ServerMsg};
use crate::PortView;

use super::port_io::{read_timeout_of, RemotePortIo, RemoteSharedIo};
use super::{DeviceCommand, DeviceEvent};

/// 心跳参数(对齐前端 transport.ts:10s 一探,20s 无入站判死)。
const PING_INTERVAL: Duration = Duration::from_secs(10);
const DEAD_AFTER: Duration = Duration::from_secs(20);
/// 连接超时(含 TCP + WS 握手)。
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// open/set_alias 回执等待。
const RPC_TIMEOUT: Duration = Duration::from_secs(10);
/// writer 单次发送超时(背压/半开防护):超时视为断连。
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
/// 身份握手等 Version 应答的超时:正常对端(含旧版,应答无 id)毫秒级返回;
/// 全无应答(手写桩/故障对端)超时后放弃学习,保持占位段名。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) trait DeviceSocket:
    tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin
{
}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> DeviceSocket for T {}
pub(crate) type WsStream = WebSocketStream<Box<dyn DeviceSocket>>;
type WsSink = SplitSink<WsStream, Message>;
const HTTP_PAIR_PROTOCOL: &str = "serial-studio.access.v1";

/// 设备连接失败的分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConnectError {
    /// 网络层不可达(无地址/超时/拒绝/无路由):对端还没来得及表态,地址可能已变——
    /// 绑定了 MAC 时可据此查找新地址。
    Unreachable { message: String },
    /// 配置、证书、访问验证或协议问题:保留原错误,不触发换址。
    Fatal(String),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unreachable { message } | Self::Fatal(message) => message,
        })
    }
}

// connect_device 里除 TCP 拨号外的失败都是 Fatal:字符串错误一律归此类。
impl From<&str> for ConnectError {
    fn from(message: &str) -> Self {
        Self::Fatal(message.to_owned())
    }
}
impl From<String> for ConnectError {
    fn from(message: String) -> Self {
        Self::Fatal(message)
    }
}

pub(crate) async fn connect_device(
    dev: &RemoteDevice,
    token: Option<&str>,
    verify: bool,
) -> Result<(WsStream, Option<Peer>), ConnectError> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::{
        header::SEC_WEBSOCKET_PROTOCOL, HeaderValue, StatusCode,
    };
    let port = dev.secure_port.unwrap_or(dev.port);
    let host = dev.host.trim_start_matches('[').trim_end_matches(']');
    let authority = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let secure = dev.secure_port.is_some();
    if dev.tls_only && (!secure || dev.verify_http){return Err("WSS 配置无效".into())}
    let requires_verification = dev.requires_verification();
    if requires_verification && token.is_none() && !verify {
        return Err("远程设备需要验证码".into());
    }
    if verify && !requires_verification {
        return Err("请先为远程设备配置 HTTPS 或 HTTP 验证".into());
    }
    let scheme = if secure { "wss" } else { "ws" };
    let path = if verify { "/ws?access_pair=1" } else { "/ws" };
    let mut request = format!("{scheme}://{authority}{path}")
        .into_client_request()
        .map_err(|e| e.to_string())?;
    let http_pair = verify && !secure;
    if http_pair {
        request.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static(HTTP_PAIR_PROTOCOL),
        );
    }
    if let Some(token) = token.filter(|_| requires_verification) {
        let value = format!("Bearer {token}")
            .parse()
            .map_err(|_| "远程授权凭证无效")?;
        request.headers_mut().insert("Authorization", value);
    }
    let tcp = crate::endpoint::connect(host, port).await.map_err(|e| ConnectError::Unreachable {
        message: e.to_string(),
    })?;
    let peer = Peer::capture(&tcp);
    if let Err(error) = tcp.set_nodelay(true) {
        tracing::warn!("WS TCP_NODELAY: {error}");
    }
    let stream: Box<dyn DeviceSocket> = if secure {
        let config = tls_client_config()?;
        let name = tokio_rustls::rustls::pki_types::ServerName::try_from(host.to_owned())
            .map_err(|_| "HTTPS 主机名无效")?;
        Box::new(
            tokio_rustls::TlsConnector::from(config)
                .connect(name, tcp)
                .await
                .map_err(|e| e.to_string())?,
        )
    } else {
        Box::new(tcp)
    };
    let (socket, response) = tokio_tungstenite::client_async(request, stream)
        .await
        .map_err(|e| {
            if http_pair
                && matches!(&e, tokio_tungstenite::tungstenite::Error::Http(response)
            if [StatusCode::FORBIDDEN, StatusCode::NOT_FOUND].contains(&response.status()))
            {
                return "远程设备未开启 HTTP 访问验证或版本不支持".into();
            }
            e.to_string()
        })?;
    if http_pair
        && response
            .headers()
            .get(SEC_WEBSOCKET_PROTOCOL)
            .and_then(|header| header.to_str().ok())
            != Some(HTTP_PAIR_PROTOCOL)
    {
        return Err("远程设备未开启 HTTP 访问验证或版本不支持".into());
    }
    Ok((socket, peer))
}

#[tokio::test]
#[ignore = "requires SS_TEST_LOCAL_HOST running Serial Studio on port 18700"]
async fn measure_local_ws() {
    let dev = RemoteDevice {
        mac: None,
        host: std::env::var("SS_TEST_LOCAL_HOST").unwrap(),
        port: 18700,
        id: "probe".into(),
        nickname: None,
        secure_port: None,
        tls_only: false,
        verify_http: false,
    };
    let start = std::time::Instant::now();
    let (mut ws, _) = tokio::time::timeout(CONNECT_TIMEOUT, connect_device(&dev, None, false))
        .await
        .unwrap()
        .unwrap();
    println!("WebSocket handshake {:?}", start.elapsed());
    let _ = ws.close(None).await;
}

fn tls_client_config() -> Result<Arc<tokio_rustls::rustls::ClientConfig>, String> {
    use tokio_rustls::rustls::{crypto::ring, ClientConfig, RootCertStore};
    static CONFIG: std::sync::OnceLock<Arc<ClientConfig>> = std::sync::OnceLock::new();
    if let Some(config) = CONFIG.get() {
        return Ok(config.clone());
    }
    let certs = rustls_native_certs::load_native_certs();
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(certs.certs);
    if roots.is_empty() {
        return Err("系统没有可用于验证 HTTPS 的受信证书".into());
    }
    let config = Arc::new(
        ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    Ok(CONFIG.get_or_init(|| config).clone())
}

pub(super) async fn verify_access(dev: &RemoteDevice, code: &str) -> Result<String, String> {
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        let (mut socket, _) = connect_device(dev, None, true)
            .await
            .map_err(|e| e.to_string())?;
        socket
            .send(Message::Text(serde_json::json!({"code": code}).to_string()))
            .await
            .map_err(|e| e.to_string())?;
        let Some(Ok(Message::Text(text))) = socket.next().await else {
            return Err("远程设备没有返回验证结果".into());
        };
        let reply: serde_json::Value =
            serde_json::from_str(&text).map_err(|_| "远程设备不支持此验证协议")?;
        reply
            .get("token")
            .and_then(|v| v.as_str())
            .filter(|v| v.len() == 64 && v.bytes().all(|c| c.is_ascii_hexdigit()))
            .map(str::to_owned)
            .ok_or_else(|| {
                reply
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("远程设备验证失败")
                    .to_owned()
            })
    })
    .await
    .map_err(|_| "远程设备验证超时".to_string())?
}

/// 在途回执(open/set_alias 的 Result、write 的 io 结果)。路由两级:
/// - 新↔新(回执带 req):按 `req` 精确配对——同端口 close/write 的 Ok 不会
///   误配在途 open(close 的 Ok 只匹配 close 自己的 req,无 pending 即丢弃);
/// - 旧版远端(回执无 req):回退端口匹配;写回执连 port 都没有时按 FIFO
///   配对最老在途回执(命令单通道保序,旧版同步写完才回,顺序即配对)。
///
/// Result 的 Ok 载荷 = 服务端实际打开的远端线名(Acquired.resolved;别名解析后
/// 可能不同于请求串——open_blocking 据此以真名登记 IO,帧分发才不 miss)。
pub(crate) enum PendingReply {
    Result {
        port: String,
        req: u64,
        reply: std::sync::mpsc::Sender<Result<(String,Option<u64>), String>>,
    },
    Write {
        port: String,
        req: u64,
        reply: super::WriteReply,
    },
}

/// 设备共享态:连接重建后复用(cmd_tx 不换,外部 sender 恒有效)。
pub(crate) struct DeviceInner {
    pub(crate) dev: RemoteDevice,
    /// 当前昵称(rename 经 update_registry 原地更新,不重建连接)。dev.nickname
    /// 只是构造时快照——**读昵称一律走 nickname()**,重建场景(reconnect/adopt)
    /// 以本格覆盖快照,防改名后回退旧名。
    pub(crate) nickname: std::sync::RwLock<Option<String>>,
    /// 本机实例 id(握手自报用;段名=实例 id 的身份交换)。
    pub(crate) self_id: String,
    /// 所属 manager 的 weak 引用(握手学到对端实例 id 时反向调 adopt;
    /// Weak 防 Arc 循环——manager 持本 client 的 Arc)。
    pub(crate) owner: std::sync::Weak<super::DeviceClientManager>,
    pub(crate) online: AtomicBool,
    peer: Mutex<Option<Peer>>,
    /// 当前 MAC 绑定。dev 是构造时快照——绑定变化经 update_registry 原地更新,
    /// **读绑定一律走 [`DeviceClient::mac`]**。
    pub(crate) mac: RwLock<Option<String>>,
    /// 地址找回(候选来源 + 通知出口)。
    pub(crate) recovery: Recovery,
    /// 已因原地址不可达提示过候选,正在等用户选择:期间暂停自动重试,避免重复提示。
    pub(crate) waiting: AtomicBool,
    /// 用户决定/绑定变化的通知。watch 保留最新值,先决定后等待也不丢唤醒。
    pub(crate) decision: tokio::sync::watch::Sender<u64>,
    pub(crate) binary_write: AtomicBool,
    pub(crate) numbered_replies: AtomicBool,
    /// 命令通道(writer 独占消费;断连期间的积压在新会话开始时被丢弃——陈旧
    /// Open/Write 重放会打开无人对账的端口/突发打到串口设备)。
    pub(crate) cmd_tx: tokio::sync::mpsc::UnboundedSender<DeviceCommand>,
    /// 远端线名 → 在用端口的 IO 状态(**Weak**:句柄释放即条目失效,帧分发
    /// upgrade 失败自动清——不阻 PortIo 生命周期,正常关闭不留残留)。
    pub(crate) ports: Mutex<Vec<(String, std::sync::Weak<RemoteSharedIo>)>>,
    /// 远端上报的端口列表缓存(list 合并用,PortView 含远端别名)。
    pub(crate) cached_ports: Mutex<Vec<PortView>>,
    /// 在途回执表。
    pub(crate) pending: Mutex<Vec<PendingReply>>,
    /// 主动停止标记(remove 设备/断开按钮)→ run loop 不再重连。
    pub(crate) stopped: AtomicBool,
    /// 离线已广播闩锁。语义:**进入离线态的第一拍必发事件,重试环内不刷屏**——
    /// 初态 Connecting 的首次失败也发(否则远端暂不可达的新设备永远停在
    /// "连接中…",用户看不见后台退避重连在跑,只能手点"重连设备");此后重复
    /// 失败静默,直到下次成功上线把闩锁复位(session 入口)。
    pub(crate) announced: AtomicBool,
    /// 会话取消信号(stop 触发,活跃 session 的 select 监听——仅靠 stopped 标志
    /// 会话感知不到,而自己的心跳 Ping/Pong 会持续刷新"无入站判死",连接永不退出)。
    pub(crate) session_stop: tokio::sync::Notify,
    /// 请求关联 id 发放器(writer 每条 Open/Write/SetAlias 取一个,回执按此配对)。
    next_req: AtomicU64,
}

pub struct DeviceClient {
    inner: Arc<DeviceInner>,
    /// 命令接收端(仅 run 启动时取一次)。
    cmd_rx: tokio::sync::Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<DeviceCommand>>>,
    device_bus: broadcast::Sender<DeviceEvent>,
    meta_bus: broadcast::Sender<()>,
}

impl DeviceClient {
    pub(crate) fn new(
        dev: RemoteDevice,
        self_id: String,
        owner: std::sync::Weak<super::DeviceClientManager>,
        device_bus: broadcast::Sender<DeviceEvent>,
        meta_bus: broadcast::Sender<()>,
        recovery: Recovery,
    ) -> Self {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let nickname = std::sync::RwLock::new(dev.nickname.clone());
        let mac = std::sync::RwLock::new(dev.mac.clone());
        Self {
            inner: Arc::new(DeviceInner {
                dev,
                nickname,
                self_id,
                owner,
                online: AtomicBool::new(false),
                peer: Mutex::new(None),
                mac,
                recovery,
                waiting: AtomicBool::new(false),
                decision: tokio::sync::watch::Sender::new(0),
                binary_write: AtomicBool::new(false),
                numbered_replies: AtomicBool::new(false),
                cmd_tx,
                ports: Mutex::new(Vec::new()),
                cached_ports: Mutex::new(Vec::new()),
                pending: Mutex::new(Vec::new()),
                stopped: AtomicBool::new(false),
                announced: AtomicBool::new(false),
                session_stop: tokio::sync::Notify::new(),
                next_req: AtomicU64::new(1),
            }),
            cmd_rx: tokio::sync::Mutex::new(Some(cmd_rx)),
            device_bus,
            meta_bus,
        }
    }

    /// 设备记录(id/host/port 恒可靠;nickname 是构造快照,读当前昵称用 [`nickname`](Self::nickname))。
    pub fn device(&self) -> &RemoteDevice {
        &self.inner.dev
    }

    /// 当前昵称(rename 原地更新后的权威值)。
    pub fn nickname(&self) -> Option<String> {
        self.inner.nickname.read().unwrap().clone()
    }

    /// 原地更新昵称(update_registry:同 id 同地址仅昵称变)——不触碰连接。
    pub fn set_nickname(&self, n: Option<String>) {
        *self.inner.nickname.write().unwrap() = n;
    }

    /// 当前 MAC 绑定。
    pub fn mac(&self) -> Option<String> {
        self.inner.mac.read().unwrap().clone()
    }

    /// 原地更新 MAC 绑定(update_registry:同 id 同地址仅绑定变)——不触碰连接。
    /// 若正等待用户就旧绑定选地址,恢复自动重试(旧候选已不适用)。
    pub fn set_mac(&self, mac: Option<String>) {
        *self.inner.mac.write().unwrap() = mac;
        self.inner.waiting.store(false, Ordering::Relaxed);
        self.inner.decision.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// 端口列表缓存快照(列表合并用)。
    pub(crate) fn cached_ports_snapshot(&self) -> Vec<PortView> {
        self.inner.cached_ports.lock().unwrap().clone()
    }

    pub(super) fn online_peer(&self) -> Option<Peer> {
        let peer = self.inner.peer.lock().unwrap();
        if self.online() && !self.inner.stopped.load(Ordering::Relaxed) {
            *peer
        } else {
            None
        }
    }

    pub fn online(&self) -> bool {
        self.inner.online.load(Ordering::Relaxed)
    }

    /// 设备状态快照(Devices 推送用)。host/port 随行——前端按地址把学习到的
    /// 实例 id 对齐回 remotes 条目(占位 id 替换)。
    pub fn state_view(&self) -> DeviceStateView {
        DeviceStateView {
            id: self.inner.dev.id.clone(),
            online: self.online(),
            host: self.inner.dev.host.clone(),
            port: self.inner.dev.port,
        }
    }

    /// 打开远端端口(同步,manager 的 spawn_blocking 里调)。
    /// 成功时登记 RemoteSharedIo(Weak)并返回 PortIo 句柄;设备离线直接报错。
    /// 线名先规范化(剥遗留 local::,裸名保持裸名)——远端回的数据帧/Acquired 都用
    /// 远端侧键(入站同规则归一),登记键与之一致,分发/路由才不 miss。
    pub fn open_blocking(
        &self,
        port: &str,
        config: &SerialConfig,
    ) -> Result<Box<dyn ss_core::PortIo>, SerialError> {
        let port = ss_core::normalize_port_key(port);
        if !self.online() {
            return Err(SerialError::OpenFailed {
                port: format!("{}::{}", self.inner.dev.id, port),
                message: format!("设备 {}({}) 未连接", self.inner.dev.id, self.inner.dev.host),
                detail: None,
            });
        }
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<Result<(String,Option<u64>), String>>();
        self.inner
            .cmd_tx
            .send(DeviceCommand::Open {
                port: port.clone(),
                config: config.clone(),
                reply: reply_tx,
            })
            .map_err(|_| SerialError::OpenFailed {
                port: port.clone(),
                message: "设备连接已断开".into(),
                detail: None,
            })?;
        match reply_rx.recv_timeout(RPC_TIMEOUT) {
            Ok(Ok((wire,instance))) => {
                // 以服务端实际打开的线名登记(Acquired.resolved):别名后缀寻址时
                // 远端 map 键 ≠ 请求串,数据帧按远端 map 键出站——登记键必须一致。
                let shared = Arc::new(RemoteSharedIo::new(read_timeout_of(config)));
                let mut ports = self.inner.ports.lock().unwrap();
                ports.retain(|(_, w)| w.upgrade().is_some()); // 顺带清已失效条目
                ports.push((wire.clone(), Arc::downgrade(&shared)));
                Ok(Box::new(RemotePortIo::new(
                    shared,
                    self.inner.cmd_tx.clone(),
                    Arc::clone(&self.inner),
                    wire,
                    instance,
                )))
            }
            Ok(Err(msg)) => Err(SerialError::OpenFailed {
                port: format!("{}::{}", self.inner.dev.id, port),
                message: format!("远端打开失败: {}", msg),
                detail: None,
            }),
            Err(_) => {
                // 超时:挂起的回执可能晚到,清掉防泄漏(晚到的 acquired 找不到就丢弃)
                drop_pending_result(&self.inner, port.as_str());
                Err(SerialError::OpenFailed {
                    port,
                    message: "远端打开超时".into(),
                    detail: None,
                })
            }
        }
    }

    /// 设置远端端口别名(转发 WS set_alias——别名归端口所在机器)。
    pub fn set_alias_blocking(&self, port: &str, alias: Option<String>) -> Result<(), String> {
        let port = ss_core::normalize_port_key(port);
        if !self.online() {
            return Err(format!("设备 {} 未连接", self.inner.dev.id));
        }
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<Result<(String,Option<u64>), String>>();
        self.inner
            .cmd_tx
            .send(DeviceCommand::SetAlias {
                port: port.to_string(),
                alias,
                reply: reply_tx,
            })
            .map_err(|_| "设备连接已断开".to_string())?;
        match reply_rx.recv_timeout(RPC_TIMEOUT) {
            // 载荷(解析后线名)对 set_alias 无意义,只看成败
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(_) => {
                drop_pending_result(&self.inner, port.as_str());
                Err("远端设置别名超时".into())
            }
        }
    }

    /// 主动停止(不重连)。remove/断开/重连设备时用:置标志 + 取消活跃会话
    /// (否则心跳 Ping/Pong 持续刷新看门狗,WS 无限存活成幽灵连接,远端占有权泄漏)。
    pub fn stop(&self) {
        self.inner.stopped.store(true, Ordering::Relaxed);
        self.inner.session_stop.notify_waiters();
        self.set_offline("设备已移除");
    }

    /// 绑定了 MAC 且配置地址是 IPv4 字面量时,返回已被有效邻居记录证明属于其它设备
    /// 的那个地址——不应再向它拨号(连上也是别的主机)。
    fn taken_over(&self) -> Option<Ipv4Addr> {
        let bound = self.mac()?;
        let ip = self
            .inner
            .dev
            .host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<Ipv4Addr>()
            .ok()?;
        if self.inner.recovery.foreign(bound.as_str(), &[ip]).is_empty() {
            return None;
        }
        Some(ip)
    }

    /// 一次连接尝试。配置地址已被其它设备占用时直接判为不可达,不拨号。
    async fn dial(
        &self,
        token: Option<&str>,
        taken_over: Option<Ipv4Addr>,
    ) -> Result<(WsStream, Option<Peer>), ConnectError> {
        if let Some(ip) = taken_over {
            return Err(ConnectError::Unreachable {
                message: format!("配置地址 {ip} 当前属于其它设备(MAC 与绑定不符),未向它发起连接"),
            });
        }
        tokio::time::timeout(
            CONNECT_TIMEOUT,
            connect_device(&self.inner.dev, token, false),
        )
        .await
        .unwrap_or(Err(ConnectError::Unreachable {
            message: "连接超时".into(),
        }))
    }

    /// 原目标不可达且绑定了 MAC:查**已有**发现结果(邻居表 + 扫描缓存,不发起扫描)。
    /// 有新候选即提示用户核对;配置地址已被其它设备占用时即使没找到新地址也要说明
    /// 原因(`taken_over`)。返回 true = 已提示并进入等待,调用方暂停自动重试。
    async fn suggest(&self, reason: String, taken_over: bool) -> bool {
        let Some(mac) = self.mac() else {
            return false;
        };
        // 没有界面在接收提示(headless / 独立 ss-server):不进入等待,照常重试
        if !self.inner.recovery.watched() {
            return false;
        }
        let original = original_ips(&self.inner.dev.host).await;
        let candidates = match self.inner.recovery.plan(&mac, &original, &original) {
            Plan::None if !taken_over => return false,
            Plan::None => vec![],
            Plan::One(candidate) => vec![candidate],
            Plan::Ask(candidates) => candidates,
        };
        tracing::info!(
            "设备 {}({}) 原地址不可达,发现绑定 MAC 的其它地址 {} 个,等待用户选择",
            self.inner.dev.id,
            self.inner.dev.host,
            candidates.len()
        );
        self.inner.waiting.store(true, Ordering::Relaxed);
        self.inner.recovery.announce(Notice {
            kind: Kind::Remote,
            id: self.inner.dev.id.clone(),
            origin: Origin::Session,
            host: self.inner.dev.host.clone(),
            reason,
            candidates,
            used: None,
            save_token: None,
        });
        true
    }

    fn set_offline(&self, reason: &str) {
        // 状态沿闸门:Online→Offline 必发(was_online);初态 Connecting 的首次失败
        // 也发(闩锁未扣);重试环内的重复失败静默(已扣)——否则每次退避重试都
        // 推一次 Devices 快照,多设备多客户端下放大成消息风暴。
        let was_online = self.inner.online.swap(false, Ordering::Relaxed);
        *self.inner.peer.lock().unwrap() = None;
        let already_announced = self.inner.announced.swap(true, Ordering::Relaxed);
        if !was_online && already_announced {
            return;
        }
        // 关闭在用端口的 IO 状态(唤醒阻塞 read → port_task 走断开路径)
        let closed: Vec<Arc<RemoteSharedIo>> = {
            let mut ports = self.inner.ports.lock().unwrap();
            ports.drain(..).filter_map(|(_, w)| w.upgrade()).collect()
        };
        for io in closed {
            io.close_with_error(io::Error::new(io::ErrorKind::ConnectionAborted, reason));
        }
        // 在途回执全部失败(尽快让调用方拿错;recv_timeout 兜底之外的快速路径)
        let drained: Vec<PendingReply> = self.inner.pending.lock().unwrap().drain(..).collect();
        for p in drained {
            match p {
                PendingReply::Result { reply, .. } => {
                    let _ = reply.send(Err(reason.to_string()));
                }
                PendingReply::Write { reply, .. } => {
                    reply.send(Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        reason,
                    )));
                }
            }
        }
        // 缓存列表 opened 置 false(防 UI 假绿灯;条目保留供展示)
        self.inner
            .cached_ports
            .lock()
            .unwrap()
            .iter_mut()
            .for_each(|p| p.info.opened = false);
        let _ = self.device_bus.send(DeviceEvent::Offline {
            dev_id: self.inner.dev.id.clone(),
        });
        let _ = self.meta_bus.send(());
    }

    /// 连接主循环。由 DeviceClientManager::start spawn(每设备一次)。
    pub(crate) async fn run(self: Arc<Self>) {
        let cmd_rx = match self.cmd_rx.lock().await.take() {
            Some(rx) => rx,
            None => return, // 已启动(幂等保护)
        };
        // 共享接收端:每个连接会话的 writer 持一份 clone(重连后新 writer 继续
        // 消费同一通道,外部 sender 恒有效;writer 串行消费,锁无竞争)
        let cmd_rx = Arc::new(tokio::sync::Mutex::new(cmd_rx));
        let mut backoff = Duration::from_secs(1);
        loop {
            if self.inner.stopped.load(Ordering::Relaxed) {
                return;
            }
            // 等待用户选择新地址期间暂停自动重试(避免重复提示);用户改址/忽略会
            // 重建或停止本 client,绑定变化经 set_mac 唤醒后继续。
            if self.inner.waiting.load(Ordering::Relaxed) {
                let mut decision = self.inner.decision.subscribe();
                tokio::select! {
                    _ = self.inner.session_stop.notified() => {},
                    _ = decision.changed() => {},
                }
                continue;
            }
            let token = self
                .inner
                .owner
                .upgrade()
                .and_then(|owner| owner.credential(&self.inner.dev));
            let taken_over = self.taken_over();
            let connected = self.dial(token.as_deref(), taken_over).await;
            let mut unreachable: Option<String> = None;
            match connected {
                Ok((ws, peer)) => {
                    tracing::info!("设备 {}({}) 已连接", self.inner.dev.id, self.inner.dev.host);
                    backoff = Duration::from_secs(1);
                    self.session(ws, peer, Arc::clone(&cmd_rx)).await;
                }
                Err(ConnectError::Unreachable { message }) => {
                    tracing::info!(
                        "设备 {}({}) 不可达: {}",
                        self.inner.dev.id,
                        self.inner.dev.host,
                        message
                    );
                    unreachable = Some(message);
                }
                Err(ConnectError::Fatal(e)) => {
                    tracing::info!(
                        "设备 {}({}) 连接失败: {}",
                        self.inner.dev.id,
                        self.inner.dev.host,
                        e
                    );
                }
            }
            if self.inner.stopped.load(Ordering::Relaxed) {
                return;
            }
            self.set_offline("设备连接断开");
            if let Some(reason) = unreachable {
                if self.suggest(reason, taken_over.is_some()).await {
                    continue; // 已提示:暂停重试,等用户决定
                }
            }
            // 退避:1s×2^n ±20% jitter,cap 30s
            let jitter = 0.8 + (simple_rand() % 40) as f64 / 100.0;
            let wait = backoff.mul_f64(jitter);
            tracing::info!("设备 {} 将在 {:.1?} 后重连", self.inner.dev.id, wait);
            tokio::time::sleep(wait).await;
            backoff = std::cmp::min(backoff * 2, Duration::from_secs(30));
        }
    }

    /// 单次连接会话:reader + writer + watchdog。命令通道经 Arc 共享给本会话 writer。
    async fn session(
        &self,
        ws: WsStream,
        peer: Option<Peer>,
        cmd_rx: Arc<tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<DeviceCommand>>>,
    ) {
        let (sink, mut stream) = ws.split();
        let sink = Arc::new(tokio::sync::Mutex::new(sink));

        // 清空断连期间积压的陈旧命令(在置 online **之前**——此后到达的新命令安全):
        // 陈旧 Open 重放会在远端打开无人对账的端口;陈旧 Write 积压重连后突发打到
        // 串口设备(对 AT 类设备是数据污染)。置 online 前发送方(open/write/set_alias
        // 的 online 检查)全部拒绝,无误删窗口。
        {
            let mut rx = cmd_rx.lock().await;
            let dropped = rx.try_recv().is_ok();
            while rx.try_recv().is_ok() {}
            if dropped {
                tracing::info!("设备 {} 丢弃断连期间积压的陈旧命令", self.inner.dev.id);
            }
        }

        // —— 握手:身份交换(段名=实例 id 的根基)。自报本机实例 id,等对端
        // Version 应答;学到的对端实例 id ≠ 当前段名(占位 uuid)时上报 manager
        // adopt(删旧建新,新 client 以学习 id 重连,幂等不再迁),本会话终止。
        // **学习先于 online**:open/列表/别名永远只见过学习 id,无端口键迁移。
        // 旧版对端应答无 instance_id(或全无应答)→ 放弃/超时,保持占位段名,
        // 行为与旧版对端完全一致(谓词结构判据兜底)。等待期间的先导消息
        // (hub 连接即推 Ports/Devices 快照)缓存重放,不丢。
        let (peer_id, binary_write, buffered) = match self.handshake_identity(&sink, &mut stream).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("设备 {} 握手失败: {}", self.inner.dev.id, e);
                return; // 连接级失败,走 run 的重连路径
            }
        };
        if let Some(peer) = peer_id {
            if peer != self.inner.dev.id {
                let adopted = self
                    .inner
                    .owner
                    .upgrade()
                    .map(|m| m.adopt_device_id(&self.inner.dev.id, &peer))
                    .unwrap_or(false);
                if adopted {
                    return; // 已重建为学习 id,本会话(旧 client)功成身退
                }
                // 未迁移(冲突/旧条目消失):继续用当前段名上线
            }
        }
        for msg in buffered {
            match msg {
                Message::Text(t) => self.handle_server_text(&t),
                Message::Binary(b) => self.handle_data_frame(&b),
                _ => {}
            }
        }

        // 上线:广播 + 拉初始端口列表。
        // 自连(把本机地址注册为远程设备)是合法形态——环检测(段重复 + 语义判据)
        // 保证列表不增殖;open 镜像口路由回本机 manager,即本地口的远程视图,
        // 占有权语义照常(附加到同一端口)。
        *self.inner.peer.lock().unwrap() = peer;
        self.inner.numbered_replies.store(false, Ordering::Release);
        self.inner.binary_write.store(binary_write, Ordering::Release);
        self.inner.online.store(true, Ordering::Relaxed);
        // 复位离线闩锁:本轮在线期间的断开要走"必发"沿;再次失败也重新广播
        self.inner.announced.store(false, Ordering::Relaxed);
        let _ = self.device_bus.send(DeviceEvent::Online {
            dev_id: self.inner.dev.id.clone(),
        });
        let _ = self.meta_bus.send(());
        if let Err(e) = sink_send_json(&sink, &ClientMsg::List).await {
            tracing::warn!("设备 {} 发送 list 失败: {}", self.inner.dev.id, e);
        }

        // writer:命令通道 → JSON → sink(独立任务,发送超时视为断连经 oneshot 通知主循环)
        let (writer_dead_tx, mut writer_dead_rx) = tokio::sync::oneshot::channel::<()>();
        let writer = tokio::spawn({
            let sink = Arc::clone(&sink);
            let inner = Arc::clone(&self.inner);
            let cmd_rx = cmd_rx;
            async move {
                loop {
                    // 锁内等消息:单 writer 消费,锁无竞争;会话切换时旧 writer 被
                    // abort(await 点安全释放锁),新 writer 接管同一通道
                    let cmd = cmd_rx.lock().await.recv().await;
                    match cmd {
                        Some(cmd) => {
                            if let Err(e) = handle_command(&sink, &inner, cmd, binary_write).await {
                                tracing::warn!("设备 {} 发送命令失败: {}", inner.dev.id, e);
                                let _ = writer_dead_tx.send(());
                                return;
                            }
                        }
                        None => return, // manager 侧 drop(进程关闭)
                    }
                }
            }
        });

        let mut ping_tick = tokio::time::interval(PING_INTERVAL);
        ping_tick.tick().await; // interval 首个 tick 立即完成,跳过
        let mut last_inbound = tokio::time::Instant::now();

        loop {
            tokio::select! {
                msg = stream.next() => {
                    match msg {
                        Some(Ok(Message::Text(text))) => {
                            last_inbound = tokio::time::Instant::now();
                            self.handle_server_text(&text);
                        }
                        Some(Ok(Message::Binary(bin))) => {
                            last_inbound = tokio::time::Instant::now();
                            self.handle_data_frame(&bin);
                        }
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => {
                            last_inbound = tokio::time::Instant::now(); // 协议层应答由 tungstenite 自动处理
                        }
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                        _ => {}
                    }
                }
                _ = ping_tick.tick() => {
                    // 协议层探活(客户端可发真 Ping,不受浏览器限制)。
                    // 发送必须包超时:半开连接下 TCP 缓冲满会让 send 永久 pending,
                    // select 分支 handler 阻塞 = 整个会话(含看门狗)停摆。
                    if last_inbound.elapsed() > DEAD_AFTER {
                        tracing::warn!(
                            "设备 {} 心跳超时({:?} 无入站),断开重连",
                            self.inner.dev.id, last_inbound.elapsed()
                        );
                        break;
                    }
                    let ping = async { sink.lock().await.send(Message::Ping(Vec::new())).await };
                    match tokio::time::timeout(SEND_TIMEOUT, ping).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            tracing::warn!("设备 {} 发送 Ping 失败: {}", self.inner.dev.id, e);
                            break;
                        }
                        Err(_) => {
                            tracing::warn!("设备 {} 发送 Ping 超时(半开?),断开重连", self.inner.dev.id);
                            break;
                        }
                    }
                }
                _ = &mut writer_dead_rx => {
                    tracing::warn!("设备 {} 写通道死亡,断开重连", self.inner.dev.id);
                    break;
                }
                _ = self.inner.session_stop.notified() => {
                    // stop()(断开/删除/重连设备):取消活跃会话——WS 随 sink/stream
                    // drop 关闭,远端 release_all 释放占有,run 循环见 stopped 退出
                    tracing::info!("设备 {} 会话被主动停止", self.inner.dev.id);
                    break;
                }
            }
        }

        // 会话结束:停 writer(set_offline 由 run 统一做,此处只等 writer 退出)
        writer.abort();
        let _ = writer.await;
    }

    /// 握手身份交换(段名=实例 id 的根基):发 Version 自报本机实例 id,
    /// 等对端 Version 应答。返回 (对端实例 id——应答缺失/超时为 None——,
    /// 先导消息缓存)。hub 建连即推的 Ports/Devices 快照会先于 Version 应答
    /// 到达,缓存后由调用方重放,不丢。连接在握手期间断开返回 Err(走重连)。
    async fn handshake_identity(
        &self,
        sink: &Arc<tokio::sync::Mutex<WsSink>>,
        stream: &mut SplitStream<WsStream>,
    ) -> Result<(Option<String>, bool, Vec<Message>), String> {
        sink_send_json(
            sink,
            &ClientMsg::Version {
                instance_id: Some(self.inner.self_id.clone()),
            },
        )
        .await
        .map_err(|e| format!("发送 version 失败: {e}"))?;
        let mut buffered = Vec::new();
        let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
        loop {
            let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remain.is_zero() {
                tracing::debug!(
                    "设备 {} 握手等 version 应答超时,放弃身份学习(保持占位段名)",
                    self.inner.dev.id
                );
                return Ok((None, false, buffered));
            }
            match tokio::time::timeout(remain, stream.next()).await {
                Err(_) => return Ok((None, false, buffered)), // 超时:对端不支持,占位模式
                Ok(Some(Ok(Message::Text(t)))) => {
                    match serde_json::from_str::<ServerMsg>(&t) {
                        Ok(ServerMsg::Version { instance_id, binary_write_v1, .. }) => {
                            return Ok((instance_id, binary_write_v1, buffered))
                        }
                        _ => buffered.push(Message::Text(t)), // 先导消息,缓存重放
                    }
                }
                Ok(Some(Ok(m @ Message::Binary(_)))) => buffered.push(m),
                Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {} // 协议层自动应答
                Ok(Some(Ok(Message::Close(_)))) | Ok(Some(Err(_))) | Ok(None) => {
                    return Err("连接在握手期间关闭".into())
                }
                Ok(Some(Ok(Message::Frame(_)))) => {} // tungstenite 内部形态,不出现在流上
            }
        }
    }

    /// 远端文本消息:Ports 刷缓存;Acquired/Ok/Error 路由在途回执;事件触发 invalidate。
    fn handle_server_text(&self, text: &str) {
        let msg: ServerMsg = match serde_json::from_str(text) {
            Ok(m) => m,
            Err(e) => {
                let head: String = text.chars().take(120).collect();
                tracing::warn!("设备 {} 消息解析失败: {} ({})", self.inner.dev.id, e, head);
                return;
            }
        };
        match msg {
            ServerMsg::Ports { ports } => {
                // 线名入站归一(剥遗留 local::,幂等):混版本互操作的枢纽——旧版远端
                // 上报 `local::COM5`,归一后与本新版登记的裸名键一致。缓存 diff:**变了才**
                // 通知本地。这是防自连回授环的关键——本地 meta_bus 会把 MetaChanged 推给
                // 所有连接(含自连的这条),若无条件扇出,自连时
                // MetaChanged→重拉→Ports→再扇出→…消息风暴。diff 后:未变化的重复 Ports
                // 静默,变更传播一轮即收敛。
                // 排序后入缓存:枚举顺序在系统侧重枚举时可能排列变化,内容未变不应
                // 触发假变更(Vec 全等对顺序敏感)。
                let mut ports: Vec<PortView> = ports
                    .into_iter()
                    .map(|mut pv| {
                        pv.info.name = ss_core::normalize_port_key(&pv.info.name);
                        pv
                    })
                    .collect();
                ports.sort_by(|a, b| a.info.name.cmp(&b.info.name));
                let mut cached = self.inner.cached_ports.lock().unwrap();
                if *cached != ports {
                    *cached = ports;
                    drop(cached);
                    let _ = self.meta_bus.send(());
                }
            }
            ServerMsg::Acquired {
                sensitive_v1,
                port,
                resolved,
                req,
                ..
            } => {
                // 回执配对:带 req 按请求精确配对;无 req(旧版服务端)按端口兜底。
                // 载荷携带解析后真名(旧版服务端无 resolved 字段 → 回退归一后的回显串,
                // 即真名)
                let wire = normalize_wire(&port);
                if req.is_some() {
                    self.inner.numbered_replies.store(true, Ordering::Release);
                }
                let payload = resolved.unwrap_or_else(|| wire.clone());
                self.route_result(req, &wire, Ok((payload,sensitive_v1)))
            }
            ServerMsg::Ok {
                message: _,
                port,
                req,
            } => match port {
                Some(port) => {
                    let wire = normalize_wire(&port);
                    self.route_write(req, &wire, Ok(()));
                    let payload = wire.clone();
                    self.route_result(req, &wire, Ok((payload,None)));
                }
                None => {
                    // 旧版服务端:写/别名/close 的成功回执都无 port。close 无在途
                    // pending;命令单通道保序且旧版同步执行完才回,故按 FIFO 配对
                    // 最老在途回执(先写后别名)。残余误配窗口:close ack 与写回执
                    // 乱序到达时可能提前放行一个写——旧版下写必然已按序执行,后果
                    // 仅是"失败被误报为成功"且以 close 收尾,可接受。
                    self.route_legacy_ok();
                }
            },
            ServerMsg::Error {
                message, port, req, ..
            } => {
                // open/write/set_alias 失败都走 Error;有 port 按 req/端口路由,
                // 无 port(旧版服务端)按 FIFO 兜底,都没有只留痕
                match port {
                    Some(port) => {
                        let port = normalize_wire(&port);
                        self.route_write(req, &port, Err(io::Error::other(message.clone())));
                        self.route_result(req, &port, Err(message));
                    }
                    None => self.route_legacy_err(io::Error::other(format!(
                        "远端错误(无端口路由): {message}"
                    ))),
                }
            }
            // 端口级断链传播:远端硬件拔出(USB)或远端的下级断开经其 hub 转报——
            // 本侧同线名 IO 注入断开错误,read 返 Err → 本侧 drainer 标 disconnected
            // (占有权保留,可 reopen)。与 set_offline 的设备级 close_with_error 同构,
            // 粒度为单端口,设备连接本身不受影响。登记键 = Acquired.resolved = 远端
            // map 键,事件同为远端 map 键口径,按名查找即配对。未命中(本侧未开此口)
            // 静默,RefreshList 兜底。
            ServerMsg::Disconnected { port } => {
                let wire = normalize_wire(&port);
                let io = {
                    let ports = self.inner.ports.lock().unwrap();
                    ports
                        .iter()
                        .find(|(n, _)| n == &wire)
                        .and_then(|(_, w)| w.upgrade())
                }; // 锁内只取 Arc,close 在锁外(与 set_offline 同模式)
                if let Some(io) = io {
                    io.close_with_error(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        format!("远端端口已断开: {wire}"),
                    ));
                }
                let _ = self.inner.cmd_tx.send(DeviceCommand::RefreshList);
            }
            // 端口被远端强制关闭(踢):同 Disconnected 注入断开错误(占有权保留,红 tab
            // 手动重连)——区别在语义文案。连接不动:设备连接未断,无上下线沿,前端
            // 重放不触发,踢人才有效(重放会把端口抢回)。主动重开走既有 reopen 路径。
            ServerMsg::Kicked { port } => {
                let wire = normalize_wire(&port);
                let io = {
                    let ports = self.inner.ports.lock().unwrap();
                    ports
                        .iter()
                        .find(|(n, _)| n == &wire)
                        .and_then(|(_, w)| w.upgrade())
                };
                if let Some(io) = io {
                    io.close_with_error(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        format!("端口已被服务端强制关闭: {wire}"),
                    ));
                }
                let _ = self.inner.cmd_tx.send(DeviceCommand::RefreshList);
            }
            // 远端事件(端口状态/元数据变更)→ 重拉列表:**不直接扇出本地 meta_bus**
            // (自连时同样形成回授环)。重拉结果经 Ports 分支 diff,真变了才通知。
            ServerMsg::Opened { .. }
            | ServerMsg::Closed { .. }
            | ServerMsg::Holders { .. }
            | ServerMsg::MetaChanged
            | ServerMsg::ScriptsChanged => {
                let _ = self.inner.cmd_tx.send(DeviceCommand::RefreshList);
            }
            _ => {}
        }
    }

    /// 远端数据帧:按线名分发到在用端口(Weak upgrade,失效条目顺带清理)。
    fn handle_data_frame(&self, bin: &[u8]) {
        let Some((port, data)) = parse_data_frame(bin) else {
            return;
        };
        // 线名入站归一:旧版远端回帧带 local:: 前缀,归一后与本侧登记键一致
        let port = normalize_wire(port);
        let mut ports = self.inner.ports.lock().unwrap();
        if let Some(idx) = ports.iter().position(|(p, _)| p == &port) {
            if let Some(io) = ports[idx].1.upgrade() {
                io.push(data);
            } else {
                ports.remove(idx); // 句柄已释放,清登记
            }
        }
    }

    /// Result 回执路由:带 req 按请求精确配对;None(旧版服务端)按端口兜底。
    fn route_result(&self, req: Option<u64>, port: &str, result: Result<(String,Option<u64>), String>) {
        let mut pending = self.inner.pending.lock().unwrap();
        let idx = match req {
            Some(r) => pending
                .iter()
                .position(|p| matches!(p, PendingReply::Result { req: q, .. } if *q == r)),
            None => pending
                .iter()
                .position(|p| matches!(p, PendingReply::Result { port: q, .. } if q == port)),
        };
        if let Some(idx) = idx {
            if let PendingReply::Result { reply, .. } = pending.remove(idx) {
                let _ = reply.send(result);
            }
        }
    }

    /// Write 回执路由:配对规则同 [`Self::route_result`]。
    fn route_write(&self, req: Option<u64>, port: &str, result: io::Result<()>) {
        let mut pending = self.inner.pending.lock().unwrap();
        let idx = match req {
            Some(r) => pending
                .iter()
                .position(|p| matches!(p, PendingReply::Write { req: q, .. } if *q == r)),
            None => pending
                .iter()
                .position(|p| matches!(p, PendingReply::Write { port: q, .. } if q == port)),
        };
        if let Some(idx) = idx {
            if let PendingReply::Write { reply, .. } = pending.remove(idx) {
                reply.send(result);
            }
        }
    }

    /// 旧版远端的无 port 成功回执:FIFO 配对最老在途回执(先写后别名/open 结果)。
    /// 命令经单通道保序发出、旧版同步执行完才回——到达顺序即发出顺序,FIFO 即精确。
    fn route_legacy_ok(&self) {
        let mut pending = self.inner.pending.lock().unwrap();
        let idx = pending
            .iter()
            .position(|p| matches!(p, PendingReply::Write { .. }))
            .or_else(|| {
                pending
                    .iter()
                    .position(|p| matches!(p, PendingReply::Result { .. }))
            });
        if let Some(idx) = idx {
            match pending.remove(idx) {
                PendingReply::Write { reply, .. } => {
                    reply.send(Ok(()));
                }
                PendingReply::Result { reply, .. } => {
                    // 载荷(解析后线名)对旧版 set_alias 无意义;open 不走此路径
                    // (Acquired.port 恒有),空串不会被当作登记名使用
                    let _ = reply.send(Ok((String::new(),None)));
                }
            }
        }
    }

    /// 旧版远端的无 port 失败回执:FIFO 配对同 [`Self::route_legacy_ok`]。
    fn route_legacy_err(&self, err: io::Error) {
        let mut pending = self.inner.pending.lock().unwrap();
        let idx = pending
            .iter()
            .position(|p| matches!(p, PendingReply::Write { .. }))
            .or_else(|| {
                pending
                    .iter()
                    .position(|p| matches!(p, PendingReply::Result { .. }))
            });
        if let Some(idx) = idx {
            match pending.remove(idx) {
                PendingReply::Write { reply, .. } => {
                    reply.send(Err(err));
                }
                PendingReply::Result { reply, .. } => {
                    let _ = reply.send(Err(err.to_string()));
                }
            }
        }
    }
}

/// 超时清理:**只清 Result 类**(open/set_alias 超时路径用)——同端口在途的 Write
/// 回执与之无关,不得殃及(其真实结果仍会到达并被正常消费/丢弃)。
fn drop_pending_result(inner: &DeviceInner, port: &str) {
    inner.pending.lock().unwrap().retain(|p| match p {
        PendingReply::Result { port: q, .. } => q != port,
        PendingReply::Write { .. } => true,
    });
}

/// 远端线名入站归一(剥一层遗留 `local::`,幂等):混版本互操作的单点规则。
/// 旧版远端上报/回帧带 `local::` 前缀,归一后与本侧登记的裸名键一致;
/// 新版远端本就发裸名,原样通过。
fn normalize_wire(wire: &str) -> String {
    ss_core::normalize_port_key(wire)
}

/// writer 里处理一条命令:挂回执(回执由 reader 收到 Acquired/Ok/Error 时路由)+ 发 JSON。
/// Open/Write/SetAlias 各取一个 req id 同时写进 pending 与出站消息——回执按 req 精确配对。
// tungstenite::Error 是第三方类型(136B),Box 化徒增解引用摩擦
#[allow(clippy::result_large_err)]
async fn handle_command(
    sink: &Arc<tokio::sync::Mutex<WsSink>>,
    inner: &Arc<DeviceInner>,
    cmd: DeviceCommand,
    binary_write: bool,
) -> Result<(), tokio_tungstenite::tungstenite::Error> {
    match cmd {
        DeviceCommand::Open {
            port,
            config,
            reply,
        } => {
            let req = inner.next_req.fetch_add(1, Ordering::Relaxed);
            inner.pending.lock().unwrap().push(PendingReply::Result {
                port: port.clone(),
                req,
                reply,
            });
            sink_send_json(
                sink,
                &ClientMsg::Open {
                    port,
                    config,
                    req: Some(req),
                },
            )
            .await
        }
        DeviceCommand::Sensitive{kind,ticket,port,instance,data,reply}=>{
            if inner.dev.secure_port.is_none() || port.len()>1024 {return Ok(())}
            let req=inner.next_req.fetch_add(1,Ordering::Relaxed);
            let mut frame=Vec::with_capacity(38+port.len()+data.len());
            frame.extend_from_slice(&kind);
            frame.extend_from_slice(&req.to_be_bytes());
            frame.extend_from_slice(&instance.to_be_bytes());
            frame.extend_from_slice(ticket.as_bytes());
            frame.extend_from_slice(&(port.len() as u16).to_be_bytes());
            frame.extend_from_slice(port.as_bytes());
            frame.extend_from_slice(&data);
            inner.pending.lock().unwrap().push(PendingReply::Write { port, req, reply: super::WriteReply::Blocking(reply) });
            tokio::time::timeout(SEND_TIMEOUT,sink.lock().await.send(Message::Binary(frame))).await
                .unwrap_or(Err(tokio_tungstenite::tungstenite::Error::ConnectionClosed))
        }
        DeviceCommand::Write { port, data, reply, owner } => {
            if reply.expired() || owner.upgrade().is_none_or(|io| io.is_closed()) {
                reply.send(Err(io::ErrorKind::ConnectionAborted.into()));
                return Ok(());
            }
            let req = inner.next_req.fetch_add(1, Ordering::Relaxed);
            {
                let mut pending = inner.pending.lock().unwrap();
                pending.retain(|p| !matches!(p, PendingReply::Write { reply, .. } if reply.expired()));
                pending.push(PendingReply::Write {
                    port: port.clone(),
                    req,
                    reply,
                });
            }
            if binary_write {
                if let Some(frame) = crate::protocol::write_frame(&port, req, &data) {
                    return sink_send(sink, Message::Binary(frame)).await;
                }
            }
            let msg = ClientMsg::Write {
                port,
                data: hex::encode(&data),
                encoding: "hex".into(),
                req: Some(req),
            };
            sink_send_json(sink, &msg).await
        }
        DeviceCommand::ClosePort { port } => {
            // fire-and-forget:远端 close 幂等;句柄 Drop 触发(close_sent 标志保证
            // 读写双句柄只发一次)。close 自身无在途回执,但回包仍会按端口兜底路由
            // (req=None):迟到的 Ok 至多提前放行同端口在途 open/write(载荷恰为线名,
            // 后果可接受);Error 则会毒化 open——故服务端对不在册端口的 close 必须回
            // Ok(already closed)而非 Error,见 ws.rs Close 分支的幂等处理。
            sink_send_json(sink, &ClientMsg::Close { port, req: None }).await
        }
        DeviceCommand::SetAlias { port, alias, reply } => {
            let req = inner.next_req.fetch_add(1, Ordering::Relaxed);
            inner.pending.lock().unwrap().push(PendingReply::Result {
                port: port.clone(),
                req,
                reply,
            });
            sink_send_json(
                sink,
                &ClientMsg::SetAlias {
                    port,
                    alias,
                    req: Some(req),
                },
            )
            .await
        }
        DeviceCommand::RefreshList => sink_send_json(sink, &ClientMsg::List).await,
    }
}

/// 发送 JSON(5s 超时防背压/半开卡死 writer;超时按 ConnectionClosed 视为断连)。
#[allow(clippy::result_large_err)]
async fn sink_send_json(
    sink: &Arc<tokio::sync::Mutex<WsSink>>,
    msg: &ClientMsg,
) -> Result<(), tokio_tungstenite::tungstenite::Error> {
    let json = serde_json::to_string(msg).unwrap();
    sink_send(sink, Message::Text(json)).await
}

async fn sink_send(
    sink: &Arc<tokio::sync::Mutex<WsSink>>,
    message: Message,
) -> Result<(), tokio_tungstenite::tungstenite::Error> {
    match tokio::time::timeout(SEND_TIMEOUT, async { sink.lock().await.send(message).await }).await {
        Ok(r) => r,
        Err(_) => Err(tokio_tungstenite::tungstenite::Error::ConnectionClosed),
    }
}

/// 轻量伪随机(jitter 用,无需密码学质量;splitmix64)。
fn simple_rand() -> u64 {
    use std::sync::atomic::AtomicU64;
    static CTR: AtomicU64 = AtomicU64::new(0x9E3779B97F4A7C15);
    let mut x = CTR.fetch_add(0x9E3779B97F4A7C15, Ordering::Relaxed);
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58476D1CE4E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D049BB133111EB);
    x ^ (x >> 31)
}
