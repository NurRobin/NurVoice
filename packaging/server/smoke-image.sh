#!/usr/bin/env bash
# Checks the examples for the selected build and runs its gateway as the
# compose file does it (read-only root, no capabilities, own data volume) with
# packaged gateway configuration and asks /health from inside the container.
# Needs neither a bind mount nor a published port, so it also runs in a job
# container that talks to the host's Docker daemon (act, docker-in-docker).
#
#   [EXPECT_VERSION=0.2.0-dev.5+abc1234] packaging/server/smoke-image.sh nurvoice-server:lean
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
image=${1:?usage: smoke-image.sh IMAGE [lean|full|full-compat]}
variant=${2:-lean}
case $variant in lean|full|full-compat) ;; *) echo "unknown variant: $variant" >&2; exit 2 ;; esac
work=$(mktemp -d)
name=nurvoice-smoke-$$
cleanup() {
  docker rm -f "$name" >/dev/null 2>&1 || true
  docker volume rm "$name" >/dev/null 2>&1 || true
  docker image rm "$name-cfg" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT
# Start from the template inside the image. Enable the documented LAN
# settings for pair --client and a loopback listener for the health probe.
docker run --rm --entrypoint cat "$image" /etc/nurvoice-server/server.gateway.example.toml \
  | sed -e 's/^# https =/https =/' -e 's/^# public_urls =/public_urls =/' >"$work/server.toml"
printf '\nhttp = "127.0.0.1:7472"\n' >>"$work/server.toml"
chmod 644 "$work/server.toml"
printf 'FROM %s\nCOPY server.toml /etc/nurvoice-server/server.toml\n' "$image" >"$work/Dockerfile"
docker build -q -t "$name-cfg" "$work" >/dev/null

check() {
  docker run --rm "$image" --config "/etc/nurvoice-server/$1" --check
}
check server.lean.example.toml
check server.gateway.example.toml
for f in server{,.gpu,.home,.cloud}.example.toml; do
  if [ "$variant" = lean ]; then
    if check "$f" >"$work/check" 2>&1; then
      echo "smoke: lean server accepted $f" >&2; exit 1
    fi
    grep -q 'lacks the worker feature' "$work/check" || { cat "$work/check" >&2; exit 1; }
    echo "smoke: lean server refused $f (no worker)"
  else
    check "$f"
  fi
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
