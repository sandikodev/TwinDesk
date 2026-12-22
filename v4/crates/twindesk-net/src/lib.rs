// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Unified QUIC v2 transport (`quinn` + `rustls` + `ring`), cert pinning, discovery, and event-driven v1 lane.

pub mod adb;
pub mod discovery;
pub mod identity;
pub mod quic;
pub mod transfer;
pub mod v1_lane;
pub mod v1_wss;
pub mod wol;
