//! 换址找回：连接层与发现结果之间的唯一接缝。
//!
//! 连接层只依赖 [`Recovery`]——取候选（定位器 [`Locator`]，测试可注入模拟结果）、得到换址
//! 决策（[`plan`]）、把"等待用户选择 / 已自动找回"通知桌面主窗口。本模块不发起登录、
//! 不读凭据、不改连接配置；目标身份与授权的校验仍由各连接层在自己的握手里完成。
use super::{lookup, parse, table, Candidate};
use serde::Serialize;
use std::{collections::BTreeMap, net::Ipv4Addr, sync::Arc};
use tokio::sync::broadcast;

/// 一次查询的结果：绑定 MAC 的全部候选，以及被查明已易主的地址。
#[derive(Debug, Default)]
pub struct Found {
    pub candidates: Vec<Candidate>,
    /// `ips` 中"有效邻居记录明确属于其它 MAC"的地址。
    pub foreign: Vec<Ipv4Addr>,
}

/// 候选定位器：连接层取发现结果的唯一入口。生产实现读本机邻居表与未过期的扫描缓存；
/// 测试注入模拟结果，不碰真实邻居表。
pub trait Locator: Send + Sync {
    fn locate(&self, mac: &str, ips: &[Ipv4Addr]) -> Result<Found, String>;
}

/// 本机邻居表 ∪ 未过期的扫描缓存。只读已有结果，不发起扫描。
pub struct Local;

impl Locator for Local {
    fn locate(&self, mac: &str, ips: &[Ipv4Addr]) -> Result<Found, String> {
        let target = parse(mac)?;
        let rows = table()?;
        Ok(Found {
            candidates: lookup(&rows, Some(target), None)?.candidates,
            // 只有可达记录才算数：缺少记录或已过期都不代表地址易主。
            foreign: rows
                .iter()
                .filter(|r| r.reachable && r.mac != target && ips.contains(&r.ip))
                .map(|r| r.ip)
                .collect(),
        })
    }
}

/// 配置地址解析出的 IPv4:字面量直接返回;主机名沿用现有 DNS / mDNS 解析,解析失败
/// 视为未知(此时所有有效候选都算新候选)。
pub(crate) async fn original_ips(host: &str) -> Vec<Ipv4Addr> {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match host.parse::<Ipv4Addr>() {
        Ok(ip) => vec![ip],
        Err(_) => super::resolved_ips(host)
            .await
            .unwrap_or_default()
            .iter()
            .filter_map(|ip| ip.parse::<Ipv4Addr>().ok())
            .collect(),
    }
}

/// 换址决策。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// 没有可用的候选，或原地址仍可用：保持原样。
    None,
    /// 唯一新候选：允许自动尝试一次。
    One(Candidate),
    /// 多个新候选（含出口不明的地址）：等待用户选择，不轮流试连。
    Ask(Vec<Candidate>),
}

/// 原目标失败后的换址决策（纯函数）。`original` 是配置地址解析出的 IP，`failed` 是
/// 本轮已失败的地址（含已试过的候选）。
///
/// - 原地址仍可用（在候选中、可达且本轮未失败）→ 不换址、不提示；
/// - 新候选只取直连、可达且归属明确的记录，按 IP 去重，排除原地址与本轮已失败的地址；
///   同一 IP 出现在多个本机出口视为出口不明，不用于自动换址；
/// - 唯一新候选 → [`Plan::One`]；多个 → [`Plan::Ask`]；没有 → [`Plan::None`]。
pub fn plan(candidates: &[Candidate], original: &[Ipv4Addr], failed: &[Ipv4Addr]) -> Plan {
    let usable = |c: &Candidate| c.reachable && !c.ambiguous;
    if candidates
        .iter()
        .any(|c| usable(c) && original.contains(&c.ip) && !failed.contains(&c.ip))
    {
        return Plan::None;
    }
    let mut fresh: BTreeMap<Ipv4Addr, Vec<Candidate>> = BTreeMap::new();
    for c in candidates
        .iter()
        .filter(|c| usable(c) && !original.contains(&c.ip) && !failed.contains(&c.ip))
    {
        fresh.entry(c.ip).or_default().push(c.clone());
    }
    let mut list: Vec<Candidate> = fresh
        .into_values()
        .map(|mut rows| {
            // 同一（IP, 出口）的重复记录已合并；仍有多个出口即出口不明
            if rows.iter().any(|r| r.interface != rows[0].interface) {
                rows[0].ambiguous = true;
            }
            rows.swap_remove(0)
        })
        .collect();
    match list.len() {
        0 => Plan::None,
        1 if !list[0].ambiguous => Plan::One(list.swap_remove(0)),
        _ => Plan::Ask(list),
    }
}

/// 发起连接尝试的入口。前端据此决定"连接一次"之后重试什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// 终端会话（打开实例）
    Session,
    /// 设备管理页的"测试连接"
    Test,
    /// 文件面板
    Files,
    /// 特权命令（sudo / 服务控制）
    Exec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Ssh,
    Remote,
}

/// 推给桌面主窗口的换址通知：要么 `used` 有值（已自动找回并连上），要么给出
/// `candidates` 等待用户选择。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Notice {
    pub kind: Kind,
    /// SSH 设备 id 或远程设备 id。
    pub id: String,
    pub origin: Origin,
    /// 配置中的主机地址。
    pub host: String,
    /// 原目标的失败摘要。
    pub reason: String,
    pub candidates: Vec<Candidate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used: Option<Ipv4Addr>,
    /// 仅 SSH 认证成功后提供，一次性确认本次找回结果。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub save_token: Option<String>,
}

struct Inner {
    source: Box<dyn Locator>,
    events: broadcast::Sender<Notice>,
}

/// 找回服务。挂在两个连接管理器上（装配点共享同一实例），跨热重启保留。
#[derive(Clone)]
pub struct Recovery(Arc<Inner>);

impl Recovery {
    pub fn new(source: Box<dyn Locator>) -> Self {
        Self(Arc::new(Inner {
            source,
            events: broadcast::channel(64).0,
        }))
    }

    /// 生产组装点：本机邻居表 + 扫描缓存。
    pub fn local() -> Self {
        Self::new(Box::new(Local))
    }

    /// 订阅换址通知（桌面壳转发给主窗口）。
    pub fn subscribe(&self) -> broadcast::Receiver<Notice> {
        self.0.events.subscribe()
    }

    /// 是否有人在接收通知。无界面形态（headless / 独立 ss-server）没有订阅者：等待
    /// 用户选择不会有人来决定，连接层据此跳过"暂停重试"，照常按原地址重连。
    pub fn watched(&self) -> bool {
        self.0.events.receiver_count() > 0
    }

    /// 换址规划。读表失败按"没有候选"处理——找回只是尽力而为，不改变原错误。
    pub(crate) fn plan(&self, mac: &str, original: &[Ipv4Addr], failed: &[Ipv4Addr]) -> Plan {
        self.0
            .source
            .locate(mac, &[])
            .map(|found| plan(&found.candidates, original, failed))
            .unwrap_or_else(|e| {
                tracing::debug!("地址找回查询失败: {e}");
                Plan::None
            })
    }

    /// `ips` 中已被有效邻居记录证明属于其它 MAC 的地址：不应再向它们拨号。
    pub(crate) fn foreign(&self, mac: &str, ips: &[Ipv4Addr]) -> Vec<Ipv4Addr> {
        self.0
            .source
            .locate(mac, ips)
            .map(|found| found.foreign)
            .unwrap_or_default()
    }

    /// 用户选定候选后的复核：该地址此刻仍解析到绑定 MAC，且可达、归属明确。
    pub fn confirm(&self, mac: &str, ip: Ipv4Addr) -> Result<Candidate, String> {
        self.0
            .source
            .locate(mac, &[ip])?
            .candidates
            .into_iter()
            .find(|c| c.ip == ip && c.reachable && !c.ambiguous)
            .ok_or_else(|| "候选地址已失效或不再属于绑定的设备，请重新查找".to_owned())
    }

    pub(crate) fn announce(&self, notice: Notice) {
        let _ = self.0.events.send(notice);
    }
}

impl std::fmt::Debug for Recovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Recovery")
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::discovery::Source;

    pub(super) const MAC: &str = "02:00:00:00:00:11";

    pub(super) fn at(last: u8) -> Candidate {
        Candidate {
            ip: Ipv4Addr::new(192, 0, 2, last),
            interface: 3,
            reachable: true,
            ambiguous: false,
            source: Source::Neighbor,
            observed_at: 1,
        }
    }

    pub(super) fn ip(last: u8) -> Ipv4Addr {
        Ipv4Addr::new(192, 0, 2, last)
    }

    /// 设计文档"查到多个 IP 时怎么办"五行场景，外加去重、出口不明、过期与已失败地址。
    #[test]
    fn plan_follows_single_candidate_rules() {
        let both = [at(20), at(21)];
        // 原地址可用：继续使用，不换址
        assert_eq!(plan(&both, &[ip(20)], &[]), Plan::None);
        // .20 本轮失败 → 排除它，.21 是唯一新候选
        assert_eq!(plan(&both, &[ip(20)], &[ip(20)]), Plan::One(at(21)));
        // 原地址失效，只有一个新地址
        assert_eq!(plan(&[at(42)], &[ip(20)], &[ip(20)]), Plan::One(at(42)));
        // 两个新地址：等待用户选择
        assert_eq!(
            plan(&[at(42), at(43)], &[ip(20)], &[ip(20)]),
            Plan::Ask(vec![at(42), at(43)])
        );
        // 无匹配，或只剩本轮已失败的地址
        assert_eq!(plan(&[], &[ip(20)], &[ip(20)]), Plan::None);
        assert_eq!(plan(&[at(20)], &[ip(20)], &[ip(20)]), Plan::None);
        // 本轮已试过的候选不再出现
        assert_eq!(
            plan(&[at(42), at(43)], &[ip(20)], &[ip(20), ip(42)]),
            Plan::One(at(43))
        );
        // 原地址解析结果未知时，所有有效候选都算新候选
        assert_eq!(plan(&[at(42)], &[], &[]), Plan::One(at(42)));
    }

    #[test]
    fn plan_rejects_unconfirmed_ambiguous_and_multi_exit_matches() {
        let stale = Candidate {
            reachable: false,
            ..at(42)
        };
        let contested = Candidate {
            ambiguous: true,
            ..at(43)
        };
        assert_eq!(plan(&[stale, contested], &[ip(20)], &[ip(20)]), Plan::None);
        // 同一 IP、同一出口的重复记录合并为一条
        assert_eq!(
            plan(&[at(42), at(42)], &[ip(20)], &[ip(20)]),
            Plan::One(at(42))
        );
        // 同一 IP 出现在两个本机出口：出口不明，不自动换址
        let other_exit = Candidate {
            interface: 4,
            ..at(42)
        };
        let mut unclear = at(42);
        unclear.ambiguous = true;
        assert_eq!(
            plan(&[at(42), other_exit], &[ip(20)], &[ip(20)]),
            Plan::Ask(vec![unclear])
        );
    }

    /// 可注入的发现来源：连接层测试用模拟结果驱动换址决策，不碰真实邻居表。
    struct Fake(Vec<Candidate>);

    impl Locator for Fake {
        fn locate(&self, mac: &str, ips: &[Ipv4Addr]) -> Result<Found, String> {
            assert_eq!(mac, MAC);
            Ok(Found {
                candidates: self.0.clone(),
                foreign: ips
                    .iter()
                    .filter(|candidate| **candidate == ip(9))
                    .copied()
                    .collect(),
            })
        }
    }

    #[test]
    fn recovery_uses_injected_source() {
        let recovery = Recovery::new(Box::new(Fake(vec![at(42), at(43)])));
        assert_eq!(
            recovery.plan(MAC, &[ip(20)], &[ip(20)]),
            Plan::Ask(vec![at(42), at(43)])
        );
        assert_eq!(recovery.confirm(MAC, ip(42)), Ok(at(42)));
        assert!(
            recovery.confirm(MAC, ip(44)).is_err(),
            "未发现的地址不能通过复核"
        );
        assert_eq!(recovery.foreign(MAC, &[ip(9), ip(20)]), vec![ip(9)]);

        let mut rx = recovery.subscribe();
        let notice = Notice {
            kind: Kind::Ssh,
            id: "h1".into(),
            origin: Origin::Session,
            host: "192.0.2.20".into(),
            reason: "连接超时".into(),
            candidates: vec![at(42)],
            used: Some(ip(42)),
            save_token: None,
        };
        recovery.announce(notice.clone());
        assert_eq!(rx.try_recv().unwrap(), notice);
        let json = serde_json::to_value(&notice).unwrap();
        assert_eq!(json["kind"], "ssh");
        assert_eq!(json["candidates"][0]["observedAt"], 1);
        assert_eq!(json["candidates"][0]["source"], "neighbor");
    }
}
