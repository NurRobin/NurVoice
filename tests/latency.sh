#!/usr/bin/env bash
# Latency of a schnipsel with a real model: key released -> text in the
# clipboard, per dictation and as median, with a pause before each dictation as
# in everyday use (the GPU clocks down after a second idle). Also the
# load time of the model, PSS of the daemon over the dictations (leak check), PSS
# and VRAM of the transcription child, and the daemon's wakeups in idle after.
# Takes the GPU lock itself (flock /tmp/ml-heavy.lock).
# Invisible: nested KWin for the clipboard, private D-Bus, test keyboard,
# virtual microphone fed from a null sink.
# Usage: tests/latency.sh [dictations]   (default 30)
#   LAT_MODEL=path|catalog-dir   model (default: Whisper turbo q8_0 in the models folder)
#   LAT_CLIP=wav                 what is said (default tests/voice/wav/s04.wav, 6 s English)
#   LAT_PAUSE=s                  pause before each dictation (default 3)
#   LAT_MAX_MS=ms                red when the median is above (default 500)
#   NURVOICE_ASR_VARIANT=cpu|cuda|vulkan, NURVOICE_BIN=dir as for the daemon
#   red as well: PSS of the daemon (after 8 s of rest) grew by more than 2 MB
#   from the 10th dictation on (the first ones fill caches and the allocator's arenas)
# Needs: cargo build --release -p nurvoiced -p nurvoice-ipc --bins and scripts/build-asr.sh
set -euo pipefail
cd "$(dirname "$0")/.."
if [ -z "${NV_LATENCY_LOCKED:-}" ]; then
  exec env NV_LATENCY_LOCKED=1 flock /tmp/ml-heavy.lock "$0" "$@"
fi
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh PERF=$PWD/tests/perf.py LIB=$PWD/tests/perf-lib.sh
export N=${1:-30} BIN=${NURVOICE_BIN:-$PWD/target/release}
models=${XDG_DATA_HOME:-$HOME/.local/share}/nurvoice/models
export LAT_MODEL=${LAT_MODEL:-$models/ggml-large-v3-turbo-q8_0.bin} LAT_CLIP=${LAT_CLIP:-$PWD/tests/voice/wav/s04.wav}
export LAT_PAUSE=${LAT_PAUSE:-3} LAT_MAX_MS=${LAT_MAX_MS:-500}
[ -e "$LAT_MODEL" ] || { echo "no model at $LAT_MODEL"; exit 1; }
for b in nurvoiced nurvoicectl fake-kbd; do
  [ -x "$BIN/$b" ] || { echo "missing $BIN/$b (see Needs: above)"; exit 1; }
done
WORK=$(mktemp -d /tmp/nurvoice-latency.XXXXXX)
export WORK TAG=lat-${WORK##*.} SINK=nv_lat_sink_${WORK##*.} MIC=nv_lat_mic_${WORK##*.}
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
cat >"$WORK/config.toml" <<CFG
model = "$LAT_MODEL"
mic = "$MIC"
language = "en"
notify = false
sounds = false
snippet_paste = false
unload_after_secs = 3600
hotkey_snippet = "ctrl+alt+space"
CFG

dbus-run-session -- bash <<'INNER'
set -euo pipefail
source "$GUARD"
source "$LIB"
trap_signals
PIDS=()
trap 'for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; end_jobs; end_bus_helpers' EXIT
nested_kwin 800 600
test_kbd
test_daemon "$WORK/config.toml"
kbd "grabbed?"; read -r g <&"${KBD[0]}"; [ "$g" = grabbed ] || { echo "FAIL: test keyboard not grabbed"; exit 1; }
: >"$WORK/clip.ts"
wl-paste --watch sh -c 'date +%s%N >>"$0"; cat >/dev/null' "$WORK/clip.ts" &
PIDS+=("$!")
sleep 0.5
dictate() {  # prints ms from the release to the clipboard
  local before t0 t1
  before=$(wc -l <"$WORK/clip.ts")
  kbd down ctrl; kbd down alt; kbd down space; kbd up ctrl; kbd up alt
  sleep 0.2
  pw-play --target "$SINK" "$LAT_CLIP"
  sleep 0.2
  kbd up space
  t0=$(date +%s%N)
  for _ in $(seq 3000); do [ "$(wc -l <"$WORK/clip.ts")" -gt "$before" ] && break; sleep 0.005; done
  [ "$(wc -l <"$WORK/clip.ts")" -gt "$before" ] || { echo "FAIL: nothing reached the clipboard"; tail "$WORK/daemon.log"; exit 1; }
  t1=$(tail -1 "$WORK/clip.ts")
  echo $(((t1 - t0) / 1000000))
}
child() { pgrep -P "$D" -f 'nurvoice-asr' | head -1; }
pss0=$(python3 -I "$PERF" pss "$D")
# the first dictation loads the model
first=$(dictate)
load=$(grep -o 'loaded in [0-9.]*m\?s' "$WORK/daemon.log" | head -1 | cut -d' ' -f3)
echo "model $(basename "$LAT_MODEL"): loaded in $load, first dictation $first ms"
pss1=
lat=()
for i in $(seq "$N"); do
  sleep "$LAT_PAUSE"
  # PSS after 8 s of rest: right after a dictation the daemon holds its
  # buffers for a few seconds, which is not a leak
  if [ "$i" = 10 ]; then sleep 8; pss1=$(python3 -I "$PERF" pss "$D"); fi
  lat+=("$(dictate)")
done
sleep 8
pss2=$(python3 -I "$PERF" pss "$D")
pss1=${pss1:-$pss2}
med=$(python3 -I "$PERF" median "${lat[@]}")
lo=$(printf '%s\n' "${lat[@]}" | sort -n | head -1)
hi=$(printf '%s\n' "${lat[@]}" | sort -n | tail -1)
echo "release -> clipboard over $N dictations: median $med ms, $lo..$hi ms"
echo "  each: ${lat[*]}"
c=$(child)
if [ -n "$c" ]; then
  echo "transcription child $(cat /proc/$c/comm): PSS $(python3 -I "$PERF" pss "$c") MB, VRAM $(python3 -I "$PERF" vram "$c") MiB, $(ls /proc/$c/task | wc -l) threads"
fi
echo "daemon PSS: start $pss0 MB, before the 10th dictation $pss1 MB, after the last $pss2 MB"
sleep 5
measure "$D" 10 "daemon idle after"
red=0
if python3 -c "import sys; sys.exit(not ($med > $LAT_MAX_MS))"; then echo "RED: median above $LAT_MAX_MS ms"; red=1; fi
if python3 -c "import sys; sys.exit(not ($pss2 - $pss1 > 2))"; then echo "RED: daemon PSS grew by more than 2 MB"; red=1; fi
exit $red
INNER
