//! Windows：邻居表经 GetIpNetTable2，接口地址经 GetAdaptersAddresses。均只读，无需管理员权限。
use super::{Interface, Neighbor};
use std::{net::Ipv4Addr, ptr};

pub(super) fn neighbors() -> Result<Vec<Neighbor>, String> {
    use windows_sys::Win32::{
        Foundation::ERROR_NO_DATA,
        NetworkManagement::IpHelper::{
            FreeMibTable, GetIpNetTable2, MIB_IPNET_ROW2, MIB_IPNET_TABLE2,
        },
        Networking::WinSock::{
            NlnsDelay, NlnsPermanent, NlnsProbe, NlnsReachable, NlnsStale, AF_INET,
        },
    };
    struct Table(*mut MIB_IPNET_TABLE2);
    impl Drop for Table {
        fn drop(&mut self) {
            // SAFETY: only owns successful, non-null GetIpNetTable2 results.
            unsafe { FreeMibTable(self.0.cast()) };
        }
    }
    let mut raw = ptr::null_mut();
    // SAFETY: raw is writable and the OS initializes it on success.
    let status = unsafe { GetIpNetTable2(AF_INET, &mut raw) };
    if status == ERROR_NO_DATA {
        return Ok(vec![]);
    }
    if status != 0 {
        return Err(format!(
            "读取邻居表失败：{}",
            std::io::Error::from_raw_os_error(status as i32)
        ));
    }
    if raw.is_null() {
        return Err("邻居表为空指针".into());
    }
    let table = Table(raw);
    // SAFETY: the OS allocation contains NumEntries consecutive rows after the
    // aligned header. Take a raw pointer to the flexible array, not a Rust &[T; 1].
    let rows = unsafe {
        std::slice::from_raw_parts(
            std::ptr::addr_of!((*table.0).Table).cast::<MIB_IPNET_ROW2>(),
            (*table.0).NumEntries as usize,
        )
    };
    Ok(rows
        .iter()
        .filter_map(|r| {
            // SAFETY: AF_INET was requested. The flags union overlays a byte
            // whose two low bits mean IsRouter and IsUnreachable.
            if r.PhysicalAddressLength != 6
                || unsafe { r.Anonymous.Flags } & 3 != 0
                || ![
                    NlnsReachable,
                    NlnsStale,
                    NlnsDelay,
                    NlnsProbe,
                    NlnsPermanent,
                ]
                .contains(&r.State)
            {
                return None;
            }
            let ip = Ipv4Addr::from(unsafe { r.Address.Ipv4.sin_addr.S_un.S_addr }.to_ne_bytes());
            let mac = r.PhysicalAddress[..6].try_into().ok()?;
            Neighbor::new(mac, ip, r.InterfaceIndex, r.State == NlnsReachable)
        })
        .collect())
}

pub(super) fn interfaces() -> Result<Vec<Interface>, String> {
    use windows_sys::Win32::{
        Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA},
        NetworkManagement::IpHelper::{
            GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
            GAA_FLAG_SKIP_MULTICAST,
        },
        Networking::WinSock::AF_INET,
    };
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let error = |code: u32| {
        format!(
            "读取本机网络接口失败：{}",
            std::io::Error::from_raw_os_error(code as i32)
        )
    };
    // SAFETY: 不向系统写入任何值；循环内各次调用的差别只在缓冲区长度。
    unsafe {
        let mut size = 0u32;
        for _ in 0..3 {
            // 指针宽度对齐的缓冲区：返回的链表节点直接写在其中
            let mut buf = vec![0usize; size as usize / std::mem::size_of::<usize>() + 1];
            let status = GetAdaptersAddresses(
                u32::from(AF_INET),
                flags,
                ptr::null(),
                buf.as_mut_ptr().cast(),
                &mut size,
            );
            if status == ERROR_NO_DATA {
                return Ok(vec![]);
            }
            if status == ERROR_BUFFER_OVERFLOW {
                continue; // 接口列表在量长度与读取之间可能增长
            }
            if status != 0 {
                return Err(error(status));
            }
            return Ok(walk(buf.as_mut_ptr().cast()));
        }
    }
    Err("读取本机网络接口失败：接口列表持续变化，请重试".into())
}

// SAFETY: `head` 指向 GetAdaptersAddresses 成功写入缓冲区的链表，Next 以空指针结尾。
unsafe fn walk(
    mut head: *mut windows_sys::Win32::NetworkManagement::IpHelper::IP_ADAPTER_ADDRESSES_LH,
) -> Vec<Interface> {
    use windows_sys::Win32::{
        NetworkManagement::{IpHelper::IF_TYPE_SOFTWARE_LOOPBACK, Ndis::IfOperStatusUp},
        Networking::WinSock::{AF_INET, SOCKADDR_IN},
    };
    let mut out = Vec::new();
    while !head.is_null() {
        let adapter = &*head;
        head = adapter.Next;
        // SAFETY: 匿名联合的两个字段重叠，IfIndex 即 Alignment 的低 32 位。
        let index = unsafe { adapter.Anonymous1.Anonymous.IfIndex };
        if index == 0
            || adapter.IfType == IF_TYPE_SOFTWARE_LOOPBACK
            || adapter.OperStatus != IfOperStatusUp
        {
            continue;
        }
        let name = wide(adapter.FriendlyName);
        let mut node = adapter.FirstUnicastAddress;
        while !node.is_null() {
            let unicast = &*node;
            node = unicast.Next;
            let address = unicast.Address;
            if address.lpSockaddr.is_null()
                || address.iSockaddrLength < 16 // sockaddr_in 不足 16 字节即不是完整 IPv4 地址
                || (*address.lpSockaddr).sa_family != AF_INET
            {
                continue;
            }
            let sin = &*(address.lpSockaddr as *const SOCKADDR_IN);
            out.push(Interface {
                index,
                name: name.clone(),
                address: Ipv4Addr::from(sin.sin_addr.S_un.S_addr.to_ne_bytes()),
                prefix: unicast.OnLinkPrefixLength,
            });
        }
    }
    out
}

// SAFETY: `text` 为空指针或以 NUL 结尾的 UTF-16 串。
unsafe fn wide(text: windows_sys::core::PWSTR) -> String {
    if text.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *text.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
}
