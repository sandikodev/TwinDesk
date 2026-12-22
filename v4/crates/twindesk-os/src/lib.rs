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
pub mod linux_uinput;
#[cfg(target_os = "linux")]
pub mod linux_wayland;
#[cfg(target_os = "linux")]
pub mod linux_x11;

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

pub async fn detect_stack_summary() -> String {
    #[cfg(target_os = "linux")]
    {
        let portals = linux_dbus::probe_session_bus().await;
        let stack = linux::detect_linux_stack_with_portals(&portals);
        format!("{} {}", stack.summary(), portals.summary())
    }
    #[cfg(not(target_os = "linux"))]
    {
        format!("{}/unsupported", std::env::consts::OS)
    }
}
