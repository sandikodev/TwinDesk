// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Zero-GC SHA-256 content-deduped clipboard coordinator (prevents peer echo loops).

use twindesk_proto::sas::sha256_hex;

pub const MAX_CLIP_TEXT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_CLIP_PNG_BYTES: usize = 10 * 1024 * 1024;
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const MAX_HISTORY: usize = 30;

#[derive(Clone, Debug, Default)]
pub struct ClipboardEngine {
    last_hash: Option<String>,
    last_text: Option<String>,
    last_png_hash: Option<String>,
    last_png: Option<Vec<u8>>,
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

    /// Accepts incoming PNG image bytes (≤10 MiB, valid PNG magic, SHA-256 deduplicated).
    pub fn accept_png(&mut self, png: Vec<u8>) -> bool {
        if png.len() < PNG_MAGIC.len() || png.len() > MAX_CLIP_PNG_BYTES {
            return false;
        }
        if &png[..8] != PNG_MAGIC {
            return false;
        }
        let hash = sha256_hex(&png);
        if self.last_png_hash.as_deref() == Some(hash.as_str()) {
            return false;
        }
        self.last_png_hash = Some(hash);
        self.last_png = Some(png);
        true
    }

    pub fn current_text(&self) -> Option<&str> {
        self.last_text.as_deref()
    }

    pub fn current_png(&self) -> Option<&[u8]> {
        self.last_png.as_deref()
    }

    pub fn history(&self) -> &[String] {
        &self.history
    }

    pub fn clear_history(&mut self) {
        // Keep `last_text` and `last_png_hash` intact so the Wayland clipboard watcher
        // does not immediately re-ingest the same OS clipboard item right after clearing.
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
        assert_eq!(c.history(), &["updated", "hello twindesk"]);

        // PNG magic validation + SHA-256 dedupe
        assert!(!c.accept_png(b"not a png".to_vec()));
        let mut fake_png = PNG_MAGIC.to_vec();
        fake_png.extend_from_slice(b"IHDR-dummy-payload");
        assert!(c.accept_png(fake_png.clone()));
        assert!(!c.accept_png(fake_png));
        assert!(c.current_png().is_some());
    }
}
