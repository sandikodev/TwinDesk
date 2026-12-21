# RFC: Zero-GC Rust Core & Distro-Native Architecture for TwinDesk (Experimental v4)

> **Status**: Experimental prototype on fork branch `exp/v4-rust-core` (isolated entirely under `v4/`; zero changes to TwinDesk v3.x).  
> **Intent**: Shared transparently for discussion after the current upstream freeze — no expectation of immediate merge. Every component below is modular so upstream can either adopt individual pieces incrementally (e.g. `twindesk-proto`, `twindesk-sysd`, or Linux FHS/XDG packaging), take ideas selectively, or leave v4 as an experimental community track.

## 1. Appreciation & Motivation

TwinDesk v3 already solves a genuinely hard multi-OS problem (KVM, clipboard, file transfer, screen/audio streaming, mobile companion, and Mesh) across Linux, Windows, macOS, Android, and iOS.

While testing and packaging v3 on Linux distributions (Arch/Wayland/SwayFX and NixOS), we hit structural bottlenecks inherent to the current Electron + Node `fx2` + per-OS shell-out architecture:

1. **Memory & Footprint**: Electron 44 + V8 + Chromium GPU + Node `fx2` consumes `~330–850 MiB` RSS and `329.24 MiB` on disk, even when the user only needs background KVM/clipboard sync.
2. **Code Duplication**: 6 parallel desktop core orchestration trees (`linux`/`windows`/`mac` × `1:1`/`mesh`) make parity bugfixes expensive across platforms.
3. **Linux Distro Native Compatibility**: 25+ CLI shell-outs (`pkexec sh -c`, `xrandr`, `gdbus`, `wl-paste`, `notify-send --wait`, `python3`), `/tmp/twindesk-fix-*` `setgid` helpers, and world-writable `/opt/TwinDesk` modes clash with FHS/XDG, Wayland compositors, and immutable distros (NixOS, Fedora Silverblue).
4. **Input-Lane Latency & GC Pauses**: High-polling-rate mouse streams (`1000 Hz+`) over Node/V8 allocate per-packet buffers and `Cipheriv` instances.

## 2. Prototype Architecture (`v4/`)

We built an isolated Rust Edition 2024 workspace under `v4/` with **full v1 wire-vector compatibility** (`shared/test/inputlane-vectors.json`, including `TYPE.PAD = 5` and SAS 6-digit verification) and **zero garbage collection**:

- `twindesk-proto` — Wire-compatible `tdfast` v1 in-place `ring` AEAD (`0` heap allocs, `ZeroizeOnDrop`), QUIC v2 `postcard` schemas, unified KVM FSM, lock-free SPSC ring + sub-pixel move coalescer, and single-source codegen (`ProtoConstants.kt`, `ProtoConstants.swift`, `proto.gen.ts`).
- `twindesk-net` — Unified QUIC v2 (`quinn` + `rustls` + `ring`, ALPN `twindesk/2`, UDP `47800`), `rcgen` X.509 SHA-256 cert pinning, streaming SHA-256 file transfer, offline-tolerant UDP discovery, and event-driven `V1LaneMux`.
- `twindesk-core` — Single `PeerManager` (`Exclusive` = `max_peers: 1`, `Mesh` = up to `10`), strict XDG Base Directory paths (`0700`/`0600`), SHA-256 echo-loop clipboard dedupe, and `0600` `SO_PEERCRED` binary IPC (replacing localhost HTTP).
- `twindesk-os` — Narrow OS adapter traits with pure-Rust Linux implementations: Wayland `wl_output`/`zxdg_output_v1` & `zwlr_data_control_v1`, `x11rb` RandR/`XTest`, `/dev/uinput`, `/dev/input/event*` `evdev` probe, `zbus` notifications, and XDG `ScreenCast` portal (`persist_mode = 2` restore tokens).
- **5 Small Binaries** (`9.7 MiB` total stripped LTO):
  - `twindeskd` (`5.2 MiB`) — Headless zero-GC core daemon (QUIC v2, LAN discovery, opt-in `/dev/uinput` KVM, `MediaSupervisor`).
  - `twindesk-sysd` (`1.9 MiB`) — Polkit-gated `org.twindesk.System1` D-Bus helper for `/dev/uinput` FD-passing (zero `/bin/sh`).
  - `twindesk-ui` (`1.9 MiB`) — On-demand native Wayland `xdg_shell` + `wl_shm` UI (bitmap text + interactive buttons) + `zbus` `StatusNotifierItem` tray (`0 MiB` RSS when closed).
  - `twindesk` (`541 KiB`) — Thin binary IPC CLI.
  - `twindesk-media` (`315 KiB`) — Sandboxed fault-isolated media worker (`PR_SET_DUMPABLE=0`, `PR_SET_NO_NEW_PRIVS=1`, zero TLS/QUIC keys; `SIGKILL` crashes do not affect `twindeskd`).

## 3. Real Measured Results (Same Host: Arch Linux x86_64, SwayFX Wayland)

Full reproducible commands are in [`BENCHMARK.md`](./BENCHMARK.md):

| Metric | TwinDesk v3.3.5 (Electron/Node) | TwinDesk v4 (Stripped LTO Rust) | Improvement |
|---|---:|---:|---:|
| **Installed Binary Footprint** | `329.24 MiB` | **`9.7 MiB`** (all 5 binaries) | **33.9× smaller (−97.1%)** |
| **Idle Daemon RSS** | `~330–450 MiB` | **`7.0 MiB`** (`7,124 kB`) | **~50–65× less RAM** |
| **Active RSS (8 MiB QUIC transfer + clip + KVM + Wayland + evdev + media)** | `~600–850 MiB` | **`8.3–8.7 MiB`** (`VmHWM: 8.85 MiB`) | **~70–100× less RAM** |
| **AEAD 28B `MOVE` (seal + open)** | `93,032.6 ns/pkt` | **`410.2 ns/pkt`** (`0` heap allocs) | **226.8× faster** |
| **Linux CLI Subprocesses** | `25+` binaries | **`0`** | **Zero shell-out fragility** |

## 4. Incremental, Non-Disruptive Adoption Options

Maintainers do **not** have to adopt everything at once. Any of these can be cherry-picked independently:

1. **Option A (Lowest Risk)**: Adopt `twindesk-sysd` + Polkit policy + `60-twindesk-uinput.rules` to replace `pkexec sh -c` and `/tmp/twindesk-fix-*` on Linux while keeping v3 Electron intact.
2. **Option B (Core Protocol)**: Share `twindesk-proto` + codegen so Desktop, Android (`ProtoConstants.kt`), and iOS (`ProtoConstants.swift`) never drift on protocol constants or `TYPE.PAD = 5`.
3. **Option C (Daemon Split)**: Run `twindeskd` as the headless background engine (7 MiB idle) and keep Electron or native `twindesk-ui` purely as an on-demand frontend.
4. **Option D (Community Track)**: Keep v4 as an independent experimental branch on `sandikodev/TwinDesk` while staying wire-compatible with TwinDesk v3.x.

Feedback, critique, and design preferences from the maintainers are warmly welcome.
