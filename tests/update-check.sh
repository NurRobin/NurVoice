#!/usr/bin/env bash
# The update notice of the app (crates/nurvoice-ui/src/update.rs) against a
# local release server that counts its requests, with a set clock (NV_UHR).
# Invisible: nested KWin, private D-Bus, own HOME and data folder, no daemon.
#
#   without update_check: no request at all
#   on: one request at the start, none again within 24 hours, the next after
#     24 hours; the line names the version and is closed per version
#   404, a broken answer and a server that never answers show nothing and
#     leave one line in the log; the request carries no id
#   a program under /usr (NV_PROGRAMM) never asks, the assistant does not
#     ask either; the assistant's YES writes update_check = true
#
# Usage: tests/update-check.sh [shots-dir]
#   shots-dir: screenshots into <shots-dir>/en and <shots-dir>/de (else only en, no pictures)
#   NURVOICE_BIN=dir: the programs in dir instead of target/release
# Needs: cargo build --release -p nurvoice-ui
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export BIN=${NURVOICE_BIN:-$PWD/target/release} SHOTS=${1:-} GUARD=$PWD/tests/guard.sh LIB=$PWD/tests/perf-lib.sh
[ -x "$BIN/nurvoice-ui" ] || { echo "missing $BIN/nurvoice-ui (see Needs: above)"; exit 1; }
WORK=$(mktemp -d /tmp/nurvoice-update.XXXXXX)
export WORK TAG=upd-${WORK##*.}
trap 'rc=$?; if [ $rc -eq 0 ]; then rm -rf "$WORK"; else echo "logs kept in $WORK"; fi' EXIT

cat >"$WORK/server.py" <<'PY'
# counts every request into a log: path and the header names it carried
import http.server, sys, time
log, portfile = sys.argv[1], sys.argv[2]
ANSWERS = {
    "/latest": (200, b'{"tag_name":"v9.9.0","html_url":"https://example.com/releases/tag/v9.9.0","assets":[]}'),
    "/next": (200, b'{"tag_name":"v9.10.0","html_url":"https://example.com/releases/tag/v9.10.0"}'),
    "/broken": (200, b'{"tag_name":"v9.'),
}
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        names = ",".join(sorted(k.lower() for k in self.headers.keys()))
        with open(log, "a") as f:
            f.write(f"{self.path} {self.headers.get('User-Agent', '')} {names}\n")
        if self.path == "/silent":
            time.sleep(9)
            return
        code, body = ANSWERS.get(self.path, (404, b'{"message":"Not Found"}'))
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *a):
        pass
s = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
open(portfile, "w").write(str(s.server_address[1]))
s.serve_forever()
PY

dbus-run-session -- bash <<'INNER'
set -euo pipefail
source "$GUARD"
source "$LIB"
trap_signals
PIDS=()
trap 'for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; end_jobs; end_bus_helpers' EXIT
mkdir -p "$WORK/home"
export HOME=$WORK/home XDG_CONFIG_HOME=$WORK/home/.config XDG_DATA_HOME=$WORK/home/.local/share XDG_CACHE_HOME=$WORK/home/.cache
export NURVOICE_SOCKET=$WORK/missing.sock NURVOICE_SOUND_SINK=nv_upd_no_such_sink
nested_kwin 1400 1520
headless_check
python3 -I "$WORK/server.py" "$WORK/requests.log" "$WORK/port" &
PIDS+=("$!")
for _ in $(seq 50); do [ -s "$WORK/port" ] && break; sleep 0.1; done
PORT=$(cat "$WORK/port")
URL=http://127.0.0.1:$PORT
T0=1893456000   # 2030-01-01, far from the real clock
H=3600
red=0
fail() { echo "RED: $*"; red=1; }
count() { if [ -f "$WORK/requests.log" ]; then wc -l <"$WORK/requests.log"; else echo 0; fi; }
expect() {  # $1 wanted count, $2 what
  local n; n=$(count)
  if [ "$n" = "$1" ]; then echo "ok   $2 (requests: $n)"; else fail "$2: $n requests, wanted $1"; fi
}

for LANG_UI in en de; do
  [ "$LANG_UI" = de ] && [ -z "$SHOTS" ] && break
  OUT=${SHOTS:+$SHOTS/$LANG_UI}
  [ -n "$OUT" ] && mkdir -p "$OUT"
  rm -f "$WORK/requests.log"
  export NURVOICE_DATA_DIR=$WORK/data-$LANG_UI NURVOICE_CONFIG=$WORK/config-$LANG_UI.toml
  STAND=$NURVOICE_DATA_DIR/update.toml
  LOG=$WORK/ui-$LANG_UI.log
  conf() {  # $1 endpoint path, $2 "on" for update_check = true
    printf 'ui_language = "%s"\nnotify = false\nsounds = false\nsetup_done = true\nupdate_url = "%s%s"\n' "$LANG_UI" "$URL" "$1" >"$NURVOICE_CONFIG"
    [ "${2:-}" = on ] && echo 'update_check = true' >>"$NURVOICE_CONFIG"
    true
  }
  # $1 seconds, $2 screenshot name or -, the rest: env for the app
  app() {
    local secs=$1 shot=$2 p
    shift 2
    env NV_ASSISTENT=nie "$@" "$BIN/nurvoice-ui" >>"$LOG" 2>&1 &
    p=$!
    sleep "$secs"
    if [ "$shot" != - ] && [ -n "$OUT" ]; then
      spectacle -b -n -f -o "$OUT/$shot.png" >/dev/null 2>&1 || echo "no picture $shot"
    fi
    kill "$p" 2>/dev/null || true
    wait "$p" 2>/dev/null || true
  }
  logged() { grep -c "update check: $1" "$LOG" || true; }

  echo "== $LANG_UI"
  conf /latest
  app 3 - NV_UHR=$T0
  expect 0 "no update_check in the config: no request"
  app 3 10-daten-aus NV_UHR=$T0 NV_EINSTELLUNGEN=1 NV_EINST_ZU=daten NV_GROESSE=1360x1460
  expect 0 "the page data with the check off: no request"

  conf /latest on
  app 3 01-zeile NV_UHR=$T0
  expect 1 "on: one request at the start"
  grep -q 'neueste = "9.9.0"' "$STAND" || fail "update.toml lacks the version: $(cat "$STAND" 2>/dev/null)"
  grep -q "geprueft = $T0" "$STAND" || fail "update.toml lacks the time of the request"
  # nothing but the request: no id, no query, a plain user agent
  read -r path agent names < <(tail -1 "$WORK/requests.log")
  [ "$path" = /latest ] && [ "$agent" = nurvoice ] || fail "request $path with user agent $agent"
  for n in ${names//,/ }; do
    case $n in accept|accept-encoding|connection|host|user-agent) ;; *) fail "unexpected header $n" ;; esac
  done
  app 3 02-zeile-gespeichert NV_UHR=$((T0 + 23 * H))
  expect 1 "23 hours later: no second request"
  app 3 03-einstellungen NV_UHR=$((T0 + 23 * H)) NV_EINSTELLUNGEN=1 NV_EINST_ZU=updates NV_GROESSE=1360x1460
  app 3 04-daten-an NV_UHR=$((T0 + 23 * H)) NV_EINSTELLUNGEN=1 NV_EINST_ZU=daten NV_GROESSE=1360x1460
  app 3 05-weggeklickt NV_UHR=$((T0 + 23 * H)) NV_DATEN=update-weg
  grep -q 'weggeklickt = \["9.9.0"\]' "$STAND" || fail "the closed version is not kept: $(cat "$STAND")"
  expect 1 "closing the line asks nothing"
  app 3 - NV_UHR=$((T0 + 24 * H))
  expect 2 "24 hours later: the next request"
  conf /next on
  app 3 06-naechste-version NV_UHR=$((T0 + 48 * H))
  expect 3 "48 hours: a newer version than the closed one"
  grep -q 'neueste = "9.10.0"' "$STAND" || fail "9.10.0 not taken"
  [ "$(logged 'newest release')" = 3 ] || fail "not one log line per answer"

  for case in "/missing:no published release (404)" "/broken:unexpected answer" "/silent:no answer within 5 s"; do
    path=${case%%:*} want=${case#*:}
    conf "$path" on
    before=$(logged "$want")
    i=$(( $(count) + 1 ))
    t=$((T0 + (48 + 24 * i) * H))
    start=$(date +%s.%N)
    if [ "$path" = /silent ]; then app 7 - NV_UHR=$t; else app 3 - NV_UHR=$t; fi
    expect "$i" "$path asked once"
    [ "$(logged "$want")" = $((before + 1)) ] || fail "$path: no log line '$want' ($(grep 'update check' "$LOG" | tail -2))"
  done
  # 404 counts as "nothing new": the line is gone
  conf /missing on
  grep -q neueste "$STAND" && fail "after 404 a version is still stored"
  app 3 07-nach-404 NV_UHR=$((T0 + 200 * H))
  n_before=$(count)

  # a package installation: never a request, no question in the assistant
  conf /latest on
  app 3 08-paket-einstellungen NV_PROGRAMM=/usr/bin/nurvoice-ui NV_UHR=$((T0 + 400 * H)) NV_EINSTELLUNGEN=1 NV_EINST_ZU=updates NV_GROESSE=1360x1460
  expect "$n_before" "a program under /usr asks nothing"
  conf /latest
  sed -i '/setup_done/d' "$NURVOICE_CONFIG"
  app 3 09-paket-assistent NV_PROGRAMM=/usr/bin/nurvoice-ui NV_UHR=$((T0 + 400 * H)) NV_ASSISTENT=fertig
  expect "$n_before" "the assistant of a package asks nothing"

  # the assistant asks; NEIN writes nothing, JA writes update_check = true
  app 3 11-assistent-frage NV_UHR=$((T0 + 400 * H)) NV_ASSISTENT=fertig
  app 3 - NV_UHR=$((T0 + 400 * H)) NV_ASSISTENT=fertig NV_ASSISTENT_TUN=update-nein,weiter
  grep -q setup_done "$NURVOICE_CONFIG" || fail "FERTIG did not save"
  grep -q update_check "$NURVOICE_CONFIG" && fail "NEIN wrote update_check"
  sed -i '/setup_done/d' "$NURVOICE_CONFIG"
  app 3 12-assistent-ja NV_UHR=$((T0 + 400 * H)) NV_ASSISTENT=fertig NV_ASSISTENT_TUN=update-ja
  app 3 - NV_UHR=$((T0 + 400 * H)) NV_ASSISTENT=fertig NV_ASSISTENT_TUN=update-ja,weiter
  grep -q '^update_check = true' "$NURVOICE_CONFIG" || fail "JA did not write update_check = true: $(cat "$NURVOICE_CONFIG")"
  expect "$n_before" "the assistant itself asks nothing"
done
grep "update check" "$WORK"/ui-*.log | sed 's/^/log: /' | sort | uniq -c | sort -rn | head -12
exit $red
INNER
