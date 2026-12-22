// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Active OS adapter types and traits used by `twindeskd` and Linux native backends.

use serde::{Deserialize, Serialize};
use thiserror::Error;
use twindesk_proto::kvm::EdgeZone;

#[derive(Debug, Error)]
pub enum OsError {
    #[error("backend unavailable: {0}")]
    Unavailable(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("OS call failed: {0}")]
    Platform(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

pub trait InputBackend: Send + Sync {
    fn backend_name(&self) -> &'static str;
    fn configure_edges(&mut self, zones: &[EdgeZone]) -> Result<(), OsError>;
    fn inject_relative(&mut self, dx: f64, dy: f64) -> Result<(), OsError>;
    fn inject_key(&mut self, code: &str, down: bool) -> Result<(), OsError>;
}

/// Honest runtime OS/compositor capability matrix exposed to CLI & UI so no frontend
/// ever pretends an unimplemented platform feature is live.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsCapabilities {
    pub os: String,
    pub session: String,
    pub compositor: String,
    pub clipboard_text: bool,
    pub clipboard_png: bool,
    pub clipboard_mode: String,
    pub input_inject: bool,
    pub input_capture: bool,
    pub input_mode: String,
    pub file_chooser: bool,
    pub notifications: bool,
    pub tray: bool,
    pub autostart: bool,
    pub screen_cast: bool,
    pub audio_route: bool,
    pub ble: bool,
}
