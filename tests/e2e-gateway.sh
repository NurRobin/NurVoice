#!/usr/bin/env bash
# Real nurvoiced nodes (stub ASR), a gateway without worker and the CLI.
# cargo build -p nurvoiced --bin nurvoiced --bin asr-stub -p nurvoice-ipc --bin nurvoicectl
# cargo build -p nurvoice-server --no-default-features --bin nurvoice-server
# NURVOICE_BIN=$PWD/target/debug tests/e2e-gateway.sh [--idle]
set -euo pipefail
source tests/guard.sh
drop_gpu_lock
trap_signals
export BIN=${NURVOICE_BIN:-$PWD/target/debug}
ROOT=$(mktemp -d /tmp/nurvoice-gateway.XXXXXX)
export ROOT TAG=gateway-${ROOT##*.}
trap 'rm -rf "$ROOT"' EXIT

dbus-run-session -- bash -s -- "$@" <<'INNER'
set -euo pipefail
source tests/guard.sh
source tests/perf-lib.sh
trap_signals
trap 'end_jobs; end_bus_helpers' EXIT
headless_check
export XDG_DATA_HOME="$ROOT/share" NURVOICE_ASR_BIN="$BIN/asr-stub" NURVOICE_STUB_DELAY_MS=1500
export NURVOICE_SOCKET="$ROOT/absent.sock" NURVOICE_SERVER_SOCKET="$ROOT/gateway.sock"
PIDS=()
read -r http first second < <(python3 -I - <<'PY'
import socket
sockets = [socket.socket() for _ in range(3)]
for s in sockets: s.bind(('127.0.0.1', 0))
print(*(s.getsockname()[1] for s in sockets))
PY
)
api=http://127.0.0.1:$http
cli=$BIN/nurvoicectl
ffmpeg -nostdin -v error -f lavfi -i sine=frequency=440:sample_rate=16000:duration=1 -c:a aac "$ROOT/audio.m4a"
cat >"$ROOT/server.toml" <<CFG
roles = ["router"]
name = "gateway"
data_dir = "$ROOT/gateway"
[listen]
http = "127.0.0.1:$http"
public_urls = ["$api"]
unix = "$NURVOICE_SERVER_SOCKET"
CFG
local_api() { curl --noproxy '*' -fsS --unix-socket "$NURVOICE_SERVER_SOCKET" "http://localhost/$1"; }
gateway() {
  RUST_LOG=info "$BIN/nurvoice-server" --config "$ROOT/server.toml" >>"$ROOT/server.log" 2>&1 &
  G=$!
  for _ in {1..100}; do
    if local_api health >/dev/null 2>&1; then return; fi
    sleep .05
  done
  cat "$ROOT/server.log" >&2; exit 1
}
node() {
  WORK=$ROOT/$1
  mkdir "$WORK"
  printf x >"$WORK/ggml-default.bin"
  cat >"$WORK/config.toml" <<CFG
model = "$WORK/ggml-default.bin"
language = "en"
use_gpu = false
notify = false
sounds = false
overlay = false
tray = false
snippet_paste = false
mic = "nv_file_no_such_mic"
gpu_idle_minutes = 0
gpu_idle_threshold_pct = 101
gpu_min_free_vram_mb = 0
vault_dir = "$WORK/vault"
[node]
enabled = true
name = "$1"
bind = []
tls_bind = ["127.0.0.1:$2"]
urls = ["https://127.0.0.1:$2"]
bonjour = false
iroh = false
bridge = false
CFG
  test_daemon "$WORK/config.toml"
  ticket=$(ctl pair gateway foreign | awk '/^code: / {print $2}')
  [[ $ticket == NV1* ]]
  if [ "$1" = first ]; then
    printf '%s\n' "$ticket" | "$cli" join -
  else
    # No argument: the ticket must never echo, including on cancellation.
    python3 -I - "$cli" 3<<<"$ticket" <<'PY'
import os, pty, select, subprocess, sys, termios
master, slave = pty.openpty()
before = termios.tcgetattr(slave)
for data in [b'\x03', os.read(3, 65536)]:
    p = subprocess.Popen([sys.argv[1], 'join'], stdin=slave, stderr=slave)
    try:
        assert select.select([master], [], [], 5)[0]
        assert b'ticket:' in os.read(master, 1024)
        assert not termios.tcgetattr(slave)[3] & termios.ECHO
        os.write(master, data)
        assert p.wait(timeout=30) == (1 if data == b'\x03' else 0)
        assert termios.tcgetattr(slave) == before
        assert b'NV1' not in os.read(master, 65536)
    finally:
        if p.poll() is None: p.kill(); p.wait()
PY
  fi
  if "$cli" join "$ticket" 2>"$ROOT/reject"; then exit 1; fi
  grep -q 'invalid or expired' "$ROOT/reject"
}
gateway
node first "$first"
A=$D
# A code for an own device replaces the client on the PC before join can
# see its standing. Follow the recovery instructions and pair again.
own=$(ctl pair gateway | awk '/^code: / {print $2}')
if printf '%s\n' "$own" | "$cli" join - 2>"$ROOT/own"; then exit 1; fi
grep -q 'replaced the pairing for NAME' "$ROOT/own"
grep -q 'nurvoicectl unpair NAME' "$ROOT/own"
grep -q 'nurvoicectl pair NAME foreign' "$ROOT/own"
ctl paired | jq -e 'any(.[]; .name == "gateway" and .own)' >/dev/null
ctl unpair gateway
ticket=$(ctl pair gateway foreign | awk '/^code: / {print $2}')
"$cli" join --server "$ticket"
[ "$(stat -c %a "$ROOT/gateway/joined.toml")" = 600 ]
"$cli" transcribe "$ROOT/audio.m4a" | grep -Eq '^stub: [0-9]+ samples$'
node second "$second"
B=$D
local_api health | jq -e '.hosts | length == 2 and all(.[]; .health.own == false)' >/dev/null
# A program pairs via the same redeem endpoint as the daemon's peer client.
# Even with a desktop daemon listening, --client selects the gateway.
ticket=$(ctl pair automation --client | awk '/^code: / {print $2}')
token=$(ctl pair-peer "$ticket" | awk -F'"' '/^token = / {print $2}')
[ -n "$token" ]
if ctl pair-peer "$ticket" >/dev/null 2>&1; then exit 1; fi
if grep -Fq "$token" "$ROOT/gateway/clients.toml"; then exit 1; fi
# Neither the TCP listener itself nor a valid client grants local administration.
remote() { curl --noproxy '*' -sS -H "Authorization: Bearer $token" "$@"; }
for cmd in pair join; do
  [ "$(remote -o /dev/null -w '%{http_code}' --json '{"name":"test","ticket":"bad"}' "$api/local/v1/$cmd")" = 403 ]
done
kill "$G"; wait "$G"
gateway
remote -f "$api/health" | jq -e '.own == false and (.hosts | length == 0)' >/dev/null
remote -f -F "file=@$ROOT/audio.m4a" "$api/v1/audio/transcriptions" | jq -e '.text | startswith("stub:")' >/dev/null
# Kill whichever node accepted the next job, while the router follows it.
NURVOICE_SOCKET="$WORK/nv.sock" "$cli" --server "$NURVOICE_SERVER_SOCKET" transcribe "$ROOT/audio.m4a" --lang en --json >"$ROOT/result" &
C=$!
for _ in {1..100}; do
  job=$(local_api v1/jobs | jq -r '.[] | select(.node and (.state == "queued" or .state == "running")) | [.id,.node] | @tsv')
  [ -n "$job" ] && break
  sleep .03
done
read -r id device <<<"$job"
[ -n "$device" ]
case $(local_api health | jq -r --arg d "$device" '.hosts[] | select(.health.device == $d) | .name') in
  first) victim=$A ;;
  second) victim=$B ;;
  *) exit 1 ;;
esac
kill -KILL "$victim"
wait "$victim" 2>/dev/null || true
wait "$C"
jq -e '.text | startswith("stub:")' "$ROOT/result" >/dev/null
local_api "v1/jobs/$id" | jq -e --arg d "$device" '.state == "done" and .node != $d' >/dev/null
printf 'Gateway: paired two TLS nodes, local M4A, paired API client, restart and in-flight failover OK\n'
if [ "${1:-}" = --idle ]; then
  sleep 12 # let the runtime release its blocking threads
  tests/idle-measure.sh --gateway "$G"
fi
INNER
