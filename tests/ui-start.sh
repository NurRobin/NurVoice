#!/usr/bin/env bash
# Start of the app: time from exec to the first frame of its window and PSS
# 4 s later, per renderer, with an archive of 300 recordings, once with the
# daemon running and once without one. Invisible: nested KWin, private D-Bus,
# test daemon with the protocol stub (no model).
# Usage: tests/ui-start.sh [runs]   (default 5; the median counts)
#   UI_RENDERERS="default software femtovg"   which to measure; "default" is
#     what the app picks without SLINT_BACKEND
#   red when the default renderer's median first frame is above
#   UI_FIRST_MAX (60 ms) or its PSS above UI_PSS_MAX (45 MB), or any renderer
#   is above 200 ms (analysis performance-footprint-analyse, section 11)
#   NURVOICE_BIN=dir: the programs in dir instead of target/release
# Needs: cargo build --release -p nurvoiced -p nurvoice-ipc -p nurvoice-ui --bins
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh PERF=$PWD/tests/perf.py LIB=$PWD/tests/perf-lib.sh FILL=$PWD/tests/perf-fill.py
export RUNS=${1:-5} BIN=${NURVOICE_BIN:-$PWD/target/release}
export UI_RENDERERS=${UI_RENDERERS:-default software femtovg} UI_FIRST_MAX=${UI_FIRST_MAX:-60} UI_PSS_MAX=${UI_PSS_MAX:-45}
for b in nurvoiced nurvoicectl nurvoice-ui fake-kbd asr-stub; do
  [ -x "$BIN/$b" ] || { echo "missing $BIN/$b (see Needs: above)"; exit 1; }
done
WORK=$(mktemp -d /tmp/nurvoice-uistart.XXXXXX)
export WORK TAG=uist-${WORK##*.}
trap 'rc=$?; if [ $rc -eq 0 ]; then rm -rf "$WORK"; else echo "logs kept in $WORK"; fi' EXIT
printf 'notify = false\nsnippet_paste = false\nsounds = false\nmic = "nv_perf_no_such_mic"\nui_language = "en"\n' >"$WORK/config.toml"

dbus-run-session -- bash <<'INNER'
set -euo pipefail
source "$GUARD"
source "$LIB"
trap_signals
PIDS=()
trap 'for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; end_jobs; end_bus_helpers' EXIT
nested_kwin 1400 900
test_kbd
export NURVOICE_ASR_BIN=$BIN/asr-stub
test_daemon "$WORK/config.toml"
python3 -I "$FILL" "$WORK/data/nurvoice.db" 300
red=0
run() {  # $1 label, $2 renderer, $3 socket
  local firsts=() psses=() r f p
  local env=(env NURVOICE_DATA_DIR="$WORK/data" NURVOICE_SOCKET="$3" NURVOICE_CONFIG="$WORK/config.toml"
    NURVOICE_SOUND_SINK=nv_perf_no_such_sink NV_ASSISTENT=nie)
  [ "$2" = default ] || env+=(SLINT_BACKEND="winit-$2")
  # the first start of a session pays for caches (shaders, fonts); not counted
  python3 -I "$PERF" firstframe 1 "${env[@]}" "$BIN/nurvoice-ui" >/dev/null
  for _ in $(seq "$RUNS"); do
    read -r f p < <(python3 -I "$PERF" firstframe 4 "${env[@]}" "$BIN/nurvoice-ui")
    firsts+=("$f"); psses+=("$p")
  done
  f=$(python3 -I "$PERF" median "${firsts[@]}"); p=$(python3 -I "$PERF" median "${psses[@]}")
  printf '%-30s first frame %6s ms (%s)  PSS %5s MB\n' "$1" "$f" "${firsts[*]}" "$p"
  if python3 -c "import sys; sys.exit(not $f > 200)"; then echo "RED: $1 above 200 ms"; red=1; fi
  if [ "$2" = default ] && [ "$3" = "$WORK/nv.sock" ]; then
    if python3 -c "import sys; sys.exit(not ($f > $UI_FIRST_MAX))"; then echo "RED: default renderer first frame above $UI_FIRST_MAX ms"; red=1; fi
    if python3 -c "import sys; sys.exit(not ($p > $UI_PSS_MAX))"; then echo "RED: default renderer PSS above $UI_PSS_MAX MB"; red=1; fi
  fi
}
for r in $UI_RENDERERS; do
  run "$r, daemon running" "$r" "$WORK/nv.sock"
  run "$r, no daemon" "$r" "$WORK/missing.sock"
done
exit $red
INNER
