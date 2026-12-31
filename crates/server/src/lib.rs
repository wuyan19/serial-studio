//! Serial Studio 服务端库：axum 路由 + 共享状态。
//!
//! 抽成 lib 是为了让 Tauri app（GUI 模式）和独立 ss-server bin（headless 模式）
//! 共用同一套路由——方案 B 的核心：一份后端，两种宿主。
//!
//! 设备访问域（ssh/device/address/protocol/设备存储/PortView）已拆出至
//! `ss-device` crate（crate 布局审核 P1 落地）；本 crate 保留适配器层（ws/mcp/
//! telnet）、组合逻辑（list_ports_with_meta/set_alias）、其余存储与组装根，
//! 经 `pub use` 重导出设备域模块——下游（tauri-app/topo-hub）零改动。

// 设备域重导出（ss-device 的模块原路径在 ss-server 命名空间可见）
pub use ss_device::{address, device, device_links, discovery, endpoint, port_groups, port_meta_store, protocol, remotes_store, ssh};
pub use ss_device::{
    bare_name_of, endpoint_kind, instance_no, legacy_origin_view, local_device_view,
    passthrough_port_key, rewrite_remote_device, ssh_device_view, DeviceView, PortView,
    MAX_PASSTHROUGH_SEGMENTS,
};

pub mod access;
mod access_http;
pub mod config;
pub mod macros_store;
/// MCP JSON-RPC 层。pub 供二次宿主（topo-hub）的扩展工具做集成测试——
/// 经 handle_request 走完整调度链（内置 + 扩展），绕过 axum 更轻。
pub mod auth;
pub mod interactive;
pub mod mcp;
/// /mcp 的 rmcp 传输壳（Streamable HTTP）：rmcp 类型 ↔ mcp.rs JSON 面的边界转换。
pub mod mcp_http;
pub mod libraries;
pub mod mcp_ext;
pub mod script_logs;
pub mod scripts_store;
pub mod settings;
pub mod supervisor;
pub mod telnet;
mod ws;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{
    extract::State,
    routing::{get, post},
    Json, Router,
};
use rust_embed::RustEmbed;
use ss_core::{EventBus, SerialManager, SessionId};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::broadcast;

/// 应用共享状态：GUI 模式和 headless 模式共用。
/// 运行中脚本的归属:断连/关窗时据此 abort 本连接启动的脚本,防 orphan 占槽(无超时后变无界)。
#[derive(Debug)]
pub enum ScriptOwner {
    /// WS 连接(session 级)。
    Session(SessionId),
    /// Tauri 窗口(label)。
    Window(String),
}

/// 一条运行中脚本:停止信号 + 暂停信号 + 归属 + 种类。
///
/// `paused` 传入 core(set = 脚本线程冻结于字节码边界,clear = 从原处继续);
/// 宏不感知此 flag(Pause/Resume 对宏 run_id 是 no-op,由 `kind` 区分后 warn)。
#[derive(Debug)]
pub struct ScriptRun {
    pub abort: Arc<std::sync::atomic::AtomicBool>,
    pub paused: Arc<std::sync::atomic::AtomicBool>,
    pub owner: ScriptOwner,
    pub kind: ScriptKind,
}

/// 注册表条目种类:Stop 通用;Pause/Resume 仅对 Script 生效(宏无暂停感知)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptKind {
    Macro,
    Script,
}

#[derive(Clone)]
pub struct AppState {
    pub access: Arc<access::AccessControl>,
    pub port_groups: Arc<port_groups::PortGroupsStore>,
    pub manager: Arc<SerialManager>,
    pub event_bus: Arc<EventBus>,
    /// 端口元数据（别名等）变更广播。set_alias 后通知所有 WS/IPC 客户端刷新列表，
    /// 否则别的客户端要等下一个串口事件才看到新别名。与串口 EventBus 分离——
    /// 这是用户配置变更，不是串口硬件事件，不进 core 的 SerialEvent。
    pub meta_bus: Arc<broadcast::Sender<()>>,
    /// 脚本库(scripts.json)变更广播。save/upsert/remove 后通知所有 WS/IPC 客户端
    /// 重新 load_scripts——否则 MCP/Tauri 写入后前端不感知,要重启才看到(内存权威模型)。
    /// 与 meta_bus 同构但隔离:不同数据域,前端各自 reload。
    pub script_bus: Arc<broadcast::Sender<()>>,
    /// 远程脚本执行开关（缓存自 settings.json,WS/MCP 每次检查读内存而非读盘）。
    /// `save_settings`/`apply_settings` 时同步刷新。
    pub enable_scripting: Arc<std::sync::atomic::AtomicBool>,
    /// 脚本并发上限信号量:远程 DoS 防护,限制同时执行的脚本数。
    pub script_semaphore: Arc<tokio::sync::Semaphore>,
    /// WS 连接的踢出通知:session → mpsc sender(载荷 = 端口 canonical 键)。force_close 经此
    /// 点对点下发 Kicked 消息(不靠 EventBus 广播——广播 Lagged 会丢,踢人须必送达)。
    /// 只通知、不断连:断连会触发客户端重连重放把端口抢回,踢人失效;mpsc 让同一连接
    /// 生命周期内可被多次踢(不同端口)。
    pub kickers: Arc<
        std::sync::Mutex<HashMap<SessionId, tokio::sync::mpsc::UnboundedSender<String>>>,
    >,
    /// 运行中脚本的停止信号:run_id → abort flag。StopScript 时 set flag,脚本 sleep 分段轮询
    /// 命中即抛 JS 异常退出(见 ss_core::script)。脚本结束自动移除。
    pub script_runs: Arc<std::sync::Mutex<HashMap<String, ScriptRun>>>,
    /// 远程设备连接池:每注册设备一条 WS 到远端 ss。挂在 AppState(跨 ServiceSupervisor
    /// 热重启保留,连接不重建);start() 惰性幂等,由 supervisor.start 触发。
    pub devices: Arc<device::DeviceClientManager>,
    /// SSH 设备管理器:注册表 + 每主机会话池(懒建)。挂在 AppState(跨热重启保留)。
    /// CompositeOpener 按复合键首段路由到这里;会话不常驻重连(与 devices 的 eager 模式不同)。
    pub ssh: Arc<ssh::SshManager>,
    /// 端口寻址解析:别名(本机/远端)与设备昵称 → 规范键。manager 的 KeyResolver
    /// 与 MCP 直查共用同一实例;meta_bus 驱动别名索引重建。
    pub addresses: Arc<address::AddressResolver>,
    /// 本实例全局身份(段名=实例 id 的根基)。settings 首启生成落盘,跨重启稳定;
    /// 测试注入固定值不落盘。列表合并与别名索引的环检测语义判据用它。
    pub instance_id: Arc<str>,
    /// MCP 工具集扩展(topo-hub 等二次宿主注入;串口工具自身不用)。
    /// create_state 置空,宿主组装时直接改写本字段再进 router。
    pub mcp_extensions: Vec<Arc<dyn mcp_ext::McpExtension>>,
}

/// 同时允许执行的脚本数（远程 DoS 防护:每脚本一个 OS 线程 + QuickJS runtime）。
const SCRIPT_MAX_CONCURRENCY: usize = 4;

/// 构造默认状态(生产组装点)。宏定义存前端本地，服务端无状态（只执行 run_macro）。
/// opener 注入 CompositeOpener:本地串口走 serial,远端设备键路由到 DeviceClientManager
/// (core 的 RealPortOpener 仅在测试直接使用)。
/// manager 注入 AddressResolver 的 KeyResolver:别名/设备昵称解析单点在 manager 边界,
/// WS/MCP/Telnet/脚本各出口自动获得别名能力。
pub fn create_state() -> AppState {
    let event_bus = Arc::new(EventBus::new(1024));
    let (meta_tx, _) = broadcast::channel(16);
    let (script_tx, _) = broadcast::channel(16);
    let instance_id: Arc<str> = settings::instance_id().into();
    // 地址找回服务:SSH 与远程设备两个连接层共享同一实例(同一份扫描缓存与通知出口)
    let recovery = discovery::Recovery::local();
    let devices = Arc::new(
        device::DeviceClientManager::from_registry(meta_tx.clone(), instance_id.to_string())
            .with_recovery(recovery.clone()),
    );
    devices.bind(std::sync::Arc::downgrade(&devices)); // self-weak:client 握手学习上报用
    let ssh = Arc::new(ssh::SshManager::from_registry().with_recovery(recovery));
    let addresses = Arc::new(address::AddressResolver::new(
        Arc::clone(&devices),
        Arc::clone(&ssh),
        meta_tx.clone(),
        instance_id.clone(),
    ));
    let manager = Arc::new(SerialManager::with_key_resolver(
        event_bus.clone(),
        Arc::new(device::CompositeOpener::new(
            Arc::clone(&devices),
            Arc::clone(&ssh),
        )),
        addresses.key_resolver_fn(),
    ));
    let enable_scripting = Arc::new(std::sync::atomic::AtomicBool::new(
        settings::load().enable_scripting,
    ));
    AppState {
        access: Arc::new(access::AccessControl::load()),
        port_groups: Arc::new(port_groups::PortGroupsStore::from_config(&instance_id)),
        manager,
        event_bus,
        meta_bus: Arc::new(meta_tx),
        script_bus: Arc::new(script_tx),
        enable_scripting,
        script_semaphore: Arc::new(tokio::sync::Semaphore::new(SCRIPT_MAX_CONCURRENCY)),
        kickers: Arc::new(std::sync::Mutex::new(HashMap::new())),
        script_runs: Arc::new(std::sync::Mutex::new(HashMap::new())),
        devices,
        ssh,
        addresses,
        instance_id,
        mcp_extensions: Vec::new(),
    }
}

// ===== PortView/DeviceView 及纯函数已移至 ss-device；本文件经 pub use 重导出 =====


/// 列出端口并组合别名，返回面向客户端的 PortView。三条 list 路径（REST / WS / Tauri）共用。
///
/// 合并三个来源:
/// 1. 本地桶:manager.list_ports()(本机枚举 + 本地占有状态)+ ports.json 别名;
/// 2. 远端设备桶:DeviceClient 缓存的远端 PortView(远端别名透传——别名归端口
///    所在机器),键 = compose(devId, 远端线名)。**多级条目透传**,环检测与深度
///    上限见 [`passthrough_port_key`]——否则自连/互注册时列表每轮上报自我复制
///    (回声环,4→8→12…);多级级联的口(`devB::devC::COM3`)归直连设备分组平铺;
/// 3. 本地占有权快照覆盖 opened/disconnected——**本地为唯一真相**
///    (远端 WS 断后其缓存是陈旧的,红标以本地 drainer 为准)。
///    holders **不**覆盖:远端设备端口的权威占用数在远端 hub(本地值只计本机附着
///    会话,覆盖会把 hub 的真实人数盖小——PC3 远程开 PC1 端口时显示 1 而非 3);
///    设备离线后 holders 停留在最后一次缓存值,红标已表明状态不可信,无需兜底。
pub async fn list_ports_with_meta(state: &AppState) -> Vec<PortView> {
    let meta = port_meta_store::load();
    let local_device = local_device_view();
    let mut views: Vec<PortView> = state
        .manager
        .list_ports()
        .await
        .into_iter()
        .map(|info| {
            let alias = meta
                .get(bare_name_of(&info.name))
                .and_then(|m| m.alias.clone());
            PortView {
                locked: None,
                access_tls_port: None,
                info,
                alias,
                kind: Some("serial".into()),
                instance: None,
                device: Some(local_device.clone()),
            }
        })
        .collect();
    // 远端桶(键加本设备段;后缀保持远端线名)。多级条目透传,环/超深由谓词判定
    // (语义判据用本机实例 id);线名已在 DeviceClient 入站归一(剥遗留 local::)。
    // 远端桶缓存本身不过滤(二级条目量级极小),谓词在两处消费点兜底。
    // device 改写:直连设备的行(对端自称本机的串口/旧版对端缺字段)换成直连
    // 设备视角;对端自己的 SSH/远端设备原样透传(绝对属主不变量,见改写函数注释)。
    let direct_devices: HashMap<String, DeviceView> = state
        .devices
        .device_views()
        .into_iter()
        .map(|(d, online)| {
            let addr = format!("{}:{}", d.host, d.port);
            (
                d.id.clone(),
                DeviceView {
                    id: d.id.clone(),
                    label: d
                        .nickname
                        .clone()
                        .filter(|n| !n.trim().is_empty())
                        .unwrap_or(addr.clone()),
                    detail: Some(addr),
                    via: "remote".into(),
                    online: Some(online),
                },
            )
        })
        .collect();
    for (dev_id, ports) in state.devices.remote_buckets() {
        for pv in ports {
            let Some(name) = passthrough_port_key(&dev_id, &pv.info.name, &state.instance_id)
            else {
                continue; // 环(段重复/绕回)或超深,不透传
            };
            let mut device = pv
                .device
                .clone()
                .or_else(|| legacy_origin_view(&pv.info.name));
            if let Some(direct) = direct_devices.get(&dev_id) {
                rewrite_remote_device(&mut device, direct);
            }
            views.push(PortView {
                locked: None,
                access_tls_port: None,
                info: ss_core::PortInfo { name, ..pv.info },
                alias: pv.alias,
                kind: pv.kind,
                instance: pv.instance,
                device,
            });
        }
    }
    // SSH 桶(第三来源):注册表端点行 + manager 快照中的已开实例行(shell@N)。
    // 端点行是静态定义(opened 由下方快照覆盖);实例行是运行时产物——从快照按
    // 设备前缀补入(快照是唯一真相:opened/holders/disconnected 直接可用),
    // 别名取内存实例别名表。reopen 的 disconnected 实例同样在快照 → 同样可见。
    // 注册表快照取一次:端点行/实例行的 kind/device 共用。
    let ssh_regs = state.ssh.registry_snapshot();
    for rec in &ssh_regs {
        let device = ssh_device_view(rec);
        for ep in &rec.endpoints {
            views.push(PortView {
                locked: None,
                access_tls_port: None,
                info: ss_core::PortInfo {
                    hardware: None,
                    name: ss_core::compose_port_key(&rec.id, &ep.name),
                    opened: false,
                    holders: 0,
                    disconnected: false,
                },
                alias: ep.alias.clone(),
                kind: Some(endpoint_kind(&ep.r#type)),
                instance: None,
                device: Some(device.clone()),
            });
        }
    }
    let snap: HashMap<String, ss_core::PortInfo> = state
        .manager
        .snapshot_open_states()
        .await
        .into_iter()
        .map(|p| (p.name.clone(), p))
        .collect();
    let ssh_by_id: HashMap<&str, &ssh::SshHostRecord> =
        ssh_regs.iter().map(|r| (r.id.as_str(), r)).collect();
    for (name, info) in &snap {
        let (first, rest) = ss_core::split_port_key(name);
        if let Some(rec) = ssh_by_id.get(first) {
            // 实例行的 kind 按端点定义(shell@2 → shell 的 type);端点被删的
            // 残留实例兜底 "ssh"。
            let base = rest.split('@').next().unwrap_or(rest);
            let kind = rec
                .endpoints
                .iter()
                .find(|e| e.name == base)
                .map(|e| endpoint_kind(&e.r#type))
                .unwrap_or_else(|| "ssh".into());
            match views.iter_mut().find(|v| v.info.name == *name) {
                // 端点定义行已占此名(shell 基端点):回填 holders——apply_local_override
                // 刻意不覆盖 holders(远端桶权威在远端 hub),SSH 行的权威恰是本地快照
                Some(existing) => existing.info.holders = info.holders,
                None => views.push(PortView {
                    locked: None,
                    access_tls_port: None,
                    info: info.clone(),
                    alias: state.ssh.instance_alias_of(name),
                    kind: Some(kind),
                    instance: instance_no(rest),
                    device: Some(ssh_device_view(rec)),
                }),
            }
        }
    }
    // 本地占有权覆盖远端桶/SSH 端点行的运行时状态(见函数头注释第 3 条;snap 已在
    // SSH 实例行补入前计算——实例行本身来自快照,无需覆盖)
    apply_local_override(&mut views, &snap);
    // 实例别名惰性回收:快照是已开端口全集,已关实例的别名不再驻留内存表/寻址
    // 索引(回收时机为下一次列表合并,非事件驱动——足够:陈旧窗口只到下次 list)。
    state.ssh.retain_instance_aliases(|k| snap.contains_key(k));
    views
}

/// opened/disconnected 以本地快照为唯一真相(远端 WS 断后缓存陈旧,红标以本地
/// drainer 为准);holders 保留远端桶缓存值(权威占用数在远端 hub,见
/// [`list_ports_with_meta`] 头注释)。抽成纯函数供回归测试直测覆盖语义。
fn apply_local_override(views: &mut [PortView], snap: &HashMap<String, ss_core::PortInfo>) {
    for v in views.iter_mut() {
        if let Some(info) = snap.get(&v.info.name) {
            v.info.opened = info.opened;
            v.info.disconnected = info.disconnected;
        }
    }
}

/// 强制关闭端口：踢掉 keep(本地会话集)之外的持有者，并经 kickers 点对点向每个被踢
/// 会话下发 Kicked 通知（canonical 端口键）。顺序必须先移除持有者、后发通知——先发
/// 通知的话被踢方可在清理前继续读写。只通知不断连：断连会触发客户端重连重放把端口
/// 抢回，踢人失效。Tauri 命令与测试共用此入口，杜绝两处逻辑漂移。
pub async fn force_close(
    state: &AppState,
    port: &str,
    keep: &std::collections::HashSet<ss_core::SessionId>,
) -> Result<Vec<ss_core::SessionId>, ss_core::SerialError> {
    let kicked = state.manager.force_close_others(port, keep).await?;
    if !kicked.is_empty() {
        let key = state.manager.canon_key(port);
        let kickers = state.kickers.lock().unwrap();
        for session in &kicked {
            if let Some(tx) = kickers.get(session) {
                let _ = tx.send(key.clone());
            }
        }
    }
    Ok(kicked)
}

/// 设置端口别名并广播元数据变更：写 ports.json 后向 meta_bus 发一次通知，
/// 让所有已连 WS 客户端和本地 Tauri UI 刷新列表。alias 写入的唯一入口（Tauri 命令 / WS action 共用）。
/// 端口键为复合键:本机端口写本地 ports.json(裸名键);SSH 端点写注册表(别名归端点
/// 定义,实例行 shell@N 拒绝);远端设备端口经设备连接转发 set_alias(写远端 ports.json
/// ——别名归端口所在机器)。
pub fn set_alias_and_notify(
    state: &AppState,
    port: &str,
    alias: Option<String>,
) -> Result<(), String> {
    validate_alias(&alias)?;
    match ss_core::split_port_key(port) {
        (ss_core::LOCAL_DEVICE_ID, name) => {
            port_meta_store::set_alias(name, alias)?;
            let _ = state.meta_bus.send(());
            Ok(())
        }
        (dev, rest) if state.ssh.has_host(dev) => {
            // 端点命中写注册表(落盘);实例命中写内存表(运行时生灭)
            state.ssh.set_ssh_alias(dev, rest, alias)?;
            let _ = state.meta_bus.send(());
            Ok(())
        }
        (dev, rest) => {
            // 远端写入成功后远端回 meta_changed → DeviceClient 重拉 → 缓存 diff →
            // 本地 meta_bus(变更传播一轮收敛,不在此直接扇出——防自连回授环)
            state.devices.set_alias_blocking(dev, rest, alias)
        }
    }
}

/// 别名合法性校验(set_alias 唯一写入口的闸门):
/// - 含 `::` 会污染复合键首段切分(别名只按裸名整串匹配,含分隔符即成不可达死名字);
/// - 与真实枚举串口名冲突会让寻址产生歧义(Windows 串口名大小写不敏感,一并比对)。
///
/// 注:此校验只管本机写入的别名;远端设备的别名归远端校验——跨机同名冲突由
/// AddressResolver 的"真实名恒优先于别名"在解析侧兜底。
pub fn validate_alias(alias: &Option<String>) -> Result<(), String> {
    let Some(a) = alias else {
        return Ok(()); // None = 清除,合法
    };
    if a.contains(ss_core::PORT_KEY_SEP) {
        return Err(format!(
            "别名不能包含「{0}」(复合键分隔符): {a}",
            ss_core::PORT_KEY_SEP
        ));
    }
    if ss_core::serial::list_port_names()
        .iter()
        .any(|p| p.eq_ignore_ascii_case(a))
    {
        return Err(format!("别名「{a}」与真实串口名冲突,请换一个"));
    }
    Ok(())
}

/// 脚本编写 SKILL 全文(嵌入二进制;前端「脚本指南」对话框展示 / 复制给外部 Agent 用)。
/// skills/ 在源码树,tauri 构建整体编译,include_str! 编译期读得到(同 ui/dist 的跨目录引用)。
pub const SCRIPT_SKILL: &str = include_str!("../../../skills/serial-studio-script/SKILL.md");

/// 内嵌前端（ui/dist，编译期打入）。ss-server 单文件即"网关 + 网页"：
/// 浏览器开 http://host:port/ 直接出界面，自动连本机 /ws。
#[derive(RustEmbed)]
#[folder = "../../ui/dist"]
struct WebAsset;

/// 静态资源 + SPA 回退：命中文件就返回，否则回退 index.html。
async fn serve_web(req: Request) -> Response {
    let path = req.uri().path().trim_start_matches('/');
    if !path.is_empty() {
        if let Some(file) = WebAsset::get(path) {
            return asset_response(path, file);
        }
    }
    match WebAsset::get("index.html") {
        Some(file) => asset_response("index.html", file),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn asset_response(path: &str, file: rust_embed::EmbeddedFile) -> Response {
    let ct = mime_guess::from_path(path)
        .first_or_octet_stream()
        .to_string();
    let mut res = Response::new(Body::from(file.data.into_owned()));
    res.headers_mut()
        .insert(header::CONTENT_TYPE, ct.parse().unwrap());
    res
}

/// 基础路由（/ws、/api/ports、/mcp），无 fallback。二次宿主（topo-hub）以
/// base_router 起拼，追加自己的路由并替换 SPA fallback；本仓两个宿主
/// （Tauri GUI、headless bin）仍走 create_router。
/// /mcp 是 rmcp 的 tower 服务（route_service 嵌入，全方法交给 rmcp 分流），
/// 外面套 access 守卫中间件（route_layer 只作用于先前已注册的路由）。
pub fn base_router(state: AppState) -> Router {
    let mcp = mcp_http::streamable_http(state.clone());
    Router::new()
        .route_service("/mcp", mcp)
        // 守卫只作用于 /mcp（route_layer 只盖先前注册的路由）；from_fn_with_state
        // 供守卫里的 State 提取器（from_fn 的中间件自身 state 恒为 ()）
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            access_http::mcp_guard,
        ))
        .route("/ws", get(ws::ws_handler))
        .route("/api/ports", get(list_ports))
        .route("/api/access/status", get(access_http::status))
        .route("/api/access/verify", post(access_http::verify))
        .route("/api/access/logout", post(access_http::logout))
        .with_state(state)
}

/// 构造 axum 路由。GUI/headless 共用。
pub fn create_router(state: AppState) -> Router {
    base_router(state).fallback(serve_web)
}

pub(crate) fn create_secure_router(state: AppState) -> Router {
    create_router(state).layer(axum::Extension(access_http::SecureTransport))
}

/// 二次宿主的 TLS 安全路由适配：给任意组合路由打 SecureTransport 标记
/// （与内置 create_secure_router 同构——访问验证按「请求来自 TLS 监听」放行
/// 敏感操作）。注入 supervisor router_factory 的宿主给 secure 侧套本层。
pub fn mark_secure(router: Router) -> Router {
    router.layer(axum::Extension(access_http::SecureTransport))
}

/// REST: 列出端口（带别名）。WS 客户端也可通过 `{"action":"list"}` 获取。
async fn list_ports(
    State(state): State<AppState>,
    secure: Option<axum::Extension<access_http::SecureTransport>>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let grant = access_http::Grant::new(&state, secure.is_some(), &headers);
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(access_http::visible_ports(&state, &grant, false).await),
    )
}

#[cfg(test)]
mod tests {
    //! PortView 线形状契约：serde(flatten) 必须产出扁平 JSON，
    //! 前端 PortInfo 接口（{name,opened,holders,alias?}）才能无感匹配。

    use super::*;

    #[test]
    fn alias_validation_rejects_separator_and_real_port_names() {
        // 含复合键分隔符 → 污染首段切分
        assert!(validate_alias(&Some("te::st".into())).is_err());
        // None(清除)与普通名合法;真实串口名的冲突检测依赖系统枚举,
        // CI/容器上枚举常为空——此处只断言不含分隔符的普通值不被 :: 规则误杀。
        // (真实端口名冲突分支由 validate_alias 内 list_port_names 比对,环境相关,不做硬断言)
        assert!(validate_alias(&None).is_ok());
        assert!(
            validate_alias(&Some("GPS".into())).is_ok() || {
                // 若本机恰好存在名为 GPS 的串口则合法被拒——两种结果都视为规则生效
                ss_core::serial::list_port_names()
                    .iter()
                    .any(|p| p == "GPS")
            }
        );
    }

    #[test]
    fn port_view_flattens_to_flat_wire() {
        let v = PortView {
            locked: None,
            access_tls_port: None,
            info: ss_core::PortInfo {
                hardware: None,
                name: "COM7".into(),
                opened: true,
                holders: 2,
                disconnected: false,
            },
            alias: Some("GPS".into()),
            kind: None,
            instance: None,
            device: None,
        };
        let json = serde_json::to_value(&v).unwrap();
        let obj = json.as_object().unwrap();
        assert_eq!(
            obj.len(),
            5,
            "flatten 应内联 PortInfo 字段(含 disconnected) + alias;None 新字段不上线"
        );
        assert_eq!(obj["name"], "COM7");
        assert_eq!(obj["opened"], true);
        assert_eq!(obj["holders"], 2);
        assert_eq!(obj["disconnected"], false);
        assert_eq!(obj["alias"], "GPS");
    }

    /// 新字段线形状契约:kind/instance/device 为 Some 时扁平内联(device 为嵌套对象),
    /// 前端 {name,opened,holders,alias?,kind?,instance?,device?} 直读,不再解析 name。
    #[test]
    fn port_view_carries_structured_meta() {
        let v = PortView {
            locked: None,
            access_tls_port: None,
            info: ss_core::PortInfo {
                hardware: None,
                name: "ssh-uuid::shell@2".into(),
                opened: true,
                holders: 1,
                disconnected: false,
            },
            alias: None,
            kind: Some("ssh".into()),
            instance: Some(2),
            device: Some(DeviceView {
                id: "ssh-uuid".into(),
                label: "测试机".into(),
                detail: Some("wuyan@10.0.0.5:22".into()),
                via: "ssh".into(),
                online: None,
            }),
        };
        let json = serde_json::to_value(&v).unwrap();
        let obj = json.as_object().unwrap();
        assert_eq!(
            obj.len(),
            7,
            "name/opened/holders/disconnected + kind/instance/device(alias None 不上线)"
        );
        assert_eq!(obj["kind"], "ssh");
        assert_eq!(obj["instance"], 2);
        assert_eq!(obj["device"]["id"], "ssh-uuid");
        assert_eq!(obj["device"]["label"], "测试机");
        assert_eq!(obj["device"]["detail"], "wuyan@10.0.0.5:22");
        assert_eq!(obj["device"]["via"], "ssh");
        assert!(!obj["device"].as_object().unwrap().contains_key("online"));
        // 旧版对端视角:未知新字段整体缺省 → None(平滑降级)
        let legacy: PortView = serde_json::from_value(serde_json::json!({
            "name": "COM3", "opened": false, "holders": 0
        }))
        .unwrap();
        assert_eq!(legacy.info.hardware, None);
        let usb: PortView = serde_json::from_value(serde_json::json!({
            "name": "COM3", "opened": false, "holders": 0, "hardware": "CH340"
        }))
        .unwrap();
        assert_eq!(usb.info.hardware.as_deref(), Some("CH340"));
        assert_eq!(serde_json::to_value(usb).unwrap()["hardware"], "CH340");
        assert_eq!(legacy.kind, None);
        assert_eq!(legacy.instance, None);
        assert_eq!(legacy.device, None);
    }

    /// 远端桶 device 改写规则:缺失(旧版对端)/via=local(对端自称本机)→ 直连设备
    /// 视角;对端的 SSH/远端设备原样保留(绝对属主不变量)。
    #[test]
    fn rewrite_remote_device_translates_peer_local_only() {
        let direct = DeviceView {
            id: "dev-b".into(),
            label: "中转机".into(),
            detail: Some("10.0.0.2:18700".into()),
            via: "remote".into(),
            online: Some(true),
        };
        // 旧版对端:字段缺失 → 改写为直连设备
        let mut none = None;
        rewrite_remote_device(&mut none, &direct);
        assert_eq!(none.as_ref().unwrap().id, "dev-b");
        // 新版对端的本机串口(via=local)→ 改写
        let mut peer_local = Some(DeviceView {
            id: "local".into(),
            label: "本地".into(),
            detail: None,
            via: "local".into(),
            online: None,
        });
        rewrite_remote_device(&mut peer_local, &direct);
        assert_eq!(peer_local.as_ref().unwrap().id, "dev-b");
        // 对端自己的 SSH 设备 → 原样(绝对属主)
        let mut peer_ssh = Some(DeviceView {
            id: "ssh-c".into(),
            label: "origin".into(),
            detail: Some("root@10.0.0.3:22".into()),
            via: "ssh".into(),
            online: None,
        });
        rewrite_remote_device(&mut peer_ssh, &direct);
        assert_eq!(peer_ssh.as_ref().unwrap().id, "ssh-c");
        // 对端的远端设备(级联 origin)→ 原样
        let mut peer_remote = Some(DeviceView {
            id: "dev-c".into(),
            label: "origin-ss".into(),
            detail: Some("10.0.0.3:18700".into()),
            via: "remote".into(),
            online: Some(true),
        });
        rewrite_remote_device(&mut peer_remote, &direct);
        assert_eq!(peer_remote.as_ref().unwrap().id, "dev-c");
    }

    #[test]
    fn endpoint_kind_and_instance_no() {
        assert_eq!(endpoint_kind("shell"), "ssh");
        assert_eq!(endpoint_kind("exec"), "exec"); // 未知值透传(字符串枚举)
        assert_eq!(instance_no("shell@2"), Some(2));
        assert_eq!(instance_no("shell"), None);
        assert_eq!(instance_no("a@b"), None); // 尾段非数字 → 端点名,非实例
    }

    /// 旧版对端多级行的 origin 合成:多段线名 → 首段为属主(via=remote);
    /// 裸名 → None(对端自家串口,走直连改写)。与改写函数组合后不归中转。
    #[test]
    fn legacy_origin_view_synthesizes_first_segment() {
        let origin = legacy_origin_view("dev-c::COM3").unwrap();
        assert_eq!(origin.id, "dev-c");
        assert_eq!(origin.via, "remote");
        assert_eq!(origin.label, "dev-c"); // 无昵称来源,id 即展示名
        assert_eq!(origin.detail, None);
        assert_eq!(legacy_origin_view("COM3"), None, "裸名=对端自家串口");
        // 组合:合成的 origin 视角经直连改写不被覆盖(via=remote 非 local)
        let direct = DeviceView {
            id: "dev-b".into(),
            label: "中转".into(),
            detail: None,
            via: "remote".into(),
            online: Some(true),
        };
        let mut device = legacy_origin_view("dev-c::COM3");
        rewrite_remote_device(&mut device, &direct);
        assert_eq!(device.as_ref().unwrap().id, "dev-c", "多级行不归直连中转");
        // 裸名(无 legacy 视图)仍归直连设备
        let mut bare = legacy_origin_view("COM3");
        rewrite_remote_device(&mut bare, &direct);
        assert_eq!(bare.as_ref().unwrap().id, "dev-b");
    }

    /// 回归(PC3 远程显示 1 而非 3):远端设备端口的 holders 必须保留远端桶缓存值
    /// (hub 权威计数),本地快照只覆盖 opened/disconnected——本地 holders 只计本机
    /// 附着会话,一旦覆盖,PC3 自己开 PC1 的口会把 3 盖成 1。
    #[test]
    fn local_override_keeps_remote_holders() {
        let mut views = vec![PortView {
            locked: None,
            access_tls_port: None,
            // 远端桶条目:hub 上报 opened/holders=3(PC1 窗口 + PC2 web + PC3 设备连接)
            info: ss_core::PortInfo {
                hardware: None,
                name: "uuid-pc1::COM3".into(),
                opened: true,
                holders: 3,
                disconnected: false,
            },
            alias: None,
            kind: None,
            instance: None,
            device: None,
        }];
        // 本地快照(PC3 自己的 manager map):同复合键,opened/holders 只反映本机 1 个窗口会话
        let snap: HashMap<String, ss_core::PortInfo> = HashMap::from([(
            "uuid-pc1::COM3".into(),
            ss_core::PortInfo {
                hardware: None,
                name: "uuid-pc1::COM3".into(),
                opened: true,
                holders: 1,
                disconnected: false,
            },
        )]);
        apply_local_override(&mut views, &snap);
        let v = &views[0];
        assert_eq!(v.info.holders, 3, "holders 不得被本地值覆盖");
        assert!(v.info.opened, "opened 仍以本地快照为准");

        // 断连兜底仍生效:本地 drainer 红标覆盖远端缓存里的 disconnected=false
        let mut views2 = vec![PortView {
            locked: None,
            access_tls_port: None,
            info: ss_core::PortInfo {
                hardware: None,
                name: "uuid-pc1::COM3".into(),
                opened: true,
                holders: 3,
                disconnected: false,
            },
            alias: None,
            kind: None,
            instance: None,
            device: None,
        }];
        let snap2: HashMap<String, ss_core::PortInfo> = HashMap::from([(
            "uuid-pc1::COM3".into(),
            ss_core::PortInfo {
                hardware: None,
                name: "uuid-pc1::COM3".into(),
                opened: false,
                holders: 1,
                disconnected: true,
            },
        )]);
        apply_local_override(&mut views2, &snap2);
        assert!(views2[0].info.disconnected, "disconnected 以本地为唯一真相");
        assert!(!views2[0].info.opened);
        assert_eq!(
            views2[0].info.holders, 3,
            "断连后 holders 保留最后一次远端值"
        );
    }

    #[test]
    fn port_view_skips_none_alias() {
        let v = PortView {
            locked: None,
            access_tls_port: None,
            info: ss_core::PortInfo {
                hardware: None,
                name: "COM3".into(),
                opened: false,
                holders: 0,
                disconnected: false,
            },
            alias: None,
            kind: None,
            instance: None,
            device: None,
        };
        let json = serde_json::to_value(&v).unwrap();
        let obj = json.as_object().unwrap();
        assert!(!obj.contains_key("alias"), "None alias 不应出现在线上");
        assert_eq!(obj.len(), 4);
    }

    #[test]
    fn passthrough_allows_bare_and_multilevel() {
        // 一级(现状形态):远端自己的口,照常透传
        assert_eq!(
            passthrough_port_key("dev-b", "COM7", "inst-a"),
            Some("dev-b::COM7".into())
        );
        // 二级(远端的远端桶,即本次放宽):A→B→C 的 C 口
        assert_eq!(
            passthrough_port_key("dev-b", "dev-c::COM7", "inst-a"),
            Some("dev-b::dev-c::COM7".into())
        );
        // 三跳(上限内)
        assert_eq!(
            passthrough_port_key("a", "b::c::COM7", "self"),
            Some("a::b::c::COM7".into())
        );
    }

    #[test]
    fn passthrough_drops_repeated_segment_loops() {
        // 自连第二轮:镜像条目回到自己远端桶,compose 后本机段重复
        assert_eq!(passthrough_port_key("dev-me", "dev-me::COM7", "self"), None);
        // 互注册绕回:ab::ba::ab(第三轮增殖被斩断)
        assert_eq!(passthrough_port_key("ab", "ba::ab::COM7", "self"), None);
        // 非环的重复段形态不涉及本机也照斩——结构性判据只看段链
        assert_eq!(passthrough_port_key("ab", "cd::ab::COM7", "self"), None);
    }

    #[test]
    fn passthrough_semantic_ghost_detection() {
        // 语义判据(段名=实例 id 生效):非首段含本机实例 id = 绕回幽灵。
        // 互注册:B 上报"我下级有 A 的口",线名首段是 A 的实例 id
        let ghost = passthrough_port_key("inst-b", "inst-a::COM7", "inst-a");
        assert_eq!(ghost, None, "非首段含本机 id 应识别为幽灵丢弃");
        // 多级绕回:链中任何非首段位置含本机 id 都斩
        assert_eq!(passthrough_port_key("b", "c::inst-a::COM7", "inst-a"), None);
        // 首段豁免:自连镜像,首段=本机段(本机 compose 产生),合法保留
        assert_eq!(
            passthrough_port_key("inst-a", "COM7", "inst-a"),
            Some("inst-a::COM7".into()),
            "自连一级镜像合法(首段豁免)"
        );
        // 非本机 id 不受语义判据影响(仅结构判据管)
        assert_eq!(
            passthrough_port_key("inst-b", "inst-c::COM7", "inst-a"),
            Some("inst-b::inst-c::COM7".into())
        );
    }

    #[test]
    fn passthrough_drops_excessive_depth() {
        // 5 段(四跳)超上限:病态长链兜底
        assert_eq!(passthrough_port_key("a", "b::c::d::COM7", "self"), None);
        // 4 段(三跳)恰好在上限内
        assert!(passthrough_port_key("a", "b::c::COM7", "self").is_some());
    }
}
