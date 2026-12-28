#!/usr/bin/env bash
# Stopping the service while wl-copy still serves the last text: under the
# user's systemd with the [Service] settings of both unit files,
#  - the stop ends without a timeout or a SIGKILL
#  - the text can still be pasted afterwards, and after the next start
#  - wl-copy itself can be ended (the daemon's blocked signals are not passed on)
#  - the transcription child does not outlive the daemon, even one killed with -9
# Invisible: private D-Bus, nested KWin, test keyboard, null sink as
# microphone, test daemon with the protocol stub in transient units of its own.
# Usage: tests/service-stop.sh
# Needs: cargo build --release -p nurvoiced -p nurvoice-ipc --bins; wl-clipboard
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh PERF=$PWD/tests/perf.py LIB=$PWD/tests/perf-lib.sh
export BIN=${NURVOICE_BIN:-$PWD/target/release} UNITS="$PWD/dist/nurvoiced.service $PWD/packaging/linux/nurvoiced.service"
for b in nurvoiced nurvoicectl fake-kbd asr-stub; do
  [ -x "$BIN/$b" ] || { echo "missing $BIN/$b (see Needs: above)"; exit 1; }
done
WORK=$(mktemp -d /tmp/nurvoice-stop.XXXXXX)
export WORK TAG=stop-${WORK##*.} SINK=nv_stop_sink_${WORK##*.} MIC=nv_stop_mic_${WORK##*.}
mods=()
cleanup() {
  rc=$?
  for m in "${mods[@]}"; do pactl unload-module "$m" 2>/dev/null || true; done
  if [ $rc -eq 0 ]; then rm -rf "$WORK"; else echo "logs kept in $WORK"; fi
}
trap cleanup EXIT
mods+=("$(pactl load-module module-null-sink "sink_name=$SINK")")
mods+=("$(pactl load-module module-remap-source "master=$SINK.monitor" "source_name=$MIC")")
cat >"$WORK/config.toml" <<CFG
mic = "$MIC"
notify = false
sounds = false
snippet_paste = false
vault = false
hotkey_snippet = "ctrl+alt+space"
CFG
test_session bash <<'INNER'
set -euo pipefail
source "$GUARD"
source "$LIB"
trap_signals
PIDS=()
UNIT=nurvoice-test-$TAG
# the transient units live in the user's systemd, reached over the user's bus
sd() { DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus "$@"; }
teardown() {
  sd systemctl --user kill -s KILL "$UNIT-1" "$UNIT-2" 2>/dev/null || true
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done
  end_jobs
  end_bus_helpers
}
trap teardown EXIT
fail() { echo "FAIL: $*"; tail -40 "$WORK/daemon.log"; exit 1; }
pass() { echo "PASS: $*"; }
nested_kwin 800 600
test_kbd
# own processes of the test: they carry its archive folder in the environment
own() {  # $1 program name
  local p
  for p in $(pgrep -x "$1" || true); do
    grep -qzxF "NURVOICE_DATA_DIR=$WORK/data" "/proc/$p/environ" 2>/dev/null && echo "$p"
  done
  return 0
}
start() {  # $1 unit name, $2 unit file with the settings
  local props=() l
  while read -r l; do props+=(-p "$l"); done < <(sed -n '/^\[Service\]/,/^\[Install\]/p' "$2" | grep -E '^(KillMode|KillSignal|SendSIGKILL|TimeoutStopSec)=')
  : >"$WORK/daemon.log"
  sd systemd-run --user --quiet --collect --unit "$1" "${props[@]}" \
    -p "StandardOutput=append:$WORK/daemon.log" -p "StandardError=append:$WORK/daemon.log" \
    -E "PATH=$PATH" -E "WAYLAND_DISPLAY=$WAYLAND_DISPLAY" -E DISPLAY= -E RUST_LOG=info -E "DBUS_SESSION_BUS_ADDRESS=$DBUS_SESSION_BUS_ADDRESS" \
    -E "NURVOICE_DATA_DIR=$WORK/data" -E "NURVOICE_CONFIG=$WORK/config.toml" -E "NURVOICE_SOCKET=$WORK/nv.sock" \
    -E "NURVOICE_DEVICE_FILTER=NurVoice selftest kbd $TAG" -E "NURVOICE_PASTE_NAME=NurVoice selftest paste $TAG" \
    -E "NURVOICE_ASR_BIN=$BIN/asr-stub" "$BIN/nurvoiced"
  for _ in $(seq 100); do grep -q "nurvoiced ready" "$WORK/daemon.log" && break; sleep 0.1; done
  grep -q "nurvoiced ready" "$WORK/daemon.log" || fail "the daemon did not start"
  for _ in $(seq 50); do kbd "grabbed?"; read -r g <&"${KBD[0]}"; [ "$g" = grabbed ] && break; sleep 0.1; done
  [ "$g" = grabbed ] || fail "test keyboard not grabbed"
}
dictate() {  # sets CLIP
  local old
  old=$(own wl-copy)
  kbd down ctrl; kbd down alt; kbd down space; kbd up ctrl; kbd up alt
  sleep 0.3
  pw-play --target "$SINK" tests/voice/wav/s04.wav
  kbd up space
  for _ in $(seq 100); do COPY=$(own wl-copy); [ -n "$COPY" ] && [ "$COPY" != "$old" ] && break; sleep 0.1; done
  [ -n "$COPY" ] || fail "no wl-copy serves the text"
  CLIP=$(wl-paste -n)
  [ -n "$CLIP" ] || fail "the dictation is not in the clipboard"
}
n=0
for file in $UNITS; do
  n=$((n + 1))
  name=${file#"$PWD/"}
  start "$UNIT-$n" "$file"
  [ $n = 1 ] || { [ "$(wl-paste -n)" = "$CLIP" ] || fail "the next start emptied the clipboard"; pass "the text survives the next start"; }
  dictate
  [ -n "$(own asr-stub)" ] || fail "no transcription child to check"
  t0=$(date +%s%N)
  sd systemctl --user stop "$UNIT-$n"
  ms=$((($(date +%s%N) - t0) / 1000000))
  [ "$ms" -lt 3000 ] || fail "$name: the stop took $ms ms"
  log=$(sd journalctl --user --unit "$UNIT-$n" --no-pager -o cat)
  ! grep -qE 'timed out|SIGKILL' <<<"$log" || fail "$name: $log"
  [ -z "$(own nurvoiced)$(own asr-stub)" ] || fail "$name: the daemon or its child still runs"
  [ "$(wl-paste -n)" = "$CLIP" ] || fail "$name: the clipboard is lost"
  pass "$name: stopped in $ms ms, the text can still be pasted"
done
kill -TERM "$COPY"
for _ in $(seq 20); do [ -z "$(own wl-copy)" ] && break; sleep 0.1; done
[ -z "$(own wl-copy)" ] || fail "wl-copy ignores SIGTERM"
pass "wl-copy ends on SIGTERM"
start "$UNIT-2" "$file"
dictate
kill -9 "$(own nurvoiced)"
for _ in $(seq 30); do [ -z "$(own asr-stub)" ] && break; sleep 0.1; done
[ -z "$(own asr-stub)" ] || fail "the transcription child outlives a killed daemon"
pass "the transcription child ends with a killed daemon"
INNER
