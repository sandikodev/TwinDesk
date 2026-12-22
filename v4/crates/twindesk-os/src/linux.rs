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

fn default_route_iface() -> Option<String> {
    let text = std::fs::read_to_string("/proc/net/route").ok()?;
    for line in text.lines().skip(1) {
        let mut cols = line.split_whitespace();
        let iface = cols.next()?;
        let dest = cols.next()?;
        if dest == "00000000" {
            return Some(iface.to_string());
        }
    }
    None
}

fn is_virtual_iface(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "docker", "br-", "veth", "virbr", "tun", "tap", "wg", "tailscale", "zt", "vmnet",
        "vboxnet", "lxc", "lxd", "podman", "cni", "flannel", "lo",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p))
}

fn is_tailscale_ip(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (64..=127).contains(&o[1])
}

/// Enumerates active, running, non-loopback IPv4 LAN addresses via `getifaddrs` (zero `ip`/`ifconfig`).
/// Ranks default-route & physical Ethernet/Wi-Fi first, excludes container/bridge virtual NICs,
/// and places Tailscale `100.64.0.0/10` last as an optional fallback.
pub fn list_lan_ipv4() -> Vec<std::net::Ipv4Addr> {
    use std::ffi::CStr;
    use std::net::Ipv4Addr;

    let def_if = default_route_iface();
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
            // SAFETY: `ifa_addr` and `ifa_name` are non-null.
            let family = unsafe { (*ifa.ifa_addr).sa_family as i32 };
            let name = unsafe { CStr::from_ptr(ifa.ifa_name).to_string_lossy() };
            if family == libc::AF_INET {
                // SAFETY: `family == AF_INET` guarantees `sockaddr_in`.
                let sin = unsafe { &*(ifa.ifa_addr.cast::<libc::sockaddr_in>()) };
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() {
                    let rank = if is_tailscale_ip(ip) {
                        Some(9)
                    } else if is_virtual_iface(&name) {
                        None
                    } else if def_if.as_deref() == Some(name.as_ref()) {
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

/// Computes directed IPv4 subnet broadcast addresses (`ip | !netmask`) for all running physical NICs.
pub fn list_lan_broadcast_ipv4() -> Vec<std::net::Ipv4Addr> {
    use std::ffi::CStr;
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
        let flags = ifa.ifa_flags as i32;
        let ok_flags = (flags & libc::IFF_UP) != 0
            && (flags & libc::IFF_RUNNING) != 0
            && (flags & libc::IFF_LOOPBACK) == 0;
        if ok_flags
            && !ifa.ifa_addr.is_null()
            && !ifa.ifa_netmask.is_null()
            && !ifa.ifa_name.is_null()
        {
            // SAFETY: Non-null pointers checked above.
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

/// Returns the Freedesktop XDG autostart `.desktop` path (`~/.config/autostart/twindesk.desktop`).
pub fn autostart_desktop_path() -> Option<std::path::PathBuf> {
    let cfg = env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))?;
    Some(cfg.join("autostart").join("twindesk.desktop"))
}

pub fn is_autostart_enabled() -> bool {
    autostart_desktop_path().is_some_and(|p| p.is_file())
}

/// Enables or disables XDG user-session autostart cleanly via `~/.config/autostart/twindesk.desktop`.
pub fn set_autostart(enabled: bool, exec_cmd: &str) -> Result<bool, String> {
    let path = autostart_desktop_path().ok_or("cannot determine XDG_CONFIG_HOME or HOME")?;
    if !enabled {
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| format!("remove autostart failed: {e}"))?;
        }
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create autostart dir failed: {e}"))?;
    }
    let content = format!(
        "[Desktop Entry]\nType=Application\nName=TwinDesk\nComment=TwinDesk v4 native zero-GC daemon\nExec={exec_cmd}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
    );
    std::fs::write(&path, content).map_err(|e| format!("write autostart failed: {e}"))?;
    Ok(true)
}

/// Safely opens an `https://` / `http://` URL or existing local path via `xdg-open` (detached).
pub fn open_target_xdg(target: &str) -> Result<(), String> {
    let allowed = target.starts_with("https://")
        || target.starts_with("http://")
        || std::path::Path::new(target).exists();
    if !allowed {
        return Err(format!("refusing to open untrusted target: {target}"));
    }
    std::process::Command::new("xdg-open")
        .arg(target)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("xdg-open failed: {e}"))?;
    Ok(())
}
