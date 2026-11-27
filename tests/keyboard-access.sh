#!/usr/bin/env bash
# Keyboard access set up by packaging/linux/nurvoice-keyboard-access and taken
# back by nurvoice-keyboard-revoke, scripts/uninstall.sh and the package
# scripts, in Debian and Arch containers; nothing changes on the host.
#  - the host makes one virtual test keyboard (fake-kbd, ignored by KWin);
#    each container gets its own device nodes for it and for /dev/uinput
#    (mknod: inodes of the container's /dev, so ACLs there stay there).
#    /sys is the host's, read-only, which the helper reads to find keyboards;
#    without a udev daemon in the container no rule reload reaches the host.
#  - bad arguments are refused and nothing is written
#  - the helper writes only its fixed paths; a process of the user that was
#    already running (no new login) can then open both devices
#  - a second run changes nothing; with the packages' rule it writes no file
#  - revoke, uninstall.sh --yes/--purge, deb postrm remove/purge and Arch
#    post_remove leave no ACL, rule or (on request) group behind
#  - Debian with a built .deb: dpkg -i brings helper and polkit action,
#    dpkg -r takes the ACLs back, dpkg -P the group
#  - Arch: a running nurvoiced without access takes the keyboard after the
#    helper ran or /dev/uinput got an ACL (no_access -> keyboards 1), without
#    a restart
# Needs docker (rootful) and target/release/{fake-kbd,nurvoiced,nurvoicectl}.
# Usage: tests/keyboard-access.sh [debian|arch ...]
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
trap_signals
headless_check
ROOT=$PWD
BIN=$ROOT/target/release
for b in fake-kbd nurvoiced nurvoicectl; do [ -x "$BIN/$b" ] || { echo "FAIL: $BIN/$b missing (cargo build --release -p nurvoiced)"; exit 1; }; done
command -v docker >/dev/null || { echo "FAIL: docker is needed"; exit 1; }
systems=("$@")
[ ${#systems[@]} -gt 0 ] || systems=(debian arch)

WORK=$(mktemp -d /tmp/nurvoice-kbd-access.XXXXXX)
TAG=kba-${WORK##*.}
cleanup() {
  rc=$?
  end_jobs
  if [ $rc -eq 0 ]; then rm -rf "$WORK"; else echo "logs kept in $WORK"; fi
}
trap cleanup EXIT

coproc KBD { "$BIN/fake-kbd" "$TAG"; }
read -r line <&"${KBD[0]}"; echo "fake keyboard: $line"
kbd_ev=""
for _ in $(seq 50); do
  for n in /sys/class/input/event*; do
    [ "$(cat "$n/device/name" 2>/dev/null)" = "NurVoice selftest kbd $TAG" ] && kbd_ev=${n##*/}
  done
  [ -n "$kbd_ev" ] && break
  sleep 0.1
done
[ -n "$kbd_ev" ] || { echo "FAIL: test keyboard not found"; exit 1; }
kbd_dev=$(cat "/sys/class/input/$kbd_ev/dev")
# a device without a keyboard's keys (power button, speaker, sound jacks)
other_ev="" other_dev=""
for n in /sys/class/input/event*; do
  caps=$(cat "$n/device/capabilities/key" 2>/dev/null || echo 0)
  w=${caps##* }
  if ! (((0x$w >> 57 & 1) && (0x$w >> 30 & 1))); then other_ev=${n##*/}; other_dev=$(cat "$n/dev"); break; fi
done
echo "test keyboard $kbd_ev ($kbd_dev), not a keyboard: $other_ev ($other_dev)"

image() { # image debian|arch -> a local image with acl, sudo-less tools
  local tag=nurvoice-kbd-test:$1
  if ! docker image inspect "$tag" >/dev/null 2>&1; then
    case $1 in
      debian) printf 'FROM debian:bookworm-slim\nRUN apt-get update && apt-get install -y --no-install-recommends acl && rm -rf /var/lib/apt/lists/*\n' ;;
      arch) printf 'FROM archlinux:base\nRUN pacman -Syu --noconfirm --needed acl pipewire dbus python libxkbcommon && pacman -Scc --noconfirm\n' ;;
    esac | docker build -q -t "$tag" - >/dev/null
  fi
  echo "$tag"
}

cat >"$WORK/inner.sh" <<'INNER'
set -euo pipefail
OS=$1 EV=$2 DEV=$3 OEV=$4 ODEV=$5 TAG=$6
pass() { echo "PASS[$OS]: $*"; }
fail() { echo "FAIL[$OS]: $*"; exit 1; }
H=/src/packaging/linux/nurvoice-keyboard-access
R=/src/packaging/linux/nurvoice-keyboard-revoke
RULE=/src/packaging/linux/70-nurvoice.rules

# the host must be out of reach: sysfs read-only, no udev control socket
if (: >"/sys/class/input/$EV/uevent") 2>/dev/null; then fail "/sys is writable"; fi
[ ! -e /run/udev/control ] || fail "a udev control socket is there"
useradd -m -u 1500 tester
useradd -m -u 1501 other
mkdir -p /dev/input
mknod -m 600 /dev/uinput c 10 223
mknod -m 600 "/dev/input/$EV" c "${DEV%:*}" "${DEV#*:}"
[ -n "$OEV" ] && mknod -m 600 "/dev/input/$OEV" c "${ODEV%:*}" "${ODEV#*:}"
opens() { runuser -u tester -- bash -c "exec 3<>/dev/uinput && exec 4</dev/input/$EV" 2>/dev/null; }
named() { getfacl -cp "$1" 2>/dev/null | grep -E '^(user|group):[^:]+:' || true; }
clean() {
  ! getent group nurvoice >/dev/null || fail "$1: group nurvoice exists"
  [ ! -e /etc/udev/rules.d/70-nurvoice.rules ] && [ ! -e /etc/modules-load.d/nurvoice.conf ] || fail "$1: a file is left"
  for d in /dev/uinput "/dev/input/$EV"; do [ -z "$(named "$d")" ] || fail "$1: ACL on $d: $(named "$d")"; done
  ! opens || fail "$1: tester can still open the devices"
}
clean "before"
pass "tester may not open /dev/uinput or the test keyboard"

# 1) refused arguments, nothing written
long=$(printf 'a%.0s' $(seq 40))
for a in "" "-h" "--help" "../../etc/passwd" "/etc/shadow" "tester;id" 'tester$(id)' "tester x" "nosuchuser" "root" "$long" "tester/../root" $'tester\nroot'; do
  if "$H" "$a" >/dev/null 2>&1; then fail "accepted the argument '$a'"; fi
done
if "$H" >/dev/null 2>&1; then fail "accepted no argument"; fi
if "$H" tester other >/dev/null 2>&1; then fail "accepted two arguments"; fi
if PKEXEC_UID=1501 "$H" tester >/dev/null 2>&1; then fail "pkexec by uid 1501 set up tester"; fi
if runuser -u tester -- "$H" tester >/dev/null 2>&1; then fail "ran without root"; fi
clean "after refused arguments"
pass "refuses no argument, two, paths, options, shell syntax, unknown users, root, 40 characters, a foreign PKEXEC_UID and non-root; writes nothing"

# 2) set up; an earlier process of tester (groups as at its login) opens both after
mkfifo /tmp/go; chmod 666 /tmp/go
runuser -u tester -- bash -c "read -r _ </tmp/go; exec 3<>/dev/uinput && exec 4</dev/input/$EV && echo opened" >/tmp/early.out 2>&1 &
early=$!
sleep 0.3
touch /tmp/stamp; sleep 1.1
PKEXEC_UID=1500 "$H" tester >/tmp/run1.out 2>&1 || { cat /tmp/run1.out; fail "the helper failed"; }
changed=$(find /etc /usr /var /opt /root /home /srv -xdev -newer /tmp/stamp -type f 2>/dev/null | sort | grep -vxE '/etc/(group|gshadow|group-|gshadow-|\.pwd\.lock)' || true)
[ "$changed" = $'/etc/modules-load.d/nurvoice.conf\n/etc/udev/rules.d/70-nurvoice.rules' ] || fail "wrote other files: $changed"
[ "$(tail -n +2 /etc/udev/rules.d/70-nurvoice.rules)" = "$(cat "$RULE")" ] || fail "the rule differs from packaging/linux/70-nurvoice.rules"
[ "$(grep -v '^#' /etc/modules-load.d/nurvoice.conf)" = uinput ] || fail "modules-load entry"
id -nG tester | tr ' ' '\n' | grep -qx nurvoice || fail "tester is not in nurvoice"
for d in /dev/uinput "/dev/input/$EV"; do
  named "$d" | grep -qx 'user:tester:rw-' || fail "no ACL for tester on $d"
  named "$d" | grep -qx 'group:nurvoice:rw-' || fail "no ACL for nurvoice on $d"
done
[ -z "$OEV" ] || [ -z "$(named "/dev/input/$OEV")" ] || fail "ACL on /dev/input/$OEV, which is not a keyboard"
echo go >/tmp/go
wait "$early" || true
[ "$(cat /tmp/early.out)" = opened ] || fail "the running process could not open the devices: $(cat /tmp/early.out)"
opens || fail "a new login cannot open the devices"
pass "group, rule (= packaging/linux/70-nurvoice.rules), modules-load and ACLs; only those files written; ${OEV:-no} non-keyboard left alone; a process from before opens /dev/uinput and the keyboard without a new login"

# 3) a second run changes nothing
state() { md5sum /etc/udev/rules.d/70-nurvoice.rules /etc/modules-load.d/nurvoice.conf; stat -c '%n %Y' /etc/udev/rules.d/70-nurvoice.rules; getent group nurvoice; named /dev/uinput; named "/dev/input/$EV"; }
before=$(state)
"$H" tester >/dev/null 2>&1 || fail "second run failed"
[ "$(state)" = "$before" ] || fail "the second run changed something"
pass "a second run changes nothing"

# 4) revoke without --group; the group stays
"$R" >/dev/null || fail "revoke failed"
[ ! -e /etc/udev/rules.d/70-nurvoice.rules ] && [ ! -e /etc/modules-load.d/nurvoice.conf ] || fail "revoke left a file"
for d in /dev/uinput "/dev/input/$EV"; do [ -z "$(named "$d")" ] || fail "revoke left ACLs on $d"; done
getent group nurvoice >/dev/null || fail "revoke without --group removed the group"
"$R" --group >/dev/null || fail "revoke --group failed"
clean "after revoke --group"
pass "nurvoice-keyboard-revoke removes rule, module entry and ACLs; the group only with --group"

# 5) scripts/uninstall.sh: --yes keeps the group, --purge removes it
"$H" tester >/dev/null
HOME=/root /src/scripts/uninstall.sh --yes >/tmp/u1.out 2>&1 || { cat /tmp/u1.out; fail "uninstall.sh --yes"; }
[ ! -e /etc/udev/rules.d/70-nurvoice.rules ] && [ -z "$(named /dev/uinput)" ] || fail "uninstall.sh --yes left rule or ACLs"
getent group nurvoice >/dev/null || fail "uninstall.sh --yes removed the group"
"$H" tester >/dev/null
HOME=/root /src/scripts/uninstall.sh --purge >/tmp/u2.out 2>&1 || { cat /tmp/u2.out; fail "uninstall.sh --purge"; }
clean "after uninstall.sh --purge"
pass "scripts/uninstall.sh --yes takes access back and keeps the group, --purge removes the group too"

# 6) with a package's rule the helper only adds the user; the package scripts take it back
install -Dm644 "$RULE" /usr/lib/udev/rules.d/70-nurvoice.rules
install -Dm644 /src/packaging/linux/nurvoice-modules.conf /usr/lib/modules-load.d/nurvoice.conf
"$H" tester >/dev/null
[ ! -e /etc/udev/rules.d/70-nurvoice.rules ] && [ ! -e /etc/modules-load.d/nurvoice.conf ] || fail "wrote /etc files next to the package's"
named /dev/uinput | grep -qx 'user:tester:rw-' || fail "no ACL with the package's rule"
opens || fail "cannot open with the package's rule"
rm -f /usr/lib/udev/rules.d/70-nurvoice.rules /usr/lib/modules-load.d/nurvoice.conf
case $OS in
  debian)
    sh /src/packaging/deb/postrm remove || fail "postrm remove"
    for d in /dev/uinput "/dev/input/$EV"; do [ -z "$(named "$d")" ] || fail "postrm remove left ACLs on $d"; done
    getent group nurvoice >/dev/null || fail "postrm remove removed the group"
    sh /src/packaging/deb/postrm purge || fail "postrm purge"
    clean "after postrm purge"
    pass "with the package's rule only group and ACLs; deb postrm remove takes the ACLs back, purge the group"
    ;;
  arch)
    bash -c 'source /src/packaging/arch/nurvoice.install; post_remove' >/dev/null || fail "post_remove"
    for d in /dev/uinput "/dev/input/$EV"; do [ -z "$(named "$d")" ] || fail "post_remove left ACLs on $d"; done
    groupdel nurvoice
    clean "after post_remove and groupdel"
    pass "with the package's rule only group and ACLs; Arch post_remove takes the ACLs back (the group stays, as it says)"
    ;;
esac

# 8) Debian, with a built .deb (packaging/deb/build-deb.sh): install, set up
# with the installed helper, dpkg -r takes the ACLs back, dpkg -P the group
if [ "$OS" = debian ] && [ -f /pkg.deb ]; then
  dpkg -i --force-depends /pkg.deb >/tmp/dpkg.out 2>&1 || { cat /tmp/dpkg.out; fail "dpkg -i"; }
  [ -f /usr/share/polkit-1/actions/org.nurrobin.nurvoice.keyboard-access.policy ] || fail "the .deb has no polkit action"
  grep -q '>/usr/lib/nurvoice/nurvoice-keyboard-access<' /usr/share/polkit-1/actions/org.nurrobin.nurvoice.keyboard-access.policy || fail "exec.path"
  /usr/lib/nurvoice/nurvoice-keyboard-access tester >/dev/null || fail "installed helper"
  [ ! -e /etc/udev/rules.d/70-nurvoice.rules ] || fail "the helper wrote a rule next to the package's"
  opens || fail "cannot open after the installed helper"
  dpkg -r --force-depends nurvoice >/tmp/dpkg.out 2>&1 || { cat /tmp/dpkg.out; fail "dpkg -r"; }
  for d in /dev/uinput "/dev/input/$EV"; do [ -z "$(named "$d")" ] || fail "dpkg -r left ACLs on $d"; done
  getent group nurvoice >/dev/null || fail "dpkg -r removed the group"
  dpkg -P --force-depends nurvoice >/tmp/dpkg.out 2>&1 || { cat /tmp/dpkg.out; fail "dpkg -P"; }
  clean "after dpkg -P"
  pass "the .deb brings helper and polkit action; dpkg -r takes the ACLs back, dpkg -P the group"
fi

# 7) Arch: the running service takes the keyboard once access is there,
# without a restart: (a) only /dev/uinput was missing and gets an ACL (the
# service watches /dev/uinput), (b) nothing was there and the helper runs
if [ "$OS" = arch ]; then
  export XDG_RUNTIME_DIR=/run/user/1500
  install -d -o tester -m 700 "$XDG_RUNTIME_DIR"
  D=/home/tester/nv
  runuser -u tester -- mkdir -p "$D/data"
  printf 'notify = false\nsounds = false\nvault_dir = "%s/vault"\n' "$D" >"$D/config.toml"
  chown tester "$D/config.toml"
  as() { runuser -u tester -- env XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR HOME=/home/tester "$@"; }
  status() { as env NURVOICE_DATA_DIR=$D/data /opt/nvbin/nurvoicectl status | python3 -c 'import json,sys; s=json.load(sys.stdin); h=s["hotkeys"]; print(h.get("state"), h.get("count", h.get("device", "")), s.get("keyboards"), str(s.get("uinput")).lower())' 2>/dev/null || echo "no answer"; }
  # service CASE WANT_BEFORE GRANT WANT_AFTER: starts nurvoiced, checks the
  # status, runs GRANT as root, waits for the status after it
  service() {
    rm -f "$D/started" "$D/stop"
    as dbus-run-session -- bash -c "
      pipewire >$D/pipewire-$1.log 2>&1 &
      sleep 1
      RUST_LOG=info NURVOICE_DATA_DIR=$D/data NURVOICE_CONFIG=$D/config.toml NURVOICE_DEVICE_FILTER='NurVoice selftest kbd $TAG' \
        NURVOICE_PASTE_NAME='NurVoice selftest paste $TAG' WAYLAND_DISPLAY=nv-no-desktop DISPLAY= /opt/nvbin/nurvoiced >$D/daemon-$1.log 2>&1 &
      for _ in \$(seq 100); do grep -q 'nurvoiced ready' $D/daemon-$1.log && break; sleep 0.1; done
      echo started >$D/started
      while [ ! -e $D/stop ]; do sleep 0.2; done
      kill \$(jobs -p) 2>/dev/null; wait
    " &
    local svc=$! got
    for _ in $(seq 150); do [ -e "$D/started" ] && break; sleep 0.1; done
    grep -q 'nurvoiced ready' "$D/daemon-$1.log" || { cat "$D/daemon-$1.log"; fail "$1: nurvoiced did not start"; }
    for _ in $(seq 30); do got=$(status); [ "$got" = "$2" ] && break; sleep 0.1; done
    [ "$got" = "$2" ] || { cat "$D/daemon-$1.log"; fail "$1: status before: $got, want $2"; }
    eval "$3"
    for _ in $(seq 50); do got=$(status); [ "$got" = "$4" ] && break; sleep 0.1; done
    [ "$got" = "$4" ] || { cat "$D/daemon-$1.log"; fail "$1: status after: $got, want $4"; }
    touch "$D/stop"; wait "$svc" || true
    sleep 0.5
  }
  # every input device readable (an unreadable one counts as no_access /dev/input)
  chmod 644 /dev/input/event*
  service uinput "no_access /dev/uinput 0 false" "setfacl -m u:tester:rw /dev/uinput" "keyboards 1 1 true"
  grep -q '/dev/uinput changed; trying the keyboards again' "$D/daemon-uinput.log" || fail "uinput: the service did not see /dev/uinput change"
  chmod 600 /dev/input/event*; setfacl -b /dev/uinput
  service helper "no_access /dev/input 0 false" '"$H" tester >/dev/null' "keyboards 1 1 true"
  pass "the running nurvoiced takes the keyboard without a restart: no_access /dev/uinput -> keyboards 1 after an ACL on /dev/uinput, no_access /dev/input -> keyboards 1 after the helper"
fi
INNER

# the newest .deb, if one was built
deb=()
pkg=$(ls -t "$ROOT"/target/packages/nurvoice_*.deb 2>/dev/null | head -1 || true)
[ -n "$pkg" ] && deb=(-v "$pkg:/pkg.deb:ro")
for os in "${systems[@]}"; do
  img=$(image "$os")
  echo "--- $os ($img)"
  docker run --rm --network none \
    --device-cgroup-rule='c 10:223 rwm' --device-cgroup-rule='c 13:* rwm' \
    -v "$ROOT:/src:ro" -v "$WORK/inner.sh:/inner.sh:ro" \
    -v "$BIN/nurvoiced:/opt/nvbin/nurvoiced:ro" -v "$BIN/nurvoicectl:/opt/nvbin/nurvoicectl:ro" "${deb[@]}" \
    "$img" bash /inner.sh "$os" "$kbd_ev" "$kbd_dev" "$other_ev" "$other_dev" "$TAG"
done
echo "--- keyboard grabbed by the container's service is free again"
echo "grabbed?" >&"${KBD[1]}"; read -r g <&"${KBD[0]}"; [ "$g" = free ] || { echo "FAIL: test keyboard still grabbed"; exit 1; }
echo "PASS: keyboard access in ${systems[*]}"
