# Sourced by the test scripts: nothing a test starts may outlive it.
#
# drop_gpu_lock: the GPU tests run as `flock /tmp/ml-heavy.lock tests/x.sh`.
#   flock keeps the lock while the script runs, so the script closes its own
#   copy of the lock's file descriptor; a helper started later (pw-record,
#   pw-play, kwin) then cannot inherit it and hold the lock after the test.
# test_session CMD...: runs CMD in a private D-Bus session (stdin goes
#   through), the only way a test starts one. Its bus (bus.conf) starts no
#   services: the desktop's xdg-desktop-portal-kde, ksecretd and
#   kactivitymanagerd would find no display, crash and be started again with
#   every request, thousands of core dumps in a day.
# end_jobs: ends this shell's background jobs (own PIDs only).
# end_bus_helpers: ends every process of the private session bus of
#   test_session except this shell and its parents: the portals
#   (xdg-desktop-portal and friends) and whatever else the bus activated
#   (a KDE helper such as knighttimed), which would otherwise keep the
#   test's output open. They carry its bus address, which no other process
#   on the machine has.
# trap_signals: INT and TERM leave through the EXIT trap, so its cleanup runs.
# headless_check: fails while WAYLAND_DISPLAY or DISPLAY still name the
#   desktop the test was started from.
#
# Sourcing it takes the desktop away: WAYLAND_DISPLAY names a socket that
# does not exist and DISPLAY is empty, so a daemon, UI, wl-copy or pw tool
# a test starts reaches no real screen or clipboard. A test that wants a
# display starts its own (nested_kwin in perf-lib.sh, weston, Xvfb) and sets
# the variables to it. Not empty for Wayland: wayland_client and older builds
# of the daemon connect an empty WAYLAND_DISPLAY to wayland-0.

GPU_LOCK=/tmp/ml-heavy.lock

# the desktop as the first sourcing found it; a nested shell keeps it
export NV_DESKTOP_WAYLAND=${NV_DESKTOP_WAYLAND-${WAYLAND_DISPLAY-}} NV_DESKTOP_X11=${NV_DESKTOP_X11-${DISPLAY-}}
case "${WAYLAND_DISPLAY-}" in nv-*) ;; *) export WAYLAND_DISPLAY=nv-no-desktop ;; esac
case "${DISPLAY-}" in "$NV_DESKTOP_X11") export DISPLAY= ;; esac
unset WAYLAND_SOCKET

# no core dumps, and no KCrash handler that starts drkonqi
ulimit -c 0
export KDE_DEBUG=1
NV_BUS_CONF=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/bus.conf

test_session() { dbus-run-session --config-file="$NV_BUS_CONF" -- "$@"; }

headless_check() {
  if [ -n "$NV_DESKTOP_WAYLAND" ] && [ "${WAYLAND_DISPLAY-}" = "$NV_DESKTOP_WAYLAND" ]; then
    echo "FAIL: WAYLAND_DISPLAY=$WAYLAND_DISPLAY is the real desktop"; return 1
  fi
  if [ -n "$NV_DESKTOP_X11" ] && [ "${DISPLAY-}" = "$NV_DESKTOP_X11" ]; then
    echo "FAIL: DISPLAY=$DISPLAY is the real desktop"; return 1
  fi
  return 0
}

drop_gpu_lock() {
  local fd
  for fd in /proc/$$/fd/*; do
    fd=${fd##*/}
    [ "$fd" -gt 2 ] 2>/dev/null || continue
    [ "$(readlink "/proc/$$/fd/$fd" 2>/dev/null)" = "$GPU_LOCK" ] && eval "exec $fd>&-"
  done
  return 0
}

end_jobs() {
  local p pids
  pids=$(jobs -p)
  [ -n "$pids" ] || return 0
  for p in $pids; do kill "$p" 2>/dev/null || true; done
  sleep 0.2
  for p in $pids; do kill -9 "$p" 2>/dev/null || true; done
  return 0
}

end_bus_helpers() {
  local bus=${DBUS_SESSION_BUS_ADDRESS:-} d p keep=" " pids=""
  # only a private bus of dbus-run-session, never the user's own
  case "$bus" in unix:path=/tmp/* | unix:abstract=* | unix:dir=/tmp/* | unix:tmpdir=/tmp/*) ;; *) return 0 ;; esac
  # this shell (and a subshell running the trap) and every parent up to init
  for p in $$ $BASHPID; do
    while [ -n "$p" ] && [ "$p" -gt 1 ] 2>/dev/null; do
      keep="$keep$p "
      # the field after "(comm) state"; comm may hold spaces and parentheses
      p=$(sed 's/.*) [^ ]* \([0-9]*\) .*/\1/' "/proc/$p/stat" 2>/dev/null) || break
    done
  done
  for d in /proc/[0-9]*; do
    p=${d#/proc/}
    case "$keep" in *" $p "*) continue ;; esac
    grep -qzxF "DBUS_SESSION_BUS_ADDRESS=$bus" "$d/environ" 2>/dev/null || continue
    pids="$pids $p"
  done
  [ -n "$pids" ] || return 0
  for p in $pids; do kill "$p" 2>/dev/null || true; done
  sleep 0.2
  for p in $pids; do kill -9 "$p" 2>/dev/null || true; done
  return 0
}

trap_signals() {
  trap 'exit 130' INT
  trap 'exit 143' TERM
}
