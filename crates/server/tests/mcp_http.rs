//! MCP HTTP 传输契约（Streamable HTTP）测试：通知（无 id）→ 202 Accepted
//! 空体；initialize → 200 + Mcp-Session-Id 回签。直接打真实监听器的 /mcp
//! 路由——此前通知被回 200 + id:null 伪回包，标准客户端（rmcp）判
//! unrecognized JSON-RPC message 断连，协议层单测盖不住这层映射。

use ss_core::{EventBus, PortIo, PortOpener, SerialConfig, SerialError, SerialManager};
use ss_server::{create_router, AppState};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone)]
struct NoPort;

impl io::Read for NoPort {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::BrokenPipe.into())
    }
}

impl io::Write for NoPort {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl PortIo for NoPort {
    fn try_clone(&self) -> io::Result<Box<dyn PortIo>> {
        Ok(Box::new(self.clone()))
    }
}

impl PortOpener for NoPort {
    fn open(&self, _: &str, _: &SerialConfig) -> Result<Box<dyn PortIo>, SerialError> {
        Ok(Box::new(self.clone()))
    }
}

/// 起一个临时端口的真实 HTTP 服务（MCP 传输契约不碰串口，NoPort 兜底）。
async fn server() -> SocketAddr {
    let event_bus = Arc::new(EventBus::new(16));
    let (meta, _) = tokio::sync::broadcast::channel(16);
    let (scripts, _) = tokio::sync::broadcast::channel(16);
    let devices = Arc::new(ss_server::device::DeviceClientManager::empty(
        meta.clone(),
        "mcp-http-test",
    ));
    let ssh = Arc::new(ss_server::ssh::SshManager::empty());
    let addresses = Arc::new(ss_server::address::AddressResolver::new(
        devices.clone(),
        ssh.clone(),
        meta.clone(),
        "mcp-http-test".into(),
    ));
    let state = AppState {
        access: Default::default(),
        port_groups: Arc::new(ss_server::port_groups::PortGroupsStore::memory(
            "mcp-http-test",
        )),
        manager: Arc::new(SerialManager::new(event_bus.clone(), Arc::new(NoPort))),
        event_bus,
        meta_bus: Arc::new(meta),
        script_bus: Arc::new(scripts),
        enable_scripting: Default::default(),
        script_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
        kickers: Default::default(),
        script_runs: Default::default(),
        devices,
        ssh,
        addresses,
        instance_id: "mcp-http-test".into(),
        mcp_extensions: Vec::new(),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = create_router(state).into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    addr
}

/// POST /mcp，Connection: close 保证读到响应尾。返回（状态行，头区，体）。
async fn post_mcp(
    addr: SocketAddr,
    headers: &[(&str, &str)],
    body: &str,
) -> (String, String, Vec<u8>) {
    let mut req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let pos = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..pos]).into_owned();
    let body = raw[pos + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap().to_string();
    let headers = lines.map(str::to_string).collect::<Vec<_>>().join("\r\n");
    (status, headers, body)
}

/// notifications/initialized（无 id）→ 202 Accepted 空体。
#[tokio::test]
async fn notification_gets_202_empty_body() {
    let addr = server().await;
    let (status, _, body) = post_mcp(
        addr,
        &[],
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    )
    .await;
    assert!(status.starts_with("HTTP/1.1 202"), "{status}");
    assert!(body.is_empty(), "202 须空体: {:?}", body);
}

/// 完整握手冒烟：initialize → 200 + Mcp-Session-Id 回签 + session_token；
/// 带头回传通知 → 202；带头继续请求 → 照常 JSON-RPC 应答。
#[tokio::test]
async fn handshake_initialize_initialized_then_request() {
    let addr = server().await;

    let (status, headers, body) = post_mcp(
        addr,
        &[],
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
    )
    .await;
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
    assert!(
        headers.to_lowercase().contains("mcp-session-id:"),
        "initialize 应回签会话头: {headers}"
    );
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["result"]["serverInfo"]["name"], "serial-studio");
    let token = v["result"]["session_token"].as_str().unwrap();
    assert!(!token.is_empty());

    // 通知带头回传（标准客户端行为）→ 202 空体
    let (status, _, body) = post_mcp(
        addr,
        &[("Mcp-Session-Id", token)],
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    )
    .await;
    assert!(status.starts_with("HTTP/1.1 202"), "{status}");
    assert!(body.is_empty(), "202 须空体: {:?}", body);

    // 带头继续请求 → 200 + 工具清单（会话头不碍请求应答）
    let (status, _, body) = post_mcp(
        addr,
        &[("Mcp-Session-Id", token)],
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    )
    .await;
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(v["result"]["tools"].as_array().unwrap().len() >= 10);
}
