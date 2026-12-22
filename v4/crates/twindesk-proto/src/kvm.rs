// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Pure deterministic KVM routing FSM & cross-OS key mapping (unified 1:1 and Mesh).

use serde::{Deserialize, Serialize};

use crate::v2::{EdgeSide, OsKind};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeZone {
    pub edge_id: u32,
    pub side: EdgeSide,
    pub peer_id: String,
    /// Normalized range `[start, end]` along the edge (`0.0..=1.0`), encoded in basis points (`0..=10000`).
    pub start_bp: u16,
    pub end_bp: u16,
}

impl EdgeZone {
    pub fn full(edge_id: u32, side: EdgeSide, peer_id: impl Into<String>) -> Self {
        Self {
            edge_id,
            side,
            peer_id: peer_id.into(),
            start_bp: 0,
            end_bp: 10_000,
        }
    }

    pub fn matches(&self, side: EdgeSide, along_norm: f32) -> bool {
        if self.side != side {
            return false;
        }
        let bp = (along_norm.clamp(0.0, 1.0) * 10_000.0).round() as u16;
        bp >= self.start_bp && bp <= self.end_bp
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum KvmPhase {
    #[default]
    Home,
    Driving {
        peer_id: String,
        route: u32,
        entry_side: EdgeSide,
    },
    Driven {
        peer_id: String,
        route: u32,
    },
}

#[derive(Clone, Debug, Default)]
pub struct KvmFsm {
    phase: KvmPhase,
    next_route: u32,
    zones: Vec<EdgeZone>,
}

impl KvmFsm {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_zones(&mut self, zones: Vec<EdgeZone>) {
        self.zones = zones;
    }

    pub fn zones(&self) -> &[EdgeZone] {
        &self.zones
    }

    pub fn phase(&self) -> &KvmPhase {
        &self.phase
    }

    /// Resolve an edge crossing from `Home` into `Driving` using the unified edge table.
    pub fn cross_edge(&mut self, side: EdgeSide, along_norm: f32) -> Option<(String, u32)> {
        if !matches!(self.phase, KvmPhase::Home) {
            return None;
        }
        let zone = self.zones.iter().find(|z| z.matches(side, along_norm))?;
        self.next_route = self.next_route.wrapping_add(1).max(1);
        let route = self.next_route;
        let peer_id = zone.peer_id.clone();
        self.phase = KvmPhase::Driving {
            peer_id: peer_id.clone(),
            route,
            entry_side: side,
        };
        Some((peer_id, route))
    }

    pub fn accept_driven(&mut self, peer_id: String, route: u32) -> bool {
        if !matches!(self.phase, KvmPhase::Home) {
            return false;
        }
        self.phase = KvmPhase::Driven { peer_id, route };
        true
    }

    /// Direct transition from `Home` into `Driving` (used when `kvm_capture` crosses the active edge).
    pub fn enter_driving(&mut self, peer_id: String, entry_side: EdgeSide) -> u32 {
        self.next_route = self.next_route.wrapping_add(1).max(1);
        let route = self.next_route;
        self.phase = KvmPhase::Driving {
            peer_id,
            route,
            entry_side,
        };
        route
    }

    pub fn return_home(&mut self) -> Option<(String, u32)> {
        let prev = std::mem::replace(&mut self.phase, KvmPhase::Home);
        match prev {
            KvmPhase::Home => None,
            KvmPhase::Driving { peer_id, route, .. } | KvmPhase::Driven { peer_id, route } => {
                Some((peer_id, route))
            }
        }
    }

    pub fn on_peer_disconnected(&mut self, peer_id: &str) -> bool {
        let affected = match &self.phase {
            KvmPhase::Home => false,
            KvmPhase::Driving { peer_id: p, .. } | KvmPhase::Driven { peer_id: p, .. } => {
                p == peer_id
            }
        };
        if affected {
            self.phase = KvmPhase::Home;
        }
        affected
    }
}

/// Ctrl <-> Cmd swapping only when crossing between macOS and non-macOS.
pub const fn key_swap_needed(my_os: OsKind, peer_os: OsKind) -> bool {
    matches!(my_os, OsKind::Mac) != matches!(peer_os, OsKind::Mac)
}

pub fn map_key_from_other_platform(code: &str) -> &str {
    match code {
        "ControlLeft" => "MetaLeft",
        "ControlRight" => "MetaRight",
        "MetaLeft" => "ControlLeft",
        "MetaRight" => "ControlRight",
        other => other,
    }
}
