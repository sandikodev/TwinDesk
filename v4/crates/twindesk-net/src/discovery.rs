// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Offline-tolerant UDP discovery beacons (port 47801).

use std::net::SocketAddr;

use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Beacon {
    pub v: u8,
    pub id: String,
    pub name: String,
    pub port: u16,
    pub fp: String,
    pub os: String,
    pub quic_v2: bool,
}

/// Returns `true` for expected offline broadcast errno values on Linux/BSD/macOS.
pub fn is_offline_broadcast_err(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc_like::ENETUNREACH) | Some(libc_like::EHOSTUNREACH) | Some(libc_like::ENETDOWN)
    )
}

#[cfg(target_os = "linux")]
mod libc_like {
    pub const ENETDOWN: i32 = 100;
    pub const ENETUNREACH: i32 = 101;
    pub const EHOSTUNREACH: i32 = 113;
}

#[cfg(not(target_os = "linux"))]
mod libc_like {
    pub const ENETDOWN: i32 = 50;
    pub const ENETUNREACH: i32 = 51;
    pub const EHOSTUNREACH: i32 = 65;
}

pub async fn send_beacon(sock: &UdpSocket, beacon: &Beacon, target: SocketAddr) -> std::io::Result<()> {
    let payload = serde_json::to_vec(beacon)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    match sock.send_to(&payload, target).await {
        Ok(_) => Ok(()),
        Err(e) if target.ip().to_string() == "255.255.255.255" && is_offline_broadcast_err(&e) => {
            Ok(())
        }
        Err(e) => Err(e),
    }
}
