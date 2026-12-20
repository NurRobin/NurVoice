#!/usr/bin/env bash
# Starts the lean nurvoice-server of a .deb with a minimal router configuration
# and asks /health: the check that the program of this architecture runs at all
# (CI runs it on an x86-64 and on an arm64 runner). Also checks the example
# configuration the package ships.
#
#   packaging/server/smoke.sh target/packages/nurvoice-server_0.2.0_arm64.deb [target/packages/nurvoice-cli_0.2.0_arm64.deb]
#   packaging/server/smoke.sh --binary path/to/nurvoice-server     (no .deb, e.g. under qemu)
# shellcheck disable=SC2015  # `A && B || fail` is meant as a check
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
pid=
cleanup() { [ -z "$pid" ] || kill "$pid" 2>/dev/null || true; rm -rf "$work"; }
trap cleanup EXIT

if [ "${1:-}" = --binary ]; then
  bin=$(readlink -f "${2:?usage: smoke.sh --binary FILE}")
  ctl=
  example=
else
  deb=$(readlink -f "${1:?usage: smoke.sh FILE.deb [CLI.deb] | --binary FILE}")
  mkdir "$work/x"
  unpack() {
    if command -v dpkg-deb >/dev/null; then
      dpkg-deb -x "$1" "$2"
    else
      mkdir -p "$2/ar"
      (cd "$2/ar" && ar x "$1" data.tar.xz && tar -C "$2" -xJf data.tar.xz) && rm -rf "$2/ar"
    fi
  }
  unpack "$deb" "$work/x"
  ctl=
  if [ -n "${2:-}" ]; then
    mkdir "$work/c"
    unpack "$(readlink -f "$2")" "$work/c"
    [ -L "$work/c/usr/bin/nurvoicectl" ] || { echo "smoke: no /usr/bin/nurvoicectl link in the cli package" >&2; exit 1; }
    ctl=$work/c/usr/lib/nurvoice/nurvoicectl
    "$ctl" --version
  fi
  bin=$work/x/usr/lib/nurvoice/nurvoice-server
  [ -L "$work/x/usr/bin/nurvoice-server" ] || { echo "smoke: no /usr/bin/nurvoice-server link" >&2; exit 1; }
  for f in usr/lib/systemd/system/nurvoice-server.service usr/share/nurvoice-server/server.example.toml usr/share/nurvoice-server/server.full.example.toml usr/share/doc/nurvoice-server/server.example.toml; do
    [ -f "$work/x/$f" ] || { echo "smoke: $f missing in the package" >&2; exit 1; }
  done
  unit=$work/x/usr/lib/systemd/system/nurvoice-server.service
  grep -q '^ExecStart=/usr/lib/nurvoice/nurvoice-server ' "$unit" \
    || { echo "smoke: the unit does not start /usr/lib/nurvoice/nurvoice-server" >&2; exit 1; }
  # the dynamic user reads the configuration as the group nurvoice-config
  grep -q '^SupplementaryGroups=nurvoice-config' "$unit" && grep -q -- '--config /etc/nurvoice-server/server.toml' "$unit" \
    || { echo "smoke: the unit does not give the service the group nurvoice-config" >&2; exit 1; }
  [ -f "$work/x/usr/lib/sysusers.d/nurvoice-server.conf" ] || { echo "smoke: no sysusers file for the group" >&2; exit 1; }
  example=$work/x/usr/share/nurvoice-server/server.example.toml
fi
file "$bin" || true
"$bin" --help >/dev/null 2>&1 || true

[ -z "$example" ] || "$bin" --config "$example" --check

read -r http https < <(python3 -I - <<'PY'
import socket
s = [socket.socket() for _ in range(2)]
for x in s:
    x.bind(("127.0.0.1", 0))
print(*[x.getsockname()[1] for x in s])
PY
)
cat >"$work/server.toml" <<TOML
name = "smoke"
data_dir = "$work/data"
roles = ["router"]
[listen]
unix = "$work/server.sock"
http = "127.0.0.1:$http"
https = "127.0.0.1:$https"
public_urls = ["https://192.0.2.30:7473"]
[[tokens]]
client = "probe"
token_sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
[[router.nodes]]
name = "desk"
device = "00000000-0000-4000-8000-000000000002"
urls = ["https://192.0.2.20:7473"]
pin = "3333333333333333333333333333333333333333333333333333333333333333"
token = "router-token-on-desk"
TOML
"$bin" --config "$work/server.toml" --check
"$bin" --config "$work/server.toml" >"$work/log" 2>&1 &
pid=$!
for _ in $(seq 1 60); do
  if body=$(curl -fsS "http://127.0.0.1:$http/health" 2>/dev/null); then break; fi
  kill -0 "$pid" 2>/dev/null || { echo "smoke: the server stopped:" >&2; cat "$work/log" >&2; exit 1; }
  sleep 1
done
[ -n "${body:-}" ] || { echo "smoke: no answer from /health:" >&2; cat "$work/log" >&2; exit 1; }
echo "$body"
if [ -n "$ctl" ]; then
  # nurvoicectl of the cli package over the socket of this server
  "$here/make-wav.sh" "$work/a.wav"
  NURVOICE_SERVER_SOCKET=$work/server.sock "$here/cli-smoke.sh" "$work/a.wav" "$ctl"
fi
[ -S "$work/server.sock" ] || { echo "smoke: no Unix socket at $work/server.sock" >&2; exit 1; }
case $body in
  *'"roles":["router"]'*) ;;
  *) echo "smoke: /health does not name the role router" >&2; exit 1 ;;
esac
# EXPECT_VERSION: the version a dev build was given (NURVOICE_VERSION)
if [ -n "${EXPECT_VERSION:-}" ]; then
  case $body in
    *"\"version\":\"$EXPECT_VERSION\""*) ;;
    *) echo "smoke: /health does not report version $EXPECT_VERSION" >&2; exit 1 ;;
  esac
fi
echo "smoke: $(uname -m): /health ok"
