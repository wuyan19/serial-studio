//! MCP HTTP 传输契约（rmcp Streamable HTTP）验收：直接打真实监听器的 /mcp 路由。
//! 覆盖握手三步（initialize 200+会话头 → 通知 202 空体 → 带头 tools/list）、
//! 工具面与 JSON 面（mcp::handle_request）逐字节一致、别名隐藏可调、prompts
//! 两条、ping、未知方法 -32601、坏 JSON 415、access blocked_all → 403。
//! 会话模式下请求响应是 SSE 帧流——断言从 data 事件提取 JSON-RPC 消息。

use serde_json::{json, Value};
use ss_core::{EventBus, PortIo, PortOpener, SerialConfig, SerialError, SerialManager};
use ss_server::{create_router, AppState};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const ACCEPT: &str = "Accept: application/json, text/event-stream";

#[derive(Clone)]
struct NoPort;

impl io::Read for NoPort {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        std::thread::sleep(std::time::Duration::from_millis(5));
        Err(io::ErrorKind::TimedOut.into())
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
/// 返回 (地址, AppState)——AppState 供 JSON 面比对测试共用同一状态。
async fn server() -> (SocketAddr, AppState) {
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
    let router = create_router(state.clone()).into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (addr, state)
}

/// POST /mcp，Connection: close 保证读到响应尾。返回（状态行，头区，体）。
async fn post_mcp(
    addr: SocketAddr,
    headers: &[(&str, &str)],
    body: &str,
) -> (String, String, Vec<u8>) {
    request_mcp("POST", addr, headers, body).await
}

async fn request_mcp(
    method: &str,
    addr: SocketAddr,
    headers: &[(&str, &str)],
    body: &str,
) -> (String, String, Vec<u8>) {
    let mut req = format!(
        "{method} /mcp HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\n{ACCEPT}\r\nContent-Length: {}\r\n",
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

async fn check_session_cleanup(delete: bool) {
    use tokio::time::{self, Duration};
    let (addr, state) = server().await;
    let (_, headers, _) = initialize(addr).await;
    let token = session_id_of(&headers);
    let headers = [("Mcp-Session-Id", token.as_str())];
    let other = ss_core::SessionId::next();
    state
        .manager
        .acquire("COM7".into(), SerialConfig::default(), other)
        .await
        .unwrap();
    let (_, _, body) = post_mcp(addr, &headers,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"port_open","arguments":{"port":"COM7"}}}"#,
    ).await;
    let result = first_message(&body);
    assert!(result["result"]["content"].is_array(), "{result}");
    assert_eq!(
        state.manager.holder_count("COM7").await,
        Some(2),
        "{result}"
    );
    assert!(ss_server::mcp::mcp_session_of(&token).is_some());

    if delete {
        let (status, _, _) = request_mcp("DELETE", addr, &headers, "").await;
        assert!(status.contains("202"), "{status}");
    } else {
        time::pause();
        time::advance(Duration::from_secs(301)).await;
        time::resume();
    }
    time::timeout(Duration::from_secs(3), async {
        while state.manager.holder_count("COM7").await != Some(1) {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("会话结束应释放自己的持有");
    assert!(ss_server::mcp::mcp_session_of(&token).is_none());
    state.manager.release_all(other).await;
    assert!(!state.manager.is_open("COM7").await);
}

#[tokio::test]
async fn delete_releases_session_ports() {
    check_session_cleanup(true).await;
}

#[tokio::test]
async fn idle_timeout_releases_session_ports() {
    check_session_cleanup(false).await;
}

/// 提取 SSE 体里全部 data 事件并解析为 JSON（跳过 retry priming/keep-alive 注释）。
fn sse_messages(body: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(body)
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim_start)
        .filter(|data| !data.is_empty())
        .map(|data| serde_json::from_str(data).unwrap_or(Value::Null))
        .collect()
}

/// SSE 体里的第一条 JSON-RPC 消息（请求响应单事件流）。
fn first_message(body: &[u8]) -> Value {
    sse_messages(body)
        .into_iter()
        .next()
        .expect("SSE 体应含 data 事件")
}

/// 完整握手：initialize → 返回（会话头值）。initialize 响应本身各断言在用例内做。
async fn initialize(addr: SocketAddr) -> (String, String, Vec<u8>) {
    post_mcp(
        addr,
        &[],
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"mcp-http-test","version":"0"}}}"#,
    )
    .await
}

/// 从 initialize 响应头区提取 Mcp-Session-Id。
fn session_id_of(headers: &str) -> String {
    headers
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case("mcp-session-id")
                .then(|| value.trim().to_string())
        })
        .expect("initialize 应回签 Mcp-Session-Id")
}

/// notifications/initialized（无 id）→ 202 Accepted 空体（迁移前后的共同契约：
/// 回 JSON 会被标准客户端判非法消息断连）。会话模式下通知须带头（规范：无头
/// 会话请求 400），带头后 202 与迁移前一致。
#[tokio::test]
async fn notification_gets_202_empty_body() {
    let (addr, _) = server().await;
    let (_, headers, _) = initialize(addr).await;
    let token = session_id_of(&headers);
    let (status, _, body) = post_mcp(
        addr,
        &[("Mcp-Session-Id", &token)],
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    )
    .await;
    assert!(status.starts_with("HTTP/1.1 202"), "{status}");
    assert!(body.is_empty(), "202 须空体: {:?}", body);
    // 无头的会话消息 → 400（rmcp 会话契约，迁移前为 202，标准客户端不会走到）
    let (status, _, _) = post_mcp(
        addr,
        &[],
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7}}"#,
    )
    .await;
    assert!(status.starts_with("HTTP/1.1 400"), "{status}");
}

/// 坏 JSON → 400 + JSON-RPC -32700（rmcp 3.13 对完全不可解析的体回带错误码的
/// 400；迁移前是 200 + -32700——错误码保留，状态从 200 改 400）。
#[tokio::test]
async fn bad_json_gets_400_parse_error() {
    let (addr, _) = server().await;
    let (status, _, body) = post_mcp(addr, &[], "not json").await;
    assert!(status.starts_with("HTTP/1.1 400"), "{status}");
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["code"], -32700, "{v}");
}

/// 握手三步冒烟：initialize → 200 + Mcp-Session-Id 回签 + 2024-11-05
/// （无 session_token 体字段——rmcp 类型化结构不携带，迁移偏差）；带头通知 → 202；
/// 带头 tools/list → 200 + 工具清单。
#[tokio::test]
async fn handshake_initialize_initialized_then_request() {
    let (addr, _) = server().await;

    let (status, headers, body) = initialize(addr).await;
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
    let token = session_id_of(&headers);
    assert!(!token.is_empty());
    let v = first_message(&body);
    assert_eq!(v["result"]["serverInfo"]["name"], "serial-studio");
    assert_eq!(v["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(
        v["result"]["capabilities"],
        json!({"tools":{"listChanged":false},"prompts":{"listChanged":false}}),
        "capabilities 与 JSON 面逐字节一致"
    );
    assert!(
        v["result"].get("session_token").is_none(),
        "session_token 体字段已随 rmcp 迁移移除（会话标识走 Mcp-Session-Id 头）"
    );

    // 通知带头回传（标准客户端行为）→ 202 空体
    let (status, _, body) = post_mcp(
        addr,
        &[("Mcp-Session-Id", &token)],
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    )
    .await;
    assert!(status.starts_with("HTTP/1.1 202"), "{status}");
    assert!(body.is_empty(), "202 须空体: {:?}", body);

    // 带头继续请求 → 200 + 工具清单（会话头不碍请求应答）
    let (status, _, body) = post_mcp(
        addr,
        &[("Mcp-Session-Id", &token)],
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    )
    .await;
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
    let v = first_message(&body);
    assert!(v["result"]["tools"].as_array().unwrap().len() >= 10);
}

/// 工具面逐字节：HTTP 面（rmcp 壳）的 tools/list 与 JSON 面（handle_request）
/// 的输出全量比对——工具名/中文描述/inputSchema 只有常量一份真相。
#[tokio::test]
async fn tools_list_matches_json_layer_byte_for_byte() {
    let (addr, state) = server().await;
    let (_, headers, _) = initialize(addr).await;
    let token = session_id_of(&headers);
    let (_, _, body) = post_mcp(
        addr,
        &[("Mcp-Session-Id", &token)],
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    )
    .await;
    let http_tools = first_message(&body)["result"]["tools"].clone();
    let json_layer =
        ss_server::mcp::handle_request(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#, &state)
            .await
            .expect("带 id 的请求必有响应");
    let json_tools = json_layer["result"]["tools"].clone();
    assert_eq!(
        serde_json::to_string(&http_tools).unwrap(),
        serde_json::to_string(&json_tools).unwrap(),
        "HTTP 面 tools/list 必须与 JSON 面逐字节一致"
    );
    // 旧粒度别名清单隐藏（可调用性在下方用例验证）
    let names: Vec<&str> = http_tools
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(!names.contains(&"serial_status"), "别名不出现在 tools/list");
}

/// serial_list 可调；serial_status（清单隐藏的旧别名）带头可调——隐藏≠禁用。
#[tokio::test]
async fn serial_list_and_hidden_alias_callable() {
    let (addr, _) = server().await;
    let (_, headers, _) = initialize(addr).await;
    let token = session_id_of(&headers);
    let (_, _, body) = post_mcp(
        addr,
        &[("Mcp-Session-Id", &token)],
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"serial_list","arguments":{}}}"#,
    )
    .await;
    let v = first_message(&body);
    assert!(
        v["result"]["content"][0]["text"].is_string(),
        "serial_list 应走工具链: {v}"
    );
    let (_, _, body) = post_mcp(
        addr,
        &[("Mcp-Session-Id", &token)],
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"serial_status","arguments":{}}}"#,
    )
    .await;
    let v = first_message(&body);
    assert_eq!(
        v["result"]["isError"], true,
        "serial_status（隐藏别名）照常分发（无开串口 → isError）: {v}"
    );
}

/// prompts 两条可列；serial_script_guide 内容含脚本约束关键词。
#[tokio::test]
async fn prompts_list_and_script_guide() {
    let (addr, _) = server().await;
    let (_, headers, _) = initialize(addr).await;
    let token = session_id_of(&headers);
    let (_, _, body) = post_mcp(
        addr,
        &[("Mcp-Session-Id", &token)],
        r#"{"jsonrpc":"2.0","id":2,"method":"prompts/list"}"#,
    )
    .await;
    let v = first_message(&body);
    let prompts = v["result"]["prompts"].as_array().unwrap();
    assert_eq!(prompts.len(), 2, "两条 prompts: {v}");
    let (_, _, body) = post_mcp(
        addr,
        &[("Mcp-Session-Id", &token)],
        r#"{"jsonrpc":"2.0","id":3,"method":"prompts/get","params":{"name":"serial_script_guide"}}"#,
    )
    .await;
    let v = first_message(&body);
    let text = v["result"]["messages"][0]["content"]["text"]
        .as_str()
        .expect("prompt 消息文本");
    assert!(text.contains("expect"), "脚本指南应含 expect 说明");
}

/// ping → 空结果（与 JSON 面的 {"result":{}} 同形）。
#[tokio::test]
async fn ping_replies_empty_result() {
    let (addr, _) = server().await;
    let (_, headers, _) = initialize(addr).await;
    let token = session_id_of(&headers);
    let (_, _, body) = post_mcp(
        addr,
        &[("Mcp-Session-Id", &token)],
        r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#,
    )
    .await;
    let v = first_message(&body);
    assert_eq!(v["result"], json!({}), "ping 应回空结果: {v}");
}

/// 未知方法 → -32601 Method not found（文案与 JSON 面一致）。
#[tokio::test]
async fn unknown_method_is_32601() {
    let (addr, _) = server().await;
    let (_, headers, _) = initialize(addr).await;
    let token = session_id_of(&headers);
    let (_, _, body) = post_mcp(
        addr,
        &[("Mcp-Session-Id", &token)],
        r#"{"jsonrpc":"2.0","id":9,"method":"x/unknown"}"#,
    )
    .await;
    let v = first_message(&body);
    assert_eq!(v["error"]["code"], -32601, "{v}");
    assert_eq!(v["error"]["message"], "Method not found: x/unknown");
}

/// access blocked_all（enabled + scope=All）→ 守卫 403（rmcp 之前）。
#[tokio::test]
async fn blocked_all_gets_403() {
    let (addr, state) = server().await;
    state
        .access
        .configure(ss_server::access::AccessConfig {
            enabled: true,
            scope: ss_server::access::AccessScope::All,
            tls_cert: "test-cert".into(),
            tls_key: "test-key".into(),
            ..Default::default()
        })
        .unwrap();
    let (status, _, _) = initialize(addr).await;
    assert!(status.starts_with("HTTP/1.1 403"), "{status}");
}
