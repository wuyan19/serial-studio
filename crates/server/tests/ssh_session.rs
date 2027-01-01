//! SSH 后端集成测试：russh 内置 server 起假 SSH 主机（回显 PTY），
//! 验证 SshManager 端到端通路——认证、open/write/read、多实例隔离、close。
//!
//! 不碰真实网络与真实 sshd：server 监听 127.0.0.1:0（随机端口），密码认证。
//! 配置目录经 SERIAL_STUDIO_CONFIG_DIR 隔离（TOFU known_hosts 落盘不污染）。

use std::sync::Arc;
use std::time::Duration;

use russh::server::{self, Auth, Session};
use russh::{Channel, ChannelId};
use ss_core::{PortIo, SerialConfig};
use ss_server::ssh::{self, SshAuthRecord, SshEndpointRecord, SshHostRecord, SshManager};

// ===== 假 SSH 服务器（回显一切数据；PTY/shell 请求成功） =====

#[derive(Clone, Default)]
struct EchoSshServer;

impl server::Server for EchoSshServer {
    type Handler = Self;
    fn new_client(&mut self, _addr: Option<std::net::SocketAddr>) -> Self::Handler {
        self.clone()
    }
}

impl server::Handler for EchoSshServer {
    type Error = russh::Error;

    async fn auth_password(&mut self, _user: &str, password: &str) -> Result<Auth, Self::Error> {
        if password == "correct-password" {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::Reject {
                proceed_with_methods: None,
                partial_success: false,
            })
        }
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<russh::server::Msg>,
        reply: server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.data(channel, data.to_vec())?;
        Ok(())
    }
}

/// 起回显 SSH 服务器，返回 (host, port)。
async fn spawn_echo_ssh_server() -> (String, u16) {
    let (host, port, _abort) = spawn_echo_ssh_server_abortable().await;
    (host, port)
}

/// 可中止版:指纹变更测试需要停掉旧 server 再于同端口起新 key 的 server。
async fn spawn_echo_ssh_server_abortable() -> (String, u16, tokio::task::AbortHandle) {
    spawn_echo_ssh_server_with_config(server_config()).await
}

async fn spawn_echo_ssh_server_with_config(
    config: server::Config,
) -> (String, u16, tokio::task::AbortHandle) {
    let config = Arc::new(config);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            let config = Arc::clone(&config);
            tokio::spawn(async move {
                let _ = server::run_stream(config, socket, EchoSshServer).await;
            });
        }
    });
    (addr.ip().to_string(), addr.port(), task.abort_handle())
}

fn server_config() -> server::Config {
    server::Config {
        inactivity_timeout: None,
        auth_rejection_time: Duration::from_secs(1),
        keys: vec![russh::keys::PrivateKey::random(
            &mut rand::rng(),
            russh::keys::ssh_key::Algorithm::Ed25519,
        )
        .unwrap()],
        ..Default::default()
    }
}

// ===== 测试辅助 =====

fn record(id: &str, host: &str, port: u16) -> SshHostRecord {
    SshHostRecord {
        mac: None,
        sudo: None,
        allow_legacy_mac: false,
        id: id.into(),
        host: host.into(),
        port,
        username: "testuser".into(),
        nickname: None,
        auth: SshAuthRecord::Password {
            password: "correct-password".into(),
        },
        endpoints: vec![SshEndpointRecord {
            name: "shell".into(),
            r#type: "shell".into(),
            alias: None,
        }],
    }
}

/// 未注入模拟发现结果时的找回服务（读本机真实邻居表）。
fn local_recovery() -> ss_server::discovery::Recovery {
    ss_server::discovery::Recovery::local()
}

/// 读 PortIo 直到收集满 want 字节或超时（TimedOut 续轮——与 port_task 读循环同纪律）。
fn read_until(io: &mut Box<dyn PortIo>, want: usize, timeout: Duration) -> Vec<u8> {
    let mut out = Vec::new();
    let deadline = std::time::Instant::now() + timeout;
    let mut buf = [0u8; 256];
    while out.len() < want && std::time::Instant::now() < deadline {
        match io.read(&mut buf) {
            Ok(n) if n > 0 => out.extend_from_slice(&buf[..n]),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => panic!("读失败: {e}"),
        }
    }
    out
}

// ===== 测试 =====
/// 测试辅助:信任指定设备的 host key(新策略:首连不自动 TOFU,须显式确认)。
/// trust_host_key 是同步阻塞(block_on),须在 spawn_blocking 里调。
async fn trust(mgr: &SshManager, host_id: &str) {
    let rec = mgr
        .registry_snapshot()
        .into_iter()
        .find(|r| r.id == host_id)
        .unwrap();
    let fp = tokio::task::spawn_blocking(move || ssh::session::trust_host_key(rec))
        .await
        .unwrap()
        .expect("trust 失败");
    assert!(fp.starts_with("SHA256:"), "指纹形态: {fp}");
}

/// 并行测试共享同一配置目录:set_var 是进程级的,各测试各设各的路径会让
/// trust/open/ssh_save 随机落到别的测试目录(本地多核下 set_var 风暴在开头
/// 瞬间完成而侥幸;CI 2 核测试错峰启动,必现交错→指纹"丢失")。
/// known_hosts/ssh_hosts 按 host:port / 设备 id 键控且测试各用随机端口,
/// 共享目录互不冲突;mcp.rs 单测同范式。
fn ensure_test_config_dir() {
    let dir = std::env::temp_dir().join(format!("ss-ssh-test-{}", std::process::id()));
    std::env::set_var("SERIAL_STUDIO_CONFIG_DIR", &dir);
    std::fs::create_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn sha1_only_server_requires_per_host_compatibility() {
    use ssh::SshOpenError;

    ensure_test_config_dir();
    let mut config = server_config();
    // A non-AEAD cipher makes the handshake negotiate a separate MAC.
    config.preferred.cipher = vec![russh::cipher::AES_128_CTR].into();
    config.preferred.mac = vec![russh::mac::HMAC_SHA1].into();
    let (host, port, server) = spawn_echo_ssh_server_with_config(config).await;
    let mut device = record("legacy-mac", &host, port);

    let error = ssh::session::test_connection(device.clone(), &local_recovery())
        .await
        .unwrap_err();
    assert!(error.message().contains("No common Mac algorithm"));
    assert!(error.message().contains("允许旧版 MAC"));

    device.allow_legacy_mac = true;
    assert!(matches!(
        ssh::session::test_connection(device.clone(), &local_recovery()).await,
        Err(SshOpenError::HostKeyUnknown { .. })
    ));
    let manager = Arc::new(SshManager::empty());
    manager.update_registry(vec![device.clone()]);
    trust(&manager, &device.id).await;
    ssh::session::test_connection(device, &local_recovery()).await.unwrap();
    let echoed = tokio::task::spawn_blocking(move || {
        let mut io = manager
            .open_blocking("legacy-mac", "shell", &SerialConfig::default())
            .unwrap();
        let input = b"legacy-mac\n";
        io.write_all(input).unwrap();
        read_until(&mut io, input.len(), Duration::from_secs(5))
    })
    .await
    .unwrap();
    assert_eq!(echoed, b"legacy-mac\n");
    server.abort();
}

#[tokio::test]
async fn concurrent_first_open_keeps_shell_usable() {
    ensure_test_config_dir();

    let (host, port) = spawn_echo_ssh_server().await;
    let mgr = Arc::new(SshManager::empty());
    mgr.update_registry(vec![record("sshdev1", &host, port)]);
    trust(&mgr, "sshdev1").await;

    let bus = Arc::new(EventBus::new(16));
    let devices = Arc::new(ss_server::device::DeviceClientManager::empty(
        tokio::sync::broadcast::channel(16).0,
        "inst-ssh-open",
    ));
    let manager = SerialManager::new(
        bus,
        Arc::new(ss_server::device::CompositeOpener::new(devices, mgr)),
    );
    let port = "sshdev1::shell";
    let session = ss_core::SessionId::next();
    let (first, duplicate) = tokio::join!(
        manager.acquire(port.into(), SerialConfig::default(), session),
        manager.acquire(port.into(), SerialConfig::default(), session),
    );
    use ss_core::AcquireResult::{Attached, Opened};
    assert!(matches!(
        (first.unwrap(), duplicate.unwrap()),
        (Opened { holders: 1, .. }, Attached { holders: 1, .. })
            | (Attached { holders: 1, .. }, Opened { holders: 1, .. })
    ));
    assert_eq!(
        manager
            .write(port.into(), bytes::Bytes::from_static(b"\r"))
            .await
            .unwrap(),
        1
    );
    assert_eq!(manager.drain_buffer(port, 2_000).await.unwrap(), b"\r");
    manager.release(port, session).await.unwrap();
}

/// 多实例：shell 与 shell@2 两条独立 PTY,各写各读互不串流。
#[tokio::test]
async fn multiple_instances_isolated() {
    ensure_test_config_dir();

    let (host, port) = spawn_echo_ssh_server().await;
    let mgr = Arc::new(SshManager::empty());
    mgr.update_registry(vec![record("sshdev2", &host, port)]);
    trust(&mgr, "sshdev2").await;

    let m = Arc::clone(&mgr);
    let mut io1 = tokio::task::spawn_blocking(move || {
        m.open_blocking("sshdev2", "shell", &SerialConfig::default())
    })
    .await
    .unwrap()
    .expect("首实例 open 失败");

    let m2 = Arc::clone(&mgr);
    let mut io2 = tokio::task::spawn_blocking(move || {
        m2.open_blocking("sshdev2", "shell@2", &SerialConfig::default())
    })
    .await
    .unwrap()
    .expect("第二实例 open 失败");

    // 同 roundtrip:阻塞 IO 全部 spawn_blocking(两个实例各自一任务,可并行)
    let h1 = tokio::task::spawn_blocking(move || {
        io1.write_all(b"from-instance-1\n").unwrap();
        read_until(&mut io1, b"from-instance-1\n".len(), Duration::from_secs(5))
    });
    let h2 = tokio::task::spawn_blocking(move || {
        io2.write_all(b"from-instance-2\n").unwrap();
        read_until(&mut io2, b"from-instance-2\n".len(), Duration::from_secs(5))
    });
    assert_eq!(h1.await.unwrap(), b"from-instance-1\n");
    assert_eq!(h2.await.unwrap(), b"from-instance-2\n");
}

/// 注册表变更终结既有会话(回归:此前 update_registry 只换内存表,旧连接滞留,
/// 新终端静默挂旧 host/凭据直到连接碰巧死亡)。变更后旧 IO 应读到断开错误,
/// 重信任(新 host:port 首连)后重开走第二台服务器。
#[tokio::test]
async fn update_registry_kills_changed_session() {
    ensure_test_config_dir();

    let (host1, port1) = spawn_echo_ssh_server().await;
    let (host2, port2) = spawn_echo_ssh_server().await;
    let mgr = Arc::new(SshManager::empty());
    mgr.update_registry(vec![record("sshdev3", &host1, port1)]);
    trust(&mgr, "sshdev3").await;

    let m = Arc::clone(&mgr);
    let mut io = tokio::task::spawn_blocking(move || {
        m.open_blocking("sshdev3", "shell", &SerialConfig::default())
    })
    .await
    .unwrap()
    .expect("open 失败");

    // 仅保存 MAC 不应关闭当前终端，下面的回显仍走同一个 channel。
    let mut saved = mgr.registry_snapshot();
    saved[0].mac = Some(MAC.into());
    mgr.update_registry(saved);
    assert!(mgr.online_peer("sshdev3", &host1, port1).await.is_some());
    let m = Arc::clone(&mgr);
    let (echoed, drop_err) = tokio::task::spawn_blocking(move || {
        io.write_all(b"ping-old\n").unwrap();
        let echoed = read_until(&mut io, b"ping-old\n".len(), Duration::from_secs(5));
        // 同 id 换 host/port → 会话应终结;旧 IO 此后读到断开错误(非 TimedOut)
        m.update_registry(vec![record("sshdev3", &host2, port2)]);
        let mut drop_err = String::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut buf = [0u8; 64];
        while drop_err.is_empty() && std::time::Instant::now() < deadline {
            match io.read(&mut buf) {
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) => drop_err = e.to_string(),
                Ok(_) => {} // 先排空残余回显
            }
        }
        (echoed, drop_err)
    })
    .await
    .unwrap();
    assert_eq!(echoed, b"ping-old\n", "变更前回显正常");
    assert!(
        !drop_err.is_empty(),
        "变更注册表后旧会话应断开(5s 内无断开错误)"
    );

    // 新记录生效:重开走第二台服务器(不同 host key,须重新信任)
    trust(&mgr, "sshdev3").await;
    let m = Arc::clone(&mgr);
    let mut io2 = tokio::task::spawn_blocking(move || {
        m.open_blocking("sshdev3", "shell", &SerialConfig::default())
    })
    .await
    .unwrap()
    .expect("变更后重开失败");
    let echoed2 = tokio::task::spawn_blocking(move || {
        io2.write_all(b"ping-new\n").unwrap();
        read_until(&mut io2, b"ping-new\n".len(), Duration::from_secs(5))
    })
    .await
    .unwrap();
    assert_eq!(echoed2, b"ping-new\n", "重开应连上新记录的服务器");
}

/// 密码错误：open 回执带认证失败信息（不 panic,错误进 SerialError::OpenFailed）。
#[tokio::test]
async fn wrong_password_reports_auth_failure() {
    ensure_test_config_dir();

    let (host, port) = spawn_echo_ssh_server().await;
    let mut rec = record("sshdev3", &host, port);
    rec.auth = SshAuthRecord::Password {
        password: "wrong".into(),
    };
    let mgr = Arc::new(SshManager::empty());
    mgr.update_registry(vec![rec]);
    trust(&mgr, "sshdev3").await;

    let m = Arc::clone(&mgr);
    let result = tokio::task::spawn_blocking(move || {
        m.open_blocking("sshdev3", "shell", &SerialConfig::default())
    })
    .await
    .unwrap();
    match result {
        Err(ss_core::SerialError::OpenFailed {
            message, detail, ..
        }) => {
            assert!(
                message.contains("认证失败"),
                "错误信息应含认证失败: {message}"
            );
            let cls = detail.as_deref().and_then(ssh::SshOpenError::from_detail);
            assert_eq!(
                cls,
                Some(ssh::SshOpenError::AuthFailed {
                    method: "密码".into()
                }),
                "detail 应分类为 AuthFailed(重输闭环触发器)"
            );
        }
        Err(other) => panic!("应报 OpenFailed 认证失败,得到: {other:?}"),
        Ok(_) => panic!("错误密码不应 open 成功"),
    }
}

/// resize 走通(回显服务器忽略 window_change;不崩即算过)。
#[tokio::test]
async fn resize_is_idempotent_noop() {
    ensure_test_config_dir();

    let (host, port) = spawn_echo_ssh_server().await;
    let mgr = Arc::new(SshManager::empty());
    mgr.update_registry(vec![record("sshdev4", &host, port)]);
    trust(&mgr, "sshdev4").await;

    let m = Arc::clone(&mgr);
    let mut io = tokio::task::spawn_blocking(move || {
        m.open_blocking("sshdev4", "shell", &SerialConfig::default())
    })
    .await
    .unwrap()
    .expect("open 失败");

    let (got, got2) = tokio::task::spawn_blocking(move || {
        io.write_all(b"before-resize\n").unwrap();
        let a = read_until(&mut io, b"before-resize\n".len(), Duration::from_secs(5));
        mgr.resize_blocking("sshdev4", "shell", 120, 40);
        mgr.resize_blocking("sshdev4", "shell@9", 80, 24); // 不存在实例:静默
        std::thread::sleep(Duration::from_millis(150));
        io.write_all(b"after-resize\n").unwrap();
        let b = read_until(&mut io, b"after-resize\n".len(), Duration::from_secs(5));
        (a, b)
    })
    .await
    .unwrap();
    assert_eq!(got, b"before-resize\n");
    assert_eq!(got2, b"after-resize\n");
}

// 实例分配纯函数的回归(不经网络)在 ssh::mod tests;此处补一条全键口径:
#[test]
fn next_instance_full_key_semantics() {
    let occ = vec!["sshdev::shell".to_string(), "sshdev::shell@3".to_string()];
    assert_eq!(ssh::next_instance_key("sshdev", "shell", &occ), "shell@2");
}

// ===== WS 层 CRUD 集成（handler 胶水：ssh_save/ssh_list/ssh_next_instance） =====

use futures_util::{SinkExt, StreamExt};
use ss_core::{EventBus, SerialManager};
use ss_server::{create_router, AppState};
use tokio_tungstenite::tungstenite::Message;

/// 起 server(空设备表 + 真 SshManager,无 opener 需要——SSH 动作不触 open)。
/// 返回 (ws_url, ssh 管理器)——测试驱动注册表/别名。
async fn boot_ws() -> (String, Arc<SshManager>) {
    ensure_test_config_dir();
    let event_bus = Arc::new(EventBus::new(64));
    let manager = Arc::new(SerialManager::new(
        event_bus.clone(),
        Arc::new(ss_core::RealPortOpener), // 占位:SSH 动作不经 manager open
    ));
    let (meta_tx, _) = tokio::sync::broadcast::channel(16);
    let (script_tx, _) = tokio::sync::broadcast::channel(16);
    let devices = Arc::new(ss_server::device::DeviceClientManager::empty(
        meta_tx.clone(),
        "inst-ssh-ws",
    ));
    devices.bind(Arc::downgrade(&devices));
    let ssh = Arc::new(SshManager::from_registry());
    let state = AppState {
        connections: Default::default(),
        runtime: device_runtime::DeviceRuntime {
            storage: None,
            manager,
            event_bus,
            meta_bus: Arc::new(meta_tx.clone()),
            devices: devices.clone(),
            ssh: Arc::clone(&ssh),
            addresses: Arc::new(ss_server::address::AddressResolver::new(
                Arc::clone(&devices),
                Arc::new(ss_server::ssh::SshManager::empty()),
                meta_tx,
                "inst-ssh-ws".into(),
            )),
            instance_id: "inst-ssh-ws".into(),
        },
        access: Default::default(),
        port_groups: Arc::new(ss_server::port_groups::PortGroupsStore::memory(
            "test-server",
        )),
        mcp_extensions: Vec::new(),
        mcp: ss_server::studio_mcp(),
        scripts: ss_server::ScriptHost { script_bus: Arc::new(script_tx), ..ss_server::ScriptHost::new(false,4,|_,_|None) },
        kickers: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
    };
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("ws://{}/ws", addr), ssh)
}

#[tokio::test]
async fn ws_ssh_save_list_next_roundtrip() {
    let (url, _ssh) = boot_ws().await;
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

    // save:全量写两台(密钥+Agent,camelCase 线格式) → 应回 ssh_hosts
    let save = r#"{"action":"ssh_save","hosts":[
        {"id":"h1","host":"192.0.2.10","port":22,"username":"root","auth":{"type":"key","keyPath":"~/.ssh/id_ed25519"},"endpoints":[{"name":"shell","type":"shell"}]},
        {"id":"h2","host":"192.0.2.11","port":2222,"username":"pi","nickname":"车间网关","auth":{"type":"agent"},"endpoints":[{"name":"shell","type":"shell","alias":"控制台"}]}]}"#;
    ws.send(Message::Text(save.into())).await.unwrap();
    let echo = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(Ok(Message::Text(t))) = ws.next().await {
                if t.contains("\"ssh_hosts\"") {
                    return t;
                }
            }
        }
    })
    .await
    .unwrap();
    assert!(
        echo.contains("车间网关") && echo.contains("控制台"),
        "回推注册表含昵称与端点别名: {echo}"
    );
    assert!(echo.contains("keyPath"), "线格式 camelCase: {echo}");

    // list:另一连接拉取 → 同表
    let (mut ws2, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws2.send(Message::Text(r#"{"action":"ssh_list"}"#.into()))
        .await
        .unwrap();
    let listed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(Ok(Message::Text(t))) = ws2.next().await {
                if t.contains("\"ssh_hosts\"") {
                    return t;
                }
            }
        }
    })
    .await
    .unwrap();
    assert!(listed.contains("192.0.2.11"));

    // next_instance:无占用 → shell
    ws2.send(Message::Text(
        r#"{"action":"ssh_next_instance","host_id":"h1","base":"shell"}"#.into(),
    ))
    .await
    .unwrap();
    let inst = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(Ok(Message::Text(t))) = ws2.next().await {
                if t.contains("\"ssh_instance\"") {
                    return t;
                }
            }
        }
    })
    .await
    .unwrap();
    assert!(
        inst.contains(r#""name":"shell""#),
        "首个实例名 = shell: {inst}"
    );

    // save 后端点兜底:缺 endpoints 的条目保存 → 回推补默认 shell
    ws2.send(Message::Text(r#"{"action":"ssh_save","hosts":[{"id":"h3","host":"192.0.2.12","port":22,"username":"a","auth":{"type":"agent"}}]}"#.into())).await.unwrap();
    let fixed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(Ok(Message::Text(t))) = ws2.next().await {
                if t.contains("\"ssh_hosts\"") && t.contains("h3") {
                    return t;
                }
            }
        }
    })
    .await
    .unwrap();
    assert!(
        fixed.contains("\"name\":\"shell\""),
        "端点缺失走默认兜底: {fixed}"
    );
}

/// Bug 回归 1:新建终端后实例行(shell@2)必须出现在 list(此前只有 tab 没有
/// 侧栏行——list 合并未把 manager 快照中的 SSH 实例合入)。
/// 用 FakeOpener 直开(绕过真实 russh,验证的是 list 合并逻辑而非连接)。
#[tokio::test]
async fn instance_rows_visible_in_list() {
    use ss_core::{PortIo, PortOpener};

    struct FakePort;
    impl std::io::Read for FakePort {
        fn read(&mut self, _b: &mut [u8]) -> std::io::Result<usize> {
            // 真实串口语义:阻塞到超时才返回(瞬间返回的桩与 core 读循环的组合未经测试验证)
            std::thread::sleep(Duration::from_millis(50));
            Err(std::io::Error::from(std::io::ErrorKind::TimedOut))
        }
    }
    impl std::io::Write for FakePort {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl PortIo for FakePort {
        fn try_clone(&self) -> std::io::Result<Box<dyn PortIo>> {
            Ok(Box::new(FakePort))
        }
    }
    struct FakeOpen;
    impl PortOpener for FakeOpen {
        fn open(
            &self,
            _p: &str,
            _c: &SerialConfig,
        ) -> Result<Box<dyn PortIo>, ss_core::SerialError> {
            Ok(Box::new(FakePort))
        }
    }

    let event_bus = Arc::new(EventBus::new(64));
    let manager = Arc::new(SerialManager::new(event_bus.clone(), Arc::new(FakeOpen)));
    let (meta_tx, _) = tokio::sync::broadcast::channel(16);
    let devices = Arc::new(ss_server::device::DeviceClientManager::empty(
        meta_tx.clone(),
        "inst-ssh-list",
    ));
    let ssh = Arc::new(SshManager::empty());
    ssh.update_registry(vec![record("hlist", "192.0.2.50", 22)]);
    let state = AppState {
        connections: Default::default(),
        runtime: device_runtime::DeviceRuntime {
            storage: None,
            manager: manager.clone(),
            event_bus,
            meta_bus: Arc::new(meta_tx.clone()),
            devices: devices.clone(),
            ssh: Arc::clone(&ssh),
            addresses: Arc::new(ss_server::address::AddressResolver::new(
                devices.clone(),
                Arc::clone(&ssh) as Arc<SshManager>,
                meta_tx,
                "inst-ssh-list".into(),
            )),
            instance_id: "inst-ssh-list".into(),
        },
        access: Default::default(),
        port_groups: Arc::new(ss_server::port_groups::PortGroupsStore::memory(
            "test-server",
        )),
        mcp_extensions: Vec::new(),
        mcp: ss_server::studio_mcp(),
        scripts: ss_server::ScriptHost { script_bus: Arc::new(tokio::sync::broadcast::channel(16).0), ..ss_server::ScriptHost::new(false,4,|_,_|None) },
        kickers: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
    };
    // open 两个实例(shell + shell@2)——占有权进 manager 快照。session 留到结尾
    // release:port_task 读线程是 spawn_blocking 死循环,不 release 则 runtime drop
    // 等不到读线程退出,测试进程挂死(ws_session 同款 FakePort 皆以 close 收尾,故不挂)。
    let sess1 = ss_core::SessionId::next();
    let sess2 = ss_core::SessionId::next();
    let s1 = manager
        .acquire("hlist::shell".into(), SerialConfig::default(), sess1)
        .await;
    assert!(s1.is_ok(), "{s1:?}");
    let s2 = manager
        .acquire("hlist::shell@2".into(), SerialConfig::default(), sess2)
        .await;
    assert!(s2.is_ok(), "{s2:?}");

    // list 合并:端点行 + 两个实例行都在

    let views = ss_server::list_ports_with_meta(&state).await;

    let names: Vec<&str> = views.iter().map(|v| v.info.name.as_str()).collect();
    assert!(names.contains(&"hlist::shell"), "端点行存在: {names:?}");
    assert!(
        names.contains(&"hlist::shell@2"),
        "实例行存在(bug1): {names:?}"
    );
    let inst = views
        .iter()
        .find(|v| v.info.name == "hlist::shell@2")
        .unwrap();
    assert!(
        inst.info.opened && inst.info.holders >= 1,
        "实例行是真实态: {:?}",
        inst.info
    );
    // 基端点行 holders 回填(用户 bug:首开 shell 行不显数字)
    let base = views
        .iter()
        .find(|v| v.info.name == "hlist::shell")
        .unwrap();
    assert_eq!(base.info.holders, 1, "基端点行应回填本地 holders");
    assert!(base.info.opened, "基端点行 opened 由快照覆盖");

    // 实例别名生命周期:开着的实例别名随 list 注入;release + 下次 list 后回收
    // (retain 语义回归——两个方向的坏法都要能被抓住:开着被误清/关了不清)。
    assert!(ssh
        .set_ssh_alias("hlist", "shell@2", Some("临时别名".into()))
        .is_ok());
    let views2 = ss_server::list_ports_with_meta(&state).await;
    assert_eq!(
        views2
            .iter()
            .find(|v| v.info.name == "hlist::shell@2")
            .unwrap()
            .alias
            .as_deref(),
        Some("临时别名"),
        "开着时实例别名随 list 注入"
    );

    // 收尾:释放两端点,读线程退出,runtime 才能关闭
    let _ = manager.release("hlist::shell", sess1).await;
    let _ = manager.release("hlist::shell@2", sess2).await;
    let views3 = ss_server::list_ports_with_meta(&state).await;
    assert!(
        !views3.iter().any(|v| v.info.name == "hlist::shell@2"),
        "关闭后实例行随快照消失"
    );
    assert_eq!(
        ssh.instance_alias_of("hlist::shell@2"),
        None,
        "关闭后实例别名被惰性回收"
    );
}

/// Bug 回归 2:脚本寻址「设备昵称::shell」必须解析到 SSH 设备 id(此前 SSH 昵称
/// 不在首段甄别来源,透传后报"未打开")。直测 resolver。
/// tokio::test:resolver 惰性 watcher 在无 runtime 的同步测试里 tokio::spawn 会 panic。
#[tokio::test]
async fn ssh_nickname_resolves_in_addressing() {
    let (tx, _) = tokio::sync::broadcast::channel(4);
    let devices = Arc::new(ss_server::device::DeviceClientManager::empty(
        tx.clone(),
        "self",
    ));
    let ssh = Arc::new(SshManager::empty());
    ssh.update_registry(vec![SshHostRecord {
        mac: None,
        sudo: None,
        allow_legacy_mac: false,
        id: "uuid-ssh-1".into(),
        host: "192.0.2.60".into(),
        port: 22,
        username: "root".into(),
        nickname: Some("switch-dev".into()),
        auth: SshAuthRecord::Agent,
        endpoints: vec![SshEndpointRecord {
            name: "shell".into(),
            r#type: "shell".into(),
            alias: None,
        }],
    }]);
    let r = ss_server::address::AddressResolver::new(
        devices,
        Arc::clone(&ssh),
        tx.clone(),
        "self".into(),
    );
    let resolved = r.resolve_for_test("switch-dev::shell");
    assert_eq!(
        resolved, "uuid-ssh-1::shell",
        "SSH 设备昵称应解析为 id(bug2)"
    );

    // 端点别名(裸名寻址):「控制台」→ uuid-ssh-1::shell
    ssh.set_ssh_alias("uuid-ssh-1", "shell", Some("控制台".into()))
        .unwrap();
    let r2 = ss_server::address::AddressResolver::new(
        Arc::new(ss_server::device::DeviceClientManager::empty(
            tx.clone(),
            "self",
        )),
        Arc::clone(&ssh),
        tokio::sync::broadcast::channel(4).0,
        "self".into(),
    );
    let resolved2 = r2.resolve_for_test("控制台");
    assert_eq!(resolved2, "uuid-ssh-1::shell", "SSH 端点别名应解析(bug2)");

    // 实例别名(内存表):set_alias 到 shell@2 后解析
    ssh.set_ssh_alias("uuid-ssh-1", "shell@2", Some("tmp".into()))
        .unwrap();
    let r3 = ss_server::address::AddressResolver::new(
        Arc::new(ss_server::device::DeviceClientManager::empty(
            tokio::sync::broadcast::channel(4).0,
            "self",
        )),
        ssh,
        tokio::sync::broadcast::channel(4).0,
        "self".into(),
    );
    assert_eq!(
        r3.resolve_for_test("tmp"),
        "uuid-ssh-1::shell@2",
        "实例别名应解析"
    );
}

/// 指纹生命周期(bug 回归+新策略):首连拒绝(HostKeyUnknown,带指纹) → 信任后可开
/// → 服务器换 key 后再开拒绝(HostKeyChanged,带新旧指纹)。
/// 同端口换 key:先 abort 旧 server 任务,再用新 key 在同端口起新 server。
#[tokio::test]
async fn host_key_lifecycle_unknown_then_changed() {
    ensure_test_config_dir();

    // 起第一台(随机端口,key1,可中止——第三步同端口换 key 需要)
    let (host, port, server1) = spawn_echo_ssh_server_abortable().await;
    let mgr = Arc::new(SshManager::empty());
    mgr.update_registry(vec![record("hk", &host, port)]);

    // 1) 首连:拒绝 + 分类 HostKeyUnknown(带指纹与算法)
    let m1 = Arc::clone(&mgr);
    let r1 = tokio::task::spawn_blocking(move || {
        m1.open_blocking("hk", "shell", &SerialConfig::default())
    })
    .await
    .unwrap();
    match &r1 {
        Err(ss_core::SerialError::OpenFailed { detail, .. }) => {
            let cls = detail
                .as_deref()
                .and_then(ssh::SshOpenError::from_detail)
                .unwrap();
            match cls {
                ssh::SshOpenError::HostKeyUnknown {
                    fingerprint,
                    key_type,
                } => {
                    assert!(fingerprint.starts_with("SHA256:"), "{fingerprint}");
                    assert!(!key_type.is_empty());
                }
                other => panic!("应分类 HostKeyUnknown,得到 {other:?}"),
            }
        }
        _ => panic!("首连应被拒(确认制)"),
    }

    // 2) 信任后:可开可读写
    trust(&mgr, "hk").await;
    let m2 = Arc::clone(&mgr);
    let mut io = tokio::task::spawn_blocking(move || {
        m2.open_blocking("hk", "shell", &SerialConfig::default())
    })
    .await
    .unwrap()
    .expect("信任后应可开");
    // PortIo 阻塞接口须 spawn_blocking(直接调会冻结 current_thread runtime,写回执永不到达)
    let echoed = tokio::task::spawn_blocking(move || {
        io.write_all(b"hi\n").unwrap();
        read_until(&mut io, 3, Duration::from_secs(5))
    })
    .await
    .unwrap();
    assert_eq!(echoed, b"hi\n");

    // 3) 同端口换 key(新 server):先停旧 server 释放端口,再起新 key 的 server。
    //    旧 manager 的会话池仍持活连接(abort 只停 accept)——换新 manager 实例驱动
    //    新建连:known_hosts 落盘共享,新连即对上新 key → HostKeyChanged。
    server1.abort();
    tokio::time::sleep(Duration::from_millis(300)).await; // 端口释放窗口
    let server2 = tokio::net::TcpListener::bind(format!("{host}:{port}"))
        .await
        .unwrap();
    let cfg2 = Arc::new(server_config());
    let t2 = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = server2.accept().await else {
                break;
            };
            let cfg = Arc::clone(&cfg2);
            tokio::spawn(async move {
                let _ = server::run_stream(cfg, socket, EchoSshServer).await;
            });
        }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let m3 = Arc::new(SshManager::empty());
    m3.update_registry(vec![record("hk", &host, port)]);
    let r3 = tokio::task::spawn_blocking(move || {
        m3.open_blocking("hk", "shell", &SerialConfig::default())
    })
    .await
    .unwrap();
    match &r3 {
        Err(ss_core::SerialError::OpenFailed { detail, .. }) => {
            let cls = detail
                .as_deref()
                .and_then(ssh::SshOpenError::from_detail)
                .unwrap();
            match cls {
                ssh::SshOpenError::HostKeyChanged {
                    known, received, ..
                } => {
                    assert!(known.starts_with("SHA256:") && received.starts_with("SHA256:"));
                    assert_ne!(known, received, "新旧指纹应不同");
                }
                other => panic!("应分类 HostKeyChanged,得到 {other:?}"),
            }
        }
        _ => panic!("指纹变更应被拒"),
    }
    t2.abort();
}

/// 线格式契约:SshOpenError 的 serde 形态(camelCase/蛇形 tag)与 detail 往返。
#[test]
fn ssh_open_error_wire_shape() {
    let e = ssh::SshOpenError::HostKeyUnknown {
        fingerprint: "SHA256:abc".into(),
        key_type: "ED25519".into(),
    };
    let json = e.to_detail();
    assert!(json.contains(r#""kind":"host_key_unknown""#), "{json}");
    assert!(json.contains(r#""keyType":"ED25519""#), "{json}");
    assert_eq!(ssh::SshOpenError::from_detail(&json), Some(e));
    // 兼容:detail 缺失的 OpenFailed(外 tag 枚举形)仍可反序列化,detail=None
    let legacy = r#"{"OpenFailed":{"port":"COM5","message":"x"}}"#;
    let e: ss_core::SerialError = serde_json::from_str(legacy).unwrap();
    assert!(matches!(
        e,
        ss_core::SerialError::OpenFailed { detail: None, .. }
    ));
}

#[tokio::test]
async fn ws_ssh_test_preserves_confirmation_errors_without_opening_channels() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone)]
    struct ProbeServer(Arc<AtomicUsize>);
    impl server::Handler for ProbeServer {
        type Error = russh::Error;
        async fn auth_password(
            &mut self,
            _user: &str,
            password: &str,
        ) -> Result<Auth, Self::Error> {
            if password == "correct-password" {
                Ok(Auth::Accept)
            } else {
                Ok(Auth::Reject {
                    proceed_with_methods: None,
                    partial_success: false,
                })
            }
        }
        async fn channel_open_session(
            &mut self,
            _channel: Channel<russh::server::Msg>,
            reply: server::ChannelOpenHandle,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            self.0.fetch_add(1, Ordering::SeqCst);
            reply.accept().await;
            Ok(())
        }
    }

    type Ws = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn test_reply(ws: &mut Ws) -> serde_json::Value {
        ws.send(Message::Text(
            r#"{"action":"ssh_test","host_id":"probe"}"#.into(),
        ))
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(Ok(Message::Text(raw))) = ws.next().await {
                let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
                if value["type"] == "ssh_test_result" {
                    return value;
                }
            }
            panic!("connection closed before SSH test reply");
        })
        .await
        .unwrap()
    }

    ensure_test_config_dir();
    let channels = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_channels = Arc::clone(&channels);
    let config = Arc::new(server_config());
    let ssh_server = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            let config = Arc::clone(&config);
            let handler = ProbeServer(Arc::clone(&server_channels));
            tokio::spawn(async move {
                let _ = server::run_stream(config, socket, handler).await;
            });
        }
    });
    let (url, manager) = boot_ws().await;
    manager.update_registry(vec![record("probe", "127.0.0.1", port)]);
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let unknown = test_reply(&mut ws).await;
    assert_eq!(unknown["ok"], false);
    assert_eq!(unknown["ssh"]["kind"], "host_key_unknown");
    assert!(unknown["ssh"]["fingerprint"]
        .as_str()
        .unwrap()
        .starts_with("SHA256:"));
    assert!(!unknown["ssh"]["keyType"].as_str().unwrap().is_empty());
    assert!(!unknown["message"].as_str().unwrap().is_empty());

    trust(&manager, "probe").await;
    let passed = test_reply(&mut ws).await;
    assert_eq!(passed["ok"], true);
    assert_eq!(passed["message"], "");
    assert!(passed.get("ssh").is_none());

    let mut wrong = record("probe", "127.0.0.1", port);
    wrong.auth = SshAuthRecord::Password {
        password: "wrong-password".into(),
    };
    manager.update_registry(vec![wrong]);
    let rejected = test_reply(&mut ws).await;
    assert_eq!(rejected["ok"], false);
    assert_eq!(rejected["ssh"]["kind"], "auth_failed");
    assert_eq!(channels.load(Ordering::SeqCst), 0);
    ws.close(None).await.unwrap();
    ssh_server.abort();
}

#[tokio::test]
async fn ws_resolves_registered_ssh_hosts_only() {
    ensure_test_config_dir();
    let (url, manager) = boot_ws().await;
    manager.update_registry(vec![record("probe", "localhost", 22)]);
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    for id in ["probe", "localhost"] {
        let request = serde_json::json!({
            "action": "ssh_resolve", "host_id": id, "request_id": id
        });
        ws.send(Message::Text(request.to_string())).await.unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(Ok(Message::Text(raw))) = ws.next().await {
                let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
                if value["type"] == "ssh_resolved" {
                    return value;
                }
            }
            panic!("missing resolution reply");
        })
        .await
        .unwrap();
        assert_eq!(reply["request_id"], id);
        let ips = reply["ips"].as_array().unwrap();
        assert_eq!(ips.is_empty(), id != "probe");
        assert!(ips.iter().all(|ip| ip == "127.0.0.1" || ip == "::1"));
    }
    ws.close(None).await.unwrap();
}

// ===== 地址找回（绑定 MAC 的 SSH 连接）=====
//
// 用模拟发现结果驱动：配置地址 127.0.0.2 上没有任何服务（回环段内未被监听的地址，
// 连接即被拒绝），绑定 MAC 的"新地址"指向测试自己起的回显服务器或监听桩。
// 不碰真实邻居表，也不向局域网发任何包。

#[path = "common/discovery.rs"]
mod discovery;
use discovery::{candidate, discovered, recovery, Discovered, MAC};
use ss_core::SerialError;
use ss_server::discovery::Kind;
use std::net::Ipv4Addr;
use std::sync::atomic::Ordering;
use tokio::net::TcpListener;

const MOVED: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);

fn bound(id: &str, port: u16) -> SshHostRecord {
    let mut device = record(id, &MOVED.to_string(), port);
    device.mac = Some(MAC.into());
    device
}

fn manager(discovered: &Arc<Discovered>) -> Arc<SshManager> {
    Arc::new(SshManager::empty().with_recovery(recovery(discovered)))
}

/// 一把与任何测试服务器都无关的指纹（"换址前"登记的信任记录）。
fn spare_fingerprint() -> String {
    use russh::keys::ssh_key::HashAlg;
    russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::ssh_key::Algorithm::Ed25519)
        .unwrap()
        .public_key()
        .fingerprint(HashAlg::Sha256)
        .to_string()
}

/// 打开一个实例；失败时解码出结构化错误。
async fn open(mgr: &Arc<SshManager>, host_id: &str) -> Result<Box<dyn PortIo>, ssh::SshOpenError> {
    let (mgr, id) = (Arc::clone(mgr), host_id.to_owned());
    tokio::task::spawn_blocking(move || mgr.open_blocking(&id, "shell", &SerialConfig::default()))
        .await
        .unwrap()
        .map_err(|e| match e {
            SerialError::OpenFailed { detail, .. } => detail
                .as_deref()
                .and_then(ssh::SshOpenError::from_detail)
                .unwrap_or_else(|| ssh::SshOpenError::into_freeform("未分类的打开失败".to_owned())),
            other => ssh::SshOpenError::into_freeform(format!("{other:?}")),
        })
}

/// 打开实例并做一次回显往返。PortIo 是阻塞接口,读写都必须在 spawn_blocking 里
/// (直接调会冻结 current_thread 测试运行时,写回执永不到达)。
async fn roundtrip(mgr: &Arc<SshManager>, host_id: &str, line: &'static [u8]) {
    let (mgr, id) = (Arc::clone(mgr), host_id.to_owned());
    tokio::task::spawn_blocking(move || {
        let mut io = mgr
            .open_blocking(&id, "shell", &SerialConfig::default())
            .expect("应连上");
        io.write_all(line).unwrap();
        assert_eq!(read_until(&mut io, line.len(), Duration::from_secs(5)), line);
    })
    .await
    .unwrap();
}

/// 绊线：候选地址上的监听桩。若有人向该地址拨号，这里能 accept 到连接。
async fn tripwire(address: Ipv4Addr, port: u16) -> TcpListener {
    TcpListener::bind((address, port)).await.unwrap()
}

/// 断言绊线在一段足够回环拨号到达的时间内没有收到连接。
async fn assert_silent(listener: &TcpListener, what: &str) {
    if let Ok(Ok((stream, _))) = tokio::time::timeout(Duration::from_millis(500), listener.accept()).await {
        panic!("{what}：不应拨号，却收到来自 {} 的连接", stream.peer_addr().unwrap());
    }
}

/// DHCP 换址后的主路径：配置地址拨号失败 → 唯一新候选自动试一次。候选只替换拨号
/// IP——主机密钥仍按**原** host:port 的信任记录核验；配置不被改写，候选地址名下也
/// 不会多出信任记录。
#[tokio::test]
async fn bound_mac_recovers_unique_candidate_via_original_trust_record() {
    ensure_test_config_dir();
    let (host, port, server) = spawn_echo_ssh_server_abortable().await;
    let fp = ssh::session::probe_key(&record("probe", &host, port)).await.unwrap();
    // 信任记录登记在"换址前"的配置地址名下；候选地址 127.0.0.1 名下没有记录
    ssh::store::remember_fingerprint(&MOVED.to_string(), port, &fp).unwrap();
    let found = discovered(&[candidate(1)]);
    let mgr = manager(&found);
    mgr.update_registry(vec![bound("moved", port)]);
    let mut notices = mgr.recovery().subscribe();

    assert!(mgr.online_peer("moved", "127.0.0.2", port).await.is_none());
    roundtrip(&mgr, "moved", b"recovered\n").await;
    let peer = mgr.online_peer("moved", "127.0.0.2", port).await.unwrap();
    assert_eq!(peer.remote().ip(), Ipv4Addr::LOCALHOST);
    assert!(mgr.online_peer("moved", "different", port).await.is_none());

    let notice = notices.try_recv().unwrap();
    assert_eq!(notice.kind, Kind::Ssh);
    assert_eq!(notice.used, Some(Ipv4Addr::new(127, 0, 0, 1)));
    assert!(notice.candidates.is_empty());
    assert_eq!((notice.id.as_str(), notice.host.as_str()), ("moved", "127.0.0.2"));
    // 失败摘要指向原目标（具体错误文本因系统而异，不逐字比对）
    assert!(notice.reason.starts_with(&format!("连接 127.0.0.2:{port}")), "{}", notice.reason);
    assert!(found.lookups.load(Ordering::SeqCst) >= 1);
    assert_eq!(mgr.registry_snapshot()[0].host, "127.0.0.2", "配置的 host 不被覆盖");
    assert!(ssh::store::known_fingerprint(&host, port).is_none(), "不为候选地址复制指纹");
    assert_eq!(
        ssh::store::known_fingerprint(&MOVED.to_string(), port).as_deref(),
        Some(fp.as_str()),
        "原目标的信任记录保持不变"
    );
    server.abort();
}

/// 多个候选：不轮流试连。保留原错误，把候选交给用户选择，两个候选都不拨号。
#[tokio::test]
async fn several_candidates_are_offered_but_never_dialed() {
    ensure_test_config_dir();
    let first = TcpListener::bind((Ipv4Addr::new(127, 0, 0, 3), 0)).await.unwrap();
    let port = first.local_addr().unwrap().port();
    let second = tripwire(Ipv4Addr::new(127, 0, 0, 4), port).await;
    ssh::store::remember_fingerprint(&MOVED.to_string(), port, &spare_fingerprint()).unwrap();
    let mgr = manager(&discovered(&[candidate(3), candidate(4)]));
    mgr.update_registry(vec![bound("moved", port)]);
    let mut notices = mgr.recovery().subscribe();

    let error = open(&mgr, "moved").await.err().expect("不应自动选择");
    match &error {
        ssh::SshOpenError::Other { message } => assert!(message.contains("127.0.0.2"), "保留原错误: {message}"),
        other => panic!("应保留原目标的拨号错误，得到 {other:?}"),
    }
    let notice = notices.try_recv().unwrap();
    assert_eq!(notice.candidates, vec![candidate(3), candidate(4)]);
    assert!(notice.used.is_none() && notice.host == "127.0.0.2");
    assert_silent(&first, "多候选").await;
    assert_silent(&second, "多候选").await;
}

/// 原目标还没有信任记录时无法验证身份：唯一候选也不自动尝试，只提示。
#[tokio::test]
async fn candidate_is_not_dialed_without_trust_record_for_original_target() {
    ensure_test_config_dir();
    let guard = TcpListener::bind((Ipv4Addr::new(127, 0, 0, 3), 0)).await.unwrap();
    let port = guard.local_addr().unwrap().port();
    let mgr = manager(&discovered(&[candidate(3)]));
    mgr.update_registry(vec![bound("untrusted", port)]);
    let mut notices = mgr.recovery().subscribe();

    let error = open(&mgr, "untrusted").await.err().expect("无法验证身份时不得连接");
    assert!(matches!(error, ssh::SshOpenError::Other { .. }), "未曾连上任何主机: {error:?}");
    let notice = notices.try_recv().unwrap();
    assert_eq!(notice.candidates, vec![candidate(3)]);
    assert_silent(&guard, "原目标无信任记录").await;
    assert!(ssh::store::known_fingerprint(&MOVED.to_string(), port).is_none());
}

/// 候选地址上的主机密钥与原目标的信任记录不符：停止。不按 HostKeyChanged 上报——
/// 那会让前端弹出"仍要信任"，把陌生主机的指纹写到原主机名下。
#[tokio::test]
async fn candidate_with_different_host_key_stops_without_trust_prompt() {
    ensure_test_config_dir();
    let (host, port, server) = spawn_echo_ssh_server_abortable().await;
    let trusted = spare_fingerprint();
    ssh::store::remember_fingerprint(&MOVED.to_string(), port, &trusted).unwrap();
    let mgr = manager(&discovered(&[candidate(1)]));
    mgr.update_registry(vec![bound("moved", port)]);
    let mut notices = mgr.recovery().subscribe();

    let error = open(&mgr, "moved").await.err().expect("密钥不符必须停止");
    match &error {
        ssh::SshOpenError::Other { message } => assert!(message.contains("主机密钥核验未通过"), "{message}"),
        other => panic!("不得以指纹确认类错误上报: {other:?}"),
    }
    assert!(notices.try_recv().is_err(), "不提示用户信任找回地址");
    assert_eq!(ssh::store::known_fingerprint(&MOVED.to_string(), port).as_deref(), Some(trusted.as_str()));
    assert!(ssh::store::known_fingerprint(&host, port).is_none());
    server.abort();
}

/// 候选身份核实后认证失败：与原流程一致地上报 AuthFailed（前端走重输密码闭环），
/// 不换址、不弹指纹。
#[tokio::test]
async fn auth_failure_on_verified_candidate_keeps_typed_error() {
    ensure_test_config_dir();
    let (host, port, server) = spawn_echo_ssh_server_abortable().await;
    let fp = ssh::session::probe_key(&record("probe", &host, port)).await.unwrap();
    ssh::store::remember_fingerprint(&MOVED.to_string(), port, &fp).unwrap();
    let mgr = manager(&discovered(&[candidate(1)]));
    let mut wrong_password = bound("moved", port);
    wrong_password.auth = SshAuthRecord::Password { password: "wrong".into() };
    mgr.update_registry(vec![wrong_password]);
    let notices = mgr.recovery().subscribe();

    let error = open(&mgr, "moved").await.err().expect("认证失败");
    assert_eq!(error, ssh::SshOpenError::AuthFailed { method: "密码".into() }, "{error:?}");
    drop(notices);
    server.abort();
}

/// 配置地址已被有效邻居记录证明属于其它设备：不向它拨号，直接进入找回。
#[tokio::test]
async fn address_taken_over_by_another_device_is_skipped() {
    ensure_test_config_dir();
    let guard = tripwire(MOVED, 0).await;
    let port = guard.local_addr().unwrap().port();
    let found = discovered(&[candidate(1)]);
    *found.foreign.lock().unwrap() = vec![MOVED];
    let mgr = manager(&found);
    mgr.update_registry(vec![bound("moved", port)]);
    let mut notices = mgr.recovery().subscribe();

    // 绊线就架在配置地址上：它此刻确实有人在听，但找回规则不允许连它
    let error = open(&mgr, "moved").await.err().expect("已被其它设备占用的地址不得连接");
    match &error {
        ssh::SshOpenError::Other { message } => assert!(message.contains("属于其它设备"), "{message}"),
        other => panic!("{other:?}"),
    }
    // 配置地址本身也是该 MAC 的候选,但本轮已失败/已易主,不再列出
    let notice = notices.try_recv().unwrap();
    assert_eq!(notice.candidates, vec![candidate(1)]);
    assert!(notice.reason.contains("属于其它设备"), "{}", notice.reason);
    assert_silent(&guard, "地址已被占用").await;
}

/// "连接一次"：用户选定的地址只用于下一次连接，不修改配置；用完即失效，目标变更
/// 时尚未消费的选定一并作废。选定的地址必须是当前有效候选。
#[tokio::test]
async fn connect_once_dials_selected_address_once() {
    ensure_test_config_dir();
    let (host, port, server) = spawn_echo_ssh_server_abortable().await;
    let fp = ssh::session::probe_key(&record("probe", &host, port)).await.unwrap();
    let found = discovered(&[candidate(1)]);
    let mgr = manager(&found);
    mgr.update_registry(vec![bound("moved", port)]);
    let mut notices = mgr.recovery().subscribe();

    // 原目标还没有信任记录:无从核对找回地址的身份,选定时就说明,不留到连接才失败
    let error = mgr.connect_once("moved", Ipv4Addr::new(127, 0, 0, 1)).unwrap_err();
    assert!(error.contains("受信任的主机指纹"), "{error}");
    ssh::store::remember_fingerprint(&MOVED.to_string(), port, &fp).unwrap();

    // 不是当前候选的地址不能选定
    found.candidates.lock().unwrap().clear();
    let error = mgr.connect_once("moved", Ipv4Addr::new(127, 0, 0, 1)).unwrap_err();
    assert!(error.contains("候选地址已失效"), "{error}");
    assert!(mgr.connect_once("missing", Ipv4Addr::new(127, 0, 0, 1)).is_err());
    assert!(open(&mgr, "moved").await.is_err(), "没有候选也没有选定时只能失败");

    *found.candidates.lock().unwrap() = vec![candidate(1)];
    mgr.connect_once("moved", Ipv4Addr::new(127, 0, 0, 1)).unwrap();
    roundtrip(&mgr, "moved", b"once\n").await;
    let notice = notices.try_recv().unwrap();
    assert_eq!(notice.used, Some(Ipv4Addr::new(127, 0, 0, 1)));
    assert!(notice.reason.is_empty(), "经选定地址一次连上,没有原目标的失败");
    assert_eq!(mgr.registry_snapshot()[0].host, "127.0.0.2", "连接一次不改写配置");
    assert!(ssh::store::known_fingerprint(&host, port).is_none(), "不为选定地址复制指纹");

    // 临时地址已消费：终结会话后再开，回到配置地址（此刻没有候选，只能失败）
    found.candidates.lock().unwrap().clear();
    let mut renamed = bound("moved", port);
    renamed.nickname = Some("renamed".into());
    mgr.update_registry(vec![renamed.clone()]);
    assert!(open(&mgr, "moved").await.is_err(), "临时地址只能用一次");

    // 选定后目标变了：尚未消费的选定作废
    *found.candidates.lock().unwrap() = vec![candidate(1)];
    mgr.connect_once("moved", Ipv4Addr::new(127, 0, 0, 1)).unwrap();
    found.candidates.lock().unwrap().clear();
    renamed.nickname = Some("renamed twice".into());
    mgr.update_registry(vec![renamed]);
    assert!(open(&mgr, "moved").await.is_err(), "目标变更后不得再按旧选定拨号");
    server.abort();
}

#[tokio::test]
async fn test_connection_consumes_only_its_own_selected_address() {
    use ss_server::discovery::Origin;
    ensure_test_config_dir();
    let (host, port, server) = spawn_echo_ssh_server_abortable().await;
    let fp = ssh::session::probe_key(&record("probe", &host, port)).await.unwrap();
    ssh::store::remember_fingerprint(&MOVED.to_string(), port, &fp).unwrap();
    let found = discovered(&[candidate(1), candidate(3)]);
    let mgr = manager(&found);
    let device = bound("test-once", port);
    mgr.update_registry(vec![device.clone()]);
    let mut notices = mgr.recovery().subscribe();
    mgr.connect_once_for(&device.id, Ipv4Addr::LOCALHOST, Origin::Test).unwrap();

    // 终端不能误用测试连接的选择，多候选仍应提示。
    assert!(open(&mgr, &device.id).await.is_err());
    assert_eq!(notices.recv().await.unwrap().origin, Origin::Session);
    mgr.test_connection(device.clone()).await.unwrap();
    let notice = notices.try_recv().unwrap();
    assert_eq!(notice.origin, Origin::Test);
    assert_eq!(notice.used, Some(Ipv4Addr::LOCALHOST));
    assert!(notice.reason.is_empty());
    assert!(mgr.test_connection(device.clone()).await.is_err());
    assert_eq!(notices.try_recv().unwrap().used, None);
    assert!(open(&mgr, &device.id).await.is_err());
    server.abort();
}

/// 未绑定 MAC 的连接完全不经过地址找回：不查发现结果、不提示。
#[tokio::test]
async fn unbound_connection_never_consults_discovery() {
    ensure_test_config_dir();
    let guard = TcpListener::bind((Ipv4Addr::new(127, 0, 0, 3), 0)).await.unwrap();
    let port = guard.local_addr().unwrap().port();
    let found = discovered(&[candidate(3)]);
    let mgr = manager(&found);
    mgr.update_registry(vec![record("plain", &MOVED.to_string(), port)]);
    let mut notices = mgr.recovery().subscribe();

    assert!(open(&mgr, "plain").await.is_err());
    assert_eq!(found.lookups.load(Ordering::SeqCst), 0, "未绑定不得查询发现结果");
    assert!(notices.try_recv().is_err());
    assert_silent(&guard, "未绑定").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn transport_latency_ssh() {
    ensure_test_config_dir();
    let (host, port) = spawn_echo_ssh_server().await;
    let mgr = Arc::new(SshManager::empty());
    mgr.update_registry(vec![record("bench", &host, port)]);
    trust(&mgr, "bench").await;
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let devices = Arc::new(ss_server::device::DeviceClientManager::empty(
        tokio::sync::broadcast::channel(16).0,
        "inst-ssh-bench",
    ));
    let manager = SerialManager::new(
        bus,
        Arc::new(ss_server::device::CompositeOpener::new(devices, mgr)),
    );
    let key = "bench::shell";
    let session = ss_core::SessionId::next();
    manager
        .acquire(key.into(), SerialConfig::default(), session)
        .await
        .unwrap();
    let mut samples = Vec::new();
    let result = tokio::time::timeout(Duration::from_secs(20), async {
        for i in 0..220 {
            let byte = b'a' + (i % 26) as u8;
            let start = std::time::Instant::now();
            manager.write(key.into(), vec![byte].into()).await.unwrap();
            while let Ok(event) = events.recv().await {
                if let ss_core::SerialEvent::DataReceived { data, .. } = event {
                    assert_eq!(data.as_slice(), &[byte]);
                    if i >= 20 {
                        samples.push(start.elapsed().as_micros());
                    }
                    break;
                }
            }
        }
    })
    .await;
    manager.release(key, session).await.unwrap();
    result.unwrap();
    assert_eq!(samples.len(), 200);
    samples.sort_unstable();
    println!(
        "SSH echo us p50={} p95={} p99={}",
        samples[99], samples[189], samples[197]
    );
}
