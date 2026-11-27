#!/usr/bin/env bash
# How the archive's List answer scales: list 20 and list 2000 (full and brief,
# as the app asks) with 5000 and 20000 recordings, timed through nurvoicectl
# against a test daemon; the time of a ping is subtracted, so what remains is
# the daemon's work and the transfer. Median of 7 calls each.
# Usage: tests/list-scale.sh
#   red: list 20 above 5 ms (analysis performance-footprint-analyse, section 11)
#   NURVOICE_BIN=dir: the programs in dir instead of target/release
# Needs: cargo build --release -p nurvoiced -p nurvoice-ipc --bins
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh PERF=$PWD/tests/perf.py LIB=$PWD/tests/perf-lib.sh FILL=$PWD/tests/perf-fill.py
export BIN=${NURVOICE_BIN:-$PWD/target/release}
for b in nurvoiced nurvoicectl fake-kbd asr-stub; do
  [ -x "$BIN/$b" ] || { echo "missing $BIN/$b (see Needs: above)"; exit 1; }
done
WORK=$(mktemp -d /tmp/nurvoice-listscale.XXXXXX)
export WORK TAG=lsc-${WORK##*.}
trap 'rc=$?; if [ $rc -eq 0 ]; then rm -rf "$WORK"; else echo "logs kept in $WORK"; fi' EXIT
printf 'notify = false\nsounds = false\nmic = "nv_perf_no_such_mic"\nvault = false\n' >"$WORK/config.toml"

dbus-run-session -- bash <<'INNER'
set -euo pipefail
source "$GUARD"
source "$LIB"
trap_signals
PIDS=()
trap 'for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; end_jobs; end_bus_helpers' EXIT
test_kbd
export NURVOICE_ASR_BIN=$BIN/asr-stub
test_daemon "$WORK/config.toml"
timed() {  # median ms of 7 calls of nurvoicectl $@
  local t=() a b
  for _ in $(seq 7); do
    a=$(date +%s%N); ctl "$@" >/dev/null; b=$(date +%s%N)
    t+=("$(python3 -c "print(($b - $a) / 1e6)")")
  done
  python3 -I "$PERF" median "${t[@]}"
}
red=0
have=0
for n in 5000 20000; do
  python3 -I "$FILL" "$WORK/data/nurvoice.db" $((n - have))
  have=$n
  ping=$(timed ping)
  for q in "list 20" "brief 20" "list 2000" "brief 2000"; do
    # shellcheck disable=SC2086
    ms=$(python3 -c "print(f'{max($(timed $q) - $ping, 0):.1f}')")
    bytes=$(ctl $q | wc -c)
    printf '%6d recordings  %-11s %7s ms  %8d bytes\n' "$n" "$q" "$ms" "$bytes"
    if [ "$q" = "list 20" ] && python3 -c "import sys; sys.exit(not ($ms > 5))"; then echo "RED: list 20 above 5 ms"; red=1; fi
  done
done
echo "(ping through nurvoicectl: $ping ms, subtracted)"
exit $red
INNER
