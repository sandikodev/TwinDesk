// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Native Freedesktop `org.kde.StatusNotifierItem` system tray icon over `zbus`.
//! Works natively with Waybar (Sway/Hyprland), KDE Plasma, GNOME AppIndicator, COSMIC, and XFCE
//! with zero GTK loaded in tray mode, zero Electron, and zero C tray libraries.

#![cfg(target_os = "linux")]

use std::path::PathBuf;

use zbus::{Connection, interface};

type IconPixmap = (i32, i32, Vec<u8>);

struct TwinDeskTray {
    title: String,
    tooltip: String,
    icon_name: String,
    root: Option<PathBuf>,
    v3_root: Option<PathBuf>,
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl TwinDeskTray {
    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> &str {
        "org.twindesk.TwinDesk"
    }

    #[zbus(property)]
    fn title(&self) -> &str {
        &self.title
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        "Active"
    }

    #[zbus(property)]
    fn icon_name(&self) -> &str {
        &self.icon_name
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    fn activate(&self, _x: i32, _y: i32) {
        // Launches the on-demand native GTK3 + WebKitGTK window with the same --root / --v3-root.
        if let Ok(exe) = std::env::current_exe() {
            let mut cmd = std::process::Command::new(exe);
            if let Some(ref r) = self.root {
                cmd.arg("--root").arg(r);
            }
            if let Some(ref v3) = self.v3_root {
                cmd.arg("--v3-root").arg(v3);
            }
            let _ = cmd.spawn();
        }
    }

    fn secondary_activate(&self, _x: i32, _y: i32) {}

    fn scroll(&self, _delta: i32, _orientation: &str) {}

    #[zbus(property)]
    fn tool_tip(&self) -> (&str, Vec<IconPixmap>, &str, &str) {
        (&self.icon_name, Vec::new(), &self.title, &self.tooltip)
    }
}

/// Registers a native StatusNotifierItem on the session D-Bus until Ctrl-C (or returns immediately if `once`).
pub async fn run_tray(
    title: String,
    tooltip: String,
    root: Option<PathBuf>,
    v3_root: Option<PathBuf>,
    once: bool,
) -> Result<(), String> {
    let conn = Connection::session()
        .await
        .map_err(|e| format!("session D-Bus unavailable: {e}"))?;

    let item = TwinDeskTray {
        title,
        tooltip,
        icon_name: "network-workgroup".into(),
        root,
        v3_root,
    };
    conn.object_server()
        .at("/StatusNotifierItem", item)
        .await
        .map_err(|e| format!("register SNI object failed: {e}"))?;

    let unique = conn
        .unique_name()
        .map(|n| n.as_str().to_string())
        .unwrap_or_else(|| "/StatusNotifierItem".into());

    // Best-effort registration with org.kde.StatusNotifierWatcher (Waybar / KDE / AppIndicator).
    let watcher_ok = conn
        .call_method(
            Some("org.kde.StatusNotifierWatcher"),
            "/StatusNotifierWatcher",
            Some("org.kde.StatusNotifierWatcher"),
            "RegisterStatusNotifierItem",
            &(unique.as_str(),),
        )
        .await
        .is_ok();

    println!(
        "twindesk-ui StatusNotifierItem active on {unique} (watcher_registered={watcher_ok})"
    );
    if once {
        return Ok(());
    }
    let _ = tokio::signal::ctrl_c().await;
    Ok(())
}
