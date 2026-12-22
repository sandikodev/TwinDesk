// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Pure-Rust native Linux D-Bus integration (`zbus`).
//! Replaces shelling out to `gdbus`, `busctl`, `notify-send`, `zenity`, and `loginctl`.

use std::collections::HashMap;
use std::path::PathBuf;

use zbus::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PortalCapabilities {
    pub screencast_ver: Option<u32>,
    pub remote_desktop_ver: Option<u32>,
    pub input_capture_ver: Option<u32>,
    pub file_chooser_ver: Option<u32>,
    pub notifications_server: Option<String>,
}

impl PortalCapabilities {
    pub fn supports_libei_kvm(&self) -> bool {
        self.input_capture_ver.is_some() && self.remote_desktop_ver.is_some()
    }

    pub fn summary(&self) -> String {
        let fmt = |v: Option<u32>| v.map(|n| format!("v{n}")).unwrap_or_else(|| "none".into());
        format!(
            "portals[screencast={}, remotedesktop={}, inputcapture={}, filechooser={}] notif={}",
            fmt(self.screencast_ver),
            fmt(self.remote_desktop_ver),
            fmt(self.input_capture_ver),
            fmt(self.file_chooser_ver),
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
pub async fn probe_session_bus() -> PortalCapabilities {
    let Ok(conn) = Connection::session().await else {
        return PortalCapabilities::default();
    };

    let (screencast_ver, remote_desktop_ver, input_capture_ver, file_chooser_ver) = (
        read_portal_version(&conn, "org.freedesktop.portal.ScreenCast").await,
        read_portal_version(&conn, "org.freedesktop.portal.RemoteDesktop").await,
        read_portal_version(&conn, "org.freedesktop.portal.InputCapture").await,
        read_portal_version(&conn, "org.freedesktop.portal.FileChooser").await,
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
        file_chooser_ver,
        notifications_server,
    }
}

/// Sends a native desktop notification directly via `org.freedesktop.Notifications.Notify` (`zbus`).
pub async fn send_notification(app_name: &str, summary: &str, body: &str) -> Result<u32, String> {
    let conn = Connection::session()
        .await
        .map_err(|e| format!("session D-Bus unavailable: {e}"))?;
    let actions: Vec<&str> = Vec::new();
    let hints: HashMap<&str, Value<'_>> = HashMap::new();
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

fn decode_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path_part.starts_with('/') {
        return None;
    }
    let bytes = path_part.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok().map(PathBuf::from)
}

/// Opens a native OS file/folder picker via `org.freedesktop.portal.FileChooser` (`zbus`).
/// Works cleanly across Sway, Hyprland, GNOME, KDE, NixOS, and Flatpak without linking GTK dialogs.
pub async fn portal_pick_paths(
    title: &str,
    directory: bool,
    multiple: bool,
) -> Result<Vec<PathBuf>, String> {
    let conn = Connection::session()
        .await
        .map_err(|e| format!("session D-Bus unavailable: {e}"))?;
    let token = format!(
        "twindesk_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() & 0xffff_ffff)
            .unwrap_or(1)
    );
    let mut options: HashMap<&str, Value<'_>> = HashMap::new();
    options.insert("handle_token", Value::from(token.as_str()));
    options.insert("directory", Value::from(directory));
    options.insert("multiple", Value::from(multiple));

    let unique = conn
        .unique_name()
        .ok_or("missing D-Bus unique name")?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");
    let expected_path = format!("/org/freedesktop/portal/desktop/request/{unique}/{token}");
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.portal.Desktop")
        .map_err(|e| e.to_string())?
        .interface("org.freedesktop.portal.Request")
        .map_err(|e| e.to_string())?
        .member("Response")
        .map_err(|e| e.to_string())?
        .path(expected_path.as_str())
        .map_err(|e| e.to_string())?
        .build();
    let mut stream = zbus::MessageStream::for_match_rule(rule, &conn, Some(4))
        .await
        .map_err(|e| format!("portal signal stream failed: {e}"))?;

    let reply = conn
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.FileChooser"),
            "OpenFile",
            &("", title, options),
        )
        .await
        .map_err(|e| format!("FileChooser.OpenFile failed: {e}"))?;
    let _req_path: OwnedObjectPath = reply
        .body()
        .deserialize()
        .map_err(|e| format!("invalid OpenFile handle: {e}"))?;

    use futures_lite::StreamExt;
    let msg = tokio::time::timeout(std::time::Duration::from_secs(120), stream.next())
        .await
        .map_err(|_| "file chooser timed out".to_string())?
        .ok_or("file chooser signal stream closed")?
        .map_err(|e| format!("file chooser signal error: {e}"))?;

    let (code, results): (u32, HashMap<String, OwnedValue>) = msg
        .body()
        .deserialize()
        .map_err(|e| format!("invalid FileChooser response: {e}"))?;
    if code != 0 {
        return Ok(Vec::new()); // user cancelled
    }
    let Some(uris_val) = results.get("uris") else {
        return Ok(Vec::new());
    };
    let uris: Vec<String> = uris_val
        .clone()
        .try_into()
        .map_err(|e| format!("decode portal uris failed: {e:?}"))?;
    Ok(uris
        .into_iter()
        .filter_map(|u| decode_file_uri(&u))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_file_uri_handles_percent_encoding() {
        assert_eq!(
            decode_file_uri("file:///home/dev/My%20File%201.png"),
            Some(PathBuf::from("/home/dev/My File 1.png"))
        );
        assert_eq!(
            decode_file_uri("file://localhost/tmp/test.txt"),
            Some(PathBuf::from("/tmp/test.txt"))
        );
        assert_eq!(decode_file_uri("https://example.com/a"), None);
    }
}
