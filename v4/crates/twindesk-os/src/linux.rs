// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Linux runtime detection (Wayland/X11, compositor, tiered input/capture capability) and process hardening.

use std::env;
use std::os::unix::io::AsRawFd;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayServer {
    Wayland,
    X11,
    Headless,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputTier {
    /// Tier 1: Unprivileged XDG `InputCapture` + `RemoteDesktop` (`ashpd` + `reis`/libei) — GNOME 46+, KDE 6.1+.
    WaylandPortalLibei,
    /// Tier 2: Pure-Rust `x11rb` (XInput2 + XTest + XFixes) on X11.
    X11Native,
    /// Tier 3: Rust `evdev`/`uinput` via Polkit FD-passing from `twindesk-sysd` (wlroots/Sway/Hyprland & Full KVM).
    SysdUinputFallback,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinuxStack {
    pub display: DisplayServer,
    pub desktop: String,
    pub preferred_input: InputTier,
}

impl LinuxStack {
    pub fn summary(&self) -> String {
        format!(
            "linux/{:?} desktop={} input={:?}",
            self.display, self.desktop, self.preferred_input
        )
    }
}

use crate::linux_dbus::PortalCapabilities;

pub fn detect_linux_stack() -> LinuxStack {
    detect_linux_stack_with_portals(&PortalCapabilities::default())
}

/// Selects Linux input tier using LIVE portal capability probing (not fragile desktop-name guessing!).
pub fn detect_linux_stack_with_portals(portals: &PortalCapabilities) -> LinuxStack {
    let wayland = env::var_os("WAYLAND_DISPLAY").is_some()
        || env::var("XDG_SESSION_TYPE").ok().as_deref() == Some("wayland");
    let x11 = env::var_os("DISPLAY").is_some();
    let display = if wayland {
        DisplayServer::Wayland
    } else if x11 {
        DisplayServer::X11
    } else {
        DisplayServer::Headless
    };

    let desktop = env::var("XDG_CURRENT_DESKTOP")
        .or_else(|_| env::var("DESKTOP_SESSION"))
        .unwrap_or_else(|_| "unknown".into());

    let preferred_input = match display {
        DisplayServer::X11 => InputTier::X11Native,
        DisplayServer::Wayland => {
            if portals.supports_libei_kvm() {
                InputTier::WaylandPortalLibei
            } else {
                // Sway/wlroots/River/LabWC/older LTS where portal InputCapture+RemoteDesktop aren't live.
                InputTier::SysdUinputFallback
            }
        }
        DisplayServer::Headless => InputTier::SysdUinputFallback,
    };

    LinuxStack {
        display,
        desktop,
        preferred_input,
    }
}

/// Disables core dumps and same-UID `ptrace` / `/proc/<pid>/mem` key extraction (`PR_SET_DUMPABLE=0`).
pub fn harden_process() {
    // SAFETY: `prctl(PR_SET_DUMPABLE, 0)` is a safe process-attribute syscall with no pointer args.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
}

/// Verifies the peer UID on a connected Linux Unix domain socket via `SO_PEERCRED`.
pub fn peer_uid(fd: &impl AsRawFd) -> std::io::Result<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` is properly initialized and sized for `SO_PEERCRED`.
    let rc = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(cred.uid)
}

pub fn current_uid() -> u32 {
    // SAFETY: `geteuid` is always safe to call.
    unsafe { libc::geteuid() }
}

/// Enumerates active non-loopback, non-link-local IPv4 LAN addresses via `getifaddrs` (zero `ip`/`ifconfig`).
pub fn list_lan_ipv4() -> Vec<std::net::Ipv4Addr> {
    use std::net::Ipv4Addr;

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
        let up = (ifa.ifa_flags as i32 & libc::IFF_UP) != 0;
        let loopback = (ifa.ifa_flags as i32 & libc::IFF_LOOPBACK) != 0;
        if up && !loopback && !ifa.ifa_addr.is_null() {
            // SAFETY: `ifa_addr` is non-null.
            let family = unsafe { (*ifa.ifa_addr).sa_family as i32 };
            if family == libc::AF_INET {
                // SAFETY: `family == AF_INET` guarantees `sockaddr_in`.
                let sin = unsafe { &*(ifa.ifa_addr.cast::<libc::sockaddr_in>()) };
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() && !out.contains(&ip) {
                    out.push(ip);
                }
            }
        }
        cur = ifa.ifa_next;
    }
    // SAFETY: Matches successful `getifaddrs`.
    unsafe { libc::freeifaddrs(addrs) };

    // Prioritize private RFC 1918 LAN addresses (192.168/16, 10/8, 172.16/12) first.
    out.sort_by_key(|ip| {
        let o = ip.octets();
        if o[0] == 192 && o[1] == 168 {
            0
        } else if o[0] == 10 {
            1
        } else if o[0] == 172 && (16..=31).contains(&o[1]) {
            2
        } else {
            3
        }
    });
    out
}
