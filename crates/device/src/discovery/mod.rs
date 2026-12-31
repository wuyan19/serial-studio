//! 设备发现：本机 IPv4 邻居表查询、用户主动发起的局域网 ARP 扫描、换址候选规划。
//!
//! 边界：只反映本机观察到的地址关系——不读取凭据、不发起登录、不修改连接配置，也不按
//! 相同 MAC 合并设备。每条连接最多绑定一个 MAC，一次查询可返回多个 IP。
//!
//! 后台连接/重连路径只消费**已有**结果（邻居表 + 未过期的扫描缓存），永不自行发起扫描；
//! 扫描只由用户在桌面连接编辑页显式触发。

mod network;
mod peer;
pub use peer::{OnlineBinding, Peer};
mod recovery;

use serde::Serialize;
use std::{
    collections::BTreeMap,
    net::Ipv4Addr,
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};

pub use network::{cancel_scan, scan, scope, Network, Progress, Scan, Scope, Status};
pub(crate) use recovery::original_ips;
pub use recovery::{plan, Found, Kind, Locator, Notice, Origin, Plan, Recovery};

pub use crate::endpoint::resolved_ips;

use network::Interface;

/// 扫描结果在本机内存中的复用时限。系统邻居表的 reachable 状态约 30 秒就会退回 stale，
/// 而扫描时刚确认过的地址在此期间仍是可信观测；超时或本机网络配置变化即作废。
pub(super) const SCAN_TTL: Duration = Duration::from_secs(120);

type Mac = [u8; 6];

fn valid(mac: Mac) -> bool {
    mac != [0; 6] && mac[0] & 1 == 0
}

fn parse(value: &str) -> Result<Mac, String> {
    let invalid = "请输入有效的单播 MAC 地址，例如 02:00:00:00:00:11";
    let value = value.trim();
    let mut parts = value.split(if value.contains(':') { ':' } else { '-' });
    let mut mac = [0; 6];
    for octet in &mut mac {
        let part = parts.next().ok_or(invalid)?;
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid.into());
        }
        *octet = u8::from_str_radix(part, 16).map_err(|_| invalid)?;
    }
    if parts.next().is_some() || !valid(mac) {
        return Err(invalid.into());
    }
    Ok(mac)
}

fn display(mac: Mac) -> String {
    mac.map(|v| format!("{v:02X}")).join(":")
}

pub fn normalize(value: &mut Option<String>) -> Result<(), String> {
    if let Some(text) = value {
        *text = display(parse(text)?);
    }
    Ok(())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// 候选地址的来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// 系统邻居表（被动观测）
    Neighbor,
    /// 用户主动发起的 ARP 扫描
    Arp,
}

#[derive(Clone, Copy)]
struct Neighbor {
    mac: Mac,
    ip: Ipv4Addr,
    interface: u32,
    reachable: bool,
    source: Source,
    observed_at: u64,
}

impl Neighbor {
    /// 平台解析出的邻居表记录：观测时间取读取时刻。
    fn new(mac: Mac, ip: Ipv4Addr, interface: u32, reachable: bool) -> Option<Self> {
        if !valid(mac)
            || interface == 0
            || ip.is_unspecified()
            || ip.is_loopback()
            || ip.is_multicast()
            || ip.is_broadcast()
        {
            return None;
        }
        Some(Self {
            mac,
            ip,
            interface,
            reachable,
            source: Source::Neighbor,
            observed_at: now(),
        })
    }
}

/// 绑定 MAC 的一个候选地址。同一 IP 出现在多个本机出口、或被多个 MAC 认领时
/// `ambiguous` 置位——归属不明，不用于自动换址。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Candidate {
    pub ip: Ipv4Addr,
    pub interface: u32,
    pub reachable: bool,
    pub ambiguous: bool,
    pub source: Source,
    pub observed_at: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Lookup {
    pub mac: Option<String>,
    pub candidates: Vec<Candidate>,
    pub read_at: u64,
}

// 一次请求一个快照。邻居表不跨网络变化保留。
fn lookup(
    rows: &[Neighbor],
    target: Option<Mac>,
    peer: Option<Ipv4Addr>,
) -> Result<Lookup, String> {
    let mut mac = target;
    if mac.is_none() {
        let ip = peer.ok_or("请填写直连 IPv4 地址")?;
        let mut matches = rows.iter().filter(|r| r.ip == ip);
        if let Some(first) = matches.next() {
            if matches.any(|r| r.interface != first.interface || r.mac != first.mac) {
                return Err("地址存在多个网络接口或 MAC 记录，请手动核对".into());
            }
            if rows.iter().any(|r| r.ip == ip && r.reachable) {
                mac = Some(first.mac);
            }
        }
    }
    let mut found: BTreeMap<(Ipv4Addr, u32), Candidate> = BTreeMap::new();
    for row in rows.iter().filter(|r| Some(r.mac) == mac) {
        found
            .entry((row.ip, row.interface))
            .and_modify(|item| {
                item.reachable |= row.reachable;
                if row.observed_at > item.observed_at {
                    item.observed_at = row.observed_at;
                    item.source = row.source;
                }
            })
            .or_insert_with(|| Candidate {
                ip: row.ip,
                interface: row.interface,
                reachable: row.reachable,
                source: row.source,
                observed_at: row.observed_at,
                ambiguous: rows.iter().any(|other| {
                    other.ip == row.ip && (other.interface != row.interface || other.mac != row.mac)
                }),
            });
    }
    Ok(Lookup {
        mac: mac.map(display),
        candidates: found.into_values().collect(),
        read_at: now(),
    })
}

struct Cached {
    /// 扫描时的本机网络配置标识；不一致（切换网络）即作废。
    networks: String,
    at: Instant,
    rows: Vec<Neighbor>,
}

static CACHE: Mutex<Option<Cached>> = Mutex::new(None);

/// 记住一次扫描的观测（仅内存，见 [`SCAN_TTL`]）。
fn remember(rows: Vec<Neighbor>, networks: String) {
    *CACHE.lock().unwrap() = Some(Cached {
        networks,
        at: Instant::now(),
        rows,
    });
}

/// 邻居表 ∪ 未过期的扫描缓存。
fn table() -> Result<Vec<Neighbor>, String> {
    let live = neighbors()?;
    let networks = network::networks_id();
    let now = Instant::now();
    let mut cached = CACHE.lock().unwrap();
    if cached
        .as_ref()
        .is_some_and(|c| now.saturating_duration_since(c.at) >= SCAN_TTL || c.networks != networks)
    {
        *cached = None; // 已过期或本机网络已变化：整体作废
    }
    Ok(merge_cached(live, cached.as_ref(), now, &networks))
}

fn merge_cached(
    live: Vec<Neighbor>,
    cached: Option<&Cached>,
    now: Instant,
    networks: &str,
) -> Vec<Neighbor> {
    match cached {
        Some(c) if now.saturating_duration_since(c.at) < SCAN_TTL && c.networks == networks => {
            merge(live, &c.rows)
        }
        _ => live,
    }
}

/// 合并系统邻居表与扫描观测。系统的 MAC 归属更新鲜：同一（IP, 出口）在系统表里已改属
/// 其它 MAC 时旧观测作废；同一记录则补上扫描确认过的可达状态；系统表已无此地址时
/// 在有效期内沿用观测。
fn merge(mut live: Vec<Neighbor>, scanned: &[Neighbor]) -> Vec<Neighbor> {
    for row in scanned {
        let same_exit = |r: &Neighbor| r.ip == row.ip && r.interface == row.interface;
        if live.iter().any(|r| same_exit(r) && r.mac == row.mac) {
            if let Some(fresh) = live.iter_mut().find(|r| same_exit(r) && r.mac == row.mac) {
                if row.reachable && !fresh.reachable {
                    // 系统记录已退回 stale：可达状态与来源以扫描观测为准
                    fresh.reachable = true;
                    fresh.source = row.source;
                    fresh.observed_at = row.observed_at;
                }
            }
        } else if !live.iter().any(same_exit) {
            live.push(*row);
        }
    }
    live
}

pub fn query(mac: Option<&str>, peer: Option<Ipv4Addr>) -> Result<Lookup, String> {
    let target = mac.map(parse).transpose()?;
    if target.is_none() && peer.is_none() {
        return Err("请输入 MAC 或 IPv4 地址".into());
    }
    lookup(&table()?, target, peer)
}

#[cfg(any(target_os = "linux", test))]
mod linux;
#[cfg(any(target_os = "macos", test))]
mod macos;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;
// 仅 Windows 编译：windows-sys 是 Windows 目标专属依赖，不能像 linux/macos 那样
// 跟随 cfg(test) 在其它平台的测试构建里参与编译。
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
use linux::neighbors;
#[cfg(target_os = "macos")]
use macos::neighbors;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use unix::interfaces;
#[cfg(windows)]
use windows::interfaces;
#[cfg(windows)]
use windows::neighbors;

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn neighbors() -> Result<Vec<Neighbor>, String> {
    Err("当前平台尚不支持邻居表查询".into())
}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn interfaces() -> Result<Vec<network::Interface>, String> {
    Err("当前平台尚不支持网络接口枚举".into())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(super) const MAC: Mac = [2, 0, 0, 0, 0, 17];

    pub(super) fn row(last: u8) -> Neighbor {
        Neighbor {
            mac: MAC,
            ip: Ipv4Addr::new(192, 0, 2, last),
            interface: 3,
            reachable: true,
            source: Source::Neighbor,
            observed_at: 100,
        }
    }

    fn found(rows: &[Neighbor], mac: Option<Mac>, peer: Option<Ipv4Addr>) -> Lookup {
        lookup(rows, mac, peer).unwrap()
    }

    #[test]
    fn validates_and_canonicalizes() {
        let mut input = Some(" 02-aa-00-00-00-11 ".to_owned());
        normalize(&mut input).unwrap();
        assert_eq!(input.as_deref(), Some("02:AA:00:00:00:11"));
        for text in [
            "",
            "00:00:00:00:00:00",
            "FF:FF:FF:FF:FF:FF",
            "01:00:00:00:00:00",
            "02:00:00:00:00:0",
            "02-00:00:00:00:11",
            "02:00:00:00:00:+1",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn retains_multiple_ips_and_marks_stale() {
        let stale = Neighbor {
            reachable: false,
            ..row(2)
        };
        let other = Neighbor {
            mac: [4; 6],
            ..row(3)
        };
        let rows = [stale, other, row(1), row(1)];
        let list = found(&rows, Some(MAC), None).candidates;
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].ip, row(1).ip);
        assert!(list[0].reachable && !list[1].reachable);
        assert_eq!(list[0].source, Source::Neighbor);
        assert_eq!(found(&rows, None, Some(row(1).ip)).mac, Some(display(MAC)));
        assert!(found(&rows, None, Some(stale.ip)).mac.is_none());
        assert!(found(&[], Some(MAC), None).candidates.is_empty());
    }

    #[test]
    fn conflicting_neighbors_do_not_bind() {
        for second in [
            Neighbor {
                interface: 4,
                ..row(1)
            },
            Neighbor {
                mac: [4; 6],
                ..row(1)
            },
        ] {
            let rows = [row(1), second];
            assert!(lookup(&rows, None, Some(row(1).ip)).is_err());
            let list = found(&rows, Some(MAC), None).candidates;
            assert!(list.iter().all(|r| r.ambiguous));
            assert_eq!(list.len(), if second.interface == 4 { 2 } else { 1 });
        }
    }

    #[test]
    fn legacy_remote_round_trip() {
        let mut dev: ss_core::RemoteDevice =
            serde_json::from_str(r#"{"id":"a","host":"node.local","port":18700}"#).unwrap();
        assert!(serde_json::to_value(&dev).unwrap().get("mac").is_none());
        dev.mac = Some(display(MAC));
        let saved: ss_core::RemoteDevice =
            serde_json::from_value(serde_json::to_value(&dev).unwrap()).unwrap();
        assert_eq!(saved.mac, dev.mac);
    }

    /// 扫描缓存：同一记录补可达状态、系统表已删的在有效期内沿用、改属其它 MAC 的作废；
    /// 网络配置变化或超时后整体失效。
    #[test]
    fn scan_cache_merges_and_expires() {
        let live = Neighbor {
            reachable: false,
            ..row(1)
        };
        let moved = row(2); // 扫描时是本 MAC
        let scanned = [
            Neighbor {
                reachable: true, // 扫描时确认过可达
                source: Source::Arp,
                observed_at: 200,
                ..live
            },
            Neighbor {
                source: Source::Arp,
                observed_at: 200,
                ..moved
            },
            Neighbor {
                source: Source::Arp,
                observed_at: 200,
                ..row(3)
            },
        ];
        let merged = merge(
            vec![
                live,
                Neighbor {
                    mac: [9; 6],
                    reachable: true,
                    ..moved
                },
            ],
            &scanned,
        );
        let list = found(&merged, Some(MAC), None).candidates;
        // .1 补可达、.2 已改属其它 MAC 作废、.3 系统表已无仍沿用
        assert_eq!(
            list.iter().map(|c| c.ip).collect::<Vec<_>>(),
            [row(1).ip, row(3).ip]
        );
        assert!(list.iter().all(|c| c.reachable));
        assert_eq!(list[0].source, Source::Arp);

        let start = Instant::now();
        let cache = Cached {
            networks: "net-a".into(),
            at: start,
            rows: scanned.to_vec(),
        };
        assert_eq!(merge_cached(vec![], Some(&cache), start, "net-a").len(), 3);
        assert!(merge_cached(vec![], Some(&cache), start + SCAN_TTL, "net-a").is_empty());
        assert!(
            merge_cached(vec![], Some(&cache), start, "net-b").is_empty(),
            "切换网络后旧结果不可用"
        );
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn reads_local_cache() {
        let _ = query(Some("02:00:00:00:00:11"), None).unwrap();
        assert!(
            !interfaces().unwrap().is_empty(),
            "本机至少应枚举出一个 IPv4 接口"
        );
        assert!(!scope().unwrap().is_empty());
    }
}
