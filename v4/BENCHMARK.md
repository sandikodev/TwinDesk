# TwinDesk v3 (Electron/Node) vs v4 (Zero-GC Rust) — Fair 3-Column Comparison

All measurements below were captured sequentially on the **same machine** with zero port contention (`47800`/`47801` free between runs):
- **Host**: Arch Linux x86_64, Kernel `7.2.9-zen1-1-zen`, SwayFX / Wayland
- **Hardware**: Intel Celeron N4020 @ 1.10 GHz (2 cores), 7.6 GiB RAM
- **Reproduce**: `./dev.sh bench-compare` (`scripts/bench-compare.sh`)

> **Methodology & Honesty Note**:
> - Memory is summed across the **entire process tree** (`/proc/<pid>/task/*/children`), including every Chromium/Electron helper for v3 and every `WebKitWebProcess` / `WebKitNetworkProcess` / `bwrap` / `glycin-image-rs` child process for v4 when the UI window is open.
> - Because `twindeskd` and `twindesk-ui` harden themselves with `PR_SET_DUMPABLE=0`, Linux restricts `/proc/<pid>/smaps_rollup` on those two binaries. The script conservatively uses their full `VmRSS` as an upper-bound for `PSS` (which slightly *overstates* v4 PSS relative to true shared-page PSS — never flattering Rust).
> - `twindesk-ui` dynamically links system `libgtk-3` and `libwebkit2gtk-4.1` (already installed on most Linux desktops) rather than bundling a private 331 MiB Chromium/Electron runtime.

## 1. Fair 3-Column Runtime Comparison (Background vs UI Open vs Electron v3)

| Metric | **Column A: v3.3.5 Electron** (`/opt/TwinDesk/twindesk`) | **Column B: v4 Headless + Tray** (`twindeskd` + `twindesk-ui --tray`) | **Column C: v4 Daemon + Native WebKitGTK UI Open** (incl. `WebKitWebProcess`) |
|---|---:|---:|---:|
| **Installed Disk Footprint** | `331 MiB` (`/opt/TwinDesk`) | **`10.24 MiB`** (4 stripped LTO binaries) | **`25.01 MiB`** (4 binaries + v3 UI assets; links system WebKitGTK) |
| **Processes / Threads** | `11` procs / `104` threads | **`2` procs / `9` threads** | `8` procs / `83` threads (`66` in SHM mode; drops to `2` when closed) |
| **Total PSS (Full Tree)** | `357.50 MiB` | **`12.11 MiB`** (**29.5× lower**) | `393.75 MiB` GPU DMA-BUF (`325.11 MiB` in SHM mode; `7.8 MiB` `twindeskd`) |
| **Total RSS (Full Tree)** | `864.38 MiB` | **`12.11 MiB`** (**71.4× lower**) | **`514.70 MiB`** (**−40.5% RSS**; `428.20 MiB` in SHM mode) |
| **Private Heap/Stack (`RssAnon`)** | `216.00 MiB` | **`1.00 MiB`** (**216× lower**) | **`170.28 MiB`** (**−21.2%**; `130.44 MiB` in SHM mode) |
| **10s Idle CPU Time** | `2,200 ms` (`22.0%` of 1 core) | **`0.0 ms` (`0.00%` of 1 core)** | `3,370 ms` (`33.7%` GPU warmup; `6.0%` settled SHM mode) |
| **10s Idle Context Switches** | `3,203 vol + 2,750 invol` | **`0 vol + 0 invol`** | `6,391 vol + 2,332 invol` |
| **Cold Start (IPC Ready)** | Multi-second Electron boot | **`33 ms`** | `33 ms` daemon + on-demand GTK3 window |

### Key Takeaways (and Honest Trade-Offs)
1. **Background / Always-On Mode (95%+ of desktop uptime)**: Separating the zero-GC Rust daemon + D-Bus SNI tray from the UI window cuts background memory from **`357.5 MiB PSS / 864.4 MiB RSS`** (Electron) down to **`12.11 MiB` (`1.00 MiB` private heap)** and **`0.00%` idle CPU**.
2. **Interactivity vs Memory on WebKitGTK 2.54.1 (Measured A/B)**:
   - Unconditionally forcing `WEBKIT_DISABLE_DMABUF_RENDERER=1` pushed every hover, scroll, and toggle through CPU rasterization (feeling laggy on Celeron N4020).
   - Defaulting Intel/AMD Mesa to **GPU DMA-BUF** (and falling back to `WEBKIT_DMABUF_RENDERER_FORCE_SHM=1` only on proprietary NVIDIA) + unconditionally stripping `backdrop-filter: blur(24px)`, layout/filter/box-shadow transitions, and infinite idle spinners in `NATIVE_CSS` keeps interactivity crisp while honoring user env overrides (`WEBKIT_DMABUF_RENDERER_FORCE_SHM=1` also cuts 5s warmup ticks nearly in half vs legacy `DISABLE_DMABUF`: `252` vs `484`).
   - Trade-off while the settings window stays open: GPU DMA-BUF adds ~15 Skia/GL worker threads and ~69 MiB PSS over SHM (`393.8 MiB` vs `325.1 MiB`), still **−40.5% RSS** and **−21.2% private heap** vs Electron — and all 8 WebKit child processes vanish immediately when the window closes.
3. **Why Stage 2 (Pure-Rust GPU UI for Hot Views) Still Matters**: Electron and WebKitGTK both pay 300–400 MiB PSS while the settings window is open. Incrementally moving high-frequency surfaces (Tray popover, Pairing modal, Live Screen Viewer) to native Rust GPU rendering solves both interactivity and open-window memory together.

## 2. Protocol AEAD Micro-Benchmark (28-byte `MOVE`, seal + open)

Measured on the same Intel Celeron N4020 (`./dev.sh bench-compare`):

| Implementation | Latency / packet | Throughput | Heap Allocs / pkt |
|---|---:|---:|---:|
| **TwinDesk v3** (`shared/inputlane.js`, Node.js) | `146,932.2 ns` (`146.9 µs`) | `6.8k pkt/s` | 4+ V8 allocs + new `Cipheriv` |
| **TwinDesk v4** (`twindesk-proto`, `ring` in-place) | **`665.2 ns` (`0.67 µs`)** | **`1,503.2k pkt/s`** | **0 heap allocs (zero-GC)** |
| **Delta** | **220.9× faster** | **221× higher** | **Zero GC pauses** |

*(Note: AEAD latency fluctuates between `0.54–1.05 µs` on this throttled 1.1 GHz Celeron N4020 depending on thermal/boost state; v3 Node.js ranges `143–151 µs` on the same run.)*

## 3. Architecture, Security & Cross-Platform Readiness

| Dimension | TwinDesk v3.3.5 (Installed Host) | TwinDesk v4 (`exp/v4-rust-core`) |
|---|---|---|
| **Desktop Core Orchestration Copies** | **6×** (`linux`/`windows`/`mac` × `1:1`/`mesh`) | **1×** unified `PeerManager` (`Exclusive` = `max_peers: 1`, `Mesh` = `10`) |
| **Cross-Platform Core Plumbing** | Separate Node/C#/Swift daemons | Shared `LocalIpc` (Unix socket / Windows Named Pipe), OS-standard `AppPaths` (XDG/macOS/Windows), `hostname`/`lan_ipv4`/`open_target`, honest `OsCapabilities` matrix, ready-to-use 3-OS CI (`ci/github-actions-v4.yml`) |
| **Linux Shell / Privileged Subprocesses** | **25+ binaries** (`pkexec` 15×, `xrandr` 13×, `gdbus`, `python3`, `pactl`, `wl-paste`, `qdbus`, `notify-send --wait`) | **0 shell/privileged subprocesses** (pure-Rust `zbus` incl. `FileChooser` portal, event-driven `zwlr_data_control_v1` clipboard watcher, `x11rb`, `/dev/uinput`, `/dev/input/event*`, `rcgen`; only `xdg-open` for user-initiated URL/folder opens) |
| **Privileged Operations** | 15× `pkexec sh -c`, `/tmp/twindesk-fix-*` `setgid input` helper, root Electron | Single `1.9 MiB` `twindesk-sysd` (`org.twindesk.System1` D-Bus policy + activation + Polkit `/dev/uinput` FD-passing, zero `/bin/sh`) |
| **Network & File Guards** | Basic pairing | Sliding-window per-IP TCP (`30/10s`) & `pair.start` (`5/60s`) rate limits, max `32` unauth sockets, `file.offer` `2 GiB` cap + `statvfs` `128 MiB` free-disk safety margin |
| **UI Bridge Security** | N/A (Electron preload) | In-process inside `twindesk-ui` with per-session **256-bit `X-TD4-Token`** + strict `Host`/`Origin` anti-CSRF enforcement (`403 Forbidden`) + auto-reconnect SSE |
| **Filesystem Standards** | Legacy single-folder `~/.config`, `/opt/TwinDesk` with `0666`/`0777` modes | Strict XDG (`0700`/`0600`) + FHS `/usr/{bin,libexec,lib,share}` (`0755`/`0644`) |

## 4. Automated & Live Verification (`./dev.sh test`, `lint`, `smoke`, `verify-all`)

- **Rust Workspace**: **`32/32`** `cargo test --workspace --offline` passing (new tests: `LocalIpc` roundtrip, `AppPaths` + Windows pipe hash, `unix_net` hostname/`statvfs`, `portal` URI decode, `twindesk-cli` parser, `twindesk-sysd` Polkit allowlist, `v1_server` rate limiter + disk-space guard + path-traversal sanitizer, 85×24 KiB TLS burst, `403` anti-CSRF); **`0`** warnings under `cargo clippy --workspace --all-targets -- -D warnings`.
- **Two-Node QUIC v2 Smoke (`./dev.sh smoke`)**: Mutual TLS pinned dial + `8 MiB` streaming SHA-256 transfer (`58.0 MiB/s` under load) + clipboard + KVM + `disconnect` + native WebKitGTK window (`loaded=true, title="TwinDesk"`) + Waybar SNI tray (`watcher_registered=true`), ending at **`9,460 kB` (`9.2 MiB`) `VmRSS`**.
- **Comprehensive Bun + Chrome CDP E2E (`./dev.sh verify-all`)**:
  - `SIM-PHONE PASS`: live TLS/WSS QR SAS pairing + bidirectional SHA-256 file transfer + PNG clipboard.
  - `UI AUDIT PASS`: **49/49 tabs**, `Favicon: 200`, crisp `106×106` QR canvas, **`0` HTTP >=400**, **`0` JS errors**, **`0` GAP warnings**.
  - `FEATURES E2E PASS` (10/10): `403` anti-CSRF guard, Home QR canvas, anti-flicker `native.css` + 0 SSE tab-switch bounces, `Cache-Control`, UI QR pairing, **85-frame `media.thumb` TLS burst (88 live `Subscribe` SSE events)**, `call.state` + `call.do` + `phone.apps` + Quiet Links (`idle`), 2-way text + 2-chunk PNG clipboard + `clearHistory`, **oversized `3 GiB` `file.offer` refused (`file_too_large`)**, bidirectional SHA-256 file transfer, `_v4.capabilities`, `notif.gone` + `notif.reply` + `dev.do` + real `disconnect()` + `forget`.
- **Honest IPC Parity (`./dev.sh parity`)**: **`36 / 183` (`19%`)** of v3 solo preload methods genuinely backed by `twindeskd` (`40` total backed RPCs with zero fake no-op stubs — including native XDG `FileChooser` `chooseSendFiles` & `chooseReceivedFolder`).
- **Packaging**: `bash -n packaging/aur/PKGBUILD` verified; D-Bus system policy & activation files added and wired into both `PKGBUILD` and `flake.nix`.
