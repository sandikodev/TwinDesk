// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Narrow OS adapter traits decoupling `twindesk-core` from Linux, Windows, macOS, and BSD APIs.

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

pub trait DisplayBackend: Send + Sync {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, OsError>;
}

pub trait ClipboardBackend: Send + Sync {
    fn read_text(&self) -> Result<Option<String>, OsError>;
    fn write_text(&self, text: &str) -> Result<(), OsError>;
}

pub trait BleBackend: Send + Sync {
    fn is_supported(&self) -> bool;
}

pub trait AudioBackend: Send + Sync {
    fn backend_name(&self) -> &'static str;
}

pub trait SystemBackend: Send + Sync {
    fn hostname(&self) -> String;
}

pub trait SecretStore: Send + Sync {
    fn get_secret(&self, key: &str) -> Result<Option<Vec<u8>>, OsError>;
    fn set_secret(&self, key: &str, value: &[u8]) -> Result<(), OsError>;
}
