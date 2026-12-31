//! 远端设备端口的 PortIo 实现:把"远端 ss 的 WS 通道"适配成 core 的字节流。
//!
//! 断开语义(R2):设备连接断开时 DeviceClient 把全部 RemoteSharedIo 置 closed,
//! read 返回非 TimedOut 错误 → port_task 读循环走 Disconnect 路径 → drainer 标
//! disconnected(占有权保留)→ reopen 重新 acquire 重建。USB 拔插模型映射网络断连。

use std::io;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use ss_core::port_io::WriteMode;
use ss_core::{PortIo, SerialConfig};

use super::{DeviceCommand, WriteReply};
pub(crate) use crate::inbound::SharedIo as RemoteSharedIo;

pub(crate) struct RemotePortIo {
    ticket:Option<uuid::Uuid>,
    instance:Option<u64>,
    shared: Arc<RemoteSharedIo>,
    /// 设备命令通道(与 open 同一通道——写与开关天然保序,close 不走旁路)。
    cmd_tx: tokio::sync::mpsc::UnboundedSender<DeviceCommand>,
    /// 设备共享态(Drop 时查同端口活条目用)。
    inner: std::sync::Arc<super::client::DeviceInner>,
    port: String,
    mode: WriteMode,
}

impl RemotePortIo {
    pub(crate) fn new(
        shared: Arc<RemoteSharedIo>,
        cmd_tx: tokio::sync::mpsc::UnboundedSender<DeviceCommand>,
        inner: std::sync::Arc<super::client::DeviceInner>,
        port: String,
        instance:Option<u64>,
    ) -> Self {
        let mode = if inner.binary_write.load(Ordering::Acquire) {
            WriteMode::Ordered
        } else if inner.numbered_replies.load(Ordering::Acquire) {
            WriteMode::RepeatedKeys
        } else {
            WriteMode::Serial
        };
        Self {
            instance,
            ticket:None,
            mode,
            shared,
            cmd_tx,
            inner,
            port,
        }
    }
}

/// 句柄释放(port_task teardown:manager 末位 release → Close 命令 → run() 返回 →
/// 读写句柄 drop)即通知远端关闭端口。两道防误拆闸门:
/// - **同端口还有其它活句柄**(并发 acquire 的 TOCTOU 输家——远端占有权以 ws 连接为
///   粒度坍缩成一份,输家按"我独占"发 Close 会把赢家的端口拆掉):不发,让渡给最后
///   存活的句柄;
/// - **close_sent 标志**(compare_exchange 裁决,读写双句柄共享同一 Arc):保证同一条
///   逻辑关闭只发一次 ClosePort——此前第二个句柄 drop 会再发一次(幂等无害但与注释
///   相悖),现在从机制上消除。
impl Drop for RemotePortIo {
    fn drop(&mut self) {
        // 还有别的活句柄(非同一 Arc 实例)挂着同端口 → 关闭责任让给它(不动标志)
        let others_alive = {
            let ports = self.inner.ports.lock().unwrap();
            ports.iter().any(|(p, weak)| {
                p == &self.port
                    && match weak.upgrade() {
                        Some(arc) => !std::sync::Arc::ptr_eq(&arc, &self.shared),
                        None => false,
                    }
            })
        };
        if others_alive {
            return;
        }
        // 双句柄只发一次:第一个 drop 的胜出发送,第二个见到标志直接跳过
        if !self.shared.close_sent.swap(true, Ordering::AcqRel) {
            let _ = self.cmd_tx.send(DeviceCommand::ClosePort {
                port: self.port.clone(),
            });
        }
    }
}

impl io::Read for RemotePortIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.shared.read(buf)
    }
}

/// 写回执等待上限。**须短于** manager.write 的外层 5s 超时——同值时外层先报
/// "写超时"而写实际成功(回执随后到达被丢),产生假错误;内层收紧让真实结果先达。
const WRITE_RPC_TIMEOUT: Duration = Duration::from_secs(4);

impl io::Write for RemotePortIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<io::Result<()>>();
        let cmd = DeviceCommand::Write {
            port: self.port.clone(),
            data: buf.to_vec(),
            reply: WriteReply::Blocking(reply_tx),
            owner: Arc::downgrade(&self.shared),
        };
        self.cmd_tx
            .send(cmd)
            .map_err(|_| io::Error::new(io::ErrorKind::ConnectionAborted, "设备连接已断开"))?;
        // 限时等回执:超时视为断连(远端写慢/半开)。std mpsc 才能限时,
        // 保证 spawn_blocking 线程必返回(不依赖 manager.write 的外层超时)。
        match reply_rx.recv_timeout(WRITE_RPC_TIMEOUT) {
            Ok(Ok(())) => Ok(buf.len()),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "远端写回执超时")),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct RemoteReservation {
    ticket: uuid::Uuid,
    port: String,
    instance: u64,
    tx: tokio::sync::mpsc::UnboundedSender<DeviceCommand>,
}
impl Drop for RemoteReservation {
    fn drop(&mut self) {
        let (reply, _) = std::sync::mpsc::channel();
        let _ = self.tx.send(DeviceCommand::Sensitive {
            kind: *b"SSX1",
            ticket: self.ticket,
            port: self.port.clone(),
            instance: self.instance,
            data: Default::default(),
            reply,
        });
    }
}
impl PortIo for RemotePortIo {
    fn reserve_sensitive(&mut self) -> io::Result<Option<Box<dyn Send + Sync>>> {
        if !self.supports_sensitive() {
            return Ok(None);
        }
        let ticket = uuid::Uuid::new_v4();
        let guard = RemoteReservation {
            ticket,
            port: self.port.clone(),
            instance: self.instance.unwrap(),
            tx: self.cmd_tx.clone(),
        };
        let (reply, rx) = std::sync::mpsc::channel();
        self.cmd_tx
            .send(DeviceCommand::Sensitive {
                kind: *b"SSB1",
                ticket,
                port: self.port.clone(),
                instance: guard.instance,
                data: Default::default(),
                reply,
            })
            .map_err(|_| io::ErrorKind::ConnectionAborted)?;
        rx.recv_timeout(Duration::from_millis(1800))
            .map_err(|_| io::ErrorKind::TimedOut)??;
        self.ticket = Some(ticket);
        Ok(Some(Box::new(guard)))
    }
    fn supports_sensitive(&self) -> bool {
        self.inner.dev.secure_port.is_some() && self.instance.is_some()
    }
    fn write_sensitive(&mut self, bytes: &[u8]) -> io::Result<()> {
        if !self.supports_sensitive() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let (reply, rx) = std::sync::mpsc::channel();
        self.cmd_tx
            .send(DeviceCommand::Sensitive {
                kind: *b"SSI1",
                ticket: self.ticket.take().ok_or(io::ErrorKind::PermissionDenied)?,
                port: self.port.clone(),
                instance: self.instance.unwrap(),
                data: zeroize::Zeroizing::new(bytes.to_vec()),
                reply,
            })
            .map_err(|_| io::ErrorKind::ConnectionAborted)?;
        rx.recv_timeout(Duration::from_secs(10))
            .map_err(|_| io::ErrorKind::TimedOut)?
    }
    fn write_mode(&self) -> WriteMode {
        self.mode
    }

    fn submit_write(&self, data: &[u8]) -> Option<tokio::sync::oneshot::Receiver<io::Result<()>>> {
        if !self.mode.pipeline(data) {
            return None;
        }
        let (reply, rx) = tokio::sync::oneshot::channel();
        let _ = self.cmd_tx.send(DeviceCommand::Write {
            port: self.port.clone(),
            data: data.to_vec(),
            reply: WriteReply::Async(reply),
            owner: Arc::downgrade(&self.shared),
        });
        Some(rx)
    }

    fn try_clone(&self) -> io::Result<Box<dyn PortIo>> {
        // 克隆共享同一 Arc 与命令通道:读句柄只读、写句柄只写,两句柄见同一底层流
        Ok(Box::new(RemotePortIo {
            mode: self.mode,
            instance: self.instance,
            ticket: None,
            shared: Arc::clone(&self.shared),
            cmd_tx: self.cmd_tx.clone(),
            inner: std::sync::Arc::clone(&self.inner),
            port: self.port.clone(),
        }))
    }
}

/// 从配置取读超时(阻塞读的 TimedOut 周期)。
pub(crate) fn read_timeout_of(config: &SerialConfig) -> Duration {
    let ms = config.timeout_ms.clamp(10, 1000);
    Duration::from_millis(ms)
}
