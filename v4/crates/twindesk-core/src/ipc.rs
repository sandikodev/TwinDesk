// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Binary length-prefixed `postcard` local IPC between `twindeskd` and `twindesk-cli` / `twindesk-ui`.
//! Replaces localhost HTTP/JSON control endpoints to eliminate CSRF, DNS rebinding, and browser-extension threats.

use serde::{Deserialize, Serialize};
use thiserror::Error;
use twindesk_proto::kvm::KvmPhase;

use crate::config::SessionMode;
use crate::peer_manager::ConnectedPeer;

pub const MAX_IPC_FRAME: usize = 1024 * 1024;

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("IPC frame exceeds limit ({0} bytes)")]
    FrameTooLarge(usize),
    #[error("postcard codec error: {0}")]
    Codec(#[from] postcard::Error),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcRequest {
    Ping,
    GetStatus,
    ListPeers,
    SelectPeer { device_id: String },
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub version: String,
    pub device_id: String,
    pub device_name: String,
    pub fingerprint: String,
    pub listen_addr: String,
    pub mode: SessionMode,
    pub kvm_phase: KvmPhase,
    pub peer_count: usize,
    pub stack_summary: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcResponse {
    Pong,
    Status(DaemonStatus),
    Peers(Vec<ConnectedPeer>),
    Ok,
    Error(String),
}

pub fn encode_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>, IpcError> {
    let body = postcard::to_allocvec(msg)?;
    if body.len() > MAX_IPC_FRAME {
        return Err(IpcError::FrameTooLarge(body.len()));
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

pub fn decode_frame<T: for<'de> Deserialize<'de>>(payload: &[u8]) -> Result<T, IpcError> {
    if payload.len() > MAX_IPC_FRAME {
        return Err(IpcError::FrameTooLarge(payload.len()));
    }
    Ok(postcard::from_bytes(payload)?)
}
