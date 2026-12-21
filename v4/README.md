# TwinDesk v4 (Rust-First Core)

Clean-slate, zero-GC Rust workspace for TwinDesk v4 — wire-compatible with TwinDesk v3.x (`tdfast` v1 golden vectors + SAS pairing) while replacing Electron, Node `fx2`, Windows `.NET 4.x`, and 25+ Linux CLI shell-outs with native OS protocols.

## Workspace Layout

- `crates/twindesk-proto` — Pure protocol schemas (`v2` binary `postcard` + `v1-compat` zero-alloc `ring` in-place AEAD `tdfast` with `TYPE.PAD = 5` & `ZeroizeOnDrop`), SAS pairing math, unified KVM FSM, and Mesh pool dedupe.
- `crates/twindesk-net` — Unified QUIC v2 transport (`quinn` + `rustls` + `ring`, ALPN `twindesk/2` on UDP `47800`), `rcgen` X.509 identity with SHA-256 cert pinning, offline-tolerant UDP discovery, and single event-driven `V1LaneMux`.
- `crates/twindesk-core` — Unified `PeerManager` (1:1 `Exclusive` = `max_peers: 1`, `Mesh` = up to `10`), strict XDG Base Directory paths (`0700`/`0600`), atomic config, and binary IPC protocol.
- `crates/twindesk-os` — 7 narrow OS adapter traits, Linux stack/compositor detection (tiered Wayland portal/X11/sysd-uinput), `PR_SET_DUMPABLE=0` hardening, and `SO_PEERCRED` socket UID enforcement.
- `crates/twindesk-media` — Isolated media IPC contract & shared-memory ring layout (never linked into `twindeskd`).
- `bins/twindeskd` — Zero-GC headless core daemon.
- `bins/twindesk-cli` (`twindesk`) — Binary IPC CLI client over `$XDG_RUNTIME_DIR/twindesk/control.sock`.

## Quick Start

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# Run daemon in an isolated temp root
cargo run -p twindeskd -- --root /tmp/td4 --bind 127.0.0.1:0
# In another shell:
cargo run -p twindesk-cli -- --root /tmp/td4 status
cargo run -p twindesk-cli -- --root /tmp/td4 shutdown
```
