// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Pure protocol schemas, zero-alloc AEAD framing, SAS pairing math, KVM FSM, and Mesh pool.

pub mod kvm;
pub mod lane;
pub mod mesh;
pub mod ring;
pub mod sas;
pub mod v2;

pub const PROTOCOL_V1: u8 = 1;
pub const PROTOCOL_V2: u8 = 2;
pub const PORT: u16 = 47800;
pub const DISCOVERY_PORT: u16 = 47801;
pub const ALPN_V2: &[u8] = b"twindesk/2";
pub const SAS_LABEL: &str = "macshare-sas-v1";
pub const MAX_DEVICES: usize = 10;
pub const POOL_SEEN_LIMIT: usize = 200;
pub const POOL_MAX_HOPS: u8 = 9;
pub const PHONE_GRACE_MS: u64 = 30_000;
pub const PING_MS: u64 = 1_000;
pub const TIMEOUT_MS: u64 = 8_000;
pub const IDLE_PING_MS: u64 = 5_000;
pub const IDLE_TIMEOUT_MS: u64 = 15_000;
