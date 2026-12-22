// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! OS-native backend traits, cross-platform host/LAN/disk helpers, Linux desktop/stack probing,
//! honest `OsCapabilities` reporting, and process/socket security hardening.

pub mod traits;

#[cfg(unix)]
pub mod unix_net;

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

use std::net::Ipv4Addr;
use std::path::Path;

pub use traits::OsCapabilities;

pub fn harden_process() {
    #[cfg(target_os = "linux")]
    linux::harden_process();
}

pub fn hostname() -> String {
    #[cfg(unix)]
    {
        unix_net::hostname()
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var("COMPUTERNAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "TwinDesk-Host".into())
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        "TwinDesk-Host".into()
    }
}

pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        unix_net::available_disk_bytes(path)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

pub fn lan_ipv4_strings() -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        linux::list_lan_ipv4()
            .into_iter()
            .map(|ip| ip.to_string())
            .collect()
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        unix_net::list_lan_ipv4_unix(None)
            .into_iter()
            .map(|ip| ip.to_string())
            .collect()
    }
    #[cfg(not(unix))]
    {
        // Zero-dependency outbound route probe (never sends a packet on the wire).
        if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0")
            && sock.connect("1.1.1.1:80").is_ok()
            && let Ok(local) = sock.local_addr()
            && let std::net::IpAddr::V4(ip) = local.ip()
            && !ip.is_loopback()
            && !ip.is_unspecified()
        {
            return vec![ip.to_string()];
        }
        Vec::new()
    }
}

pub fn lan_broadcast_ipv4() -> Vec<Ipv4Addr> {
    #[cfg(unix)]
    {
        unix_net::list_lan_broadcast_ipv4_unix()
    }
    #[cfg(not(unix))]
    {
        vec![Ipv4Addr::BROADCAST]
    }
}

pub fn open_target(target: &str) -> Result<(), String> {
    let allowed = target.starts_with("https://")
        || target.starts_with("http://")
        || Path::new(target).exists();
    if !allowed {
        return Err(format!("refusing to open untrusted target: {target}"));
    }
    #[cfg(target_os = "linux")]
    {
        linux::open_target_xdg(target)
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(target)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("open failed: {e}"))
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer.exe")
            .arg(target)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("explorer failed: {e}"))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Err("open_target unsupported on this OS".into())
    }
}

pub async fn detect_capabilities() -> OsCapabilities {
    #[cfg(target_os = "linux")]
    {
        let portals = linux_dbus::probe_session_bus().await;
        let stack = linux::detect_linux_stack_with_portals(&portals);
        let is_wayland = matches!(stack.display, linux::DisplayServer::Wayland);
        let has_wlr_data = if is_wayland {
            tokio::task::spawn_blocking(linux_wayland::has_wlr_data_control)
                .await
                .unwrap_or(false)
        } else {
            false
        };
        let clipboard_mode = if has_wlr_data {
            "zwlr_data_control_v1"
        } else if is_wayland {
            "unsupported (needs ext-data-control-v1 or X11 fallback for GNOME Mutter)"
        } else {
            "x11-unimplemented"
        };
        OsCapabilities {
            os: "linux".into(),
            session: format!("{:?}", stack.display).to_lowercase(),
            compositor: stack.desktop,
            clipboard_text: has_wlr_data,
            clipboard_png: has_wlr_data,
            clipboard_mode: clipboard_mode.into(),
            input_inject: std::path::Path::new("/dev/uinput").exists(),
            input_capture: matches!(stack.preferred_input, linux::InputTier::SysdUinputFallback),
            input_mode: format!("{:?}", stack.preferred_input),
            file_chooser: portals.file_chooser_ver.is_some(),
            notifications: portals.notifications_server.is_some(),
            tray: true,
            autostart: true,
            screen_cast: false, // portal probed separately; encoder pipeline not yet implemented
            audio_route: false,
            ble: false,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        OsCapabilities {
            os: std::env::consts::OS.into(),
            session: "native".into(),
            compositor: std::env::consts::OS.into(),
            clipboard_mode: "not-yet-implemented".into(),
            input_mode: "not-yet-implemented".into(),
            ..OsCapabilities::default()
        }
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
        format!("{}/native-core", std::env::consts::OS)
    }
}
