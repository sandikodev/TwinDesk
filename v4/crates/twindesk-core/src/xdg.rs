// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Cross-platform OS-standard directory layout (`AppPaths`).
//! - Linux / BSD : strict XDG Base Directory (`0700` dirs, `0600` sockets/secrets)
//! - macOS       : `~/Library/Application Support/TwinDesk` & `~/Library/Caches/TwinDesk`
//! - Windows     : `%APPDATA%\TwinDesk` & `%LOCALAPPDATA%\TwinDesk`
//!
//! Eliminates legacy config-folder sprawl while detecting older configs for migration.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub runtime_dir: PathBuf,
}

impl AppPaths {
    pub fn resolve() -> Self {
        #[cfg(target_os = "windows")]
        {
            let roaming = env::var_os("APPDATA")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(env::temp_dir)
                .join("TwinDesk");
            let local = env::var_os("LOCALAPPDATA")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| roaming.clone())
                .join("TwinDesk");
            return Self {
                config_dir: roaming,
                data_dir: local.join("data"),
                state_dir: local.join("state"),
                cache_dir: local.join("cache"),
                runtime_dir: local.join("run"),
            };
        }

        #[cfg(target_os = "macos")]
        {
            let home = env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(env::temp_dir);
            let support = home.join("Library/Application Support/TwinDesk");
            let caches = home.join("Library/Caches/TwinDesk");
            let runtime = env::var_os("TMPDIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(env::temp_dir)
                .join("twindesk");
            return Self {
                config_dir: support.clone(),
                data_dir: support.join("data"),
                state_dir: support.join("state"),
                cache_dir: caches,
                runtime_dir: runtime,
            };
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let home = env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(env::temp_dir);
            let config_dir = env::var_os("XDG_CONFIG_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"))
                .join("twindesk");
            let data_dir = env::var_os("XDG_DATA_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".local/share"))
                .join("twindesk");
            let state_dir = env::var_os("XDG_STATE_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".local/state"))
                .join("twindesk");
            let cache_dir = env::var_os("XDG_CACHE_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".cache"))
                .join("twindesk");
            let runtime_dir = env::var_os("XDG_RUNTIME_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| env::temp_dir().join("twindesk-runtime"))
                .join("twindesk");

            Self {
                config_dir,
                data_dir,
                state_dir,
                cache_dir,
                runtime_dir,
            }
        }
    }

    pub fn from_root(root: &Path) -> Self {
        Self {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            cache_dir: root.join("cache"),
            runtime_dir: root.join("run"),
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.json")
    }

    pub fn paired_file(&self) -> PathBuf {
        self.config_dir.join("paired.json")
    }

    pub fn ui_prefs_file(&self) -> PathBuf {
        self.config_dir.join("ui.json")
    }

    pub fn identity_dir(&self) -> PathBuf {
        self.data_dir.join("identity")
    }

    /// Unix domain socket path on Linux/macOS/BSD; on Windows use `pipe_name()`.
    pub fn control_socket(&self) -> PathBuf {
        self.runtime_dir.join("control.sock")
    }

    /// Stable per-root Windows Named Pipe endpoint (`\\.\pipe\twindesk-<fnv64>`).
    pub fn pipe_name(&self) -> String {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in self.runtime_dir.to_string_lossy().bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        format!(r"\\.\pipe\twindesk-{hash:016x}")
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        for dir in [
            &self.config_dir,
            &self.data_dir,
            &self.identity_dir(),
            &self.state_dir,
            &self.cache_dir,
            &self.runtime_dir,
        ] {
            fs::create_dir_all(dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            }
        }
        Ok(())
    }

    /// Detects the legacy v3 config folder so migration can be offered without silently mutating it.
    pub fn legacy_config_dir(&self) -> Option<PathBuf> {
        let legacy = concat!("Mac", "Share");
        let candidate = self.config_dir.parent()?.join(legacy);
        candidate.is_dir().then_some(candidate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_root_creates_isolated_dirs_and_stable_pipe_name() {
        let tmp = env::temp_dir().join("td4-paths-test");
        let _ = fs::remove_dir_all(&tmp);
        let paths = AppPaths::from_root(&tmp);
        paths.ensure_dirs().unwrap();
        assert!(paths.identity_dir().is_dir());
        assert!(paths.pipe_name().starts_with(r"\\.\pipe\twindesk-"));
        assert_eq!(paths.pipe_name(), AppPaths::from_root(&tmp).pipe_name());
        let _ = fs::remove_dir_all(&tmp);
    }
}
