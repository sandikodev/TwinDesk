// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Unified QUIC v2 transport (`quinn` + `rustls` + `ring`), pure-Rust v1 TLS/WSS smartphone server,
//! cert pinning, UDP discovery, SHA-256 streaming transfer, ADB SmartSocket, and Wake-on-LAN.

pub mod adb;
pub mod discovery;
pub mod identity;
pub mod quic;
pub mod transfer;
pub mod v1_wss;
pub mod wol;
