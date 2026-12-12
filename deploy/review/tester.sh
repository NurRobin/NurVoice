#!/usr/bin/env bash
# Testers of the worker in compose.yaml: one token per person, revocable
# one by one. Run it on the host, in the directory of compose.yaml and
# server.toml. See README.md.
#
#   ./tester.sh add NAME [QR.png]   a fresh token: prints the pairing ticket
#                                   (link and code) and writes it as a QR
#                                   picture, by default to ./NAME.png
#   ./tester.sh revoke NAME         takes that tester out, nobody else
#   ./tester.sh list                the testers and their limits
#
# NAME: a-z, 0-9, - and _; it shows up in the server's log. The ticket holds
# the token and is shown once; the server keeps only the token's hash, in
# its data volume. The running server takes a change over by itself, no
# restart.
#
# COMPOSE overrides the compose command (default: docker compose).
set -euo pipefail

usage() {
  sed -n '2,/^set -euo/p' "$0" | sed -e '$d' -e 's/^# \{0,1\}//' >&2
  exit 2
}

here=$(cd "$(dirname "$0")" && pwd)
read -r -a compose <<<"${COMPOSE:-docker compose}"
compose+=(-f "$here/compose.yaml")
config=/etc/nurvoice-server/server.toml

# One-off container next to the running server: same image, same data
# volume. -T: no terminal, so the QR picture comes through unchanged.
tester() {
  "${compose[@]}" run --rm -T --no-deps server --config "$config" tester "$@"
}

# The running server looks at the table with its next request anyway. The
# signal makes it look now, which ends a revoked tester's running jobs. A
# server started from an older image has no handler for it and would stop,
# so it only gets the signal when it runs the image the commands just used.
look_now() {
  local engine=${compose[0]} id image running current
  id=$("${compose[@]}" ps -q server 2>/dev/null | head -n1) || return 0
  [ -n "$id" ] || return 0
  image=$("${compose[@]}" config --images server 2>/dev/null | head -n1) || return 0
  running=$("$engine" inspect -f '{{.Image}}' "$id" 2>/dev/null) || return 0
  current=$("$engine" image inspect -f '{{.Id}}' "$image" 2>/dev/null) || return 0
  if [ "$running" = "$current" ]; then
    "${compose[@]}" kill -s HUP server >/dev/null
  else
    echo "the running server is older than its image; bring it up to date: docker compose up -d" >&2
  fi
}

cmd=${1:-}
case "$cmd" in
  add)
    if [ $# -lt 2 ] || [ $# -gt 3 ]; then usage; fi
    name=$2
    qr=${3:-$PWD/$name.png}
    # the picture is the key to the node: readable by its owner only
    umask 077
    tmp=$(mktemp "$qr.XXXXXX")
    trap 'rm -f "$tmp"' EXIT
    # picture on stdout, ticket text on stderr (the terminal)
    tester add "$name" --qr - >"$tmp"
    mv "$tmp" "$qr"
    trap - EXIT
    echo "qr:   $qr" >&2
    ;;
  revoke)
    [ $# -eq 2 ] || usage
    tester revoke "$2"
    look_now
    ;;
  list)
    [ $# -eq 1 ] || usage
    tester list
    ;;
  *) usage ;;
esac
