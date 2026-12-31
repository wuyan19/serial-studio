//! Darwin publishes IPv4 ARP entries as RTF_LLINFO routing messages.
use super::Neighbor;
use std::net::Ipv4Addr;

#[cfg(target_os = "macos")]
pub(super) fn neighbors() -> Result<Vec<Neighbor>, String> {
    use std::{
        io,
        mem::size_of,
        ptr,
        time::{SystemTime, UNIX_EPOCH},
    };
    let mut mib = [
        libc::CTL_NET,
        libc::PF_ROUTE,
        0,
        libc::AF_INET,
        libc::NET_RT_FLAGS,
        libc::RTF_LLINFO,
    ];
    let read = |mib: &mut [i32], out: *mut libc::c_void, len: &mut usize| {
        // SAFETY: the two callers provide a null sizing request or a buffer of
        // exactly *len writable bytes. No value is written to the kernel.
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as _,
                out,
                len,
                ptr::null_mut(),
                0,
            )
        } == 0
        {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    };
    let error = |e| format!("读取 macOS 邻居表失败：{e}");
    // The table can grow between the size query and the read.
    for _ in 0..3 {
        let mut len = 0;
        read(&mut mib, ptr::null_mut(), &mut len).map_err(error)?;
        if len == 0 {
            return Ok(vec![]);
        }
        let mut buf = vec![0u8; len];
        if let Err(e) = read(&mut mib, buf.as_mut_ptr().cast(), &mut len) {
            if e.raw_os_error() == Some(libc::ENOMEM) {
                continue;
            }
            return Err(error(e));
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut bytes = buf.get(..len).ok_or("macOS 邻居表响应不完整")?;
        let mut rows = vec![];
        let header = size_of::<libc::rt_msghdr>();
        while !bytes.is_empty() {
            let prefix = bytes.get(..header).ok_or("macOS 路由消息头不完整")?;
            // SAFETY: checked header length, integer-only Darwin ABI, alignment not required.
            let h = unsafe { prefix.as_ptr().cast::<libc::rt_msghdr>().read_unaligned() };
            let length = usize::from(h.rtm_msglen);
            let payload = bytes.get(header..length).ok_or("macOS 路由消息长度无效")?;
            bytes = &bytes[length..];
            let skip = libc::RTF_GATEWAY
                | libc::RTF_REJECT
                | libc::RTF_BLACKHOLE
                | libc::RTF_ROUTER
                | libc::RTF_PROXY;
            let required = libc::RTA_DST | libc::RTA_GATEWAY;
            if i32::from(h.rtm_version) != libc::RTM_VERSION
                || h.rtm_flags & skip != 0
                || h.rtm_flags & libc::RTF_LLINFO == 0
                || h.rtm_addrs & required != required
            {
                continue;
            }
            if let Some(row) = decode(payload, h.rtm_rmx.rmx_expire, now) {
                rows.push(row);
            }
        }
        return Ok(rows);
    }
    Err("邻居表已变化，请重新查询".into())
}

// sockaddr_inarp followed by sockaddr_dl. The link address follows a
// variable-length interface name. Permanent records have no freshness signal.
fn decode(payload: &[u8], expires: i32, now: u64) -> Option<Neighbor> {
    let dst = payload.get(..usize::from(*payload.first()?))?;
    if dst.len() < 16 || dst[1] != 2 || u16::from_ne_bytes([dst[14], dst[15]]) & 1 != 0 {
        return None;
    }
    let link = payload.get(dst.len().next_multiple_of(4)..)?;
    let link = link.get(..usize::from(*link.first()?))?;
    if link.len() < 8 || link[1] != 18 || link[6] != 6 {
        return None;
    } // AF_LINK
    let start = 8 + usize::from(link[5]);
    let mac = link.get(start..start + 6)?.try_into().ok()?;
    let ip = Ipv4Addr::new(dst[4], dst[5], dst[6], dst[7]);
    let interface = u32::from(u16::from_ne_bytes([link[2], link[3]]));
    Neighbor::new(mac, ip, interface, expires > 0 && expires as u64 > now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn darwin_variable_length_link_address() {
        let mut entry = [0u8; 36];
        entry[0] = 16;
        entry[1] = 2;
        entry[4..8].copy_from_slice(&[192, 0, 2, 42]);
        entry[16..18].copy_from_slice(&[20, 18]);
        entry[18..20].copy_from_slice(&4u16.to_ne_bytes());
        entry[21..23].copy_from_slice(&[3, 6]);
        entry[24..27].copy_from_slice(b"en0");
        entry[27..33].copy_from_slice(&[2, 0, 0, 0, 0, 42]);
        let row = decode(&entry, 101, 100).unwrap();
        assert_eq!(row.mac, [2, 0, 0, 0, 0, 42]);
        assert_eq!(row.ip.octets(), [192, 0, 2, 42]);
        assert_eq!(row.interface, 4);
        assert!(row.reachable);
        assert!(!decode(&entry, 99, 100).unwrap().reachable);
        assert!(!decode(&entry, 0, 100).unwrap().reachable);
        for n in 0..entry.len() {
            assert!(decode(&entry[..n], 101, 100).is_none());
        }
        entry[22] = 0;
        assert!(decode(&entry, 101, 100).is_none());
        entry[22] = 6;
        entry[21] = 250;
        assert!(decode(&entry, 101, 100).is_none());
    }
}
