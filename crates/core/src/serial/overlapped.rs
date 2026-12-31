//! 同一个异步 COM 句柄，读写线程各自等待独立的完成事件。
use super::{DataBits, FlowControl, Parity, PortIo, SerialConfig, StopBits};
use crate::port_io::WriteMode;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::{
    Devices::Communication::*,
    Foundation::{ERROR_IO_PENDING, ERROR_OPERATION_ABORTED},
    Storage::FileSystem::{ReadFile, WriteFile, FILE_FLAG_OVERLAPPED},
    System::{
        Threading::CreateEventW,
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
    },
};

fn open_file(path: &str) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OVERLAPPED)
        .open(path)
}

pub(super) fn open(name: &str, config: &SerialConfig) -> io::Result<Box<dyn PortIo>> {
    let path = if name.starts_with('\\') {
        name.to_owned()
    } else {
        format!(r"\\.\{name}")
    };
    let file = open_file(&path)?;
    let handle = file.as_raw_handle();
    let mut dcb = DCB {
        DCBlength: size_of::<DCB>() as u32,
        ..Default::default()
    };
    // SAFETY: file 在配置期间独占句柄，DCB 已初始化并设置长度。
    if unsafe { GetCommState(handle, &mut dcb) } == 0 {
        return Err(io::Error::last_os_error());
    }
    configure(&mut dcb, config);
    let timeouts = timeouts(config.timeout_ms);
    // SAFETY: 两个配置结构在同步调用期间有效。
    if unsafe { SetCommState(handle, &dcb) } == 0
        || unsafe { SetCommTimeouts(handle, &timeouts) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(Box::new(Port::new(file)?))
}

fn configure(dcb: &mut DCB, config: &SerialConfig) {
    dcb.BaudRate = config.baud_rate;
    dcb.ByteSize = match config.data_bits {
        DataBits::Five => 5,
        DataBits::Six => 6,
        DataBits::Seven => 7,
        DataBits::Eight => 8,
    };
    dcb.StopBits = match config.stop_bits {
        StopBits::One => ONESTOPBIT,
        StopBits::Two => TWOSTOPBITS,
    };
    dcb.Parity = match config.parity {
        Parity::None => NOPARITY,
        Parity::Even => EVENPARITY,
        Parity::Odd => ODDPARITY,
    };
    // 与 serialport 的 Windows 初始化一致：保留驱动的 XON/XOFF 水位和
    // fTXContinueOnXoff，关闭 DTR、空字节过滤、出错中止和 DSR 流控。
    const BINARY: u32 = 1;
    const PARITY: u32 = 1 << 1;
    const CTS: u32 = 1 << 2;
    const CONTINUE_ON_XOFF: u32 = 1 << 7;
    const OUT_X: u32 = 1 << 8;
    const IN_X: u32 = 1 << 9;
    const RTS_ENABLE: u32 = 1 << 12;
    dcb._bitfield = BINARY | (dcb._bitfield & CONTINUE_ON_XOFF);
    if config.parity != Parity::None {
        dcb._bitfield |= PARITY;
    }
    dcb._bitfield |= match config.flow_control {
        FlowControl::None => 0,
        FlowControl::Software => OUT_X | IN_X,
        FlowControl::Hardware => CTS | RTS_ENABLE,
    };
    dcb.XonChar = 17;
    dcb.XoffChar = 19;
    dcb.ErrorChar = 0;
    dcb.EofChar = 26;
}

fn timeouts(ms: u64) -> COMMTIMEOUTS {
    // 有数据立即返回，否则等首字节或配置的超时；零超时只取现有数据。
    let ms = ms.min(u64::from(u32::MAX - 1)) as u32;
    COMMTIMEOUTS {
        ReadIntervalTimeout: u32::MAX,
        ReadTotalTimeoutMultiplier: if ms == 0 { 0 } else { u32::MAX },
        ReadTotalTimeoutConstant: ms,
        WriteTotalTimeoutMultiplier: 0,
        WriteTotalTimeoutConstant: ms,
    }
}

struct Shared {
    file: File,
    // 只保护提交与取消之间的竞态，不在等待完成时持锁。
    stopped: Mutex<bool>,
    #[cfg(test)]
    pending: std::sync::atomic::AtomicBool,
}

struct Port {
    shared: Arc<Shared>,
    event: OwnedHandle,
}

impl Port {
    fn new(file: File) -> io::Result<Self> {
        Self::with_shared(Arc::new(Shared {
            file,
            stopped: Mutex::new(false),
            #[cfg(test)]
            pending: false.into(),
        }))
    }

    fn with_shared(shared: Arc<Shared>) -> io::Result<Self> {
        // SAFETY: 创建未命名、手动重置事件，成功后所有权移入 OwnedHandle。
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            shared,
            event: unsafe { OwnedHandle::from_raw_handle(event) },
        })
    }

    fn transfer(&mut self, op: Operation<'_>) -> io::Result<usize> {
        let handle = self.shared.file.as_raw_handle();
        let mut ov = OVERLAPPED {
            hEvent: self.event.as_raw_handle(),
            ..Default::default()
        };
        let ov = &raw mut ov;
        let stopped = self.shared.stopped.lock().unwrap();
        if *stopped {
            return Err(io::ErrorKind::Interrupted.into());
        }
        // SAFETY: 每个 Port 独占一个事件，同一时刻只发起一次操作。
        // 不移动 OVERLAPPED，不释放缓冲区，取消也必须等到完成后才返回。
        let ok = unsafe {
            match op {
                Operation::Read(buf) => ReadFile(
                    handle,
                    buf.as_mut_ptr(),
                    buf.len().min(u32::MAX as usize) as u32,
                    null_mut(),
                    ov,
                ),
                Operation::Write(buf) => WriteFile(
                    handle,
                    buf.as_ptr(),
                    buf.len().min(u32::MAX as usize) as u32,
                    null_mut(),
                    ov,
                ),
            }
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(error);
            }
        }
        #[cfg(test)]
        self.shared
            .pending
            .store(ok == 0, std::sync::atomic::Ordering::Release);
        drop(stopped);
        let mut count = 0;
        // SAFETY: 句柄、事件和操作存储仍然有效。同步完成也取实际字节数。
        if unsafe { GetOverlappedResult(handle, ov, &mut count, 1) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32)
                && *self.shared.stopped.lock().unwrap()
            {
                return Err(io::ErrorKind::Interrupted.into());
            }
            return Err(error);
        }
        Ok(count as usize)
    }
}

enum Operation<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

impl Read for Port {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match self.transfer(Operation::Read(buf))? {
            0 => Err(io::ErrorKind::TimedOut.into()),
            n => Ok(n),
        }
    }
}

impl Write for Port {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.transfer(Operation::Write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.shared.file.sync_all()
    }
}

impl PortIo for Port {
    fn try_clone(&self) -> io::Result<Box<dyn PortIo>> {
        Ok(Box::new(Self::with_shared(self.shared.clone())?))
    }

    fn write_mode(&self) -> WriteMode {
        WriteMode::LocalSerial
    }
    fn supports_sensitive(&self) -> bool {
        true
    }
    fn write_sensitive(&mut self, data: &[u8]) -> io::Result<()> {
        self.write_all(data)
    }

    fn shutdown_hook(&self) -> Option<Box<dyn FnOnce() + Send + Sync>> {
        let shared = self.shared.clone();
        Some(Box::new(move || {
            let mut stopped = shared.stopped.lock().unwrap();
            *stopped = true;
            // SAFETY: 仅取消当前实例的操作。没有挂起请求时允许返回 ERROR_NOT_FOUND。
            unsafe {
                CancelIoEx(shared.file.as_raw_handle(), null());
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        thread,
        time::{Duration, Instant},
    };
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE, Storage::FileSystem::PIPE_ACCESS_DUPLEX,
        System::Pipes::CreateNamedPipeW,
    };

    fn pair() -> (File, Port) {
        static ID: AtomicUsize = AtomicUsize::new(0);
        let path = format!(
            r"\\.\pipe\ss-overlapped-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        );
        let name: Vec<_> = path.encode_utf16().chain([0]).collect();
        // SAFETY: 名称以零结尾，服务端同步，客户端走与 COM 口相同的打开路径。
        let raw = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                0,
                1,
                4096,
                4096,
                0,
                null(),
            )
        };
        assert_ne!(raw, INVALID_HANDLE_VALUE);
        let peer = unsafe { File::from_raw_handle(raw) };
        (peer, Port::new(open_file(&path).unwrap()).unwrap())
    }

    fn wait_pending(shared: &Shared) {
        let start = Instant::now();
        while !shared.pending.load(Ordering::Acquire) {
            assert!(start.elapsed() < Duration::from_secs(2));
            thread::yield_now();
        }
    }

    #[test]
    fn writes_while_read_pending_and_reuses_events() {
        let (mut peer, mut port) = pair();
        let mut writer = port.try_clone().unwrap();
        let shared = port.shared.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = thread::spawn(move || {
            let mut data = [0; 3];
            port.read_exact(&mut data).unwrap();
            (port, data)
        });
        wait_pending(&shared);
        let sender = thread::spawn(move || {
            writer.write_all(b"ab").unwrap();
            writer.write_sensitive(b"c").unwrap();
            tx.send(()).unwrap();
        });
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        sender.join().unwrap();
        let mut data = [0; 3];
        peer.read_exact(&mut data).unwrap();
        assert_eq!(&data, b"abc");
        peer.write_all(b"xyz").unwrap();
        let (mut port, data) = reader.join().unwrap();
        assert_eq!(&data, b"xyz");
        peer.write_all(b"123").unwrap();
        let mut next = [0; 3];
        port.read_exact(&mut next).unwrap();
        assert_eq!(&next, b"123");
    }

    #[test]
    fn shutdown_cancels_pending_read_and_prevents_resubmission() {
        let (_peer, mut port) = pair();
        let shared = port.shared.clone();
        let cancel = port.shutdown_hook().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = thread::spawn(move || {
            for _ in 0..2 {
                tx.send(port.read(&mut [0]).unwrap_err().kind()).unwrap();
            }
        });
        wait_pending(&shared);
        cancel();
        for _ in 0..2 {
            assert_eq!(
                rx.recv_timeout(Duration::from_secs(2)).unwrap(),
                io::ErrorKind::Interrupted
            );
        }
        reader.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn manager_echo_and_close_with_pending_read() {
        use crate::{EventBus, PortOpener, SerialError, SerialEvent, SerialManager, SessionId};

        struct Opener(Mutex<Option<Port>>);
        impl PortOpener for Opener {
            fn open(&self, _: &str, _: &SerialConfig) -> Result<Box<dyn PortIo>, SerialError> {
                Ok(Box::new(self.0.lock().unwrap().take().unwrap()))
            }
        }

        let (mut peer, port) = pair();
        let shared = port.shared.clone();
        let bus = Arc::new(EventBus::new(256));
        let mut events = bus.subscribe();
        let manager = SerialManager::new(bus, Arc::new(Opener(Mutex::new(Some(port)))));
        let session = SessionId::next();
        manager
            .acquire("pipe".into(), SerialConfig::default(), session)
            .await
            .unwrap();
        wait_pending(&shared);
        let echo = thread::spawn(move || {
            let mut byte = [0];
            for _ in 0..200 {
                peer.read_exact(&mut byte).unwrap();
                peer.write_all(&byte).unwrap();
            }
            peer
        });
        let mut samples = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            for byte in 0..200u8 {
                let start = Instant::now();
                manager
                    .write("pipe".into(), vec![byte].into())
                    .await
                    .unwrap();
                loop {
                    if let SerialEvent::DataReceived { data, .. } = events.recv().await.unwrap() {
                        assert_eq!(data, [byte]);
                        samples.push(start.elapsed().as_micros());
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();
        let _peer = echo.join().unwrap();
        wait_pending(&shared);
        manager.release("pipe", session).await.unwrap();
        assert!(*shared.stopped.lock().unwrap());
        assert_eq!(Arc::strong_count(&shared), 1);
        samples.sort_unstable();
        println!(
            "Windows pipe echo us p50={} p95={} p99={}",
            samples[99], samples[189], samples[197]
        );
    }

    #[test]
    fn serial_settings_preserve_binary_data_and_flow_control() {
        let mut dcb = DCB {
            _bitfield: u32::MAX,
            ..Default::default()
        };
        let mut config = SerialConfig::default();
        configure(&mut dcb, &config);
        assert_eq!(
            (dcb.BaudRate, dcb.ByteSize, dcb.Parity, dcb.StopBits),
            (115200, 8, NOPARITY, ONESTOPBIT)
        );
        assert_eq!(dcb._bitfield, 0x81);
        config.flow_control = FlowControl::Hardware;
        config.parity = Parity::Even;
        config.stop_bits = StopBits::Two;
        config.data_bits = DataBits::Seven;
        configure(&mut dcb, &config);
        assert_eq!(
            (dcb.ByteSize, dcb.Parity, dcb.StopBits),
            (7, EVENPARITY, TWOSTOPBITS)
        );
        assert_eq!(dcb._bitfield, 0x1087);
        config.flow_control = FlowControl::Software;
        configure(&mut dcb, &config);
        assert_eq!(dcb._bitfield, 0x383);
        assert_eq!((dcb.XonChar, dcb.XoffChar), (17, 19));
        assert_eq!(timeouts(0).ReadTotalTimeoutMultiplier, 0);
        assert_eq!(timeouts(100).ReadTotalTimeoutConstant, 100);
        assert_eq!(timeouts(u64::MAX).WriteTotalTimeoutConstant, u32::MAX - 1);
    }
}
