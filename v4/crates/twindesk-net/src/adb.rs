// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Pure-Rust ADB SmartSocket host-protocol client (`127.0.0.1:5037`, zero `adb` CLI shell-out).
//! Speaks length-prefixed 4-hex-digit ADB wire framing directly over loopback TCP for USB phone
//! detection (`host:devices-l`) and reverse port forwarding (`reverse:forward:tcp:47800;tcp:47800`).

use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub const DEFAULT_ADB_ADDR: &str = "127.0.0.1:5037";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdbDevice {
    pub serial: String,
    pub state: String,
    pub model: String,
}

async fn send_adb_cmd(stream: &mut TcpStream, cmd: &str) -> Result<(), String> {
    let framed = format!("{:04x}{cmd}", cmd.len());
    stream
        .write_all(framed.as_bytes())
        .await
        .map_err(|e| format!("adb write failed: {e}"))?;
    stream
        .flush()
        .await
        .map_err(|e| format!("adb flush failed: {e}"))?;

    let mut status = [0u8; 4];
    stream
        .read_exact(&mut status)
        .await
        .map_err(|e| format!("adb status read failed: {e}"))?;
    match &status {
        b"OKAY" => Ok(()),
        b"FAIL" => {
            let mut len_hex = [0u8; 4];
            stream
                .read_exact(&mut len_hex)
                .await
                .map_err(|e| format!("adb fail len read failed: {e}"))?;
            let len = usize::from_str_radix(std::str::from_utf8(&len_hex).unwrap_or("0"), 16)
                .unwrap_or(0)
                .min(4096);
            let mut msg = vec![0u8; len];
            let _ = stream.read_exact(&mut msg).await;
            Err(format!("adb FAIL: {}", String::from_utf8_lossy(&msg)))
        }
        other => Err(format!(
            "unexpected adb status: {}",
            String::from_utf8_lossy(other)
        )),
    }
}

async fn read_adb_string(stream: &mut TcpStream) -> Result<String, String> {
    let mut len_hex = [0u8; 4];
    stream
        .read_exact(&mut len_hex)
        .await
        .map_err(|e| format!("adb len read failed: {e}"))?;
    let len = usize::from_str_radix(
        std::str::from_utf8(&len_hex).map_err(|_| "non-utf8 adb length")?,
        16,
    )
    .map_err(|_| "invalid hex adb length")?;
    if len > 256 * 1024 {
        return Err("adb payload exceeds limit".into());
    }
    let mut buf = vec![0u8; len];
    stream
        .read_exact(&mut buf)
        .await
        .map_err(|e| format!("adb payload read failed: {e}"))?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

pub fn parse_devices_l(output: &str) -> Vec<AdbDevice> {
    let mut out = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(serial) = parts.next() else { continue };
        let Some(state) = parts.next() else { continue };
        let mut model = String::new();
        for tok in parts {
            if let Some(m) = tok.strip_prefix("model:") {
                model = m.replace('_', " ");
            }
        }
        out.push(AdbDevice {
            serial: serial.to_string(),
            state: state.to_string(),
            model,
        });
    }
    out
}

/// Lists attached USB/wireless ADB devices from the local ADB daemon (`127.0.0.1:5037`).
pub async fn list_devices(addr: SocketAddr) -> Result<Vec<AdbDevice>, String> {
    let mut stream = tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(addr))
        .await
        .map_err(|_| "adb daemon connect timed out".to_string())?
        .map_err(|e| format!("adb daemon not running on {addr}: {e}"))?;
    send_adb_cmd(&mut stream, "host:devices-l").await?;
    let body = read_adb_string(&mut stream).await?;
    Ok(parse_devices_l(&body))
}

/// Configures USB reverse tunnel `tcp:<port>` on the Android device to `tcp:<port>` on this host.
pub async fn setup_reverse(
    addr: SocketAddr,
    serial: &str,
    remote_port: u16,
    local_port: u16,
) -> Result<(), String> {
    let mut stream = tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(addr))
        .await
        .map_err(|_| "adb daemon connect timed out".to_string())?
        .map_err(|e| format!("adb daemon not running on {addr}: {e}"))?;
    send_adb_cmd(&mut stream, &format!("host:transport:{serial}")).await?;
    send_adb_cmd(
        &mut stream,
        &format!("reverse:forward:tcp:{remote_port};tcp:{local_port}"),
    )
    .await?;
    // Second OKAY confirms adbd on the phone accepted the reverse socket.
    let mut status = [0u8; 4];
    stream
        .read_exact(&mut status)
        .await
        .map_err(|e| format!("adb reverse confirm read failed: {e}"))?;
    if &status == b"OKAY" {
        Ok(())
    } else {
        Err(format!(
            "adb reverse rejected by device: {}",
            String::from_utf8_lossy(&status)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn adb_protocol_devices_and_reverse_mock_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // Connection 1: host:devices-l
            let (mut s1, _) = listener.accept().await.unwrap();
            let mut hdr = [0u8; 4];
            s1.read_exact(&mut hdr).await.unwrap();
            let n = usize::from_str_radix(std::str::from_utf8(&hdr).unwrap(), 16).unwrap();
            let mut cmd = vec![0u8; n];
            s1.read_exact(&mut cmd).await.unwrap();
            assert_eq!(cmd, b"host:devices-l");
            let payload = "R5CR123456 device usb:1-2 product:p55 model:itel_P55 device:p55\n";
            s1.write_all(format!("OKAY{:04x}{payload}", payload.len()).as_bytes())
                .await
                .unwrap();

            // Connection 2: host:transport + reverse:forward
            let (mut s2, _) = listener.accept().await.unwrap();
            for expected in [
                "host:transport:R5CR123456",
                "reverse:forward:tcp:47800;tcp:47800",
            ] {
                s2.read_exact(&mut hdr).await.unwrap();
                let n = usize::from_str_radix(std::str::from_utf8(&hdr).unwrap(), 16).unwrap();
                let mut cmd = vec![0u8; n];
                s2.read_exact(&mut cmd).await.unwrap();
                assert_eq!(std::str::from_utf8(&cmd).unwrap(), expected);
                s2.write_all(b"OKAY").await.unwrap();
            }
            s2.write_all(b"OKAY").await.unwrap();
        });

        let devs = list_devices(addr).await.unwrap();
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].serial, "R5CR123456");
        assert_eq!(devs[0].state, "device");
        assert_eq!(devs[0].model, "itel P55");

        setup_reverse(addr, "R5CR123456", 47800, 47800)
            .await
            .unwrap();
        server.await.unwrap();
    }
}
