// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Single event-driven async UDP reactor servicing ALL `v1-compat` `tdfast` peers.
//! Eliminates the 1 kHz busy-polling thread-per-lane architecture of legacy `native/tdfast`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use tokio::net::UdpSocket;
use tokio::sync::RwLock;
use twindesk_proto::lane::{LaneKeys, MAX_PACKET, ReplayWindow};

pub struct V1PeerLane {
    pub peer_addr: SocketAddr,
    pub keys: LaneKeys,
    pub replay: ReplayWindow,
    pub tx_seq: u64,
}

impl V1PeerLane {
    pub fn new(peer_addr: SocketAddr, keys: LaneKeys) -> Self {
        Self {
            peer_addr,
            keys,
            replay: ReplayWindow::new(),
            tx_seq: 0,
        }
    }

    pub fn next_seq(&mut self) -> u64 {
        self.tx_seq += 1;
        self.tx_seq
    }
}

/// Multiplexes any number of v1 peers on a single non-blocking UDP socket (0 polling wakeups when idle).
pub struct V1LaneMux {
    sock: Arc<UdpSocket>,
    peers: Arc<RwLock<HashMap<SocketAddr, V1PeerLane>>>,
}

impl V1LaneMux {
    pub async fn bind(addr: SocketAddr) -> std::io::Result<Self> {
        let sock = UdpSocket::bind(addr).await?;
        Ok(Self {
            sock: Arc::new(sock),
            peers: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.sock.local_addr()
    }

    pub async fn register(&self, lane: V1PeerLane) {
        self.peers.write().await.insert(lane.peer_addr, lane);
    }

    pub async fn unregister(&self, addr: &SocketAddr) {
        self.peers.write().await.remove(addr);
    }

    /// Zero-alloc in-place AEAD seal into stack buffer + single UDP send.
    pub async fn send_packet(&self, to: SocketAddr, typ: u8, body: &[u8]) -> std::io::Result<usize> {
        let mut wire = [0u8; MAX_PACKET];
        let n = {
            let mut guard = self.peers.write().await;
            let Some(peer) = guard.get_mut(&to) else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "unregistered v1 peer",
                ));
            };
            let seq = peer.next_seq();
            peer.keys
                .seal_into(typ, seq, body, &mut wire)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))?
        };
        self.sock.send_to(&wire[..n], to).await
    }

    /// Receives and authenticates one packet with replay check (event-driven, blocks in epoll/kqueue/IOCP).
    pub async fn recv_packet(&self) -> std::io::Result<Option<(SocketAddr, u8, u64, Vec<u8>)>> {
        let mut buf = [0u8; MAX_PACKET];
        let (n, src) = self.sock.recv_from(&mut buf).await?;
        let mut guard = self.peers.write().await;
        let Some(peer) = guard.get_mut(&src) else {
            return Ok(None);
        };
        let Ok((typ, seq, plain)) = peer.keys.open_in_place(&mut buf[..n]) else {
            return Ok(None);
        };
        if !peer.replay.ok(seq) {
            return Ok(None);
        }
        peer.replay.mark(seq);
        Ok(Some((src, typ, seq, plain.to_vec())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use twindesk_proto::lane::{PAD, PadPacket, Role, decode_pad, encode_pad};

    #[tokio::test]
    async fn single_mux_handles_pad_and_rejects_replay() {
        let key = [0x99u8; 32];
        let host = V1LaneMux::bind("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let guest = V1LaneMux::bind("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let host_addr = host.local_addr().unwrap();
        let guest_addr = guest.local_addr().unwrap();

        host.register(V1PeerLane::new(
            guest_addr,
            LaneKeys::derive(&key, Role::Host),
        ))
        .await;
        guest
            .register(V1PeerLane::new(
                host_addr,
                LaneKeys::derive(&key, Role::Guest),
            ))
            .await;

        let pad = PadPacket {
            seq: 11,
            bytes: [5; 12],
        };
        host.send_packet(guest_addr, PAD, &encode_pad(&pad))
            .await
            .unwrap();
        let (src, typ, seq, body) = guest.recv_packet().await.unwrap().unwrap();
        assert_eq!((src, typ, seq), (host_addr, PAD, 1));
        assert_eq!(decode_pad(&body), Some(pad));

        // Simulate a v3/replay attacker resending exact seq=1 packet bytes from host_addr.
        let mut replay_wire = [0u8; MAX_PACKET];
        let host_keys = LaneKeys::derive(&key, Role::Host);
        let n = host_keys
            .seal_into(PAD, 1, &encode_pad(&pad), &mut replay_wire)
            .unwrap();
        host.sock.send_to(&replay_wire[..n], guest_addr).await.unwrap();
        assert!(guest.recv_packet().await.unwrap().is_none());
    }
}
