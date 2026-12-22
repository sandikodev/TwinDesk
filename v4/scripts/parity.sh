#!/usr/bin/env bash
# Scans TwinDesk v3 linux/preload-app.js IPC channels vs v4 twindesk-ui in-process bridge BACKED_METHODS.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
V4_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
PRELOAD="$V4_DIR/../linux/preload-app.js"
BRIDGE="$V4_DIR/bins/twindesk-ui/src/bridge.rs"

if [ ! -f "$PRELOAD" ]; then
  echo "Missing v3 preload file: $PRELOAD" >&2
  exit 1
fi

mapfile -t V3_METHODS < <(grep -oE "call\('[^']+'\)" "$PRELOAD" | sed -E "s/call\('([^']+)'\)/\1/" | sort -u)
mapfile -t V4_METHODS < <(awk '/const BACKED_METHODS/,/\];/' "$BRIDGE" | grep -oE '"[^"]+"' | tr -d '"' | sort -u)

backed=0
missing=()
for m in "${V3_METHODS[@]}"; do
  found=0
  for b in "${V4_METHODS[@]}"; do
    if [ "$m" = "$b" ]; then
      found=1
      break
    fi
  done
  if [ "$found" -eq 1 ]; then
    backed=$((backed + 1))
  else
    missing+=("$m")
  fi
done

total="${#V3_METHODS[@]}"
pct=$((backed * 100 / total))
echo "=== TwinDesk v3 -> v4 IPC Parity Score ==="
echo "  v3 solo preload IPC methods : $total"
echo "  Backed by v4 bridge/daemon  : $backed ($pct%)"
echo "  Remaining v3 methods        : ${#missing[@]}"
echo ""
echo "Backed now:"
printf '  + %s\n' "${V4_METHODS[@]}"
echo ""
echo "First 25 remaining v3 IPC methods (Tier 1-3 backlog):"
printf '  - %s\n' "${missing[@]:0:25}"
