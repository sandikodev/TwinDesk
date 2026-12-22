// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Binary length-prefixed `postcard` local IPC between `twindeskd` and `twindesk` / `twindesk-ui`.
//! Uses `0600` Unix domain sockets with `SO_PEERCRED` UID enforcement + real-time push `Subscribe`.

use serde::{Deserialize, Serialize};
use thiserror::Error;
pub use twindesk_proto::kvm::KvmPhase;

use crate::config::SessionMode;
use crate::peer_manager::ConnectedPeer;

/// Matches `MAX_WS_PAYLOAD` (16 MiB) so large `media.view` / `phone.apps` PhoneHub payloads never fail IPC.
pub const MAX_IPC_FRAME: usize = 16 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("IPC frame exceeds limit ({0} bytes)")]
    FrameTooLarge(usize),
    #[error("postcard codec error: {0}")]
    Codec(#[from] postcard::Error),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayRect {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvdevInfo {
    pub path: String,
    pub name: String,
    pub has_keyboard: bool,
    pub has_pointer: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredPeer {
    pub device_id: String,
    pub name: String,
    pub addr: String,
    pub fp: String,
    pub os: String,
    pub quic_v2: bool,
    pub age_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPairInfo {
    pub id: String,
    pub name: String,
    pub os: String,
    pub code: String,
    pub is_qr: bool,
    pub client_confirmed: bool,
    pub host_allowed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedPeerInfo {
    pub id: String,
    pub name: String,
    pub os: String,
    pub last_addr: String,
    pub last_seen_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneInfo {
    pub id: String,
    pub name: String,
    pub os: String,
    pub model: String,
    pub maker: String,
    pub battery: Option<u8>,
    pub charging: bool,
    pub connected: bool,
    pub colors: Vec<String>,
    pub wallpaper: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubEvent {
    pub seq: u64,
    pub json: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifItem {
    pub id: String,
    pub app: String,
    pub app_name: String,
    pub title: String,
    pub body: String,
    pub at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdbDeviceInfo {
    pub serial: String,
    pub state: String,
    pub model: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonSnapshot {
    pub status: DaemonStatus,
    pub peers: Vec<ConnectedPeer>,
    pub discovered: Vec<DiscoveredPeer>,
    pub displays: Vec<DisplayRect>,
    pub paired: Vec<PairedPeerInfo>,
    pub pending_pair: Option<PendingPairInfo>,
    pub notifs: Vec<NotifItem>,
    pub ui_prefs_json: String,
    pub autostart: bool,
    pub hub_tail_seq: u64,
}

/// Real-time push frame emitted over a long-lived `IpcRequest::Subscribe` Unix socket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DaemonPushEvent {
    StateChanged,
    HubEvent(HubEvent),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcRequest {
    Ping,
    GetStatus,
    GetSnapshot,
    Subscribe,
    ListPeers,
    ListDiscovered,
    ListDisplays,
    ListEvdev,
    GetQrPair,
    GetPendingPair,
    RespondPair {
        allow: bool,
    },
    ListPaired,
    ForgetPaired {
        id: String,
    },
    DisconnectPeer {
        id: String,
    },
    InvitePeer {
        device_id: String,
    },
    PhoneSendJson {
        json: String,
    },
    PollHubEvents {
        after_seq: u64,
    },
    ListNotifs,
    PickFiles {
        title: String,
        multiple: bool,
    },
    PickFolder {
        title: String,
    },
    SetUiPrefs {
        json: String,
    },
    SelectPeer {
        device_id: String,
    },
    DialPeer {
        addr: String,
        fingerprint: String,
    },
    SendFile {
        peer_id: String,
        path: String,
    },
    SendClipboard {
        peer_id: String,
        text: String,
    },
    KvmMove {
        peer_id: String,
        dx: i32,
        dy: i32,
    },
    KvmKey {
        peer_id: String,
        code: String,
        down: bool,
    },
    SetKvmConfig {
        enabled: bool,
        edge: String,
        resistance_px: i32,
        cursor_locked: bool,
    },
    ReadClipboard,
    ClearClipHistory,
    ListAdbDevices,
    AdbReverse {
        serial: String,
        port: u16,
    },
    WakeLan {
        mac: String,
    },
    GetAutostart,
    SetAutostart {
        enabled: bool,
    },
    Notify {
        summary: String,
        body: String,
    },
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub version: String,
    pub device_id: String,
    pub device_name: String,
    pub fingerprint: String,
    pub listen_addr: String,
    pub v1_wss_addr: String,
    pub lan_addrs: Vec<String>,
    pub discovery_ok: bool,
    pub discovery_error: String,
    pub mode: SessionMode,
    pub kvm_phase: KvmPhase,
    pub kvm_capture_enabled: bool,
    pub peer_count: usize,
    pub phone: Option<PhoneInfo>,
    pub hub_state_json: Option<String>,
    pub call_state_json: Option<String>,
    pub phone_apps_json: Option<String>,
    pub last_clip_preview: Option<String>,
    pub clip_history: Vec<String>,
    pub received_files: u64,
    pub rx_kvm_moves: u64,
    pub rx_kvm_keys: u64,
    pub stack_summary: String,
    pub capabilities_json: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)]
pub enum IpcResponse {
    Pong,
    Status(DaemonStatus),
    Snapshot(DaemonSnapshot),
    Peers(Vec<ConnectedPeer>),
    Discovered(Vec<DiscoveredPeer>),
    Displays(Vec<DisplayRect>),
    EvdevDevices {
        devices: Vec<EvdevInfo>,
        denied: usize,
    },
    QrPair {
        url: String,
        until_ms: u64,
        addresses: Vec<String>,
        port: u16,
    },
    PendingPair(Option<PendingPairInfo>),
    PairedList(Vec<PairedPeerInfo>),
    Notifs(Vec<NotifItem>),
    HubEvents(Vec<HubEvent>),
    PeerConnected {
        device_id: String,
        name: String,
    },
    FileSent {
        bytes: u64,
        sha256_hex: String,
        elapsed_ms: u64,
    },
    ClipboardText(Option<String>),
    AdbDevices(Vec<AdbDeviceInfo>),
    Autostart(bool),
    PickedPaths(Vec<String>),
    Notified {
        id: u32,
    },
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
