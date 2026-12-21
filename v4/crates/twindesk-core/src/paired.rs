// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Persistent `0600` paired device store (v3-compatible SHA-256 token hashing) and single-use QR tickets.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use twindesk_proto::sas::{sha256_hex, token_matches};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDevice {
    pub id: String,
    pub name: String,
    pub os: String,
    /// `sha256_hex(token_ascii_hex.as_bytes())` — matches TwinDesk v3 Android/iOS/Desktop spec.
    pub token_hash: String,
    pub last_addr: String,
    pub last_seen_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PairedFile {
    devices: Vec<PairedDevice>,
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Clone, Debug)]
pub struct QrTicket {
    pub nonce: String,
    pub until_ms: u64,
}

impl QrTicket {
    pub fn is_valid(&self, now_ms: u64) -> bool {
        !self.nonce.is_empty() && now_ms < self.until_ms
    }

    pub fn matches(&self, candidate: &str, now_ms: u64) -> bool {
        self.is_valid(now_ms) && twindesk_proto::sas::ct_eq(self.nonce.as_bytes(), candidate.as_bytes())
    }
}

pub struct PairedStore {
    path: PathBuf,
    devices: Vec<PairedDevice>,
}

impl PairedStore {
    pub fn load(path: PathBuf) -> Self {
        let devices = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<PairedFile>(&s).ok())
            .map(|f| f.devices)
            .unwrap_or_default();
        Self { path, devices }
    }

    pub fn list(&self) -> Vec<PairedDevice> {
        self.devices.clone()
    }

    pub fn get(&self, id: &str) -> Option<&PairedDevice> {
        self.devices.iter().find(|d| d.id == id)
    }

    pub fn verify_token(&mut self, id: &str, token: &str, addr: &str) -> Option<PairedDevice> {
        let now = now_unix_ms();
        let dev = self.devices.iter_mut().find(|d| d.id == id)?;
        if !token_matches(token, &dev.token_hash) {
            return None;
        }
        dev.last_addr = addr.to_string();
        dev.last_seen_ms = now;
        let cloned = dev.clone();
        let _ = self.save();
        Some(cloned)
    }

    pub fn upsert_with_token(
        &mut self,
        id: String,
        name: String,
        os: String,
        plaintext_token: &str,
        addr: String,
    ) -> std::io::Result<PairedDevice> {
        let rec = PairedDevice {
            id: id.clone(),
            name,
            os,
            token_hash: sha256_hex(plaintext_token.as_bytes()),
            last_addr: addr,
            last_seen_ms: now_unix_ms(),
        };
        if let Some(existing) = self.devices.iter_mut().find(|d| d.id == id) {
            *existing = rec.clone();
        } else {
            self.devices.push(rec.clone());
        }
        self.save()?;
        Ok(rec)
    }

    pub fn forget(&mut self, id: &str) -> bool {
        let before = self.devices.len();
        self.devices.retain(|d| d.id != id);
        if self.devices.len() != before {
            let _ = self.save();
            true
        } else {
            false
        }
    }

    fn save(&self) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_vec_pretty(&PairedFile {
            devices: self.devices.clone(),
        })
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        write_atomic_private(&self.path, &body)
    }
}

fn write_atomic_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paired_store_persists_and_verifies_v3_token_hash() {
        let dir = std::env::temp_dir().join("twindesk-v4-paired-test");
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("paired.json");

        let mut store = PairedStore::load(path.clone());
        let token = "ab".repeat(32);
        store
            .upsert_with_token(
                "phone-1".into(),
                "Pixel 9".into(),
                "android".into(),
                &token,
                "203.0.113.10".into(),
            )
            .unwrap();

        let mut reloaded = PairedStore::load(path);
        assert!(reloaded.verify_token("phone-1", &token, "203.0.113.11").is_some());
        assert!(reloaded.verify_token("phone-1", &"cd".repeat(32), "203.0.113.11").is_none());
        assert!(reloaded.forget("phone-1"));
        assert!(reloaded.list().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
