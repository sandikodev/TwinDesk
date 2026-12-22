# TwinDesk v4 (Rust-First Core)

Clean-slate, zero-GC Rust workspace for TwinDesk v4 — wire-compatible with TwinDesk v3.x (`tdfast` v1 golden vectors + TLS/WSS smartphone host + SAS pairing) while replacing Electron, Node `fx2`, Windows `.NET 4.x`, and 25+ Linux CLI shell-outs with native OS protocols.

## Workspace Layout (4 Crates + 4 Binaries)

- `crates/twindesk-proto` — Pure protocol schemas (`v2` binary `postcard` + `v1-compat` zero-alloc `ring` in-place AEAD `tdfast` with `TYPE.PAD = 5` & `ZeroizeOnDrop`), SAS pairing math, unified KVM FSM, sub-pixel `AtomicMoveCoalescer`, and Mesh pool dedupe.
- `crates/twindesk-net` — Unified QUIC v2 transport (`quinn` + `rustls` + `ring`, ALPN `twindesk/2` on UDP `47800`), pure-Rust TLS+RFC 6455 WSS v1 server with backpressure-safe plaintext draining for real Android/iOS smartphones, pure-Rust ADB SmartSocket client (`127.0.0.1:5037`), 102B Wake-on-LAN, `rcgen` X.509 identity with SHA-256 cert pinning, and offline-tolerant UDP discovery.
- `crates/twindesk-core` — Unified `PeerManager` (1:1 `Exclusive` = `max_peers: 1`, `Mesh` = up to `10`), persistent `0600` `paired.json` store, text+PNG SHA-256 dedupe `ClipboardEngine`, OS-standard `AppPaths` (XDG / macOS / Windows), cross-platform `LocalIpc` (Unix socket / Windows Named Pipe), and push-capable binary IPC (`GetSnapshot` + `Subscribe`).
- `crates/twindesk-os` — `InputBackend` & honest `OsCapabilities` matrix, cross-platform `hostname`/`lan_ipv4`/`lan_broadcast`/`open_target`/`statvfs`, Linux stack/compositor detection (Wayland `wl_output`, event-driven `zwlr_data_control_v1` text+PNG clipboard watcher, X11 RandR, pure-Rust `/dev/uinput` + `twindesk-sysd` Polkit FD-passing client, RAII `EVIOCGRAB`, D-Bus notifications & `org.freedesktop.portal.FileChooser`), `PR_SET_DUMPABLE=0`, and `SO_PEERCRED`.
- `bins/twindeskd` — Zero-GC headless core daemon (QUIC v2 + rate-limited/disk-guarded v1 TLS/WSS smartphone server with Quiet Links `idle`, PhoneHub, live `evdev` KVM capture with emergency `Ctrl+Alt+Meta+Esc` ungrab, event-driven 2-way text+PNG clipboard, bidirectional SHA-256 file transfers, real-time `Subscribe` IPC push).
- `bins/twindesk-cli` (`twindesk`) — Cross-platform binary IPC CLI client.
- `bins/twindesk-ui` — Native GTK3 + WebKitGTK 4.1 desktop window (`2.2 MiB`, dynamically loaded via `dlopen`, software-composited CPU-optimized CSS) with an **in-process, 256-bit token-authenticated** loopback UI adapter (`X-TD4-Token` anti-CSRF + `Subscribe` push + auto-reconnect) hosting the original TwinDesk UI directly over `twindeskd` IPC, plus `--tray` native Freedesktop `StatusNotifierItem` over `zbus` and `--dev-http <addr>` for browser/CDP testing (zero Electron, zero Node.js, zero Chromium; `12.0 MiB` total background RAM with tray when window is closed).
- `bins/twindesk-sysd` — Tiny Polkit-gated D-Bus helper (`org.twindesk.System1`, complete with system bus policy & D-Bus activation unit in `packaging/dbus/`) for `/dev/uinput` FD-passing without `/bin/sh`.
- `ci/github-actions-v4.yml` — Ready-to-enable 3-OS CI matrix (`ubuntu-latest`, `macos-latest`, `windows-latest`) ensuring cross-platform cleanliness before upstream adoption.

> **No-Regression Policy**: TwinDesk v3 remains the default stable track while `v4/` matures through cross-platform parity gates (see [`BENCHMARK.md`](./BENCHMARK.md) and [`RFC-UPSTREAM.md`](./RFC-UPSTREAM.md)).

## Quick Start (`./dev.sh`)

```bash
./dev.sh test          # cargo test --workspace --offline (32 unit/integration tests)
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
