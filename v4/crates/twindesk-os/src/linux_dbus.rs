// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Pure-Rust native Linux D-Bus integration (`zbus`).
//! Replaces shelling out to `gdbus`, `busctl`, `notify-send`, and `loginctl`.

use zbus::Connection;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PortalCapabilities {
    pub screencast_ver: Option<u32>,
    pub remote_desktop_ver: Option<u32>,
    pub input_capture_ver: Option<u32>,
    pub notifications_server: Option<String>,
}

impl PortalCapabilities {
    pub fn supports_libei_kvm(&self) -> bool {
        self.input_capture_ver.is_some() && self.remote_desktop_ver.is_some()
    }

    pub fn summary(&self) -> String {
        let fmt = |v: Option<u32>| v.map(|n| format!("v{n}")).unwrap_or_else(|| "none".into());
        format!(
            "portals[screencast={}, remotedesktop={}, inputcapture={}] notif={}",
            fmt(self.screencast_ver),
            fmt(self.remote_desktop_ver),
            fmt(self.input_capture_ver),
            self.notifications_server.as_deref().unwrap_or("none"),
        )
    }
}

async fn read_portal_version(conn: &Connection, iface: &str) -> Option<u32> {
    let proxy = zbus::fdo::PropertiesProxy::builder(conn)
        .destination("org.freedesktop.portal.Desktop")
        .ok()?
        .path("/org/freedesktop/portal/desktop")
        .ok()?
        .build()
        .await
        .ok()?;
    let iface_name: zbus::names::InterfaceName<'_> = iface.try_into().ok()?;
    let val = proxy.get(iface_name, "version").await.ok()?;
    u32::try_from(val).ok()
}

/// Probes live XDG Desktop Portals & `org.freedesktop.Notifications` over pure-Rust D-Bus (`zbus`).
/// Zero subprocess spawns, zero `gdbus`/`busctl`, works across Arch, Debian, Fedora, NixOS, Alpine, Void.
pub async fn probe_session_bus() -> PortalCapabilities {
    let Ok(conn) = Connection::session().await else {
        return PortalCapabilities::default();
    };

    let (screencast_ver, remote_desktop_ver, input_capture_ver) = (
        read_portal_version(&conn, "org.freedesktop.portal.ScreenCast").await,
        read_portal_version(&conn, "org.freedesktop.portal.RemoteDesktop").await,
        read_portal_version(&conn, "org.freedesktop.portal.InputCapture").await,
    );

    let notifications_server = conn
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "GetServerInformation",
            &(),
        )
        .await
        .ok()
        .and_then(|reply| {
            let (name, _vendor, version, _spec): (String, String, String, String) =
                reply.body().deserialize().ok()?;
            Some(format!("{name} {version}"))
        });

    PortalCapabilities {
        screencast_ver,
        remote_desktop_ver,
        input_capture_ver,
        notifications_server,
    }
}

/// Sends a native desktop notification directly via `org.freedesktop.Notifications.Notify` (`zbus`).
/// Replaces spawning up to 20 long-lived `notify-send --wait` subprocesses (`shared/linuxnotify.js`).
pub async fn send_notification(app_name: &str, summary: &str, body: &str) -> Result<u32, String> {
    let conn = Connection::session()
        .await
        .map_err(|e| format!("session D-Bus unavailable: {e}"))?;
    let actions: Vec<&str> = Vec::new();
    let hints: std::collections::HashMap<&str, zbus::zvariant::Value<'_>> =
        std::collections::HashMap::new();
    let reply = conn
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(app_name, 0u32, "", summary, body, actions, hints, 5000i32),
        )
        .await
        .map_err(|e| format!("D-Bus Notify failed: {e}"))?;
    reply
        .body()
        .deserialize::<u32>()
        .map_err(|e| format!("invalid Notify reply: {e}"))
}

/// Requests a Polkit-authorized `/dev/uinput` FD from `twindesk-sysd` (`org.twindesk.System1.OpenUinput`).
pub async fn open_uinput_via_sysd() -> Result<std::os::fd::OwnedFd, String> {
    let conn = Connection::system()
        .await
        .map_err(|e| format!("system D-Bus unavailable: {e}"))?;
    let reply = conn
        .call_method(
            Some("org.twindesk.System1"),
            "/org/twindesk/System1",
            Some("org.twindesk.System1"),
            "OpenUinput",
            &(),
        )
        .await
        .map_err(|e| format!("org.twindesk.System1.OpenUinput failed: {e}"))?;
    let zfd: zbus::zvariant::OwnedFd = reply
        .body()
        .deserialize()
        .map_err(|e| format!("invalid OpenUinput FD reply: {e}"))?;
    Ok(zfd.into())
}
