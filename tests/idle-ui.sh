#!/usr/bin/env bash
# Wakeups per thread, CPU and PSS of the app and the daemon in the states a
# user leaves them in: list, minimized, settings, the gespräch sheet, a memo and
# a gespräch running, and the empty list on its second start (the gesture demo
# plays on the first one only). Names the thread that wakes.
# Invisible: nested KWin, private D-Bus, test keyboard, null sinks for the
# microphone and the desktop, test daemon with the protocol stub (no model).
# Usage: tests/idle-ui.sh [seconds per state]   (default 20)
#   red: list or minimized above 0.5 wakeups/s, a thread named blocking-*,
#   the daemon above 30 wakeups/s during a memo, the empty list's second start
#   above 3/s (thresholds of the analysis performance-footprint-analyse, section 11)
#   NURVOICE_BIN=dir: the programs in dir; SLINT_BACKEND passes through to the app
# Needs: cargo build --release -p nurvoiced -p nurvoice-ipc -p nurvoice-ui --bins
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh PERF=$PWD/tests/perf.py LIB=$PWD/tests/perf-lib.sh FILL=$PWD/tests/perf-fill.py
export SECS=${1:-20} BIN=${NURVOICE_BIN:-$PWD/target/release}
for b in nurvoiced nurvoicectl nurvoice-ui fake-kbd asr-stub; do
  [ -x "$BIN/$b" ] || { echo "missing $BIN/$b (see Needs: above)"; exit 1; }
done
WORK=$(mktemp -d /tmp/nurvoice-idleui.XXXXXX)
export WORK TAG=idui-${WORK##*.}
export MICSINK=nv_idui_micsink_${WORK##*.} MIC=nv_idui_mic_${WORK##*.} DESK=nv_idui_desk_${WORK##*.}
mods=()
cleanup() {
  rc=$?
  for m in "${mods[@]}"; do pactl unload-module "$m" 2>/dev/null || true; done
  if [ $rc -eq 0 ]; then rm -rf "$WORK"; else echo "logs kept in $WORK"; fi
}
trap cleanup EXIT
mods+=("$(pactl load-module module-null-sink sink_name=$MICSINK)")
mods+=("$(pactl load-module module-remap-source master=$MICSINK.monitor source_name=$MIC)")
mods+=("$(pactl load-module module-null-sink sink_name=$DESK)")
sleep 0.5
cat >"$WORK/config.toml" <<CFG
mic = "$MIC"
meeting_sink = "$DESK"
notify = false
snippet_paste = false
sounds = false
ui_language = "en"
hotkey_snippet = "ctrl+alt+space"
hotkey_memo = "ctrl+alt+shift+space"
CFG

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
check() {  # $1 label, $2 limit: red when M_WAKE is above it or the process ended
  if [ "$M_WAKE" = nan ]; then echo "RED: $1: the process ended"; red=1; return; fi
  if python3 -c "import sys; sys.exit(not ($M_WAKE > $2))"; then echo "RED: $1 above $2 wakeups/s"; red=1; fi
}
blocking() {
  if grep -qx 'blocking-[0-9]*' /proc/"$1"/task/*/comm 2>/dev/null; then echo "RED: a thread named blocking-* runs in $1"; red=1; fi
}
# KWin scripting on the nested KWin's bus: minimizes or restores the app
kwin_js() {
  printf '%s\n' "$1" >"$WORK/k.js"
  local id
  id=$(dbus-send --session --print-reply --dest=org.kde.KWin /Scripting org.kde.kwin.Scripting.loadScript string:"$WORK/k.js" string:nv$RANDOM | awk '/int32/ {print $2}')
  dbus-send --session --print-reply --dest=org.kde.KWin "/Scripting/Script$id" org.kde.kwin.Script.run >/dev/null
  dbus-send --session --print-reply --dest=org.kde.KWin /Scripting org.kde.kwin.Scripting.unloadScript string:nv >/dev/null 2>&1 || true
}
minimize() { kwin_js "for (const w of workspace.windowList()) if (w.pid == $U) w.minimized = $1;"; }
memo_key() { kbd down ctrl; kbd down alt; kbd down shift; kbd down space; kbd up space; kbd up shift; kbd up alt; kbd up ctrl; }
kbd "grabbed?"; read -r g <&"${KBD[0]}"; [ "$g" = grabbed ] || { echo "FAIL: test keyboard not grabbed"; exit 1; }

echo "== app with 300 recordings (${SLINT_BACKEND:-default renderer})"
ui_start
sleep 5
measure "$U" "$SECS" "app: list"; check "app list" 0.5; blocking "$U"
measure "$D" "$SECS" "daemon: idle"
minimize true; sleep 2
measure "$U" "$SECS" "app: minimized"; check "app minimized" 0.5
memo_key; sleep 2
grep -q "overlay\|memo" "$WORK/daemon.log" || true
measure "$D" 10 "daemon: memo (minimized)"; check "daemon during a memo" 30
measure "$U" 10 "app: memo (minimized)"
minimize false; sleep 2
measure "$U" 10 "app: memo (list)"
memo_key; sleep 2
ctl meeting-start desktop >/dev/null
sleep 2
measure "$D" 10 "daemon: gespräch"
measure "$U" 10 "app: gespräch (list)"
ctl meeting-stop >/dev/null
sleep 2
kill "$U"; wait "$U" 2>/dev/null || true

ui_start env NV_EINSTELLUNGEN=1
sleep 5
measure "$U" "$SECS" "app: settings"
kill "$U"; wait "$U" 2>/dev/null || true
ui_start env NV_GESPRAECH=1
sleep 5
measure "$U" "$SECS" "app: gespräch sheet"
ctl meeting-start desktop >/dev/null
sleep 2
measure "$U" 10 "app: gespräch sheet, running"
ctl meeting-stop >/dev/null
kill "$U"; wait "$U" 2>/dev/null || true

echo "== empty archive"
kill "$D"; wait "$D" 2>/dev/null || true
rm -rf "$WORK/data"
test_daemon "$WORK/config.toml"
for n in first second; do
  ui_start
  # the start itself (D-Bus, first frames) is not the list's cost; the demo runs 8 s
  sleep 2
  measure "$U" 7 "app: empty list, $n start"
  [ $n = second ] && check "empty list on the second start" 3
  sleep 1
  kill "$U"; wait "$U" 2>/dev/null || true
done
exit $red
INNER
