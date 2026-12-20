#!/usr/bin/env bash
# Runs a lean nurvoice-server image (deploy/server/Dockerfile, LEAN=1) as the
# compose file does it (read-only root, no capabilities, own data volume) with
# a minimal router configuration and asks /health from inside the container.
# Needs neither a bind mount nor a published port, so it also runs in a job
# container that talks to the host's Docker daemon (act, docker-in-docker).
#
#   [EXPECT_VERSION=0.2.0-dev.5+abc1234] packaging/server/smoke-image.sh nurvoice-server:lean
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
image=${1:?usage: smoke-image.sh IMAGE}
work=$(mktemp -d)
name=nurvoice-smoke-$$
cleanup() {
  docker rm -f "$name" >/dev/null 2>&1 || true
  docker volume rm "$name" >/dev/null 2>&1 || true
  docker image rm "$name-cfg" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT
cat >"$work/server.toml" <<TOML
name = "smoke"
data_dir = "/var/lib/nurvoice-server"
roles = ["router"]
[listen]
unix = "/run/nurvoice-server/server.sock"
http = "127.0.0.1:7472"
https = "0.0.0.0:7473"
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
chmod 644 "$work/server.toml"
printf 'FROM %s\nCOPY server.toml /etc/nurvoice-server/server.toml\n' "$image" >"$work/Dockerfile"
docker build -q -t "$name-cfg" "$work" >/dev/null

for f in server.example.toml server.lean.example.toml; do
  docker run --rm --entrypoint /usr/lib/nurvoice/nurvoice-server "$image" --config "/etc/nurvoice-server/$f" --check
done
docker run --rm "$name-cfg" --config /etc/nurvoice-server/server.toml --check
docker run --rm --entrypoint nurvoicectl "$image" --version
# control: without the socket directory a read-only container cannot start (nobody creates it)
if timeout 30 docker run --rm --read-only --cap-drop ALL -v "$name:/var/lib/nurvoice-server" "$name-cfg" >"$work/control" 2>&1; then
  echo "smoke: the server started without /run/nurvoice-server, the socket test would prove nothing" >&2; exit 1
fi
grep -q "No such file" "$work/control" || { echo "smoke: the control run failed for another reason:" >&2; cat "$work/control" >&2; exit 1; }
# the private socket directory the compose file mounts, for the container's user
docker run -d --name "$name" --read-only --cap-drop ALL --security-opt no-new-privileges:true \
  --tmpfs /run/nurvoice-server:uid=10001,gid=10001,mode=0700 --tmpfs /tmp:uid=10001,gid=10001 \
  -v "$name:/var/lib/nurvoice-server" "$name-cfg" >/dev/null
# the image has bash but no curl: HTTP by hand on the loopback listener
ask='exec 3<>/dev/tcp/127.0.0.1/7472 && printf "GET /health HTTP/1.0\r\n\r\n" >&3 && cat <&3'
for _ in $(seq 1 60); do
  if reply=$(docker exec "$name" bash -c "$ask" 2>/dev/null) && [ -n "$reply" ]; then break; fi
  [ "$(docker inspect -f '{{.State.Running}}' "$name")" = true ] || { echo "smoke: the container stopped:" >&2; docker logs "$name" >&2; exit 1; }
  sleep 1
done
[ -n "${reply:-}" ] || { echo "smoke: no answer from /health:" >&2; docker logs "$name" >&2; exit 1; }
echo "$reply" | tail -1
docker exec "$name" test -S /run/nurvoice-server/server.sock || { echo "smoke: no Unix socket in /run/nurvoice-server" >&2; docker logs "$name" >&2; exit 1; }
case $reply in
  *' 200 '*'"roles":["router"]'*) ;;
  *) echo "smoke: /health is not 200 with the role router" >&2; exit 1 ;;
esac
# nurvoicectl in the container, over the socket, as the gateway instructions use it
docker exec -i "$name" bash -s /tmp/a.wav <"$here/make-wav.sh"
"$here/cli-smoke.sh" /tmp/a.wav docker exec -i "$name" nurvoicectl
if [ -n "${EXPECT_VERSION:-}" ]; then
  case $reply in *"\"version\":\"$EXPECT_VERSION\""*) ;; *) echo "smoke: /health does not report version $EXPECT_VERSION" >&2; exit 1 ;; esac
  docker run --rm --entrypoint nurvoicectl "$image" --version | grep -q "$EXPECT_VERSION" || { echo "smoke: nurvoicectl --version is not $EXPECT_VERSION" >&2; exit 1; }
fi
echo "smoke: $image ($(docker image inspect -f '{{.Architecture}}' "$image")): /health ok"
