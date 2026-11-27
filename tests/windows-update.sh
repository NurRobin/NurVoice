#!/usr/bin/env bash
# The app's own update on Windows, under Wine, against the real rolling
# pre-release dev of the repository: an older dev build finds the
# newer one, downloads its setup, checks signature and checksum, runs it
# silently, and service and app come back as the new version.
#
#   one click: mode notify, NV_UPDATE_TUN=jetzt presses UPDATE NOW after the
#     lookup (the one-click path of the line and the settings page)
#   automatic: mode automatic, no click; installs once the service is idle
#
# Usage: tests/windows-update.sh OLD-SETUP.exe [shots-dir]
#   OLD-SETUP.exe: a dev build older than the release dev
# Fresh prefix, virtual X display, no sound.
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
old=${1:?usage: $0 OLD-SETUP.exe [shots-dir]}
shots=${2:-}
old=$(realpath "$old")
[ -n "$shots" ] && mkdir -p "$shots" && shots=$(realpath "$shots")
source tests/guard.sh
if [ -z "${NV_WINE_XVFB:-}" ]; then
  exec env -u WAYLAND_DISPLAY -u DISPLAY NV_WINE_XVFB=1 xvfb-run -a -s "-screen 0 1400x900x24" "$0" "$old" "$shots"
fi
source tests/guard.sh
headless_check
trap_signals

want=$(gh release view dev -R NurRobin/NurVoice --json name -q .name | awk '{print $NF}')
[ -n "$want" ] || { echo "no release dev"; exit 1; }
export WINEPREFIX=$root/target/tools/update-test-wine WINEDEBUG=-all
export WINEDLLOVERRIDES="mscoree,mshtml=;winepulse.drv,winealsa.drv=d"
logs=$root/target/tools/update-test-logs
rm -rf "$WINEPREFIX" "$logs"
mkdir -p "$WINEPREFIX" "$logs"
cleanup() {
  wineserver -k 2>/dev/null || true
}
trap 'rc=$?; cleanup; exit $rc' EXIT
wineboot -i >/dev/null 2>&1
wineserver -w
wine reg add 'HKCU\Software\Wine\X11 Driver' /v UseXRandR /d N /f >/dev/null
wineserver -k; wineserver -w

user=$(wine cmd /c 'echo %USERNAME%' 2>/dev/null | tr -d '\r')
home_w=$WINEPREFIX/drive_c/users/$user
app=$home_w/AppData/Local/Programs/NurVoice
cfgdir=$home_w/AppData/Roaming/NurVoice
data=$home_w/AppData/Local/NurVoice

fail=0
ok() { echo "ok   $*"; }
bad() { echo "FAIL $*"; fail=1; }
pids_of() {
  local p
  for p in $(pgrep -f "$1" || true); do
    if grep -qzx "WINEPREFIX=$WINEPREFIX" "/proc/$p/environ" 2>/dev/null; then printf '%s ' "$p"; fi
  done
}
runs() { [ -n "$(pids_of "$1")" ]; }
wait_for() { local i; for i in $(seq 1 "${2:-60}"); do eval "$1" && return 0; sleep 1; done; return 1; }
installed() { tr -d '\r\n' <"$app/VERSION" 2>/dev/null; }
shot() { [ -n "$shots" ] && import -window root "$shots/$1.png" 2>/dev/null || true; }

install_old() {
  wine "$old" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /NOSTART "/LOG=$(winepath -w "$logs/old-$1.log")"
  wait_for "! runs nurvoiced.exe && ! runs nurvoice-ui.exe" 30 || true
  rm -f "$data/update.toml"
  rm -rf "$data/update"
}

config() {  # $1: extra lines
  mkdir -p "$cfgdir"
  printf 'setup_done = true\nnotify = false\nsounds = false\nupdate_check = true\nupdate_channel = "dev"\n%s' "$1" >"$cfgdir/config.toml"
}

# $1 case name, the rest: env for the app
run_case() {
  local name=$1
  shift
  echo "-- $name"
  local before
  before=$(installed)
  echo "   installed $before, release dev is $want"
  [ "$before" != "$want" ] || { bad "$name: the old setup is not older"; return; }
  wine "$app/nurvoiced.exe" >"$logs/$name-daemon.log" 2>&1 &
  wait_for "runs nurvoiced.exe" 30 || bad "$name: service did not start"
  env "$@" wine "$app/nurvoice-ui.exe" >"$logs/$name-ui.log" 2>&1 &
  if wait_for "[ \"\$(installed)\" = '$want' ]" 300; then ok "$name: $before -> $(installed)"; else
    bad "$name: still $(installed) after 5 min"; grep -h 'update' "$logs/$name-ui.log" | tail -8; return
  fi
  grep -q "update: .* verified" "$logs/$name-ui.log" && ok "$name: signature and checksum checked" || bad "$name: no 'verified' in the log"
  sed -n 's/^\(update.*\)/   log: \1/p' "$logs/$name-ui.log" | head -6
  wait_for "runs nurvoiced.exe" 60 && ok "$name: service runs again" || bad "$name: service not started again"
  wait_for "runs nurvoice-ui.exe" 60 && ok "$name: app runs again" || bad "$name: app not started again"
  local v
  v=$(wine "$app/nurvoicectl.exe" --version 2>/dev/null | tr -d '\r')
  [ "$v" = "nurvoicectl $want" ] && ok "$name: nurvoicectl --version says $want" || bad "$name: nurvoicectl --version: $v"
  local setup_log
  setup_log=$(ls "$data"/update/*/*.log 2>/dev/null | head -1)
  [ -n "$setup_log" ] && grep -q "Installation process succeeded" "$setup_log" && ok "$name: the setup ran silently and succeeded" || bad "$name: no successful setup log"
  sleep 4
  shot "$name"
  wineserver -k 2>/dev/null || true
  sleep 1
}

install_old 1
config ""
run_case one-click NV_UPDATE_TUN=jetzt

install_old 2
config "update_auto = true
"
run_case automatic

if [ $fail = 0 ]; then echo "PASS windows update $want"; else echo "FAILED (logs: $logs)"; exit 1; fi
