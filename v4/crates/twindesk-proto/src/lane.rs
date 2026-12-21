// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Zero-allocation v1-compat UDP input lane (`tdfast`) built on `ring` + `zeroize`.
//!
//! Wire format (byte-for-byte compatible with TwinDesk v3.x `shared/inputlane.js`):
//!   0..2 'T''L' | 2 ver=1 | 3 type | 4..12 seq u64 LE | AES-256-GCM(body) | 16-byte tag
//!   AAD = bytes 0..12, nonce = 00000000 || seq (8 bytes LE).
//!   keys = HKDF-SHA256(key, empty salt, "twindesk-il-v1 host" | "twindesk-il-v1 guest", 32).

use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::hkdf;
use thiserror::Error;
use zeroize::{Zeroize, ZeroizeOnDrop};

pub const HDR: usize = 12;
pub const TAG: usize = 16;
pub const MAX_PACKET: usize = 1200;
pub const VER: u8 = 1;
pub const PING: u8 = 1;
pub const PONG: u8 = 2;
pub const MOVE: u8 = 3;
pub const EVENTS: u8 = 4;
pub const PAD: u8 = 5;
pub const MOVE_BODY: usize = 28;
pub const PAD_BODY: usize = 16;
pub const EVENTS_KEEP: usize = 4;
pub const WINDOW: u64 = 64;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LaneError {
    #[error("packet exceeds MAX_PACKET ({0} > {MAX_PACKET})")]
    PacketTooLarge(usize),
    #[error("output buffer too small (need {need}, got {have})")]
    BufferTooSmall { need: usize, have: usize },
    #[error("AEAD seal failed")]
    SealFailed,
    #[error("invalid or unauthenticated packet")]
    InvalidPacket,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Host,
    Guest,
}

impl Role {
    const fn info(self) -> &'static [u8] {
        match self {
            Self::Host => b"twindesk-il-v1 host",
            Self::Guest => b"twindesk-il-v1 guest",
        }
    }

    const fn other(self) -> Self {
        match self {
            Self::Host => Self::Guest,
            Self::Guest => Self::Host,
        }
    }
}

#[derive(Zeroize, ZeroizeOnDrop)]
pub struct RawKey([u8; 32]);

impl RawKey {
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Derived send/receive AES-256-GCM keys. Raw key bytes are zeroized on drop.
pub struct LaneKeys {
    tx: LessSafeKey,
    rx: LessSafeKey,
    tx_raw: RawKey,
    rx_raw: RawKey,
}

struct Len32;
impl hkdf::KeyType for Len32 {
    fn len(&self) -> usize {
        32
    }
}

fn hkdf_derive(secret: &[u8; 32], info: &[u8]) -> RawKey {
    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, &[]);
    let prk = salt.extract(secret);
    let info_slices = [info];
    let okm = prk
        .expand(&info_slices, Len32)
        .expect("32-byte HKDF-SHA256 expand never fails");
    let mut out = [0u8; 32];
    okm.fill(&mut out).expect("32-byte fill");
    RawKey(out)
}

impl LaneKeys {
    pub fn derive(master_key: &[u8; 32], role: Role) -> Self {
        let tx_raw = hkdf_derive(master_key, role.info());
        let rx_raw = hkdf_derive(master_key, role.other().info());
        let tx = LessSafeKey::new(
            UnboundKey::new(&AES_256_GCM, tx_raw.as_bytes()).expect("32-byte AES-256 key"),
        );
        let rx = LessSafeKey::new(
            UnboundKey::new(&AES_256_GCM, rx_raw.as_bytes()).expect("32-byte AES-256 key"),
        );
        Self {
            tx,
            rx,
            tx_raw,
            rx_raw,
        }
    }

    pub fn tx_raw(&self) -> &[u8; 32] {
        self.tx_raw.as_bytes()
    }

    pub fn rx_raw(&self) -> &[u8; 32] {
        self.rx_raw.as_bytes()
    }

    /// Zero-allocation in-place AEAD seal into caller-owned buffer `out`.
    /// Returns the total sealed wire length (`HDR + body.len() + TAG`).
    pub fn seal_into(
        &self,
        typ: u8,
        seq: u64,
        body: &[u8],
        out: &mut [u8],
    ) -> Result<usize, LaneError> {
        let total = HDR + body.len() + TAG;
        if total > MAX_PACKET {
            return Err(LaneError::PacketTooLarge(total));
        }
        if out.len() < total {
            return Err(LaneError::BufferTooSmall {
                need: total,
                have: out.len(),
            });
        }
        out[0] = b'T';
        out[1] = b'L';
        out[2] = VER;
        out[3] = typ;
        out[4..12].copy_from_slice(&seq.to_le_bytes());

        let (hdr, rest) = out[..total].split_at_mut(HDR);
        let (ct, tag_slot) = rest.split_at_mut(body.len());
        ct.copy_from_slice(body);

        let tag = self
            .tx
            .seal_in_place_separate_tag(nonce_of(seq), Aad::from(&*hdr), ct)
            .map_err(|_| LaneError::SealFailed)?;
        tag_slot.copy_from_slice(tag.as_ref());
        Ok(total)
    }

    /// Zero-allocation in-place AEAD open. Decrypts `pkt` in place and returns
    /// `(type, seq, plaintext_slice)` pointing directly inside `pkt`.
    pub fn open_in_place<'a>(&self, pkt: &'a mut [u8]) -> Result<(u8, u64, &'a [u8]), LaneError> {
        if pkt.len() < HDR + TAG
            || pkt.len() > MAX_PACKET
            || pkt[0] != b'T'
            || pkt[1] != b'L'
            || pkt[2] != VER
        {
            return Err(LaneError::InvalidPacket);
        }
        let typ = pkt[3];
        let seq = u64::from_le_bytes(pkt[4..12].try_into().map_err(|_| LaneError::InvalidPacket)?);
        let (hdr, ct_and_tag) = pkt.split_at_mut(HDR);
        let plain = self
            .rx
            .open_in_place(nonce_of(seq), Aad::from(&*hdr), ct_and_tag)
            .map_err(|_| LaneError::InvalidPacket)?;
        Ok((typ, seq, plain))
    }
}

fn nonce_of(seq: u64) -> Nonce {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(&seq.to_le_bytes());
    Nonce::assume_unique_for_key(n)
}

/// 64-wide sliding replay window (WireGuard style).
#[derive(Clone, Debug)]
pub struct ReplayWindow {
    slots: [u64; WINDOW as usize],
    max: u64,
}

impl ReplayWindow {
    pub const fn new() -> Self {
        Self {
            slots: [0; WINDOW as usize],
            max: 0,
        }
    }

    pub const fn ok(&self, seq: u64) -> bool {
        if seq < 1 {
            return false;
        }
        if seq > self.max {
            return true;
        }
        if self.max - seq >= WINDOW {
            return false;
        }
        self.slots[(seq % WINDOW) as usize] != seq
    }

    pub fn mark(&mut self, seq: u64) {
        self.slots[(seq % WINDOW) as usize] = seq;
        if seq > self.max {
            self.max = seq;
        }
    }
}

impl Default for ReplayWindow {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Move {
    pub route: u32,
    pub mn: u32,
    pub es: u32,
    pub cx: f64,
    pub cy: f64,
}

pub fn encode_move(s: &Move) -> [u8; MOVE_BODY] {
    let mut b = [0u8; MOVE_BODY];
    b[0..4].copy_from_slice(&s.route.to_le_bytes());
    b[4..8].copy_from_slice(&s.mn.to_le_bytes());
    b[8..12].copy_from_slice(&s.es.to_le_bytes());
    b[12..20].copy_from_slice(&s.cx.to_le_bytes());
    b[20..28].copy_from_slice(&s.cy.to_le_bytes());
    b
}

pub fn decode_move(b: &[u8]) -> Option<Move> {
    if b.len() != MOVE_BODY {
        return None;
    }
    let u = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().ok().unwrap());
    let f = |o: usize| f64::from_le_bytes(b[o..o + 8].try_into().ok().unwrap());
    let s = Move {
        route: u(0),
        mn: u(4),
        es: u(8),
        cx: f(12),
        cy: f(20),
    };
    (s.cx.is_finite() && s.cy.is_finite()).then_some(s)
}

/// Gamepad UDP state (`TYPE::PAD = 5`): 4-byte sequence number + 12-byte controller payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct PadPacket {
    pub seq: u32,
    pub bytes: [u8; 12],
}

pub fn encode_pad(p: &PadPacket) -> [u8; PAD_BODY] {
    let mut b = [0u8; PAD_BODY];
    b[0..4].copy_from_slice(&p.seq.to_le_bytes());
    b[4..16].copy_from_slice(&p.bytes);
    b
}

pub fn decode_pad(b: &[u8]) -> Option<PadPacket> {
    if b.len() != PAD_BODY {
        return None;
    }
    let seq = u32::from_le_bytes(b[0..4].try_into().ok()?);
    let mut bytes = [0u8; 12];
    bytes.copy_from_slice(&b[4..16]);
    Some(PadPacket { seq, bytes })
}

/// Encode up to `EVENTS_KEEP` newest events into a stack buffer (0 heap allocs).
pub fn encode_events_into(events: &[(u32, &[u8])], out: &mut [u8]) -> Option<usize> {
    let room = (MAX_PACKET - HDR - TAG - 1).min(out.len().saturating_sub(1));
    let mut picked: [usize; EVENTS_KEEP] = [0; EVENTS_KEEP];
    let mut count = 0usize;
    let mut used = 0usize;
    for (idx, (_, json)) in events.iter().enumerate().rev() {
        if count >= EVENTS_KEEP {
            break;
        }
        let need = 6 + json.len();
        if used + need > room {
            break;
        }
        picked[count] = idx;
        count += 1;
        used += need;
    }
    if count == 0 {
        return None;
    }
    out[0] = count as u8;
    let mut off = 1;
    for &idx in picked[..count].iter().rev() {
        let (es, json) = events[idx];
        out[off..off + 4].copy_from_slice(&es.to_le_bytes());
        out[off + 4..off + 6].copy_from_slice(&(json.len() as u16).to_le_bytes());
        out[off + 6..off + 6 + json.len()].copy_from_slice(json);
        off += 6 + json.len();
    }
    Some(off)
}

pub fn decode_events(b: &[u8]) -> Vec<(u32, Vec<u8>)> {
    let mut out = Vec::new();
    if b.is_empty() {
        return out;
    }
    let n = b[0] as usize;
    let mut off = 1;
    for _ in 0..n {
        if off + 6 > b.len() {
            break;
        }
        let es = u32::from_le_bytes(b[off..off + 4].try_into().unwrap());
        let len = u16::from_le_bytes(b[off + 4..off + 6].try_into().unwrap()) as usize;
        off += 6;
        if off + len > b.len() {
            break;
        }
        out.push((es, b[off..off + len].to_vec()));
        off += len;
    }
    out
}

pub fn hex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}
