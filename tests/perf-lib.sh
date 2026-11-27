# Sourced by the performance tests (idle-ui.sh, latency.sh, list-scale.sh,
# ui-start.sh) inside their private D-Bus session, after tests/guard.sh.
# Needs BIN, WORK and TAG; PIDS collects what teardown ends.
#
# nested_kwin W H      invisible KWin, sets WAYLAND_DISPLAY to it and DISPLAY empty
# test_kbd             the virtual test keyboard; kbd "down ctrl" ... sends keys
# test_daemon CONFIG   nurvoiced on its own archive, socket and test keyboard
#                      (extra environment from the caller); D is its PID
# ctl ...              nurvoicectl against that daemon
# measure PID SECS NAME  wakeups per thread, CPU and PSS of PID over SECS;
#                      prints a block and sets M_WAKE, M_CPU, M_PSS
# ui_start ...         nurvoice-ui against the test daemon; U is its PID
PERF=${PERF:-$PWD/tests/perf.py}

nested_kwin() {
  local sock=nv-$TAG
  kwin_wayland --virtual --no-lockscreen --socket "$sock" --width "${1:-1400}" --height "${2:-900}" >"$WORK/kwin.log" 2>&1 &
  PIDS+=("$!")
  for _ in $(seq 300); do [ -S "$XDG_RUNTIME_DIR/$sock" ] && break; sleep 0.1; done
  [ -S "$XDG_RUNTIME_DIR/$sock" ] || { echo "FAIL: nested KWin did not create its socket"; cat "$WORK/kwin.log"; return 1; }
  sleep 1
  export WAYLAND_DISPLAY=$sock DISPLAY=
}

test_kbd() {
  coproc KBD { "$BIN/fake-kbd" "$TAG"; }
  PIDS+=("$KBD_PID")
  read -r _ <&"${KBD[0]}"
}
kbd() { echo "$*" >&"${KBD[1]}"; }

test_daemon() {
  local from
  headless_check || return 1
  from=1
  [ -f "$WORK/daemon.log" ] && from=$(($(wc -l <"$WORK/daemon.log") + 1))
  NURVOICE_DATA_DIR="$WORK/data" NURVOICE_CONFIG="$1" NURVOICE_SOCKET="$WORK/nv.sock" \
    NURVOICE_DEVICE_FILTER="NurVoice selftest kbd $TAG" NURVOICE_PASTE_NAME="NurVoice selftest paste $TAG" \
    "$BIN/nurvoiced" >>"$WORK/daemon.log" 2>&1 &
  D=$!
  PIDS+=("$D")
  for _ in $(seq 300); do tail -n +"$from" "$WORK/daemon.log" | grep -q "nurvoiced ready" && break; sleep 0.1; done
  tail -n +"$from" "$WORK/daemon.log" | grep -q "nurvoiced ready" || { echo "FAIL: daemon did not start"; cat "$WORK/daemon.log"; return 1; }
  # the keyboard is grabbed a moment after "ready"
  if [ -n "${KBD_PID:-}" ]; then
    for _ in $(seq 50); do
      kbd "grabbed?"; read -r KBD_STATE <&"${KBD[0]}"
      [ "$KBD_STATE" = grabbed ] && break
      sleep 0.1
    done
  fi
}

ctl() { NURVOICE_DATA_DIR="$WORK/data" NURVOICE_SOCKET="$WORK/nv.sock" "$BIN/nurvoicectl" "$@"; }

measure() {
  local pid=$1 secs=$2 name=$3 out
  python3 -I "$PERF" snap "$pid" "$WORK/a.json"
  sleep "$secs"
  python3 -I "$PERF" snap "$pid" "$WORK/b.json"
  out=$(python3 -I "$PERF" diff "$WORK/a.json" "$WORK/b.json")
  M_PSS=$(python3 -I "$PERF" pss "$pid")
  read -r _ M_WAKE M_CPU <<<"$(tail -1 <<<"$out")"
  printf '%-22s %7s wakeups/s  %5s %% CPU  PSS %6s MB\n' "$name" "$M_WAKE" "$M_CPU" "$M_PSS"
  head -n -1 <<<"$out" | head -6
}

ui_start() {
  NURVOICE_DATA_DIR="$WORK/data" NURVOICE_SOCKET="$WORK/nv.sock" NURVOICE_CONFIG="$WORK/config.toml" \
    NURVOICE_SOUND_SINK=nv_perf_no_such_sink NV_ASSISTENT=nie "$@" "$BIN/nurvoice-ui" >>"$WORK/ui.log" 2>&1 &
  U=$!
  PIDS+=("$U")
}
