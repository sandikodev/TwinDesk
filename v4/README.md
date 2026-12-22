# TwinDesk v4 (Rust-First Core)

Clean-slate, zero-GC Rust workspace for TwinDesk v4 — wire-compatible with TwinDesk v3.x (`tdfast` v1 golden vectors + TLS/WSS smartphone host + SAS pairing) while replacing Electron, Node `fx2`, Windows `.NET 4.x`, and 25+ Linux CLI shell-outs with native OS protocols.

## Workspace Layout (4 Crates + 4 Binaries)

- `crates/twindesk-proto` — Pure protocol schemas (`v2` binary `postcard` + `v1-compat` zero-alloc `ring` in-place AEAD `tdfast` with `TYPE.PAD = 5` & `ZeroizeOnDrop`), SAS pairing math, unified KVM FSM, sub-pixel `AtomicMoveCoalescer`, and Mesh pool dedupe.
- `crates/twindesk-net` — Unified QUIC v2 transport (`quinn` + `rustls` + `ring`, ALPN `twindesk/2` on UDP `47800`), pure-Rust TLS+RFC 6455 WSS v1 server with backpressure-safe plaintext draining for real Android/iOS smartphones, pure-Rust ADB SmartSocket client (`127.0.0.1:5037`), 102B Wake-on-LAN, `rcgen` X.509 identity with SHA-256 cert pinning, and offline-tolerant UDP discovery.
- `crates/twindesk-core` — Unified `PeerManager` (1:1 `Exclusive` = `max_peers: 1`, `Mesh` = up to `10`), persistent `0600` `paired.json` store, text+PNG SHA-256 dedupe `ClipboardEngine`, strict XDG Base Directory paths (`0700`/`0600`), atomic config, and push-capable binary IPC (`GetSnapshot` + `Subscribe`).
- `crates/twindesk-os` — Narrow OS adapter trait (`InputBackend`), Linux stack/compositor detection (Wayland `wl_output`/`zwlr_data_control_v1` 2-way text+PNG clipboard, X11 RandR, pure-Rust `/dev/uinput` + `twindesk-sysd` Polkit FD-passing client & RAII `EVIOCGRAB` `/dev/input/event*`, D-Bus notifications, XDG autostart), `PR_SET_DUMPABLE=0` hardening, and `SO_PEERCRED` socket UID enforcement.
- `bins/twindeskd` — Zero-GC headless core daemon (QUIC v2 + v1 TLS/WSS smartphone server with Quiet Links `idle`, PhoneHub, live `evdev` KVM capture with emergency `Ctrl+Alt+Meta+Esc` ungrab, 2-way text+PNG clipboard, bidirectional SHA-256 file transfers, real-time `Subscribe` IPC push).
- `bins/twindesk-cli` (`twindesk`) — Binary IPC CLI client over `$XDG_RUNTIME_DIR/twindesk/control.sock`.
- `bins/twindesk-ui` — Native GTK3 + WebKitGTK 4.1 desktop window (`2.2 MiB`, dynamically loaded via `dlopen`) with an **in-process, 256-bit token-authenticated** loopback UI adapter (`X-TD4-Token` anti-CSRF + `Subscribe` push) hosting the original TwinDesk UI directly over `twindeskd` `0600` IPC, plus `--tray` native Freedesktop `StatusNotifierItem` over `zbus` and `--dev-http <addr>` for browser/CDP testing (zero Electron, zero Node.js, zero Chromium; `11.9 MiB` total background RAM with tray when window is closed).
- `bins/twindesk-sysd` — Tiny Polkit-gated D-Bus helper (`org.twindesk.System1`) for `/dev/uinput` FD-passing without `/bin/sh`.

See [`BENCHMARK.md`](./BENCHMARK.md) for the fair 3-column *Before–After* measurements and [`RFC-UPSTREAM.md`](./RFC-UPSTREAM.md) for the incremental upstream adoption proposal.

## Quick Start (`./dev.sh`)

```bash
./dev.sh test          # cargo test --workspace --locked (23 unit/integration tests)
./dev.sh lint          # cargo clippy --workspace --all-targets --locked -- -D warnings
./dev.sh release       # stripped LTO release build (4 binaries, 10.07 MiB total)
./dev.sh parity        # honest v3 preload-app.js vs v4 daemon-backed IPC coverage score
./dev.sh smoke         # 2-node QUIC v2 + 8 MiB file + KVM + native WebKitGTK UI + SNI tray + disconnect
./dev.sh verify-all    # Bun E2E smartphone sim + 49-tab Chrome CDP audit + 10-area feature & CSRF matrix
./dev.sh bench-compare # fair 3-column Electron v3 vs v4 Headless/Tray vs v4 UI Open benchmark
./dev.sh dev           # native GTK3 + WebKitGTK TwinDesk window + tray + twindeskd on 0.0.0.0:47800
./dev.sh dev-pair      # 2 local QUIC v2 peers auto-dialed + native UI
./dev.sh dev-bridge    # authenticated HTTP mode (--dev-http) for browser debugging
```
