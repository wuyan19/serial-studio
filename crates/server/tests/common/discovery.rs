//! 模拟的发现结果：给地址找回的集成测试注入"绑定 MAC 的候选地址"。
//! 不碰真实邻居表，也不向局域网发任何包——候选都落在回环段，由测试自己起服务。
#![allow(dead_code)]

use ss_server::discovery::{Candidate, Found, Locator, Recovery};
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub const MAC: &str = "02:00:00:00:00:11";

/// 两条连接（SSH 与远程服务）共用的绑定 MAC，验证"可绑定相同 MAC、互不影响"。
#[derive(Default)]
pub struct Discovered {
    pub candidates: Mutex<Vec<Candidate>>,
    /// 配置地址"已被有效邻居记录证明属于其它设备"时放这里。
    pub foreign: Mutex<Vec<Ipv4Addr>>,
    /// 被查询的次数——未绑定 MAC 的连接不得查询；等待用户选择期间不应继续增长。
    pub lookups: AtomicUsize,
}

pub struct Simulated(pub Arc<Discovered>);

impl Locator for Simulated {
    fn locate(&self, mac: &str, ips: &[Ipv4Addr]) -> Result<Found, String> {
        assert_eq!(mac, MAC, "只用绑定的 MAC 查询");
        self.0.lookups.fetch_add(1, Ordering::SeqCst);
        Ok(Found {
            candidates: self.0.candidates.lock().unwrap().clone(),
            foreign: self
                .0
                .foreign
                .lock()
                .unwrap()
                .iter()
                .copied()
                .filter(|ip| ips.contains(ip))
                .collect(),
        })
    }
}

/// 绑定 MAC 的候选地址：`127.0.0.<octet>`，可达且归属明确。
pub fn candidate(octet: u8) -> Candidate {
    Candidate {
        ip: Ipv4Addr::new(127, 0, 0, octet),
        interface: 7,
        reachable: true,
        ambiguous: false,
        source: ss_server::discovery::Source::Neighbor,
        observed_at: 1,
    }
}

pub fn discovered(candidates: &[Candidate]) -> Arc<Discovered> {
    Arc::new(Discovered {
        candidates: Mutex::new(candidates.to_vec()),
        ..Default::default()
    })
}

pub fn recovery(found: &Arc<Discovered>) -> Recovery {
    Recovery::new(Box::new(Simulated(Arc::clone(found))))
}
