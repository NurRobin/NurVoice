#!/usr/bin/env bash
# Runs a lean nurvoice-server image (deploy/server/Dockerfile, LEAN=1) as the
# compose file does it (read-only root, no capabilities, own data volume) with
# a minimal router configuration and asks /health from inside the container.
# Needs neither a bind mount nor a published port, so it also runs in a job
# container that talks to the host's Docker daemon (act, docker-in-docker).
#
#   packaging/server/smoke-image.sh nurvoice-server:lean
set -euo pipefail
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
http = "127.0.0.1:7472"
https = "0.0.0.0:7473"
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
docker run -d --name "$name" --read-only --cap-drop ALL --security-opt no-new-privileges:true \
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
case $reply in
  *' 200 '*'"roles":["router"]'*) ;;
  *) echo "smoke: /health is not 200 with the role router" >&2; exit 1 ;;
esac
echo "smoke: $image ($(docker image inspect -f '{{.Architecture}}' "$image")): /health ok"
