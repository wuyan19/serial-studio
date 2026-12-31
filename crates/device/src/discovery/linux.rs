//! Read the local kernel's IPv4 neighbor cache via a private NETLINK_ROUTE socket.
use super::Neighbor;
use std::net::Ipv4Addr;

#[cfg(target_os = "linux")]
pub(super) fn neighbors() -> Result<Vec<Neighbor>, String> {
    use std::{
        io,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
    };
    let error = || format!("读取 Linux 邻居表失败：{}", io::Error::last_os_error());
    // SAFETY: socket returns a new descriptor, owned exactly once after success.
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_ROUTE,
        )
    };
    if fd < 0 {
        return Err(error());
    }
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    let fd = socket.as_raw_fd();
    let timeout = libc::timeval {
        tv_sec: 2,
        tv_usec: 0,
    };
    // SAFETY: timeout is a live timeval. No multicast group subscription or
    // userspace destination: a fresh netlink socket defaults to the kernel.
    if unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&timeout as *const libc::timeval).cast(),
            std::mem::size_of_val(&timeout) as _,
        )
    } != 0
    {
        return Err(error());
    }
    // nlmsghdr (16 bytes) followed by ndmsg (12 bytes); all integers native endian.
    let mut request = [0u8; 28];
    request[..4].copy_from_slice(&28u32.to_ne_bytes());
    request[4..6].copy_from_slice(&libc::RTM_GETNEIGH.to_ne_bytes());
    request[6..8].copy_from_slice(&((libc::NLM_F_REQUEST | libc::NLM_F_DUMP) as u16).to_ne_bytes());
    request[8..12].copy_from_slice(&1u32.to_ne_bytes());
    request[16] = libc::AF_INET as u8;
    // SAFETY: buffer sizes passed to send/recv match the live slices.
    if unsafe { libc::send(fd, request.as_ptr().cast(), request.len(), 0) }
        != request.len() as isize
    {
        return Err(error());
    }
    let mut rows = Vec::new();
    let mut buf = vec![0u8; 65536];
    loop {
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), libc::MSG_TRUNC) };
        if n < 0 {
            return Err(error());
        }
        if n == 0 || n as usize > buf.len() {
            return Err("Linux 邻居表响应不完整".into());
        }
        if datagram(&buf[..n as usize], &mut rows)? {
            return Ok(rows);
        }
    }
}

fn word(b: &[u8]) -> u16 {
    u16::from_ne_bytes([b[0], b[1]])
}
fn int(b: &[u8]) -> u32 {
    u32::from_ne_bytes(b[..4].try_into().unwrap())
}

// Decode only complete kernel messages; an interrupted dump is not a valid snapshot.
fn datagram(mut bytes: &[u8], rows: &mut Vec<Neighbor>) -> Result<bool, &'static str> {
    const INVALID: &str = "Linux 邻居表响应不完整";
    while !bytes.is_empty() {
        if bytes.len() < 16 {
            return Err(INVALID);
        }
        let len = int(bytes) as usize;
        let body = bytes.get(16..len).ok_or(INVALID)?;
        if word(&bytes[6..]) & 0x10 != 0 {
            return Err("邻居表已变化，请重新查询");
        } // NLM_F_DUMP_INTR
        match word(&bytes[4..]) {
            3 if body.is_empty() || (body.len() >= 4 && int(body) == 0) => return Ok(true), // NLMSG_DONE
            2..=4 => return Err("内核无法提供完整的邻居表"),
            28 => {
                // RTM_NEWNEIGH
                if let Some(row) = decode(body) {
                    rows.push(row);
                }
            }
            _ => {}
        }
        bytes = bytes.get(len.next_multiple_of(4)..).unwrap_or_default();
    }
    Ok(false)
}

fn decode(msg: &[u8]) -> Option<Neighbor> {
    let mut attrs = msg.get(12..)?;
    // AF_INET, no proxy/router records. NUD_REACHABLE alone confirms freshness.
    if msg[0] != 2 || msg[10] & 0x88 != 0 {
        return None;
    }
    let state = word(&msg[8..]);
    if !matches!(state, 2 | 4 | 8 | 16 | 128) {
        return None;
    }
    let mut ip = None;
    let mut mac = None;
    while attrs.len() >= 4 {
        let len = word(attrs) as usize;
        let value = attrs.get(4..len)?;
        match word(&attrs[2..]) {
            1 => ip = Some(Ipv4Addr::from(<[u8; 4]>::try_from(value).ok()?)), // NDA_DST
            2 => mac = Some(value.try_into().ok()?),                          // NDA_LLADDR
            _ => {}
        }
        attrs = attrs.get(len.next_multiple_of(4)..).unwrap_or_default();
    }
    Neighbor::new(mac?, ip?, int(&msg[4..]), state == 2)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn linux_cache_records() {
        let mut msg = [0u8; 32];
        msg[0] = 2;
        msg[4..8].copy_from_slice(&7u32.to_ne_bytes());
        msg[8..10].copy_from_slice(&2u16.to_ne_bytes());
        for (offset, len, kind) in [(12, 8u16, 1u16), (20, 10, 2)] {
            msg[offset..offset + 2].copy_from_slice(&len.to_ne_bytes());
            msg[offset + 2..offset + 4].copy_from_slice(&kind.to_ne_bytes());
        }
        msg[16..20].copy_from_slice(&[192, 0, 2, 5]);
        msg[24..30].copy_from_slice(&[2, 0, 0, 0, 0, 5]);
        let row = decode(&msg).unwrap();
        assert_eq!(row.interface, 7);
        assert_eq!(row.ip.octets(), [192, 0, 2, 5]);
        assert_eq!(row.mac, [2, 0, 0, 0, 0, 5]);
        assert!(row.reachable);
        for n in 0..30 {
            assert!(decode(&msg[..n]).is_none());
        }
        msg[8..10].copy_from_slice(&4u16.to_ne_bytes());
        assert!(!decode(&msg).unwrap().reachable);
        msg[10] = 0x80;
        assert!(decode(&msg).is_none());
        msg[10] = 0;
        msg[8..10].copy_from_slice(&32u16.to_ne_bytes());
        assert!(decode(&msg).is_none());
        let mut done = [0u8; 16];
        done[..4].copy_from_slice(&16u32.to_ne_bytes());
        done[4..6].copy_from_slice(&3u16.to_ne_bytes());
        assert!(datagram(&done, &mut vec![]).unwrap());
        assert!(datagram(&done[..15], &mut vec![]).is_err());
    }
}
