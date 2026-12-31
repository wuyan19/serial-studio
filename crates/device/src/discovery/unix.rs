//! Linux / macOS：接口地址与掩码经 getifaddrs（只读）。
use super::Interface;
use std::{ffi::CStr, net::Ipv4Addr};

pub(super) fn interfaces() -> Result<Vec<Interface>, String> {
    struct List(*mut libc::ifaddrs);
    impl Drop for List {
        fn drop(&mut self) {
            // SAFETY: 仅持有 getifaddrs 成功分配的链表，在此恰好释放一次。
            unsafe { libc::freeifaddrs(self.0) };
        }
    }
    let mut raw = std::ptr::null_mut();
    // SAFETY: raw 可写；成功时指向系统拷贝的接口链表。
    if unsafe { libc::getifaddrs(&mut raw) } != 0 {
        return Err(format!(
            "读取本机网络接口失败：{}",
            std::io::Error::last_os_error()
        ));
    }
    let _list = List(raw);
    let mut out = Vec::new();
    let mut node = raw;
    while !node.is_null() {
        // SAFETY: 节点在 freeifaddrs 之前有效，此处只读。
        if let Some(iface) = unsafe { entry(node) } {
            out.push(iface);
        }
        // SAFETY: 同上。
        node = unsafe { (*node).ifa_next };
    }
    Ok(out)
}

// SAFETY: `item` 是 getifaddrs 链表中的有效节点。
unsafe fn entry(item: *const libc::ifaddrs) -> Option<Interface> {
    let item = &*item;
    if item.ifa_addr.is_null() || item.ifa_netmask.is_null() {
        return None;
    }
    if i32::from((*item.ifa_addr).sa_family) != libc::AF_INET {
        return None;
    }
    let flags = item.ifa_flags as libc::c_int;
    if flags & libc::IFF_UP == 0 || flags & (libc::IFF_LOOPBACK | libc::IFF_POINTOPOINT) != 0 {
        return None;
    }
    // 系统对 AF_INET 给出完整的 sockaddr_in（地址与掩码各一个），已按 sa_family 判定。
    let addr = &*(item.ifa_addr as *const libc::sockaddr_in);
    let netmask = &*(item.ifa_netmask as *const libc::sockaddr_in);
    let index = libc::if_nametoindex(item.ifa_name);
    if index == 0 {
        return None; // 无法与邻居表的接口序号对上（如带别名的旧式标签）
    }
    Some(Interface {
        index,
        name: CStr::from_ptr(item.ifa_name).to_string_lossy().into_owned(),
        address: Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr)),
        prefix: u8::try_from(u32::from_be(netmask.sin_addr.s_addr).count_ones()).ok()?,
    })
}
