#!/usr/bin/env bash
# Starts and stops a gespräch (ctrl+meta+alt+space tapped) N times in a row, the
# way step 7c of e2e-daemon.sh does it, with changing gaps and desktop sound in
# between, because a stop tap once went missing there. Headless like the other tests: private D-Bus, nested KWin
# for the pill, null sinks, virtual test keyboard; transcription is the protocol
# stub, so no model and no GPU.
# Usage: tests/meeting-stress.sh [rounds]   (default 30)
# Needs: cargo build --release -p nurvoiced -p nurvoice-ipc --bins
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh
ROOT=$PWD
BIN=$ROOT/target/release
[ -x "$BIN/nurvoicectl" ] || { echo "missing $BIN/nurvoicectl (cargo build --release -p nurvoice-ipc --bins)"; exit 1; }
ROUNDS=${1:-30}
WORK=$(mktemp -d /tmp/nurvoice-stress.XXXXXX)
TAG=stress-${WORK##*.}   # unique per run; the device filter matches substrings
SINK=nv_stress_sink_${WORK##*.}
MIC=nv_stress_mic_${WORK##*.}
DESK=nv_stress_desk_${WORK##*.}
for b in nurvoiced fake-kbd asr-stub; do
  [ -x "$BIN/$b" ] || { echo "missing $BIN/$b (see Needs: above)"; exit 1; }
done

mods=()
cleanup() {
  rc=$?
  for m in "${mods[@]}"; do pactl unload-module "$m" 2>/dev/null || true; done
  if [ $rc -eq 0 ]; then rm -rf "$WORK"; else echo "logs kept in $WORK"; fi
}
trap cleanup EXIT
mods+=("$(pactl load-module module-null-sink sink_name=$SINK)")
mods+=("$(pactl load-module module-remap-source master=$SINK.monitor source_name=$MIC)")
mods+=("$(pactl load-module module-null-sink sink_name=$DESK)")
sleep 0.5

cat >"$WORK/config.toml" <<EOF
mic = "$MIC"
meeting_sink = "$DESK"
notify = false
snippet_paste = false
gpu_idle_threshold_pct = 0
memo_now_max_secs = 0
EOF

# 1.2 s of a 440 Hz tone for the desktop sink
python3 -I - "$WORK/tone.wav" <<'PY'
import math, struct, sys, wave
rate = 48000
w = wave.open(sys.argv[1], "wb"); w.setnchannels(1); w.setsampwidth(2); w.setframerate(rate)
w.writeframes(b"".join(struct.pack("<h", int(8000 * math.sin(2 * math.pi * 440 * i / rate))) for i in range(int(rate * 1.2))))
PY

export ROOT BIN WORK SINK DESK ROUNDS TAG
dbus-run-session -- bash <<'INNER'
set -euo pipefail
source "$GUARD"
trap_signals
PIDS=()
teardown() {
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done
  sleep 0.3
  for p in "${PIDS[@]}"; do kill -9 "$p" 2>/dev/null || true; done
  end_jobs
  end_bus_helpers
}
trap teardown EXIT
threads() {
  for t in /proc/"$D"/task/*; do echo "$(cat "$t/comm") $(cat "$t/wchan" 2>/dev/null) $(awk '{print $3}' "$t/stat")"; done
}
fail() { echo "FAIL: $*"; echo "--- threads ---"; threads || true; echo "--- daemon log ---"; tail -n 60 "$WORK/daemon.log"; exit 1; }
pass() { echo "PASS: $*"; }
# nurvoicectl against the daemon whose archive folder is $CTLDIR (the socket follows from it)
CTLDIR=$WORK/data
ctl() { NURVOICE_DATA_DIR="$CTLDIR" "$BIN/nurvoicectl" "$@"; }
status() { ctl status | python3 -c 'import json,sys; print(str(json.load(sys.stdin)[sys.argv[1]]).lower())' "$1"; }
wait_status() {
  for _ in $(seq 40); do [ "$(status meeting_recording)" = "$1" ] && return 0; sleep 0.05; done
  return 1
}

kwin_wayland --virtual --no-lockscreen --socket nv-stress-$$ --width 800 --height 600 >"$WORK/kwin.log" 2>&1 &
PIDS+=("$!")
for _ in $(seq 300); do [ -S "$XDG_RUNTIME_DIR/nv-stress-$$" ] && break; sleep 0.1; done
sleep 1
export WAYLAND_DISPLAY=nv-stress-$$ DISPLAY=

coproc KBD { "$BIN/fake-kbd" "$TAG"; }
PIDS+=("$KBD_PID")
read -r _ <&"${KBD[0]}"
kbd() { echo "$*" >&"${KBD[1]}"; }

RUST_LOG=info,nurvoiced=debug,nurvoice_platform::linux::overlay=debug NURVOICE_ASR_BIN="$BIN/asr-stub" \
  NURVOICE_DATA_DIR="$WORK/data" NURVOICE_CONFIG="$WORK/config.toml" NURVOICE_DEVICE_FILTER="NurVoice selftest kbd $TAG" \
  "$BIN/nurvoiced" >"$WORK/daemon.log" 2>&1 &
D=$!
PIDS+=("$D")
# a busy disk can hold the archive setup for seconds
for _ in $(seq 300); do grep -q "nurvoiced ready" "$WORK/daemon.log" && break; sleep 0.1; done
grep -q "nurvoiced ready" "$WORK/daemon.log" || fail "daemon did not start"
sleep 0.3
kbd "grabbed?"; read -r g <&"${KBD[0]}"; [ "$g" = grabbed ] || fail "test keyboard not grabbed"

std_down() { kbd down ctrl; kbd down meta; }
std_up() { kbd up meta; kbd up ctrl; }
gespraech() { std_down; kbd down alt; kbd down space; kbd up space; kbd up alt; std_up; }
for i in $(seq "$ROUNDS"); do
  gespraech
  wait_status true || fail "round $i: gespräch did not start"
  # gaps of 0.1 to 2.5 s, every other round with desktop sound
  if [ $((i % 2)) = 0 ]; then pw-play --target "$DESK" "$WORK/tone.wav"; fi
  sleep "$(python3 -c "print(0.1 + ($i * 0.37) % 2.4)")"
  gespraech
  wait_status false || fail "round $i: gespräch did not stop"
  sleep 0.2
done
# the stop is immediate, the archive write may wait for a busy disk
for _ in $(seq 300); do n=$(grep -c "Meeting .* saved" "$WORK/daemon.log" || true); [ "$n" = "$ROUNDS" ] && break; sleep 0.1; done
[ "$n" = "$ROUNDS" ] || fail "expected $ROUNDS saved gespräche, log has $n"
pass "$ROUNDS gespräche started and stopped by tapping ctrl+meta+alt+space"
INNER
