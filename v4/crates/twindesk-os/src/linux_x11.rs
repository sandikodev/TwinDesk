// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Pure-Rust X11 display enumeration (`RandR`) via `x11rb` (replaces 13x `xrandr` CLI calls).

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as RandrExt;
use x11rb::rust_connection::RustConnection;

use crate::traits::{DisplayInfo, OsError};

/// Lists active X11 RandR outputs directly over the X11 wire protocol.
pub fn list_x11_displays() -> Result<Vec<DisplayInfo>, OsError> {
    let (conn, screen_num) = RustConnection::connect(None)
        .map_err(|e| OsError::Unavailable(format!("x11 connect: {e}")))?;
    let root = conn.setup().roots[screen_num].root;
    let primary_out = conn
        .randr_get_output_primary(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.output)
        .unwrap_or(0);

    let res = conn
        .randr_get_screen_resources_current(root)
        .map_err(|e| OsError::Platform(e.to_string()))?
        .reply()
        .map_err(|e| OsError::Platform(e.to_string()))?;

    let mut out = Vec::new();
    for output in res.outputs {
        let Ok(Ok(info)) = conn
            .randr_get_output_info(output, res.config_timestamp)
            .map(|c| c.reply())
        else {
            continue;
        };
        if info.crtc == 0 {
            continue;
        }
        let Ok(Ok(crtc)) = conn
            .randr_get_crtc_info(info.crtc, res.config_timestamp)
            .map(|c| c.reply())
        else {
            continue;
        };
        let name = String::from_utf8_lossy(&info.name).into_owned();
        out.push(DisplayInfo {
            name,
            x: i32::from(crtc.x),
            y: i32::from(crtc.y),
            width: u32::from(crtc.width),
            height: u32::from(crtc.height),
            primary: output == primary_out,
        });
    }
    if !out.is_empty() && !out.iter().any(|d| d.primary) {
        out[0].primary = true;
    }
    Ok(out)
}
