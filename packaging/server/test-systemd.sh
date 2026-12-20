#!/usr/bin/env bash
# Installs the server packages the way the instructions say and runs them under
# the real systemd of this machine: the DynamicUser service must read the
# root-owned configuration (LoadCredential), the Unix socket must appear in the
# private runtime directory, an upgrade restarts a running service, a first
# install starts nothing, and the packages find their way next to the desktop
# package (an old one that does not provide nurvoice-cli, and a new one that does).
#
# Run as root on a Debian-family system with systemd as PID 1: a CI runner, a VM,
# or a container started with systemd as its init (tests/server-systemd.sh). It
# installs and removes packages here, including a stand-in package called
# nurvoice.
#
#   packaging/server/test-systemd.sh SERVER.deb CLI.deb
#
# For the upgrade step it repacks both with a higher version (VERSION.1).
# shellcheck disable=SC2015  # `A && B || fail` is meant as a check
set -euo pipefail
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 2; }
[ -d /run/systemd/system ] || { echo "systemd is not this system's init" >&2; exit 2; }
server=$(readlink -f "${1:?usage: test-systemd.sh SERVER.deb CLI.deb}")
cli=$(readlink -f "${2:?usage: test-systemd.sh SERVER.deb CLI.deb}")
export DEBIAN_FRONTEND=noninteractive
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
step() { printf '\n=== %s\n' "$*"; }
fail() { echo "FAIL: $*" >&2; systemctl status nurvoice-server --no-pager 2>&1 | tail -15 >&2 || true; journalctl -u nurvoice-server --no-pager -n 15 2>&1 >&2 || true; exit 1; }
installed() { dpkg-query -W -f='${db:Status-Status}' "$1" 2>/dev/null || true; }
apt_install() { apt-get install -y -qq -o DPkg::Lock::Timeout=120 -o Dpkg::Options::=--force-confold "$@"; }
wait_health() {
  for _ in $(seq 1 40); do
    if curl -fsS http://127.0.0.1:7472/health >"$work/health" 2>/dev/null; then return 0; fi
    sleep 0.5
  done
  return 1
}
# the same package with the version raised by .1: the upgrade
repack() { # repack DEB -> prints the new file
  local d v
  d=$work/repack-$(basename "$1")
  mkdir -p "$d"
  dpkg-deb -R "$1" "$d"
  v=$(sed -n 's/^Version: //p' "$d/DEBIAN/control")
  sed -i "s/^Version: .*/Version: $v.1/" "$d/DEBIAN/control"
  dpkg-deb --root-owner-group -b "$d" "$work/up-$(basename "$1")" >/dev/null
  echo "$work/up-$(basename "$1")"
}
server2=$(repack "$server")
cli2=$(repack "$cli")
# a stand-in desktop package: version, Provides line (empty: none), the nurvoicectl file
fake_desktop() {
  local version=$1 extra=$2 d=$work/fake-$1
  mkdir -p "$d/DEBIAN" "$d/usr/lib/nurvoice" "$d/usr/bin"
  printf '#!/bin/sh\necho stand-in nurvoicectl\n' >"$d/usr/lib/nurvoice/nurvoicectl"
  chmod 755 "$d/usr/lib/nurvoice/nurvoicectl"
  ln -s ../lib/nurvoice/nurvoicectl "$d/usr/bin/nurvoicectl"
  {
    printf 'Package: nurvoice\nVersion: %s\nArchitecture: %s\nMaintainer: test <test@example.org>\nDescription: stand-in desktop package\n' "$version" "$(dpkg --print-architecture)"
    [ -z "$extra" ] || printf '%s\n' "$extra"
  } >"$d/DEBIAN/control"
  dpkg-deb --root-owner-group -b "$d" "$work/nurvoice_$version.deb" >/dev/null
}
clean() {
  systemctl stop nurvoice-server 2>/dev/null || true
  apt-get purge -y -qq nurvoice nurvoice-server nurvoice-cli >/dev/null 2>&1 || true
  rm -rf /etc/nurvoice-server
  systemctl daemon-reload
}

clean

step "an old desktop package (0.1.1, no Provides) and the server: no file collision, no half-installed state"
fake_desktop 0.1.1 ''
fake_desktop 0.2.0 $'Provides: nurvoice-cli (= 0.2.0)\nConflicts: nurvoice-cli\nReplaces: nurvoice-cli'
apt_install "$work/nurvoice_0.1.1.deb" >/dev/null
# nurvoice-cli breaks desktop packages older than 0.2.0: with no newer one at hand
# apt takes the old one out (it says so, and asks, unless -y); it must never leave
# a package unpacked on a file that two packages own
apt_install "$server" "$cli" >"$work/out" 2>&1 || true
grep -i "removing nurvoice \|breaks\|conflict\|dpkg: error" "$work/out" | head -5 || true
dpkg --audit >"$work/audit" 2>&1
[ ! -s "$work/audit" ] || { cat "$work/audit"; fail "dpkg is left with half-installed packages"; }
[ "$(installed nurvoice-server)" != unpacked ] || fail "nurvoice-server is left unpacked"
echo "result: nurvoice $(installed nurvoice), nurvoice-cli $(installed nurvoice-cli), nurvoice-server $(installed nurvoice-server)"
clean

step "the way out: the new desktop package in the same command, the server needs no nurvoice-cli then"
apt_install "$work/nurvoice_0.1.1.deb" >/dev/null
apt_install "$work/nurvoice_0.2.0.deb" "$server" >/dev/null
[ "$(installed nurvoice)" = installed ] && [ "$(dpkg-query -W -f='${Version}' nurvoice)" = 0.2.0 ] || fail "the desktop package was not upgraded"
[ "$(installed nurvoice-server)" = installed ] || fail "server not installed next to the new desktop package"
[ "$(installed nurvoice-cli)" != installed ] || fail "nurvoice-cli installed next to a desktop package that provides it"
nurvoicectl | grep -q 'stand-in' || fail "nurvoicectl is not the desktop package's"
clean

step "the new desktop package over a server with nurvoice-cli: the desktop package replaces the cli package"
apt_install "$server" "$cli" >/dev/null
apt_install "$work/nurvoice_0.2.0.deb" >/dev/null
[ "$(installed nurvoice-cli)" != installed ] || fail "nurvoice-cli stays next to the desktop package"
[ "$(installed nurvoice-server)" = installed ] || fail "the server went with nurvoice-cli"
clean

step "first install: nothing starts"
apt_install "$server" "$cli" >/dev/null
[ "$(systemctl is-active nurvoice-server || true)" = inactive ] || fail "the service is $(systemctl is-active nurvoice-server) after a first install"
[ "$(systemctl is-enabled nurvoice-server 2>&1 || true)" = disabled ] || fail "the service is enabled by the install"
[ -f /usr/lib/sysusers.d/nurvoice-server.conf ] || fail "no sysusers file"
for f in /usr/share/nurvoice-server/server.example.toml /usr/share/nurvoice-server/server.full.example.toml /usr/share/doc/nurvoice-server/server.example.toml; do
  [ -f "$f" ] || fail "$f missing"
done

step "the group and the directory the package makes"
getent group nurvoice-config
stat -c '%U:%G %a %n' /etc/nurvoice-server
[ "$(stat -c '%U:%G %a' /etc/nurvoice-server)" = 'root:nurvoice-config 2750' ] || fail "/etc/nurvoice-server is not root:nurvoice-config 2750"

step "the instructions: install -m640 as root, enable --now"
install -m640 /usr/share/nurvoice-server/server.example.toml /etc/nurvoice-server/server.toml
stat -c '%U:%G %a %n' /etc/nurvoice-server/server.toml
[ "$(stat -c '%U:%G %a' /etc/nurvoice-server/server.toml)" = 'root:nurvoice-config 640' ] || fail "the file install -m640 makes is not root:nurvoice-config 0640"
systemctl enable --now nurvoice-server
wait_health || fail "no /health: the service cannot read its configuration?"
cat "$work/health"; echo
grep -q '"router"' "$work/health" || fail "/health does not name the role router"
user=$(ps -o user= -p "$(systemctl show -p MainPID --value nurvoice-server)")
echo "runs as: $user"
[ "$user" != root ] || fail "the service runs as root"
[ -S /run/nurvoice-server/server.sock ] || fail "no socket in /run/nurvoice-server"
[ "$(stat -c %a /run/nurvoice-server)" = 700 ] || fail "/run/nurvoice-server is not mode 0700"
curl -fsS --unix-socket /run/nurvoice-server/server.sock http://localhost/health | grep -q '"roles"' || fail "root gets no answer on the socket"
echo "nurvoicectl as root, over /run/nurvoice-server/server.sock:"
"$here/make-wav.sh" "$work/a.wav"
"$here/cli-smoke.sh" "$work/a.wav" nurvoicectl || fail "nurvoicectl does not work against the service"
if runuser -u nobody -- nurvoicectl --server pair smoke2 --client >/dev/null 2>"$work/err"; then
  fail "an unprivileged user paired a client through the socket"
fi
echo "unprivileged nurvoicectl: $(head -1 "$work/err")"
if runuser -u nobody -- test -S /run/nurvoice-server/server.sock; then
  fail "an unprivileged user can even see the socket (the directory is mode 0700)"
fi
echo "unprivileged user: cannot reach /run/nurvoice-server/server.sock"
if runuser -u nobody -- cat /etc/nurvoice-server/server.toml >/dev/null 2>"$work/err"; then
  fail "an unprivileged user reads the configuration (it may hold tokens)"
fi
echo "unprivileged user: $(head -1 "$work/err")"

step "control: a configuration only root can read (root:root 0600) does not start, as the first version did"
chgrp root /etc/nurvoice-server/server.toml
chmod 600 /etc/nurvoice-server/server.toml
systemctl restart nurvoice-server || true
sleep 3
if curl -fsS http://127.0.0.1:7472/health >/dev/null 2>&1; then fail "the service reads a root-only file: this test would not have caught the bug"; fi
journalctl -u nurvoice-server --no-pager -n 3 | tail -3
chgrp nurvoice-config /etc/nurvoice-server/server.toml
chmod 640 /etc/nurvoice-server/server.toml
systemctl restart nurvoice-server
wait_health || fail "no /health after the control"

step "upgrade: a running service restarts onto the new package"
pid1=$(systemctl show -p MainPID --value nurvoice-server)
apt_install "$server2" "$cli2" >/dev/null
wait_health || fail "no /health after the upgrade"
pid2=$(systemctl show -p MainPID --value nurvoice-server)
echo "main pid $pid1 -> $pid2"
[ "$pid1" != "$pid2" ] && [ "$pid2" != 0 ] || fail "the service was not restarted by the upgrade"
[ "$(systemctl is-active nurvoice-server)" = active ] || fail "the service is not active after the upgrade"
[ "$(stat -c '%U:%G %a' /etc/nurvoice-server/server.toml)" = 'root:nurvoice-config 640' ] || fail "the configuration changed"

step "remove stops the service, the configuration stays"
apt-get remove -y -qq nurvoice-server >/dev/null
[ "$(systemctl is-active nurvoice-server || true)" != active ] || fail "still running after remove"
[ -f /etc/nurvoice-server/server.toml ] || fail "the configuration is gone"
clean
echo
echo "test-systemd: ok"
