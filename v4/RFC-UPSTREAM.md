# RFC: Zero-GC Rust Core & Distro-Native Architecture for TwinDesk (Experimental v4)

> **Status**: Experimental prototype on fork branch `exp/v4-rust-core` (isolated entirely under `v4/`; zero changes to TwinDesk v3.x).  
> **Intent**: Shared transparently for discussion — no expectation of immediate merge. Every component below is modular so upstream can adopt individual pieces incrementally (e.g. `twindesk-proto`, `twindesk-sysd`, or Linux FHS/XDG packaging), take ideas selectively, or leave v4 as an experimental community track.

## 1. Appreciation & Motivation

TwinDesk v3 already solves a genuinely hard multi-OS problem (KVM, clipboard, file transfer, screen/audio streaming, mobile companion, and Mesh) across Linux, Windows, macOS, Android, and iOS.

While testing and packaging v3 on Linux distributions (Arch/Wayland/SwayFX and NixOS) on modest hardware (Intel Celeron N4020, 2 cores, 7.6 GiB RAM), we hit structural bottlenecks inherent to the current Electron + Node `fx2` + per-OS shell-out architecture:

1. **Always-On Background Cost**: Electron 44 + Chromium GPU + Node helpers keeps **11 processes / 106 threads**, **`368 MiB PSS` (`865 MiB RSS`, `214 MiB` private heap)**, **`38.8%` idle CPU**, and **`331 MiB`** on disk — even when the user only wants background KVM, clipboard, notifications, and smartphone pairing.
2. **Code Duplication**: 6 parallel desktop core orchestration trees (`linux`/`windows`/`mac` × `1:1`/`mesh`) make parity bugfixes expensive across platforms.
3. **Linux Distro Native Compatibility**: 25+ CLI shell-outs (`pkexec sh -c`, `xrandr`, `gdbus`, `wl-paste`, `notify-send --wait`, `python3`), `/tmp/twindesk-fix-*` `setgid` helpers, and world-writable `/opt/TwinDesk` (`0666`/`0777`) modes clash with FHS/XDG, Wayland compositors, and immutable distros (NixOS, Fedora Silverblue).
4. **Input-Lane Latency & GC Pauses**: High-polling-rate mouse streams (`1000 Hz+`) over Node/V8 allocate per-packet buffers and `Cipheriv` instances (`143.6 µs/pkt` on Celeron N4020).

## 2. Focused Architecture (`v4/` — 4 Crates, 4 Binaries)

We built an isolated Rust Edition 2024 workspace under `v4/` with **full v1 wire-vector compatibility** (`shared/test/inputlane-vectors.json`, including `TYPE.PAD = 5`, SAS 6-digit verification, Quiet Links `idle`, and live Android `itel P55` TLS/WSS interop) and **zero garbage collection**:

- `twindesk-proto` — Wire-compatible `tdfast` v1 in-place `ring` AEAD (`0` heap allocs, `ZeroizeOnDrop`), QUIC v2 `postcard` schemas, unified KVM FSM, sub-pixel `AtomicMoveCoalescer`, and single-source codegen (`ProtoConstants.kt`, `ProtoConstants.swift`, `proto.gen.ts`).
- `twindesk-net` — Unified QUIC v2 (`quinn` + `rustls` + `ring`, ALPN `twindesk/2`, UDP `47800`), backpressure-safe TLS+RFC 6455 WSS v1 smartphone host, `rcgen` X.509 SHA-256 cert pinning, streaming SHA-256 file transfer, pure-Rust ADB SmartSocket (`127.0.0.1:5037`), 102B Wake-on-LAN, and offline-tolerant UDP discovery.
- `twindesk-core` — Single `PeerManager` (`Exclusive` = `max_peers: 1`, `Mesh` = up to `10`), strict XDG Base Directory paths (`0700`/`0600`), SHA-256 echo-loop text+PNG clipboard dedupe, and `0600` `SO_PEERCRED` push-capable binary IPC (`GetSnapshot` + `Subscribe`).
- `twindesk-os` — Pure-Rust Linux stack: Wayland `wl_output`/`zxdg_output_v1` & 2-way text+PNG `zwlr_data_control_v1`, `x11rb` RandR, `/dev/uinput` + `twindesk-sysd` Polkit FD-passing client, RAII `EVIOCGRAB` `/dev/input/event*`, `zbus` notifications, and XDG autostart.
- **4 Lean Native Binaries (`10.07 MiB` total stripped LTO)**:
  - `twindeskd` (`5.6 MiB`) — Headless zero-GC core daemon (`7.6 MiB` RSS, `0.6 MiB` private heap, `19 ms` cold start).
  - `twindesk-ui` (`2.2 MiB`) — Native GTK3 + WebKitGTK 4.1 desktop window + in-process, 256-bit `X-TD4-Token` anti-CSRF UI adapter (`Subscribe` push, zero extra bridge process) + `zbus` `StatusNotifierItem` tray (`4.4 MiB` RSS in tray mode).
  - `twindesk-sysd` (`1.9 MiB`) — Polkit-gated `org.twindesk.System1` D-Bus helper for `/dev/uinput` FD-passing (zero `/bin/sh`).
  - `twindesk` (`568 KiB`) — Thin binary IPC CLI.

## 3. Fair 3-Column Measured Results (Same Host: Arch Linux x86_64, Celeron N4020, SwayFX Wayland)

Full process-tree measurements (including `WebKitWebProcess` + `WebKitNetworkProcess` when the UI window is open) and reproduction script (`./dev.sh bench-compare`) are in [`BENCHMARK.md`](./BENCHMARK.md):

| Metric | v3.3.5 Electron (`/opt/TwinDesk`) | v4 Headless + Tray (Window Closed) | v4 Daemon + WebKitGTK UI Open |
|---|---:|---:|---:|
| **Disk Footprint** | `331 MiB` | **`10.20 MiB`** (4 binaries) | **`24.98 MiB`** (+ UI assets, links system WebKitGTK) |
| **Processes / Threads** | `11` / `104` | **`2` / `9`** | `8` / `66` (reclaimed on window close) |
| **Total PSS (Full Tree)** | `322.26 MiB` | **`11.99 MiB`** (**26.9× lower**) | `325.11 MiB` upper-bound (`122.9 MiB` `WebKitWebProcess`) |
| **Total RSS (Full Tree)** | `865.27 MiB` | **`11.99 MiB`** (**72.2× lower**) | **`428.20 MiB`** (**−50.5%**) |
| **Private Heap (`RssAnon`)** | `212.38 MiB` | **`1.00 MiB`** (**212× lower**) | **`130.44 MiB`** (**−38.6%**) |
| **10s Idle CPU** | `1.60%` of 1 core | **`0.00%`** (`0` ctx-switches) | **`6.00%`** *(down 11.1× from `66.6%`)* |
| **AEAD 28B `MOVE` (seal+open)** | `150,554.0 ns/pkt` | **`1,050.0 ns/pkt`** (**143.4× faster**, `0` allocs) | **`1,050.0 ns/pkt`** |
| **Linux Shell/Privileged Subprocesses** | `25+` binaries | **`0`** (only `xdg-open` for URLs/folders) | **`0`** |

> **Honest No-Regression Roadmap**: v3 remains the default stable track until cross-platform OS parity gates (Windows/macOS backends, GNOME Mutter `ext-data-control-v1`/`libei`, PipeWire screen/audio casting, and native GPU hot-views) pass. Stage 1 already cuts background RAM **26.9× PSS / 72.2× RSS** (`12.0 MiB` / `0.00%` CPU), and after disabling software-composited blur/spinners drops UI-open CPU **11.1×** (`66.6%` → `6.0%`) and PSS to parity (`325 MiB` upper-bound vs `322 MiB` Electron, half the RSS).

## 4. Incremental, Non-Disruptive Adoption Options

Maintainers do **not** have to adopt everything at once. Any of these can be cherry-picked independently:

1. **Option A (Lowest Risk)**: Adopt `twindesk-sysd` + Polkit policy + `60-twindesk-uinput.rules` to replace `pkexec sh -c` and `/tmp/twindesk-fix-*` on Linux while keeping v3 Electron intact.
2. **Option B (Core Protocol)**: Share `twindesk-proto` + codegen so Desktop, Android (`ProtoConstants.kt`), and iOS (`ProtoConstants.swift`) never drift on protocol constants or `TYPE.PAD = 5`.
3. **Option C (Daemon Split)**: Run `twindeskd` as the headless background engine (`7.6 MiB` RSS) and keep either Electron or `twindesk-ui` purely as an on-demand frontend.
4. **Option D (Community Track)**: Keep v4 as an independent experimental branch on `sandikodev/TwinDesk` while staying wire-compatible with TwinDesk v3.x.

Feedback, critique, and design preferences from the maintainers are warmly welcome.
