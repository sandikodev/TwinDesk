// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Isolated media worker IPC contract & shared-memory ring layout.
//! Architectural invariant: heavy GPU/VA-API/PipeWire/codec code stays strictly inside the
//! sandboxed `twindesk-media` child process (never linked into `twindeskd`), so media crashes
//! cannot kill KVM, file transfers, or expose TLS keys.

pub mod shm;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    H265,
    Av1,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaCommand {
    StartScreenCapture {
        target_fps: u32,
        codec: VideoCodec,
        restore_token: Option<String>,
    },
    StopScreenCapture,
    StartAudioLoopback {
        sample_rate: u32,
        channels: u16,
    },
    StopAudioLoopback,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaEvent {
    Ready { hw_accel: bool },
    FrameEncoded { pts_us: u64, keyframe: bool, ring_len: u32 },
    Fault(String),
}

/// Cache-line-aligned header for a sealed `memfd` / shared-memory SPSC ring buffer.
#[repr(C, align(64))]
#[derive(Clone, Copy, Debug, Default)]
pub struct ShmRingHeader {
    pub magic: u32,
    pub capacity: u32,
    pub write_pos: u64,
    pub read_pos: u64,
}
