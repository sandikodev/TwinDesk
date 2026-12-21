# TwinDesk v4 (Rust-First Core)

Clean-slate, zero-GC Rust workspace for TwinDesk v4 — wire-compatible with TwinDesk v3.x (`tdfast` v1 golden vectors + SAS pairing) while replacing Electron, Node `fx2`, Windows `.NET 4.x`, and 25+ Linux CLI shell-outs with native OS protocols.

## Workspace Layout

- `crates/twindesk-proto` — Pure protocol schemas (`v2` binary `postcard` + `v1-compat` zero-alloc `ring` in-place AEAD `tdfast` with `TYPE.PAD = 5` & `ZeroizeOnDrop`), SAS pairing math, unified KVM FSM, and Mesh pool dedupe.
- `crates/twindesk-net` — Unified QUIC v2 transport (`quinn` + `rustls` + `ring`, ALPN `twindesk/2` on UDP `47800`), `rcgen` X.509 identity with SHA-256 cert pinning, offline-tolerant UDP discovery, and single event-driven `V1LaneMux`.
- `crates/twindesk-core` — Unified `PeerManager` (1:1 `Exclusive` = `max_peers: 1`, `Mesh` = up to `10`), strict XDG Base Directory paths (`0700`/`0600`), atomic config, and binary IPC protocol.
- `crates/twindesk-os` — 7 narrow OS adapter traits, Linux stack/compositor detection (Wayland `wl_output`/`zwlr_data_control_v1`, X11 RandR/`XTest`, pure-Rust `/dev/uinput` & `/dev/input/event*` evdev probe, XDG `ScreenCast` portal D-Bus client), `PR_SET_DUMPABLE=0` hardening, and `SO_PEERCRED` socket UID enforcement.
- `crates/twindesk-media` — Isolated media IPC contract & shared-memory ring layout (GPU/PipeWire/codec code stays strictly inside the `twindesk-media` worker process).
- `bins/twindeskd` — Zero-GC headless core daemon (QUIC v2 transport, KVM/clipboard/file engine, `MediaSupervisor`).
- `bins/twindesk-cli` (`twindesk`) — Binary IPC CLI client over `$XDG_RUNTIME_DIR/twindesk/control.sock`.
- `bins/twindesk-ui` — On-demand native Wayland `xdg_shell` + `wl_shm` dashboard (embedded 5×7 bitmap text, interactive pointer/keyboard buttons) + `--tray` native Freedesktop `StatusNotifierItem` over `zbus` (zero Electron/WebKitGTK, 0 MiB RSS when closed).
- `bins/twindesk-sysd` — Tiny Polkit-gated D-Bus helper (`org.twindesk.System1`) for `/dev/uinput` FD-passing without `/bin/sh`.
- `bins/twindesk-media` — Sandboxed fault-isolated media worker (`PR_SET_DUMPABLE=0` + `PR_SET_NO_NEW_PRIVS=1`, zero TLS/QUIC keys).

See [`BENCHMARK.md`](./BENCHMARK.md) for measured v3-vs-v4 benchmarks and [`RFC-UPSTREAM.md`](./RFC-UPSTREAM.md) for the incremental upstream adoption proposal.

## Quick Start

```bash
cargo test --workspace --locked
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release --locked --bins

# Run daemon in an isolated temp root (add --inject-input for live /dev/uinput KVM)
cargo run -p twindeskd -- --root /tmp/td4 --bind 127.0.0.1:0
# In another shell:
cargo run -p twindesk-cli -- --root /tmp/td4 status
cargo run -p twindesk-cli -- --root /tmp/td4 discover
cargo run -p twindesk-cli -- --root /tmp/td4 displays
cargo run -p twindesk-cli -- --root /tmp/td4 evdev
cargo run -p twindesk-cli -- --root /tmp/td4 media-start 60
cargo run -p twindesk-ui -- --root /tmp/td4 --once
cargo run -p twindesk-ui -- --root /tmp/td4 --tray --once
cargo run -p twindesk-cli -- --root /tmp/td4 shutdown
```
