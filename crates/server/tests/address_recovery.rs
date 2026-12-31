//! 远程服务的地址找回：原地址不可达时只提示候选、不自动切换（连接身份就是 URL 里的
//! 主机，无法在发送敏感信息前验证"原服务"）；等待用户选择期间暂停自动重试；绑定变化
//! 原地生效并恢复重试。配置地址 127.0.0.2 上没有任何服务（回环段内未被监听的地址）。
//! 不碰真实邻居表，也不向局域网发任何包。

#[path = "common/discovery.rs"]
mod discovery;
use discovery::{candidate, discovered, recovery, Discovered, MAC};
use ss_core::RemoteDevice;
use ss_server::device::DeviceClientManager;
use ss_server::discovery::{Kind, Origin};
use std::net::Ipv4Addr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

/// 没人在听的回环端口。
async fn closed_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn device(id: &str, host: Ipv4Addr, port: u16) -> RemoteDevice {
    RemoteDevice {
        mac: Some(MAC.into()),
        id: id.into(),
        host: host.to_string(),
        port,
        nickname: Some("车间网关".into()),
        secure_port: None,
        tls_only: false,
        verify_http: false,
    }
}

fn manager(found: &Arc<Discovered>) -> Arc<DeviceClientManager> {
    let devices = Arc::new(
        DeviceClientManager::empty(tokio::sync::broadcast::channel(16).0, "inst-recovery")
            .with_recovery(recovery(found)),
    );
    devices.bind(Arc::downgrade(&devices));
    devices
}

async fn notice(
    rx: &mut tokio::sync::broadcast::Receiver<ss_server::discovery::Notice>,
) -> ss_server::discovery::Notice {
    tokio::time::timeout(Duration::from_secs(40), rx.recv())
        .await
        .expect("应在重连周期内发出换址通知")
        .expect("通知通道不应关闭")
}

async fn assert_silent(listener: &TcpListener, what: &str) {
    if let Ok(Ok((stream, _))) =
        tokio::time::timeout(Duration::from_millis(500), listener.accept()).await
    {
        panic!(
            "{what}：远程服务不得自动连接候选地址，却收到来自 {} 的连接",
            stream.peer_addr().unwrap()
        );
    }
}

/// 绑定 MAC 有多个新地址：一次列出、按 IP 去重，不自动连接、不改写配置；等待用户
/// 选择期间暂停自动重试，设备保持离线。
#[tokio::test]
async fn unreachable_service_offers_candidates_and_pauses_retries() {
    let moved = Ipv4Addr::new(127, 0, 0, 2);
    let port = closed_port().await;
    let guard = TcpListener::bind((Ipv4Addr::new(127, 0, 0, 3), port))
        .await
        .unwrap();
    let found = discovered(&[candidate(3), candidate(1), candidate(1)]);
    let devices = manager(&found);
    devices.update_registry(&[device("dev-a", moved, port)]);
    let mut rx = devices.recovery().subscribe();
    devices.start();

    let first = notice(&mut rx).await;
    assert_eq!(first.kind, Kind::Remote);
    assert_eq!(
        (first.id.as_str(), first.host.as_str()),
        ("dev-a", "127.0.0.2")
    );
    assert_eq!(first.origin, Origin::Session);
    assert!(first.used.is_none(), "远程服务不自动切换");
    assert_eq!(
        first.candidates,
        vec![candidate(1), candidate(3)],
        "按 IP 去重后列出全部新地址"
    );
    assert!(!first.reason.is_empty());
    assert_silent(&guard, "多候选").await;
    assert_eq!(
        devices
            .device_views()
            .iter()
            .map(|(d, _)| (d.host.clone(), d.mac.clone()))
            .collect::<Vec<_>>(),
        vec![("127.0.0.2".to_owned(), Some(MAC.into()))],
        "不改写配置的地址与绑定"
    );
    assert!(!devices.device_states()[0].online, "用户选择前保持断开");

    // 暂停重试:退避是 1s、2s…,若仍在重连,发现结果的查询次数会继续增长
    let seen = found.lookups.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(
        found.lookups.load(Ordering::SeqCst),
        seen,
        "等待用户选择期间不应继续重试"
    );
    assert!(rx.try_recv().is_err(), "同一轮不重复提示");

    // 忽略 = 断开:停止重连,设备留在列表里
    devices.disconnect("dev-a").unwrap();
    assert_eq!(devices.device_states().len(), 1);
    assert!(!devices.device_states()[0].online);
}

/// 解除绑定即恢复原连接行为：连接对象原地保留（不重建），不再提示；重新绑定后继续
/// 在重连周期里查找。
#[tokio::test]
async fn binding_change_resumes_retries_in_place() {
    let moved = Ipv4Addr::new(127, 0, 0, 2);
    let port = closed_port().await;
    let found = discovered(&[candidate(1)]);
    let devices = manager(&found);
    devices.update_registry(&[device("dev-b", moved, port)]);
    let mut rx = devices.recovery().subscribe();
    devices.start();
    assert_eq!(notice(&mut rx).await.candidates, vec![candidate(1)]);

    let seen_before_unbind = found.lookups.load(Ordering::SeqCst);
    let mut unbound = device("dev-b", moved, port);
    unbound.mac = None;
    devices.update_registry(&[unbound.clone()]);
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(rx.try_recv().is_err(), "未绑定时完全沿用原流程,不提示");
    // 解绑前的失败尝试至少查过一次(地址是否易主 + 候选规划)
    assert!(seen_before_unbind >= 2, "lookups={seen_before_unbind}");

    // 重新绑定:原地生效(同一 client),下一轮重连失败即再次提示
    let before = devices.device_states()[0].id.clone();
    devices.update_registry(&[device("dev-b", moved, port)]);
    assert_eq!(devices.device_states()[0].id, before);
    assert_eq!(notice(&mut rx).await.candidates, vec![candidate(1)]);
    devices.disconnect("dev-b").unwrap();
}

/// 没有界面在接收提示时(headless / 独立 ss-server)不进入等待:等待不会有谁来决定,
/// 照常按原地址重试。
#[tokio::test]
async fn without_a_window_the_device_keeps_retrying_instead_of_waiting() {
    let moved = Ipv4Addr::new(127, 0, 0, 2);
    let port = closed_port().await;
    let found = discovered(&[candidate(1)]);
    let devices = manager(&found);
    devices.update_registry(&[device("dev-e", moved, port)]);
    devices.start();
    assert!(!devices.recovery().watched());
    // 每轮重连先查一次"地址是否易主";仍在重试即持续增长(被拒绝的拨号在 Windows 上
    // 约 2 秒才失败,故隔一段足够跑完下一轮的时间再比)
    tokio::time::sleep(Duration::from_secs(4)).await;
    let first = found.lookups.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(6)).await;
    let later = found.lookups.load(Ordering::SeqCst);
    assert!(later > first, "没有界面时应照常重试: {first} → {later}");
    assert!(!devices.device_states()[0].online);
    devices.disconnect("dev-e").unwrap();
}

/// 配置地址已被有效邻居记录证明属于其它设备:不向它拨号(哪怕那里真的有服务在听),
/// 即使没找到新地址也要把原因告诉用户。
#[tokio::test]
async fn address_taken_over_is_reported_without_dialing() {
    let moved = Ipv4Addr::new(127, 0, 0, 2);
    // 绊线就架在配置地址上:它此刻确实有人在听,但找回规则不允许连它
    let guard = TcpListener::bind((moved, 0)).await.unwrap();
    let port = guard.local_addr().unwrap().port();
    let found = discovered(&[]);
    *found.foreign.lock().unwrap() = vec![moved];
    let devices = manager(&found);
    devices.update_registry(&[device("dev-c", moved, port)]);
    let mut rx = devices.recovery().subscribe();
    devices.start();

    let told = notice(&mut rx).await;
    assert_eq!(told.kind, Kind::Remote);
    assert!(told.candidates.is_empty() && told.used.is_none());
    assert!(told.reason.contains("属于其它设备"), "{}", told.reason);
    assert_silent(&guard, "地址已被占用").await;
    devices.disconnect("dev-c").unwrap();
}

/// 未绑定的设备不经过地址找回:不查发现结果、不提示。
#[tokio::test]
async fn unbound_service_keeps_the_plain_reconnect_flow() {
    let moved = Ipv4Addr::new(127, 0, 0, 2);
    let port = closed_port().await;
    let found = discovered(&[candidate(1)]);
    let devices = manager(&found);
    let mut plain = device("dev-d", moved, port);
    plain.mac = None;
    devices.update_registry(&[plain]);
    let mut rx = devices.recovery().subscribe();
    devices.start();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        found.lookups.load(Ordering::SeqCst),
        0,
        "未绑定不得查询发现结果"
    );
    assert!(rx.try_recv().is_err());
    assert!(!devices.device_states()[0].online, "仍然只是普通的离线重连");
    devices.disconnect("dev-d").unwrap();
}
