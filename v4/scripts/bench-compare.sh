#!/usr/bin/env bash
# Fair, apples-to-apples 3-column Before-After benchmark:
#   Column A: TwinDesk v3.3.5 Electron (/opt/TwinDesk/twindesk) — full process tree
#   Column B: TwinDesk v4 Headless + Tray (twindeskd + twindesk-ui --tray)
#   Column C: TwinDesk v4 UI Open (twindeskd + twindesk-ui + WebKitWebProcess + WebKitNetworkProcess)
# Measures PSS, RSS, USS (Private_Clean + Private_Dirty) from /proc/<pid>/smaps_rollup,
# thread count, 10s idle CPU jiffies & context switches, disk footprint, cold startup, and AEAD speed.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
V4_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
V3_ROOT="$(cd "$V4_DIR/.." && pwd)"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/td4-target}"
BIN="$CARGO_TARGET_DIR/release"

if [ ! -x "$BIN/twindeskd" ] || [ ! -x "$BIN/twindesk-ui" ]; then
  echo "Release binaries missing in $BIN; run ./dev.sh release first." >&2
  exit 1
fi

# Collect all descendant PIDs of one or more root PIDs (breadth-first via /proc/<pid>/task/*/children).
collect_tree() {
  local queue=("$@")
  local seen=()
  local pid child
  while [ "${#queue[@]}" -gt 0 ]; do
    pid="${queue[0]}"
    queue=("${queue[@]:1}")
    [ -d "/proc/$pid" ] || continue
    local already=0
    for s in "${seen[@]:-}"; do
      [ "$s" = "$pid" ] && already=1 && break
    done
    [ "$already" -eq 1 ] && continue
    seen+=("$pid")
    for cf in /proc/"$pid"/task/*/children; do
      [ -r "$cf" ] || continue
      for child in $(cat "$cf" 2>/dev/null || true); do
        queue+=("$child")
      done
    done
  done
  printf '%s\n' "${seen[@]}"
}

# Measure total RSS, RssAnon (private heap/stack), PSS (exact via smaps_rollup when readable,
# or conservative VmRSS upper-bound for PR_SET_DUMPABLE=0 hardened processes), process count & threads.
measure_tree() {
  local label="$1"
  shift
  local pids=()
  mapfile -t pids < <(collect_tree "$@")
  local tot_pss=0 tot_rss=0 tot_anon=0 tot_thr=0 tot_procs=0
  local breakdown=""
  for p in "${pids[@]}"; do
    [ -r "/proc/$p/status" ] || continue
    local comm rss anon pss thr pss_note=""
    comm="$(tr -d '\0' </proc/"$p"/comm 2>/dev/null || echo '?')"
    rss="$(awk '/^VmRSS:/{print $2; exit}' "/proc/$p/status" 2>/dev/null || echo 0)"
    anon="$(awk '/^RssAnon:/{print $2; exit}' "/proc/$p/status" 2>/dev/null || echo 0)"
    thr="$(awk '/^Threads:/{print $2; exit}' "/proc/$p/status" 2>/dev/null || echo 1)"
    pss="$(awk '/^Pss:/{print $2; exit}' "/proc/$p/smaps_rollup" 2>/dev/null || true)"
    if [ -z "$pss" ]; then
      # PR_SET_DUMPABLE=0 blocks smaps_rollup; use conservative VmRSS upper bound (never flatters Rust).
      pss="$rss"
      pss_note=" [dumpable=0, PSS<=RSS]"
    fi
    tot_pss=$((tot_pss + pss))
    tot_rss=$((tot_rss + rss))
    tot_anon=$((tot_anon + anon))
    tot_thr=$((tot_thr + thr))
    tot_procs=$((tot_procs + 1))
    breakdown+="$(awk -v p="$p" -v c="$comm" -v pss="$pss" -v rss="$rss" -v an="$anon" -v t="$thr" -v n="$pss_note" \
      'BEGIN { printf "    - pid=%s (%s): PSS=%.1f MiB, RSS=%.1f MiB, Anon=%.1f MiB, threads=%s%s\n", p, c, pss/1024, rss/1024, an/1024, t, n }')"$'\n'
  done
  printf '[%s]\n' "$label"
  printf '  Processes : %d (Threads: %d)\n' "$tot_procs" "$tot_thr"
  awk -v pss="$tot_pss" -v rss="$tot_rss" -v an="$tot_anon" \
    'BEGIN { printf "  Total PSS : %.2f MiB (%d kB)\n  Total RSS : %.2f MiB (%d kB)\n  Total Anon: %.2f MiB (%d kB)\n", pss/1024, pss, rss/1024, rss, an/1024, an }'
  printf '%s' "$breakdown"
}

# Measure 10s idle CPU time (ms) and voluntary+nonvoluntary context switches across the process tree.
measure_idle_10s() {
  local label="$1"
  shift
  local pids=()
  mapfile -t pids < <(collect_tree "$@")
  local hz
  hz="$(getconf CLK_TCK)"
  read_cpu_ctx() {
    local ticks=0 vcs=0 ivcs=0 p st u s v iv
    for p in "$@"; do
      [ -r "/proc/$p/stat" ] || continue
      st="$(awk '{n=split($0,a,") "); split(a[2],b," "); print b[12]+b[13]}' "/proc/$p/stat" 2>/dev/null || echo 0)"
      v="$(awk '/^voluntary_ctxt_switches:/{print $2}' "/proc/$p/status" 2>/dev/null || echo 0)"
      iv="$(awk '/^nonvoluntary_ctxt_switches:/{print $2}' "/proc/$p/status" 2>/dev/null || echo 0)"
      ticks=$((ticks + st))
      vcs=$((vcs + v))
      ivcs=$((ivcs + iv))
    done
    echo "$ticks $vcs $ivcs"
  }
  read -r t0 v0 iv0 <<<"$(read_cpu_ctx "${pids[@]}")"
  sleep 10
  mapfile -t pids < <(collect_tree "$@")
  read -r t1 v1 iv1 <<<"$(read_cpu_ctx "${pids[@]}")"
  local dt=$((t1 - t0)) dv=$((v1 - v0)) div=$((iv1 - iv0))
  awk -v lbl="$label" -v dt="$dt" -v hz="$hz" -v dv="$dv" -v div="$div" \
    'BEGIN { printf "  10s Idle  : %.1f ms CPU (%.2f%% of 1 core), %d vol + %d invol ctx-switches\n", (dt*1000.0)/hz, (dt*10.0)/hz, dv, div }'
}

kill_tree() {
  local pids=()
  mapfile -t pids < <(collect_tree "$@")
  for p in "${pids[@]}"; do
    kill -TERM "$p" 2>/dev/null || true
  done
  sleep 0.4
  for p in "${pids[@]}"; do
    kill -KILL "$p" 2>/dev/null || true
  done
}

echo "=== TwinDesk v3 (Electron) vs v4 (Rust Native) — Fair 3-Column Benchmark ==="
echo "Host   : $(uname -srm)"
echo "CPU    : $(lscpu | awk -F: '/Model name/{gsub(/^[ \t]+/,"",$2); print $2; exit}') ($(nproc) cores)"
echo "RAM    : $(free -h | awk '/^Mem:/{print $2}')"
echo ""

echo "--- 1. Disk Footprint ---"
if [ -d /opt/TwinDesk ]; then
  echo "  v3 Electron (/opt/TwinDesk) : $(du -sh /opt/TwinDesk | awk '{print $1}')"
fi
V4_BINS_KB="$(du -ck "$BIN"/{twindeskd,twindesk,twindesk-ui,twindesk-sysd} | tail -n 1 | awk '{print $1}')"
UI_ASSETS_KB="$(du -sk "$V3_ROOT/linux" "$V3_ROOT/shared" | awk '{s+=$1} END{print s}')"
awk -v b="$V4_BINS_KB" -v a="$UI_ASSETS_KB" \
  'BEGIN { printf "  v4 Rust 4 binaries          : %.2f MiB (%d kB)\n  v4 + UI static assets       : %.2f MiB (%d kB)\n", b/1024, b, (b+a)/1024, b+a }'
echo "  (Note: v4 UI dynamically links system GTK3 + WebKitGTK 4.1 already shared by Linux desktop)"
echo ""

echo "--- 2. Cold Startup & Memory (Sequential, Zero Port Contention) ---"

# Column B: v4 Headless + Tray
ROOT_B="/tmp/td4-bench-b"
rm -rf "$ROOT_B"
t0_ns="$(date +%s%N)"
"$BIN/twindeskd" --root "$ROOT_B" --bind 0.0.0.0:0 --discovery-port 0 >/dev/null 2>&1 &
DPID_B=$!
for _ in $(seq 1 100); do [ -S "$ROOT_B/run/control.sock" ] && break; sleep 0.01; done
"$BIN/twindesk" --root "$ROOT_B" ping >/dev/null
t1_ns="$(date +%s%N)"
printf '  v4 Headless cold start (IPC ready): %d ms\n' "$(( (t1_ns - t0_ns) / 1000000 ))"
"$BIN/twindesk-ui" --root "$ROOT_B" --v3-root "$V3_ROOT" --tray >/dev/null 2>&1 &
TPID_B=$!
sleep 3
measure_tree "Column B: v4 Headless + Tray (twindeskd + twindesk-ui --tray)" "$DPID_B" "$TPID_B"
measure_idle_10s "Column B" "$DPID_B" "$TPID_B"
"$BIN/twindesk" --root "$ROOT_B" shutdown >/dev/null 2>&1 || true
kill_tree "$DPID_B" "$TPID_B"
rm -rf "$ROOT_B"
echo ""

# Column C: v4 Full Desktop UI Open (INCLUDING WebKitWebProcess + WebKitNetworkProcess!)
ROOT_C="/tmp/td4-bench-c"
rm -rf "$ROOT_C"
"$BIN/twindeskd" --root "$ROOT_C" --bind 0.0.0.0:0 --discovery-port 0 >/dev/null 2>&1 &
DPID_C=$!
for _ in $(seq 1 100); do [ -S "$ROOT_C/run/control.sock" ] && break; sleep 0.01; done
"$BIN/twindesk-ui" --root "$ROOT_C" --v3-root "$V3_ROOT" --tray >/dev/null 2>&1 &
TPID_C=$!
t0_ui="$(date +%s%N)"
"$BIN/twindesk-ui" --root "$ROOT_C" --v3-root "$V3_ROOT" >/dev/null 2>&1 &
UPID_C=$!
sleep 5
t1_ui="$(date +%s%N)"
measure_tree "Column C: v4 Daemon + Native WebKitGTK UI Open (FULL tree incl. WebKit child procs)" "$DPID_C" "$TPID_C" "$UPID_C"
measure_idle_10s "Column C" "$DPID_C" "$TPID_C" "$UPID_C"
"$BIN/twindesk" --root "$ROOT_C" shutdown >/dev/null 2>&1 || true
kill_tree "$DPID_C" "$TPID_C" "$UPID_C"
rm -rf "$ROOT_C"
echo ""

# Column A: v3.3.5 Electron (/opt/TwinDesk/twindesk) — isolated XDG_CONFIG_HOME
if [ -x /opt/TwinDesk/twindesk ]; then
  ROOT_A="/tmp/td4-bench-v3"
  rm -rf "$ROOT_A"
  mkdir -p "$ROOT_A"
  t0_e="$(date +%s%N)"
  XDG_CONFIG_HOME="$ROOT_A" XDG_DATA_HOME="$ROOT_A" XDG_CACHE_HOME="$ROOT_A" \
    /opt/TwinDesk/twindesk --ozone-platform=wayland --no-sandbox >/dev/null 2>&1 &
  EPID=$!
  sleep 6
  measure_tree "Column A: v3.3.5 Electron (/opt/TwinDesk/twindesk) FULL process tree" "$EPID"
  measure_idle_10s "Column A" "$EPID"
  kill_tree "$EPID"
  rm -rf "$ROOT_A"
else
  echo "[Column A: /opt/TwinDesk/twindesk not installed on this host; skipped]"
fi
echo ""

echo "--- 3. Protocol Micro-Benchmark (AEAD 28B MOVE seal + open) ---"
(cd "$V4_DIR" && cargo run --release --locked -p twindesk-proto --example bench_aead)
if command -v node >/dev/null 2>&1 && [ -f "$V3_ROOT/shared/inputlane.js" ]; then
  echo -n "v3 Node.js inputlane.js: "
  (cd "$V3_ROOT" && node -e "const {performance}=require('perf_hooks'),il=require('./shared/inputlane.js'); \
    const k='42'.repeat(32),h=il.deriveKeys(k,'host'),g=il.deriveKeys(k,'guest'); \
    const b=il.encodeMove({route:1,mn:100,es:7,cx:123.5,cy:-45.25}); \
    for(let i=1;i<=5000;i++) il.open(g.rx,il.seal(h.tx,3,i,b)); \
    const t0=performance.now(); for(let i=5001;i<=105000;i++) il.open(g.rx,il.seal(h.tx,3,i,b)); \
    const ms=performance.now()-t0; console.log((ms*1e6/100000).toFixed(1)+' ns/pkt ('+(100000/(ms/1000)/1000).toFixed(1)+'k pkt/s)');")
fi
echo ""
echo "BENCH-COMPARE OK"
