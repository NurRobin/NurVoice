#!/usr/bin/env bash
# First start on a machine that has not been set up, three cases, each with
# a fresh HOME and data folder:
#  - ohne-modell: no speech model on disk. The daemon starts and says so
#    in its status (model_missing) and refuses a dictation; the app opens
#    the setup assistant by itself, the top bar and the service page name
#    the missing model.
#  - ohne-rechte: the daemon may not open the keyboards nor /dev/uinput
#    (bwrap puts a file without permissions in their place). Its status is
#    no_access; the app shows the top bar, the service page and the
#    assistant's keyboard step.
#  - ohne-nvidia: neither the NVIDIA driver nor any graphics card is visible
#    (bwrap hides /proc/driver and /sys/class/drm from daemon and app). The
#    daemon picks the processor build of the transcription program (the
#    protocol stub under the names of the builds), the assistant suggests a
#    model for the processor.
# Pictures of each case, in English and German, into SHOTS_DIR/<case>/<lang>.
# Invisible: nested KWin, private D-Bus, test keyboard (the daemon takes no
# other), no microphone, no download, no model.
#
# Usage: tests/first-start.sh SHOTS_DIR
#   NURVOICE_BIN=dir: the programs in dir instead of target/release
# Red when the daemon does not start, its status or choice of program is
# not the expected one, a picture is missing or the app panicked.
# Needs: cargo build --release -p nurvoiced -p nurvoice-ipc -p nurvoice-ui --bins; bwrap
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export BIN=${NURVOICE_BIN:-$PWD/target/release} SHOTS=${1:?usage: tests/first-start.sh SHOTS_DIR} GUARD=$PWD/tests/guard.sh LIB=$PWD/tests/perf-lib.sh
for b in nurvoiced nurvoicectl nurvoice-ui fake-kbd asr-stub; do
  [ -x "$BIN/$b" ] || { echo "missing $BIN/$b (see Needs: above)"; exit 1; }
done
command -v bwrap >/dev/null || { echo "missing bwrap"; exit 1; }
WORK=$(mktemp -d /tmp/nurvoice-first.XXXXXX)
export WORK TAG=first-${WORK##*.}
trap 'rc=$?; if [ $rc -eq 0 ]; then rm -rf "$WORK"; else echo "logs kept in $WORK"; fi' EXIT

dbus-run-session -- bash <<'INNER'
set -euo pipefail
source "$GUARD"
source "$LIB"
trap_signals
PIDS=()
trap 'for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; end_jobs; end_bus_helpers' EXIT
nested_kwin 1400 900
headless_check
test_kbd
red=0
fail() { echo "RED: $*"; red=1; }

# a file nobody may open, put where the keyboards and /dev/uinput are
: >"$WORK/denied"; chmod 000 "$WORK/denied"
DENY=(bwrap --die-with-parent --dev-bind / / --tmpfs /dev/input --bind "$WORK/denied" /dev/input/event0 --bind "$WORK/denied" /dev/uinput --)
NO_GPU=(bwrap --die-with-parent --dev-bind / / --tmpfs /proc/driver --tmpfs /sys/class/drm --)
# the protocol stub under the names of the builds, next to a copy of the daemon
mkdir -p "$WORK/bin"
cp "$BIN/nurvoiced" "$WORK/bin/"
for v in cpu cuda vulkan; do cp "$BIN/asr-stub" "$WORK/bin/nurvoice-asr-$v"; done

case_start() {  # $1 case, $2 lang, $3 extra config lines
  C=$1; L=$2
  H=$WORK/$C-$L
  rm -rf "$H"; mkdir -p "$H/home"
  export HOME=$H/home XDG_CONFIG_HOME=$H/home/.config XDG_DATA_HOME=$H/home/.local/share XDG_CACHE_HOME=$H/home/.cache
  CFG=$H/config.toml
  printf 'ui_language = "%s"\nnotify = false\nsounds = false\nsnippet_paste = false\nmic = "nv_first_no_such_mic"\nhotkey_snippet = "ctrl+alt+space"\n%b' "$L" "$3" >"$CFG"
  OUT=$SHOTS/$C/$L
  mkdir -p "$OUT"
}
daemon() {  # $@: wrapper (bwrap ...) and the daemon binary
  : >"$H/daemon.log"
  env NURVOICE_DATA_DIR="$H/data" NURVOICE_CONFIG="$CFG" NURVOICE_SOCKET="$H/nv.sock" RUST_LOG="${DLOG:-info}" \
    NURVOICE_DEVICE_FILTER="NurVoice selftest kbd $TAG" NURVOICE_PASTE_NAME="NurVoice selftest paste $TAG" \
    "$@" >>"$H/daemon.log" 2>&1 &
  D=$!
  PIDS+=("$D")
  # a fresh archive runs its migrations first, which takes a while on a busy disk
  for _ in $(seq 1200); do grep -q "nurvoiced ready" "$H/daemon.log" && break; sleep 0.1; done
  grep -q "nurvoiced ready" "$H/daemon.log" || { fail "$C/$L: daemon did not start"; cat "$H/daemon.log"; return 1; }
  sleep 1
}
# a program under bwrap is a child of it: the program gets the signal first
stop_tree() {
  local c
  for c in $(pgrep -P "$1" 2>/dev/null); do stop_tree "$c"; done
  kill "$1" 2>/dev/null || true
}
daemon_stop() { stop_tree "$D"; wait "$D" 2>/dev/null || true; sleep 1; }
status() { NURVOICE_DATA_DIR="$H/data" NURVOICE_SOCKET="$H/nv.sock" "$BIN/nurvoicectl" "$@"; }
shot() {  # $1 name, the rest: wrapper and env for the app
  local name=$1 p
  shift
  env NURVOICE_DATA_DIR="$H/data" NURVOICE_SOCKET="$H/nv.sock" NURVOICE_CONFIG="$CFG" NURVOICE_SOUND_SINK=nv_first_no_such_sink \
    "$@" "$BIN/nurvoice-ui" >>"$H/ui.log" 2>&1 &
  p=$!
  sleep 3
  spectacle -b -n -f -o "$OUT/$name.png" >/dev/null 2>&1 || true
  stop_tree "$p"
  wait "$p" 2>/dev/null || true
  if [ -s "$OUT/$name.png" ]; then echo "ok   $C/$L/$name.png"; else fail "no picture $C/$L/$name"; fi
}
chord_down() { kbd down ctrl; kbd down alt; kbd down space; }
chord_up() { kbd up space; kbd up alt; kbd up ctrl; }

for L in en de; do
  echo "== ohne-modell ($L)"
  case_start ohne-modell "$L" ""
  daemon "$BIN/nurvoiced"
  s=$(status status)
  echo "status: $s"
  grep -qi 'model' "$H/daemon.log" && grep -i 'model' "$H/daemon.log" | head -3
  grep -q 'model_missing' <<<"$s" || fail "ohne-modell/$L: status without model_missing"
  # the assistant opens by itself; the picture after it is the main window behind it
  shot 01-start env
  shot 02-hauptfenster env NV_ASSISTENT=nie
  # what a dictation without a model does
  chord_down; sleep 1; chord_up; sleep 2
  grep -iE 'error|warn' "$H/daemon.log" | tail -3 || true
  grep -q 'dictation refused: no speech model' "$H/daemon.log" || fail "ohne-modell/$L: the dictation was not refused"
  shot 03-nach-diktat env NV_ASSISTENT=nie
  shot 04-einst-dienst env NV_ASSISTENT=nie NV_EINSTELLUNGEN=1 NV_EINST_ZU=dienst
  # the smallest window: the top bar folds, the problem stays a button
  shot 05-hauptfenster-960x560 env NV_ASSISTENT=nie NV_GROESSE=960x560
  daemon_stop

  echo "== ohne-rechte ($L)"
  # with a model file, so the top bar names the missing permission
  : >"$WORK/model.bin"
  case_start ohne-rechte "$L" "setup_done = true\nmodel = \"$WORK/model.bin\"\n"
  daemon "${DENY[@]}" "$BIN/nurvoiced"
  s=$(status status)
  echo "status: $s"
  grep -q 'no_access' <<<"$s" || fail "ohne-rechte/$L: status without no_access"
  shot 01-hauptfenster env NV_ASSISTENT=nie
  shot 02-einst-dienst env NV_ASSISTENT=nie NV_EINSTELLUNGEN=1 NV_EINST_ZU=dienst
  shot 03-assistent-tastatur env NV_ASSISTENT=tastatur
  shot 04-anleitung env NV_ASSISTENT=nie NV_EINST_ZU=anleitung
  shot 05-hauptfenster-960x560 env NV_ASSISTENT=nie NV_GROESSE=960x560
  daemon_stop

  echo "== ohne-nvidia ($L)"
  : >"$WORK/model.bin"
  case_start ohne-nvidia "$L" "model = \"$WORK/model.bin\"\n"
  DLOG=info,zbus=warn,tracing=off,nurvoiced::asr_process=debug daemon "${NO_GPU[@]}" "$WORK/bin/nurvoiced"
  echo "gpu: $(status gpu)"
  chord_down; sleep 1.5; chord_up; sleep 2
  pick=$(grep -o 'transcription program .*' "$H/daemon.log" | head -1 || true)
  echo "$pick"
  grep -q 'nurvoice-asr-cpu (cpu)' <<<"$pick" || fail "ohne-nvidia/$L: not the processor build: ${pick:-none started}"
  shot 01-assistent-modell "${NO_GPU[@]}" env NV_ASSISTENT=modell
  shot 02-einst-erkennung "${NO_GPU[@]}" env NV_ASSISTENT=nie NV_EINSTELLUNGEN=1 NV_EINST_ZU=erkennung
  shot 03-einst-modelle "${NO_GPU[@]}" env NV_ASSISTENT=nie NV_EINSTELLUNGEN=1 NV_EINST_ZU=modelle
  daemon_stop
  # the same daemon with the driver visible takes the CUDA build, when the machine has one
  if [ -e /proc/driver/nvidia/version ]; then
    case_start mit-nvidia "$L" "model = \"$WORK/model.bin\"\n"
    DLOG=info,zbus=warn,tracing=off,nurvoiced::asr_process=debug daemon "$WORK/bin/nurvoiced"
    chord_down; sleep 1.5; chord_up; sleep 2
    pick=$(grep -o 'transcription program .*' "$H/daemon.log" | head -1 || true)
    echo "with the driver: $pick"
    grep -q 'nurvoice-asr-cuda (cuda)' <<<"$pick" || fail "mit-nvidia/$L: not the CUDA build: ${pick:-none started}"
    daemon_stop
  fi
done
if grep -i 'panicked' "$WORK"/*/ui.log "$WORK"/*/daemon.log; then fail "a program panicked"; fi
exit $red
INNER
