#!/usr/bin/env bash
# ONNX models on the processor by default, on the graphics card only after a
# self-test that found the card right and faster:
#  - a dictation with Parakeet runs in the processor build of the child
#    (nurvoice-asr-cpu, no CUDA provider, no cuDNN loaded), even on an NVIDIA machine
#  - AccelTest cuda with Parakeet times card and processor and passes only
#    when the card was faster; the config stays as it was (byte for byte)
# Takes the GPU lock itself. Invisible: nested KWin, private D-Bus, test
# keyboard, virtual microphone. The programs are copied to a temp folder so a
# cuDNN folder (NURVOICE_CUDNN_DIR, default ~/.local/bin/nurvoice-libs, read
# only) can lie next to them as in an install; without one the card cannot
# start and the test must say so.
# Usage: tests/e2e-onnx.sh
# Needs: cargo build --release -p nurvoiced -p nurvoice-ipc --bins; scripts/build-asr.sh cpu cuda;
#        parakeet-v3-int8 in the models folder
set -euo pipefail
cd "$(dirname "$0")/.."
if [ -z "${NV_ONNX_LOCKED:-}" ]; then
  exec env NV_ONNX_LOCKED=1 flock /tmp/ml-heavy.lock "$0" "$@"
fi
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh PERF=$PWD/tests/perf.py LIB=$PWD/tests/perf-lib.sh
SRC=$PWD/target/release
models=${XDG_DATA_HOME:-$HOME/.local/share}/nurvoice/models
[ -d "$models/parakeet-v3-int8" ] || { echo "no parakeet-v3-int8 in $models"; exit 1; }
for b in nurvoiced nurvoicectl fake-kbd nurvoice-asr-cpu nurvoice-asr-cuda; do
  [ -x "$SRC/$b" ] || { echo "missing $SRC/$b (see Needs: above)"; exit 1; }
done
WORK=$(mktemp -d /tmp/nurvoice-onnx.XXXXXX)
export WORK TAG=onnx-${WORK##*.} SINK=nv_onnx_sink_${WORK##*.} MIC=nv_onnx_mic_${WORK##*.} CLIP=$PWD/tests/voice/wav/s04.wav
export BIN=$WORK/bin
mkdir -p "$BIN"
for b in nurvoiced nurvoicectl fake-kbd nurvoice-asr-cpu nurvoice-asr-cuda libonnxruntime_providers_shared.so libonnxruntime_providers_cuda.so; do
  [ -e "$SRC/$b" ] && cp -L "$SRC/$b" "$BIN/$b"
done
cudnn=${NURVOICE_CUDNN_DIR:-$HOME/.local/bin/nurvoice-libs}
export HAVE_CUDNN=0
if [ -e "$cudnn/libcudnn.so.9" ]; then ln -s "$cudnn" "$BIN/nurvoice-libs"; HAVE_CUDNN=1; fi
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
model = "$models/parakeet-v3-int8"
mic = "$MIC"
language = "en"
notify = false
sounds = false
snippet_paste = false
hotkey_snippet = "ctrl+alt+space"
CFG
cp "$WORK/config.toml" "$WORK/config.before"

dbus-run-session -- bash <<'INNER'
set -euo pipefail
source "$GUARD"
source "$LIB"
trap_signals
PIDS=()
trap 'for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; end_jobs; end_bus_helpers' EXIT
fail() { echo "FAIL: $*"; echo "--- daemon log ---"; cat "$WORK/daemon.log"; exit 1; }
pass() { echo "PASS: $*"; }
nested_kwin 800 600
test_kbd
export RUST_LOG=info
test_daemon "$WORK/config.toml"
kbd "grabbed?"; read -r g <&"${KBD[0]}"; [ "$g" = grabbed ] || fail "test keyboard not grabbed"
echo -n "" | wl-copy
kbd down ctrl; kbd down alt; kbd down space; kbd up ctrl; kbd up alt
sleep 0.3
child=
for _ in $(seq 50); do child=$(pgrep -P "$D" -f nurvoice-asr | head -1) && [ -n "$child" ] && break; sleep 0.1; done
[ -n "$child" ] || fail "no transcription child while recording"
comm=$(cat "/proc/$child/comm")
pw-play --target "$SINK" "$CLIP"
sleep 0.3
kbd up space
for _ in $(seq 300); do clip=$(wl-paste -n 2>/dev/null || true); [ -n "$clip" ] && break; sleep 0.05; done
echo "clipboard: $clip"
[[ "${clip,,}" == *"client"* ]] || fail "Parakeet did not transcribe the dictation"
[ "$comm" = nurvoice-asr-cp ] || fail "Parakeet ran in $comm, want the processor build nurvoice-asr-cpu"
grep -q "onnx: parakeet .* on cpu" "$WORK/daemon.log" || fail "the child did not report the processor"
if grep -q "libcudnn\|cuda not usable" "$WORK/daemon.log"; then fail "the dictation touched CUDA"; fi
pass "Parakeet dictation on the processor build ($comm), no CUDA provider loaded"

set +e
r=$(ctl accel-test cuda parakeet-v3-int8 2>&1)
rc=$?
set -e
echo "accel-test cuda parakeet-v3-int8: $r"
grep "accel test cuda" "$WORK/daemon.log" | tail -1
if [ "$HAVE_CUDNN" = 1 ]; then
  [ $rc = 0 ] || fail "the self-test did not run although cuDNN is next to the programs"
  python3 -c '
import json, sys
r = json.loads(sys.argv[1])
assert r["cpu_ms"] is not None, r
faster = r["elapsed_ms"] < r["cpu_ms"]
assert r["passed"] == (faster and r["errors"] <= 2), r
print("    card %d ms, processor %d ms: %s" % (r["elapsed_ms"], r["cpu_ms"], "passed" if r["passed"] else "stays on the processor"))
' "$r" || fail "self-test verdict"
  pass "the self-test timed card and processor; it passes only when the card is faster"
else
  [ $rc != 0 ] || fail "without cuDNN the self-test must fail instead of timing the processor twice"
  pass "without cuDNN the self-test fails: CUDA does not start"
fi
cmp -s "$WORK/config.toml" "$WORK/config.before" || fail "the daemon changed the config"
pass "config unchanged by the daemon and the self-test"
INNER
