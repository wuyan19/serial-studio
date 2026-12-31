//! 串口端口任务：每个串口一个独立异步任务。
//!
//! 核心深模块：读写、错误恢复、优雅关闭全藏在内部，对外接口只有 command_tx。
//! 读到数据时既 publish 到 EventBus（前端），又 push 到 RxBuffer（MCP/宏）。
//!
//! 读/写分离 handle（try_clone）：串口全双工，read/write 各用独立 Mutex 不互斥。
//! 读用持续 blocking 线程（spawn_blocking 内 loop read），避免每次 read 的调度开销
//! 和间隙——对比 terminal-serial 的单线程持续读，延迟更低。

use crate::error::SerialError;
use crate::event_bus::{EventBus, SerialEvent};
use crate::port_io::{PortIo, WriteMode};
use crate::rx_buffer::RxBuffer;
use crate::types::{SerialConfig, SessionId};
use bytes::Bytes;
use std::collections::HashSet;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{AbortHandle, JoinHandle};

/// 发给端口任务的命令。
pub enum PortCommand {
    Reserve(oneshot::Sender<crate::isolation::Lease>),
    Secret(crate::isolation::Lease, zeroize::Zeroizing<String>),
    Write(Bytes, oneshot::Sender<Result<usize, SerialError>>),
    Close(oneshot::Sender<()>),
}

/// 读线程检测到设备断开(read 非 timeout 错误)时,发给 manager drainer 的通知。
/// `instance` 标识端口实例——drainer 仅当 map 中该端口的 instance 与此相等时才判定为
/// "当前实例真断开"(remove + 发 PortDisconnected),借此区分主动关闭(已先 remove)与
/// 断开后重开的同名新实例(不误杀)。
#[derive(Clone)]
pub struct Disconnect {
    pub port: String,
    pub instance: u64,
}

/// 物理层:读线程 + 命令通道(OS 句柄随 port_task 闭包生命周期,run 返回即 drop)。
/// 设备断开时丢弃、reopen 时重建。与逻辑层解耦——拔了只丢物理,保留占有权。
pub struct PhysicalLayer {
    pub join_handle: JoinHandle<()>,
    pub abort_handle: AbortHandle,
    pub command_tx: mpsc::Sender<PortCommand>,
    pub write_mode: WriteMode,
    /// 读线程退出旗标。teardown 的 abort 路径必须显式置位——run() 被 abort 时
    /// 收尾代码(skip),不置位则读线程永循环、端口句柄永不 Drop(远端端口的
    /// ClosePort 发不出 → 远端泄漏;本地口则 OS 句柄不释放)。
    pub quit: Arc<AtomicBool>,
}

/// 端口任务句柄(SerialManager 持有)。逻辑层 + 物理层解耦。
pub struct PortHandle {
    // 逻辑层:设备断开时保留(占有权不丢),reopen 复用
    /// 当前持有本端口的会话集合。空集时端口才真正拆除。
    pub holders: HashSet<SessionId>,
    pub config: SerialConfig,
    pub rx_buffer: Arc<RxBuffer>,
    /// 端口实例标识(每次 open/reopen 单调递增)。drainer 据此判断断开通知是否仍属当前实例,
    /// 区分主动关闭(已先 remove)与断开后重开的同名新实例(不误杀)。
    pub instance: u64,
    /// 设备已断开(读线程退出、OS 句柄 drop),但占有权保留,等 reopen 重建物理层。
    pub disconnected: bool,
    // 物理层:None = 断开(等 reopen);Some = 连接中
    pub physical: Option<PhysicalLayer>,
}

struct StopReader(Arc<AtomicBool>, Option<Box<dyn FnOnce() + Send + Sync>>);

impl Drop for StopReader {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
        if let Some(cancel) = self.1.take() {
            cancel();
        }
    }
}

// 8 参为端口任务管线的一次性装配,聚 struct 只为压参数量得不偿失
#[allow(clippy::too_many_arguments)]
pub async fn run(
    port_name: String,
    port: Box<dyn PortIo>,
    quit: Arc<AtomicBool>,
    mut command_rx: mpsc::Receiver<PortCommand>,
    event_bus: Arc<EventBus>,
    rx_buffer: Arc<RxBuffer>,
    disconnect_tx: mpsc::Sender<Disconnect>,
    instance: u64,
) {
    // PortOpened 由 manager.acquire 在 open/reopen 成功后统一发(事件单所有权归 manager,
    // 与 PortClosed 一致);此处不再发,避免与 manager 双发。
    tracing::info!("端口任务启动: {}", port_name);

    // 读/写分离：try_clone 复制一份给 write，两个独立 Mutex 不互斥。
    let supported = port.supports_sensitive();
    let mode = port.write_mode();
    let stop_reader = StopReader(quit.clone(), port.shutdown_hook());
    let write_port_raw = port.try_clone();
    let read_port = Arc::new(std::sync::Mutex::new(port));
    let write_port = match write_port_raw {
        Ok(c) => {
            tracing::debug!("端口 {} 读写 handle 分离成功", port_name);
            Arc::new(std::sync::Mutex::new(c))
        }
        Err(e) => {
            tracing::warn!(
                "端口 {} try_clone 失败，读写共享 handle（输入可能有延迟）: {}",
                port_name,
                e
            );
            Arc::clone(&read_port)
        }
    };

    // 读：持续 blocking 线程（spawn_blocking 内 loop read），无每次 spawn 的调度间隙。
    // 直接 push + publish（都是同步调用，blocking 线程可直接做）。
    // quit 由调用方(manager)创建并持有于 PhysicalLayer——teardown 的 abort 路径
    // 也要能置位(running 内部创建的话 abort 后无人能触达)。
    let gate = crate::isolation::Gate::new(supported);
    let reader = gate.clone();
    let quit_read = Arc::clone(&quit);
    let port_for_read = Arc::clone(&read_port);
    let event_bus_read = Arc::clone(&event_bus);
    let rx_buffer_read = Arc::clone(&rx_buffer);
    let name_for_read = port_name.clone();
    let disconnect_tx_read = disconnect_tx.clone();
    let instance_read = instance;
    let (wake_reader, wake) = std::sync::mpsc::sync_channel(1);
    let shared_handle = Arc::ptr_eq(&read_port, &write_port);
    enum SerialWrite {
        Write(Bytes, oneshot::Sender<Result<usize, SerialError>>),
        Drain(oneshot::Sender<()>),
    }
    let serial_writer = if mode == WriteMode::LocalSerial && !shared_handle {
        let (tx, mut rx) = mpsc::channel::<SerialWrite>(8);
        let port = write_port.clone();
        let wake = wake_reader.clone();
        let stopped = quit.clone();
        let writer = tokio::task::spawn_blocking(move || {
            while let Some(item) = rx.blocking_recv() {
                let (data, reply) = match item {
                    SerialWrite::Write(data, reply) => (data, reply),
                    SerialWrite::Drain(done) => {
                        let _ = done.send(());
                        continue;
                    }
                };
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                if reply.is_closed() {
                    continue;
                }
                let result = port.lock().unwrap().write_all(&data)
                    .map(|()| data.len())
                    .map_err(|e| SerialError::WriteFailed(e.to_string()));
                let _ = wake.try_send(());
                let _ = reply.send(result);
            }
        });
        Some((tx, writer))
    } else {
        None
    };
    let mut read_handle = tokio::task::spawn_blocking(move || {
        let mut buf = [0u8; 16384];
        let idle = Duration::from_millis(1);
        while !quit_read.load(Ordering::Relaxed) {
            let start = std::time::Instant::now();
            let result = match port_for_read.lock() {
                Ok(mut guard) => guard.read(&mut buf),
                Err(_) => return,
            };
            match result {
                Ok(0) => {
                    let _ = wake.recv_timeout(idle);
                }
                Ok(n) => {
                    let data = reader.receive(&buf[..n]);
                    buf[..n].fill(0);
                    if data.is_empty() { continue; }
                    rx_buffer_read.push(&data);
                    event_bus_read.publish(SerialEvent::DataReceived {
                        port: name_for_read.clone(),
                        data,
                    });
                    if shared_handle {
                        let _ = wake.recv_timeout(idle);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                    if shared_handle || start.elapsed() < idle {
                        let _ = wake.recv_timeout(idle);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    event_bus_read.publish(SerialEvent::Error {
                        port: name_for_read.clone(),
                        message: if reader.sensitive() { "端口读取失败".into() } else { format!("读取错误: {}", e) },
                    });
                    if disconnect_tx_read
                        .try_send(Disconnect {
                            port: name_for_read.clone(),
                            instance: instance_read,
                        })
                        .is_err()
                    {
                        tracing::warn!("端口 {} 断开通知被丢弃", name_for_read);
                    }
                    return;
                }
            }
        }
    });

    // command 循环（主 task）：串口写入串行化，天然单写者。
    // select! 同时等命令与读线程退出——读线程遇设备断开会先 try_send 通知再 return,
    // 其 JoinHandle 完成经 select! 唤醒本循环,使 run() 能结束(否则只在 Close 命令退出,
    // 设备断开时端口变僵尸)。
    let mut close_response: Option<oneshot::Sender<()>> = None;
    let mut receipts = tokio::task::JoinSet::new();
    let mut in_flight = 0usize;
    let mut repeating = Bytes::new();
    let limit = if mode == WriteMode::RepeatedKeys { 8 } else { 32 };
    loop {
        tokio::select! {
            result = receipts.join_next(), if !receipts.is_empty() => {
                match result {
                    Some(Ok(len)) => in_flight -= len,
                    _ => break,
                }
            }
            cmd = command_rx.recv(), if receipts.len() < limit && in_flight < 256 * 1024 => match cmd {
                Some(PortCommand::Reserve(reply)) => {
                    while receipts.join_next().await.is_some() {}
                    in_flight = 0;
                    if let Some((writer, _)) = &serial_writer {
                        let (tx, rx) = oneshot::channel();
                        if writer.send(SerialWrite::Drain(tx)).await.is_err() || rx.await.is_err() {
                            break;
                        }
                    }
                    if let Some(mut lease) = gate.reserve() {
                        let port=write_port.clone();
                        if let Ok(Ok(guard))=tokio::task::spawn_blocking(move||port.lock().unwrap().reserve_sensitive()).await{
                            lease.2=guard;
                            let _ = reply.send(lease);
                        }
                    }
                }
                Some(PortCommand::Secret(lease, data)) => {
                    if !gate.owns(&lease) { continue; }
                    let port = write_port.clone();
                    let stop = quit.clone();
                    tokio::task::spawn_blocking(move || {
                        let mut writer = port.lock().unwrap();
                        if !stop.load(Ordering::Acquire) && lease.begin() {
                            let ok = writer.write_sensitive(data.as_bytes()).is_ok();
                            lease.written(ok);
                        }
                    }).await.ok();
                }
                Some(PortCommand::Write(data, response_tx)) => {
                    if gate.busy() {
                        let _ = response_tx.send(Err(SerialError::WriteFailed("认证隔离中".into())));
                        continue;
                    }
                    if response_tx.is_closed() {
                        continue;
                    }
                    if let Some((writer, _)) = &serial_writer {
                        if writer.send(SerialWrite::Write(data, response_tx)).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    if mode == WriteMode::RepeatedKeys && repeating != data {
                        while receipts.join_next().await.is_some() {}
                        in_flight = 0;
                        if response_tx.is_closed() {
                            continue;
                        }
                        repeating = if mode.pipeline(&data) { data.clone() } else { Bytes::new() };
                    }
                    let pending = if shared_handle || !mode.pipeline(&data) {
                        None
                    } else {
                        write_port.lock().unwrap().submit_write(&data)
                    };
                    if let Some(receipt) = pending {
                        let len = data.len();
                        in_flight += len;
                        receipts.spawn(async move {
                            let response = match tokio::time::timeout(Duration::from_secs(4), receipt).await {
                                Ok(Ok(Ok(()))) => Ok(len),
                                Ok(Ok(Err(e))) => Err(SerialError::WriteFailed(e.to_string())),
                                Ok(Err(_)) => Err(SerialError::WriteFailed("远端写入通道关闭".into())),
                                Err(_) => Err(SerialError::WriteFailed("远端写回执超时".into())),
                            };
                            let _ = response_tx.send(response);
                            len
                        });
                        continue;
                    }
                    let port = Arc::clone(&write_port);
                    let wake = wake_reader.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        port.lock().unwrap().write_all(&data)?;
                        let _ = wake.try_send(());
                        Ok::<_, std::io::Error>(data.len())
                    })
                    .await;
                    let response = match result {
                        Ok(Ok(n)) => Ok(n),
                        Ok(Err(e)) => Err(SerialError::WriteFailed(e.to_string())),
                        Err(_) => Err(SerialError::WriteFailed("写任务取消".into())),
                    };
                    let _ = response_tx.send(response);
                }
                Some(PortCommand::Close(response_tx)) => {
                    tracing::info!("关闭端口: {}", port_name);
                    // 不立即回 response：先让读线程退出、port 释放，否则 close 后立刻重开
                    // 会因读线程仍持有 handle 而端口占用打不开
                    while receipts.join_next().await.is_some() {}
                    close_response = Some(response_tx);
                    break;
                }
                None => break,
            },
            // 读线程退出(设备断开已 try_send 通知 drainer;或 quit 主动关闭)→ 结束 run()
            _ = &mut read_handle => { break; }
        }
    }

    // 等读线程退出、port 释放(Close 路径:读线程仍在 loop,quit 后 100ms 内退)。
    // 但若读线程已自行退出(设备断开 → select! 命中 read_handle;或 command_rx None 路径下
    // 读线程已退),read_handle 已完成——再 await 会 panic(JoinHandle polled after completion)。
    // 故先 is_finished 判断:仅未完成时才 quit + 等。
    if let Some((writer, handle)) = serial_writer {
        if close_response.is_none() {
            quit.store(true, Ordering::Release);
        }
        drop(writer);
        let _ = handle.await;
    }
    drop(stop_reader);
    if !read_handle.is_finished() {
        let _ = wake_reader.try_send(());
        let _ = tokio::time::timeout(Duration::from_millis(500), read_handle).await;
    }

    // 不在此发端口事件:事件单所有权交给 manager——主动关闭由 release/force_close 发
    // PortClosed,设备断开由 drainer 发 PortDisconnected(读线程已 try_send 通知)。
    // 原先这里发 PortClosed 与 manager 重复,现消除双发。
    tracing::info!("端口任务结束: {}", port_name);

    // 读线程已退出、port 已释放，现在才回 close response
    if let Some(tx) = close_response {
        let _ = tx.send(());
    }
}
