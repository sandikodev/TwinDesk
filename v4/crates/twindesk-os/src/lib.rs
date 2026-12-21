// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! OS-native backend traits, Linux desktop/stack probing, and process/socket security hardening.

pub mod traits;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub mod linux_dbus;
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
