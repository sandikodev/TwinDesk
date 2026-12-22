// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Pure-Rust Wake-on-LAN (102-byte magic packet over UDP port 9, zero `wakeonlan`/`etherwake`).

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};

/// Parses a standard MAC address (`AA:BB:CC:DD:EE:FF` or `AA-BB-CC-DD-EE-FF`).
pub fn parse_mac(input: &str) -> Result<[u8; 6], String> {
    let trimmed = input.trim();
    let sep = if trimmed.contains(':') { ':' } else { '-' };
    let parts: Vec<&str> = trimmed.split(sep).collect();
    if parts.len() != 6 {
        return Err(format!("invalid MAC address: {input}"));
    }
    let mut mac = [0u8; 6];
    for (i, part) in parts.iter().enumerate() {
        if part.len() != 2 {
            return Err(format!("invalid MAC octet: {part}"));
        }
        mac[i] = u8::from_str_radix(part, 16)
            .map_err(|_| format!("invalid hex MAC octet: {part}"))?;
    }
    Ok(mac)
}

/// Constructs the IEEE 802.3 Wake-on-LAN 102-byte magic packet (`6x 0xFF` + `16x MAC`).
pub fn build_magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut pkt = [0u8; 102];
    pkt[..6].fill(0xFF);
    for i in 0..16 {
        let off = 6 + i * 6;
        pkt[off..off + 6].copy_from_slice(&mac);
    }
    pkt
}

/// Broadcasts a Wake-on-LAN magic packet over UDP port 9 across all directed LAN subnet broadcasts.
pub fn send_magic_packet(mac_str: &str, subnet_broadcasts: &[Ipv4Addr]) -> Result<(), String> {
    let mac = parse_mac(mac_str)?;
    let pkt = build_magic_packet(mac);
    let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("WoL UDP bind failed: {e}"))?;
    sock.set_broadcast(true)
        .map_err(|e| format!("WoL set_broadcast failed: {e}"))?;
    for &bcast in subnet_broadcasts {
        let _ = sock.send_to(&pkt, SocketAddr::from((bcast, 9)));
    }
    sock.send_to(&pkt, SocketAddr::from(([255, 255, 255, 255], 9)))
        .map_err(|e| format!("WoL send failed: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wol_mac_parser_and_102b_magic_packet() {
        let mac = parse_mac("AA:BB:CC:11:22:33").unwrap();
        assert_eq!(mac, [0xAA, 0xBB, 0xCC, 0x11, 0x22, 0x33]);
        assert_eq!(parse_mac("aa-bb-cc-11-22-33").unwrap(), mac);
        assert!(parse_mac("not-a-mac").is_err());

        let pkt = build_magic_packet(mac);
        assert_eq!(pkt.len(), 102);
        assert_eq!(&pkt[..6], &[0xFF; 6]);
        for i in 0..16 {
            assert_eq!(&pkt[6 + i * 6..12 + i * 6], &mac);
        }
    }
}
