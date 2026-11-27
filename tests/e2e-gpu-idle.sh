#!/usr/bin/env bash
# Automatic queue path: a long note stays queued until the GPU has
# been below the threshold for gpu_idle_minutes, then it is transcribed without
# any request. Threshold 101 % makes every NVML sample count as idle, so the
# test measures the wait itself. Same isolation as e2e-daemon.sh.
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh
ST=${1:-${NURVOICE_VOICE_DIR:-$PWD/tests/voice}}   # spoken sentences, see e2e-daemon.sh
ASR_LANGUAGE=''
if [ -f "$ST/e2e.env" ]; then . "$ST/e2e.env"; fi
BIN=$PWD/target/release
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
dbus = true
memo_now_max_secs = 0
snippet_paste = false
gpu_idle_threshold_pct = 101
gpu_min_free_vram_mb = 0
gpu_idle_minutes = 0.25   # 15 s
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
BUS=(busctl --user --json=short call org.nurrobin.NurVoice /org/nurrobin/NurVoice org.nurrobin.NurVoice1)
note_status() { "${BUS[@]}" List u 5 | python3 -c 'import json,sys; r=json.loads(json.load(sys.stdin)["data"][0]); print(r[0]["status"] if r else "none")'; }
coproc KBD { "$BIN/fake-kbd" "$TAG"; }
PIDS+=("$KBD_PID")
read -r _ <&"${KBD[0]}"
kbd() { echo "$*" >&"${KBD[1]}"; }
headless_check || exit 1
NURVOICE_DATA_DIR="$WORK/data" NURVOICE_CONFIG="$WORK/config.toml" NURVOICE_DEVICE_FILTER="NurVoice selftest kbd $TAG" \
  "$BIN/nurvoiced" >"$WORK/daemon.log" 2>&1 &
D=$!
PIDS+=("$D")
for _ in $(seq 300); do grep -q "nurvoiced ready" "$WORK/daemon.log" && break; sleep 0.1; done
sleep 0.5
toggle() { kbd down ctrl; kbd down alt; kbd down shift; kbd down space; kbd up space; kbd up shift; kbd up alt; kbd up ctrl; }
toggle; sleep 0.3
pw-play --target "$SINK" "$ST/wav/s09.wav"
sleep 0.3
toggle
t0=$(date +%s)
sleep 5
[ "$(note_status)" = queued ] || fail "note should still wait (status $(note_status))"
echo "PASS: note queued 5 s after stop"
for _ in $(seq 60); do [ "$(note_status)" = done ] && break; sleep 1; done
t1=$(date +%s)
[ "$(note_status)" = done ] || fail "note not transcribed after GPU idle period"
echo "PASS: transcribed automatically $((t1 - t0)) s after stop (idle period 15 s)"
"${BUS[@]}" List u 5 | python3 -c 'import json,sys; print("  text:", json.loads(json.load(sys.stdin)["data"][0])[0]["text"])'
INNER
