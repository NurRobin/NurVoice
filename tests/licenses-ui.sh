#!/usr/bin/env bash
# Pictures of the model cards (license and maker on each), of the settings
# page "licenses" and of the main window with the demo examples (the README's
# picture), in English and German. Invisible: nested KWin, private
# D-Bus, own HOME and data folder, no daemon, no download (NV_MODELLE=demo).
#
# Usage: tests/licenses-ui.sh SHOTS_DIR
#   pictures into SHOTS_DIR/en and SHOTS_DIR/de
#   NURVOICE_BIN=dir: the programs in dir instead of target/release
# Needs: cargo build --release -p nurvoice-ui
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export BIN=${NURVOICE_BIN:-$PWD/target/release} SHOTS=${1:?usage: tests/licenses-ui.sh SHOTS_DIR} GUARD=$PWD/tests/guard.sh LIB=$PWD/tests/perf-lib.sh
[ -x "$BIN/nurvoice-ui" ] || { echo "missing $BIN/nurvoice-ui (see Needs: above)"; exit 1; }
WORK=$(mktemp -d /tmp/nurvoice-licenses.XXXXXX)
export WORK TAG=liz-${WORK##*.}
trap 'rc=$?; if [ $rc -eq 0 ]; then rm -rf "$WORK"; else echo "logs kept in $WORK"; fi' EXIT

dbus-run-session -- bash <<'INNER'
set -euo pipefail
source "$GUARD"
source "$LIB"
trap_signals
PIDS=()
trap 'for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; end_jobs; end_bus_helpers' EXIT
mkdir -p "$WORK/home"
export HOME=$WORK/home XDG_CONFIG_HOME=$WORK/home/.config XDG_DATA_HOME=$WORK/home/.local/share XDG_CACHE_HOME=$WORK/home/.cache
export NURVOICE_SOCKET=$WORK/missing.sock NURVOICE_SOUND_SINK=nv_liz_no_such_sink
nested_kwin 1400 4400
headless_check
red=0
for LANG_UI in en de; do
  OUT=$SHOTS/$LANG_UI
  mkdir -p "$OUT"
  export NURVOICE_DATA_DIR=$WORK/data-$LANG_UI NURVOICE_CONFIG=$WORK/config-$LANG_UI.toml
  printf 'ui_language = "%s"\nnotify = false\nsounds = false\nsetup_done = true\n' "$LANG_UI" >"$NURVOICE_CONFIG"
  shot() {  # $1 name, $2 window size, the rest: env for the app
    local name=$1 size=$2 p
    shift 2
    env NV_ASSISTENT=nie NV_GROESSE="$size" "$@" "$BIN/nurvoice-ui" >>"$WORK/ui-$LANG_UI.log" 2>&1 &
    p=$!
    sleep 3
    spectacle -b -n -f -o "$OUT/$name.png" >/dev/null 2>&1 || true
    kill "$p" 2>/dev/null || true
    wait "$p" 2>/dev/null || true
    if [ -s "$OUT/$name.png" ]; then echo "ok   $LANG_UI/$name.png"; else echo "RED: no picture $LANG_UI/$name"; red=1; fi
  }
  shot 01-modelle 1360x2300 NV_EINSTELLUNGEN=1 NV_MODELLE=demo NV_EINST_ZU=modelle
  shot 02-lizenzen 1360x4300 NV_EINSTELLUNGEN=1 NV_EINST_ZU=lizenzen
  # the picture in the README: the marked examples, one gespräch open
  shot 03-hauptfenster 1360x860 NV_DEMO=1 NV_OFFEN=-1
done
if grep -i 'panicked' "$WORK"/ui-*.log; then echo "RED: the app panicked"; red=1; fi
exit $red
INNER
