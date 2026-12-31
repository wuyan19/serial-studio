//! 主动 ARP 扫描：枚举本机直连 IPv4 网段，向每个主机地址发一个空 UDP 报文，促使内核
//! 解析其 ARP，随后读回邻居表。无需管理员权限，也不要求对端任何服务应答。
//!
//! 只由用户在桌面连接编辑页显式触发，没有后台定时扫描；同一时刻只允许一个扫描，
//! 进行中可取消，取消后迟到的观测不得进入缓存。
use super::{display, neighbors, parse, remember, Lookup, Neighbor, Source};
use serde::Serialize;
use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

/// 本机一个在用的 IPv4 接口地址。index 与邻居表的接口序号同口径。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Interface {
    pub index: u32,
    pub name: String,
    pub address: Ipv4Addr,
    pub prefix: u8,
}

/// 本机网络配置标识（全部在用 IPv4 接口地址）。变化即视为切换网络，旧观测作废。
pub(super) fn networks_id() -> String {
    networks_id_of(&super::interfaces().unwrap_or_default())
}

fn networks_id_of(interfaces: &[Interface]) -> String {
    let mut ids: Vec<String> = interfaces
        .iter()
        .map(|i| format!("{}:{}/{}", i.index, i.address, i.prefix))
        .collect();
    ids.sort();
    ids.join(",")
}

/// 一个直连 IPv4 网段（扫描范围单位）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Network {
    pub interface: u32,
    /// 本机在该网段上的地址（探测的出口）。
    pub address: Ipv4Addr,
    pub prefix: u8,
}

/// 扫描范围条目：网段与主机地址数；不可扫描时 `skipped` 给出原因（此时 hosts=0）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Scope {
    #[serde(flatten)]
    pub network: Network,
    pub name: String,
    pub hosts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
}

/// 单网段主机地址数上限（4094）：更大的网段不予扫描，由用户缩小范围或手动填写。
const MIN_PREFIX: u8 = 20;

fn hosts_of(prefix: u8) -> u64 {
    if prefix > 31 {
        return 0;
    }
    (1u64 << (32 - u32::from(prefix))).saturating_sub(2)
}

fn mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    }
}

fn network_of(address: Ipv4Addr, prefix: u8) -> Ipv4Addr {
    Ipv4Addr::from(u32::from(address) & mask(prefix))
}

fn plan_scope(interfaces: &[Interface]) -> Vec<Scope> {
    let own: Vec<_> = interfaces.iter().map(|i| i.address).collect();
    let mut out = Vec::with_capacity(interfaces.len());
    let mut seen: Vec<(Ipv4Addr, u8)> = vec![];
    for iface in interfaces {
        let skipped = if iface.address.is_link_local() {
            Some("链路本地地址，未获取到网络配置".to_owned())
        } else if iface.prefix > 30 {
            Some("点对点或单地址网络，没有可探测的主机".to_owned())
        } else if iface.prefix < MIN_PREFIX {
            Some(format!("网段过大（{} 个地址）", hosts_of(iface.prefix)))
        } else if seen.contains(&(network_of(iface.address, iface.prefix), iface.prefix)) {
            Some("与另一网卡的网段相同".to_owned())
        } else {
            seen.push((network_of(iface.address, iface.prefix), iface.prefix));
            None
        };
        let network = Network {
            interface: iface.index,
            address: iface.address,
            prefix: iface.prefix,
        };
        out.push(Scope {
            network,
            name: iface.name.clone(),
            hosts: if skipped.is_some() {
                0
            } else {
                targets(&network, &own).len() as u32
            },
            skipped,
        });
    }
    out
}

fn current_interfaces() -> Result<Vec<Interface>, String> {
    let mut interfaces = super::interfaces()?;
    interfaces.sort();
    interfaces.dedup();
    Ok(interfaces)
}

/// 当前可扫描的本机直连网段。开始扫描前展示给用户。
pub fn scope() -> Result<Vec<Scope>, String> {
    Ok(plan_scope(&current_interfaces()?))
}

/// 网段内可探测的主机地址：去掉网络地址、广播地址与本机自己的地址。
fn targets(network: &Network, own: &[Ipv4Addr]) -> Vec<Ipv4Addr> {
    if network.prefix > 30 {
        return vec![];
    }
    let base = u32::from(network_of(network.address, network.prefix));
    (1..(1u32 << (32 - u32::from(network.prefix))) - 1)
        .map(|i| Ipv4Addr::from(base | i))
        .filter(|ip| !own.contains(ip))
        .collect()
}

fn in_scope(networks: &[Network], ip: Ipv4Addr) -> bool {
    networks
        .iter()
        .any(|n| network_of(ip, n.prefix) == network_of(n.address, n.prefix))
}

// ===== 扫描执行 =====

/// 进行中的扫描的取消标志（单飞：同一时刻只允许一个扫描）。
static ACTIVE: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

struct Cancel(Arc<AtomicBool>);

impl Cancel {
    fn enter() -> Result<Self, String> {
        let mut slot = ACTIVE.lock().unwrap();
        if slot.is_some() {
            return Err("已有扫描正在进行，请等待完成或先取消".into());
        }
        let flag = Arc::new(AtomicBool::new(false));
        *slot = Some(Arc::clone(&flag));
        Ok(Self(flag))
    }

    fn requested(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

impl Drop for Cancel {
    fn drop(&mut self) {
        // 只清自己的槽位：出错（Err/panic 展开）后下次扫描仍可发起
        let mut slot = ACTIVE.lock().unwrap();
        if slot.as_ref().is_some_and(|flag| Arc::ptr_eq(flag, &self.0)) {
            *slot = None;
        }
    }
}

/// 取消进行中的扫描（幂等）。
pub fn cancel_scan() {
    if let Some(flag) = ACTIVE.lock().unwrap().as_ref() {
        flag.store(true, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub sent: usize,
    pub total: usize,
    /// 等待应答阶段剩余的毫秒数（探测阶段为 0）。
    pub wait_ms: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// 读表完成；candidates 为空即"未发现匹配地址"（不代表设备离线）。
    Completed,
    Cancelled,
    /// 当前网络不支持（没有可扫描的直连网段，原因见 scope 的 skipped）。
    Unsupported,
}

/// 一次扫描的结果。只含绑定 MAC 的匹配项。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Scan {
    pub status: Status,
    pub scope: Vec<Scope>,
    pub lookup: Lookup,
}

/// discard 端口：对端有服务则丢弃，否则回 ICMP 端口不可达——两种结果都无副作用。
const PROBE_PORT: u16 = 9;
/// 每批之间的间隔：限速并给取消留出检查点。
const BATCH: usize = 128;
const TICK: Duration = Duration::from_millis(50);
/// 探测后等待 ARP 收敛的时间。Linux 对 stale 邻居先进入 DELAY（默认 5 秒）再发探测，
/// 等探测-应答完成，存活主机的记录才回到 reachable。
const SETTLE: Duration = Duration::from_secs(6);

// 只接受本机重新计算的范围。预览变化、选择无效或被跳过时均不回退到其他网段。
fn confirmed_scope(
    interfaces: &[Interface],
    preview: &[Scope],
    selected: usize,
) -> Result<Scope, String> {
    let current = plan_scope(interfaces);
    if current != preview {
        return Err("本机网络已变化，请重新选择网段并确认。".into());
    }
    current
        .into_iter()
        .nth(selected)
        .filter(|s| s.skipped.is_none() && s.hosts > 0)
        .ok_or_else(|| "请选择一个可用的直连网段。".into())
}

/// 主动 ARP 扫描（阻塞至结束，调用方放 spawn_blocking）。读表失败、无法发送探测等
/// 返回 Err（"发现失败"）；没有可扫描的网段返回 [`Status::Unsupported`]。
pub fn scan(
    mac: &str,
    preview: &[Scope],
    selected: usize,
    progress: &dyn Fn(Progress),
) -> Result<Scan, String> {
    let target = parse(mac)?;
    let cancel = Cancel::enter()?;
    let interfaces = current_interfaces()?;
    let choice = confirmed_scope(&interfaces, preview, selected)?;
    let networks = [choice.network];
    let scope = vec![choice];
    let own: Vec<Ipv4Addr> = interfaces.iter().map(|i| i.address).collect();
    let total: usize = networks.iter().map(|n| targets(n, &own).len()).sum();
    let report = |status, candidates| Scan {
        status,
        scope: scope.clone(),
        lookup: Lookup {
            mac: Some(display(target)),
            candidates,
            read_at: super::now(),
        },
    };

    if total == 0 {
        return Ok(report(Status::Unsupported, vec![]));
    }
    progress(Progress {
        sent: 0,
        total,
        wait_ms: SETTLE.as_millis() as u32,
    });
    let routes: Vec<(Ipv4Addr, Vec<Ipv4Addr>)> = networks
        .iter()
        .map(|n| (n.address, targets(n, &own)))
        .collect();
    if !probe(&routes, PROBE_PORT, &cancel, total, progress)? {
        return Ok(report(Status::Cancelled, vec![]));
    }
    if !settle(total, &cancel, progress) {
        return Ok(report(Status::Cancelled, vec![]));
    }
    if current_interfaces()? != interfaces {
        return Err("本机网络已变化，请重新选择网段并确认。".into());
    }
    let selected_row = |index, ip| index == networks[0].interface && in_scope(&networks, ip);
    let rows: Vec<Neighbor> = neighbors()?
        .into_iter()
        .map(|row| {
            if selected_row(row.interface, row.ip) {
                Neighbor {
                    source: Source::Arp,
                    ..row
                }
            } else {
                row
            }
        })
        .collect();
    // 先用完整邻居表判断归属冲突，再限制本次显示的结果。
    let mut candidates = super::lookup(&rows, Some(target), None)?.candidates;
    candidates.retain(|c| selected_row(c.interface, c.ip));
    remember(rows, networks_id_of(&interfaces));
    Ok(report(Status::Completed, candidates))
}

/// 逐个地址发送探测；每批之间停顿并检查取消。返回 false = 已取消（未发完）。
fn probe(
    routes: &[(Ipv4Addr, Vec<Ipv4Addr>)],
    port: u16,
    cancel: &Cancel,
    total: usize,
    progress: &dyn Fn(Progress),
) -> Result<bool, String> {
    let mut sent = 0;
    let mut delivered = 0;
    let mut failure: Option<io::Error> = None;
    for (local, addresses) in routes {
        // 绑定到该网段的本机地址：多宿主主机上选对出口，系统才会向正确的链路发 ARP
        let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(*local), 0))
            .map_err(|e| format!("无法经本机地址 {local} 发送探测：{e}"))?;
        socket
            .set_nonblocking(true)
            .map_err(|e| format!("无法设置探测套接字：{e}"))?;
        for target in addresses {
            if cancel.requested() {
                return Ok(false);
            }
            sent += 1;
            match send(&socket, SocketAddr::new(IpAddr::V4(*target), port)) {
                Ok(()) => delivered += 1,
                Err(e) => failure = Some(e),
            }
            if sent % BATCH == 0 {
                progress(Progress {
                    sent,
                    total,
                    wait_ms: 0,
                });
                if !pause(TICK, cancel) {
                    return Ok(false);
                }
            }
        }
    }
    progress(Progress {
        sent,
        total,
        wait_ms: 0,
    });
    match failure {
        // 个别报文发不出去可以容忍（对应地址只是不会被刷新）；一个都发不出才算失败
        Some(e) if delivered == 0 => Err(format!("无法发送 ARP 探测：{e}")),
        _ => Ok(true),
    }
}

fn send(socket: &UdpSocket, target: SocketAddr) -> io::Result<()> {
    socket.send_to(&[], target).map(|_| ())
}

/// 可取消的等待。返回 false = 已取消。
fn pause(duration: Duration, cancel: &Cancel) -> bool {
    let end = Instant::now() + duration;
    loop {
        let remain = end.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            return true;
        }
        if cancel.requested() {
            return false;
        }
        std::thread::sleep(remain.min(TICK));
    }
}

fn settle(total: usize, cancel: &Cancel, progress: &dyn Fn(Progress)) -> bool {
    let end = Instant::now() + SETTLE;
    while pause(Duration::from_millis(200), cancel) {
        let remain = end.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            return true;
        }
        progress(Progress {
            sent: total,
            total,
            wait_ms: remain.as_millis() as u32,
        });
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(index: u32, address: [u8; 4], prefix: u8) -> Interface {
        Interface {
            index,
            name: format!("if{index}"),
            address: Ipv4Addr::from(address),
            prefix,
        }
    }

    #[test]
    fn scope_marks_unscannable_networks() {
        let list = [
            iface(1, [169, 254, 83, 107], 16), // 链路本地
            iface(2, [10, 9, 0, 1], 8),        // 网段过大
            iface(3, [10, 8, 0, 1], 32),       // 单地址(VPN)
            iface(4, [192, 168, 1, 50], 24),
            iface(5, [192, 168, 1, 51], 24), // 与接口 4 同网段
            iface(6, [172, 23, 112, 1], 20), // 恰好等于上限
        ];
        let scope = plan_scope(&list);
        let skipped = |i: &Interface| {
            scope
                .iter()
                .find(|s| s.network.interface == i.index)
                .unwrap()
                .skipped
                .clone()
        };
        assert!(skipped(&list[0]).unwrap().contains("链路本地"));
        assert!(skipped(&list[1]).unwrap().contains("网段过大"));
        assert!(skipped(&list[2]).unwrap().contains("点对点"));
        assert_eq!(skipped(&list[3]), None);
        assert!(skipped(&list[4]).unwrap().contains("相同"));
        assert_eq!(skipped(&list[5]), None, "/20 恰在上限内");
        let hosts: Vec<u32> = scope.iter().map(|s| s.hosts).collect();
        assert_eq!(hosts, [0, 0, 0, 252, 0, 4093]);
        assert_eq!(
            networks_id_of(&list),
            "1:169.254.83.107/16,2:10.9.0.1/8,3:10.8.0.1/32,4:192.168.1.50/24,5:192.168.1.51/24,6:172.23.112.1/20"
        );
    }

    #[test]
    fn requires_one_current_eligible_selection() {
        let mut list = [
            iface(1, [192, 0, 2, 1], 24),
            iface(2, [198, 51, 100, 1], 24),
            iface(3, [169, 254, 1, 2], 16),
        ];
        let json = serde_json::to_value(plan_scope(&list)).unwrap();
        let preview: Vec<Scope> = serde_json::from_value(json).unwrap();
        assert_eq!(confirmed_scope(&list, &preview, 1).unwrap(), preview[1]);
        assert!(confirmed_scope(&list, &preview, 2).is_err());
        assert!(confirmed_scope(&list, &preview, 3).is_err());
        assert!(confirmed_scope(&list, &[], 0).is_err());
        list[0].prefix = 25;
        assert!(confirmed_scope(&list, &preview, 1).is_err());
    }

    #[test]
    fn targets_exclude_network_broadcast_and_self() {
        let own = [Ipv4Addr::new(192, 168, 1, 50)];
        let net = Network {
            interface: 4,
            address: own[0],
            prefix: 24,
        };
        let list = targets(&net, &own);
        assert_eq!(list.len(), 253);
        assert_eq!(list.first(), Some(&Ipv4Addr::new(192, 168, 1, 1)));
        assert_eq!(list.last(), Some(&Ipv4Addr::new(192, 168, 1, 254)));
        assert!(!list.contains(&own[0]));
        assert!(targets(&Network { prefix: 31, ..net }, &own).is_empty());
        let tiny = Network {
            address: Ipv4Addr::new(192, 0, 2, 5),
            prefix: 30,
            ..net
        };
        assert_eq!(
            targets(&tiny, &[tiny.address]),
            [Ipv4Addr::new(192, 0, 2, 6)]
        );
    }

    /// 探测是空 UDP 报文，确实发往目标地址；取消后不再发送。
    #[test]
    fn probe_sends_empty_datagrams_and_honors_cancel() {
        let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
        listener
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let routes = [(Ipv4Addr::LOCALHOST, vec![Ipv4Addr::LOCALHOST])];
        let total = Progress {
            sent: 1,
            total: 1,
            wait_ms: 0,
        };
        let (flag, reports) = (Cancel::enter().unwrap(), Mutex::new(vec![]));
        assert!(probe(&routes, port, &flag, 1, &|p| reports
            .lock()
            .unwrap()
            .push(p))
        .unwrap());
        let mut buf = [0u8; 16];
        let (len, from) = listener.recv_from(&mut buf).unwrap();
        assert_eq!((len, from.ip()), (0, IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert_eq!(*reports.lock().unwrap(), vec![total]);
        drop(flag);

        listener
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let (flag, reports) = (Cancel::enter().unwrap(), Mutex::new(vec![]));
        cancel_scan();
        assert!(!probe(&routes, port, &flag, 1, &|p| reports
            .lock()
            .unwrap()
            .push(p))
        .unwrap());
        assert!(reports.lock().unwrap().is_empty());
        assert!(listener.recv_from(&mut buf).is_err(), "取消后不得再发探测");
        assert!(Cancel::enter().is_err(), "进行中的扫描独占");
        drop(flag);
        assert!(Cancel::enter().is_ok(), "结束后可再次扫描");
    }

    /// 手动验证仅限明确指定的本机网段，默认忽略。
    #[test]
    #[ignore = "sends probes to the local network"]
    fn active_scan_on_local_network() {
        let mac = std::env::var("SS_TEST_SCAN_MAC").unwrap();
        fn scan_scope_networks() -> Vec<Network> {
            let mut interfaces = crate::discovery::interfaces().unwrap();
            interfaces.sort();
            interfaces.dedup();
            plan_scope(&interfaces)
                .into_iter()
                .filter(|s| s.skipped.is_none())
                .map(|s| s.network)
                .collect()
        }
        let scope = scope().unwrap();
        for s in &scope {
            println!(
                "{} {:?} hosts={} skipped={:?}",
                s.name, s.network, s.hosts, s.skipped
            );
        }
        let networks: Vec<Network> = scan_scope_networks();
        let before = crate::discovery::neighbors().unwrap();
        let in_scope = |ip: Ipv4Addr| in_scope(&networks, ip);
        println!(
            "扫描前网段内邻居 {} 条(可达 {})",
            before.iter().filter(|r| in_scope(r.ip)).count(),
            before
                .iter()
                .filter(|r| in_scope(r.ip) && r.reachable)
                .count()
        );
        let start = Instant::now();
        let selected = std::env::var("SS_TEST_SCOPE_INDEX")
            .unwrap()
            .parse()
            .unwrap();
        let scan = scan(&mac, &scope, selected, &|p| println!("{p:?}")).unwrap();
        println!("{:?} {:?}", start.elapsed(), scan.status);
        for c in &scan.lookup.candidates {
            println!("{c:?}");
        }
        let after = crate::discovery::neighbors().unwrap();
        let after: Vec<_> = after.iter().filter(|r| in_scope(r.ip)).collect();
        println!(
            "扫描后网段内邻居 {} 条(可达 {})",
            after.len(),
            after.iter().filter(|r| r.reachable).count()
        );
        for r in after
            .iter()
            .filter(|r| r.interface == networks[0].interface || after.len() <= 80)
        {
            println!(
                "  {} {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X} if={} {}",
                r.ip,
                r.mac[0],
                r.mac[1],
                r.mac[2],
                r.mac[3],
                r.mac[4],
                r.mac[5],
                r.interface,
                if r.reachable { "reachable" } else { "stale" }
            );
        }
    }
}
