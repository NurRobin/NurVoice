#!/usr/bin/env bash
# A dictation is transcribed once. Its text goes out before the transcript is
# filed and the row waits as queued until then; with the GPU counted as idle
# at once (threshold 101 %, gpu_idle_minutes 0) the queue must not take that
# row as a recording still to transcribe. NURVOICE_TEST_FILING_DELAY_MS
# widens the gap to two seconds so the old behaviour fails every run. Also
# checks that a dictation held longer than unload_after_secs keeps its model.
# Same isolation as e2e-daemon.sh.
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
[ -x "$BIN/nurvoicectl" ] || { echo "missing $BIN/nurvoicectl (cargo build --release -p nurvoice-ipc --bins)"; exit 1; }
WORK=$(mktemp -d /tmp/nurvoice-once.XXXXXX)
TAG=once-${WORK##*.}   # unique per run; the device filter matches substrings
SINK=nv_once_sink_${WORK##*.}
MIC=nv_once_mic_${WORK##*.}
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
snippet_paste = false
gpu_idle_threshold_pct = 101
gpu_min_free_vram_mb = 0
gpu_idle_minutes = 0
gpu_poll_secs = 1
unload_after_secs = 3
hotkey_snippet = "ctrl+alt+space"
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
coproc KBD { "$BIN/fake-kbd" "$TAG"; }
PIDS+=("$KBD_PID")
read -r _ <&"${KBD[0]}"
kbd() { echo "$*" >&"${KBD[1]}"; }
headless_check || exit 1
NURVOICE_TEST_FILING_DELAY_MS=2000 NURVOICE_DATA_DIR="$WORK/data" NURVOICE_CONFIG="$WORK/config.toml" \
  NURVOICE_DEVICE_FILTER="NurVoice selftest kbd $TAG" \
  "$BIN/nurvoiced" >"$WORK/daemon.log" 2>&1 &
D=$!
PIDS+=("$D")
for _ in $(seq 300); do grep -q "nurvoiced ready" "$WORK/daemon.log" && break; sleep 0.1; done
sleep 0.5
# held past unload_after_secs (3 s): the model loaded at the start stays
kbd down ctrl; kbd down alt; kbd down space; kbd up ctrl; kbd up alt
sleep 0.3
pw-play --target "$SINK" "$ST/wav/s04.wav"
sleep 5
kbd up space
for _ in $(seq 600); do grep -q "transcribed " "$WORK/daemon.log" && break; sleep 0.1; done
grep -q "transcribed " "$WORK/daemon.log" || fail "dictation not transcribed"
! grep -q "unloaded after" "$WORK/daemon.log" || fail "model unloaded while the dictation was recorded"
echo "PASS: model kept while the dictation was held past unload_after_secs"
# the filing delay plus a whole second transcription, had the queue taken it
sleep 15
n=$(grep -c "transcribed " "$WORK/daemon.log")
[ "$n" = 1 ] || fail "dictation transcribed $n times"
SID=$(ctl list 5 | python3 -c 'import json,sys; r=json.load(sys.stdin); print([x for x in r if x["kind"]=="snippet"][0]["id"])')
v=$(ctl transcripts "$SID" | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')
[ "$v" = 1 ] || fail "schnipsel $SID has $v versions"
echo "PASS: dictation transcribed once, one version"
INNER
