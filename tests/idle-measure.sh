#!/usr/bin/env bash
# Idle cost of nurvoiced: CPU over 10 minutes via pidstat,
# wakeups via context switches, VRAM via nvidia-smi. Runs without touching the
# desktop: private D-Bus, virtual test keyboard, virtual mic, temp archive.
# Usage: tests/idle-measure.sh [minutes]   (default 10)
#        tests/idle-measure.sh --gateway PID   (running gateway, 30 seconds)
#   NURVOICE_BIN=dir: measure the programs in dir instead of target/release
#   NURVOICE_IDLE_CPU=1: disable GPU transcription and history collection.
#   NURVOICE_IDLE_AI=1: with AI notes switched on (the ai-stub program as the
#   provider, so nothing is contacted); the "ai" thread must not wake either.
#   NURVOICE_IDLE_TRAY=1: the tray symbol registered with a stand-in tray host
#   (BIN/examples/sni-watcher); =0: tray = false. Unset: the symbol waits for
#   a host that never comes. The "tray" thread must not wake in any case.
set -euo pipefail
if [ "${1:-}" = --gateway ]; then
  [[ ${2:-} =~ ^[0-9]+$ ]]
  pid=$2
  snapshot() {
    awk '/^Pid:/ {pid=$2} /ctxt_switches/ {print pid, $1, $2}' /proc/"$pid"/task/*/status
  }
  before=$(snapshot)
  sleep 30
  after=$(snapshot)
  if [ "$before" != "$after" ]; then
    diff -u <(printf '%s\n' "$before") <(printf '%s\n' "$after") || true
    exit 1
  fi
  echo "Gateway: 0 context switches over 30 s (all threads)"
  exit 0
fi
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh
MIN=${1:-10}
BIN=${NURVOICE_BIN:-$PWD/target/release}
WORK=$(mktemp -d /tmp/nurvoice-idle.XXXXXX)
# test keyboard unique per run (the device filter matches substrings; the suffix has a fixed length)
TAG=idle-${WORK##*.}
export BIN WORK MIN TAG
printf 'notify = false\nsnippet_paste = false\nmic = "nv_idle_does_not_exist"\n' > "$WORK/config.toml"
if [ "${NURVOICE_IDLE_CPU:-}" = 1 ]; then
  printf 'use_gpu = false\n' >> "$WORK/config.toml"
fi
if [ "${NURVOICE_IDLE_TRAY:-}" = 0 ]; then
  printf 'tray = false\n' >> "$WORK/config.toml"
fi
if [ "${NURVOICE_IDLE_AI:-}" = 1 ]; then
  printf '[ai]\nenabled = true\nprovider = "program"\ncommand = "%s/ai-stub"\ntitle_model = "haiku"\n' "$BIN" >> "$WORK/config.toml"
fi

dbus-run-session -- bash <<'INNER'
set -euo pipefail
source "$GUARD"
trap_signals
PIDS=()
trap 'for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; end_jobs; end_bus_helpers' EXIT
if [ "${NURVOICE_IDLE_TRAY:-}" = 1 ]; then
  "$BIN/examples/sni-watcher" >"$WORK/watcher.log" 2>&1 &
  PIDS+=("$!")
  sleep 0.5
fi
coproc KBD { "$BIN/fake-kbd" "$TAG"; }
PIDS+=("$KBD_PID")
read -r _ <&"${KBD[0]}"
# a sound output (that does not exist) so the sound thread runs as at home
RUST_LOG=info,nurvoice_gpu::linux=debug NURVOICE_DATA_DIR="$WORK/data" NURVOICE_CONFIG="$WORK/config.toml" NURVOICE_DEVICE_FILTER="NurVoice selftest kbd $TAG" \
  NURVOICE_PASTE_NAME="NurVoice selftest paste $TAG" NURVOICE_SOUND_SINK=nv_idle_no_such_sink "$BIN/nurvoiced" >"$WORK/daemon.log" 2>&1 &
D=$!
PIDS+=("$D")
for _ in $(seq 900); do grep -qs 'nurvoiced ready' "$WORK/daemon.log" && break; sleep 0.1; done
sleep 15
grep -q "grabbed" "$WORK/daemon.log" || { cat "$WORK/daemon.log"; exit 1; }
if [ "${NURVOICE_IDLE_TRAY:-}" = 1 ]; then
  grep -q "^registered" "$WORK/watcher.log" || { cat "$WORK/watcher.log" "$WORK/daemon.log"; echo "tray symbol not registered"; exit 1; }
  echo "tray symbol: $(grep '^registered' "$WORK/watcher.log")"
fi
if [ "${NURVOICE_IDLE_AI:-}" = 1 ]; then
  grep -q "AI notes on" "$WORK/daemon.log" || { cat "$WORK/daemon.log"; echo "AI worker not running"; exit 1; }
  echo "AI notes on: $(grep -l '^ai$' /proc/$D/task/*/comm | wc -l) thread named ai"
fi
ctx() { awk '/ctxt_switches/ {s+=$2} END {print s}' /proc/$D/task/*/status; }
history_wakes() {
  for t in /proc/$D/task/*; do
    if grep -qx gpu-history "$t/comm"; then
      awk '$1 == "voluntary_ctxt_switches:" {print $2}' "$t/status"
      return
    fi
  done
  echo 0
}
snap() { for t in /proc/$D/task/*; do echo "$(cat $t/comm) $(awk '/ctxt_switches/ {s+=$2} END {print s}' $t/status)"; done | sort; }
snap > "$WORK/threads0"
refreshes() { grep -c 'GPU history refresh' "$WORK/daemon.log" || true; }
r0=$(refreshes); h0=$(history_wakes); c0=$(ctx); t0=$(date +%s)
pidstat -u -p "$D" 60 "$MIN" > "$WORK/pidstat.txt"
r1=$(refreshes); h1=$(history_wakes); c1=$(ctx); t1=$(date +%s)
snap > "$WORK/threads1"
echo "GPU history refreshes over $((t1 - t0)) s: $((r1 - r0))"
echo "GPU history voluntary switches over $((t1 - t0)) s: $((h1 - h0))"
echo "context switches per thread:"; join "$WORK/threads0" "$WORK/threads1" 2>/dev/null | awk '{printf "  %-16s %d\n", $1, $3-$2}' || paste "$WORK/threads0" "$WORK/threads1"
echo "threads: $(ls /proc/$D/task | wc -l)"
echo "RSS: $(awk '/VmRSS/ {print $2, $3}' /proc/$D/status)"
echo "context switches over $((t1 - t0)) s: $((c1 - c0)) (all threads)"
echo "pidstat:"; cat "$WORK/pidstat.txt"
echo "VRAM by nurvoiced:"; nvidia-smi --query-compute-apps=pid,process_name,used_memory --format=csv,noheader | grep nurvoiced || echo "  none"
echo "child processes: $(pgrep -P "$D" | wc -l)"
INNER
rm -rf "$WORK"
