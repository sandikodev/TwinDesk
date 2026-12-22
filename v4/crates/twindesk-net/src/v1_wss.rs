// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Pure-Rust TLS 1.2/1.3 + RFC 6455 WebSocket v1 server for TwinDesk v3 Android, iOS & Desktop interop.
//! Uses `rustls` + `ring` already in workspace (ZERO extra crate dependencies!).

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Instant;

use ring::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
pub use rustls::ServerConfig;
use rustls::{ClientConfig, ClientConnection, ServerConnection};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::identity::{NodeIdentity, PinnedCertVerifier, ring_provider};

pub const MAX_WS_PAYLOAD: usize = 16 * 1024 * 1024;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

pub fn tls_server_config(id: &NodeIdentity) -> Result<Arc<ServerConfig>, String> {
    let cfg = ServerConfig::builder_with_provider(ring_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("tls versions: {e}"))?
        .with_no_client_auth()
        .with_single_cert(id.cert_chain(), id.private_key())
        .map_err(|e| format!("tls cert: {e}"))?;
    Ok(Arc::new(cfg))
}

pub fn tls_client_config_unpinned() -> Result<Arc<ClientConfig>, String> {
    let cfg = ClientConfig::builder_with_provider(ring_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("tls client versions: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(PinnedCertVerifier::pairing_unpinned())
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// Minimal cancel-safe async TLS stream wrapping `tokio::net::TcpStream` + `rustls::Connection`.
pub struct TlsStream {
    tcp: TcpStream,
    conn: rustls::Connection,
    in_overflow: Vec<u8>,
    out_buf: Vec<u8>,
    out_pos: usize,
    last_rx_at: Instant,
}

impl TlsStream {
    pub async fn accept(tcp: TcpStream, cfg: Arc<ServerConfig>) -> Result<Self, String> {
        let server = ServerConnection::new(cfg).map_err(|e| format!("tls server new: {e}"))?;
        let mut s = Self {
            tcp,
            conn: rustls::Connection::Server(server),
            in_overflow: Vec::new(),
            out_buf: Vec::new(),
            out_pos: 0,
            last_rx_at: Instant::now(),
        };
        s.complete_handshake().await?;
        Ok(s)
    }

    pub async fn connect(tcp: TcpStream, cfg: Arc<ClientConfig>) -> Result<Self, String> {
        let name = rustls::pki_types::ServerName::try_from("twindesk.local")
            .map_err(|e| format!("server name: {e}"))?;
        let client =
            ClientConnection::new(cfg, name).map_err(|e| format!("tls client new: {e}"))?;
        let mut s = Self {
            tcp,
            conn: rustls::Connection::Client(client),
            in_overflow: Vec::new(),
            out_buf: Vec::new(),
            out_pos: 0,
            last_rx_at: Instant::now(),
        };
        s.complete_handshake().await?;
        Ok(s)
    }

    pub fn last_rx_at(&self) -> Instant {
        self.last_rx_at
    }

    /// Cancel-safe TLS ciphertext flush: preserves partially written bytes across `tokio::select!`.
    async fn flush_tls_out(&mut self) -> Result<(), String> {
        loop {
            while self.out_pos < self.out_buf.len() {
                let n = self
                    .tcp
                    .write(&self.out_buf[self.out_pos..])
                    .await
                    .map_err(|e| format!("tcp write: {e}"))?;
                if n == 0 {
                    return Err("tcp write returned 0".into());
                }
                self.out_pos += n;
            }
            self.out_buf.clear();
            self.out_pos = 0;
            if !self.conn.wants_write() {
                break;
            }
            self.conn
                .write_tls(&mut self.out_buf)
                .map_err(|e| format!("tls write_tls: {e}"))?;
            if self.out_buf.is_empty() {
                break;
            }
        }
        self.tcp
            .flush()
            .await
            .map_err(|e| format!("tcp flush: {e}"))
    }

    async fn pump_tls_in(&mut self) -> Result<usize, String> {
        let mut chunk = if self.in_overflow.is_empty() {
            let mut buf = [0u8; 16 * 1024];
            let n = self
                .tcp
                .read(&mut buf)
                .await
                .map_err(|e| format!("tcp read: {e}"))?;
            if n == 0 {
                return Ok(0);
            }
            self.last_rx_at = Instant::now();
            buf[..n].to_vec()
        } else {
            std::mem::take(&mut self.in_overflow)
        };

        let total = chunk.len();
        let mut slice: &[u8] = &chunk;
        while !slice.is_empty() {
            // Respect rustls 16 KiB received_plaintext backpressure: never call read_tls
            // when wants_read() is false, and stop as soon as plaintext is ready to drain.
            if !self.conn.wants_read() {
                self.in_overflow = slice.to_vec();
                break;
            }
            let rd = self
                .conn
                .read_tls(&mut slice)
                .map_err(|e| format!("tls read_tls: {e}"))?;
            if rd == 0 {
                self.in_overflow = slice.to_vec();
                break;
            }
            let io_state = match self.conn.process_new_packets() {
                Ok(s) => s,
                Err(e) => {
                    let _ = self.flush_tls_out().await;
                    return Err(format!("tls packet: {e}"));
                }
            };
            if io_state.plaintext_bytes_to_read() > 0 || !self.conn.wants_read() {
                if !slice.is_empty() {
                    self.in_overflow = slice.to_vec();
                }
                break;
            }
        }
        chunk.clear();
        Ok(total)
    }

    async fn complete_handshake(&mut self) -> Result<(), String> {
        while self.conn.is_handshaking() {
            self.flush_tls_out().await?;
            if self.conn.wants_read() {
                let n = self.pump_tls_in().await?;
                if n == 0 && self.conn.is_handshaking() {
                    return Err("EOF during TLS handshake".into());
                }
            }
        }
        self.flush_tls_out().await
    }

    /// Cancel-safe plaintext read: never writes TLS records while awaiting TCP input.
    pub async fn read_some(&mut self, dst: &mut [u8]) -> Result<usize, String> {
        loop {
            match self.conn.reader().read(dst) {
                Ok(n) if n > 0 => return Ok(n),
                Ok(_) => return Ok(0),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let n = self.pump_tls_in().await?;
                    if n == 0 {
                        return Ok(0);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(0),
                Err(e) => return Err(format!("tls read: {e}")),
            }
        }
    }

    pub async fn write_all(&mut self, mut data: &[u8]) -> Result<(), String> {
        self.flush_tls_out().await?;
        while !data.is_empty() {
            let n = self
                .conn
                .writer()
                .write(data)
                .map_err(|e| format!("tls plain write: {e}"))?;
            data = &data[n..];
            self.flush_tls_out().await?;
        }
        Ok(())
    }
}

/// Pure-Rust cancel-safe RFC 6455 WebSocket stream over `TlsStream`.
pub struct WsStream {
    tls: TlsStream,
    buf: Vec<u8>,
    assembled: Vec<u8>,
    in_text: bool,
    pending_pong: Option<Vec<u8>>,
    is_client: bool,
}

impl WsStream {
    /// Performs the server-side RFC 6455 HTTP/1.1 Upgrade handshake.
    pub async fn accept(mut tls: TlsStream) -> Result<Self, String> {
        let mut buf = Vec::with_capacity(2048);
        let mut tmp = [0u8; 2048];
        let hdr_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            if buf.len() > 16 * 1024 {
                return Err("WS upgrade header too large".into());
            }
            let n = tls.read_some(&mut tmp).await?;
            if n == 0 {
                return Err("EOF before WS upgrade".into());
            }
            buf.extend_from_slice(&tmp[..n]);
        };

        let head = String::from_utf8_lossy(&buf[..hdr_end]);
        let mut ws_key = None;
        for line in head.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':')
                && k.eq_ignore_ascii_case("sec-websocket-key")
            {
                ws_key = Some(v.trim().to_string());
                break;
            }
        }
        let Some(key) = ws_key else {
            return Err("missing Sec-WebSocket-Key".into());
        };
        let accept = ws_accept_key(&key);
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        tls.write_all(resp.as_bytes()).await?;
        let leftover = buf.split_off(hdr_end);
        Ok(Self {
            tls,
            buf: leftover,
            assembled: Vec::new(),
            in_text: false,
            pending_pong: None,
            is_client: false,
        })
    }

    /// Performs a client-side RFC 6455 HTTP/1.1 Upgrade handshake (used by v1 client & tests).
    pub async fn connect(mut tls: TlsStream) -> Result<Self, String> {
        let req = "GET / HTTP/1.1\r\nHost: twindesk.local\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
        tls.write_all(req.as_bytes()).await?;
        let mut buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 1024];
        let hdr_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = tls.read_some(&mut tmp).await?;
            if n == 0 {
                return Err("EOF during WS client upgrade".into());
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..hdr_end]);
        if !head.starts_with("HTTP/1.1 101") {
            return Err(format!("WS upgrade rejected: {}", head.lines().next().unwrap_or("")));
        }
        let leftover = buf.split_off(hdr_end);
        Ok(Self {
            tls,
            buf: leftover,
            assembled: Vec::new(),
            in_text: false,
            pending_pong: None,
            is_client: true,
        })
    }

    pub fn last_rx_at(&self) -> Instant {
        self.tls.last_rx_at()
    }

    async fn ensure_bytes(&mut self, needed: usize) -> Result<bool, String> {
        let mut tmp = [0u8; 16 * 1024];
        while self.buf.len() < needed {
            let n = self.tls.read_some(&mut tmp).await?;
            if n == 0 {
                return Ok(false);
            }
            self.buf.extend_from_slice(&tmp[..n]);
        }
        Ok(true)
    }

    /// Reads the next complete UTF-8 WebSocket text message (cancel-safe across `tokio::select!`).
    pub async fn recv_text(&mut self) -> Result<Option<String>, String> {
        loop {
            if !self.ensure_bytes(2).await? {
                return Ok(None);
            }
            let b0 = self.buf[0];
            let b1 = self.buf[1];
            if (b0 & 0x70) != 0 {
                return Err("non-zero WS RSV bits".into());
            }
            let fin = (b0 & 0x80) != 0;
            let opcode = b0 & 0x0f;
            let masked = (b1 & 0x80) != 0;
            let len7 = (b1 & 0x7f) as usize;

            let mut offset = 2usize;
            let payload_len = match len7 {
                0..=125 => len7,
                126 => {
                    if !self.ensure_bytes(4).await? {
                        return Ok(None);
                    }
                    offset = 4;
                    u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize
                }
                127 => {
                    if !self.ensure_bytes(10).await? {
                        return Ok(None);
                    }
                    offset = 10;
                    let v = u64::from_be_bytes(self.buf[2..10].try_into().unwrap());
                    usize::try_from(v).map_err(|_| "WS frame too large".to_string())?
                }
                _ => unreachable!(),
            };

            if payload_len > MAX_WS_PAYLOAD || self.assembled.len() + payload_len > MAX_WS_PAYLOAD {
                return Err("WS payload exceeds 16 MiB limit".into());
            }

            let mask_len = if masked { 4 } else { 0 };
            let total = offset + mask_len + payload_len;
            if !self.ensure_bytes(total).await? {
                return Ok(None);
            }

            let mask = if masked {
                [
                    self.buf[offset],
                    self.buf[offset + 1],
                    self.buf[offset + 2],
                    self.buf[offset + 3],
                ]
            } else {
                [0; 4]
            };
            let mut payload = self.buf[offset + mask_len..total].to_vec();
            self.buf.drain(..total);

            if masked {
                for (i, byte) in payload.iter_mut().enumerate() {
                    *byte ^= mask[i & 3];
                }
            }

            match opcode {
                0x1 => {
                    self.assembled.clear();
                    self.assembled.extend_from_slice(&payload);
                    self.in_text = true;
                    if fin {
                        self.in_text = false;
                        let out = std::mem::take(&mut self.assembled);
                        return String::from_utf8(out)
                            .map(Some)
                            .map_err(|e| format!("invalid UTF-8 WS text: {e}"));
                    }
                }
                0x0 if self.in_text => {
                    self.assembled.extend_from_slice(&payload);
                    if fin {
                        self.in_text = false;
                        let out = std::mem::take(&mut self.assembled);
                        return String::from_utf8(out)
                            .map(Some)
                            .map_err(|e| format!("invalid UTF-8 WS text: {e}"));
                    }
                }
                0x8 => return Ok(None),
                0x9 => {
                    self.pending_pong = Some(payload);
                }
                0xA => {}
                0x2 => return Err("binary WS frames are not permitted in v1 protocol".into()),
                other => return Err(format!("unsupported WS opcode 0x{other:x}")),
            }
        }
    }

    pub async fn flush_pending(&mut self) -> Result<(), String> {
        if let Some(p) = self.pending_pong.take() {
            self.send_frame(0xA, &p).await?;
        }
        self.tls.flush_tls_out().await
    }

    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.push(0x80 | (opcode & 0x0f));
        let mask_bit = if self.is_client { 0x80 } else { 0x00 };
        let len = payload.len();
        if len < 126 {
            frame.push(mask_bit | (len as u8));
        } else if len <= u16::MAX as usize {
            frame.push(mask_bit | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(mask_bit | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        if self.is_client {
            let mask = [0x37u8, 0xfa, 0x21, 0x3d];
            frame.extend_from_slice(&mask);
            for (i, &b) in payload.iter().enumerate() {
                frame.push(b ^ mask[i & 3]);
            }
        } else {
            frame.extend_from_slice(payload);
        }
        self.tls.write_all(&frame).await
    }

    pub async fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send_frame(0x1, text.as_bytes()).await
    }

    pub async fn send_json(&mut self, val: &Value) -> Result<(), String> {
        self.send_text(&val.to_string()).await
    }
}

fn ws_accept_key(key: &str) -> String {
    let mut input = String::with_capacity(key.len() + WS_GUID.len());
    input.push_str(key);
    input.push_str(WS_GUID);
    let d = digest(&SHA1_FOR_LEGACY_USE_ONLY, input.as_bytes());
    b64_encode(d.as_ref())
}

pub fn b64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map(u32::from).unwrap_or(0);
        let b2 = chunk.get(2).copied().map(u32::from).unwrap_or(0);
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let clean: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !clean.len().is_multiple_of(4) {
        return None;
    }
    let val = |b: u8| -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a' + 26)),
            b'0'..=b'9' => Some(u32::from(b - b'0' + 52)),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for chunk in clean.as_chunks::<4>().0 {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let c_pad = chunk[2] == b'=';
        let d_pad = chunk[3] == b'=';
        let c = if c_pad { 0 } else { val(chunk[2])? };
        let d = if d_pad { 0 } else { val(chunk[3])? };
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((n >> 16) & 0xff) as u8);
        if !c_pad {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if !d_pad {
            out.push((n & 0xff) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::net::TcpListener;

    #[test]
    fn rfc6455_accept_key_and_base64_match_spec() {
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        let raw = b"TwinDesk v4 pure-Rust WSS!";
        assert_eq!(b64_decode(&b64_encode(raw)).as_deref(), Some(raw.as_slice()));
    }

    #[tokio::test]
    async fn tls_wss_v1_json_roundtrip() {
        let id = NodeIdentity::generate("TwinDesk-Test").unwrap();
        let scfg = tls_server_config(&id).unwrap();
        let ccfg = tls_client_config_unpinned().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let tls = TlsStream::accept(tcp, scfg).await.unwrap();
            let mut ws = WsStream::accept(tls).await.unwrap();
            let msg = ws.recv_text().await.unwrap().unwrap();
            let v: Value = serde_json::from_str(&msg).unwrap();
            assert_eq!(v["t"], "hello");
            ws.send_json(&json!({"t": "welcome", "v": 1, "os": "linux"}))
                .await
                .unwrap();
        });

        let tcp = TcpStream::connect(addr).await.unwrap();
        let tls = TlsStream::connect(tcp, ccfg).await.unwrap();
        let mut ws = WsStream::connect(tls).await.unwrap();
        ws.send_json(&json!({"t": "hello", "v": 1, "os": "android"}))
            .await
            .unwrap();
        let reply: Value = serde_json::from_str(&ws.recv_text().await.unwrap().unwrap()).unwrap();
        assert_eq!(reply["t"], "welcome");
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn tls_wss_handles_large_burst_without_plaintext_buffer_full() {
        let id = NodeIdentity::generate("TwinDesk-Burst").unwrap();
        let scfg = tls_server_config(&id).unwrap();
        let ccfg = tls_client_config_unpinned().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        const COUNT: usize = 85;
        let payload_blob = "A".repeat(24 * 1024);

        let server_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let tls = TlsStream::accept(tcp, scfg).await.unwrap();
            let mut ws = WsStream::accept(tls).await.unwrap();
            for i in 0..COUNT {
                let raw = ws.recv_text().await.expect("burst frame ok").expect("not eof");
                let v: Value = serde_json::from_str(&raw).unwrap();
                assert_eq!(v["seq"].as_u64(), Some(i as u64));
                assert_eq!(v["data"].as_str().map(str::len), Some(24 * 1024));
            }
            ws.send_json(&json!({"t": "ok", "count": COUNT}))
                .await
                .unwrap();
        });

        let tcp = TcpStream::connect(addr).await.unwrap();
        let tls = TlsStream::connect(tcp, ccfg).await.unwrap();
        let mut ws = WsStream::connect(tls).await.unwrap();
        for i in 0..COUNT {
            ws.send_json(&json!({"t": "media.thumb", "seq": i, "data": payload_blob}))
                .await
                .unwrap();
        }
        let done: Value = serde_json::from_str(&ws.recv_text().await.unwrap().unwrap()).unwrap();
        assert_eq!(done["count"].as_u64(), Some(COUNT as u64));
        server_task.await.unwrap();
    }
}
