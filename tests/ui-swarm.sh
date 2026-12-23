#!/usr/bin/env bash
# The devices page and the sharing of recordings in the real app, against a
# service that knows a whole swarm (tests/swarm-service.py): pictures of every
# state, and what the app asks of the service when it is used with the
# keyboard: opening a device, its rules and their locks, removing it, pairing,
# syncing, sharing a recording. Invisible: nested KWin, private D-Bus, own
# HOME and data folder; no daemon, microphone, GPU or network.
#
# Usage: tests/ui-swarm.sh SHOTS_DIR
#   pictures into SHOTS_DIR, named NN-state-{light,dark}[-en][-WxH].png
#   UI_SWARM_ONLY=regex   only the pictures and checks whose name matches
#   NURVOICE_BIN=dir: the program in dir instead of target/release
# Red when a picture is missing, the app panicked or asked for something
# else; what the pictures show has to be looked at.
# Needs: cargo build --release -p nurvoice-ui, Python with Pillow
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
mkdir -p "${1:?usage: tests/ui-swarm.sh SHOTS_DIR}"
export BIN=${NURVOICE_BIN:-$PWD/target/release} SHOTS=$(cd "$1" && pwd) GUARD=$PWD/tests/guard.sh LIB=$PWD/tests/perf-lib.sh
export UI_SWARM_ONLY=${UI_SWARM_ONLY:-.}
[ -x "$BIN/nurvoice-ui" ] || { echo "missing $BIN/nurvoice-ui (see Needs: above)"; exit 1; }
WORK=$(mktemp -d /tmp/nurvoice-swarm.XXXXXX)
export WORK TAG=swarm-${WORK##*.}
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
export NURVOICE_SOUND_SINK=nv_swarm_no_such_sink
nested_kwin 1500 1700
headless_check
red=0
SERVICE=""

# app NAME CASE LANG KEYS [ENV...]: the service with CASE, the app, KEYS typed
# into it (NV_TASTEN), a picture; the requests are in $WORK/log afterwards
app() {
  local name=$1 case=$2 lang=$3 keys=$4 node=true p n
  shift 4
  if [ -n "$SERVICE" ]; then kill "$SERVICE" 2>/dev/null || true; wait "$SERVICE" 2>/dev/null || true; fi
  : >"$WORK/log"
  python3 -I "$PWD/tests/swarm-service.py" "$WORK/nv.sock" "$case" "$lang" "$WORK/log" >"$WORK/service.out" 2>>"$WORK/service.log" &
  SERVICE=$!
  PIDS+=("$SERVICE")
  for _ in $(seq 50); do grep -q ready "$WORK/service.out" && break; sleep 0.1; done
  [[ $case == *off* ]] && node=false
  printf 'ui_language = "%s"\nnotify = false\nsounds = false\nmic = "nv_swarm_no_such_mic"\nsetup_done = true\nvault = false\n[node]\nenabled = %s\n' "$lang" "$node" >"$WORK/config.toml"
  env NURVOICE_DATA_DIR="$WORK/data" NURVOICE_SOCKET="$WORK/nv.sock" NURVOICE_CONFIG="$WORK/config.toml" \
    NV_ASSISTENT=nie NV_GROESSE=1360x820 NV_TASTEN="$keys" "$@" "$BIN/nurvoice-ui" >>"$WORK/ui.log" 2>&1 &
  p=$!
  # the first key comes after 1.5 s, then one every 0.3 s
  n=$(tr -cd , <<<"$keys" | wc -c)
  sleep "$(python3 -c "print(2.6 + 0.3 * $n)")"
  rm -f "$SHOTS/$name.png"
  for _ in 1 2 3; do
    spectacle -b -n -a -e -S -o "$SHOTS/$name.png" >/dev/null 2>&1 || true
    [ -s "$SHOTS/$name.png" ] && break
    sleep 0.5
  done
  kill "$p" 2>/dev/null || true
  wait "$p" 2>/dev/null || true
  if [ -s "$SHOTS/$name.png" ]; then echo "ok   $name.png"; else echo "RED: no picture $name"; red=1; fi
}

# shot NAME CASE LANG KEYS [ENV...]: one picture in light and one in dark
shot() {
  local name=$1
  shift
  [[ $name =~ $UI_SWARM_ONLY ]] || return 0
  app "$name-light" "$@"
  app "$name-dark" "$@" NV_DUNKEL=1
}

# asked NAME WHAT EXPECTED: the changes in the log, as "METHOD path body status"
asked() {
  local got
  [[ $1 =~ $UI_SWARM_ONLY ]] || return 0
  got=$(python3 -I -c '
import json, sys
for l in open(sys.argv[1]):
    r = json.loads(l)
    if not r["path"].endswith("/refresh"):
        path = r["path"].removeprefix("/local/v1/").replace("0b6c1f2e-5a51-4c7e-9a70-1d2f3a4b5c", "")
        print(r["method"], path, json.dumps(r["body"]), r["status"])' "$WORK/log")
  if [ "$got" = "$3" ]; then echo "ok   $2"; else echo "RED: $2"; echo "  expected: $3"; echo "  got:      $got"; red=1; fi
}

# inside NAME WHAT: the message at the bottom (the widest dark run of the light
# picture's lower half) keeps a margin to both edges of the window
inside() {
  [ -s "$SHOTS/$1.png" ] || return 0
  if python3 -I - "$SHOTS/$1.png" <<'PY'
import sys
from PIL import Image
im = Image.open(sys.argv[1]).convert("L")
w, h = im.size
best = (0, 0, 0)
for y in range(h // 2, h - 60):
    start = None
    for x in range(w + 1):
        dark = x < w and im.getpixel((x, y)) < 60
        if dark and start is None:
            start = x
        elif not dark and start is not None:
            best = max(best, (x - start, start, x))
            start = None
n, left, right = best
print(f"  message from {left} to {right} of {w}")
sys.exit(not (n > 200 and left >= 16 and right <= w - 16))
PY
  then echo "ok   $2"; else echo "RED: $2"; red=1; fi
}

s=(NV_EINSTELLUNGEN=1 NV_EINST_ZU=geraete)
tall=(NV_GROESSE=1360x1600)
small=(NV_GROESSE=960x560)
# from the rail: 1 tab the key that adds a device, 2 this device, 3 the next one ...
nth() { python3 -c "print(','.join(['tab'] * ($1 + 1)))"; }

shot 01-swarm swarm de "" "${s[@]}"
shot 02-swarm-whole swarm de "" "${s[@]}" "${tall[@]}"
shot 03-alone alone de "" "${s[@]}"
shot 04-sync-failed broken de "" "${s[@]}"
shot 05-nobody-there apart de "" "${s[@]}"
shot 06-contract contract de "" "${s[@]}"
shot 07-rules-unknown today de "" "${s[@]}"
shot 08-this-device swarm de "$(nth 1),return" "${s[@]}"
shot 09-locked swarm de "$(nth 4),return" "${s[@]}"
shot 10-pending swarm de "$(nth 7),return" "${s[@]}"
shot 11-server swarm de "$(nth 8),return" "${s[@]}"
shot 12-page-unknown today de "$(nth 2),return" "${s[@]}"
shot 13-remove swarm de "$(nth 5),return,tab,tab,return" "${s[@]}"
asked 13-remove "the question alone removes nothing" ""
shot 14-pair swarm de "tab,return" "${s[@]}"
shot 15-ticket swarm de "" "${s[@]}" NV_KOPPELN=Kiesel
shot 16-node-off off de "" "${s[@]}"
shot 17-pair-node-off off de "tab,return" "${s[@]}"
shot 18-old-service old de "" "${s[@]}"
shot 20-list swarm de ""
shot 21-recording swarm de "" NV_OFFEN=46
shot 22-received swarm de "" NV_OFFEN=44
shot 23-menu swarm de "rechts:600:206"
shot 24-menu-received swarm de "rechts:600:314"
shot 30-swarm-en swarm en "" "${s[@]}"
shot 31-locked-en swarm en "$(nth 4),return" "${s[@]}"
shot 32-list-en swarm en ""
shot 40-swarm-small swarm de "" "${s[@]}" "${small[@]}"
shot 41-this-device-small swarm en "$(nth 1),return" "${s[@]}" "${small[@]}"
shot 42-recording-small swarm de "" NV_OFFEN=46 "${small[@]}"
shot 43-names names de "" "${s[@]}"
shot 44-names-this-small names de "$(nth 1),return" "${s[@]}" "${small[@]}"
shot 45-names-locked-small names en "$(nth 4),return" "${s[@]}" "${small[@]}"
shot 46-long long de "" "${s[@]}" "${tall[@]}"
shot 47-long-this-small long de "$(nth 1),return" "${s[@]}" "${small[@]}"
shot 48-long-locked long de "$(nth 4),return" "${s[@]}"
shot 49-long-locked-small long en "$(nth 4),return" "${s[@]}" "${small[@]}"
shot 69-long-received long de "" NV_OFFEN=44 "${small[@]}"
shot 70-calls-nobody called de "" "${s[@]}" "${tall[@]}"
shot 71-partner-outside partner de "" "${s[@]}" "${tall[@]}"
shot 72-share-waits slow+swarm de "tab,tab,tab,tab,tab,tab,return" NV_OFFEN=46
shot 73-plays-on swarm de "links:1130:750,nix,nix,nix,tab,tab,tab,tab,tab,tab,return,nix,nix" NV_OFFEN=46

shot 74-sync-time-unknown restarted+swarm de "" "${s[@]}" "${tall[@]}"
shot 75-nobody-since-start restarted+apart en "" "${s[@]}" "${tall[@]}"

# used with the keyboard; on a device's page the first tab is the way back
if [[ 50-keys =~ $UI_SWARM_ONLY ]]; then
  app 50-restricted swarm de "$(nth 2),return,tab,tab,return" "${s[@]}"
  asked 50-keys "Kiesel keeps new recordings local" 'PATCH devices/02/rules {"share_new": false} 200'
  app 51-receives-nothing swarm de "$(nth 2),return,tab,tab,tab,tab,return" "${s[@]}"
  asked 50-keys "Kiesel receives nothing" 'PATCH devices/02/rules {"receive": false} 200'
  app 52-locked-keys swarm de "$(nth 4),return,tab,tab,return,escape" "${s[@]}"
  asked 50-keys "nothing loosens Falter from here" ""
  app 53-loosened swarm de "$(nth 1),return,tab,tab,return,tab,return" "${s[@]}"
  asked 50-keys "this device both ways" 'PATCH devices/01/rules {"share_new": false} 200
PATCH devices/01/rules {"share_new": true} 200'
  app 54-refused refuse+swarm de "$(nth 2),return,tab,tab,return" "${s[@]}"
  asked 50-keys "a refused change" 'PATCH devices/02/rules {"share_new": false} 503'
  app 55-cancelled swarm de "$(nth 5),return,tab,tab,return,return" "${s[@]}"
  asked 50-keys "cancel has the keyboard first" ""
  app 56-removed swarm de "$(nth 5),return,tab,tab,return,tab,return" "${s[@]}"
  asked 50-keys "Echo is removed, once" 'DELETE devices/05 null 200'
  app 57-not-removed refuse+swarm de "$(nth 5),return,tab,tab,return,tab,return" "${s[@]}"
  asked 50-keys "a refused removal" 'DELETE devices/05 null 503'
  app 58-already-gone removed+swarm de "$(nth 5),return,tab,tab,return,tab,return" "${s[@]}"
  asked 50-keys "a device that is gone already" 'DELETE devices/05 null 404'
  app 59-back swarm de "$(nth 5),return,escape" "${s[@]}"
  app 60-paired swarm de "tab,return,R,o,t,tab,tab,tab,return" "${s[@]}"
  asked 50-keys "a ticket for the typed name" 'Pair Rot {"own": true} 200'
  app 62-shared-by-menu swarm de "rechts:600:206,down,down,return"
  asked 50-keys "the row's menu shares a recording" 'PUT recordings/46/share {"shared": true} 200'
  app 63-shared-on-the-sheet swarm de "tab,tab,tab,tab,tab,tab,return" NV_OFFEN=46
  asked 50-keys "the sheet shares a recording" 'PUT recordings/46/share {"shared": true} 200'
  app 64-unpaired swarm de "$(nth 9),return,return" "${s[@]}"
  asked 50-keys "a guest is unpaired with the second press" 'Unpair Papierboot null 200'
  app 61-synced broken+swarm de "tab,tab,return" "${s[@]}"
  asked 50-keys "try again syncs" 'SyncNow  null 200'
fi
# the keyboard stays usable when the list changes under it (the recordings'
# menu opens only once Escape has closed the settings), a slow answer is
# waited for, and long names push nothing out of the window
if [[ 80-focus =~ $UI_SWARM_ONLY ]]; then
  wait=nix,nix,nix,nix,nix,nix,nix,nix
  menu=rechts:600:206,down,down,return
  shared='PUT recordings/46/share {"shared": true} 200'
  app 80-gone-under-the-focus gone@4+swarm de "$(nth 5),$wait,escape,nix,$menu" "${s[@]}"
  asked 80-focus "Escape works when the focused device is gone" "$shared"
  app 81-new-before-the-focus new@4+swarm de "$(nth 5),$wait,return,tab,tab,return,tab,return" "${s[@]}"
  asked 80-focus "the focus stays on Echo when a device comes before it" 'DELETE devices/05 null 200'
  app 82-guest-gone swarm de "$(nth 9),return,return,nix,nix,escape,nix,$menu" "${s[@]}"
  asked 80-focus "Escape works after a guest was unpaired" "Unpair Papierboot null 200
$shared"
  app 83-guest-kept swarm de "$(nth 9),return,backtab,return,escape,nix,$menu" "${s[@]}"
  asked 80-focus "Escape works after the unpairing was cancelled" "$shared"
  app 84-synced-escape broken+swarm de "tab,tab,return,nix,nix,nix,escape,nix,$menu" "${s[@]}"
  asked 80-focus "Escape works after the warning is gone" "SyncNow  null 200
$shared"
  app 85-share-slow slow+swarm de "tab,tab,tab,tab,tab,tab,return,return,backtab,return,$wait,return,$wait" NV_OFFEN=46
  asked 80-focus "a slow change of the sharing goes out once, and then back" "$shared
PUT recordings/46/share {\"shared\": false} 200"
  app 86-switch-in-reach names de "$(nth 1),return,nix,links:888:416" "${s[@]}" "${small[@]}"
  asked 80-focus "long names leave the switch in the window" 'PATCH devices/01/rules {"receive": true} 200'
fi
# a double click opens what was clicked and touches nothing that is there then,
# and the ways back that a key takes away with its own press
if [[ 90-clicks =~ $UI_SWARM_ONLY ]]; then
  w=nix,nix,nix
  for ms in 80 250 350; do
    app 90-double-rule-$ms swarm de "doppel:$ms:1100:357,$w" "${s[@]}"
    asked 90-clicks "a double click ($ms ms) on Kiesel's row changes no rule" ""
    app 91-double-switch-$ms swarm de "doppel:$ms:1217:419,$w" "${s[@]}"
    asked 90-clicks "a double click ($ms ms) on Folio's arrow changes no rule" ""
    app 92-double-unpair-$ms swarm de "doppel:$ms:1170:952,$w" "${s[@]}" "${tall[@]}"
    asked 90-clicks "a double click ($ms ms) on UNPAIR only asks" ""
    app 93-double-recording-$ms swarm de "doppel:$ms:1080:206,$w"
    asked 90-clicks "a double click ($ms ms) on a recording does not share it" ""
  done
  app 94-second-click-later swarm de "links:1100:357,nix,links:1100:357,$w" "${s[@]}"
  asked 90-clicks "a click of its own on the page counts" 'PATCH devices/02/rules {"share_new": false} 200'
  app 95-discarded swarm de "tab,return,R,o,t,tab,tab,tab,return,$w,tab,tab,return,$w,escape,nix,escape,nix,rechts:600:206,down,down,return" "${s[@]}"
  asked 90-clicks "Escape works after a code was discarded" 'Pair Rot {"own": true} 200
PUT recordings/46/share {"shared": true} 200'
  w=$w,$w,$w,$w
  app 95-paired-meanwhile paired@8+swarm de "tab,return,R,o,t,tab,tab,tab,return,nix,nix,nix,tab,$w,$w,escape,nix,escape,nix,rechts:600:206,down,down,return" "${s[@]}"
  asked 90-clicks "Escape works when COPY goes with the redeemed code" 'Pair Rot {"own": true} 200
PUT recordings/46/share {"shared": true} 200'
fi
# what is said when an answer comes late or not at all
if [[ 96-late =~ $UI_SWARM_ONLY ]]; then
  w=nix,nix,nix,nix,nix,nix,nix,nix
  app 96-late-removal slow+refuse+swarm de "$(nth 5),return,tab,tab,return,tab,return,escape,backtab,return,$w,nix" "${s[@]}"
  asked 96-late "a removal refused after its page was left" 'DELETE devices/05 null 503'
  app 97-late-rule slow+refuse+swarm de "$(nth 2),return,tab,tab,return,escape,$w" "${s[@]}"
  asked 96-late "a rule refused after its page was left" 'PATCH devices/02/rules {"share_new": false} 503'
  app 97-late-longest-name slow+refuse+longest de "$(nth 2),return,tab,tab,return,escape,$w" "${s[@]}" "${small[@]}"
  inside 97-late-longest-name "the message about the longest name is whole"
  inside 97-late-rule "a short message is found and whole"
fi
w=nix,nix,nix,nix,nix,nix,nix,nix
shot 98-service-ends dies@3+swarm de "$w,$w" "${s[@]}"
shot 99-service-ends-page dies@4+swarm en "$(nth 2),return,$w,$w" "${s[@]}"
if grep -i 'panicked' "$WORK/ui.log"; then echo "RED: the app panicked"; red=1; fi
if [ -s "$WORK/service.log" ]; then echo "RED: the test service failed"; tail -5 "$WORK/service.log"; red=1; fi
exit $red
INNER
