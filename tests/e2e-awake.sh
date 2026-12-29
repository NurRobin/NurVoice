#!/usr/bin/env bash
# The lock that keeps the screen on while the daemon records, against a
# stand-in for the desktop's service (examples/awake-server):
#  - none while idle; one while a dictation is held, a hands-free memo or a
#    gespräch runs, and one, not two, when they overlap
#  - gone at once when the recording ends, is a discarded tap or cannot
#    start, when the service stops, and when it is killed with -9
#  - without such a service on the bus recordings work as before
# Invisible: private D-Bus, test keyboard, null sinks, protocol stub.
# Usage: tests/e2e-awake.sh
# Needs: cargo build --release -p nurvoiced -p nurvoice-ipc --bins && cargo build --release -p nurvoice-platform --example awake-server
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh LIB=$PWD/tests/perf-lib.sh BIN=${NURVOICE_BIN:-$PWD/target/release}
for b in nurvoiced nurvoicectl fake-kbd asr-stub examples/awake-server; do
  [ -x "$BIN/$b" ] || { echo "missing $BIN/$b (see Needs: above)"; exit 1; }
done
WORK=$(mktemp -d /tmp/nurvoice-awake.XXXXXX)
export WORK TAG=awake-${WORK##*.} SINK=nv_awake_sink_${WORK##*.} MIC=nv_awake_mic_${WORK##*.}
mods=()
cleanup() {
  rc=$?
  for m in "${mods[@]}"; do pactl unload-module "$m" 2>/dev/null || true; done
  if [ $rc -eq 0 ]; then rm -rf "$WORK"; else echo "logs kept in $WORK"; fi
}
trap cleanup EXIT
mods+=("$(pactl load-module module-null-sink "sink_name=$SINK")")
mods+=("$(pactl load-module module-remap-source "master=$SINK.monitor" "source_name=$MIC")")
sleep 0.5
: >"$WORK/ggml-stub.bin"
cat >"$WORK/config.toml" <<CFG
mic = "$MIC"
meeting_sink = "$SINK"
model = "$WORK/ggml-stub.bin"
engine = "whisper"
notify = false
sounds = false
snippet_paste = false
vault = false
tray = false
ui_language = "en"
CFG
test_session bash <<'INNER'
set -euo pipefail
source "$GUARD"
source "$LIB"
trap_signals
PIDS=()
trap 'for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; end_jobs; end_bus_helpers' EXIT
fail() { echo "FAIL: $*"; echo "--- desktop"; cat "$WORK/server.log"; echo "--- daemon"; tail -40 "$WORK/daemon.log"; exit 1; }
pass() { echo "PASS: $*"; }
export NURVOICE_ASR_BIN=$BIN/asr-stub RUST_LOG=info,nurvoice_platform=debug
"$BIN/examples/awake-server" >"$WORK/server.log" 2>&1 & SRV=$!
PIDS+=("$SRV")
for _ in $(seq 50); do grep -q '^ready$' "$WORK/server.log" && break; sleep 0.1; done
held() { awk '/^hold/ {n++} /^(release|gone)/ {n--} END {print n + 0}' "$WORK/server.log"; }
holds() { grep -c '^hold' "$WORK/server.log" || true; }
want() {  # count, what
  for _ in $(seq 10); do [ "$(held)" = "$1" ] && return 0; sleep 0.1; done
  fail "$2: $(held) held, want $1"
}
# the default shortcuts: held is a dictation, tapped twice a memo
press() { kbd down ctrl; kbd down meta; kbd down space; }
release() { kbd up space; kbd up meta; kbd up ctrl; }
double_tap() { press; kbd sleep 40; release; kbd sleep 80; press; kbd sleep 40; release; }
test_kbd
test_daemon "$WORK/config.toml"
sleep 1
[ "$(holds)" = 0 ] || fail "held while idle"
press; want 1 "dictation held down"
grep -q '^hold 1 NurVoice: Recording$' "$WORK/server.log" || fail "name or reason"
sleep 1; want 1 "dictation held down"; release; want 0 "dictation ended"
pass "held dictation: held while it runs, gone after it; nothing while idle"
double_tap; sleep 1.5; want 1 "hands-free memo"
ctl status | grep -q '"long_recording": *true' || fail "no memo runs"
ctl meeting-start desktop >/dev/null; sleep 0.5; want 1 "memo and gespräch"
press; release; sleep 0.5; want 1 "memo stopped, gespräch runs"
ctl status | grep -q '"long_recording": *false' || fail "the memo still runs"
ctl meeting-stop >/dev/null; want 0 "both ended"
pass "hands-free memo and gespräch: one lock as long as either runs"
press; kbd sleep 40; release; sleep 1.2; want 0 "discarded tap"
mv "$WORK/ggml-stub.bin" "$WORK/away.bin"; n=$(holds)
press; sleep 0.3; release; want 0 "refused dictation"; [ "$(holds)" = "$n" ] || fail "held for a dictation that never started"
mv "$WORK/away.bin" "$WORK/ggml-stub.bin"
pass "a discarded tap and a refused dictation leave nothing"
double_tap; sleep 1.5; want 1 "memo before the stop"
kill "$D"; wait "$D" 2>/dev/null || true; want 0 "service stopped"
test_daemon "$WORK/config.toml"
double_tap; sleep 1.5; want 1 "memo before the kill"
kill -9 "$D"; wait "$D" 2>/dev/null || true; want 0 "service killed"
tail -1 "$WORK/server.log" | grep -q '^gone' || fail "not by the connection"
pass "stopping and killing the service in the middle of a recording lets go"
kill "$SRV"; wait "$SRV" 2>/dev/null || true
test_daemon "$WORK/config.toml"
n=$(ctl list 50 | python3 -I -c 'import json,sys; print(len(json.load(sys.stdin)))')
double_tap; sleep 2; press; release; sleep 1.5
[ "$(ctl list 50 | python3 -I -c 'import json,sys; print(len(json.load(sys.stdin)))')" -gt "$n" ] || fail "no recording without the service"
! grep -qE 'WARN.*screen|ERROR' "$WORK/daemon.log" || fail "noise in the log"
[ -z "$(ps -L -o comm= -p "$D" | grep -x awake)" ] || fail "a thread is left"
pass "a desktop without the service: recordings work, no thread left"
INNER
