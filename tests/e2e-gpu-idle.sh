#!/usr/bin/env bash
# An idle GPU should admit the first long memo without starting a new
# minute-long timer. Threshold 101 % makes every NVML sample count as idle.
# Use a private bus, audio devices and archive as in e2e-daemon.sh.
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh
ST=${1:-${NURVOICE_VOICE_DIR:-$PWD/tests/voice}}   # spoken sentences, see e2e-daemon.sh
ASR_LANGUAGE=''
if [ -f "$ST/e2e.env" ]; then . "$ST/e2e.env"; fi
BIN=${NURVOICE_BIN:-$PWD/target/release}
[ -x "$BIN/nurvoicectl" ] || { echo "missing $BIN/nurvoicectl (cargo build --release -p nurvoice-ipc --bins)"; exit 1; }
WORK=$(mktemp -d /tmp/nurvoice-gpuidle.XXXXXX)
TAG=gpuidle-${WORK##*.}   # unique per run; the device filter matches substrings
SINK=nv_gi_sink_${WORK##*.}
MIC=nv_gi_mic_${WORK##*.}
mods=()
cleanup() {
  rc=$?
  for m in "${mods[@]}"; do pactl unload-module "$m" 2>/dev/null || true; done
  if [ $rc -eq 0 ]; then rm -rf "$WORK"; else echo "logs kept in $WORK"; fi
}
trap cleanup EXIT
mods+=("$(pactl load-module module-null-sink sink_name=$SINK)")
mods+=("$(pactl load-module module-remap-source master=$SINK.monitor source_name=$MIC)")
sleep 0.5
cat > "$WORK/config.toml" <<EOF
mic = "$MIC"
notify = false
sounds = false
tray = false
memo_now_max_secs = 0
snippet_paste = false
gpu_idle_threshold_pct = 101
gpu_min_free_vram_mb = 0
gpu_idle_minutes = 1.0
gpu_poll_secs = 1
# the memo chord of older configs; toggle below presses it
hotkey_snippet = "ctrl+alt+space"
hotkey_memo = "ctrl+alt+shift+space"
EOF
if [ -n "$ASR_LANGUAGE" ]; then echo "language = \"$ASR_LANGUAGE\"" >>"$WORK/config.toml"; fi
export ST BIN WORK SINK TAG
dbus-run-session -- bash <<'INNER'
set -euo pipefail
source "$GUARD"
trap_signals
PIDS=()
trap 'for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; end_jobs; end_bus_helpers' EXIT
fail() { echo "FAIL: $*"; cat "$WORK/daemon.log"; exit 1; }
# nurvoicectl against the daemon whose archive folder is $CTLDIR (the socket follows from it)
CTLDIR=$WORK/data
ctl() { NURVOICE_DATA_DIR="$CTLDIR" "$BIN/nurvoicectl" "$@"; }
note_status() { ctl list 5 | python3 -c 'import json,sys; r=json.load(sys.stdin); print(r[0]["status"] if r else "none")'; }
coproc KBD { "$BIN/fake-kbd" "$TAG"; }
PIDS+=("$KBD_PID")
read -r _ <&"${KBD[0]}"
kbd() { echo "$*" >&"${KBD[1]}"; }
headless_check || exit 1
: >"$WORK/daemon.log"
NURVOICE_DATA_DIR="$WORK/data" NURVOICE_CONFIG="$WORK/config.toml" NURVOICE_DEVICE_FILTER="NurVoice selftest kbd $TAG" \
  NURVOICE_PASTE_NAME="NurVoice selftest paste $TAG" \
  "$BIN/nurvoiced" >"$WORK/daemon.log" 2>&1 &
D=$!
PIDS+=("$D")
for _ in $(seq 900); do grep -q "nurvoiced ready" "$WORK/daemon.log" && break; sleep 0.1; done
grep -q "nurvoiced ready" "$WORK/daemon.log" || fail "daemon not ready"
# A cold start has only the driver's partial history. Give the sampler a
# full window before submitting the first job.
if [ -e /proc/driver/nvidia/version ]; then sleep 61; fi
sleep 0.5
toggle() { kbd down ctrl; kbd down alt; kbd down shift; kbd down space; kbd up space; kbd up shift; kbd up alt; kbd up ctrl; }
toggle; sleep 0.3
pw-play --target "$SINK" "$ST/wav/s09.wav"
sleep 0.3
toggle
t0=$(date +%s)
# The store thread may still be writing the memo. Only measure the GPU
# decision once the control loop has actually received the queued job.
queued() { grep -q 'Memo .* saved .* queued' "$WORK/daemon.log"; }
for _ in $(seq 900); do queued && break; sleep 0.1; done
queued || fail "memo did not reach the queue"
# Check admission, not model load time. A fast child may already be done.
started() {
  ctl status | python3 -c 'import json,sys; s=json.load(sys.stdin); sys.exit(s.get("queued_job_running") is None)' ||
    [ "$(note_status)" = done ]
}
for _ in $(seq 50); do started && break; sleep 0.1; done
started || fail "no immediate start on idle GPU: $(ctl status)"
if [ -e /proc/driver/nvidia/version ]; then
  ctl status | python3 -c 'import json,sys; s=json.load(sys.stdin); assert s.get("last_gpu_util") is not None and not s.get("gpu_wait_reason"), s'
  grep -qx gpu-history /proc/"$D"/task/*/comm || fail "history sampler not active"
fi
echo "PASS: long memo started without waiting 60 s"
for _ in $(seq 60); do [ "$(note_status)" = done ] && break; sleep 1; done
t1=$(date +%s)
[ "$(note_status)" = done ] || fail "note not transcribed after GPU idle period"
echo "PASS: transcribed automatically $((t1 - t0)) s after stop (idle window 60 s)"
ctl list 5 | python3 -c 'import json,sys; print("  text:", json.load(sys.stdin)[0]["text"])'
INNER
