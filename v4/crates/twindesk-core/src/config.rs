// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Versioned typed daemon configuration with atomic save.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use twindesk_proto::PORT;
use twindesk_proto::kvm::EdgeZone;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("config parse error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionMode {
    /// 1:1 mode — mathematically identical to Mesh with `max_peers = 1` + `PHONE_GRACE_MS`.
    #[default]
    Exclusive,
    /// Multi-device Mesh (up to `MAX_DEVICES = 10` concurrent peers).
    Mesh,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedPeer {
    pub device_id: String,
    pub name: String,
    pub fingerprint: String,
    pub host_addr: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub schema_version: u32,
    pub device_id: String,
    pub device_name: String,
    pub mode: SessionMode,
    pub listen_port: u16,
    pub edges: Vec<EdgeZone>,
    pub paired: Vec<PairedPeer>,
}

impl Config {
    pub fn default_new(device_id: String, device_name: String) -> Self {
        Self {
            schema_version: 1,
            device_id,
            device_name,
            mode: SessionMode::Exclusive,
            listen_port: PORT,
            edges: Vec::new(),
            paired: Vec::new(),
        }
    }

    pub fn load_or_create(
        path: &Path,
        default_id: impl FnOnce() -> String,
        default_name: String,
    ) -> Result<Self, ConfigError> {
        if path.exists() {
            let raw = fs::read_to_string(path)?;
            return Ok(serde_json::from_str(&raw)?);
        }
        let cfg = Self::default_new(default_id(), default_name);
        cfg.save_atomic(path)?;
        Ok(cfg)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(self)?;
        fs::write(&tmp, bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(tmp, path)?;
        Ok(())
    }
}
