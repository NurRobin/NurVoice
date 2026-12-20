#!/usr/bin/env bash
# config.toml is read strictly, and the daemon keeps running when it is wrong.
#  - a typo made while the service runs shows up in `nurvoicectl status`
#    (config_error) within moments and the service keeps running; fixing the
#    file takes the message away
#  - a typo and a restart keep the user's settings (the last good copy), above
#    all a retention of 0: the audio of an old schnipsel stays; without a good
#    copy the defaults run in safe mode and delete nothing
#  - the removed `dbus` key and the app's own keys are no error
#  - the node API opens no loopback port unless [node] bind names one
# Headless like the other tests: private D-Bus, own data folder and socket, no
# keyboard, protocol stub for transcription.
# Needs cargo build --release -p nurvoiced -p nurvoice-ipc --bins.
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export BIN=${NURVOICE_BIN:-$PWD/target/release}
WORK=$(mktemp -d /tmp/nurvoice-config.XXXXXX)
export WORK TAG=cfg-${WORK##*.}
trap 'rm -rf "$WORK"' EXIT

dbus-run-session -- bash <<'INNER'
set -euo pipefail
source tests/guard.sh
source tests/perf-lib.sh
trap_signals
trap 'end_jobs; end_bus_helpers' EXIT
headless_check
export XDG_DATA_HOME="$WORK/share" NURVOICE_ASR_BIN="$BIN/asr-stub"
fail() { echo "FAIL: $*" >&2; tail -30 "$WORK/daemon.log" >&2 || true; exit 1; }
pass() { echo "PASS: $*"; }
CFG=$WORK/config.toml
base='notify = false
sounds = false
overlay = false
tray = false
snippet_paste = false
mic = "nv_cfg_no_such_mic"
'
node_off() { printf '%s' "$base"; }
status_error() { ctl status | python3 -c 'import json,sys; print(json.load(sys.stdin).get("config_error", ""))'; }
wait_error() { # want: yes|no
  local e
  for _ in $(seq 100); do
    e=$(status_error)
    if [ "$1" = yes ] && [ -n "$e" ]; then echo "$e"; return 0; fi
    if [ "$1" = no ] && [ -z "$e" ]; then return 0; fi
    sleep 0.1
  done
  echo "$e"; return 1
}
save() { printf '%s' "$1" >"$CFG.tmp"; mv "$CFG.tmp" "$CFG"; }  # the app's way: write next to it, rename

# 1) a good file, then a typo while it runs, then the fix
save "$base"
test_daemon "$CFG"
[ -z "$(status_error)" ] || fail "an error for a good file: $(status_error)"
pid=$(ctl ping | python3 -c 'import json,sys; print(json.load(sys.stdin)["pid"])')
save "${base}souunds = true
"
err=$(wait_error yes) || fail "the typo did not show in the status"
[[ "$err" == *"unknown field \`souunds\`"* && "$err" == *"line 7"* ]] || fail "error text: $err"
[ "$(ctl ping | python3 -c 'import json,sys; print(json.load(sys.stdin)["pid"])')" = "$pid" ] || fail "the service did not keep running"
kill -0 "$D" || fail "the service ended"
save "$base"
wait_error no >/dev/null || fail "the error stayed after the fix: $(status_error)"
pass "a typo shows up in nurvoicectl status while the service runs on, the fix takes it away"

# 2) data loss: a typo and a restart used to bring the defaults back, and with
#    them "schnipsel keep their audio for 30 days", which deleted the audio of
#    an older schnipsel. The user's "for good" (0) must survive, and without
#    any good copy nothing may be deleted at all.
kill "$D"; wait "$D" 2>/dev/null || true
rm -rf "$WORK/data"
retain="snippet_audio_days = 0
memo_clipboard = false
"
save "${base}${retain}"
test_daemon "$CFG"     # a fresh archive, whose own rule is 30 days; the file says 0
[ "$(ctl status | python3 -c 'import json,sys; print(json.load(sys.stdin).get("snippet_audio_days"))')" = 0 ] || fail "the config's retention is not applied"
[ -f "$WORK/config.last-good.toml" ] || fail "no last good copy was kept"
[ "$(stat -c %a "$WORK/config.last-good.toml")" = 600 ] || fail "the copy is readable by others"
kill "$D"; wait "$D" 2>/dev/null || true
audio=$WORK/data/audio/2026/01/old-snippet.opus
mkdir -p "$(dirname "$audio")"
printf 'not really opus' >"$audio"
python3 -I - "$WORK/data/nurvoice.db" "$audio" <<'PY' || fail "could not add the old schnipsel"
import json, sqlite3, sys, time
db = sqlite3.connect(sys.argv[1])
old = int(time.time()) - 90 * 86400
cur = db.execute("INSERT INTO recordings (kind, project_id, created_at, duration_ms, status, title) VALUES ('snippet', 1, ?, 1000, 'done', 'old')", (old,))
rid = cur.lastrowid
db.execute("INSERT INTO tracks (recording_id, source, path) VALUES (?, ?, ?)", (rid, json.dumps({"Mic": {"target": None}}), sys.argv[2]))
db.execute("INSERT INTO transcripts (recording_id, created_at, model, params, raw_text, text, segments, elapsed_ms) VALUES (?, ?, 'm', '{}', 'alt', 'alt', '[]', 1)", (rid, old))
db.commit()
PY
saved_good=$(cat "$WORK/config.last-good.toml")
save "${base}${retain}souunds = true
"
test_daemon "$CFG"
err=$(status_error)
[[ "$err" == *"unknown field \`souunds\`"* ]] || fail "the typo is not reported: '$err'"
grep -q "running on the last good copy" "$WORK/daemon.log" || fail "the log does not say it runs on the last good copy"
[ "$(ctl status | python3 -c 'import json,sys; print(json.load(sys.stdin).get("snippet_audio_days"))')" = 0 ] || fail "the last good retention is not the one that runs"
sleep 2
[ -f "$audio" ] || fail "the typo deleted the audio of an old schnipsel"
[ "$(cat "$WORK/config.last-good.toml")" = "$saved_good" ] || fail "the broken file replaced the good copy"
# fixed: the file is fine, but the service still runs on the copy
save "${base}${retain}"
for _ in $(seq 100); do [ "$(ctl status | python3 -c 'import json,sys; print(json.load(sys.stdin).get("config_restart", False))')" = True ] && break; sleep 0.1; done
[ -z "$(status_error)" ] && [ "$(ctl status | python3 -c 'import json,sys; print(json.load(sys.stdin).get("config_restart", False))')" = True ] || fail "no 'restart needed' after the fix"
pass "a typo and a restart keep the user's retention (0) and the audio; the fix says restart needed"

kill "$D"; wait "$D" 2>/dev/null || true
rm "$WORK/config.last-good.toml"
save "${base}${retain}souunds = true
"
test_daemon "$CFG"
[[ "$(status_error)" == *"line "* ]] || fail "no error at start without a good copy"
grep -q "running on the defaults without deleting anything" "$WORK/daemon.log" || fail "the log does not say it runs on the defaults"
grep -q "retention: skipped" "$WORK/daemon.log" || fail "the retention was not skipped"
sleep 2
[ -f "$audio" ] || fail "defaults nobody chose deleted the audio of an old schnipsel"
pass "without a good copy the defaults run in safe mode: nothing is deleted, the status says why"

# the control: a rule the user really made does delete (the test can tell)
kill "$D"; wait "$D" 2>/dev/null || true
save "${base}snippet_audio_days = 30
"
test_daemon "$CFG"
for _ in $(seq 100); do [ -f "$audio" ] || break; sleep 0.1; done
[ ! -f "$audio" ] || fail "retention of 30 days did not delete the old schnipsel's audio (the test proves nothing)"
pass "control: the user's own 30-day rule deletes the old audio"

# 3) removed and app keys: no error, a warning for the removed one
kill "$D"; wait "$D" 2>/dev/null || true
save "${base}dbus = true
setup_done = true
update_check = false
[node]
[[node.wake_on_lan]]
mac = \"00:11:22:33:44:55\"
"
test_daemon "$CFG"
[ -z "$(status_error)" ] || fail "dbus or app keys count as errors: $(status_error)"
grep -q '`dbus` is no longer supported' "$WORK/daemon.log" || fail "no warning for dbus"
grep -q '`node.wake_on_lan` is no longer supported' "$WORK/daemon.log" || fail "no warning for wake_on_lan"
! busctl --user list 2>/dev/null | grep -q org.nurrobin.NurVoice || fail "the service is on the session bus"
pass "dbus (removed) and the app's own keys are accepted; nothing is offered on the bus"

# 4) node API: no loopback port unless asked
kill "$D"; wait "$D" 2>/dev/null || true
node='[node]
enabled = true
bonjour = false
tls_bind = ["127.0.0.1:0"]
'
save "${base}${node}"
test_daemon "$CFG"
grep -q "node API on \[\] (local)" "$WORK/daemon.log" || fail "a loopback port without asking: $(grep 'node API' "$WORK/daemon.log")"
kill "$D"; wait "$D" 2>/dev/null || true
save "${base}${node}bind = [\"127.0.0.1:0\"]
"
test_daemon "$CFG"
grep -qE "node API on \[127\.0\.0\.1:[0-9]+\] \(local\)" "$WORK/daemon.log" || fail "bind is not honoured: $(grep 'node API' "$WORK/daemon.log")"
pass "the node API opens no loopback port by default and keeps one a config names"

# 5) an address that cannot work is a config error at once, not a failed node later
kill "$D"; wait "$D" 2>/dev/null || true
save "${base}${node}bind = [\"0.0.0.0:7472\"]
"
test_daemon "$CFG"
err=$(status_error)
[[ "$err" == *"only on loopback"* && "$err" == *"line "* ]] || fail "a non-loopback bind is not reported: '$err'"
pass "a node address that cannot work shows up as a config error"
INNER
