#!/usr/bin/env bash
# TwinDesk v4 developer & parity runner (works identically via `just <cmd>` or `./dev.sh <cmd>`).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
V3_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/td4-target}"
export RUST_LOG="${RUST_LOG:-info,twindeskd=debug}"

cd "$SCRIPT_DIR"

pick_bin_dir() {
  if [ -x "$CARGO_TARGET_DIR/release/twindeskd" ] && [ -x "$CARGO_TARGET_DIR/release/twindesk-bridge" ]; then
    echo "$CARGO_TARGET_DIR/release"
  else
    cargo build --bins
    echo "$CARGO_TARGET_DIR/debug"
  fi
}

wait_sock() {
  local sock="$1"
  for _ in $(seq 1 50); do
    [ -S "$sock" ] && return 0
    sleep 0.1
  done
  echo "Timed out waiting for $sock" >&2
  return 1
}

cmd="${1:-help}"
shift || true

case "$cmd" in
  dev)
    BIN="$(pick_bin_dir)"
    ROOT="/tmp/td4-dev"
    if [ "${1:-}" = "--fresh" ]; then
      rm -rf "$ROOT"
    else
      rm -f "$ROOT/run/control.sock"
    fi
    trap 'kill "${DPID:-}" "${TPID:-}" 2>/dev/null || true' EXIT INT TERM
    if ss -tulnp 2>/dev/null | grep -qE ':(47800|47801)\b'; then
      echo -e "\033[33m[WARN]\033[0m Port 47800/47801 sedang dipakai proses lain (kemungkinan Electron /opt/TwinDesk/twindesk)!"
      echo -e "       Tutup TwinDesk v3 dulu agar discovery LAN & QR pairing HP langsung masuk ke Rust twindeskd."
    fi
    "$BIN/twindeskd" --root "$ROOT" --bind 0.0.0.0:47800 &
    DPID=$!
    wait_sock "$ROOT/run/control.sock"
    "$BIN/twindesk" --root "$ROOT" status
    "$BIN/twindesk-ui" --root "$ROOT" --tray &
    TPID=$!
    echo "Opening native GTK3 + WebKitGTK TwinDesk window (100% original UI, 0 Electron, 0 Browser; pass --fresh to wipe pairing)..."
    "$BIN/twindesk-ui" --root "$ROOT" --v3-root "$V3_ROOT" || true
    [ -S "$ROOT/run/control.sock" ] && "$BIN/twindesk" --root "$ROOT" shutdown >/dev/null 2>&1 || true
    wait "$DPID" 2>/dev/null || true
    ;;

  dev-pair)
    BIN="$(pick_bin_dir)"
    RA="/tmp/td4-dev-a"
    RB="/tmp/td4-dev-b"
    rm -rf "$RA" "$RB"
    trap 'kill "${PA:-}" "${PB:-}" 2>/dev/null || true; rm -rf "$RA" "$RB"' EXIT INT TERM
    "$BIN/twindeskd" --root "$RA" --bind 127.0.0.1:0 --discovery-port 0 &
    PA=$!
    "$BIN/twindeskd" --root "$RB" --bind 127.0.0.1:0 --discovery-port 0 &
    PB=$!
    wait_sock "$RA/run/control.sock"
    wait_sock "$RB/run/control.sock"
    SB="$("$BIN/twindesk" --root "$RB" status)"
    ADDR_B="$(echo "$SB" | awk '/quic/{print $3}')"
    FP_B="$(echo "$SB" | awk '/fp/{print $3}')"
    "$BIN/twindesk" --root "$RA" dial "$ADDR_B" "$FP_B"
    echo "=== Node A ==="
    "$BIN/twindesk" --root "$RA" status
    echo "=== Node B ==="
    "$BIN/twindesk" --root "$RB" status
    echo "Opening native TwinDesk UI attached to Node A..."
    "$BIN/twindesk-ui" --root "$RA" --v3-root "$V3_ROOT" || true
    "$BIN/twindesk" --root "$RA" shutdown || true
    "$BIN/twindesk" --root "$RB" shutdown || true
    wait "$PA" "$PB" 2>/dev/null || true
    ;;

  dev-bridge)
    PORT="47880"
    FRESH=0
    for arg in "$@"; do
      if [ "$arg" = "--fresh" ]; then
        FRESH=1
      else
        PORT="$arg"
      fi
    done
    BIN="$(pick_bin_dir)"
    ROOT="/tmp/td4-dev-bridge"
    if [ "$FRESH" -eq 1 ]; then
      rm -rf "$ROOT"
    else
      rm -f "$ROOT/run/control.sock"
    fi
    trap 'kill "${DPID:-}" 2>/dev/null || true' EXIT INT TERM
    if ss -tulnp 2>/dev/null | grep -qE ':47800\b'; then
      echo -e "\033[33m[WARN]\033[0m Port 47800 is already held by another process (likely Electron /opt/TwinDesk/twindesk)!"
      echo -e "       Close TwinDesk v3 first so your phone connects to Rust twindeskd on 47800/47801."
    fi
    "$BIN/twindeskd" --root "$ROOT" --bind 0.0.0.0:47800 &
    DPID=$!
    wait_sock "$ROOT/run/control.sock"
    "$BIN/twindesk" --root "$ROOT" status
    "$BIN/twindesk" --root "$ROOT" qr
    echo "Open http://127.0.0.1:${PORT}/linux/app.html in Chrome (paired devices persist in $ROOT; pass --fresh to wipe)."
    "$BIN/twindesk-bridge" --root "$ROOT" --v3-root "$V3_ROOT" --bind "127.0.0.1:${PORT}" || true
    [ -S "$ROOT/run/control.sock" ] && "$BIN/twindesk" --root "$ROOT" shutdown >/dev/null 2>&1 || true
    wait "$DPID" 2>/dev/null || true
    ;;

  parity)
    "$SCRIPT_DIR/scripts/parity.sh"
    ;;

  smoke)
    BIN="$(pick_bin_dir)"
    RA="/tmp/td4-smoke-a"
    RB="/tmp/td4-smoke-b"
    F8="/tmp/td4-smoke-8m.bin"
    rm -rf "$RA" "$RB" "$F8"
    trap 'kill "${PA:-}" "${PB:-}" 2>/dev/null || true; rm -rf "$RA" "$RB" "$F8"' EXIT INT TERM
    "$BIN/twindeskd" --root "$RA" --bind 127.0.0.1:0 --discovery-port 0 >/dev/null 2>&1 &
    PA=$!
    "$BIN/twindeskd" --root "$RB" --bind 127.0.0.1:0 --discovery-port 0 >/dev/null 2>&1 &
    PB=$!
    wait_sock "$RA/run/control.sock"
    wait_sock "$RB/run/control.sock"

    SB="$("$BIN/twindesk" --root "$RB" status)"
    ADDR_B="$(echo "$SB" | awk '/quic/{print $3}')"
    FP_B="$(echo "$SB" | awk '/fp/{print $3}')"
    ID_B="$(echo "$SB" | awk '/device_id/{print $3}')"

    "$BIN/twindesk" --root "$RA" dial "$ADDR_B" "$FP_B"
    dd if=/dev/urandom of="$F8" bs=1M count=8 status=none
    "$BIN/twindesk" --root "$RA" send-file "$ID_B" "$F8"
    "$BIN/twindesk" --root "$RA" clip-send "$ID_B" "smoke-check"
    "$BIN/twindesk" --root "$RA" kvm-move "$ID_B" 12 -8
    "$BIN/twindesk" --root "$RA" kvm-key "$ID_B" KeyA down
    "$BIN/twindesk" --root "$RA" displays || true
    "$BIN/twindesk" --root "$RA" evdev | head -n 4
    "$BIN/twindesk" --root "$RA" discover

    MOUT="$("$BIN/twindesk" --root "$RA" media-start 60)"
    echo "$MOUT"
    MPID="$(echo "$MOUT" | sed -n 's/.*pid=\([0-9]*\).*/\1/p')"
    kill -9 "$MPID"
    sleep 0.15
    "$BIN/twindesk" --root "$RA" status | grep -E 'media|peers|stack'
    "$BIN/twindesk-bridge" --root "$RA" --v3-root "$V3_ROOT" --once
    "$BIN/twindesk-ui" --root "$RA" --v3-root "$V3_ROOT" --once || true
    "$BIN/twindesk-ui" --root "$RA" --tray --once || true

    echo "Node A RSS: $(awk '/VmRSS/{print $2" "$3}' "/proc/$PA/status")"
    "$BIN/twindesk" --root "$RA" shutdown
    "$BIN/twindesk" --root "$RB" shutdown
    wait "$PA" "$PB"
    trap - EXIT
    rm -rf "$RA" "$RB" "$F8"
    echo "SMOKE OK"
    ;;

  release)
    rm -rf "$CARGO_TARGET_DIR/debug"
    cargo build --release --locked --bins
    ls -lh "$CARGO_TARGET_DIR/release/"{twindeskd,twindesk,twindesk-ui,twindesk-sysd,twindesk-media,twindesk-bridge}
    du -ch "$CARGO_TARGET_DIR/release/"{twindeskd,twindesk,twindesk-ui,twindesk-sysd,twindesk-media,twindesk-bridge} | tail -n 1
    ;;

  test)
    cargo test --workspace --locked
    ;;

  lint)
    cargo clippy --workspace --all-targets -- -D warnings
    ;;

  bench)
    cargo run --release --locked -p twindesk-proto --example bench_aead
    ;;

  verify-all)
    BUN_BIN="$(command -v bun 2>/dev/null || echo "$HOME/.bun/bin/bun")"
    [ -x "$BUN_BIN" ] || { echo "bun not found in PATH or ~/.bun/bin/bun" >&2; exit 1; }
    BIN="$(pick_bin_dir)"
    ROOT="/tmp/td4-verify-all"
    rm -rf "$ROOT"
    trap 'kill "${DPID:-}" "${BPID:-}" 2>/dev/null || true; rm -rf "$ROOT"' EXIT INT TERM
    "$BIN/twindeskd" --root "$ROOT" --bind 0.0.0.0:0 --discovery-port 0 >/dev/null 2>&1 &
    DPID=$!
    wait_sock "$ROOT/run/control.sock"
    QR_URL="$("$BIN/twindesk" --root "$ROOT" qr | grep -oE 'twindesk://pair\?[^ ]+')"
    "$BUN_BIN" "$SCRIPT_DIR/scripts/sim-phone.ts" "$QR_URL" "$BIN/twindesk" "$ROOT"
    "$BIN/twindesk-bridge" --root "$ROOT" --v3-root "$V3_ROOT" --bind 127.0.0.1:47888 >/dev/null 2>&1 &
    BPID=$!
    for _ in $(seq 1 30); do curl -sf http://127.0.0.1:47888/__td4__/parity >/dev/null && break; sleep 0.1; done
    "$BUN_BIN" "$SCRIPT_DIR/scripts/verify-ui.ts" http://127.0.0.1:47888/linux/app.html
    "$BUN_BIN" "$SCRIPT_DIR/scripts/verify-features.ts" http://127.0.0.1:47888/linux/app.html "$ROOT"
    "$BIN/twindesk" --root "$ROOT" shutdown >/dev/null
    kill "$BPID" 2>/dev/null || true
    wait "$DPID" 2>/dev/null || true
    trap - EXIT
    rm -rf "$ROOT"
    echo "VERIFY-ALL OK"
    ;;

  clean-tmp)
    rm -rf "$CARGO_TARGET_DIR/debug" /tmp/td4-dev* /tmp/td4-smoke*
    df -h /tmp /home
    ;;

  *)
    echo "Usage: ./dev.sh <dev|dev-pair|dev-bridge [port]|parity|smoke|test|lint|release|bench|clean-tmp>"
    ;;
esac
