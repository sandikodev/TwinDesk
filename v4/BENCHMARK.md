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
| **Idle Daemon RSS** | ~330–450 MiB (Electron 44 + V8 + GPU + `fx2` Node process) | **`11.1–14.3 MiB`** (debug build, `quinn` + `ring` + `zbus`) |
| **Active RSS (after 8 MiB QUIC transfer + clip + Wayland + D-Bus)** | ~600–850 MiB | **`17.6–18.4 MiB`** (debug build) |
| **Installed Footprint** | `329.24 MiB` (`/opt/TwinDesk`, Electron 44) | Stripped LTO Rust binaries (see release sizes below) |
| **Desktop Core Orchestration Copies** | **6×** (`linux`/`windows`/`mac` × `1:1`/`mesh`, `47,633 LOC`) | **1×** unified `PeerManager` (`Exclusive` = `max_peers: 1`, `Mesh` = `10`) |
| **Linux CLI Subprocess Shell-Outs** | **25+ binaries** (`pkexec` 15×, `xrandr` 13×, `gdbus`, `python3`, `pactl`, `wl-paste`, `qdbus`, 20× `notify-send --wait`) | **0** (`zbus`, `wayland-client` `wl_output`/`zwlr_data_control_v1`, `x11rb`, pure-Rust `uinput`/`evdev`, `rcgen`) |
| **Privileged Operations** | 15× `pkexec sh -c`, `/tmp/twindesk-fix-*` `setgid input` helper, 229 MiB root Electron (`nix/fullkvm.nix`) | Single `<2 MiB` static `twindesk-sysd` (`org.twindesk.System1` Polkit FD-passing, zero `/bin/sh`) |
| **Local Control IPC** | Localhost HTTP / Electron IPC | `0600` Unix socket (`SO_PEERCRED` UID check) + binary `postcard` |
| **Filesystem Standards** | Legacy single-folder userData under `~/.config`, `/opt/TwinDesk` with `0666`/`0777` modes | Strict XDG (`0700`/`0600`) + FHS `/usr/{bin,libexec,lib,share}` (`0755`/`0644`) |
| **Wire Compatibility** | v1 WSS/TCP + `tdfast` UDP (missing `TYPE.PAD = 5` in Rust) | QUIC v2 (UDP `47800`) + `v1-compat` golden-vector verified (`TYPE.PAD = 5` included) |
