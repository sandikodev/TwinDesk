// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Cross-platform Unix helpers (`gethostname`, `getifaddrs`, `statvfs` free-space guard)
//! shared across Linux, macOS, and BSD without reading Linux-only `/etc/hostname` or `/proc`.

use std::ffi::CStr;
use std::net::Ipv4Addr;
use std::path::Path;

pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is valid writable memory of length `buf.len()`.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len() - 1) };
    if rc == 0 {
        // SAFETY: Last byte is guaranteed NUL.
        if let Ok(s) = unsafe { CStr::from_ptr(buf.as_ptr().cast::<libc::c_char>()) }.to_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "TwinDesk-Host".to_string()
}

pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    let c_path = CString::new(path.to_string_lossy().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is NUL-terminated and `st` is valid writable `statvfs`.
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    let frsize = if st.f_frsize > 0 {
        st.f_frsize as u64
    } else {
        st.f_bsize as u64
    };
    Some((st.f_bavail as u64).saturating_mul(frsize))
}

fn is_virtual_iface(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "docker", "br-", "veth", "virbr", "tun", "tap", "wg", "tailscale", "zt", "vmnet",
        "vboxnet", "lxc", "lxd", "podman", "cni", "flannel", "lo", "awdl", "llw", "utun",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p))
}

fn is_tailscale_ip(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (64..=127).contains(&o[1])
}

pub fn list_lan_ipv4_unix(default_iface: Option<&str>) -> Vec<Ipv4Addr> {
    let mut addrs: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` allocates a linked list freed with `freeifaddrs`.
    if unsafe { libc::getifaddrs(&mut addrs) } != 0 || addrs.is_null() {
        return Vec::new();
    }
    let mut ranked: Vec<(u8, Ipv4Addr)> = Vec::new();
    let mut cur = addrs;
    while !cur.is_null() {
        // SAFETY: `cur` is a valid node from `getifaddrs`.
        let ifa = unsafe { &*cur };
        let flags = ifa.ifa_flags as i32;
        let up = (flags & libc::IFF_UP) != 0;
        let running = (flags & libc::IFF_RUNNING) != 0;
        let loopback = (flags & libc::IFF_LOOPBACK) != 0;
        if up && running && !loopback && !ifa.ifa_addr.is_null() && !ifa.ifa_name.is_null() {
            // SAFETY: non-null pointers checked above.
            let family = unsafe { (*ifa.ifa_addr).sa_family as i32 };
            let name = unsafe { CStr::from_ptr(ifa.ifa_name).to_string_lossy() };
            if family == libc::AF_INET {
                // SAFETY: `family == AF_INET`.
                let sin = unsafe { &*(ifa.ifa_addr.cast::<libc::sockaddr_in>()) };
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() {
                    let rank = if is_tailscale_ip(ip) {
                        Some(9)
                    } else if is_virtual_iface(&name) {
                        None
                    } else if default_iface == Some(name.as_ref()) {
                        Some(0)
                    } else if name.starts_with("en") || name.starts_with("eth") {
                        Some(1)
                    } else if name.starts_with("wl") {
                        Some(2)
                    } else {
                        Some(3)
                    };
                    if let Some(r) = rank
                        && !ranked.iter().any(|(_, existing)| *existing == ip)
                    {
                        ranked.push((r, ip));
                    }
                }
            }
        }
        cur = ifa.ifa_next;
    }
    // SAFETY: Matches successful `getifaddrs`.
    unsafe { libc::freeifaddrs(addrs) };
    ranked.sort_by_key(|(r, ip)| (*r, ip.octets()));
    ranked.into_iter().map(|(_, ip)| ip).collect()
}

pub fn list_lan_broadcast_ipv4_unix() -> Vec<Ipv4Addr> {
    let mut addrs: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` allocates a linked list freed with `freeifaddrs`.
    if unsafe { libc::getifaddrs(&mut addrs) } != 0 || addrs.is_null() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cur = addrs;
    while !cur.is_null() {
        // SAFETY: `cur` is a valid node from `getifaddrs`.
        let ifa = unsafe { &*cur };
        let flags = ifa.ifa_flags as i32;
        let ok_flags = (flags & libc::IFF_UP) != 0
            && (flags & libc::IFF_RUNNING) != 0
            && (flags & libc::IFF_LOOPBACK) == 0;
        if ok_flags
            && !ifa.ifa_addr.is_null()
            && !ifa.ifa_netmask.is_null()
            && !ifa.ifa_name.is_null()
        {
            // SAFETY: non-null pointers checked above.
            let family = unsafe { (*ifa.ifa_addr).sa_family as i32 };
            let name = unsafe { CStr::from_ptr(ifa.ifa_name).to_string_lossy() };
            if family == libc::AF_INET && !is_virtual_iface(&name) {
                // SAFETY: `family == AF_INET`.
                let ip_u32 = u32::from_be(unsafe {
                    (*(ifa.ifa_addr.cast::<libc::sockaddr_in>())).sin_addr.s_addr
                });
                let mask_u32 = u32::from_be(unsafe {
                    (*(ifa.ifa_netmask.cast::<libc::sockaddr_in>())).sin_addr.s_addr
                });
                let ip = Ipv4Addr::from(ip_u32);
                if !ip.is_loopback() && !ip.is_link_local() && !is_tailscale_ip(ip) {
                    let bcast = Ipv4Addr::from(ip_u32 | !mask_u32);
                    if !out.contains(&bcast) {
                        out.push(bcast);
                    }
                }
            }
        }
        cur = ifa.ifa_next;
    }
    // SAFETY: Matches successful `getifaddrs`.
    unsafe { libc::freeifaddrs(addrs) };
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_hostname_and_statvfs_return_sane_values() {
        assert!(!hostname().is_empty());
        assert!(available_disk_bytes(Path::new("/tmp")).is_some());
    }
}
