//! 系统凭据库后端。对外只有 put/read/remove 三个同步函数,`key` 即条目键
//! (`SerialStudio/credentials/{uuid}` 等),由调用方保证合法。
//!
//! | 平台 | 后端 | 落点 |
//! |---|---|---|
//! | Windows | Credential Manager(`Cred*W`) | 普通凭据,TargetName=key |
//! | macOS | 钥匙串(Security framework) | 通用密码:名称 `Serial Studio`、账户=key |
//! | Linux | Secret Service(D-Bus,gnome-keyring / KWallet) | 默认密钥环,属性 `serial-studio:key`=key |
//!
//! 各平台的持久化语义一致(跨登录会话、仅当前系统账户可解)。Linux 与 macOS 没有
//! 「仅本次登录会话」的等价物,`transient` 只在 Windows 生效。
//! 非 Windows 平台在 Windows 开发机上只能交叉 type-check,见 CLAUDE.md。

use zeroize::Zeroizing;
const UNAVAILABLE: &str = "凭据不存在或系统凭据库不可用";

/// 库里取回的字节转成受清零保护的字符串;非 UTF-8 得 None(视为不存在/损坏,不回传原文)。
/// 先校验再拷贝:`String::from_utf8` 失败时会把原始字节原样还回来,那份副本不受清零保护。
fn decode(bytes: &[u8]) -> Option<Zeroizing<String>> {
    std::str::from_utf8(bytes)
        .ok()
        .map(|s| Zeroizing::new(s.to_owned()))
}

#[cfg(windows)]
mod backend {
    use super::*;
    use windows_sys::Win32::Security::Credentials::*;
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }
    pub fn put(key: &str, value: &str, transient: bool) -> Result<(), String> {
        let mut name = wide(key);
        let mut user = wide("Serial Studio");
        let mut blob = Zeroizing::new(value.as_bytes().to_vec());
        let cred = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            Persist: if transient {
                CRED_PERSIST_SESSION
            } else {
                CRED_PERSIST_LOCAL_MACHINE
            },
            TargetName: name.as_mut_ptr(),
            UserName: user.as_mut_ptr(),
            CredentialBlob: blob.as_mut_ptr(),
            CredentialBlobSize: blob.len() as u32,
            ..Default::default()
        };
        // All buffers outlive the synchronous call.
        if unsafe { CredWriteW(&cred, 0) } == 0 {
            Err(UNAVAILABLE.into())
        } else {
            Ok(())
        }
    }
    pub fn read(key: &str) -> Result<Zeroizing<String>, String> {
        optional(key)?.ok_or_else(|| UNAVAILABLE.into())
    }
    fn optional(key: &str) -> Result<Option<Zeroizing<String>>, String> {
        use zeroize::Zeroize;
        let mut ptr = std::ptr::null_mut();
        // CredRead owns a single allocation including the blob. Copy before freeing.
        unsafe {
            if CredReadW(wide(key).as_ptr(), CRED_TYPE_GENERIC, 0, &mut ptr) == 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(1168) {
                    return Ok(None);
                }
                return Err(UNAVAILABLE.into());
            }
            let c = &*ptr;
            let value = if c.CredentialBlobSize == 0 || c.CredentialBlob.is_null() {
                None
            } else {
                let bytes =
                    std::slice::from_raw_parts_mut(c.CredentialBlob, c.CredentialBlobSize as usize);
                let value = decode(bytes);
                bytes.zeroize();
                Some(value)
            };
            CredFree(ptr.cast());
            value.ok_or_else(|| UNAVAILABLE.into())
        }
    }
    pub fn remove(key: &str) -> Result<(), String> {
        if unsafe { CredDeleteW(wide(key).as_ptr(), CRED_TYPE_GENERIC, 0) } != 0
            || std::io::Error::last_os_error().raw_os_error() == Some(1168)
        {
            Ok(())
        } else {
            Err(UNAVAILABLE.into())
        }
    }
}
/// macOS 登录钥匙串。创建条目的应用自动进入该条目的访问控制列表;应用升级后
/// 签名(ad-hoc,每版不同)对不上,系统会就每条密码弹一次「允许访问钥匙串」,
/// 这是平台行为——稳定签名(Developer ID)才能消除,代码层无法绕过。
/// 弹窗期间调用阻塞到用户应答,与 Windows 的即时返回不同。
#[cfg(target_os = "macos")]
mod backend {
    use super::*;
    use security_framework::base::Error;
    use security_framework::passwords::{
        delete_generic_password, get_generic_password, set_generic_password,
    };

    /// 「钥匙串访问」里显示的条目名(通用密码由 名称 + 账户 定位)
    const SERVICE: &str = "Serial Studio";
    /// `errSecItemNotFound`:钥匙串里没有这条记录
    const NOT_FOUND: i32 = -25300;

    pub fn put(key: &str, value: &str, _: bool) -> Result<(), String> {
        set_generic_password(SERVICE, key, value.as_bytes()).map_err(describe)
    }
    pub fn read(key: &str) -> Result<Zeroizing<String>, String> {
        let bytes = Zeroizing::new(get_generic_password(SERVICE, key).map_err(describe)?);
        decode(&bytes).ok_or_else(|| UNAVAILABLE.into())
    }
    /// 条目不存在视为成功:删除必须幂等(与 Windows 的 1168 分支对齐)。
    pub fn remove(key: &str) -> Result<(), String> {
        match delete_generic_password(SERVICE, key) {
            Err(e) if e.code() != NOT_FOUND => Err(describe(e)),
            _ => Ok(()),
        }
    }
    fn describe(e: Error) -> String {
        format!("{UNAVAILABLE}({e})")
    }
}

/// Linux Secret Service。D-Bus 阻塞 API 不能在调用方线程上直接用:调用点多数在
/// tokio 运行时内(MCP handler、Tauri async command),zbus 的 tokio 特性下会 panic,
/// 且密钥环锁定时「解锁提示框」会无限期阻塞 worker。因此所有 D-Bus 调用收敛到
/// 一条专用线程(不在任何运行时内),同步 API 经通道转发。
#[cfg(target_os = "linux")]
mod backend {
    use super::*;
    use secret_service::EncryptionType;
    use secret_service::blocking::SecretService;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, SendError, SyncSender};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    /// Secret Service 以属性寻址;属性名带命名空间,避免与其他程序的条目撞车
    const ATTRIBUTE: &str = "serial-studio:key";
    /// 没有密钥库守护进程或 D-Bus 会话总线——无桌面 / headless 的常见形态
    const NO_SERVICE: &str = "未找到 Secret Service 密钥库(gnome-keyring / KWallet)或 D-Bus 会话总线";
    /// 解锁提示框可能一直无人应答(守护进程在跑但没有提示 UI),到期后放弃,
    /// 不让调用方(往往还握着交互请求表的锁)永久挂起
    const TIMEOUT: Duration = Duration::from_secs(120);
    const TIMED_OUT: &str = "等待系统密钥库解锁超时";
    /// Secret Service 规范定义的错误名:加密会话在守护进程那边已不存在
    const NO_SESSION: &str = "org.freedesktop.Secret.Error.NoSession";

    enum Op {
        Put(String, Zeroizing<String>),
        Read(String),
        Remove(String),
    }
    struct Request {
        op: Op,
        /// 调用方已超时放弃:解锁框迟到的应答不得再触发写入,否则会留下界面上
        /// 看不见(索引里没有)的孤儿密码
        cancelled: Arc<AtomicBool>,
        reply: SyncSender<Result<Option<Zeroizing<String>>, String>>,
    }

    pub fn put(key: &str, value: &str, _: bool) -> Result<(), String> {
        submit(Op::Put(key.into(), Zeroizing::new(value.into())))
            .map(drop)
    }
    pub fn read(key: &str) -> Result<Zeroizing<String>, String> {
        submit(Op::Read(key.into()))?.ok_or_else(|| UNAVAILABLE.into())
    }
    pub fn remove(key: &str) -> Result<(), String> {
        submit(Op::Remove(key.into())).map(drop)
    }

    fn submit(op: Op) -> Result<Option<Zeroizing<String>>, String> {
        let (reply, rx) = mpsc::sync_channel(0);
        let cancelled = Arc::new(AtomicBool::new(false));
        dispatch(Request {
            op,
            cancelled: cancelled.clone(),
            reply,
        })?;
        match rx.recv_timeout(TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                cancelled.store(true, Ordering::Relaxed);
                Err(TIMED_OUT.into())
            }
            // 服务线程在回话前退出(依赖库内部 panic)
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(UNAVAILABLE.into()),
        }
    }

    static CHANNEL: Mutex<Option<mpsc::Sender<Request>>> = Mutex::new(None);

    /// 全程持锁,保证「探活 → 重拉 → 重发」对并发调用方是原子的。
    fn dispatch(request: Request) -> Result<(), String> {
        let mut channel = CHANNEL.lock().unwrap_or_else(PoisonError::into_inner);
        let request = match channel.as_ref() {
            Some(tx) => match tx.send(request) {
                Ok(()) => return Ok(()),
                // 服务线程已退出:带着请求重拉一条
                Err(SendError(request)) => request,
            },
            None => request,
        };
        let tx = spawn()?;
        tx.send(request).map_err(|_| UNAVAILABLE.to_owned())?;
        *channel = Some(tx);
        Ok(())
    }

    fn spawn() -> Result<mpsc::Sender<Request>, String> {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("ss-vault".into())
            .spawn(move || {
                // 连接与加密会话复用;失败即丢弃。会话失效类错误当场重连重试,其余下次调用再连
                let mut service: Option<SecretService<'static>> = None;
                for Request {
                    op,
                    cancelled,
                    reply,
                } in rx
                {
                    let _ = reply.send(run(&mut service, &op, &cancelled));
                }
            })
            .map(|_| tx)
            .map_err(|e| format!("{UNAVAILABLE}({e})"))
    }

    type Stored = Option<Zeroizing<String>>;

    /// 错误文案,以及它是否属于「连接/会话已失效」——这类错误重连即可恢复。
    struct Failure {
        message: String,
        stale: bool,
    }
    impl Failure {
        fn new(message: impl Into<String>) -> Self {
            Self {
                message: message.into(),
                stale: false,
            }
        }
    }

    fn run(
        service: &mut Option<SecretService<'static>>,
        op: &Op,
        cancelled: &AtomicBool,
    ) -> Result<Stored, String> {
        for retry in [true, false] {
            if service.is_none() {
                *service = Some(
                    SecretService::connect(EncryptionType::Dh)
                        .map_err(|e| with_detail(NO_SERVICE, e).message)?,
                );
            }
            match execute(service.as_ref().expect("just connected"), op, cancelled) {
                Ok(value) => return Ok(value),
                Err(failure) => {
                    *service = None;
                    if !retry || !failure.stale {
                        return Err(failure.message);
                    }
                }
            }
        }
        unreachable!("两次尝试必有一次返回")
    }

    fn execute(
        ss: &SecretService<'_>,
        op: &Op,
        cancelled: &AtomicBool,
    ) -> Result<Stored, Failure> {
        match op {
            Op::Put(key, value) => put_in(ss, key, value, cancelled),
            Op::Read(key) => read_in(ss, key),
            Op::Remove(key) => remove_in(ss, key, cancelled),
        }
    }

    fn lookup(key: &str) -> HashMap<&str, &str> {
        HashMap::from([(ATTRIBUTE, key)])
    }
    fn check(cancelled: &AtomicBool) -> Result<(), Failure> {
        if cancelled.load(Ordering::Relaxed) {
            Err(Failure::new(TIMED_OUT))
        } else {
            Ok(())
        }
    }

    /// 连接阶段的任何失败(没有总线、名字无人持有、OpenSession 被拒)都意味着够不着密钥库。
    /// zbus 的连接错误变体随版本变动,所以不按变体归类,直接按「发生在连接阶段」归类。
    fn with_detail(prefix: &str, error: impl std::fmt::Display) -> Failure {
        Failure::new(format!("{prefix}({error})"))
    }
    fn describe(error: secret_service::Error) -> Failure {
        use secret_service::Error as E;
        use zbus::Error as Z;
        match error {
            E::Unavailable => Failure::new(NO_SERVICE),
            E::Prompt => Failure::new("已取消系统密钥库解锁"),
            // 守护进程重启后缓存的加密会话作废(总线连接本身还活着);总线 IO 断开同理
            E::Zbus(Z::MethodError(ref name, ..)) if name.as_str() == NO_SESSION => stale(error),
            E::Zbus(Z::InputOutput(_)) => stale(error),
            other => with_detail(UNAVAILABLE, other),
        }
    }
    fn stale(error: impl std::fmt::Display) -> Failure {
        Failure {
            message: format!("{UNAVAILABLE}({error})"),
            stale: true,
        }
    }

    /// 写入默认密钥环。唯一可能长时间等待的步骤是「密钥环锁定 → 系统解锁框」,
    /// 排在写入之前:超时放弃时尚未落盘,不会出现「报了失败但密码已写入」。
    fn put_in(
        ss: &SecretService<'_>,
        key: &str,
        value: &str,
        cancelled: &AtomicBool,
    ) -> Result<Stored, Failure> {
        let collection = ss.get_default_collection().map_err(describe)?;
        if collection.is_locked().map_err(describe)? {
            collection.unlock().map_err(describe)?;
            check(cancelled)?;
        }
        // replace:同属性条目整体替换,put 即 upsert(换密码)
        collection
            .create_item(key, lookup(key), value.as_bytes(), true, "text/plain")
            .map_err(describe)?;
        Ok(None)
    }

    fn read_in(ss: &SecretService<'_>, key: &str) -> Result<Stored, Failure> {
        // 服务级搜索不要求解锁:未命中时不必弹解锁框
        let found = ss.search_items(lookup(key)).map_err(describe)?;
        let item = match (found.unlocked.first(), found.locked.first()) {
            (Some(item), _) => item,
            (None, Some(item)) => {
                item.unlock().map_err(describe)?;
                item
            }
            (None, None) => return Ok(None),
        };
        let bytes = Zeroizing::new(item.get_secret().map_err(describe)?);
        Ok(decode(&bytes))
    }

    /// 未命中视为成功:删除必须幂等(与 Windows 的 1168 分支对齐)。
    fn remove_in(
        ss: &SecretService<'_>,
        key: &str,
        cancelled: &AtomicBool,
    ) -> Result<Stored, Failure> {
        let found = ss.search_items(lookup(key)).map_err(describe)?;
        for item in &found.locked {
            item.unlock().map_err(describe)?;
        }
        check(cancelled)?;
        for item in found.unlocked.iter().chain(&found.locked) {
            item.delete().map_err(describe)?;
        }
        Ok(None)
    }
}

/// 尚未接入系统凭据库的平台:明确失败,不落盘、不降级为明文。
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod backend {
    use super::*;
    pub fn read(_: &str) -> Result<Zeroizing<String>, String> {
        Err(UNAVAILABLE.into())
    }
    pub fn put(_: &str, _: &str, _: bool) -> Result<(), String> {
        Err(UNAVAILABLE.into())
    }
    pub fn remove(_: &str) -> Result<(), String> {
        Err(UNAVAILABLE.into())
    }
}

pub use backend::{put, read, remove};

/// 真实系统凭据库的往返测试(Windows 凭据管理器 / macOS 钥匙串 / Linux Secret Service)。
#[cfg(all(test, any(windows, target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        round_trip_body();
    }

    /// 生产调用点都在 tokio 运行时线程上(MCP handler、Tauri async command):
    /// 专用线程保证这种上下文下同样可用,不会撞上 zbus 阻塞 API 的运行时限制。
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn round_trip_inside_async_runtime() {
        tokio::task::spawn_blocking(round_trip_body).await.unwrap();
    }

    fn round_trip_body() {
        // Linux:没有会话总线可用时(无桌面的 CI、headless)不存在密钥库——环境限制而非缺陷
        #[cfg(target_os = "linux")]
        if no_session_bus() {
            eprintln!("跳过:没有 D-Bus 会话总线");
            return;
        }

        let key = format!("SerialStudio/test/{}", uuid::Uuid::new_v4());
        assert!(read(&key).is_err());
        put(&key, "p@ss\u{1F512}word", false).unwrap();
        assert_eq!(read(&key).unwrap().as_str(), "p@ss\u{1F512}word");
        // 重复 put = 换密码(upsert),不产生第二条
        put(&key, "rotated", false).unwrap();
        assert_eq!(read(&key).unwrap().as_str(), "rotated");
        remove(&key).unwrap();
        assert!(read(&key).is_err());
        remove(&key).unwrap();
    }

    /// zbus 在没有 DBUS_SESSION_BUS_ADDRESS 时回退到 $XDG_RUNTIME_DIR/bus
    #[cfg(target_os = "linux")]
    fn no_session_bus() -> bool {
        std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none()
            && !std::env::var_os("XDG_RUNTIME_DIR")
                .is_some_and(|dir| std::path::Path::new(&dir).join("bus").exists())
    }
}
