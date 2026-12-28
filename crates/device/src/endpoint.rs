//! Shared endpoint resolution. Only query the requested name, never browse services.
use futures_util::{stream::FuturesUnordered, StreamExt};
use simple_dns::{rdata::RData, Name, Packet, PacketFlag, Question, CLASS, QCLASS, QTYPE, TYPE};
use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    net::{TcpStream, UdpSocket},
    time::{sleep, timeout},
};

type Addresses = Vec<SocketAddr>;
type Cache = HashMap<String, (Instant, Addresses)>;
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);

fn answers(data: &[u8], id: u16, host: &str) -> Vec<(IpAddr, u32)> {
    let Ok(packet) = Packet::parse(data) else {
        return vec![];
    };
    if packet.id() != id || !packet.has_flags(PacketFlag::RESPONSE) {
        return vec![];
    }
    packet
        .answers
        .into_iter()
        .filter_map(|rr| {
            if rr.class != CLASS::IN
                || rr.ttl == 0
                || !rr.name.to_string().eq_ignore_ascii_case(host)
            {
                return None;
            }
            let ip = match rr.rdata {
                RData::A(a) => IpAddr::V4(Ipv4Addr::from(a.address)),
                RData::AAAA(a) => IpAddr::V6(Ipv6Addr::from(a.address)),
                _ => return None,
            };
            (!ip.is_unspecified() && !ip.is_multicast() && !ip.is_loopback())
                .then_some((ip, rr.ttl))
        })
        .collect()
}

// Legacy unicast replies to ephemeral ports avoid competing with the OS on UDP 5353.
async fn query_interface(ip: Ipv4Addr, index: u32, host: &str) -> Option<(Addresses, u32)> {
    let socket = UdpSocket::bind((ip, 0)).await.ok()?;
    socket2::SockRef::from(&socket)
        .set_multicast_if_v4(&ip)
        .ok()?;
    socket.set_multicast_ttl_v4(255).ok()?;
    let id = uuid::Uuid::new_v4().as_u128() as u16;
    for kind in [TYPE::A, TYPE::AAAA] {
        let mut query = Packet::new_query(id);
        query.questions.push(Question::new(
            Name::new(host).ok()?,
            QTYPE::TYPE(kind),
            QCLASS::CLASS(CLASS::IN),
            false,
        ));
        socket
            .send_to(&query.build_bytes_vec().ok()?, "224.0.0.251:5353")
            .await
            .ok()?;
    }
    let mut buf = [0; 4096];
    let mut out = vec![];
    let mut ttl = 120;
    let mut deadline = tokio::time::Instant::now() + Duration::from_millis(750);
    while let Ok(Ok((len, peer))) =
        tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await
    {
        if peer.port() != 5353 {
            continue;
        }
        for (ip, seconds) in answers(&buf[..len], id, host) {
            let mut addr = SocketAddr::new(ip, 0);
            if let SocketAddr::V6(v6) = &mut addr {
                if v6.ip().is_unicast_link_local() {
                    v6.set_scope_id(index);
                }
            }
            if out.is_empty() {
                deadline = tokio::time::Instant::now() + Duration::from_millis(25);
            }
            if !out.contains(&addr) {
                out.push(addr);
            }
            ttl = ttl.min(seconds);
        }
        if out.iter().any(SocketAddr::is_ipv4) && out.iter().any(SocketAddr::is_ipv6) {
            break;
        }
    }
    (!out.is_empty()).then_some((out, ttl))
}

async fn mdns(host: &str) -> Option<(Addresses, u32)> {
    let interfaces = tokio::task::spawn_blocking(if_addrs::get_if_addrs)
        .await
        .ok()?
        .ok()?;
    let mut pending = FuturesUnordered::new();
    for iface in interfaces {
        if !iface.is_oper_up() || iface.is_loopback() {
            continue;
        }
        if let IpAddr::V4(ip) = iface.ip() {
            pending.push(query_interface(ip, iface.index.unwrap_or(0), host));
        }
    }
    while let Some(result) = pending.next().await {
        if result.is_some() {
            return result;
        }
    }
    None
}

fn normalize(host: &str) -> String {
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
        .to_ascii_lowercase()
}

async fn system(host: &str) -> io::Result<Addresses> {
    let addrs: Addresses = tokio::net::lookup_host((host, 0))
        .await
        .map_err(|e| io::Error::new(e.kind(), format!("域名解析失败 {host}: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(io::Error::other(format!("域名解析无结果: {host}")));
    }
    Ok(addrs)
}

fn cached_addresses(name: &str) -> Option<Addresses> {
    CACHE
        .lock()
        .unwrap()
        .get(name)
        .filter(|(until, _)| *until > Instant::now())
        .map(|(_, addrs)| addrs.clone())
}

async fn resolve(host: &str) -> io::Result<(Addresses, bool)> {
    if let Ok(ip) = host.parse() {
        return Ok((vec![SocketAddr::new(ip, 0)], false));
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    if !name.ends_with(".local") {
        return system(host).await.map(|a| (a, false));
    }
    if let Some(addrs) = cached_addresses(name) {
        return Ok((addrs, true));
    }
    // Give mDNS a short head start: blocking OS lookups can't be cancelled once started.
    let fallback = async {
        sleep(Duration::from_millis(80)).await;
        system(host).await
    };
    let direct = mdns(name);
    tokio::pin!(fallback, direct);
    let result = tokio::select! {
        r = &mut direct => match r {
            Some(answer) => answer,
            None => return fallback.await.map(|a| (a, false)),
        },
        r = &mut fallback => match r {
            Ok(addrs) => return Ok((addrs, false)),
            Err(error) => direct.await.ok_or(error)?,
        },
    };
    let (addrs, ttl) = result;
    let mut cache = CACHE.lock().unwrap();
    cache.retain(|_, (until, _)| *until > Instant::now());
    if cache.len() < 256 {
        cache.insert(
            name.to_owned(),
            (
                Instant::now() + Duration::from_secs(ttl.into()),
                addrs.clone(),
            ),
        );
    }
    Ok((addrs, false))
}

/// Snapshot for the details dialog; never substitute these IPs for the TLS/SSH identity.
pub async fn resolved_ips(host: &str) -> Result<Vec<String>, String> {
    let (addrs, _) = timeout(Duration::from_secs(8), resolve(&normalize(host)))
        .await
        .map_err(|_| "域名解析超时".to_owned())?
        .map_err(|e| e.to_string())?;
    let mut ips = vec![];
    for addr in addrs {
        let ip = addr.ip().to_string();
        if !ips.contains(&ip) {
            ips.push(ip);
        }
    }
    Ok(ips)
}

fn interleave(addrs: Addresses) -> Addresses {
    let first_v4 = addrs.first().is_some_and(SocketAddr::is_ipv4);
    let (a, b): (Addresses, Addresses) = addrs
        .into_iter()
        .partition(|addr| addr.is_ipv4() == first_v4);
    let mut out = vec![];
    for i in 0..a.len().max(b.len()) {
        out.extend(a.get(i));
        out.extend(b.get(i));
    }
    out
}

async fn dial(addrs: Addresses, port: u16) -> io::Result<TcpStream> {
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "无可用地址",
        ));
    }
    let mut candidates = interleave(addrs).into_iter();
    let mut pending = FuturesUnordered::new();
    loop {
        if let Some(mut addr) = candidates.next() {
            addr.set_port(port);
            pending.push(TcpStream::connect(addr));
        }
        tokio::select! {
            Some(result) = pending.next() => match result {
                Ok(stream) => return Ok(stream),
                Err(e) if pending.is_empty() && candidates.len() == 0 => return Err(e),
                Err(_) => continue,
            },
            _ = sleep(Duration::from_millis(250)), if candidates.len() > 0 => {}
        }
    }
}

pub(crate) async fn connect(host: &str, port: u16) -> io::Result<TcpStream> {
    let host = normalize(host);
    let (addrs, cached) = timeout(Duration::from_secs(8), resolve(&host))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("域名解析超时: {host}")))??;
    let key = host.strip_suffix('.').unwrap_or(&host);
    if cached {
        if let Ok(Ok(stream)) = timeout(Duration::from_secs(2), dial(addrs, port)).await {
            return Ok(stream);
        }
        CACHE.lock().unwrap().remove(key);
        let (fresh, _) = resolve(&host).await?;
        return dial(fresh, port).await;
    }
    dial(addrs, port).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_reply_and_ttl() {
        let mut packet = *b"\x00\x7b\x84\x00\x00\x00\x00\x01\x00\x00\x00\x00\x04node\x05local\x00\x00\x01\x00\x01\x00\x00\x00\x0a\x00\x04\xc0\x00\x02\x01";
        assert_eq!(
            answers(&packet, 123, "NODE.local"),
            vec![("192.0.2.1".parse().unwrap(), 10)]
        );
        assert!(answers(&packet, 124, "node.local").is_empty());
        assert!(answers(&packet, 123, "other.local").is_empty());
        assert!(answers(&packet[..20], 123, "node.local").is_empty());
        packet[31] = 0;
        assert!(answers(&packet, 123, "node.local").is_empty());
    }

    #[tokio::test]
    async fn cache_expiry_and_case() {
        let addr = "192.0.2.1:0".parse().unwrap();
        CACHE.lock().unwrap().insert(
            "sample.local".into(),
            (Instant::now() + Duration::from_secs(60), vec![addr]),
        );
        assert_eq!(resolved_ips("Sample.LOCAL.").await.unwrap(), ["192.0.2.1"]);
        CACHE
            .lock()
            .unwrap()
            .insert("sample.local".into(), (Instant::now(), vec![addr]));
        assert!(cached_addresses("sample.local").is_none());
        CACHE.lock().unwrap().remove("sample.local");
    }

    #[test]
    fn alternates_families() {
        let a = "[::1]:0".parse().unwrap();
        let b = "[::2]:0".parse().unwrap();
        let c = "127.0.0.1:0".parse().unwrap();
        assert_eq!(interleave(vec![a, b, c]), vec![a, c, b]);
        assert_eq!(interleave(vec![c, a, b]), vec![c, a, b]);
    }

    #[tokio::test]
    async fn literals_and_fallback() {
        assert_eq!(resolved_ips("[::1]").await.unwrap(), ["::1"]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stream = dial(vec!["[::1]:0".parse().unwrap(), addr], addr.port())
            .await
            .unwrap();
        assert_eq!(stream.peer_addr().unwrap(), addr);
        assert!(connect("localhost", addr.port()).await.is_ok());
    }

    #[tokio::test]
    #[ignore = "set SS_TEST_LOCAL_HOST to a reachable .local hostname"]
    async fn measure_local() {
        let host = std::env::var("SS_TEST_LOCAL_HOST").unwrap();
        let start = Instant::now();
        let baseline = system(&host).await;
        println!("system {:?} {baseline:?}", start.elapsed());
        for _ in 0..3 {
            CACHE.lock().unwrap().remove(&host);
            let start = Instant::now();
            let result = resolved_ips(&host).await.unwrap();
            println!("fresh {:?} {result:?}", start.elapsed());
            let start = Instant::now();
            assert!(resolve(&host).await.unwrap().1);
            println!("cached {:?}", start.elapsed());
        }
        for port in [22, 18700] {
            CACHE.lock().unwrap().remove(&host);
            let start = Instant::now();
            let result = timeout(Duration::from_secs(10), connect(&host, port)).await;
            println!(
                "port {port} {:?} {:?}",
                start.elapsed(),
                result.map(|r| r.map(|s| s.peer_addr()))
            );
        }
    }
}
