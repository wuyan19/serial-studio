//! 在线绑定只读取当前连接的套接字端点和系统邻居表，不使用历史发现结果。
use super::{interfaces, lookup, neighbors, Interface, Neighbor};
use serde::Serialize;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peer {
    local: SocketAddr,
    remote: SocketAddr,
}

#[derive(Debug, Serialize)]
pub struct OnlineBinding {
    pub ip: Ipv4Addr,
    pub mac: String,
}

impl Peer {
    // 获取地址失败不影响建连。保留源端口，以便发现查询期间发生的重连。
    pub(crate) fn capture(socket: &tokio::net::TcpStream) -> Option<Self> {
        Some(Self {
            local: socket.local_addr().ok()?,
            remote: socket.peer_addr().ok()?,
        })
    }

    pub fn remote(self) -> SocketAddr {
        self.remote
    }

    pub fn binding(self) -> Result<OnlineBinding, String> {
        let index = self.interface(&interfaces()?)?;
        self.resolve(index, neighbors()?)
    }

    fn interface(self, interfaces: &[Interface]) -> Result<u32, String> {
        let (IpAddr::V4(local), IpAddr::V4(ip)) = (self.local.ip(), self.remote.ip()) else {
            return Err("当前连接使用 IPv6，仅支持直连 IPv4 设备".into());
        };
        if ip.is_loopback() || interfaces.iter().any(|i| i.address == ip) {
            return Err("当前连接指向本机，不能绑定为远程设备".into());
        }
        let mut matches = interfaces.iter().filter(|i| i.address == local);
        let iface = matches.next().ok_or("无法确定当前连接的本机网络接口")?;
        if matches.next().is_some() || iface.index == 0 {
            return Err("本机出口不明确，请手动核对 MAC".into());
        }
        if !(1..=31).contains(&iface.prefix)
            || (u32::from(local) ^ u32::from(ip)).leading_zeros() < iface.prefix.into()
        {
            return Err("对端不在本机出口的直连网段内，无法获取设备 MAC".into());
        }
        Ok(iface.index)
    }

    fn resolve(self, index: u32, mut rows: Vec<Neighbor>) -> Result<OnlineBinding, String> {
        let IpAddr::V4(ip) = self.remote.ip() else {
            return Err("仅支持 IPv4".into());
        };
        rows.retain(|row| row.interface == index && row.ip == ip);
        let mac = lookup(&rows, None, Some(ip))?
            .mac
            .ok_or_else(|| format!("当前接口没有 {ip} 的有效邻居记录，请稍后重试或手动填写"))?;
        Ok(OnlineBinding { ip, mac })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::tests::row;

    fn peer() -> Peer {
        Peer {
            local: "192.0.2.10:50000".parse().unwrap(),
            remote: "192.0.2.11:22".parse().unwrap(),
        }
    }

    #[test]
    fn only_current_interface_and_confirmed_peer_can_bind() {
        let p = peer();
        let mut other = row(11);
        other.interface = 8;
        other.mac[5] = 99;
        let mut stale = row(11);
        stale.reachable = false;
        assert!(p.resolve(3, vec![other.clone(), stale, row(1)]).is_err());
        let binding = p.resolve(3, vec![other.clone(), row(11)]).unwrap();
        assert_eq!(binding.mac, "02:00:00:00:00:11");
        other.interface = 3;
        assert!(p.resolve(3, vec![other, row(11)]).is_err());
    }

    #[test]
    fn reject_routed_local_ambiguous_or_ipv6_peer() {
        let mut p = peer();
        let i = Interface {
            index: 3,
            address: "192.0.2.10".parse().unwrap(),
            prefix: 24,
            name: "eth".into(),
        };
        assert_eq!(p.interface(std::slice::from_ref(&i)).unwrap(), 3);
        assert!(p.interface(&[i.clone(), i.clone()]).is_err());
        for addr in ["192.0.2.10:22", "192.0.3.10:22", "127.0.0.1:22", "[::1]:22"] {
            p.remote = addr.parse().unwrap();
            assert!(p.interface(std::slice::from_ref(&i)).is_err());
        }
    }
}
