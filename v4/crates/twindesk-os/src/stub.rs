// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Placeholder OS detection for non-Linux targets (Windows `windows-rs`, macOS `objc2`+Swift, FreeBSD).

pub fn detect_stack_summary() -> String {
    format!("{}/native-stub", std::env::consts::OS)
}
