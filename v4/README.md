# TwinDesk v4 (Rust-First Core)

Clean-slate, zero-GC Rust workspace for TwinDesk v4 — wire-compatible with TwinDesk v3.x (`tdfast` v1 golden vectors + SAS pairing) while replacing Electron, Node `fx2`, Windows `.NET 4.x`, and 25+ Linux CLI shell-outs with native OS protocols.

## Workspace Layout

- `crates/twindesk-proto` — Pure protocol schemas (`v2` binary `postcard` + `v1-compat` zero-alloc `ring` in-place AEAD `tdfast` with `TYPE.PAD = 5` & `ZeroizeOnDrop`), SAS pairing math, unified KVM FSM, and Mesh pool dedupe.
- `crates/twindesk-net` — Unified QUIC v2 transport (`quinn` + `rustls` + `ring`, ALPN `twindesk/2` on UDP `47800`), pure-Rust TLS+RFC 6455 WSS v1 server for real Android/iOS smartphones, pure-Rust ADB SmartSocket client (`127.0.0.1:5037`), 102B Wake-on-LAN, `rcgen` X.509 identity with SHA-256 cert pinning, offline-tolerant UDP discovery, and single event-driven `V1LaneMux`.
- `crates/twindesk-core` — Unified `PeerManager` (1:1 `Exclusive` = `max_peers: 1`, `Mesh` = up to `10`), persistent `0600` `paired.json` store, text+PNG SHA-256 dedupe `ClipboardEngine`, strict XDG Base Directory paths (`0700`/`0600`), atomic config, and binary IPC protocol.
- `crates/twindesk-os` — 7 narrow OS adapter traits, Linux stack/compositor detection (Wayland `wl_output`/`zwlr_data_control_v1` text+PNG clipboard, X11 RandR/`XTest`, pure-Rust `/dev/uinput` & RAII `EVIOCGRAB` `/dev/input/event*`, XDG `ScreenCast` portal `persist_mode=2`, XDG autostart), `PR_SET_DUMPABLE=0` hardening, and `SO_PEERCRED` socket UID enforcement.
- `crates/twindesk-media` — Isolated media IPC contract & zero-copy `memfd_create` + `mmap` SPSC `ShmRing` (GPU/PipeWire/codec code stays strictly inside the `twindesk-media` worker process).
- `bins/twindeskd` — Zero-GC headless core daemon (QUIC v2 + v1 TLS/WSS smartphone server, live `evdev` KVM capture with emergency `Ctrl+Alt+Meta+Esc` ungrab, 2-way text+PNG clipboard, PhoneHub, bidirectional SHA-256 file transfers, `MediaSupervisor`).
- `bins/twindesk-cli` (`twindesk`) — Binary IPC CLI client over `$XDG_RUNTIME_DIR/twindesk/control.sock`.
- `bins/twindesk-ui` — Native GTK3 + WebKitGTK 4.1 desktop window (`1.8 MiB`, dynamically loaded via `dlopen`) hosting the 100% original TwinDesk UI directly over `twindeskd` `0600` IPC + `--tray` native Freedesktop `StatusNotifierItem` over `zbus` (zero Electron, zero Node.js, zero Chromium; 0 MiB RSS when closed).
- `bins/twindesk-bridge` — Strangler-Fig dev/compatibility bridge serving the original TwinDesk v3 HTML/CSS/JS frontend read-only over `twindeskd` `0600` IPC with a live `[RUST]` / `[GAP]` parity tracker.
- `bins/twindesk-sysd` — Tiny Polkit-gated D-Bus helper (`org.twindesk.System1`) for `/dev/uinput` FD-passing without `/bin/sh`.
- `bins/twindesk-media` — Sandboxed fault-isolated media worker (`PR_SET_DUMPABLE=0` + `PR_SET_NO_NEW_PRIVS=1`, zero TLS/QUIC keys).

See [`BENCHMARK.md`](./BENCHMARK.md) for measured v3-vs-v4 benchmarks and [`RFC-UPSTREAM.md`](./RFC-UPSTREAM.md) for the incremental upstream adoption proposal.

## Quick Start (`just` or `./dev.sh`)

```bash
# Works with `just <cmd>` (if installed) OR `./dev.sh <cmd>` (zero extra tools)
./dev.sh test        # cargo test --workspace --locked
./dev.sh lint        # cargo clippy --workspace --all-targets -- -D warnings
./dev.sh parity      # live v3 preload-app.js vs v4 IPC coverage score
./dev.sh smoke       # 2-node QUIC v2 + 8 MiB file + KVM + 4-tab QR UI + tray + bridge + media SIGKILL
./dev.sh verify-all  # Bun E2E smartphone sim (QR + PNG clip + 2-way file) + 49-tab Chrome CDP audit
./dev.sh dev         # native GTK3 + WebKitGTK TwinDesk window (100% original UI, 0 Electron/browser) + tray + twindeskd on 0.0.0.0:47800
./dev.sh dev-pair    # 2 local QUIC v2 peers auto-dialed + native UI
./dev.sh dev-bridge  # original TwinDesk v3 UI on http://127.0.0.1:47880/linux/app.html over Rust twindeskd
```
