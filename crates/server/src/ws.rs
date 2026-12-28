//! WebSocket 协议适配层:axum WS 会话 ↔ SerialManager/EventBus 的接线。
//! 消息词典与编解码单一定义在 `crate::protocol`(勿在此另写副本);数据帧
//! `[port_len:u8][port UTF-8][data]` 用于 server→client。普通写入使用 JSON，敏感输入使用 TLS 专用二进制帧。
//!
//! 会话与占有权：每条 WS 连接绑定一个 SessionId；open→acquire、close→release。
//! 断连时 release_all 释放本会话持有的全部端口（末位口才拆毁），杜绝泄漏。
//! 数据流：client 命令 → SerialManager；EventBus 事件 → 推给 client。

use crate::access_http::{self, Grant, SecureTransport};
use crate::protocol::{data_frame, to_json, ClientMsg, OutFrame, ServerMsg};
use crate::AppState;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, Extension, Query, State,
    },
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt};
use ss_core::{AcquireResult, ReleaseOutcome, SerialEvent, SessionId};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::sync::mpsc;

#[derive(serde::Deserialize)]
pub(crate) struct AccessQuery {
    access_ui: Option<u8>,
    access_pair: Option<u8>,
}

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    secure: Option<Extension<SecureTransport>>,
    peer: Option<ConnectInfo<std::net::SocketAddr>>,
    Query(query): Query<AccessQuery>,
    headers: HeaderMap,
) -> Response {
    let secure = secure.is_some();
    let same_origin = access_http::origin_allowed(&headers, secure);
    if secure && !same_origin {
        return StatusCode::FORBIDDEN.into_response();
    }
    if query.access_pair == Some(1) {
        let Some(ConnectInfo(peer)) = peer.filter(|_| state.access.config().allows_verification(secure) && !headers.contains_key(header::ORIGIN)) else {
            return StatusCode::FORBIDDEN.into_response();
        };
        let ws = if secure {
            ws
        } else {
            const PAIR_PROTOCOL: &str = "serial-studio.access.v1";
            let offered = headers.get(header::SEC_WEBSOCKET_PROTOCOL).and_then(|value| value.to_str().ok());
            if !offered.is_some_and(|value| value.split(',').any(|protocol| protocol.trim() == PAIR_PROTOCOL)) {
                return StatusCode::BAD_REQUEST.into_response();
            }
            ws.protocols([PAIR_PROTOCOL])
        };
        return ws.max_message_size(256).max_frame_size(256)
            .on_upgrade(move |socket| pair(socket, state, peer.ip(), secure));
    }
    let grant = Grant::new(&state, secure, &headers);
    if !same_origin && grant.token.is_some() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if headers.contains_key(header::AUTHORIZATION) && !grant.authenticated(&state, false) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let show_locked = query.access_ui == Some(1) && same_origin;
    ws.on_upgrade(move |socket| handle_socket(socket, state, grant, show_locked))
}

async fn pair(mut socket: WebSocket, state: AppState, peer: std::net::IpAddr, secure: bool) {
    let request = tokio::time::timeout(std::time::Duration::from_secs(5), socket.recv()).await;
    let Ok(Some(Ok(Message::Text(text)))) = request else { return };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else { return };
    let reply = match state.access.verify(value.get("code").and_then(|v| v.as_str()).unwrap_or("").trim(), peer, secure) {
        Ok(token) => serde_json::json!({"token": token}),
        Err(error) => serde_json::json!({"error": error.to_string()}),
    };
    let _ = socket.send(Message::Text(reply.to_string())).await;
}

async fn handle_socket(socket: WebSocket, state: AppState, grant: Grant, show_locked: bool) {
    let mut access_changes = state.access.subscribe();
    if !grant.current(&state) { return; }
    // TODO(心跳对称): 客户端→服务端方向已由前端应用层 ping/pong 探活；反向（服务端探客户端死活）
    // 当前只靠 ws_rx.next() 返回 None/Err，TCP half-open 下可能数分钟才感知。如需更快回收 session，
    // 可在此起定时器，空闲超时则主动关闭连接。
    // 每条连接一个会话：用于串口占有份额的归属追踪与断连清理
    let session = SessionId::next();
    tracing::info!("WS 客户端已连接 (session={:?})", session);

    let (mut ws_tx, mut ws_rx) = socket.split();

    // 输出 channel：所有要发给 client 的消息汇到这里统一发送（避免 select 中 &mut 冲突）
    let (out_tx, mut out_rx) = mpsc::channel::<OutFrame>(64);

    // 踢出通知:被本地 force_close 时,经 AppState.kickers 点对点下发 Kicked 消息
    // (不靠 EventBus 广播——广播 Lagged 会丢,踢人须必送达)。mpsc 而非 oneshot:
    // 同一连接生命周期内可能被踢多个端口,信道须可重复触发。
    let (kick_tx, mut kicked_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    state.kickers.lock().unwrap().insert(session, kick_tx);

    // 订阅原始事件流（A/B：暂时跳过合批层测延迟；MCP 不走此路，不受影响）
    let mut event_rx = state.event_bus.subscribe();

    // 推送初始端口列表与设备在线快照
    {
        let ports = access_http::visible_ports(&state, &grant, show_locked).await;
        let _ = out_tx.send(to_json(ServerMsg::Ports { ports })).await;
        let devices = public_devices(&state);
        let _ = out_tx.send(to_json(ServerMsg::Devices { devices })).await;
    }

    // 设备上下线 → 重推 Devices 快照(连接存活期间设备增删/断连可见)
    let mut device_rx = state.devices.subscribe();
    let out_tx_dev = out_tx.clone();
    let device_state = state.clone();
    let device_task = tokio::spawn(async move {
        loop {
            match device_rx.recv().await {
                Ok(_) => {
                    let devices = public_devices(&device_state);
                    if out_tx_dev
                        .send(to_json(ServerMsg::Devices { devices }))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                // Lagged = 积压丢事件:若丢的是最后一个(如最终 Offline),裸 continue 会
                // 让该连接的设备状态永久陈旧——重推一次快照自愈
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let devices = public_devices(&device_state);
                    if out_tx_dev
                        .send(to_json(ServerMsg::Devices { devices }))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    // event → out channel（独立任务）
    let out_tx_evt = out_tx.clone();
    let event_state = state.clone();
    let event_grant = grant.clone();
    let event_task = tokio::spawn(async move {
        loop {
            match event_rx.recv().await {
                Ok(event) => {
                    if !event_visible(&event, &event_state, &event_grant, session) { continue; }
                    if let Some(msg) = event_to_msg(&event) {
                        if out_tx_evt.send(msg).await.is_err() {
                            break;
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    // 元数据（别名）变更 → 通知客户端重新拉取端口列表。
    // 否则别的客户端改了别名，本客户端要等下一个串口事件才看到。
    let mut meta_rx = state.meta_bus.subscribe();
    let out_tx_meta = out_tx.clone();
    let meta_task = tokio::spawn(async move {
        loop {
            match meta_rx.recv().await {
                Ok(()) => {
                    if out_tx_meta
                        .send(to_json(ServerMsg::MetaChanged))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                // Lagged = 积压丢事件:补发一次通知让客户端重拉自愈
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    if out_tx_meta
                        .send(to_json(ServerMsg::MetaChanged))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    // 脚本库变更 → 通知客户端重新拉取脚本列表(MCP/Tauri 写入后前端即时刷新)。
    let mut script_rx = state.script_bus.subscribe();
    let out_tx_script = out_tx.clone();
    let script_task = tokio::spawn(async move {
        loop {
            match script_rx.recv().await {
                Ok(()) => {
                    if out_tx_script
                        .send(to_json(ServerMsg::ScriptsChanged))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                // Lagged = 积压丢事件:补发一次通知让客户端重拉自愈
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    if out_tx_script
                        .send(to_json(ServerMsg::ScriptsChanged))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    let mut groups_rx = state.port_groups.subscribe();
    let groups_store = state.port_groups.clone();
    let groups_out = out_tx.clone();
    let groups_state = state.clone();
    let groups_grant = grant.clone();
    let groups_task = tokio::spawn(async move {
        loop {
            match groups_rx.recv().await {
                Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    if let Ok(snapshot) = groups_store.get() {
                        let snapshot = visible_groups(snapshot, &groups_state, &groups_grant);
                        if groups_out
                            .send(to_json(ServerMsg::PortGroupsChanged { snapshot }))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    // 主循环：client 命令 + 输出发送
    let reservations=Reservations::default();
    let mut commands = tokio::task::JoinSet::new();
    let mut expiry = tokio::time::interval(std::time::Duration::from_secs(1));
    loop {
        if !grant.current(&state) { break; }
        tokio::select! {
            _ = access_changes.changed() => {},
            _ = expiry.tick() => {reservations.lock().unwrap().retain(|_,r|r.created.elapsed().as_secs()<125);},
            _ = commands.join_next(), if !commands.is_empty() => {},
            msg = ws_rx.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        // spawn 命令处理：避免 manager.write/acquire 等 await 阻塞 out_rx 消费，
                        // 否则 out channel 积压 → event_task 阻塞 → EventBus lagged 丢回显（快速输入吞字）
                        let state = state.clone();
                        let out_tx = out_tx.clone();
                        let grant = grant.clone();
                        if commands.len() >= 64 { break; }
                        commands.spawn(async move {
                            handle_client_msg(&text, &state, &out_tx, session, &grant, show_locked).await;
                        });
                    }
                    Some(Ok(Message::Binary(frame))) if grant.secure && matches!(frame.get(..4),Some(b"SSI1"|b"SSB1"|b"SSX1")) => {
                        let reservations=reservations.clone();
                        if commands.len()>=64{break}
                        let (state,out,grant)=(state.clone(),out_tx.clone(),grant.clone());
                        commands.spawn(async move{
                            sensitive_frame(zeroize::Zeroizing::new(frame),&state,&out,session,&grant,reservations).await;
                        });
                    }
                    Some(Ok(Message::Binary(_))) => {
                        let _ = out_tx
                            .send(to_json(ServerMsg::Error { message: "仅支持文本消息".into(), port: None, req: None, ssh: None }))
                            .await;
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                }
            }
            Some(out) = out_rx.recv() => {
                if !grant.current(&state) { break; }
                let msg = match out {
                    OutFrame::Text(s) => Message::Text(s),
                    OutFrame::Binary(v) => Message::Binary(v),
                };
                if !matches!(tokio::time::timeout(std::time::Duration::from_secs(5), ws_tx.send(msg)).await, Ok(Ok(()))) {
                    break;
                }
            }
            Some(port) = kicked_rx.recv() => {
                // 被本地 force_close 点对点下发 Kicked(直发 ws_tx + 超时防自阻)。
                // 不 break:踢的是端口占用而非连接——断连会触发客户端重连重放把端口
                // 抢回,踢人失效;连接保留,由客户端清本地占用且不自动重开。
                let OutFrame::Text(text) = to_json(ServerMsg::Kicked { port }) else {
                    unreachable!("to_json 恒返回 Text")
                };
                if !matches!(
                    tokio::time::timeout(
                        std::time::Duration::from_millis(500),
                        ws_tx.send(Message::Text(text)),
                    )
                    .await,
                    Ok(Ok(()))
                ) {
                    break; // 发不出去 = 连接已死,走正常清理
                }
            }
        }
    }

    out_rx.close();
    commands.shutdown().await;
    // 先停本连接的事件转发，再释放占有份额；末位口才拆毁，事件广播给其它仍在的客户端
    groups_task.abort();
    event_task.abort();
    meta_task.abort();
    script_task.abort();
    device_task.abort();
    state.kickers.lock().unwrap().remove(&session);
    crate::ssh::files::release_owner(&state.ssh, &format!("ws:{session:?}")).await;
    // 本 session 启动的脚本跟着停(防 orphan:客户端断连后脚本继续占并发槽,无超时后变无界)
    let orphan_aborts: Vec<Arc<AtomicBool>> = state
        .script_runs
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, r)| matches!(&r.owner, crate::ScriptOwner::Session(s) if s == &session))
        .map(|(_, r)| r.abort.clone())
        .collect();
    for f in orphan_aborts {
        f.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let released = state.manager.release_all(session).await;
    if !released.is_empty() {
        tracing::info!(
            "session {:?} 断连，释放 {} 个持有端口",
            session,
            released.len()
        );
    }
    tracing::info!("WS 客户端断开 (session={:?})", session);
}

fn public_devices(state: &AppState) -> Vec<crate::protocol::DeviceStateView> {
    state.devices.device_states().into_iter().filter(|d| {
        !state.access.blocked_all() && !state.devices.is_private(&d.id)
    }).collect()
}

fn event_visible(event: &SerialEvent, state: &AppState, grant: &Grant, session: SessionId) -> bool {
    let port = match event {
        SerialEvent::DataReceived { port, .. }
        | SerialEvent::PortOpened { port }
        | SerialEvent::PortClosed { port }
        | SerialEvent::PortDisconnected { port }
        | SerialEvent::HoldersChanged { port, .. }
        | SerialEvent::Error { port, .. } => port,
        SerialEvent::ScriptLog { run_id, .. } => return state.script_runs.lock().unwrap().get(run_id)
            .is_some_and(|run| matches!(run.owner, crate::ScriptOwner::Session(owner) if owner == session)),
    };
    !access_http::local_only(state, port)
        && (!state.access.protects(port) || grant.authenticated(state, false))
}

fn host_blocked(state: &AppState, grant: &Grant, host: &str) -> bool {
    let route = ss_core::compose_port_key(host, "shell");
    access_http::local_only(state, &route) || (state.access.protects(&route) && !grant.authenticated(state, false))
}

fn visible_groups(
    mut snapshot: crate::port_groups::Snapshot,
    state: &AppState,
    grant: &Grant,
) -> crate::port_groups::Snapshot {
    snapshot.data.assignments.retain(|port, _| {
        !access_http::local_only(state, port)
            && (!state.access.protects(port) || grant.authenticated(state, false))
    });
    snapshot.data.ssh_assignments.retain(|host, _| !host_blocked(state, grant, host));
    snapshot
}

fn event_to_msg(event: &SerialEvent) -> Option<OutFrame> {
    Some(match event {
        // 数据走 Binary 帧直传字节（[port_len][port][data]），前端零解码
        SerialEvent::DataReceived { port, data } => OutFrame::Binary(data_frame(port, data)),
        SerialEvent::PortOpened { port } => to_json(ServerMsg::Opened { port: port.clone() }),
        SerialEvent::PortClosed { port } => to_json(ServerMsg::Closed { port: port.clone() }),
        SerialEvent::PortDisconnected { port } => {
            to_json(ServerMsg::Disconnected { port: port.clone() })
        }
        SerialEvent::HoldersChanged { port, holders } => to_json(ServerMsg::Holders {
            port: port.clone(),
            holders: *holders,
        }),
        SerialEvent::Error { port, message } => to_json(ServerMsg::Error {
            message: format!("{}: {}", port, message),
            port: None,
            req: None,
            ssh: None,
        }),
        SerialEvent::ScriptLog {
            run_id, message, ..
        } => to_json(ServerMsg::ScriptLog {
            run_id: run_id.clone(),
            message: message.clone(),
        }),
    })
}

async fn send_library_result(
    request_id: String,
    result: Result<crate::libraries::Snapshot, String>,
    state: &AppState,
    out_tx: &mpsc::Sender<OutFrame>,
) {
    let (items, error) = match result {
        Ok(snapshot) => (Some(snapshot.items), None),
        Err(error) => (None, Some(error)),
    };
    let _ = out_tx
        .send(to_json(ServerMsg::LibraryResult {
            request_id,
            items,
            error,
            server_id: state.instance_id.to_string(),
        }))
        .await;
}

async fn handle_client_msg(
    text: &str,
    state: &AppState,
    out_tx: &mpsc::Sender<OutFrame>,
    session: SessionId,
    grant: &Grant,
    show_locked: bool,
) {
    if !grant.current(state) { return; }
    let msg: ClientMsg = match serde_json::from_str(text) {
        Ok(m) => m,
        Err(e) => {
            let _ = out_tx
                .send(to_json(ServerMsg::Error {
                    message: format!("指令解析失败: {}", e),
                    port: None,
                    req: None,
                    ssh: None,
                }))
                .await;
            return;
        }
    };

    let port_request = match &msg {
        ClientMsg::Open { port, req, .. } | ClientMsg::Close { port, req }
        | ClientMsg::Write { port, req, .. } | ClientMsg::SetAlias { port, req, .. } => Some((port, *req)),
        ClientMsg::Resize { port, .. } | ClientMsg::RunMacro { port, .. } => Some((port, None)),
        _ => None,
    };
    let canonical = port_request.map(|(port, _)| state.manager.canon_key(port));
    if let Some(((port, req), canonical)) = port_request.zip(canonical.as_deref()) {
        if access_http::blocked_port(state, grant, canonical) {
            let _ = out_tx.send(to_json(ServerMsg::Error {
                message: "此连接需要授权，或仅允许在本机使用".into(),
                port: Some(port.clone()), req, ssh: None,
            })).await;
            return;
        }
    }
    if !matches!(msg, ClientMsg::Ping | ClientMsg::Version { .. } | ClientMsg::List) {
        grant.authenticated(state, true);
    }
    let protected = state.access.config().enabled;
    let script_restricted = protected || state.devices.has_private_devices();
    match msg {
        ClientMsg::SshFiles {
            request_id,
            host_id,
            operation,
        } => {
            let owner = format!("ws:{session:?}");
            let response = if host_blocked(state, grant, &host_id) {
                Err("此连接需要授权，或仅允许在本机使用".into())
            } else {
                crate::ssh::files::execute(&state.ssh, &state.devices, &owner, &host_id, operation).await
            };
            let (result, error) = match response {
                Ok(value) => (Some(value), None),
                Err(error) => (None, Some(error)),
            };
            if out_tx
                .send(to_json(ServerMsg::SshFilesResult {
                    request_id,
                    result,
                    error,
                }))
                .await
                .is_err()
            {
                crate::ssh::files::release_owner(&state.ssh, &owner).await;
            }
        }
        ClientMsg::LibraryGet { request_id, kind } => {
            let result = if state.access.blocked_all() && !grant.authenticated(state, false) {
                Err("此操作需要授权".into())
            } else {
                crate::libraries::get(kind, &state.instance_id)
            };
            send_library_result(
                request_id,
                result,
                state,
                out_tx,
            )
            .await;
        }
        ClientMsg::LibraryPatch {
            request_id,
            kind,
            changes,
        } => {
            let result = if script_restricted {
                Err("保护模式下请在本机编辑共享库".into())
            } else {
                crate::libraries::patch(kind, &changes, &state.instance_id)
            };
            if result.is_ok() && !changes.is_empty() {
                let _ = state.script_bus.send(());
            }
            send_library_result(request_id, result, state, out_tx).await;
        }
        ClientMsg::PortGroupsGet { request_id } => {
            let result = if state.access.blocked_all() && !grant.authenticated(state, false) {
                Err("此操作需要授权".into())
            } else {
                state.port_groups.get().map(|s| visible_groups(s, state, grant))
            };
            let (snapshot, error) = match result {
                Ok(value) => (Some(value), None),
                Err(error) => (None, Some(error)),
            };
            let _ = out_tx
                .send(to_json(ServerMsg::PortGroupsResult {
                    request_id,
                    snapshot,
                    error,
                }))
                .await;
        }
        ClientMsg::PortGroupsUpdate {
            request_id,
            operation,
        } => {
            let result = if script_restricted {
                Err("保护模式下请在本机编辑连接分组".into())
            } else {
                state.port_groups.update(operation)
            };
            let (snapshot, error) = match result {
                Ok(value) => (Some(value), None),
                Err(error) => (None, Some(error)),
            };
            let _ = out_tx
                .send(to_json(ServerMsg::PortGroupsResult {
                    request_id,
                    snapshot,
                    error,
                }))
                .await;
        }
        ClientMsg::List => {
            let ports = access_http::visible_ports(state, grant, show_locked).await;
            let _ = out_tx.send(to_json(ServerMsg::Ports { ports })).await;
        }
        ClientMsg::Open { port, config, req } => {
            // resolved 从 acquire 结果取(单一真相):acquire 内部 canon 一次,
            // 回执口径与实际 map 键恒一致。设备客户端以真名登记 IO,
            // 数据帧(map 键口径)才与登记键一致——别名后缀寻址(如 test::GPS)的 RX 通路。
            // req 原样回带:设备客户端按请求精确配对回执(旧客户端不带,回 None)。
            match state.manager.acquire_canonical(canonical.unwrap_or_else(|| port.clone()), config, session).await {
                Ok(AcquireResult::Opened {
                    config,
                    holders,
                    resolved,
                }) => {
                    let _ = out_tx
                        .send(to_json(ServerMsg::Acquired {
                            port,
                            opened: true,
                            config,
                            holders,
                            sensitive_v1: if grant.secure { state.manager.held_instance(&resolved,session).await }else{None},
                            resolved: Some(resolved),
                            req,
                        }))
                        .await;
                }
                Ok(AcquireResult::Attached {
                    config,
                    holders,
                    resolved,
                }) => {
                    let _ = out_tx
                        .send(to_json(ServerMsg::Acquired {
                            port,
                            opened: false,
                            config,
                            holders,
                            sensitive_v1: if grant.secure { state.manager.held_instance(&resolved,session).await }else{None},
                            resolved: Some(resolved),
                            req,
                        }))
                        .await;
                }
                Err(e) => {
                    // SSH open 失败的分类明细(SerialError::OpenFailed.detail)随回执
                    // 下发——前端据此弹认证重输/指纹确认,而非纯 toast
                    let ssh = match &e {
                        ss_core::SerialError::OpenFailed {
                            detail: Some(json), ..
                        } => crate::ssh::SshOpenError::from_detail(json),
                        _ => None,
                    };
                    let _ = out_tx
                        .send(to_json(ServerMsg::Error {
                            message: e.to_string(),
                            port: Some(port),
                            req,
                            ssh,
                        }))
                        .await;
                }
            }
        }
        ClientMsg::Close { port, req } => match state.manager.release_canonical(canonical.as_deref().unwrap_or(&port), session).await {
            Ok(ReleaseOutcome::Closed) => {
                let _ = out_tx
                    .send(to_json(ServerMsg::Ok {
                        message: "closed".into(),
                        port: Some(port),
                        req,
                    }))
                    .await;
            }
            Ok(ReleaseOutcome::Released { remaining }) => {
                let _ = out_tx
                    .send(to_json(ServerMsg::Ok {
                        message: format!("released ({} holder(s) remaining)", remaining),
                        port: Some(port),
                        req,
                    }))
                    .await;
            }
            Ok(ReleaseOutcome::NotHeld) => {
                let _ = out_tx
                    .send(to_json(ServerMsg::Ok {
                        message: "not held".into(),
                        port: Some(port),
                        req,
                    }))
                    .await;
            }
            // close 幂等:端口已不在册(末位释放/被踢拆除后迟到的 close)回 Ok。
            // 不能回 Error——设备客户端的 fire-and-forget close 不带 req,迟到的
            // Error 会按端口兜底吃掉同端口在途 open 的 pending 回执,毒化重开。
            Err(ss_core::SerialError::NotOpen(_)) => {
                let _ = out_tx
                    .send(to_json(ServerMsg::Ok {
                        message: "already closed".into(),
                        port: Some(port),
                        req,
                    }))
                    .await;
            }
            Err(e) => {
                let _ = out_tx
                    .send(to_json(ServerMsg::Error {
                        message: e.to_string(),
                        port: Some(port),
                        req,
                        ssh: None,
                    }))
                    .await;
            }
        },
        ClientMsg::Write {
            port,
            data,
            encoding,
            req,
        } => {
            let bytes = match encoding.as_str() {
                "hex" => match hex::decode(data.trim()) {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = out_tx
                            .send(to_json(ServerMsg::Error {
                                message: format!("hex 解码失败: {}", e),
                                port: Some(port),
                                req,
                                ssh: None,
                            }))
                            .await;
                        return;
                    }
                },
                "text" => data.into_bytes(),
                other => {
                    let _ = out_tx
                        .send(to_json(ServerMsg::Error {
                            message: format!("不支持的编码: {}", other),
                            port: Some(port),
                            req,
                            ssh: None,
                        }))
                        .await;
                    return;
                }
            };
            // 回执语义 = "已受理"(入队即回):设备客户端的写回执不再等远端 OS 写完
            // (WAN RTT 会把宏/脚本的循环写从 µs 级拖到每条一个 RTT)。真实写结果
            // 异步到达,失败经 Error 事件回报(req 回带,精确配对;此时写者的 pending
            // 已结,仅留痕——失败罕见且断连有统一断开路径兜底)。
            let _ = out_tx
                .send(to_json(ServerMsg::Ok {
                    message: format!("accepted {} bytes", bytes.len()),
                    port: Some(port.clone()),
                    req,
                }))
                .await;
            let manager = state.manager.clone();
            let out_tx2 = out_tx.clone();
            let port_for_err = port.clone();
                if let Err(e) = manager
                    .write_canonical(canonical.unwrap_or_else(|| port_for_err.clone()), bytes::Bytes::from(bytes))
                    .await
                {
                    tracing::warn!("端口 {} 异步写失败: {}", port_for_err, e);
                    let _ = out_tx2
                        .send(to_json(ServerMsg::Error {
                            message: e.to_string(),
                            port: Some(port_for_err),
                            req,
                            ssh: None,
                        }))
                        .await;
                }
        }
        ClientMsg::RunMacro {
            name,
            port,
            r#macro: mac,
            run_id,
        } => {
            let port = canonical.unwrap_or(port);
            // 宏定义由前端持有（本地存储），服务端无状态，只负责在指定端口执行
            let manager = state.manager.clone();
            let out_tx2 = out_tx.clone();
            // 注册停止信号(复用 script_runs 表):StopMacro 时 set flag,宏经 Delay 分段/Expect select! 退出。
            // paused 为占位 flag:宏不感知暂停(Pause/Resume 对宏 run_id 是 no-op,kind 区分后 warn)。
            let abort = Arc::new(AtomicBool::new(false));
            {
                let mut runs = state.script_runs.lock().unwrap();
                if runs.contains_key(&run_id) {
                    return;
                }
                runs.insert(
                run_id.clone(),
                crate::ScriptRun {
                    abort: abort.clone(),
                    paused: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    owner: crate::ScriptOwner::Session(session),
                    kind: crate::ScriptKind::Macro,
                },
            );
            }
            let script_runs = state.script_runs.clone();
            let run_id_for_cleanup = run_id.clone();
            let _ = out_tx
                .send(to_json(ServerMsg::Ok {
                    message: format!("运行宏 {}", name),
                    port: None,
                    req: None,
                }))
                .await;
            tokio::spawn(async move {
                let result = ss_core::run_macro_canonical(&port, &mac, &manager, abort).await;
                script_runs.lock().unwrap().remove(&run_id_for_cleanup);
                let msg = match result {
                    Ok(()) => ServerMsg::MacroResult {
                        run_id,
                        name,
                        success: true,
                        message: "完成".into(),
                    },
                    Err(e) => ServerMsg::MacroResult {
                        run_id,
                        name,
                        success: false,
                        message: e.display_message(),
                    },
                };
                let _ = out_tx2.send(to_json(msg)).await;
            });
        }
        ClientMsg::RunScript {
            name,
            port,
            script,
            args,
            run_id,
        } => {
            // 远程路径强制闸门:服务器默认 0.0.0.0 无认证,脚本执行须显式开启
            if script_restricted || !state
                .enable_scripting
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                let _ = out_tx
                    .send(to_json(ServerMsg::Error {
                        message: "远程脚本执行未启用(settings.json 的 enable_scripting=false)"
                            .into(),
                        port: None,
                        req: None,
                        ssh: None,
                    }))
                    .await;
                return;
            }
            // 并发上限:防远程同时起大量脚本线程(每脚本一个 OS 线程 + QuickJS runtime)DoS。
            // permit 随下方 spawn 闭包结束自动释放。
            let permit = match state.script_semaphore.clone().try_acquire_owned() {
                Ok(p) => p,
                Err(_) => {
                    let _ = out_tx
                        .send(to_json(ServerMsg::Error {
                            message: "脚本执行并发已满,稍后再试".into(),
                            port: None,
                            req: None,
                            ssh: None,
                        }))
                        .await;
                    return;
                }
            };
            // 不预检端口:未开则脚本内 send 返 Some(fail) → JS 包装层 throw "send 失败(端口 X): …",
            // 脚本中断回明确错误(不再静默坑用户)。见 core/script.rs send 闭包 + JS 包装层。
            // 注册停止/暂停信号:StopScript 时 set abort;PauseScript/ResumeScript set/clear paused。
            let abort = Arc::new(AtomicBool::new(false));
            let paused = Arc::new(std::sync::atomic::AtomicBool::new(false));
            {
                let mut runs = state.script_runs.lock().unwrap();
                if runs.contains_key(&run_id) {
                    return;
                }
                runs.insert(
                run_id.clone(),
                crate::ScriptRun {
                    abort: abort.clone(),
                    paused: paused.clone(),
                    owner: crate::ScriptOwner::Session(session),
                    kind: crate::ScriptKind::Script,
                },
            );
            }
            let manager = state.manager.clone();
            let out_tx2 = out_tx.clone();
            let script_runs = state.script_runs.clone();
            let run_id_for_cleanup = run_id.clone();
            let _ = out_tx
                .send(to_json(ServerMsg::Ok {
                    message: format!("运行脚本 {}", name),
                    port: None,
                    req: None,
                }))
                .await;
            tokio::spawn(async move {
                let _permit = permit; // 持有到脚本结束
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
                    // 落盘策略唯一在 script_logs(开关开才 Some);远程 GUI 无服务端目录入口,
                    // 路径不进 WS 协议,仅供服务端侧排查时按目录定位
                    crate::script_logs::log_file_for(&port, Some(&name)),
                    None, // WS 客户端非 MCP 来源,写闸不适用
                )
                .await;
                script_runs.lock().unwrap().remove(&run_id_for_cleanup);
                let msg = match result {
                    Ok(()) => ServerMsg::ScriptResult {
                        run_id,
                        name,
                        success: true,
                        message: "完成".into(),
                    },
                    Err(e) => ServerMsg::ScriptResult {
                        run_id,
                        name,
                        success: false,
                        message: e.display_message(),
                    },
                };
                let _ = out_tx2.send(to_json(msg)).await;
            });
        }
        ClientMsg::StopScript { run_id } => {
            // 锁内取 abort Arc,锁随 block 结束立即释放,再 store/send——避免持 std 锁跨 await(非 Send)
            let abort = {
                state
                    .script_runs
                    .lock()
                    .unwrap()
                    .get(&run_id)
                    .map(|r| r.abort.clone())
            };
            match abort {
                Some(flag) => {
                    flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    let _ = out_tx
                        .send(to_json(ServerMsg::Ok {
                            message: "停止信号已发送".into(),
                            port: None,
                            req: None,
                        }))
                        .await;
                }
                None => {
                    let _ = out_tx
                        .send(to_json(ServerMsg::Ok {
                            message: "脚本已结束或不存在".into(),
                            port: None,
                            req: None,
                        }))
                        .await;
                }
            }
        }
        ClientMsg::PauseScript { run_id } => {
            // 锁内取 paused Arc + kind,锁随 block 结束立即释放,再 store/send——对齐 StopScript 写法。
            let run = {
                state
                    .script_runs
                    .lock()
                    .unwrap()
                    .get(&run_id)
                    .map(|r| (r.paused.clone(), r.kind))
            };
            match run {
                Some((flag, crate::ScriptKind::Script)) => {
                    flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    let _ = out_tx
                        .send(to_json(ServerMsg::Ok {
                            message: "已暂停".into(),
                            port: None,
                            req: None,
                        }))
                        .await;
                }
                // 宏不感知暂停:no-op 回告即可(前端暂停按钮仅脚本卡有,此分支是协议侧防御)。
                Some((_, crate::ScriptKind::Macro)) => {
                    tracing::warn!("pause_script: run_id {} 是宏,宏不支持暂停", run_id);
                    let _ = out_tx
                        .send(to_json(ServerMsg::Ok {
                            message: "宏不支持暂停".into(),
                            port: None,
                            req: None,
                        }))
                        .await;
                }
                None => {
                    let _ = out_tx
                        .send(to_json(ServerMsg::Ok {
                            message: "脚本已结束或不存在".into(),
                            port: None,
                            req: None,
                        }))
                        .await;
                }
            }
        }
        ClientMsg::ResumeScript { run_id } => {
            let run = {
                state
                    .script_runs
                    .lock()
                    .unwrap()
                    .get(&run_id)
                    .map(|r| (r.paused.clone(), r.kind))
            };
            match run {
                Some((flag, crate::ScriptKind::Script)) => {
                    flag.store(false, std::sync::atomic::Ordering::Relaxed);
                    let _ = out_tx
                        .send(to_json(ServerMsg::Ok {
                            message: "已继续".into(),
                            port: None,
                            req: None,
                        }))
                        .await;
                }
                Some((_, crate::ScriptKind::Macro)) => {
                    tracing::warn!("resume_script: run_id {} 是宏,宏不支持暂停", run_id);
                    let _ = out_tx
                        .send(to_json(ServerMsg::Ok {
                            message: "宏不支持暂停".into(),
                            port: None,
                            req: None,
                        }))
                        .await;
                }
                None => {
                    let _ = out_tx
                        .send(to_json(ServerMsg::Ok {
                            message: "脚本已结束或不存在".into(),
                            port: None,
                            req: None,
                        }))
                        .await;
                }
            }
        }
        ClientMsg::StopMacro { run_id } => {
            // 与 StopScript 同表(script_runs):run_id uuid 不区分宏/脚本,abort flag 通用。
            let abort = {
                state
                    .script_runs
                    .lock()
                    .unwrap()
                    .get(&run_id)
                    .map(|r| r.abort.clone())
            };
            match abort {
                Some(flag) => {
                    flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    let _ = out_tx
                        .send(to_json(ServerMsg::Ok {
                            message: "停止信号已发送".into(),
                            port: None,
                            req: None,
                        }))
                        .await;
                }
                None => {
                    let _ = out_tx
                        .send(to_json(ServerMsg::Ok {
                            message: "宏已结束或不存在".into(),
                            port: None,
                            req: None,
                        }))
                        .await;
                }
            }
        }
        ClientMsg::SetAlias { port, alias, req } => {
            // 远端设备的别名转发是同步阻塞 RPC(最长 10s)——包 spawn_blocking,
            // 勿占 runtime worker 线程。回执带 port+req:设备客户端精确配对在途回执
            // (漏带会等满 10s 超时假报错)。
            let st = state.clone();
            let p = canonical.unwrap_or_else(|| port.clone());
            let result =
                tokio::task::spawn_blocking(move || crate::set_alias_and_notify(&st, &p, alias))
                    .await
                    .map_err(|e| format!("join 错误: {}", e))
                    .and_then(|r| r);
            match result {
                Ok(()) => {
                    let _ = out_tx
                        .send(to_json(ServerMsg::Ok {
                            message: "alias set".into(),
                            port: Some(port),
                            req,
                        }))
                        .await;
                }
                Err(e) => {
                    let _ = out_tx
                        .send(to_json(ServerMsg::Error {
                            message: e,
                            port: Some(port),
                            req,
                            ssh: None,
                        }))
                        .await;
                }
            }
        }
        ClientMsg::Version {
            instance_id: req_id,
        } => {
            // 对端自报的 instance_id 不消费——学习是单向的(仅连接发起方为对端
            // 起段名),hub 不为连入方命名。
            // 身份回带按请求闸门:仅设备握手(请求自报了 id)才回带本机实例 id;
            // 浏览器/扫描器等不带 id 的探针拿不到——instance_id 是跨重启永久
            // 身份,不对未认证连接无条件暴露指纹。旧版客户端形态(无字段)→
            // None → 应答同样无此字段(线格式与旧行为零差异)。
            let enable_scripting = !script_restricted && state
                .enable_scripting
                .load(std::sync::atomic::Ordering::Relaxed);
            let _ = out_tx
                .send(to_json(ServerMsg::Version {
                    version: env!("CARGO_PKG_VERSION").into(),
                    enable_scripting,
                    instance_id: req_id.map(|_| state.instance_id.to_string()),
                }))
                .await;
        }
        ClientMsg::GetScriptSkill => {
            let _ = out_tx
                .send(to_json(ServerMsg::ScriptSkill {
                    text: crate::SCRIPT_SKILL.into(),
                }))
                .await;
        }
        ClientMsg::Ping => {
            // 应用层心跳应答：客户端用 ping/pong 探活（应对服务端强杀不发 Close frame）
            let _ = out_tx.send(to_json(ServerMsg::Pong)).await;
        }
        ClientMsg::SshList => {
            let hosts = crate::ssh::managed::summary(state.ssh.registry_snapshot()).into_iter().filter_map(|mut host| {
                if host_blocked(state, grant, &host.id) { return None; }
                if protected {
                    match &mut host.auth {
                        crate::ssh::SshAuthRecord::Password { password } => password.clear(),
                        crate::ssh::SshAuthRecord::Key { key_path } => key_path.clear(),
                        crate::ssh::SshAuthRecord::Agent | crate::ssh::SshAuthRecord::Credential{..} => {}
                    }
                }
                Some(host)
            }).collect();
            let _ = out_tx
                .send(to_json(ServerMsg::SshHosts {
                    hosts,
                }))
                .await;
        }
        ClientMsg::SshSave { hosts } => {
            if protected {
                reject_local_only(out_tx).await;
                return;
            }
            // 全量覆盖:先落盘(失败即不动内存)再同步会话池,成功后广播列表刷新
            match crate::ssh::managed::save(&state.ssh,hosts,false,None) {
                Ok(()) => {
                    let _ = state.meta_bus.send(()); // 端点/别名变化 → 客户端重拉列表
                    let _ = out_tx
                        .send(to_json(ServerMsg::SshHosts {
                            hosts: crate::ssh::managed::summary(state.ssh.registry_snapshot()),
                        }))
                        .await;
                }
                Err(e) => {
                    let _ = out_tx
                        .send(to_json(ServerMsg::Error {
                            message: e,
                            port: None,
                            req: None,
                            ssh: None,
                        }))
                        .await;
                }
            }
        }
        ClientMsg::SshResolve { host_id, request_id } => {
            let host = state.ssh.registry_snapshot().into_iter()
                .find(|h| h.id == host_id && !host_blocked(state, grant, &host_id));
            let ips = match host {
                Some(h) => crate::endpoint::resolved_ips(&h.host).await.unwrap_or_default(),
                None => Vec::new(),
            };
            if grant.current(state) && !host_blocked(state, grant, &host_id) {
                let _ = out_tx.send(to_json(ServerMsg::SshResolved { request_id, ips })).await;
            }
        }
        ClientMsg::SshTest { host_id } => {
            if host_blocked(state, grant, &host_id) {
                let _ = out_tx.send(to_json(ServerMsg::SshTestResult {
                    host_id, ok: false, message: "此连接需要授权".into(), ssh: None,
                })).await;
                return;
            }
            // 直连探测(建连+认证+即拆),不经过会话池;结果带具体失败原因。
            let rec = state
                .ssh
                .registry_snapshot()
                .into_iter()
                .find(|r| r.id == host_id);
            let result = match rec {
                None => Err(crate::ssh::SshOpenError::into_freeform(format!(
                    "未知 SSH 设备: {host_id}"
                ))),
                Some(rec) => crate::ssh::session::test_connection(rec).await,
            };
            match result {
                Ok(()) => {
                    let _ = out_tx
                        .send(to_json(ServerMsg::SshTestResult {
                            host_id,
                            ok: true,
                            message: String::new(),
                            ssh: None,
                        }))
                        .await;
                }
                Err(e) => {
                    let _ = out_tx
                        .send(to_json(ServerMsg::SshTestResult {
                            host_id,
                            ok: false,
                            message: e.message(),
                            ssh: Some(e),
                        }))
                        .await;
                }
            }
        }
        ClientMsg::SshNextInstance { host_id, base } => {
            if host_blocked(state, grant, &host_id) {
                let _ = out_tx.send(to_json(ServerMsg::SshInstance { host_id, name: String::new() })).await;
                return;
            }
            // 以 manager 占有权快照为"已占用"依据:已开实例都在 manager map 里
            let occupied: Vec<String> = state
                .manager
                .snapshot_open_states()
                .await
                .into_iter()
                .map(|p| p.name)
                .collect();
            let name = crate::ssh::next_instance_key(&host_id, &base, &occupied);
            let _ = out_tx
                .send(to_json(ServerMsg::SshInstance { host_id, name }))
                .await;
        }
        ClientMsg::SshTrustHost { host_id } => {
            if protected || host_blocked(state, grant, &host_id)
                || state.ssh.registry_snapshot().iter().any(|r| r.id==host_id &&
                    (matches!(r.auth,crate::ssh::SshAuthRecord::Credential{..}|crate::ssh::SshAuthRecord::Password{..}) ||
                    crate::ssh::vault::sudo_configured(r))) {
                reject_local_only(out_tx).await;
                return;
            }
            // 直连记录指纹(spawn_blocking:block_on + 网络等待,勿占 worker)
            let st = state.clone();
            let result =
                tokio::task::spawn_blocking(move || st.ssh.trust_host_key_blocking(&host_id))
                    .await
                    .map_err(|e| format!("join 错误: {e}"))
                    .and_then(|r| r);
            match result {
                Ok(fp) => {
                    let _ = out_tx
                        .send(to_json(ServerMsg::Ok {
                            message: format!("trusted {fp}"),
                            port: None,
                            req: None,
                        }))
                        .await;
                }
                Err(e) => {
                    let _ = out_tx
                        .send(to_json(ServerMsg::Error {
                            message: e,
                            port: None,
                            req: None,
                            ssh: None,
                        }))
                        .await;
                }
            }
        }
        ClientMsg::Resize { port, cols, rows } => {
            // 仅 SSH 实例消费(PTY window_change);串口端口无尺寸概念,静默成功
            let (dev, rest) = ss_core::split_port_key(canonical.as_deref().unwrap_or(&port));
            if dev != ss_core::LOCAL_DEVICE_ID && state.ssh.has_host(dev) {
                state.ssh.resize_blocking(dev, rest, cols, rows);
            }
            let _ = out_tx
                .send(to_json(ServerMsg::Ok {
                    message: "resized".into(),
                    port: Some(port),
                    req: None,
                }))
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_to_msg_script_log_is_text_json() {
        // 锁定 WS 转发契约:ScriptLog → Text JSON,type=script_log,port 不转发(前端按 run_id 路由)。
        let evt = SerialEvent::ScriptLog {
            run_id: "r1".into(),
            port: "COM5".into(),
            message: "hello world".into(),
        };
        match event_to_msg(&evt).expect("ScriptLog 应转发为 Some") {
            OutFrame::Text(json) => {
                assert!(json.contains(r#""type":"script_log""#), "type 字段: {json}");
                assert!(json.contains(r#""run_id":"r1""#), "run_id: {json}");
                assert!(
                    json.contains(r#""message":"hello world""#),
                    "message: {json}"
                );
                assert!(!json.contains("COM5"), "port 不应转发给前端: {json}");
            }
            OutFrame::Binary(_) => panic!("ScriptLog 应是 Text(JSON),非 Binary"),
        }
    }
}

async fn reject_local_only(out_tx: &mpsc::Sender<OutFrame>) {
    let _ = out_tx.send(to_json(ServerMsg::Error {
        message: "此操作需要在目标设备本机完成".into(),
        port: None, req: None, ssh: None,
    })).await;
}

// Opaque tickets are scoped to one TLS connection. An unused reservation
// releases the physical terminal on cancellation, timeout or disconnect.
struct Reservation {
    port: String,
    instance: u64,
    revision: u64,
    terminal: ss_core::isolation::Terminal,
    created: std::time::Instant,
}
type Reservations = Arc<std::sync::Mutex<std::collections::HashMap<uuid::Uuid, Reservation>>>;

async fn sensitive_frame(
    frame: zeroize::Zeroizing<Vec<u8>>,
    state: &AppState,
    out: &mpsc::Sender<OutFrame>,
    session: SessionId,
    grant: &Grant,
    reservations: Reservations,
) {
    if frame.len() < 39 || frame.len() > 3650 {
        return;
    }
    let req = Some(u64::from_be_bytes(frame[4..12].try_into().unwrap()));
    let instance = u64::from_be_bytes(frame[12..20].try_into().unwrap());
    let ticket = uuid::Uuid::from_slice(&frame[20..36]).unwrap();
    let end = 38 + u16::from_be_bytes(frame[36..38].try_into().unwrap()) as usize;
    if end > frame.len() {
        return;
    }
    let Ok(port) = std::str::from_utf8(&frame[38..end]) else {
        return;
    };
    let result = async {
        if !grant.secure || !grant.current(state) || access_http::blocked_port(state, grant, port) {
            return None;
        }
        if frame.starts_with(b"SSB1") {
            if end != frame.len() || reservations.lock().unwrap().len() >= 32 {
                return None;
            }
            let terminal = state
                .manager
                .isolate_for(port, Some((session, instance)))
                .await?;
            if !terminal.supported() {
                return None;
            }
            let revision = terminal.preview().0;
            let mut map = reservations.lock().unwrap();
            if map.contains_key(&ticket) {
                return None;
            }
            map.insert(
                ticket,
                Reservation {
                    port: port.into(),
                    instance,
                    revision,
                    terminal,
                    created: std::time::Instant::now(),
                },
            );
            return Some(());
        }
        let reserved = reservations.lock().unwrap().remove(&ticket);
        if frame.starts_with(b"SSX1") {
            return Some(());
        }
        let r = reserved?;
        if r.port != port
            || r.instance != instance
            || state.manager.held_instance(port, session).await != Some(instance)
        {
            return None;
        }
        let text = std::str::from_utf8(&frame[end..]).ok()?;
        let raw = text.trim_end_matches(['\r', '\n']);
        let suffix = &text[raw.len()..];
        if !matches!(suffix, "" | "\r" | "\n" | "\r\n") {
            return None;
        }
        let input = ss_credentials::SensitiveInput::new(raw.to_owned()).ok()?;
        if !grant.current(state) || !r.terminal.submit(r.revision, input, !suffix.is_empty()) {
            return None;
        }
        (r.terminal.wait().await == "applied").then_some(())
    }
    .await;
    let port = Some(port.to_owned());
    let msg = if result.is_some() {
        ServerMsg::Ok {
            port,
            req,
            message: "ok".into(),
        }
    } else {
        ServerMsg::Error {
            port,
            req,
            message: "敏感输入未完成".into(),
            ssh: None,
        }
    };
    let _ = out.send(to_json(msg)).await;
}
