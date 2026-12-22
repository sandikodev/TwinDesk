#!/usr/bin/env bash
# TwinDesk v4 developer, smoke, E2E, and benchmark runner.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
V3_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/td4-target}"
export RUST_LOG="${RUST_LOG:-info,twindeskd=debug}"

cd "$SCRIPT_DIR"

pick_bin_dir() {
  if [ -x "$CARGO_TARGET_DIR/release/twindeskd" ] && [ -x "$CARGO_TARGET_DIR/release/twindesk-ui" ]; then
    echo "$CARGO_TARGET_DIR/release"
  else
    CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 cargo build --bins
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
      echo -e "\033[33m[WARN]\033[0m Port 47800/47801 is already held by another process (likely Electron /opt/TwinDesk/twindesk)!"
      echo -e "       Close TwinDesk v3 first so LAN discovery and smartphone QR pairing hit Rust twindeskd directly."
    fi
    "$BIN/twindeskd" --root "$ROOT" --bind 0.0.0.0:47800 &
    DPID=$!
    wait_sock "$ROOT/run/control.sock"
    "$BIN/twindesk" --root "$ROOT" status
    "$BIN/twindesk-ui" --root "$ROOT" --v3-root "$V3_ROOT" --tray &
    TPID=$!
    echo "Opening native GTK3 + WebKitGTK TwinDesk window (in-process authenticated adapter, 0 Electron; pass --fresh to wipe pairing)..."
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
    "$BIN/twindesk-ui" --root "$ROOT" --v3-root "$V3_ROOT" --dev-http "127.0.0.1:${PORT}" || true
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
    "$BIN/twindesk" --root "$RA" status | grep -E 'peers|stack'
    "$BIN/twindesk-ui" --root "$RA" --v3-root "$V3_ROOT" --dev-http 127.0.0.1:0 --once
    "$BIN/twindesk-ui" --root "$RA" --v3-root "$V3_ROOT" --once || true
    "$BIN/twindesk-ui" --root "$RA" --tray --once || true
    "$BIN/twindesk" --root "$RA" disconnect "$ID_B"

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
    ls -lh "$CARGO_TARGET_DIR/release/"{twindeskd,twindesk,twindesk-ui,twindesk-sysd}
    du -ch "$CARGO_TARGET_DIR/release/"{twindeskd,twindesk,twindesk-ui,twindesk-sysd} | tail -n 1
    ;;

  test)
    CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 cargo test --workspace --locked
    ;;

  lint)
    CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 cargo clippy --workspace --all-targets --locked -- -D warnings
    ;;

  bench)
    cargo run --release --locked -p twindesk-proto --example bench_aead
    ;;

  bench-compare)
    "$SCRIPT_DIR/scripts/bench-compare.sh"
    ;;

  verify-all)
    BUN_BIN="$(command -v bun 2>/dev/null || echo "$HOME/.bun/bin/bun")"
    [ -x "$BUN_BIN" ] || { echo "bun not found in PATH or ~/.bun/bin/bun" >&2; exit 1; }
    BIN="$(pick_bin_dir)"
    ROOT="/tmp/td4-verify-all"
    READY_FILE="/tmp/td4-verify-ready"
    rm -rf "$ROOT" "$READY_FILE"
    trap 'kill "${DPID:-}" "${UPID:-}" 2>/dev/null || true; rm -rf "$ROOT" "$READY_FILE"' EXIT INT TERM
    "$BIN/twindeskd" --root "$ROOT" --bind 0.0.0.0:0 --discovery-port 0 >/dev/null 2>&1 &
    DPID=$!
    wait_sock "$ROOT/run/control.sock"
    QR_URL="$("$BIN/twindesk" --root "$ROOT" qr | grep -oE 'twindesk://pair\?[^ ]+')"
    "$BUN_BIN" "$SCRIPT_DIR/scripts/sim-phone.ts" "$QR_URL" "$BIN/twindesk" "$ROOT"
    "$BIN/twindesk-ui" --root "$ROOT" --v3-root "$V3_ROOT" --dev-http 127.0.0.1:47888 --print-url >"$READY_FILE" 2>/dev/null &
    UPID=$!
    UI_URL=""
    for _ in $(seq 1 40); do
      if grep -q '^READY ' "$READY_FILE" 2>/dev/null; then
        UI_URL="$(awk '/^READY /{print $2; exit}' "$READY_FILE")"
        break
      fi
      sleep 0.1
    done
    [ -n "$UI_URL" ] || { echo "Timed out waiting for twindesk-ui --dev-http READY line" >&2; exit 1; }
    "$BUN_BIN" "$SCRIPT_DIR/scripts/verify-ui.ts" "$UI_URL"
    "$BUN_BIN" "$SCRIPT_DIR/scripts/verify-features.ts" "$UI_URL" "$ROOT"
    "$BIN/twindesk" --root "$ROOT" shutdown >/dev/null
    kill "$UPID" 2>/dev/null || true
    wait "$DPID" 2>/dev/null || true
    trap - EXIT
    rm -rf "$ROOT" "$READY_FILE"
    echo "VERIFY-ALL OK"
    ;;

  clean-tmp)
    rm -rf "$CARGO_TARGET_DIR/debug" /tmp/td4-dev* /tmp/td4-smoke* /tmp/td4-verify*
    df -h /tmp /home
    ;;

  *)
    echo "Usage: ./dev.sh <dev|dev-pair|dev-bridge [port]|parity|smoke|test|lint|release|bench|verify-all|clean-tmp>"
    ;;
esac
