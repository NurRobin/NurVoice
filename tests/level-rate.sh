#!/usr/bin/env bash
# How often the live level moves while a gespräch hears speech, measured in an
# invisible nested KWin on null sinks (no real microphone, desktop or daemon):
#  - the pill: surface commits per second of the daemon's Wayland connection
#    (WAYLAND_DEBUG), each one a new picture of the meter
#  - the app's level track: Levels events per second on `nurvoicectl events levels`
#  - the daemon's wakeups per second over the same window (tests/perf.py)
# The pill has to draw at least PILL_MIN_FPS (default 12) pictures a second
# while speech plays; fewer reads as a choppy meter.
# Usage: tests/level-rate.sh            (BIN=... for another build's target/release)
# Needs: cargo build --release -p nurvoiced --bins && cargo build --release -p nurvoice-ipc --bin nurvoicectl
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh PERF=$PWD/tests/perf.py
ROOT=$PWD
BIN=${BIN:-$ROOT/target/release}
SECS=${SECS:-10}
PILL_MIN_FPS=${PILL_MIN_FPS:-12}
WORK=$(mktemp -d /tmp/nurvoice-lrate.XXXXXX)
TAG=lrate-${WORK##*.}
SINK=nv_lrate_sink_${WORK##*.}
MIC=nv_lrate_mic_${WORK##*.}
DESK=nv_lrate_desk_${WORK##*.}
for b in nurvoiced nurvoicectl asr-stub; do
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
mic_denoise = false
mic_gain_db = 0
gpu_idle_threshold_pct = 0
memo_now_max_secs = 0
EOF

export ROOT BIN WORK SINK DESK TAG SECS PILL_MIN_FPS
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
source "$ROOT/tests/perf-lib.sh"
fail() { echo "FAIL: $*"; echo "--- daemon log (no Wayland lines) ---"; grep -v -E '^\[ *[0-9]' "$WORK/daemon.log" | tail -40; exit 1; }

nested_kwin 800 600
WAYLAND_DEBUG=client RUST_LOG=info,nurvoice_platform::linux::overlay=debug NURVOICE_ASR_BIN="$BIN/asr-stub" \
  NURVOICE_SOUND_SINK="$DESK" test_daemon "$WORK/config.toml" || fail "daemon did not start"

# speech on the microphone the whole time, in a loop
( while :; do for f in "$ROOT"/tests/voice/wav/s0*.wav; do pw-play --target "$SINK" "$f"; done; done ) &
PLAY=$!
PIDS+=("$PLAY")
ctl events levels >"$WORK/levels.jsonl" &
PIDS+=("$!")
ctl meeting-start desktop >/dev/null || fail "meeting-start"
for _ in $(seq 50); do grep -q "overlay: memo" "$WORK/daemon.log" && break; sleep 0.1; done
grep -q "overlay: memo" "$WORK/daemon.log" || fail "no pill for the gespräch"
sleep 2

commits() { grep -c -E 'wl_surface[@#][0-9]+\.commit' "$WORK/daemon.log" || true; }
c0=$(commits); l0=$(grep -c '"Levels"' "$WORK/levels.jsonl" || true)
measure "$D" "$SECS" daemon >"$WORK/measure.txt"
c1=$(commits); l1=$(grep -c '"Levels"' "$WORK/levels.jsonl" || true)
ctl meeting-stop >/dev/null || true

fps=$(python3 -c 'import sys; print(round((int(sys.argv[2]) - int(sys.argv[1])) / float(sys.argv[3]), 1))' "$c0" "$c1" "$SECS")
lps=$(python3 -c 'import sys; print(round((int(sys.argv[2]) - int(sys.argv[1])) / float(sys.argv[3]), 1))' "$l0" "$l1" "$SECS")
echo "pill: $fps pictures/s; level events: $lps/s; $(head -1 "$WORK/measure.txt" | tr -s ' ')"
python3 -c 'import sys; sys.exit(0 if float(sys.argv[1]) >= float(sys.argv[2]) else 1)' "$fps" "$PILL_MIN_FPS" \
  || fail "the pill draws $fps pictures a second while speech plays, at least $PILL_MIN_FPS wanted"
echo "PASS: the pill's meter moves $fps times a second while speech plays (at least $PILL_MIN_FPS)"
INNER
