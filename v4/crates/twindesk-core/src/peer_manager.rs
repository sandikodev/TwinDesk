// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Unified `PeerManager` collapsing 6x desktop orchestration (1:1 vs Mesh x 3 OSes) into one engine.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use twindesk_proto::MAX_DEVICES;
use twindesk_proto::kvm::{EdgeZone, KvmFsm, KvmPhase};
use twindesk_proto::mesh::PoolDedupe;
use twindesk_proto::v2::{Capabilities, EdgeSide, OsKind, PoolStamp};

use crate::config::SessionMode;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PeerError {
    #[error("session is busy in exclusive 1:1 mode (held by {holder})")]
    Busy { holder: String },
    #[error("maximum peer capacity reached ({MAX_DEVICES})")]
    CapacityFull,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectedPeer {
    pub device_id: String,
    pub name: String,
    pub os: OsKind,
    pub protocol: u8,
    pub caps: Capabilities,
    pub idle: bool,
}

pub struct PeerManager {
    mode: SessionMode,
    peers: BTreeMap<String, ConnectedPeer>,
    selected_id: Option<String>,
    kvm: KvmFsm,
    clip_pool: PoolDedupe,
    notif_pool: PoolDedupe,
}

impl PeerManager {
    pub fn new(mode: SessionMode, edges: Vec<EdgeZone>) -> Self {
        let mut kvm = KvmFsm::new();
        kvm.set_zones(edges);
        Self {
            mode,
            peers: BTreeMap::new(),
            selected_id: None,
            kvm,
            clip_pool: PoolDedupe::new(),
            notif_pool: PoolDedupe::new(),
        }
    }

    pub fn mode(&self) -> SessionMode {
        self.mode
    }

    pub fn max_peers(&self) -> usize {
        match self.mode {
            SessionMode::Exclusive => 1,
            SessionMode::Mesh => MAX_DEVICES,
        }
    }

    pub fn connect(&mut self, peer: ConnectedPeer) -> Result<(), PeerError> {
        let already = self.peers.contains_key(&peer.device_id);
        if !already && self.peers.len() >= self.max_peers() {
            return match self.mode {
                SessionMode::Exclusive => {
                    let holder = self
                        .peers
                        .keys()
                        .next()
                        .cloned()
                        .unwrap_or_default();
                    Err(PeerError::Busy { holder })
                }
                SessionMode::Mesh => Err(PeerError::CapacityFull),
            };
        }
        let id = peer.device_id.clone();
        self.peers.insert(id.clone(), peer);
        if self.selected_id.is_none() {
            self.selected_id = Some(id);
        }
        Ok(())
    }

    pub fn disconnect(&mut self, device_id: &str) -> bool {
        let removed = self.peers.remove(device_id).is_some();
        if removed {
            self.kvm.on_peer_disconnected(device_id);
            if self.selected_id.as_deref() == Some(device_id) {
                self.selected_id = self.peers.keys().next().cloned();
            }
        }
        removed
    }

    pub fn peers(&self) -> Vec<ConnectedPeer> {
        self.peers.values().cloned().collect()
    }

    pub fn selected_id(&self) -> Option<&str> {
        self.selected_id.as_deref()
    }

    pub fn select(&mut self, device_id: &str) -> bool {
        if self.peers.contains_key(device_id) {
            self.selected_id = Some(device_id.to_string());
            true
        } else {
            false
        }
    }

    pub fn kvm_phase(&self) -> &KvmPhase {
        self.kvm.phase()
    }

    pub fn cross_edge(&mut self, side: EdgeSide, along_norm: f32) -> Option<(String, u32)> {
        let (peer_id, route) = self.kvm.cross_edge(side, along_norm)?;
        if !self.peers.contains_key(&peer_id) {
            self.kvm.return_home();
            return None;
        }
        Some((peer_id, route))
    }

    pub fn enter_driving(&mut self, peer_id: &str, side: EdgeSide) -> Option<u32> {
        if !self.peers.contains_key(peer_id) {
            return None;
        }
        Some(self.kvm.enter_driving(peer_id.to_string(), side))
    }

    pub fn return_home(&mut self) -> Option<(String, u32)> {
        self.kvm.return_home()
    }

    /// Returns peer IDs to fan-out a fresh clipboard message to (excluding `from_peer`).
    pub fn fanout_clipboard(
        &mut self,
        from_peer: Option<&str>,
        stamp: &PoolStamp,
    ) -> Vec<String> {
        if !self.clip_pool.accept(stamp) {
            return Vec::new();
        }
        self.peers
            .keys()
            .filter(|id| Some(id.as_str()) != from_peer)
            .cloned()
            .collect()
    }

    pub fn fanout_notification(
        &mut self,
        from_peer: Option<&str>,
        stamp: &PoolStamp,
    ) -> Vec<String> {
        if !self.notif_pool.accept(stamp) {
            return Vec::new();
        }
        self.peers
            .keys()
            .filter(|id| Some(id.as_str()) != from_peer)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(id: &str, os: OsKind) -> ConnectedPeer {
        ConnectedPeer {
            device_id: id.into(),
            name: format!("Device {id}"),
            os,
            protocol: 2,
            caps: Capabilities {
                quic_v2: true,
                mesh: true,
                ..Default::default()
            },
            idle: false,
        }
    }

    #[test]
    fn exclusive_mode_enforces_single_peer_and_mesh_allows_many() {
        let mut ex = PeerManager::new(
            SessionMode::Exclusive,
            vec![EdgeZone::full(1, EdgeSide::Right, "p1")],
        );
        ex.connect(peer("p1", OsKind::Mac)).unwrap();
        assert_eq!(
            ex.connect(peer("p2", OsKind::Windows)),
            Err(PeerError::Busy {
                holder: "p1".into()
            })
        );
        assert_eq!(ex.cross_edge(EdgeSide::Right, 0.5), Some(("p1".into(), 1)));
        assert!(ex.disconnect("p1"));
        assert_eq!(ex.kvm_phase(), &KvmPhase::Home);

        let mut mesh = PeerManager::new(SessionMode::Mesh, vec![]);
        mesh.connect(peer("p1", OsKind::Mac)).unwrap();
        mesh.connect(peer("p2", OsKind::Android)).unwrap();
        let stamp = PoolStamp {
            origin: "p1".into(),
            seq: 1,
            hops: 0,
        };
        assert_eq!(
            mesh.fanout_clipboard(Some("p1"), &stamp),
            vec!["p2".to_string()]
        );
        assert!(mesh.fanout_clipboard(Some("p1"), &stamp).is_empty());
    }
}
