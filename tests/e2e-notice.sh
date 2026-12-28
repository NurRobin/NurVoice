#!/usr/bin/env bash
# A click on a notification opens the recording it is about, end to end: a
# stand-in notification server (examples/notice-server), the test keyboard,
# a null sink as microphone, the real app in a nested KWin.
#  1) a memo that waits for the graphics card: the click starts the app with
#     that memo, the notification goes
#  2) the transcript takes the place of the waiting notice; the click brings
#     up the finished memo in the window that is open (minimized), no second one
#  3) three waiting memos: each click opens its own; one clicked twice in a
#     row with no window open starts one app
#  4) a memo records meanwhile: the click neither stops nor shortens it
#  5) deleting a recording takes its notice away; ending the daemon the rest
# Transcription is the protocol stub; the GPU rule never lets the queue run.
# Usage: tests/e2e-notice.sh [SHOTS_DIR]   (pictures of the app after 1 and 2)
#   NURVOICE_BIN=dir: the programs in dir instead of target/release
# Needs: cargo build --release -p nurvoiced -p nurvoice-ipc -p nurvoice-ui --bins && cargo build --release -p nurvoice-platform --example notice-server
#        a graphics card the daemon can watch, KWin, pactl
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh LIB=$PWD/tests/perf-lib.sh BIN=${NURVOICE_BIN:-$PWD/target/release} SHOTS=${1:-}
for b in nurvoiced nurvoicectl nurvoice-ui fake-kbd asr-stub examples/notice-server; do
  [ -x "$BIN/$b" ] || { echo "missing $BIN/$b (see Needs: above)"; exit 1; }
done
grep -q 'NurVoice selftest.*LIBINPUT_IGNORE_DEVICE.*1' /etc/udev/rules.d/90-nurvoice-selftest.rules || exit 1
WORK=$(mktemp -d /tmp/nurvoice-notice.XXXXXX)
export WORK TAG=notice-${WORK##*.}
SINK=nv_notice_sink_${WORK##*.} MIC=nv_notice_mic_${WORK##*.}
mods=()
cleanup() {
  rc=$?
  for m in "${mods[@]}"; do pactl unload-module "$m" 2>/dev/null || true; done
  if [ $rc -eq 0 ]; then rm -rf "$WORK"; else echo "logs kept in $WORK"; fi
}
trap cleanup EXIT
mods+=("$(pactl load-module module-null-sink sink_name=$SINK)")
mods+=("$(pactl load-module module-remap-source master=$SINK.monitor source_name=$MIC)")
sleep 0.5
export SINK
python3 -I - "$WORK/tone.wav" <<'PY'
import math, struct, sys, wave
w = wave.open(sys.argv[1], "wb"); w.setnchannels(1); w.setsampwidth(2); w.setframerate(48000)
w.writeframes(b"".join(struct.pack("<h", int(8192 * math.sin(2 * math.pi * 300 * i / 48000))) for i in range(3 * 48000)))
PY
[ -z "$SHOTS" ] || mkdir -p "$SHOTS"
: >"$WORK/ggml-stub.bin"
cat >"$WORK/config.toml" <<CFG
mic = "$MIC"
model = "$WORK/ggml-stub.bin"
engine = "whisper"
sounds = false
snippet_paste = false
vault = false
memo_clipboard = false
tray = false
ui_language = "en"
memo_now_max_secs = 0
gpu_idle_threshold_pct = 1
gpu_idle_minutes = 600
hotkey_snippet = "ctrl+alt+space"
hotkey_memo = "ctrl+alt+shift+space"
CFG

dbus-run-session -- bash <<'INNER'
set -euo pipefail
source "$GUARD"
source "$LIB"
trap_signals
PIDS=()
trap 'for p in "${PIDS[@]}" $(apps); do kill "$p" 2>/dev/null || true; done; end_jobs; end_bus_helpers' EXIT
fail() { echo "FAIL: $*"; echo "--- server"; cat "$WORK/server.log"; echo "--- daemon"; tail -40 "$WORK/daemon.log"; exit 1; }
pass() { echo "ok: $*"; }
# the app is a child of the daemon here, not of a systemd unit
unset INVOCATION_ID
export NURVOICE_ASR_BIN=$BIN/asr-stub RUST_LOG=info,nurvoiced=debug,nurvoice_platform=debug
# for the app the daemon starts
export NURVOICE_SOUND_SINK=nv_notice_no_such_sink NV_ASSISTENT=nie
nested_kwin 1400 900
coproc SRV { exec "$BIN/examples/notice-server" >"$WORK/server.log" 2>&1; }
SRV_IN=${SRV[1]}
PIDS+=("$SRV_PID")
for _ in $(seq 50); do grep -q '^ready$' "$WORK/server.log" && break; sleep 0.1; done
grep -q '^ready$' "$WORK/server.log" || fail "the stand-in server did not start"
srv() { echo "$*" >&"$SRV_IN"; }
test_kbd
test_daemon "$WORK/config.toml"

# the app's processes on this test's bus
apps() {
  local d
  for d in /proc/[0-9]*; do
    [ "$(cat "$d/comm" 2>/dev/null)" = nurvoice-ui ] || continue
    grep -qzxF "DBUS_SESSION_BUS_ADDRESS=$DBUS_SESSION_BUS_ADDRESS" "$d/environ" 2>/dev/null && echo "${d#/proc/}"
  done
  return 0
}
mark() { DLOG=$(wc -l <"$WORK/daemon.log"); SLOG=$(wc -l <"$WORK/server.log"); }
wait_for() {  # file, lines to skip, pattern, seconds
  for _ in $(seq $(($4 * 10))); do tail -n +"$(($2 + 1))" "$1" | grep -qE "$3" && return 0; sleep 0.1; done
  return 1
}
says() { wait_for "$WORK/server.log" "$SLOG" "$1" "${2:-5}"; }
shows() { wait_for "$WORK/daemon.log" "$DLOG" "the app shows recording Some\($1\)" "${2:-8}"; }
memo_key() { kbd down ctrl; kbd down alt; kbd down shift; kbd down space; kbd up space; kbd up shift; kbd up alt; kbd up ctrl; }
field() { ctl list 50 | python3 -I -c 'import json,sys; print(next((r[sys.argv[2]] for r in json.load(sys.stdin) if r["id"] == int(sys.argv[1])), "-"))' "$1" "$2"; }
newest() { ctl list 1 | python3 -I -c 'import json,sys; r=json.load(sys.stdin); print(r[0]["id"] if r else 0)'; }
memo() {  # records one; R its recording, N its notice
  mark
  memo_key; sleep "${1:-1.5}"; memo_key
  says '^notify .* Memo saved' || fail "no notice for the memo"
  R=$(newest)
  N=$(tail -n +"$((SLOG + 1))" "$WORK/server.log" | sed -n 's/^notify \([0-9]*\) .*Memo saved.*/\1/p' | tail -1)
  [ "$(field "$R" status)" = queued ] || fail "memo $R does not wait: $(field "$R" status)"
}
kwin_js() {
  printf '%s\n' "$1" >"$WORK/k.js"
  local id
  id=$(dbus-send --session --print-reply --dest=org.kde.KWin /Scripting org.kde.kwin.Scripting.loadScript string:"$WORK/k.js" string:nv$RANDOM | awk '/int32/ {print $2}')
  dbus-send --session --print-reply --dest=org.kde.KWin "/Scripting/Script$id" org.kde.kwin.Script.run >/dev/null
}
shot() { [ -z "$SHOTS" ] || { sleep 1; spectacle -b -n -f -o "$SHOTS/$1.png" >/dev/null 2>&1 || true; }; }
close_app() { local p; for p in $(apps); do kill "$p"; done; for _ in $(seq 30); do [ -z "$(apps)" ] && return 0; sleep 0.1; done; fail "the app does not end"; }

memo
grep -qE "^notify $N .*entry=nurvoice actions=default,.* Memo saved" "$WORK/server.log" ||
  fail "the notice has nothing to click: $(grep "^notify $N " "$WORK/server.log")"
[ -z "$(apps)" ] || fail "an app runs already"
mark; srv click "$N"
shows "$R" || fail "the click did not open memo $R"
says "^close $N\$" || fail "the notice stayed"
sleep 1
[ "$(apps | wc -l)" = 1 ] || fail "$(apps | wc -l) apps"
shot 1-waiting
pass "window closed: the click on the waiting notice starts the app with memo $R, the notice goes"

pw-play --target "$SINK" "$WORK/tone.wav" & sleep 0.3
memo 2
kwin_js "for (const w of workspace.windowList()) if (w.pid == $(apps)) w.minimized = true;"
mark; ctl now "$R" >/dev/null
says "^notify $N replaces=$N .* timeout=0 Transcript ready [|] stub" 10 || fail "the transcript did not take the place of notice $N"
app=$(apps)
says "^close" 1 && fail "the notice went although nobody looked"
mark; srv click "$N"
shows "$R" || fail "the click did not show memo $R"
[ "$(apps)" = "$app" ] || fail "another app started: $app, now $(apps)"
[ "$(field "$R" status)" = done ] || fail "memo $R is $(field "$R" status)"
kwin_js "for (const w of workspace.windowList()) if (w.pid == $app) w.minimized = false;"
shot 2-done
pass "window minimized: \"Transcript ready\" replaces the waiting notice, the click shows memo $R in the same window"

memo 1; r1=$R n1=$N
memo 1; r2=$R n2=$N
memo 1; r3=$R n3=$N
[ "$n1" != "$n2" ] && [ "$n2" != "$n3" ] || fail "notices share an id: $n1 $n2 $n3"
mark; srv click "$n2"; shows "$r2" || fail "notice $n2 did not open $r2"
close_app
mark; srv click "$n1"; srv click "$n3"
shows "$r1" || fail "notice $n1 did not open $r1"
shows "$r3" || fail "notice $n3 did not open $r3"
[ "$(apps | wc -l)" = 1 ] || fail "$(apps | wc -l) apps after two clicks in a row"
pass "three notices: each click opens its own recording, two in a row start one app"

memo 1; r=$R n=$N
mark; memo_key; sleep 1.5
srv click "$n"; shows "$r" || fail "no answer to a click during a recording"
sleep 1.5
ctl status | grep -q '"long_recording": *true' || fail "the click ended the recording"
memo_key
says '^notify .* Memo saved' || fail "the memo was not saved"
R=$(newest); ms=$(field "$R" duration_ms)
[ "$ms" -ge 2800 ] || fail "the memo is only $ms ms long"
n=$(tail -n +"$((SLOG + 1))" "$WORK/server.log" | sed -n 's/^notify \([0-9]*\) .*Memo saved.*/\1/p' | tail -1)
pass "a click while a memo records: it goes on ($ms ms)"

mark; ctl raw "{\"v\":1,\"method\":\"Delete\",\"params\":{\"id\":$R}}" >/dev/null
says "^close $n\$" || fail "the notice of deleted memo $R stayed"
memo 1
mark; kill "$D"
says "^close $N\$" || fail "the notice outlived the daemon"
pass "a deleted recording takes its notice along, the daemon the rest"
INNER
