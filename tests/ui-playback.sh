#!/usr/bin/env bash
# The app plays a recording with its own sound output, without pw-play:
#  - a test daemon records a dictation of a 440 Hz tone (virtual microphone
#    fed from a null sink, the protocol stub transcribes)
#  - the app opens it and plays it (NV_OFFEN, NV_SPIELEN) with a PATH that has
#    no pw-play, into a second null sink
#  - that sink's monitor must carry the tone for about as long as the recording
# Invisible: nested KWin, private D-Bus, virtual test keyboard, null sinks.
# Usage: tests/ui-playback.sh
# Needs: cargo build --release -p nurvoiced -p nurvoice-ipc -p nurvoice-ui --bins
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh
BIN=$PWD/target/release
for b in nurvoiced nurvoicectl nurvoice-ui fake-kbd asr-stub; do
  [ -x "$BIN/$b" ] || { echo "missing $BIN/$b (see Needs: above)"; exit 1; }
done
WORK=$(mktemp -d /tmp/nurvoice-play.XXXXXX)
TAG=play-${WORK##*.}
MICSINK=nv_play_micsink_${WORK##*.}
MIC=nv_play_mic_${WORK##*.}
OUTS=nv_play_out_${WORK##*.}
mods=()
cleanup() {
  rc=$?
  for m in "${mods[@]}"; do pactl unload-module "$m" 2>/dev/null || true; done
  if [ $rc -eq 0 ]; then rm -rf "$WORK"; else echo "logs kept in $WORK"; fi
}
trap cleanup EXIT
mods+=("$(pactl load-module module-null-sink sink_name=$MICSINK)")
mods+=("$(pactl load-module module-remap-source master=$MICSINK.monitor source_name=$MIC)")
mods+=("$(pactl load-module module-null-sink sink_name=$OUTS)")
sleep 0.5

cat >"$WORK/config.toml" <<EOF
mic = "$MIC"
notify = false
snippet_paste = false
mic_denoise = false
mic_gain_db = 0
ui_language = "en"
hotkey_snippet = "ctrl+alt+space"
EOF
# 3 s of 440 Hz at -6 dBFS
python3 -I - "$WORK/tone.wav" <<'PY'
import math, struct, sys, wave
rate = 48000
w = wave.open(sys.argv[1], "wb"); w.setnchannels(1); w.setsampwidth(2); w.setframerate(rate)
w.writeframes(b"".join(struct.pack("<h", int(16384 * math.sin(2 * math.pi * 440 * i / rate))) for i in range(3 * rate)))
PY
# every program of /usr/bin except the PipeWire players
mkdir -p "$WORK/path"
for f in /usr/bin/*; do
  case "${f##*/}" in pw-play | pw-cat | pw-record | paplay | aplay) ;; *) ln -s "$f" "$WORK/path/${f##*/}" ;; esac
done
PATH="$WORK/path" bash -c 'command -v pw-play' >/dev/null 2>&1 && { echo "pw-play still on the test PATH"; exit 1; }
export BIN WORK TAG MICSINK OUTS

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
fail() { echo "FAIL: $*"; echo "--- daemon log ---"; cat "$WORK/daemon.log"; echo "--- app log ---"; cat "$WORK/ui.log" 2>/dev/null; exit 1; }
pass() { echo "PASS: $*"; }
SOCK=nv-play-$$
kwin_wayland --virtual --no-lockscreen --socket "$SOCK" --width 1000 --height 700 >"$WORK/kwin.log" 2>&1 &
PIDS+=("$!")
for _ in $(seq 300); do [ -S "$XDG_RUNTIME_DIR/$SOCK" ] && break; sleep 0.1; done
[ -S "$XDG_RUNTIME_DIR/$SOCK" ] || fail "nested KWin did not create its socket"
sleep 1
export WAYLAND_DISPLAY=$SOCK DISPLAY=
coproc KBD { "$BIN/fake-kbd" "$TAG"; }
PIDS+=("$KBD_PID")
read -r _ <&"${KBD[0]}"
kbd() { echo "$*" >&"${KBD[1]}"; }
export NURVOICE_DATA_DIR="$WORK/data" NURVOICE_CONFIG="$WORK/config.toml" NURVOICE_SOCKET="$WORK/nv.sock"
NURVOICE_DEVICE_FILTER="NurVoice selftest kbd $TAG" NURVOICE_ASR_BIN="$BIN/asr-stub" "$BIN/nurvoiced" >"$WORK/daemon.log" 2>&1 &
PIDS+=("$!")
for _ in $(seq 300); do grep -q "nurvoiced ready" "$WORK/daemon.log" && break; sleep 0.1; done
grep -q "nurvoiced ready" "$WORK/daemon.log" || fail "daemon did not start"
sleep 0.3
kbd "grabbed?"; read -r g <&"${KBD[0]}"; [ "$g" = grabbed ] || fail "test keyboard not grabbed"

# 1) a dictation of the tone
kbd down ctrl; kbd down alt; kbd down space
sleep 0.3
pw-play --target "$MICSINK" "$WORK/tone.wav"
kbd up space; kbd up alt; kbd up ctrl
for _ in $(seq 100); do
  row=$("$BIN/nurvoicectl" list 1 | python3 -c 'import json,sys; r=json.load(sys.stdin); print(r[0]["id"], r[0]["duration_ms"]) if r and r[0].get("status") == "done" else None' 2>/dev/null || true)
  [ -n "$row" ] && break
  sleep 0.1
done
[ -n "$row" ] || fail "no recording"
read -r ID MS <<<"$row"
pass "recording $ID of $MS ms in the archive"

# 2) the app plays it with no pw-play on its PATH, into the second null sink
pw-record --target "$OUTS" -P '{ stream.capture.sink=true }' --rate 48000 --channels 1 "$WORK/heard.wav" &
LISTEN=$!
PIDS+=("$LISTEN")
sleep 0.5
PATH="$WORK/path" NURVOICE_SOUND_SINK="$OUTS" NV_ASSISTENT=nie NV_OFFEN="$ID" NV_SPIELEN=1 \
  "$BIN/nurvoice-ui" >"$WORK/ui.log" 2>&1 &
UI=$!
PIDS+=("$UI")
sleep $((MS / 1000 + 4))
kill "$LISTEN"; wait "$LISTEN" 2>/dev/null || true
kill "$UI"; wait "$UI" 2>/dev/null || true
grep -q "^play " "$WORK/ui.log" && fail "the app could not play: $(grep '^play ' "$WORK/ui.log")"
python3 -I - "$WORK/heard.wav" "$MS" <<'PY' || fail "the tone did not reach the output"
import sys, wave
import numpy as np
w = wave.open(sys.argv[1]); rate = w.getframerate()
x = np.frombuffer(w.readframes(w.getnframes()), dtype=np.int16).astype(np.float32) / 32768
win = rate // 50
rms = np.sqrt(np.mean(x[: len(x) // win * win].reshape(-1, win) ** 2, axis=1))
loud = rms > 0.05
secs = loud.sum() / 50
spec = np.abs(np.fft.rfft(x)); f = np.fft.rfftfreq(len(x), 1 / rate)
peak = f[np.argmax(spec)]
print("    heard %.2f s of sound, strongest at %.0f Hz, recording %.2f s" % (secs, peak, int(sys.argv[2]) / 1000))
assert abs(peak - 440) < 15, "not the tone"
assert secs > 2.0, "too short"
PY
pass "the app played the recording without pw-play: the tone came out of the chosen output"
INNER
