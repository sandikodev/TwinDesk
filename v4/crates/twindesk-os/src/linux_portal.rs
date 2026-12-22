// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Pure-Rust XDG Desktop Portal `ScreenCast` client over `zbus` (zero `python3-gi`, zero `gdbus`).
//! Supports `persist_mode = 2` (ExplicitlyRevoked restore token) so users are not re-prompted on restart.

use std::collections::HashMap;
use std::os::fd::OwnedFd;

use zbus::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

#[derive(Clone, Debug)]
pub struct ScreenCastSession {
    pub session_handle: OwnedObjectPath,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenCastStreamInfo {
    pub node_id: u32,
    pub width: u32,
    pub height: u32,
    pub source_type: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScreenCastStartResult {
    pub streams: Vec<ScreenCastStreamInfo>,
    pub restore_token: Option<String>,
}

/// Computes the deterministic XDG Desktop Portal request path for a caller's D-Bus unique name
/// (`:1.234` -> `/org/freedesktop/portal/desktop/request/1_234/<handle_token>`).
pub fn request_object_path(unique_name: &str, handle_token: &str) -> Result<OwnedObjectPath, String> {
    let sanitized = unique_name.trim_start_matches(':').replace('.', "_");
    OwnedObjectPath::try_from(format!(
        "/org/freedesktop/portal/desktop/request/{sanitized}/{handle_token}"
    ))
    .map_err(|e| format!("invalid portal request path: {e}"))
}

/// Creates an XDG `ScreenCast` session handle via `org.freedesktop.portal.ScreenCast.CreateSession`.
/// Returns the D-Bus request handle path so the caller can await the `Response` signal.
pub async fn create_screencast_request(
    conn: &Connection,
    handle_token: &str,
    session_token: &str,
) -> Result<OwnedObjectPath, String> {
    let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
    opts.insert("handle_token", Value::from(handle_token));
    opts.insert("session_handle_token", Value::from(session_token));

    let reply = conn
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.ScreenCast"),
            "CreateSession",
            &(opts,),
        )
        .await
        .map_err(|e| format!("ScreenCast.CreateSession failed: {e}"))?;

    reply
        .body()
        .deserialize::<OwnedObjectPath>()
        .map_err(|e| format!("ScreenCast.CreateSession reply decode: {e}"))
}

/// Calls `org.freedesktop.portal.ScreenCast.SelectSources` with `persist_mode = 2` (restore token).
pub async fn select_sources_request(
    conn: &Connection,
    session: &ScreenCastSession,
    handle_token: &str,
    restore_token: Option<&str>,
    cursor_mode: u32,
) -> Result<OwnedObjectPath, String> {
    let opts = select_sources_options(handle_token, restore_token, cursor_mode);
    let reply = conn
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.ScreenCast"),
            "SelectSources",
            &(&session.session_handle, opts),
        )
        .await
        .map_err(|e| format!("ScreenCast.SelectSources failed: {e}"))?;

    reply
        .body()
        .deserialize::<OwnedObjectPath>()
        .map_err(|e| format!("ScreenCast.SelectSources reply decode: {e}"))
}

/// Calls `org.freedesktop.portal.ScreenCast.Start` to obtain PipeWire stream node IDs & restore token.
pub async fn start_screencast_request(
    conn: &Connection,
    session: &ScreenCastSession,
    parent_window: &str,
    handle_token: &str,
) -> Result<OwnedObjectPath, String> {
    let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
    opts.insert("handle_token", Value::from(handle_token));

    let reply = conn
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.ScreenCast"),
            "Start",
            &(&session.session_handle, parent_window, opts),
        )
        .await
        .map_err(|e| format!("ScreenCast.Start failed: {e}"))?;

    reply
        .body()
        .deserialize::<OwnedObjectPath>()
        .map_err(|e| format!("ScreenCast.Start reply decode: {e}"))
}

/// Calls `org.freedesktop.portal.ScreenCast.OpenPipeWireRemote` to receive a scoped PipeWire FD
/// ready to be passed over `SCM_RIGHTS` into the sandboxed `twindesk-media` worker.
pub async fn open_pipewire_remote(
    conn: &Connection,
    session: &ScreenCastSession,
) -> Result<OwnedFd, String> {
    let opts: HashMap<&str, Value<'_>> = HashMap::new();
    let reply = conn
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.ScreenCast"),
            "OpenPipeWireRemote",
            &(&session.session_handle, opts),
        )
        .await
        .map_err(|e| format!("ScreenCast.OpenPipeWireRemote failed: {e}"))?;

    let zfd: zbus::zvariant::OwnedFd = reply
        .body()
        .deserialize()
        .map_err(|e| format!("OpenPipeWireRemote FD decode: {e}"))?;
    Ok(zfd.into())
}

/// Decodes `restore_token` from a `ScreenCast.Start` portal response results map.
pub fn parse_restore_token(results: &HashMap<String, OwnedValue>) -> Option<String> {
    results
        .get("restore_token")
        .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
}

/// Builds `SelectSources` options with `persist_mode = 2` (restore token across restarts).
pub fn select_sources_options<'a>(
    handle_token: &'a str,
    restore_token: Option<&'a str>,
    cursor_mode: u32,
) -> HashMap<&'a str, Value<'a>> {
    let mut opts = HashMap::new();
    opts.insert("handle_token", Value::from(handle_token));
    opts.insert("types", Value::from(1u32 | 2u32)); // MONITOR | WINDOW
    opts.insert("multiple", Value::from(false));
    opts.insert("cursor_mode", Value::from(cursor_mode));
    opts.insert("persist_mode", Value::from(2u32)); // ExplicitlyRevoked
    if let Some(tok) = restore_token {
        opts.insert("restore_token", Value::from(tok));
    }
    opts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_sources_sets_persist_mode_and_restore_token() {
        let opts = select_sources_options("req1", Some("tok-abc"), 2);
        assert!(opts.contains_key("handle_token"));
        assert!(opts.contains_key("persist_mode"));
        assert!(opts.contains_key("restore_token"));
    }

    #[test]
    fn request_object_path_sanitizes_dbus_unique_name() {
        let p = request_object_path(":1.234", "td4_req").unwrap();
        assert_eq!(p.as_str(), "/org/freedesktop/portal/desktop/request/1_234/td4_req");
    }
}
