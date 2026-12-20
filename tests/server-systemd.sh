#!/usr/bin/env bash
# Runs packaging/server/test-systemd.sh in a container with systemd as its init
# (Debian trixie): the packages of nurvoice-server installed and started the way
# the instructions say, with the real systemd. Needs Docker and the right to
# start a privileged container (systemd wants to manage its own cgroup); nothing
# of the host's desktop is touched.
#
#   [BASE_IMAGE=ubuntu:22.04] [MAIN_DESKTOP_DEB=nurvoice_0.2.0_amd64.deb] tests/server-systemd.sh [DIR]
#       DIR holds nurvoice-server_*.deb and nurvoice-cli_*.deb of one version
#       (default target/packages). BASE_IMAGE is the system to try them on
#       (default debian:trixie-slim); the packages must fit it (a .deb built on a
#       newer glibc than the image's does not install). MAIN_DESKTOP_DEB is the real
#       desktop package main built before the Debian revision (a CI artifact of linux.yml
#       on main, 0.2.0 without -1): the check that nurvoice-cli and it do not collide.
#       It needs glibc 2.39: debian:trixie-slim (the default) does, Ubuntu 22.04 does not.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
dir=$(readlink -f "${1:-$root/target/packages}")
work=$(mktemp -d)
name=nurvoice-systemd-test-$$
cleanup() { docker rm -f "$name" >/dev/null 2>&1 || true; rm -rf "$work"; }
trap cleanup EXIT
arch=$(dpkg --print-architecture 2>/dev/null || echo amd64)
server=$(find "$dir" -name "nurvoice-server_*_$arch.deb" | head -1)
cli=$(find "$dir" -name "nurvoice-cli_*_$arch.deb" | head -1)
if [ -z "$server" ] || [ -z "$cli" ]; then echo "no nurvoice-server and nurvoice-cli .deb in $dir" >&2; exit 1; fi
cat >"$work/Dockerfile" <<DOCKERFILE
FROM ${BASE_IMAGE:-debian:trixie-slim}
RUN apt-get update && apt-get install -y --no-install-recommends systemd systemd-sysv dbus curl ca-certificates util-linux procps init-system-helpers && rm -rf /var/lib/apt/lists/* && rm -f /usr/sbin/policy-rc.d
STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
DOCKERFILE
docker build -q -t nurvoice-systemd-test "$work" >/dev/null
docker run -d --name "$name" --privileged --cgroupns=private --tmpfs /run --tmpfs /run/lock --tmpfs /tmp nurvoice-systemd-test >/dev/null
for _ in $(seq 1 60); do
  state=$(docker exec "$name" systemctl is-system-running 2>/dev/null || true)
  case $state in running|degraded) break ;; esac
  sleep 1
done
echo "systemd in the container: ${state:-?}"
docker exec "$name" mkdir /t
for f in test-systemd.sh cli-smoke.sh make-wav.sh; do docker cp "$root/packaging/server/$f" "$name:/t/$f"; done
docker cp "$server" "$name:/t/"
docker cp "$cli" "$name:/t/"
extra=()
if [ -n "${MAIN_DESKTOP_DEB:-}" ]; then
  docker cp "$MAIN_DESKTOP_DEB" "$name:/t/"
  extra=("/t/$(basename "$MAIN_DESKTOP_DEB")")
fi
docker exec "$name" bash /t/test-systemd.sh "/t/$(basename "$server")" "/t/$(basename "$cli")" "${extra[@]}"
