// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Zero-GC SHA-256 content-deduped clipboard coordinator (prevents peer echo loops).

use twindesk_proto::sas::sha256_hex;

pub const MAX_CLIP_TEXT_BYTES: usize = 2 * 1024 * 1024;
const MAX_HISTORY: usize = 30;

#[derive(Clone, Debug, Default)]
pub struct ClipboardEngine {
    last_hash: Option<String>,
    last_text: Option<String>,
    history: Vec<String>,
}

impl ClipboardEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Accepts incoming text if within limits and distinct from the last seen digest.
    /// Returns `true` when the clipboard content genuinely changed.
    pub fn accept_text(&mut self, text: String) -> bool {
        if text.is_empty() || text.len() > MAX_CLIP_TEXT_BYTES {
            return false;
        }
        let hash = sha256_hex(text.as_bytes());
        if self.last_hash.as_deref() == Some(hash.as_str()) {
            return false;
        }
        self.last_hash = Some(hash);
        self.last_text = Some(text.clone());
        self.history.retain(|h| h != &text);
        self.history.insert(0, text);
        if self.history.len() > MAX_HISTORY {
            self.history.truncate(MAX_HISTORY);
        }
        true
    }

    pub fn current_text(&self) -> Option<&str> {
        self.last_text.as_deref()
    }

    pub fn history(&self) -> &[String] {
        &self.history
    }

    pub fn clear_history(&mut self) {
        self.history.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_dedupes_echoes() {
        let mut c = ClipboardEngine::new();
        assert!(c.accept_text("hello twindesk".into()));
        assert!(!c.accept_text("hello twindesk".into()));
        assert!(c.accept_text("updated".into()));
        assert_eq!(c.current_text(), Some("updated"));
    }
}
