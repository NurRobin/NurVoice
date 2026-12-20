#!/usr/bin/env bash
# config.toml is read strictly, and the daemon keeps running when it is wrong.
#  - a typo made while the service runs shows up in `nurvoicectl status`
#    (config_error) within moments and the service keeps running; fixing the
#    file takes the message away
#  - a service that starts on a wrong file runs on the defaults and says why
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

# 2) a wrong file at start: defaults and the reason
kill "$D"; wait "$D" 2>/dev/null || true
save "${base}beam_size = \"many\"
"
test_daemon "$CFG"
err=$(status_error)
[[ "$err" == *"line 7"* ]] || fail "no error for a wrong value at start: '$err'"
grep -q "running on the defaults" "$WORK/daemon.log" || fail "the log does not say it runs on the defaults"
pass "a wrong file at start runs on the defaults and the status says why"

# 3) removed and app keys: no error, a warning for the removed one
kill "$D"; wait "$D" 2>/dev/null || true
save "${base}dbus = true
setup_done = true
update_check = false
"
test_daemon "$CFG"
[ -z "$(status_error)" ] || fail "dbus or app keys count as errors: $(status_error)"
grep -q '`dbus` is no longer supported' "$WORK/daemon.log" || fail "no warning for dbus"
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
INNER
