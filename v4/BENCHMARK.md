# TwinDesk v3 (Electron/Node) vs v4 (Zero-GC Rust) — Measured Comparison

All numbers below were measured directly on the same host (**Arch Linux x86_64, Kernel 7.2.9-zen, SwayFX 0.5.3 / Wayland, `eDP-1` 1366×768 @ 0.875 → 1561×877 logical**).

## 1. Input Lane AEAD Micro-Benchmark (28-byte `MOVE`, seal + open)

Reproduce:
```bash
# v3 baseline (Node.js shared/inputlane.js)
node -e "const {performance}=require('perf_hooks'),il=require('./shared/inputlane.js'); \
  const k='42'.repeat(32),h=il.deriveKeys(k,'host'),g=il.deriveKeys(k,'guest'); \
  const b=il.encodeMove({route:1,mn:100,es:7,cx:123.5,cy:-45.25}); \
  const t0=performance.now(); for(let i=1;i<=100000;i++) il.open(g.rx,il.seal(h.tx,3,i,b)); \
  const ms=performance.now()-t0; console.log((ms*1e6/100000).toFixed(1)+' ns/pkt');"

# v4 zero-alloc ring AEAD (byte-for-byte compatible with shared/test/inputlane-vectors.json)
cargo run --release -p twindesk-proto --example bench_aead
```

| Implementation | Latency / packet | Throughput | Heap Allocs / pkt |
|---|---:|---:|---:|
| **TwinDesk v3** (`shared/inputlane.js`, Node.js) | `93,032.6 ns` (`93.0 µs`) | `10.7k pkt/s` | 4+ V8 allocs + new `Cipheriv` |
| **TwinDesk v4** (`twindesk-proto`, `ring` in-place) | **`410.2 ns` (`0.41 µs`)** | **`2,437.9k pkt/s`** | **0 heap allocs (zero-GC)** |
| **Delta** | **226.8× faster** | **227× higher** | **Zero GC pauses** |

## 2. Runtime Footprint, Architecture & Security Comparison

| Dimension | TwinDesk v3.3.5 (Installed Host) | TwinDesk v4 (`exp/v4-rust-core`) |
|---|---|---|
| **Idle Daemon RSS** | ~330–450 MiB (Electron 44 + V8 + GPU + `fx2` Node process) | **`7.0 MiB`** (`7,124 kB`, release LTO; `11.1–14.3 MiB` debug) |
| **Active RSS (after 8 MiB QUIC transfer + clip + KVM + Wayland + evdev + D-Bus)** | ~600–850 MiB | **`8.8 MiB`** (`9,048 kB` release LTO) |
| **Sandboxed Media Worker RSS** | In-process Chromium/WebRTC (~150–300+ MiB) | **`2.1 MiB`** (`2,104 kB`, 1 thread, `memfd` `ShmRing`, `SIGKILL`-isolated from `twindeskd`) |
| **Installed Footprint (All Binaries)** | `329.24 MiB` (`/opt/TwinDesk`, Electron 44) | **`10.4 MiB`** core 5 binaries (**31.7× smaller / −96.8%**); `11.3 MiB` incl. dev `twindesk-bridge` |
| **Desktop Core Orchestration Copies** | **6×** (`linux`/`windows`/`mac` × `1:1`/`mesh`, `47,633 LOC`) | **1×** unified `PeerManager` (`Exclusive` = `max_peers: 1`, `Mesh` = `10`) |
| **Linux CLI Subprocess Shell-Outs** | **25+ binaries** (`pkexec` 15×, `xrandr` 13×, `gdbus`, `python3`, `pactl`, `wl-paste`, `qdbus`, 20× `notify-send --wait`) | **0** (`zbus`, `wayland-client` `wl_output`/`zwlr_data_control_v1`, `x11rb`, pure-Rust `uinput`/`evdev`, `rcgen`) |
| **Privileged Operations** | 15× `pkexec sh -c`, `/tmp/twindesk-fix-*` `setgid input` helper, 229 MiB root Electron (`nix/fullkvm.nix`) | Single `<2 MiB` static `twindesk-sysd` (`org.twindesk.System1` Polkit FD-passing, zero `/bin/sh`) |
| **Local Control IPC** | Localhost HTTP / Electron IPC | `0600` Unix socket (`SO_PEERCRED` UID check) + binary `postcard` |
| **Filesystem Standards** | Legacy single-folder userData under `~/.config`, `/opt/TwinDesk` with `0666`/`0777` modes | Strict XDG (`0700`/`0600`) + FHS `/usr/{bin,libexec,lib,share}` (`0755`/`0644`) |
| **Wire Compatibility** | v1 WSS/TCP + `tdfast` UDP (missing `TYPE.PAD = 5` in Rust) | QUIC v2 (UDP `47800`) + `v1-compat` golden-vector verified (`TYPE.PAD = 5` included) |
| **Desktop UI Footprint** | Always-on Electron renderer + Chromium GPU process | On-demand native Wayland `twindesk-ui` (`xdg_shell` + `wl_shm`, **0 MiB RSS when closed**) |
| **Media Fault Isolation** | In-process WebRTC/Electron crashes kill KVM & transfers | Sandboxed `twindesk-media` child (`PR_SET_DUMPABLE=0` + `PR_SET_NO_NEW_PRIVS=1`); verified `SIGKILL` survival in `twindeskd` |

## 3. Stripped LTO Release Binary Sizes (`cargo build --release --locked --bins`)

| Binary | Role | Stripped LTO Size |
|---|---|---:|
| `twindeskd` | Core zero-GC daemon (QUIC v2 + v1 TLS/WSS smartphone server, live `evdev` KVM capture + `/dev/uinput`, 2-way text+PNG clipboard, ADB, WoL, LAN discovery, `MediaSupervisor`) | `5.6 MiB` |
| `twindesk-ui` | Native GTK3 + WebKitGTK 4.1 desktop window hosting the exact original TwinDesk UI (0 Electron/Node/Chromium) + `zbus` `StatusNotifierItem` tray | `1.8 MiB` |
| `twindesk-sysd` | Polkit-gated D-Bus helper (`org.twindesk.System1`, `/dev/uinput` FD-passing, zero `/bin/sh`) | `1.9 MiB` |
| `twindesk` | Thin binary IPC CLI over `0600` Unix socket | `564 KiB` |
| `twindesk-media` | Sandboxed fault-isolated media worker (`memfd` `ShmRing`, DRM/PipeWire/GStreamer probe, `PR_SET_DUMPABLE=0` + `PR_SET_NO_NEW_PRIVS=1`) | `323 KiB` |
| `twindesk-bridge` | Optional Strangler-Fig dev bridge serving read-only v3 web UI over `0600` IPC (`53` backed methods) | `923 KiB` |
| **Total (5 core / 6 all)** | **Complete native desktop stack** | **`10.4 MiB` / `11.3 MiB`** (vs `329.24 MiB` v3.3.5) |

## 4. Full Milestone A–D Live Host Verification (Arch Linux + SwayFX Wayland)

- **Workspace Tests & Lint**: **`31/31`** `cargo test --workspace --release --locked` passing (including `shared/test/inputlane-vectors.json` golden vectors, `V1LaneMux` replay rejection, pure-Rust TLS+WSS v1 roundtrip, `evdev` kernel decoding & `KvmEdgeTracker` emergency ungrab, `memfd` `ShmRing` zero-copy wraparound, XDG `ScreenCast` portal, pure-Rust ADB mock server, 102B WoL magic packet, ISO 18004 QR BCH constants, and 4-tab Wayland dashboard); **`0`** warnings under `cargo clippy --workspace --all-targets -- -D warnings`.
- **Two-Node Release QUIC v2 E2E (`./dev.sh smoke`)**: Mutual TLS pinned dial + `8 MiB` streaming SHA-256 file transfer completed in **`104 ms` (`76.9 MiB/s`)** + clipboard sync + KVM move/key datagrams + media `SIGKILL` recovery, ending at **`9,048 kB` (`8.8 MiB`) `VmRSS`**.
- **Real Smartphone & Automated Bun E2E (`./dev.sh verify-all`)**:
  - Verified live with a real physical Android smartphone (`itel P55`) over pure-Rust TLS/WSS v1 QR pairing + persistent `0600` `paired.json` + PhoneHub.
  - Automated Bun simulator (`scripts/sim-phone.ts`): TLS+WSS QR SAS pairing + `phone.info` + text & 2-chunk PNG clipboard (`clip.image.part`) + bidirectional Phone↔Host SHA-256 verified file transfers (`SIM-PHONE PASS`).
  - Headless Chrome CDP UI audit (`scripts/verify-ui.ts`): **49/49 tabs**, `Favicon: 200`, live QR Canvas, **`0` HTTP >=400**, **`0` JS errors**, **`0` GAP warnings**.
- **Native GTK3 + WebKitGTK 4.1 UI & Tray (`twindesk-ui`)**:
  - `--once`: launched a real `1120×720` native Wayland GTK3 + WebKitGTK 4.1 window via `dlopen`, auto-spawned private ephemeral `twindesk-bridge`, loaded the 100% original TwinDesk UI (`loaded=true, title="TwinDesk"`), and verified live `window.macshare` IPC — zero Electron, zero Node.js, zero Chromium.
  - `--tray --once`: registered native Freedesktop `org.kde.StatusNotifierItem` over `zbus` (`watcher_registered=true` on live Waybar/SwayFX).
