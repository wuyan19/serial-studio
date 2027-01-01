// release 模式 Windows 用 GUI 子系统：双击不弹 cmd 黑窗。
// debug 保留 console，方便看 tracing/panic。
#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

//! Serial Studio Tauri 桌面应用（控制面）。
//!
//! 架构（控制面/数据面分离）：
//! - 控制面（本文件）：Tauri 命令管理配置 + 服务生命周期（ServiceSupervisor）。
//! - 数据面（ss-server）：WS/MCP/Telnet，由 Supervisor 启停，共享 AppState。
//!
//! 热重启：改监听配置 → invoke apply_settings → Supervisor.stop()+start()，
//! 不重启程序，串口连接/宏保留（AppState 共享，只换 listener）。

mod share;
mod ssh_local_files;
mod tray;

use clap::Parser;
use ss_core::SessionId;
use ss_server::create_state;
use ss_server::settings::Settings;
use ss_server::supervisor::{ServiceStatus, ServiceSupervisor};
use ss_server::AppState;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::{Arc, Mutex};
use tauri::{
    ipc::{Channel, InvokeResponseBody},
    Emitter, Manager,
};

#[derive(Parser)]
#[command(name = "serial-studio", version, about = "Serial Studio 桌面应用")]
struct Args {
    /// 禁用 GUI，以 headless 模式运行（仅后台服务）
    #[arg(long)]
    no_gui: bool,

    /// 检查 Linux AppImage 更新后退出
    #[cfg(target_os = "linux")]
    #[arg(long, conflicts_with_all = ["update", "auto_update"])]
    check_update: bool,

    /// 验签并原地更新当前 AppImage 后退出
    #[cfg(target_os = "linux")]
    #[arg(long, conflicts_with = "auto_update")]
    update: bool,

    /// 启动后台服务前尝试更新 AppImage，失败时继续启动
    #[cfg(target_os = "linux")]
    #[arg(long, requires = "no_gui")]
    auto_update: bool,
}

fn main() {
    // windows_subsystem="windows" 下 stdout 默认无效。从终端启动时 attach 父 console
    // 恢复 stdout（--no-gui 或终端跑能看日志）；双击无父 console，静默跳过。
    #[cfg(target_os = "windows")]
    let _ = attach_parent_console();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"))
                .add_directive("russh=warn".parse().unwrap())
                .add_directive("tauri::ipc=warn".parse().unwrap()),
        )
        .init();

    let args = Args::parse();
    ss_server::config::studio().and_then(|s| s.install_host()).expect("初始化配置目录失败");
    #[cfg(target_os = "linux")]
    if args.check_update || args.update || args.auto_update {
        use ss_appimage_updater::Mode;
        let mode = if args.check_update {
            Mode::Check
        } else if args.update {
            Mode::Install
        } else {
            Mode::Auto
        };
        match ss_appimage_updater::run(mode) {
            Err(err) if args.auto_update => eprintln!("自动更新失败，继续启动当前版本：{err:#}"),
            Err(err) => {
                eprintln!("更新失败：{err:#}");
                std::process::exit(1);
            }
            Ok(()) if !args.auto_update => return,
            Ok(()) => {}
        }
    }
    if args.no_gui {
        run_headless().expect("headless 运行失败");
    } else {
        run_gui();
    }
}

// ===== 控制面：Tauri 命令（前端 invoke，不经 WS）=====

/// 在光标处弹出窗口原生系统菜单（还原/移动/大小/最小化/最大化/关闭）。
/// 自绘标题栏后系统头没了，右键菜单由此补回（VS Code 同款体验）。仅 Windows；
/// mac/Linux 无此习惯，stub no-op（前端无感）。
#[cfg(target_os = "windows")]
#[tauri::command]
fn show_system_menu(window: tauri::WebviewWindow) {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetSystemMenu, PostMessageW, SendMessageW, SetForegroundWindow,
        TrackPopupMenu, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_NULL, WM_SYSCOMMAND,
    };
    let Ok(h) = window.hwnd() else { return };
    // tauri(windows crate) HWND → windows-sys HWND(同为 *mut c_void 包裹)
    let hwnd = h.0 as windows_sys::Win32::Foundation::HWND;
    unsafe {
        let mut pt = POINT { x: 0, y: 0 };
        if GetCursorPos(&mut pt) == 0 {
            return;
        }
        let menu = GetSystemMenu(hwnd, 0);
        if menu.is_null() {
            return;
        }
        // TrackPopupMenu 经典配方(Raymond Chen)：前后配 SetForegroundWindow/WM_NULL，
        // 否则菜单一闪而过或点外面不消失
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD,
            pt.x,
            pt.y,
            0,
            hwnd,
            std::ptr::null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        if cmd != 0 {
            SendMessageW(hwnd, WM_SYSCOMMAND, cmd as usize, 0);
        }
    }
}

#[cfg(not(target_os = "windows"))]
#[tauri::command]
fn show_system_menu() {}

#[tauri::command]
async fn get_port_groups(
    state: tauri::State<'_, AppState>,
) -> Result<ss_server::port_groups::Snapshot, String> {
    state.port_groups.get()
}

#[tauri::command]
async fn update_port_groups(
    state: tauri::State<'_, AppState>,
    operation: ss_server::port_groups::Operation,
) -> Result<ss_server::port_groups::Snapshot, String> {
    state.port_groups.update(operation)
}

#[tauri::command]
async fn get_settings() -> Result<Settings, String> {
    Ok(ss_server::settings::load())
}

fn require_access_admin(window: &tauri::WebviewWindow) -> Result<(), String> {
    if window.label() == "main" { Ok(()) } else { Err("请在本机主窗口管理远程访问验证".into()) }
}

#[tauri::command]
async fn get_access_status(window: tauri::WebviewWindow, state: tauri::State<'_, AppState>) -> Result<ss_server::access::AccessStatus, String> {
    require_access_admin(&window)?;
    Ok(state.access.status())
}

#[tauri::command]
async fn save_access_config(
    window: tauri::WebviewWindow,
    config: ss_server::access::AccessConfig,
    supervisor: tauri::State<'_, Arc<ServiceSupervisor>>,
) -> Result<(), String> {
    require_access_admin(&window)?;
    supervisor.configure_access(config, &ss_server::settings::load()).await
}

#[tauri::command]
async fn rotate_access_code(window: tauri::WebviewWindow, state: tauri::State<'_, AppState>) -> Result<ss_server::access::AccessStatus, String> {
    require_access_admin(&window)?;
    Ok(state.access.rotate_code())
}

#[tauri::command]
async fn revoke_access_sessions(window: tauri::WebviewWindow, state: tauri::State<'_, AppState>) -> Result<(), String> {
    require_access_admin(&window)?;
    state.access.revoke_all();
    Ok(())
}

#[tauri::command]
async fn verify_remote_access(window: tauri::WebviewWindow, state: tauri::State<'_, AppState>, dev_id: String, code: String) -> Result<(), String> {
    require_access_admin(&window)?;
    state.devices.verify_remote_access(&dev_id, code.trim()).await
}

#[tauri::command]
async fn save_settings(
    state: tauri::State<'_, AppState>,
    settings: Settings,
) -> Result<(), String> {
    ss_server::settings::save(&settings)?;
    state.scripts.enable_scripting.store(
        settings.enable_scripting,
        std::sync::atomic::Ordering::Relaxed,
    );
    Ok(())
}

/// 打开脚本日志目录(不存在则先创建):系统文件管理器,经 tauri-plugin-opener。
#[tauri::command]
async fn open_script_log_dir() -> Result<(), String> {
    let dir = ss_server::script_logs::dir().ok_or("无法定位配置目录")?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    tauri_plugin_opener::open_path(dir, None::<&str>).map_err(|e| e.to_string())
}

/// 应用配置：写 settings.json + 重启服务使新监听地址/端口生效。
/// 串口连接和宏保留（AppState 跨重启共享）。
#[tauri::command]
async fn apply_settings(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    settings: Settings,
    supervisor: tauri::State<'_, Arc<ServiceSupervisor>>,
) -> Result<(), String> {
    ss_server::settings::save(&settings)?;
    state.scripts.enable_scripting.store(
        settings.enable_scripting,
        std::sync::atomic::Ordering::Relaxed,
    );
    match supervisor.restart(&settings).await {
        Ok(()) => {
            let _ = app.emit("service-status", serde_json::json!({ "running": true }));
            Ok(())
        }
        Err(e) => {
            let _ = app.emit(
                "service-status",
                serde_json::json!({ "running": false, "error": e.clone() }),
            );
            Err(e)
        }
    }
}

#[tauri::command]
async fn service_status(
    supervisor: tauri::State<'_, Arc<ServiceSupervisor>>,
) -> Result<ServiceStatus, String> {
    Ok(supervisor.status().await)
}

/// 加载用户宏（配置目录 macros.json）。宏是用户配置，跟着用户走，不存服务端状态。
#[tauri::command]
async fn load_macros() -> Result<std::collections::BTreeMap<String, ss_core::Macro>, String> {
    Ok(ss_server::macros_store::load())
}

/// 保存用户宏到 macros.json。
#[tauri::command]
async fn save_macros(
    state: tauri::State<'_, AppState>,
    macros: std::collections::BTreeMap<String, ss_core::Macro>,
) -> Result<(), String> {
    ss_server::macros_store::save(&macros)?;
    let _ = state.scripts.script_bus.send(());
    Ok(())
}

#[tauri::command]
async fn library_get(
    state: tauri::State<'_, AppState>,
    kind: ss_server::libraries::Kind,
) -> Result<ss_server::libraries::Snapshot, String> {
    ss_server::libraries::get(kind, &state.instance_id)
}

#[tauri::command]
async fn library_patch(
    state: tauri::State<'_, AppState>,
    kind: ss_server::libraries::Kind,
    changes: ss_server::libraries::Changes,
) -> Result<ss_server::libraries::Snapshot, String> {
    let result = ss_server::libraries::patch(kind, &changes, &state.instance_id)?;
    if !changes.is_empty() {
        let _ = state.scripts.script_bus.send(());
    }
    Ok(result)
}

#[tauri::command]
fn load_device_links(window: tauri::WebviewWindow) -> Result<Vec<ss_server::device_links::Device>, String> {
    require_access_admin(&window)?;
    ss_server::device_links::load()
}

#[tauri::command]
fn save_device_links(window: tauri::WebviewWindow, devices: Vec<ss_server::device_links::Device>) -> Result<(), String> {
    require_access_admin(&window)?;
    ss_server::device_links::save(devices)
}

/// 加载远程设备列表（配置目录 remotes.json）。桌面端持久化，跟着机器走。
#[tauri::command]
async fn load_remotes(state: tauri::State<'_, AppState>) -> Result<Vec<ss_core::RemoteDevice>, String> {
    let storage = state.storage.as_ref().ok_or("无法定位配置目录")?;
    Ok(ss_server::remotes_store::load_at(storage.root()))
}

/// 保存远程设备列表到 remotes.json。落盘后同步设备连接池(新增即建连,删除即断连)。
#[tauri::command]
async fn save_remotes(
    state: tauri::State<'_, AppState>,
    remotes: Vec<ss_core::RemoteDevice>,
) -> Result<(), String> {
    let storage = state.storage.as_ref().ok_or("无法定位配置目录")?;
    ss_server::remotes_store::save_at(storage.root(), &remotes)?;
    state.refresh_remotes(&remotes); // 首次保存设备时拉起(幂等)
    Ok(())
}

/// 设备在线状态快照(设备卡状态点初始态;后续增量走 devices-changed 事件)。
#[tauri::command]
async fn list_devices(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<ss_server::protocol::DeviceStateView>, String> {
    Ok(state.devices.device_states())
}

/// 手动断开设备(断开按钮):停止重连,端口转断开态。
#[tauri::command]
async fn device_disconnect(
    state: tauri::State<'_, AppState>,
    dev_id: String,
) -> Result<(), String> {
    state.devices.disconnect(&dev_id)
}

/// 手动重连设备(重连按钮):删旧连接建新。
#[tauri::command]
async fn device_connect(state: tauri::State<'_, AppState>, dev_id: String) -> Result<(), String> {
    state.devices.reconnect(&dev_id)
}

/// 加载用户脚本(配置目录 scripts.json)。与宏一样是用户配置,跟着用户走。
#[tauri::command]
async fn load_scripts() -> Result<std::collections::BTreeMap<String, ss_core::Script>, String> {
    Ok(ss_server::scripts_store::load())
}

/// 脚本编写 SKILL 全文(嵌入二进制;前端「脚本指南」对话框展示 / 复制给外部 Agent)。
#[tauri::command]
async fn get_script_skill() -> Result<String, String> {
    Ok(ss_server::SCRIPT_SKILL.into())
}

/// 保存用户脚本到 scripts.json,并广播变更(让其它客户端/本机 UI 即时刷新,不必重启)。
#[tauri::command]
async fn save_scripts(
    state: tauri::State<'_, AppState>,
    scripts: std::collections::BTreeMap<String, ss_core::Script>,
) -> Result<(), String> {
    ss_server::scripts_store::save(&scripts)?;
    let _ = state.scripts.script_bus.send(());
    Ok(())
}

// ===== 数据面：Tauri command（本地模式 IPC，与 axum WS 是同一核心域的两个 adapter）=====

/// 窗口级会话注册表：把 Tauri 窗口 label 映射到串口占有份额归属的 SessionId。
/// open/close 命令按调用窗口取/建会话；窗口销毁时 take 出会话并 release_all。
#[derive(Default)]
struct SessionRegistry {
    map: Mutex<HashMap<String, SessionId>>,
}

impl SessionRegistry {
    fn get_or_create(&self, label: &str) -> SessionId {
        let mut map = self.map.lock().unwrap();
        *map.entry(label.to_string()).or_insert_with(SessionId::next)
    }
    fn take(&self, label: &str) -> Option<SessionId> {
        self.map.lock().unwrap().remove(label)
    }
    /// 当前所有本地窗口的会话(用于 force_close_others 的 keep 集合)。
    fn all(&self) -> HashSet<SessionId> {
        self.map.lock().unwrap().values().cloned().collect()
    }
}

/// 本地模式字节直传通道注册表：(窗口 label, 端口) → Channel。
///
/// 与 SessionRegistry 同构（都按 window.label 索引），让 Destroyed 清理一行搞定。
/// DataReceived 按 port 广播到所有登记窗口——当前只有主窗口用 LocalTransport，
/// 远程窗口走 WS 不登记 channel，故 send 返回 0 时静默丢弃（本地不关心）。
#[derive(Default)]
struct PortChannels {
    // window_label → (port → channel)
    map: Mutex<HashMap<String, HashMap<String, Channel<InvokeResponseBody>>>>,
}

impl PortChannels {
    /// 登记。同 (window,port) 重复登记覆盖前者（前端 reload 重连场景）。
    fn register(&self, window_label: &str, port: &str, channel: Channel<InvokeResponseBody>) {
        let mut map = self.map.lock().unwrap();
        map.entry(window_label.to_string())
            .or_default()
            .insert(port.to_string(), channel);
    }

    /// 按 port 广播原始字节到所有登记窗口。返回命中窗口数。
    /// 锁内只收集 Channel clone（Arc 内部，廉价），立即放锁再 send，
    /// 避免 Channel::send 的 webview eval 在锁内阻塞 register/remove。
    fn send(&self, port: &str, data: Vec<u8>) -> usize {
        let targets: Vec<Channel<InvokeResponseBody>> = {
            let map = self.map.lock().unwrap();
            map.values().filter_map(|w| w.get(port).cloned()).collect()
        };
        let len = targets.len();
        if len == 0 {
            return 0;
        }
        let mut data = Some(data);
        for (i, ch) in targets.iter().enumerate() {
            // 最后一个窗口吃原始 data（move），其余 clone。实际单窗口恒为 1 个。
            let payload = if i == len - 1 {
                data.take().unwrap()
            } else {
                data.as_ref().unwrap().clone()
            };
            // send 失败（webview 已死）→ Err，静默忽略；不阻断其它窗口
            let _ = ch.send(InvokeResponseBody::Raw(payload));
        }
        len
    }

    /// 摘某窗口某端口（close_port_stream）。
    fn remove_port(&self, window_label: &str, port: &str) {
        if let Some(w) = self.map.lock().unwrap().get_mut(window_label) {
            w.remove(port);
        }
    }

    /// 摘所有窗口下该端口（PortClosed 全局关闭兜底）。
    fn remove_port_all(&self, port: &str) {
        for w in self.map.lock().unwrap().values_mut() {
            w.remove(port);
        }
    }

    /// 摘某窗口全部通道（Destroyed）。
    fn remove_window(&self, window_label: &str) {
        self.map.lock().unwrap().remove(window_label);
    }
}

#[tauri::command]
async fn list_ports(state: tauri::State<'_, AppState>) -> Result<Vec<ss_server::PortView>, String> {
    Ok(ss_server::list_ports_with_meta(&state).await)
}

/// 打开端口并订阅字节流。
/// 顺序：先 register channel 再 acquire——确保端口产生数据前通道已就位，不丢首批；
/// acquire 失败时回滚 register，防悬挂通道。
#[tauri::command]
async fn open_port_stream(
    sessions: tauri::State<'_, SessionRegistry>,
    channels: tauri::State<'_, PortChannels>,
    state: tauri::State<'_, AppState>,
    window: tauri::Window,
    port: String,
    config: ss_core::SerialConfig,
    on_event: Channel<InvokeResponseBody>,
) -> Result<ss_core::AcquireResult, OpenErrorView> {
    let session = sessions.get_or_create(window.label());
    let label = window.label().to_string();
    // 端口键规范化(剥遗留 local::;UI 传真实键,恒等兜底):channel 注册键与事件转发的 map 键恒一致。
    // 注意:UI 只传真键——若未来支持别名输入,这里须改走 state.manager.canon_key,
    // 否则 channel 注册键与 manager 解析后的 map 键分叉,事件路由丢失。
    let port = ss_core::normalize_port_key(&port);
    channels.register(&label, &port, on_event);
    match state.runtime.acquire(port.clone(), config, session).await {
        Ok(result) => Ok(result),
        Err(e) => {
            channels.remove_port(&label, &port);
            // 结构化错误:invoke reject 载荷为 {message, ssh?}(SSH 认证/host key 分类,
            // 前端弹交互闭环);非 SSH 来源 ssh=None
            let ssh = match &e {
                ss_core::SerialError::OpenFailed {
                    detail: Some(json), ..
                } => ss_server::ssh::SshOpenError::from_detail(json),
                _ => None,
            };
            Err(OpenErrorView {
                message: e.to_string(),
                ssh,
            })
        }
    }
}

/// open_port_stream 的结构化错误(序列化为 invoke reject 载荷)。
#[derive(serde::Serialize)]
struct OpenErrorView {
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    ssh: Option<ss_server::ssh::SshOpenError>,
}

/// 关闭订阅并释放持有。先 release 再 remove：
/// release 期间仍在途的数据能被通道消费；末位释放触发 PortClosed 会兜底 remove_port_all。
#[tauri::command]
async fn close_port_stream(
    sessions: tauri::State<'_, SessionRegistry>,
    channels: tauri::State<'_, PortChannels>,
    state: tauri::State<'_, AppState>,
    window: tauri::Window,
    port: String,
) -> Result<ss_core::ReleaseOutcome, String> {
    let session = sessions.get_or_create(window.label());
    let port = ss_core::normalize_port_key(&port); // 与 open_port_stream 的注册键同形态
    let outcome = state
        .runtime
        .release(&port, session)
        .await
        .map_err(|e| e.to_string())?;
    channels.remove_port(window.label(), &port);
    Ok(outcome)
}

/// 强制关闭:只踢远程持有者(线上),保留本地窗口的持有。仅本地 UI 提供(不暴露给 WS)。
/// 踢出通知(Kicked 消息,连接保留)由 ss_server::force_close 统一下发。
#[tauri::command]
async fn force_close_port(
    sessions: tauri::State<'_, SessionRegistry>,
    state: tauri::State<'_, AppState>,
    port: String,
) -> Result<(), String> {
    let local = sessions.all();
    ss_server::force_close(&state, &port, &local)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// 设置端口别名（""/None = 清除）。写配置目录 ports.json 并广播元数据变更，
/// 让已连的远程 WS 客户端刷新。open 命令不碰磁盘——别名一律走此入口。
/// 远端设备的别名转发是同步阻塞 RPC(最长 10s)——包 spawn_blocking 勿占 worker。
#[tauri::command]
async fn set_port_alias(
    state: tauri::State<'_, AppState>,
    port: String,
    alias: Option<String>,
) -> Result<(), String> {
    let st = state.inner().clone();
    tokio::task::spawn_blocking(move || ss_server::set_alias_and_notify(&st, &port, alias))
        .await
        .map_err(|e| format!("join 错误: {}", e))?
}

// ===== SSH 设备管理面（与 WS ssh_* action 同一数据面，本地 IPC 出口） =====

#[tauri::command]
async fn device_online_binding(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    id: String,
    ssh: bool,
    host: String,
    port: u16,
) -> Result<ss_server::discovery::OnlineBinding, String> {
    require_access_admin(&window)?;
    let current = || async {
        if ssh {
            state.ssh.online_peer(&id, &host, port).await
        } else {
            state.devices.online_peer(&id, &host, port)
        }
    };
    let peer = current().await.ok_or(if ssh {
        "未找到当前目标的在线 SSH 会话，请先打开终端"
    } else {
        "远程服务未在线或地址已变化，请先连接"
    })?;
    let binding = tokio::task::spawn_blocking(move || peer.binding())
        .await.map_err(|e| e.to_string())??;
    if current().await != Some(peer) {
        return Err("查询期间连接已断开或切换，请重试".into());
    }
    Ok(binding)
}

#[tauri::command]
async fn device_neighbor_lookup(
    state: tauri::State<'_, AppState>,
    window: tauri::WebviewWindow,
    mac: Option<String>,
    peer: Option<std::net::Ipv4Addr>,
) -> Result<ss_server::discovery::Lookup, String> {
    require_access_admin(&window)?;
    let scanner = state.ssh.recovery().scanner().clone();
    tokio::task::spawn_blocking(move || scanner.query(mac.as_deref(), peer))
        .await.map_err(|e| e.to_string())?
}

/// 主动 ARP 扫描：进度经 IPC Channel 推给前端，结果只含绑定 MAC 的匹配项。
/// 扫描本体阻塞（发探测 + 等应答约 10 秒），放 spawn_blocking；同时只允许一个扫描。
#[tauri::command]
async fn device_neighbor_scan(
    state: tauri::State<'_, AppState>,
    window: tauri::WebviewWindow,
    mac: String,
    preview: Vec<ss_server::discovery::Scope>,
    selected: usize,
    on_progress: tauri::ipc::Channel<ss_server::discovery::Progress>,
) -> Result<ss_server::discovery::Scan, String> {
    require_access_admin(&window)?;
    let scanner = state.ssh.recovery().scanner().clone();
    tokio::task::spawn_blocking(move || {
        scanner.scan(&mac, &preview, selected, &|progress| {
            let _ = on_progress.send(progress);
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 取消进行中的主动扫描（幂等；面板关闭、绑定或目标变化时调用）。
#[tauri::command]
fn device_neighbor_scan_cancel(state: tauri::State<'_, AppState>) {
    state.ssh.recovery().scanner().cancel_scan();
}

/// 主动扫描前展示的本机网络范围（哪些网段会被扫描、哪些被跳过及原因）。
#[tauri::command]
async fn device_scan_scope(
    window: tauri::WebviewWindow,
) -> Result<Vec<ss_server::discovery::Scope>, String> {
    require_access_admin(&window)?;
    tokio::task::spawn_blocking(ss_server::discovery::scope)
        .await
        .map_err(|e| e.to_string())?
}

/// "连接一次"：下一次连接临时改拨用户在候选提示里选定的找回地址，不修改配置。
#[tauri::command]
async fn ssh_connect_once(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    host_id: String,
    ip: std::net::Ipv4Addr,
    origin: ss_server::discovery::Origin,
) -> Result<(), String> {
    require_access_admin(&window)?;
    state.ssh.connect_once_for(&host_id, ip, origin)
}

#[tauri::command]
async fn resolve_device(
    state: tauri::State<'_, AppState>,
    id: String,
    ssh: bool,
) -> Result<Vec<String>, String> {
    let host = if ssh {
        state.ssh.registry_snapshot().into_iter().find(|h| h.id == id).map(|h| h.host)
    } else {
        state.devices.device_states().into_iter().find(|d| d.id == id).map(|d| d.host)
    }.ok_or_else(|| "设备不存在".to_owned())?;
    ss_server::discovery::resolved_ips(&host).await
}

/// SSH 注册表全量。
#[tauri::command]
fn ssh_profiles(window: tauri::WebviewWindow, alias: Option<String>) -> Result<serde_json::Value,String> {
    require_access_admin(&window)?;
    use ss_server::ssh::profile;
    match alias {
        Some(name)=>Ok(serde_json::json!(profile::resolve(&name)?)),
        None=>Ok(serde_json::json!(profile::aliases()?)),
    }
}

#[tauri::command]
async fn ssh_list(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
) -> Result<Vec<ss_server::ssh::SshHostRecord>, String> {
    require_access_admin(&window)?;
    Ok(ss_server::ssh::managed::desktop_summary(state.ssh.registry_snapshot()))
}

#[tauri::command]
async fn ssh_login_probe(window: tauri::WebviewWindow, host: String, port: u16, legacy: bool) -> Result<String, String> {
    require_access_admin(&window)?;
    let record = ss_server::ssh::SshHostRecord {
        mac: None,
        sudo: None, host, port, allow_legacy_mac: legacy, id: String::new(), username: String::new(),
        auth: ss_server::ssh::SshAuthRecord::Agent, endpoints: vec![], nickname: None,
    };
    let fp = ss_server::ssh::session::probe_key(&record).await?;
    if ss_server::ssh::store::known_fingerprint(&record.host, port).is_some_and(|old|old!=fp) {
        return Err("指纹与已信任记录不同，请先手动检查主机".into());
    }
    Ok(fp)
}

#[tauri::command]
fn interactive_answer(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    id: String,
    decision: String,
    answer: ss_server::interactive::Answer,
) -> Result<(), String> {
    require_access_admin(&window)?;
    ss_server::interactive::answer(&state, &id, &decision, answer)
}

#[tauri::command]
fn interactive_credentials(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    edit: ss_server::interactive::Edit,
) -> Result<serde_json::Value, String> {
    require_access_admin(&window)?;
    ss_server::interactive::manage(&state, edit)
}

#[tauri::command]
fn credential_requests(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
) -> Result<Vec<serde_json::Value>, String> {
    require_access_admin(&window)?;
    Ok(ss_server::auth::pending(&state))
}

#[tauri::command]
async fn credential_decide(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    id: String,
    decision: String,
) -> Result<(), String> {
    require_access_admin(&window)?;
    ss_server::auth::decide(&state, &id, &decision)
}

/// SSH 注册表全量覆盖：先落盘（失败不动内存）再同步会话池，广播列表刷新。
#[tauri::command]
async fn ssh_save(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    hosts: Vec<ss_server::ssh::SshHostRecord>,
    verified: Option<String>,
) -> Result<(), String> {
    require_access_admin(&window)?;
    ss_server::auth::revoke(&state,None);
    ss_server::ssh::managed::save(&state.ssh,hosts,true,verified.as_deref())?;
    let _ = state.meta_bus.send(());
    Ok(())
}

/// 明确确认找回结果后更新一个 SSH 目标。前端不能传入任意新地址或指纹。
#[tauri::command]
async fn ssh_save_recovered(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    host_id: String,
    token: String,
) -> Result<(), String> {
    require_access_admin(&window)?;
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        state.ssh.save_recovered(&host_id, &token)?;
        ss_server::auth::revoke(&state, None);
        let _ = state.meta_bus.send(());
        Ok(())
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn ssh_test_draft(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    draft: ss_server::ssh::SshHostRecord,
    verified: Option<String>,
) -> Result<Option<String>, String> {
    require_access_admin(&window)?;
    ss_server::ssh::managed::test_draft(&state.ssh, draft, verified).await
}

/// Test without creating a terminal; keep classified errors for confirmation dialogs.
#[tauri::command]
async fn ssh_test(
    state: tauri::State<'_, AppState>,
    host_id: String,
) -> Result<(bool, String, Option<ss_server::ssh::SshOpenError>), String> {
    let rec = state
        .ssh
        .registry_snapshot()
        .into_iter()
        .find(|r| r.id == host_id)
        .ok_or_else(|| format!("未知 SSH 设备: {host_id}"))?;
    match state.ssh.test_connection(rec).await {
        Ok(()) => Ok((true, String::new(), None)),
        Err(e) => Ok((false, e.message(), Some(e))),
    }
}

/// File sessions belong to the invoking window, independently of terminal ownership.
#[tauri::command]
async fn ssh_files(
    state: tauri::State<'_, AppState>,
    window: tauri::Window,
    host_id: String,
    operation: ss_server::ssh::files::FileOperation,
) -> Result<ss_server::ssh::files::FileResult, String> {
    let owner = format!("window:{}", window.label());
    let result = ss_server::ssh::files::execute(&state.ssh, &state.devices, &owner, &host_id, operation).await;
    if window.app_handle().get_webview_window(window.label()).is_none() {
        ss_server::ssh::files::release_owner(&state.ssh, &owner).await;
        return Err("窗口已关闭".into());
    }
    result
}

/// 分配下一个空闲 SSH 实例名（shell / shell@N，最小空闲；以 manager 占有权快照为唯一依据）。
#[tauri::command]
async fn ssh_next_instance(
    state: tauri::State<'_, AppState>,
    host_id: String,
    base: String,
) -> Result<String, String> {
    let occupied: Vec<String> = state
        .manager
        .snapshot_open_states()
        .await
        .into_iter()
        .map(|p| p.name)
        .collect();
    Ok(ss_server::ssh::next_instance_key(
        &host_id, &base, &occupied,
    ))
}

/// 信任 SSH 服务器指纹(确认弹窗的"信任并连接"):直连记录即断。返回记录的指纹。
#[tauri::command]
async fn ssh_trust_host(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    host_id: String,
    fingerprint: String,
) -> Result<String, String> {
    require_access_admin(&window)?;
    let record = state.ssh.registry_snapshot().into_iter().find(|r|r.id==host_id).ok_or("未知设备")?;
    ss_server::auth::revoke(&state,None);
    tokio::task::spawn_blocking(move || ss_server::ssh::session::trust_verified(record,Some(&fingerprint)))
        .await
        .map_err(|e| format!("join 错误: {e}"))?
}

/// PTY 尺寸变更（xterm fit → window_change）。SSH 实例消费；其它端口静默成功。
#[tauri::command]
async fn resize_port(
    state: tauri::State<'_, AppState>,
    port: String,
    cols: u32,
    rows: u32,
) -> Result<(), String> {
    let (dev, rest) = ss_core::split_port_key(&port);
    if dev != ss_core::LOCAL_DEVICE_ID && state.ssh.has_host(dev) {
        state.ssh.resize_blocking(dev, rest, cols, rows);
    }
    Ok(())
}

/// 弹出原生保存对话框让用户选位置，写 JSON 文本。桌面端导出用（Web 走浏览器 blob 下载）。
/// 返回 true=已保存，false=用户取消（不报错）。
#[tauri::command]
async fn save_json_file(default_name: String, content: String) -> Result<bool, String> {
    let file = rfd::AsyncFileDialog::new()
        .set_file_name(&default_name)
        .add_filter("JSON", &["json"])
        .save_file()
        .await;
    match file {
        Some(handle) => {
            handle
                .write(content.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// 脚本 file 类型参数的"浏览"按钮：原生文件选择框（同步 rfd 在 blocking 线程弹，与
/// capture_begin 同款）。返回 None=用户取消。
#[tauri::command]
async fn pick_open_file() -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(|| rfd::FileDialog::new().pick_file())
        .await
        .map_err(|e| e.to_string())
        .map(|p| p.map(|path| path.to_string_lossy().into_owned()))
}

// ===== 终端记录落盘(capture:串口 RX 流写文件,非应用诊断日志) =====
//
// GUI 会话级功能,不进 ss_server::AppState(headless 不涉及;Tauri 侧独立 managed state,
// 与共享数据面解耦)。前端 onData 钩子按端口入队,~500ms 攒批经 capture_write 追加;
// 句柄常驻本表,tab 关闭(capture_end)/进程退出(Drop→OS 收尾)即释放。
// 命名刻意避开 log_*:那是 tracing 应用日志的领地。

/// 终端记录会话登记:id → 写句柄。u64 id 由单调计数器分配,前端持 id 追加/结束。
#[derive(Default)]
struct CaptureFiles(
    Mutex<HashMap<u64, std::io::BufWriter<std::fs::File>>>,
    std::sync::atomic::AtomicU64,
);

/// capture_begin 的回执:句柄 id + 完整路径(前端只读展示用)。
#[derive(Clone, serde::Serialize)]
#[serde(crate = "serde")]
struct CaptureTarget {
    id: u64,
    path: String,
}

/// 选位并开档:原生保存对话框(同步 rfd 在 blocking 线程弹——0.15 的 AsyncFileHandle
/// 拿不到完整路径,同步版直接回 PathBuf)。选即建/truncate:可写性当场验证,覆盖确认
/// 交给原生对话框。返回 None=用户取消。
#[tauri::command]
async fn capture_begin(
    state: tauri::State<'_, CaptureFiles>,
    default_name: String,
) -> Result<Option<CaptureTarget>, String> {
    let picked = tauri::async_runtime::spawn_blocking(move || {
        rfd::FileDialog::new()
            .set_file_name(&default_name)
            .add_filter("记录文件", &["log"])
            .save_file()
    })
    .await
    .map_err(|e| e.to_string())?;
    let Some(path) = picked else {
        return Ok(None);
    };
    let file = std::fs::File::create(&path).map_err(|e| format!("创建记录文件失败: {e}"))?;
    let id = state.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    state
        .0
        .lock()
        .unwrap()
        .insert(id, std::io::BufWriter::new(file));
    Ok(Some(CaptureTarget {
        id,
        path: path.display().to_string(),
    }))
}

/// 追加一批字节。磁盘 IO 经 spawn_blocking(勿占 async worker——与 set_port_alias 同一
/// 标准);经 try_clone 复制句柄写、BufWriter 留在表内(capture_end 才摘),同 id 并发写由
/// 前端单飞保证。写后即 flush:进程退出最多丢当前未满批(~500ms),不依赖退出钩子。
#[tauri::command]
async fn capture_write(
    state: tauri::State<'_, CaptureFiles>,
    id: u64,
    data: Vec<u8>,
) -> Result<(), String> {
    let file = {
        let files = state.0.lock().unwrap();
        files
            .get(&id)
            .ok_or_else(|| "记录会话不存在或已结束".to_string())?
            .get_ref()
            .try_clone()
            .map_err(|e| format!("复制文件句柄失败: {e}"))?
    };
    tauri::async_runtime::spawn_blocking(move || {
        let mut f = file;
        f.write_all(&data)
            .map_err(|e| format!("写入记录失败: {e}"))?;
        f.flush().map_err(|e| format!("刷盘记录失败: {e}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 结束会话:可选尾批数据 + flush + 摘句柄在同一次调用内完成(前端"关 tab/换文件"
/// 收尾走这里,避免 write/end 两条 IPC 交错)。flush 失败返回 Err——磁盘满等场景
/// 最后一批丢了用户应知情,由前端 toast。
#[tauri::command]
async fn capture_end(
    state: tauri::State<'_, CaptureFiles>,
    id: u64,
    data: Option<Vec<u8>>,
) -> Result<(), String> {
    let mut files = state.0.lock().unwrap();
    let mut w = files
        .remove(&id)
        .ok_or_else(|| "记录会话不存在或已结束".to_string())?;
    if let Some(data) = data {
        w.write_all(&data)
            .map_err(|e| format!("写入记录失败: {e}"))?;
    }
    w.flush().map_err(|e| format!("收尾刷盘失败: {e}"))
}

#[tauri::command]
async fn write_port(
    state: tauri::State<'_, AppState>,
    window: tauri::Window,
    port: String,
    data: String,
) -> Result<usize, String> {
    let key = state.manager.canon_key(&port);
    let len = data.len();
    let receipt = state
        .manager
        .enqueue_write_canonical(key, bytes::Bytes::from(data.into_bytes()))
        .await
        .map_err(|e| e.to_string())?;
    if !receipt.pipelined {
        return receipt.finish().await.map_err(|e| e.to_string());
    }
    tauri::async_runtime::spawn(async move {
        if let Err(error) = receipt.finish().await {
            let _ = window.emit_to(
                window.label(),
                "serial-error",
                serde_json::json!({ "message": format!("{port}: {error}") }),
            );
        }
    });
    Ok(len)
}

#[tauri::command]
async fn run_macro(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    name: String,
    port: String,
    r#macro: ss_core::Macro,
    run_id: String,
) -> Result<(), String> {
    let manager = state.manager.clone();
    let app = app.clone();
    // 注册停止信号(复用 script_runs 表,owner=Window):关窗时一并 abort 防 orphan;stop_macro set flag 退出。
    // paused 为占位 flag:宏不感知暂停(pause/resume 对宏 run_id 是 no-op,kind 区分后 warn)。
    let abort = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    state.scripts.script_runs.lock().unwrap().insert(
        run_id.clone(),
        ss_server::ScriptRun {
            abort: abort.clone(),
            paused: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            owner: ss_server::ScriptOwner::Window(window.label().to_string()),
            kind: ss_server::ScriptKind::Macro,
        },
    );
    let script_runs = state.scripts.script_runs.clone();
    let run_id_for_cleanup = run_id.clone();
    tokio::spawn(async move {
        let result = ss_core::run_macro(&port, &r#macro, &manager, abort).await;
        script_runs.lock().unwrap().remove(&run_id_for_cleanup);
        let (success, message) = match result {
            Ok(()) => (true, "完成".to_string()),
            Err(ss_core::MacroError::Aborted) => {
                (false, ss_core::MacroError::Aborted.display_message())
            }
            Err(e) => (false, e.to_string()),
        };
        let _ = app.emit(
            "macro-result",
            serde_json::json!({ "run_id": run_id, "name": name, "success": success, "message": message }),
        );
    });
    Ok(())
}

/// 运行 JS 脚本(本地主权路径,不查 enable_scripting——那是远程 WS/MCP 的闸门)。
/// state.manager 是 Arc<SerialManager>,run_script 正好收 Arc,直接 move。
// Tauri command 参数逐个注入,无法聚 struct
#[allow(clippy::too_many_arguments)]
#[tauri::command]
async fn run_script(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    name: String,
    port: String,
    script: ss_core::Script,
    args: std::collections::HashMap<String, String>,
    run_id: String,
) -> Result<(), String> {
    let manager = state.manager.clone();
    let app = app.clone();
    // 注册停止/暂停信号(归属本窗口,关窗时一并 abort 防 orphan):stop_script set abort →
    // sleep 分段轮询退出;pause/resume_script set/clear paused → 字节码边界冻结/继续。
    let abort = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let paused = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    state.scripts.script_runs.lock().unwrap().insert(
        run_id.clone(),
        ss_server::ScriptRun {
            abort: abort.clone(),
            paused: paused.clone(),
            owner: ss_server::ScriptOwner::Window(window.label().to_string()),
            kind: ss_server::ScriptKind::Script,
        },
    );
    let script_runs = state.scripts.script_runs.clone();
    let run_id_for_cleanup = run_id.clone();
    // 通知判定要拿到发起窗口的可见态：窗口隐藏(驻留托盘)/最小化时推系统通知，
    // 可见时运行卡已展示结果、不再打扰。win 与 app 一起 move 进 spawn。
    let win = window.clone();
    let app_for_notify = app.clone();
    tokio::spawn(async move {
        // None 超时 = 无总时长上限(长跑复现);停止靠 abort + sleep 分段轮询。
        let result = ss_core::run_script_with_timeout(
            &port,
            &script.code,
            manager,
            None,
            args,
            &run_id,
            abort,
            paused,
            None, // GUI 日志走 EventBus 实时推(按 run_id 路由),无需 sink
            // 落盘策略唯一在 script_logs(开关开才 Some);日志文件经设置页「打开目录」查看
            ss_server::script_logs::log_file_for(&port, Some(&name)),
            None, // Tauri GUI 非 MCP 来源,写闸不适用
        )
        .await;
        script_runs.lock().unwrap().remove(&run_id_for_cleanup);
        let (success, message) = match result {
            Ok(()) => (true, "完成".to_string()),
            // Aborted 用 display_message(「已停止」)对齐 WS 路径;其它本地保留 Display 详情。
            Err(ss_core::ScriptError::Aborted) => {
                (false, ss_core::ScriptError::Aborted.display_message())
            }
            Err(e) => (false, e.to_string()),
        };
        let _ = app.emit(
            "script-result",
            serde_json::json!({ "run_id": run_id, "name": name, "success": success, "message": message }),
        );
        // 系统通知：仅窗口不可见时（见上方 win 注释）。失败仅 warn——通知是增值通道，
        // 系统/msix 权限拒收不应影响脚本结果流（script-result 事件已送达前端）。
        if !tray::window_shown(&win) {
            let title = if success {
                "脚本完成"
            } else if message == "已停止" {
                "脚本已停止"
            } else {
                "脚本失败"
            };
            use tauri_plugin_notification::NotificationExt;
            if let Err(e) = app_for_notify
                .notification()
                .builder()
                .title(title)
                .body(format!("{name}：{message}"))
                .show()
            {
                tracing::warn!("脚本结束通知发送失败: {e}");
            }
        }
    });
    Ok(())
}

/// 停止运行中的脚本:set 对应 run_id 的 abort flag,脚本经 sleep 分段轮询退出(秒级)。
#[tauri::command]
async fn stop_script(state: tauri::State<'_, AppState>, run_id: String) -> Result<(), String> {
    let flag = state
        .scripts.script_runs
        .lock()
        .unwrap()
        .get(&run_id)
        .map(|r| r.abort.clone());
    match flag {
        Some(f) => f.store(true, std::sync::atomic::Ordering::Relaxed),
        None => tracing::warn!("stop_script: run_id {} 未找到(已结束?)", run_id),
    }
    Ok(())
}

/// 暂停运行中的脚本:set 对应 run_id 的 paused flag,脚本线程冻结于字节码边界
/// (core interrupt handler 循环 + sleep 分段),不杀执行环境、脚本状态不丢;
/// 暂停中 stop_script/关窗清理仍生效(暂停循环每轮先查停止)。宏 run_id 为 no-op(warn)。
#[tauri::command]
async fn pause_script(state: tauri::State<'_, AppState>, run_id: String) -> Result<(), String> {
    let run = state
        .scripts.script_runs
        .lock()
        .unwrap()
        .get(&run_id)
        .map(|r| (r.paused.clone(), r.kind));
    match run {
        Some((f, ss_server::ScriptKind::Script)) => {
            f.store(true, std::sync::atomic::Ordering::Relaxed)
        }
        Some((_, ss_server::ScriptKind::Macro)) => {
            tracing::warn!("pause_script: run_id {} 是宏,宏不支持暂停", run_id)
        }
        None => tracing::warn!("pause_script: run_id {} 未找到(已结束?)", run_id),
    }
    Ok(())
}

/// 继续已暂停的脚本:clear 对应 run_id 的 paused flag,从暂停点原处继续。
#[tauri::command]
async fn resume_script(state: tauri::State<'_, AppState>, run_id: String) -> Result<(), String> {
    let run = state
        .scripts.script_runs
        .lock()
        .unwrap()
        .get(&run_id)
        .map(|r| (r.paused.clone(), r.kind));
    match run {
        Some((f, ss_server::ScriptKind::Script)) => {
            f.store(false, std::sync::atomic::Ordering::Relaxed)
        }
        Some((_, ss_server::ScriptKind::Macro)) => {
            tracing::warn!("resume_script: run_id {} 是宏,宏不支持暂停", run_id)
        }
        None => tracing::warn!("resume_script: run_id {} 未找到(已结束?)", run_id),
    }
    Ok(())
}

/// 停止运行中的宏:与 stop_script 同表(script_runs),set abort flag → 宏经 Delay 分段/Expect select! 退出。
#[tauri::command]
async fn stop_macro(state: tauri::State<'_, AppState>, run_id: String) -> Result<(), String> {
    let flag = state
        .scripts.script_runs
        .lock()
        .unwrap()
        .get(&run_id)
        .map(|r| r.abort.clone());
    match flag {
        Some(f) => f.store(true, std::sync::atomic::Ordering::Relaxed),
        None => tracing::warn!("stop_macro: run_id {} 未找到(已结束?)", run_id),
    }
    Ok(())
}

/// 本地模式数据流：订阅 EventBus，把 SerialEvent 转成 Tauri event 推给前端。
/// 与 axum ws.rs 的事件转发是同一 EventBus 的两个出口（一个走 WS，一个走 IPC）。
/// 另订阅 meta_bus：别名等元数据变更时 emit "ports-meta-changed"，让本地 UI 刷新列表
/// （远程客户端改了别名，本地桌面 UI 也能及时同步，不必等下一个串口事件）。
/// 订阅 script_bus：脚本库变更时 emit "scripts-changed"，让本地 UI 重新 load_scripts
/// （MCP/Tauri 写 scripts.json 后前端即时刷新,不必重启——与 meta 同构）。
fn spawn_event_emitter(
    app: tauri::AppHandle,
    event_bus: std::sync::Arc<ss_core::EventBus>,
    meta_bus: std::sync::Arc<tokio::sync::broadcast::Sender<()>>,
    script_bus: std::sync::Arc<tokio::sync::broadcast::Sender<()>>,
    devices: std::sync::Arc<ss_server::device::DeviceClientManager>,
    port_groups: std::sync::Arc<ss_server::port_groups::PortGroupsStore>,
    recovery: ss_server::discovery::Recovery,
) {
    let app_groups = app.clone();
    let mut groups_rx = port_groups.subscribe();
    tauri::async_runtime::spawn(async move {
        loop {
            match groups_rx.recv().await {
                Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    if let Ok(snapshot) = port_groups.get() {
                        let _ = app_groups.emit("port-groups-changed", snapshot);
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    let app_meta = app.clone(); // 第二个 spawn 用；下面的 async move 会 move 掉 app
    let app_script = app.clone(); // 第三个 spawn（script_bus）用
    let app_dev = app.clone(); // 第四个 spawn（device_bus）用
    let app_address = app.clone(); // 地址找回通知 spawn 用
    let mut rx = event_bus.subscribe_batched();
    tauri::async_runtime::spawn(async move {
        // 主事件流必须容忍 Lagged(broadcast 积压丢弃后 continue)——while-let-Ok 写法
        // 一次 Lagged 即永久退出,本地桌面 UI 从此收不到任何串口数据(预存在坑,
        // 与本文件其余三个 spawn 的 match 写法对齐)。
        loop {
            let event = match rx.recv().await {
                Ok(e) => e,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            match event {
                ss_core::SerialEvent::DataReceived { port, data } => {
                    // 本地字节直传：per-(window,port) channel 二进制快路径。
                    // 无 channel（端口仅 WS/telnet 持有）→ send 返回 0，静默丢弃。
                    if let Some(c) = app.try_state::<PortChannels>() {
                        c.send(&port, data);
                    }
                }
                ss_core::SerialEvent::PortOpened { port } => {
                    let _ = app.emit("serial-opened", &port);
                }
                ss_core::SerialEvent::PortClosed { port } => {
                    // 端口全局关闭：摘所有窗口该端口通道，防悬挂发送到已无效订阅
                    if let Some(c) = app.try_state::<PortChannels>() {
                        c.remove_port_all(&port);
                    }
                    let _ = app.emit("serial-closed", &port);
                }
                ss_core::SerialEvent::PortDisconnected { port } => {
                    // 设备断开:保留 per-(window,port) 通道(重连后字节流接回同一 tab 的 scrollback),
                    // 仅通知前端标"已断开"。区别于 PortClosed 的 remove_port_all(那是真删 tab)。
                    let _ = app.emit("serial-disconnected", &port);
                }
                ss_core::SerialEvent::HoldersChanged { port, holders } => {
                    let _ = app.emit(
                        "serial-holders",
                        serde_json::json!({ "port": port, "holders": holders }),
                    );
                }
                ss_core::SerialEvent::Error { port, message } => {
                    let _ = app.emit(
                        "serial-error",
                        serde_json::json!({ "message": format!("{}: {}", port, message) }),
                    );
                }
                ss_core::SerialEvent::ScriptLog {
                    run_id, message, ..
                } => {
                    // 脚本 log() 输出:按 run_id 路由到对应运行实例的日志区(port 不转发)。
                    let _ = app.emit(
                        "script-log",
                        serde_json::json!({ "run_id": run_id, "message": message }),
                    );
                }
            }
        }
    });

    // 元数据（别名）变更 → 通知本地前端刷新端口列表
    let mut meta_rx = meta_bus.subscribe();
    tauri::async_runtime::spawn(async move {
        // 显式 match：Lagged 继续（积压时不退，否则一次 lag 就永久断本地 meta 通知），
        // 与 ws.rs 的 meta_task 一致。Closed 才退出。
        loop {
            match meta_rx.recv().await {
                Ok(()) => {
                    let _ = app_meta.emit("ports-meta-changed", ());
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    // 设备上下线 → 通知本地前端刷新设备卡状态(与 ws.rs 的 Devices 推送同接 device_bus)
    let mut device_rx = devices.subscribe();
    tauri::async_runtime::spawn(async move {
        loop {
            match device_rx.recv().await {
                Ok(_) => {
                    let _ = app_dev.emit("devices-changed", ());
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    // 地址找回通知 → 本地主窗口。绑定 MAC 的连接原地址不可达时,后端要么已自动
    // 经新地址连上(used 有值),要么给出候选等待用户选择。只推桌面主窗口:候选的
    // 核对与改址依赖本机邻居表,Web/远程窗口形态不涉及。
    let mut address_rx = recovery.subscribe();
    tauri::async_runtime::spawn(async move {
        loop {
            match address_rx.recv().await {
                Ok(notice) => {
                    let _ = app_address.emit_to("main", "device-address", &notice);
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    // 脚本库变更 → 通知本地前端重新 load_scripts(MCP/Tauri 写入后即时刷新)。
    let mut script_rx = script_bus.subscribe();
    tauri::async_runtime::spawn(async move {
        loop {
            match script_rx.recv().await {
                Ok(()) => {
                    let _ = app_script.emit("scripts-changed", ());
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

/// Headless：Supervisor 启动 + 等 ctrl_c + 停止。
fn run_headless() -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let state = create_state();
        let supervisor = ServiceSupervisor::new(state);
        let settings = ss_server::settings::load();
        supervisor
            .start(&settings)
            .await
            .map_err(anyhow::Error::msg)?;
        tracing::info!("headless 运行中，Ctrl+C 退出");
        shutdown_signal().await;
        supervisor.shutdown().await.map_err(anyhow::Error::msg)?;
        tracing::info!("已关闭");
        Ok::<(), anyhow::Error>(())
    })
}

/// GUI：Tauri 窗口 + Supervisor 管理服务（支持热重启）。
fn run_gui() {
    tauri::Builder::default()
        // 单实例插件放在首位，重复启动时唤回主窗口，避免再次初始化服务。
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            tray::show_main_window(app);
        }))
        // 在线升级四件套（仅 GUI 壳；headless 的 run_headless 不注册）：
        //  updater 自更新、process 安装后 relaunch、os 判平台（macOS 不自动安装）、
        //  opener 打开 Release 页（macOS 发现新版 / 任一平台更新失败的回退）。
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_opener::init())
        // 右键菜单"粘贴"读剪贴板走插件(WebView 的 navigator.clipboard.readText 会弹权限窗)
        .plugin(tauri_plugin_clipboard_manager::init())
        // 脚本结束系统通知(Rust 侧调用,前端无感;仅窗口隐藏/最小化时推送,见 run_script)
        .plugin(tauri_plugin_notification::init())
        .on_window_event(|window, event| {
            // 关闭主窗口 = 隐藏到托盘（串口连接/脚本继续跑）。托盘未就绪时退回默认关闭。
            // 远程窗口（label != main）不受影响，照常关闭。
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" && tray::intercept_close(window.app_handle()) {
                    api.prevent_close();
                    return;
                }
            }
            if let tauri::WindowEvent::Destroyed = event {
                let app = window.app_handle();
                let label = window.label().to_string();
                // 先摘本窗口通道，防后续 DataReceived 发到已销毁 webview
                if let Some(channels) = app.try_state::<PortChannels>() {
                    channels.remove_window(&label);
                }
                if let Some(files) = app.try_state::<ssh_local_files::LocalFiles>() {
                    files.release_window(&label);
                }
                if let Some(state) = app.try_state::<AppState>() {
                    let state = state.inner().clone();
                    let owner = format!("window:{label}");
                    tauri::async_runtime::spawn(async move {
                        ss_server::ssh::files::release_owner(&state.ssh, &owner).await;
                    });
                }
                let mgr = app.try_state::<AppState>().map(|s| s.manager.clone());
                let session = app
                    .try_state::<SessionRegistry>()
                    .and_then(|s| s.take(&label));
                if let (Some(mgr), Some(session)) = (mgr, session) {
                    // 本窗口启动的脚本跟着停(防 orphan):同步 set AtomicBool(不需 await),在 spawn 前、
                    // app 还有效时做;spawn 只负责 release_all(异步)。
                    if let Some(st) = app.try_state::<AppState>() {
                        let orphan_aborts: Vec<std::sync::Arc<std::sync::atomic::AtomicBool>> = st
                            .scripts.script_runs
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|(_, r)| matches!(&r.owner, ss_server::ScriptOwner::Window(w) if w == &label))
                            .map(|(_, r)| r.abort.clone())
                            .collect();
                        for f in orphan_aborts {
                            f.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    tauri::async_runtime::spawn(async move {
                        let released = mgr.release_all(session).await;
                        if !released.is_empty() {
                            tracing::info!(
                                "窗口 {:?} 销毁，释放 {} 个持有端口",
                                session,
                                released.len()
                            );
                        }
                    });
                }
            }
        })
        .setup(|app| {
            let state = create_state();
            let mut notices = ss_server::auth::subscribe_notices(&state);
            let desktop = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                use ss_server::auth::Notice;
                use tauri_plugin_notification::NotificationExt;
                use tokio::sync::broadcast::error::RecvError;
                loop {
                    let title = match notices.recv().await {
                        Ok(Notice::ConfirmPassword) => "Agent 请求确认使用密码",
                        Ok(Notice::ProvidePassword) => "Agent 需要你输入密码",
                        Ok(Notice::ApproveSudo) => "Agent 请求授权 sudo 操作",
                        Err(RecvError::Lagged(_)) => continue,
                        Err(RecvError::Closed) => break,
                    };
                    if desktop.notification().builder().title(title)
                        .body("请在 Serial Studio 主窗口核对请求并处理。")
                        .show().is_err()
                    {
                        tracing::warn!("无法发送 Agent 授权通知");
                    }
                }
            });
            let supervisor = Arc::new(ServiceSupervisor::new(state.clone()));
            let settings = ss_server::settings::load();

            // 自绘标题栏(仅 Windows 去系统装饰,前端 TitleBar 自绘窗口按钮/拖拽/右键菜单)。
            // 不用 tauri.<platform>.conf.json 覆盖:平台配置对数组是整体替换(非按索引合并),
            // 会静默丢 title/尺寸/dragDropEnabled——窗口字段保持单一事实源(基础 conf)。
            // macOS 走 titleBarStyle=Overlay 保留原生红绿灯;Linux 保留系统装饰
            // (无装饰 GTK 窗口没有边缘 resize 把手,不可拖边调大小)。
            #[cfg(target_os = "windows")]
            {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.set_decorations(false);
                }
            }
            // macOS 的 Overlay 标题栏层会居中渲染窗口 title(自绘标题栏管不到),
            // 清空窗口标题以隐藏;Dock/菜单栏显示的是应用名,不受影响。
            #[cfg(target_os = "macos")]
            {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.set_title("");
                }
            }

            // 窗口级 state 必须在 spawn_event_emitter 之前 manage：
            // emitter 的 DataReceived 分支用 try_state::<PortChannels>()
            app.manage(SessionRegistry::default());
            app.manage(PortChannels::default());

            // 系统托盘（就绪后"关闭主窗口"变为隐藏驻留，见 tray.rs）。
            // Active 必须先 manage：intercept_close 查它判拦截。
            app.manage(tray::Active::default());
            tray::setup(app.handle());

            // 本地模式数据流：原始事件 → per-(window,port) channel 字节直传（A/B：跳过合批测延迟）
            spawn_event_emitter(app.handle().clone(), state.event_bus.clone(), state.meta_bus.clone(), state.scripts.script_bus.clone(), state.devices.clone(), state.port_groups.clone(), state.ssh.recovery().clone());

            // 启动初始服务（异步，不阻塞 setup）。成功/失败都 emit 给前端，
            // 失败时（端口被占用等）界面出持久横幅，避免“服务没起来用户不知道”。
            let sup = supervisor.clone();
            let app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                match sup.start(&settings).await {
                    Ok(()) => {
                        let _ = app_handle.emit("service-status", serde_json::json!({ "running": true }));
                    }
                    Err(e) => {
                        tracing::error!("服务启动失败: {}", e);
                        let _ = app_handle.emit(
                            "service-status",
                            serde_json::json!({ "running": false, "error": e }),
                        );
                    }
                }
            });

            app.manage(state);
            app.manage(supervisor);
            app.manage(CaptureFiles::default()); // 终端记录会话(GUI 侧独立状态,非应用日志)
            app.manage(ssh_local_files::LocalFiles::default());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            ssh_local_files::ssh_local_pick_upload,
            ssh_local_files::ssh_local_read,
            ssh_local_files::ssh_local_pick_download,
            ssh_local_files::ssh_local_write,
            ssh_local_files::ssh_local_mkdir,
            ssh_local_files::ssh_local_release,
            share::get_share_addresses,
            share::get_local_share_hosts,
            library_get,
            library_patch,
            get_port_groups,
            update_port_groups,
            get_settings,
            save_settings,
            get_access_status,
            save_access_config,
            rotate_access_code,
            revoke_access_sessions,
            verify_remote_access,
            apply_settings,
            open_script_log_dir,
            service_status,
            load_macros,
            save_macros,
            load_device_links,
            save_device_links,
            load_remotes,
            list_devices,
            device_disconnect,
            device_connect,
            save_remotes,
            load_scripts,
            save_scripts,
            get_script_skill,
            list_ports,
            open_port_stream,
            close_port_stream,
            force_close_port,
            set_port_alias,
            ssh_profiles,
            ssh_list,
            ssh_save,
            interactive_answer,
            interactive_credentials,
            credential_requests,
            ssh_login_probe,
            credential_decide,
            resolve_device,
            device_online_binding,
            device_neighbor_lookup,
            device_scan_scope,
            device_neighbor_scan,
            device_neighbor_scan_cancel,
            ssh_connect_once,
            ssh_save_recovered,
            ssh_test,
            ssh_test_draft,
            ssh_files,
            ssh_trust_host,
            ssh_next_instance,
            resize_port,
            write_port,
            run_macro,
            run_script,
            stop_script,
            pause_script,
            resume_script,
            stop_macro,
            save_json_file,
            pick_open_file,
            capture_begin,
            capture_write,
            capture_end,
            show_system_menu,
        ])
        // build+run(闭包) 而非 run(context)：需要处理 RunEvent——Reopen(macOS Dock 点击)
        // 在窗口隐藏(驻留托盘)时把主窗口带回来；其余事件走默认行为。
        .build(tauri::generate_context!())
        .expect("Tauri 应用启动失败")
        .run(|app, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                if let Some(service) = app.try_state::<Arc<ServiceSupervisor>>() {
                    if let Err(error) = tauri::async_runtime::block_on(service.shutdown()) {
                        tracing::error!("{error}");
                    }
                }
            }
            // macOS：Dock 图标点击（applicationShouldHandleReopen）在窗口隐藏(驻留托盘)时
            // 带回主窗口。Reopen 变体仅 macOS 存在，其余平台此闭包无待处理事件。
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen {
                has_visible_windows,
                ..
            } = event
            {
                if !has_visible_windows {
                    tray::show_main_window(app);
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (app, event);
            }
        });
}

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal;
    let ctrl_c = async {
        signal::ctrl_c().await.unwrap();
    };
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .unwrap()
            .recv()
            .await;
    };
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    tokio::signal::ctrl_c().await.unwrap();
}

/// 在 windows_subsystem="windows" 下把 stdout/stderr 接回父进程的 console。
/// 双击启动时无父 console（AttachConsole 失败）→ 返回 false，程序继续无日志输出。
/// 从 cmd/PowerShell 启动 → attach 成功，日志正常显示。
#[cfg(target_os = "windows")]
fn attach_parent_console() -> bool {
    use std::ptr;
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileA, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        AttachConsole, GetStdHandle, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE,
        STD_OUTPUT_HANDLE,
    };

    unsafe {
        let existing = GetStdHandle(STD_OUTPUT_HANDLE);
        if !existing.is_null() && existing != INVALID_HANDLE_VALUE {
            return true;
        }
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return false;
        }
        let name = b"CONOUT$\0";
        let out = CreateFileA(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        );
        if out.is_null() || out == INVALID_HANDLE_VALUE {
            return false;
        }
        SetStdHandle(STD_OUTPUT_HANDLE, out);
        SetStdHandle(STD_ERROR_HANDLE, out);
        true
    }
}
