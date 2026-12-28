use serde_json::Value;
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
const ACCEPT: &str = "Accept: application/json, text/event-stream";

/// POST /mcp，Connection: close 保证读到响应尾。返回（状态行，头区，体）。
pub async fn post_mcp(
    addr: SocketAddr,
    headers: &[(&str, &str)],
    body: &str,
) -> (String, String, Vec<u8>) {
    request_mcp("POST", addr, headers, body).await
}

pub async fn request_mcp(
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
pub fn first_message(body: &[u8]) -> Value {
    sse_messages(body)
        .into_iter()
        .next()
        .expect("SSE 体应含 data 事件")
}

/// 完整握手：initialize → 返回（会话头值）。initialize 响应本身各断言在用例内做。
pub async fn initialize(addr: SocketAddr) -> (String, String, Vec<u8>) {
    post_mcp(
        addr,
        &[],
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"mcp-http-test","version":"0"}}}"#,
    )
    .await
}

/// 从 initialize 响应头区提取 Mcp-Session-Id。
pub fn session_id_of(headers: &str) -> String {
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
