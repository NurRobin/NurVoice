#!/usr/bin/env bash
# The daemon's tray symbol end to end, on a private D-Bus session with a
# stand-in tray host (examples/sni-watcher), the virtual test keyboard and a
# virtual microphone fed by a null sink; the desktop's tray never sees it:
#  - the symbol registers once the daemon is ready; tooltip "ready"
#  - the menu pauses dictation: the hotkey starts nothing, the tooltip and
#    the menu say so; resuming makes it work again
#  - holding the dictation chord: "recording", status NeedsAttention; a model
#    that does not load turns it into the error state afterwards
#  - "quit service" in the menu ends the daemon; its symbol leaves the bus
#  - tray = false: no symbol at all
# Transcription is the protocol stub with a model that fails to load; no
# model, no GPU.
# Usage: tests/e2e-tray.sh
#   NURVOICE_BIN=dir: the programs in dir instead of target/release
# Needs: cargo build --release -p nurvoiced --bins && cargo build --release -p nurvoice-platform --example sni-watcher
#        busctl, pactl
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh
BIN=${NURVOICE_BIN:-$PWD/target/release}
WORK=$(mktemp -d /tmp/nurvoice-tray.XXXXXX)
TAG=tray-${WORK##*.}
SINK=nv_tray_sink_${WORK##*.}
MIC=nv_tray_mic_${WORK##*.}
for b in nurvoiced fake-kbd asr-stub examples/sni-watcher; do
  [ -x "$BIN/$b" ] || { echo "missing $BIN/$b (see Needs: above)"; exit 1; }
done
export BIN WORK TAG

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

# there, or the daemon refuses the dictation before it records; the stub fails to load it
echo "no model" >"$WORK/fail-load.bin"
cat >"$WORK/config.toml" <<EOF
mic = "$MIC"
model = "$WORK/fail-load.bin"
notify = false
sounds = false
overlay = false
snippet_paste = false
min_snippet_ms = 0
ui_language = "en"
hotkey_snippet = "ctrl+alt+space"
hotkey_memo = ""
hotkey_meeting = ""
EOF
sed 's/^overlay = false$/overlay = false\ntray = false/' "$WORK/config.toml" >"$WORK/config-off.toml"

test_session bash <<'INNER'
set -euo pipefail
source "$GUARD"
source tests/perf-lib.sh
trap_signals
PIDS=()
trap 'for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; end_jobs; end_bus_helpers' EXIT
fail() { echo "FAIL: $*"; echo "--- daemon log"; cat "$WORK/daemon.log" 2>/dev/null; echo "--- watcher"; cat "$WORK/watcher.log"; exit 1; }
pass() { echo "ok: $*"; }
export NURVOICE_ASR_BIN=$BIN/asr-stub

"$BIN/examples/sni-watcher" >"$WORK/watcher.log" 2>&1 &
PIDS+=("$!")
for _ in $(seq 50); do grep -q '^ready$' "$WORK/watcher.log" && break; sleep 0.1; done
grep -q '^ready$' "$WORK/watcher.log" || fail "the stand-in tray host did not start"

wait_line() { # pattern seconds
  for _ in $(seq $(($2 * 10))); do grep -q "$1" "$WORK/watcher.log" && return 0; sleep 0.1; done
  return 1
}
item() { echo "org.kde.StatusNotifierItem-$D-1"; }
prop() { busctl --user --json=short get-property "$(item)" /StatusNotifierItem org.kde.StatusNotifierItem "$1"; }
tip() { prop ToolTip | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["data"][3])'; }
status() { prop Status | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["data"])'; }
labels() {
  busctl --user --json=short -- call "$(item)" /MenuBar com.canonical.dbusmenu GetLayout iias 0 -1 0 |
    python3 -I -c 'import json,sys; print("|".join(c["data"][1].get("label",{}).get("data","-") for c in json.load(sys.stdin)["data"][1][2]))'
}
menu_id() { # label
  busctl --user --json=short -- call "$(item)" /MenuBar com.canonical.dbusmenu GetLayout iias 0 -1 0 |
    python3 -I -c 'import json,sys
for c in json.load(sys.stdin)["data"][1][2]:
    if c["data"][1].get("label",{}).get("data") == sys.argv[1]: print(c["data"][0])' "$1"
}
click() { busctl --user call "$(item)" /MenuBar com.canonical.dbusmenu Event isvu "$(menu_id "$1")" clicked i 0 0; }
expect_tip() { # text seconds
  local t=""
  for _ in $(seq $(($2 * 10))); do t=$(tip); [ "$t" = "$1" ] && return 0; sleep 0.1; done
  fail "tooltip \"$t\", expected \"$1\""
}
hold_chord() { kbd down ctrl; kbd down alt; kbd down space; kbd up ctrl; kbd up alt; kbd sleep "$1"; kbd up space; }

test_kbd
test_daemon "$WORK/config.toml"
wait_line "^registered $(item)\$" 5 || fail "the symbol did not register"
expect_tip "ready" 3
[ "$(status)" = Active ] || fail "status $(status)"
[ "$(labels)" = "NurVoice: ready|open NurVoice|pause dictation|open note folder|-|quit service" ] || fail "menu $(labels)"
pass "the symbol registers when the daemon is ready: tooltip \"ready\", menu $(labels)"

click "pause dictation"
expect_tip "paused" 3
[ "$(labels)" = "NurVoice: paused|open NurVoice|resume dictation|open note folder|-|quit service" ] || fail "menu $(labels)"
hold_chord 600
sleep 1
grep -q "ignored, paused" "$WORK/daemon.log" || fail "the hotkey was not ignored while paused"
[ "$(tip)" = paused ] || fail "a recording started while paused: $(tip)"
click "resume dictation"
expect_tip "ready" 3
pass "pause from the menu: the hotkey starts nothing, resume brings it back"

kbd down ctrl; kbd down alt; kbd down space; kbd up ctrl; kbd up alt
expect_tip "recording" 3
[ "$(status)" = NeedsAttention ] || fail "status while recording: $(status)"
kbd sleep 800; kbd up space
expect_tip "error: the speech model does not load" 10
[ "$(status)" = NeedsAttention ] || fail "status after the failed load: $(status)"
pass "recording, then the error state of a model that does not load"

name=$(item)
click "quit service"
for _ in $(seq 100); do kill -0 "$D" 2>/dev/null || break; sleep 0.1; done
kill -0 "$D" 2>/dev/null && fail "the daemon still runs after \"quit service\""
wait_line "^gone $name\$" 5 || fail "the symbol stayed on the bus"
pass "\"quit service\" ends the daemon and takes the symbol away"

before=$(grep -c '^registered' "$WORK/watcher.log")
test_daemon "$WORK/config-off.toml"
sleep 2
[ "$(grep -c '^registered' "$WORK/watcher.log")" = "$before" ] || fail "tray = false still registered a symbol"
busctl --user list --json=short | grep -q "$(item)" && fail "tray = false still put an item on the bus"
pass "tray = false: no symbol"
INNER
