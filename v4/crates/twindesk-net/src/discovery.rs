// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Offline-tolerant UDP discovery beacons (port 47801).

use std::net::SocketAddr;

use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Beacon {
    #[serde(default = "default_beacon_type")]
    pub t: String,
    pub v: u8,
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub fp: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub rc: u8,
    #[serde(default)]
    pub quic_v2: bool,
}

fn default_beacon_type() -> String {
    "beacon".into()
}

fn default_port() -> u16 {
    47800
}

pub fn wire_os_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "mac",
        "windows" => "win",
        other => other,
    }
}

impl Beacon {
    /// Builds a v3-compatible host discovery beacon (discovered by Android, iOS, and v3/v4 desktops).
    pub fn host_v1_v2(id: String, name: String, port: u16, fp: String) -> Self {
        Self {
            t: "beacon".into(),
            v: 1,
            id,
            name,
            port,
            fp,
            os: wire_os_name().into(),
            role: "host".into(),
            rc: 1,
            quic_v2: true,
        }
    }

    pub fn is_probe(&self) -> bool {
        self.t == "probe"
    }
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

pub fn decode_beacon(payload: &[u8]) -> Option<Beacon> {
    serde_json::from_slice(payload).ok()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn udp_discovery_beacon_loopback_roundtrip() {
        let rx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = rx.local_addr().unwrap();

        let b = Beacon::host_v1_v2("node-alpha".into(), "workstation".into(), 47800, "a".repeat(64));
        send_beacon(&tx, &b, target).await.unwrap();

        let mut buf = [0u8; 512];
        let (n, _) = rx.recv_from(&mut buf).await.unwrap();
        let decoded: Beacon = serde_json::from_slice(&buf[..n]).unwrap();
        assert_eq!(decoded, b);
    }
}
