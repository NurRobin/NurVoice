#!/usr/bin/env bash
# Memos and gespräche go to disk while they run (nurvoiced::spool):
#  1) kill -9 in the middle of a memo: after the restart the memo is in the
#     archive with what was recorded up to about a second before the kill
#  2) the same for a gespräch: both tracks, source and names
#  3) a memo stopped as usual is filed and leaves no spool folder
#  4) with SPOOL_MINUTES=n: a gespräch of n minutes; the daemon's PSS is
#     sampled every 30 s and must stay under SPOOL_PSS_MAX (60 MB)
# Invisible: private D-Bus, test keyboard, null sinks for microphone and
# desktop, test daemon with the protocol stub (no model).
# Usage: tests/e2e-spool.sh            SPOOL_MINUTES=30 tests/e2e-spool.sh
# Needs: cargo build --release -p nurvoiced -p nurvoice-ipc --bins; ffmpeg
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh PERF=$PWD/tests/perf.py LIB=$PWD/tests/perf-lib.sh
export BIN=${NURVOICE_BIN:-$PWD/target/release} SPOOL_MINUTES=${SPOOL_MINUTES:-0} SPOOL_PSS_MAX=${SPOOL_PSS_MAX:-60}
for b in nurvoiced nurvoicectl fake-kbd asr-stub; do
  [ -x "$BIN/$b" ] || { echo "missing $BIN/$b (see Needs: above)"; exit 1; }
done
WORK=$(mktemp -d /tmp/nurvoice-spool.XXXXXX)
export WORK TAG=spool-${WORK##*.} MICSINK=nv_spool_micsink_${WORK##*.} MIC=nv_spool_mic_${WORK##*.} DESK=nv_spool_desk_${WORK##*.}
grep -q 'NurVoice selftest.*LIBINPUT_IGNORE_DEVICE.*1' /etc/udev/rules.d/90-nurvoice-selftest.rules || exit 1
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
sounds = false
snippet_paste = false
vault = false
hotkey_snippet = "ctrl+alt+space"
hotkey_memo = "ctrl+alt+shift+space"
[node]
share = "blacklist"
CFG
# 20 s of a 300 Hz tone at -12 dBFS, played in a loop where audio is needed
python3 -I - "$WORK/tone.wav" <<'PY'
import math, struct, sys, wave
rate = 48000
w = wave.open(sys.argv[1], "wb"); w.setnchannels(1); w.setsampwidth(2); w.setframerate(rate)
w.writeframes(b"".join(struct.pack("<h", int(8192 * math.sin(2 * math.pi * 300 * i / rate))) for i in range(20 * rate)))
PY

dbus-run-session -- bash <<'INNER'
set -euo pipefail
source "$GUARD"
source "$LIB"
trap_signals
PIDS=()
trap 'for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; end_jobs; end_bus_helpers' EXIT
fail() { echo "FAIL: $*"; echo "--- daemon log ---"; tail -60 "$WORK/daemon.log"; exit 1; }
pass() { echo "PASS: $*"; }
export NURVOICE_ASR_BIN=$BIN/asr-stub RUST_LOG=info
test_kbd
start() {
  test_daemon "$WORK/config.toml"
  kbd "grabbed?"; read -r g <&"${KBD[0]}"; [ "$g" = grabbed ] || fail "test keyboard not grabbed"
}
memo_key() { kbd down ctrl; kbd down alt; kbd down shift; kbd down space; kbd up space; kbd up shift; kbd up alt; kbd up ctrl; }
play() {  # loops the tone into sink $1 until killed
  ( while :; do pw-play --target "$1" "$WORK/tone.wav" || sleep 1; done ) &
  PIDS+=("$!")
  LOOP=$!
}
stop_play() { kill "$LOOP" 2>/dev/null || true; pkill -f "pw-play --target $1" 2>/dev/null || true; }
newest() {  # "id kind duration_ms status tracks" of the newest recording
  ctl list 1 | python3 -c 'import json,sys; r=json.load(sys.stdin); r and print(r[0]["id"], r[0]["kind"], r[0]["duration_ms"], r[0]["status"])'
}
spooled() { find "$WORK/data/spool" -mindepth 1 -maxdepth 1 -type d 2>/dev/null | wc -l; }
wait_newest() {  # $1 kind, $2 previous id: waits until a newer recording of that kind is done
  for _ in $(seq 200); do
    read -r id kind ms st < <(newest || echo "0 - 0 -")
    [ "$id" -gt "$2" ] && [ "$kind" = "$1" ] && [ "$st" = done ] && return 0
    sleep 0.1
  done
  return 1
}

# 1) kill -9 in the middle of a memo
start
# no display of its own: the pill reaches no screen (it once sat on the real
# desktop through an inherited WAYLAND_DISPLAY, with this test's levels)
ov=$(ctl status | python3 -c 'import json,sys; print(json.load(sys.stdin).get("overlay"))')
[ "$ov" = notification ] || fail "the test daemon's pill goes to a display: overlay $ov"
pass "the test daemon has no display to draw its pill on (overlay $ov)"
prev=0
memo_key
play "$MICSINK"
sleep 8
[ "$(spooled)" = 1 ] || fail "no spool folder while the memo runs"
ls "$WORK"/data/spool/*/ | tr '\n' ' '; echo
kill -9 "$D"; wait "$D" 2>/dev/null || true
stop_play "$MICSINK"
pass "memo of 8 s killed with -9 while it ran"
start
wait_newest memo "$prev" || fail "the memo is not in the archive after the restart: $(newest)"
read -r id kind ms st < <(newest)
grep -q "recovered from" "$WORK/daemon.log" || fail "no recovery in the log"
[ "$ms" -ge 6000 ] && [ "$ms" -le 8500 ] || fail "recovered memo is $ms ms long, want 6 to 8.5 s"
[ "$(spooled)" = 0 ] || fail "the spool folder stayed after filing"
path=$(ctl transcripts "$id" >/dev/null; sqlite3 "$WORK/data/nurvoice.db" "SELECT path FROM tracks WHERE recording_id = $id")
secs=$(ffmpeg -v quiet -i "$WORK/data/$path" -f s16le -ac 1 -ar 16000 - | wc -c | awk '{print $1 / 32000}')
echo "    memo $id: $ms ms, file $path decodes to $secs s"
pass "after the restart the memo is in the archive ($ms ms of 8 s) and transcribed; the spool is empty"
prev=$id

# 2) the same for a gespräch
ctl meeting-start desktop Alex >/dev/null
play "$DESK"
sleep 7
kill -9 "$D"; wait "$D" 2>/dev/null || true
stop_play "$DESK"
start
wait_newest meeting "$prev" || fail "the gespräch is not in the archive after the restart: $(newest)"
read -r id kind ms st < <(newest)
tracks=$(sqlite3 "$WORK/data/nurvoice.db" "SELECT count(*) FROM tracks WHERE recording_id = $id")
meeting=$(sqlite3 "$WORK/data/nurvoice.db" "SELECT meeting FROM recordings WHERE id = $id")
[ "$tracks" = 2 ] || fail "recovered gespräch has $tracks tracks"
[[ "$meeting" == *Alex* ]] || fail "names lost: $meeting"
[ "$ms" -ge 5000 ] || fail "recovered gespräch is $ms ms long"
pass "after kill -9 the gespräch is in the archive: $ms ms, 2 tracks, names kept"
prev=$id

# 3) a memo stopped as usual
memo_key
play "$MICSINK"
sleep 5
memo_key
stop_play "$MICSINK"
wait_newest memo "$prev" || fail "the stopped memo was not filed: $(newest)"
read -r id kind ms st < <(newest)
[ "$ms" -ge 4500 ] && [ "$ms" -le 5800 ] || fail "stopped memo is $ms ms long, want about 5 s"
sleep 0.5
[ "$(spooled)" = 0 ] || fail "the spool folder stayed"
pass "a stopped memo is filed whole ($ms ms) and its spool folder is gone"
prev=$id

# A meeting started under a fallback must stay private even if the config
# has been repaired before the crash recovery runs.
kill "$D"; wait "$D" 2>/dev/null || true
cp "$WORK/config.toml" "$WORK/valid.toml"
printf 'bad = [\n' >"$WORK/config.toml"
start
ctl status | python3 -c 'import json,sys; assert json.load(sys.stdin).get("config_error")' || fail "no fallback"
ctl meeting-start desktop >/dev/null
play "$DESK"
sleep 6
kill -9 "$D"; wait "$D" 2>/dev/null || true
stop_play "$DESK"
# A second restricted start must leave every earlier spool byte alone.
spool_files=("$WORK"/data/spool/*/{meta.json,0.opus,1.opus})
sha256sum "${spool_files[@]}" >"$WORK/spool.sha256"
start
sleep 1
kill "$D"; wait "$D" 2>/dev/null || true
sha256sum --check --quiet "$WORK/spool.sha256" || fail "restricted startup touched a pending recording"
[ "$(sqlite3 "$WORK/data/nurvoice.db" 'SELECT max(id) FROM recordings')" = "$prev" ] || fail "restricted startup filed the spool"
pass "restricted restart leaves pending recordings untouched"
mv "$WORK/valid.toml" "$WORK/config.toml"
start
wait_newest meeting "$prev" || fail "restricted meeting not recovered"
read -r id kind ms st < <(newest)
[ "$(sqlite3 "$WORK/data/nurvoice.db" "SELECT exposed FROM recordings WHERE id = $id")" = 0 ] || fail "recovery exposed a restricted meeting"
prev=$id
pass "a restricted meeting stays local after a crash and a regular restart"

# 4) a long gespräch: memory of the daemon
if [ "$SPOOL_MINUTES" -gt 0 ]; then
  pss0=$(python3 -I "$PERF" pss "$D")
  ctl meeting-start desktop >/dev/null
  play "$DESK"
  LOOP_DESK=$LOOP
  play "$MICSINK"
  max=0
  for i in $(seq $((SPOOL_MINUTES * 2))); do
    sleep 30
    p=$(python3 -I "$PERF" pss "$D")
    max=$(python3 -c "print(max($max, $p))")
    [ $((i % 4)) = 0 ] && echo "    $((i / 2)) min: PSS $p MB"
  done
  ctl meeting-stop >/dev/null
  stop_play "$MICSINK"; LOOP=$LOOP_DESK; stop_play "$DESK"
  for _ in $(seq 600); do read -r id kind ms st < <(newest); [ "$id" -gt "$prev" ] && break; sleep 0.1; done
  [ "$kind" = meeting ] || fail "the long gespräch was not filed"
  echo "    gespräch of $((ms / 1000)) s filed; PSS of the daemon: $pss0 MB before, at most $max MB while it ran"
  python3 -c "import sys; sys.exit(not ($max < $SPOOL_PSS_MAX))" || fail "PSS $max MB above $SPOOL_PSS_MAX MB"
  pass "a gespräch of $SPOOL_MINUTES min keeps the daemon under $SPOOL_PSS_MAX MB PSS (at most $max MB)"
fi
INNER
