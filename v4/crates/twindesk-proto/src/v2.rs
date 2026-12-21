// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Typed binary v2 wire protocol (`postcard`) over QUIC streams & datagrams.

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const MAX_CONTROL_FRAME: usize = 4 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("control frame exceeds limit ({0} bytes)")]
    FrameTooLarge(usize),
    #[error("serialization failed: {0}")]
    Codec(#[from] postcard::Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OsKind {
    Linux,
    Windows,
    Mac,
    FreeBsd,
    Android,
    Ios,
}

impl OsKind {
    pub const fn is_phone(self) -> bool {
        matches!(self, Self::Android | Self::Ios)
    }

    pub const fn wire_v1(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Windows => "win",
            Self::Mac => "mac",
            Self::FreeBsd => "freebsd",
            Self::Android => "android",
            Self::Ios => "ios",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EdgeSide {
    Left,
    Right,
    Top,
    Bottom,
}

impl EdgeSide {
    pub const fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub quic_v2: bool,
    pub mesh: bool,
    pub gamepad_udp: bool,
    pub raw_binary_clip: bool,
    pub crossing_modifier_v1: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolStamp {
    pub origin: String,
    pub seq: u64,
    pub hops: u8,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ControlMsg {
    Hello {
        protocol: u8,
        device_id: String,
        name: String,
        os: OsKind,
        caps: Capabilities,
    },
    Welcome {
        protocol: u8,
        device_id: String,
        name: String,
        os: OsKind,
        caps: Capabilities,
    },
    Ping {
        nonce: u64,
    },
    Pong {
        nonce: u64,
    },
    Idle {
        on: bool,
    },
    KvmTake {
        route: u32,
        side: EdgeSide,
        y_norm: f32,
        crossing_flags: u8,
    },
    KvmAccept {
        route: u32,
    },
    KvmReturn {
        route: u32,
    },
    KeyEvent {
        es: u32,
        down: bool,
        code: String,
    },
    MouseButton {
        es: u32,
        down: bool,
        button: u8,
    },
    Wheel {
        es: u32,
        dx: f32,
        dy: f32,
    },
    ClipText {
        text: String,
        stamp: Option<PoolStamp>,
    },
    FileOffer {
        transfer_id: u64,
        name: String,
        size: u64,
        sha256: Option<[u8; 32]>,
    },
    FileAccept {
        transfer_id: u64,
        offset: u64,
    },
}

/// Unreliable QUIC datagram payloads (DSCP EF, zero HoL blocking).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Datagram {
    Move {
        route: u32,
        mn: u32,
        es: u32,
        cx: f64,
        cy: f64,
    },
    Gamepad {
        seq: u32,
        state: [u8; 12],
    },
    AudioOpus {
        seq: u32,
        timestamp_ms: u32,
        frame: Vec<u8>,
    },
}

pub fn encode_control(msg: &ControlMsg) -> Result<Vec<u8>, ProtoError> {
    let payload = postcard::to_allocvec(msg)?;
    if payload.len() > MAX_CONTROL_FRAME {
        return Err(ProtoError::FrameTooLarge(payload.len()));
    }
    let mut framed = Vec::with_capacity(4 + payload.len());
    framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    framed.extend_from_slice(&payload);
    Ok(framed)
}

pub fn decode_control(payload: &[u8]) -> Result<ControlMsg, ProtoError> {
    if payload.len() > MAX_CONTROL_FRAME {
        return Err(ProtoError::FrameTooLarge(payload.len()));
    }
    Ok(postcard::from_bytes(payload)?)
}

pub fn encode_datagram(dg: &Datagram) -> Result<Vec<u8>, ProtoError> {
    Ok(postcard::to_allocvec(dg)?)
}

pub fn decode_datagram(bytes: &[u8]) -> Result<Datagram, ProtoError> {
    Ok(postcard::from_bytes(bytes)?)
}
