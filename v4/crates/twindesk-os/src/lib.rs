// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! OS-native backend traits, Linux desktop/stack probing, and process/socket security hardening.

pub mod traits;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub mod linux_dbus;
#[cfg(target_os = "linux")]
pub mod linux_evdev;
#[cfg(target_os = "linux")]
pub mod linux_portal;
#[cfg(target_os = "linux")]
pub mod linux_uinput;
#[cfg(target_os = "linux")]
pub mod linux_wayland;
#[cfg(target_os = "linux")]
pub mod linux_x11;

#[cfg(not(target_os = "linux"))]
pub mod stub;

pub fn harden_process() {
    #[cfg(target_os = "linux")]
    linux::harden_process();
}

pub fn lan_ipv4_strings() -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        linux::list_lan_ipv4()
            .into_iter()
            .map(|ip| ip.to_string())
            .collect()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

pub fn lan_broadcast_ipv4() -> Vec<std::net::Ipv4Addr> {
    #[cfg(target_os = "linux")]
    {
        linux::list_lan_broadcast_ipv4()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

/// Drops ambient privilege acquisition (`PR_SET_NO_NEW_PRIVS=1`) in addition to `PR_SET_DUMPABLE=0`.
/// Used by sandboxed worker binaries (`twindesk-media`, `twindesk-view`).
pub fn harden_sandboxed_worker() {
    harden_process();
    #[cfg(target_os = "linux")]
    // SAFETY: `prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)` is a safe process-hardening syscall.
    unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
    }
}

pub async fn detect_stack_summary() -> String {
    #[cfg(target_os = "linux")]
    {
        let portals = linux_dbus::probe_session_bus().await;
        let stack = linux::detect_linux_stack_with_portals(&portals);
        format!("{} {}", stack.summary(), portals.summary())
    }
    #[cfg(not(target_os = "linux"))]
    {
        stub::detect_stack_summary()
    }
}
