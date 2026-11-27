#!/usr/bin/env bash
# The Windows setup (packaging/windows/nurvoice.iss) under Wine, in a fresh
# prefix on a virtual X display, without sound and without the desktop:
#
#   /SILENT /NOSTART: programs in %LOCALAPPDATA%\Programs\NurVoice, Start menu
#     shortcut with the AppUserModelID NurRobin.NurVoice, autostart value,
#     Apps entry NurVoice_is1, the old install.ps1 entry and scripts gone,
#     nothing started
#   /VERYSILENT over it: an update; the service and the app start, the
#     service shows its tray symbol; the autostart the user switched off
#     stays off
#   /VERYSILENT again while both run: they are stopped (the tray symbol goes
#     with the service), replaced and started anew (other process ids)
#   the uninstaller /VERYSILENT: programs, shortcut, autostart, Apps entry
#     gone, the archive and the settings kept; with /PURGE they go too
#   the interactive wizard, clicked through with xdotool (license, folder,
#     ready, finish): the same files, and the app starts
#
# Usage: tests/windows-setup.sh [setup.exe] [shots-dir]
#   default: the newest target/packages/NurVoice-*-Setup.exe
#   shots-dir: screenshots of the wizard pages
# Needs: scripts/windows-cross.sh (or --no-build after one), wine, xvfb-run,
# xdotool, ImageMagick's import for screenshots.
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
setup=${1:-$(ls -t target/packages/NurVoice-*-Setup.exe 2>/dev/null | head -1)}
shots=${2:-}
[ -f "$setup" ] || { echo "no setup; build it with scripts/windows-cross.sh"; exit 1; }
setup=$(realpath "$setup")
[ -n "$shots" ] && mkdir -p "$shots" && shots=$(realpath "$shots")

# everything below on its own X display; never the desktop's (guard.sh
# remembers the desktop's before xvfb-run replaces DISPLAY)
source tests/guard.sh
if [ -z "${NV_WINE_XVFB:-}" ]; then
  exec env -u WAYLAND_DISPLAY -u DISPLAY NV_WINE_XVFB=1 xvfb-run -a -s "-screen 0 1280x800x24" "$0" "$setup" "$shots"
fi
source tests/guard.sh
headless_check
trap_signals

export WINEPREFIX=$root/target/tools/setup-test-wine WINEDEBUG=-all
# no Mono/Gecko prompts, no sound device (the daemon would open PipeWire)
export WINEDLLOVERRIDES="mscoree,mshtml=;winepulse.drv,winealsa.drv=d"
cleanup() { wineserver -k 2>/dev/null || true; }
trap 'rc=$?; cleanup; exit $rc' EXIT
rm -rf "$WINEPREFIX"
mkdir -p "$WINEPREFIX"
wineboot -i >/dev/null 2>&1
wineserver -w
# Slint 1.18 divides by the refresh rate Wine reports through XRandR (0 Hz on Xvfb)
wine reg add 'HKCU\Software\Wine\X11 Driver' /v UseXRandR /d N /f >/dev/null
# the X11 driver reads it when the prefix starts
wineserver -k; wineserver -w

user=$(wine cmd /c 'echo %USERNAME%' 2>/dev/null | tr -d '\r')
home_w=$WINEPREFIX/drive_c/users/$user
app=$home_w/AppData/Local/Programs/NurVoice
lnk="$home_w/AppData/Roaming/Microsoft/Windows/Start Menu/Programs/NurVoice.lnk"
data=$home_w/AppData/Local/NurVoice
config=$home_w/AppData/Roaming/NurVoice
run_key='HKCU\Software\Microsoft\Windows\CurrentVersion\Run'
uninst_key='HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall'

fail=0
ok() { echo "ok   $*"; }
bad() { echo "FAIL $*"; fail=1; }
check() { local what=$1; shift; if "$@"; then ok "$what"; else bad "$what"; fi; }
reg_has() { wine reg query "$1" ${2:+/v "$2"} >/dev/null 2>&1; }
# Windows processes of this prefix by image name (their command lines name the exe)
pids_of() {
  local p
  for p in $(pgrep -f "$1" || true); do
    if grep -qzx "WINEPREFIX=$WINEPREFIX" "/proc/$p/environ" 2>/dev/null; then printf '%s ' "$p"; fi
  done
}
runs() { [ -n "$(pids_of "$1")" ]; }
none_runs() { ! runs nurvoiced.exe && ! runs nurvoice-ui.exe && ! runs nurvoice-asr.exe; }
no_value() { ! wine reg query "$1" ${2:+/v "$2"} >/dev/null 2>&1; }
wait_for() { local i; for i in $(seq 1 "${2:-60}"); do eval "$1" && return 0; sleep 0.5; done; return 1; }
# the setup returns when it is done; its children (the started programs) go on
install() { n=$((n + 1)); wine "$setup" "$@" /SUPPRESSMSGBOXES /NORESTART "/LOG=$(winepath -w "$WINEPREFIX/setup-$n.log")"; }
n=0
lnk_app_id() { iconv -f UTF-16LE -t UTF-8 <"$lnk" 2>/dev/null | tr -c '[:print:]' '\n' | grep -q 'NurRobin.NurVoice'; }

echo "== $setup"
echo "-- leftovers of an install.ps1 installation"
mkdir -p "$app"
echo old >"$app/install.ps1"; echo old >"$app/uninstall.ps1"
wine reg add "$uninst_key\\NurVoice" /v DisplayName /d NurVoice /f >/dev/null
wine reg add "$run_key" /v NurVoice /d "\"C:\\users\\$user\\AppData\\Local\\Programs\\NurVoice\\nurvoiced.exe\"" /f >/dev/null
mkdir -p "$data/archive" "$data/models" "$config"
echo rec >"$data/archive/1.opus"; echo m >"$data/models/m.bin"; echo 'model = "x"' >"$config/config.toml"

echo "-- /SILENT /NOSTART: first installation"
install /SILENT /NOSTART
for f in nurvoiced.exe nurvoice-ui.exe nurvoice-asr.exe nurvoicectl.exe vcruntime140.dll msvcp140.dll LICENSE.txt THIRD-PARTY-LICENSES.md VERSION unins000.exe; do
  [ -f "$app/$f" ] || bad "missing $f"
done
ok "programs in AppData/Local/Programs/NurVoice ($(cat "$app/VERSION"))"
check "install.ps1 leftovers removed" test ! -e "$app/install.ps1" -a ! -e "$app/uninstall.ps1"
check "Start menu shortcut" test -f "$lnk"
# Wine's IShellLink saves no property store block, so the AppUserModelID
# (Inno's [Icons] AppUserModelID) only shows in a shortcut made on Windows
if lnk_app_id; then ok "shortcut carries AppUserModelID NurRobin.NurVoice"
else echo "note shortcut without property store: Wine does not save one (check on Windows)"; fi
check "autostart value (install.ps1's, kept)" reg_has "$run_key" NurVoice
check "Apps entry NurVoice_is1" reg_has "$uninst_key\\NurVoice_is1" DisplayName
check "install.ps1's Apps entry removed" no_value "$uninst_key\\NurVoice"
check "nothing started (/NOSTART)" none_runs
check "no admin: nothing under Program Files" test ! -e "$WINEPREFIX/drive_c/Program Files/NurVoice" -a ! -e "$WINEPREFIX/drive_c/Program Files (x86)/NurVoice"

echo "-- /VERYSILENT update after the autostart was switched off: starts both"
wine reg delete "$run_key" /v NurVoice /f >/dev/null
install /VERYSILENT
check "service started" wait_for "runs nurvoiced.exe"
check "app started" wait_for "runs nurvoice-ui.exe"
check "autostart stays off on an update" no_value "$run_key" NurVoice
sleep 3
old_d=$(pids_of nurvoiced.exe) old_u=$(pids_of nurvoice-ui.exe)
check "the app keeps running (no crash on start)" runs nurvoice-ui.exe
check "the service shows its tray symbol" wait_for "grep -q 'tray symbol shown' '$data/logs/nurvoiced.log'" 20

echo "-- /VERYSILENT while both run: stopped, replaced, started again"
touch -d '2000-01-01' "$app/nurvoiced.exe"
install /VERYSILENT
check "service runs again" wait_for "runs nurvoiced.exe"
check "app runs again" wait_for "runs nurvoice-ui.exe"
new_d=$(pids_of nurvoiced.exe) new_u=$(pids_of nurvoice-ui.exe)
check "service is a new process ($old_d -> $new_d)" test "$old_d" != "$new_d"
check "app is a new process ($old_u -> $new_u)" test "$old_u" != "$new_u"
check "nurvoiced.exe replaced" test "$(stat -c %Y "$app/nurvoiced.exe")" -gt 946684800
check "the stopped service took its tray symbol away" grep -q 'tray symbol removed' "$data/logs/nurvoiced.log"

echo "-- uninstall /VERYSILENT: programs go, data stays"
wine "$app/unins000.exe" /VERYSILENT /SUPPRESSMSGBOXES
# the uninstaller runs from a copy in the temp folder and returns at once
check "uninstaller finished" wait_for "[ ! -e '$app' ]" 120
sleep 1
check "programs removed" test ! -e "$app"
check "shortcut removed" test ! -e "$lnk"
check "autostart removed" no_value "$run_key" NurVoice
check "Apps entry removed" no_value "$uninst_key\\NurVoice_is1"
check "nothing of NurVoice runs" none_runs
check "archive kept" test -f "$data/archive/1.opus"
check "models kept" test -f "$data/models/m.bin"
check "settings kept" test -f "$config/config.toml"

echo "-- reinstall, uninstall /VERYSILENT /PURGE: data goes too"
install /VERYSILENT /NOSTART
check "reinstalled" test -f "$app/nurvoiced.exe"
check "a first installation writes the autostart" reg_has "$run_key" NurVoice
wine reg query "$run_key" /v NurVoice 2>/dev/null | tr -d '\r' | grep -q '"C:\\users\\.*\\Programs\\NurVoice\\nurvoiced.exe"' && ok "autostart is the quoted path" || bad "autostart value $(wine reg query "$run_key" /v NurVoice 2>/dev/null | tr -d '\r' | grep NurVoice)"
wine "$app/unins000.exe" /VERYSILENT /SUPPRESSMSGBOXES /PURGE
wait_for "[ ! -e '$app' ]" 120 || true
sleep 2
check "programs removed" test ! -e "$app"
check "archive and models removed" test ! -e "$data"
check "settings removed" test ! -e "$config"

echo "-- the wizard, by keyboard"
shot() { [ -n "$shots" ] && import -window root "$shots/$1.png" 2>/dev/null || true; }
win_of() { xdotool search --name "$1" 2>/dev/null | head -1; }
wine "$setup" "/LOG=$(winepath -w "$WINEPREFIX/wizard.log")" &
wiz=$!
check "wizard window" wait_for "[ -n \"\$(win_of 'Setup - NurVoice')\" ]" 60
w=$(win_of 'Setup - NurVoice')
key() { xdotool windowactivate --sync "$w" 2>/dev/null || true; xdotool key --window "$w" "$@"; sleep 1.5; }
sleep 2; shot 1-license
key alt+a        # I accept the agreement
key Return       # Next -> folder
shot 2-folder
key Return       # Next -> ready
shot 3-ready
key Return       # Install
check "installed by the wizard" wait_for "[ -f '$app/unins000.exe' ]" 120
sleep 3; shot 4-finish
key Return       # Finish (with "Start NurVoice" ticked)
wait $wiz || true
check "wizard: shortcut" test -f "$lnk"
check "wizard: app started" wait_for "runs nurvoice-ui.exe"
check "wizard: service started" wait_for "runs nurvoiced.exe"
shot 5-app

if [ $fail = 0 ]; then echo "PASS windows setup"; else echo "FAILED (logs: $WINEPREFIX/*.log)"; exit 1; fi
