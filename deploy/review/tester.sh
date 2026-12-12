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
# COMPOSE overrides the compose command (default: docker compose), also for
# "sudo docker compose" or "podman compose". ENGINE names the container
# command when it is not COMPOSE without its last word (podman-compose:
# ENGINE=podman).
set -euo pipefail

usage() {
  sed -n '2,/^set -euo/p' "$0" | sed -e '$d' -e 's/^# \{0,1\}//' >&2
  exit 2
}

here=$(cd "$(dirname "$0")" && pwd)
read -r -a compose <<<"${COMPOSE:-docker compose}"
engine=()
if [ -n "${ENGINE:-}" ]; then
  read -r -a engine <<<"$ENGINE"
elif [ "${#compose[@]}" -gt 1 ] && [ "${compose[-1]}" = compose ]; then
  engine=("${compose[@]:0:${#compose[@]}-1}")
fi
up="${compose[*]} up -d"
compose+=(-f "$here/compose.yaml")
config=/etc/nurvoice-server/server.toml

# One-off container next to the running server: same image, same data
# volume. -T: no terminal, so the QR picture comes through unchanged. The
# ticket leaves the container through its output, so these runs get no log
# driver (tester.compose.yaml): journald or syslog would keep the token.
tester() {
  "${compose[@]}" -f "$here/tester.compose.yaml" \
    run --rm -T --no-deps server --config "$config" tester "$@"
}

skipped() {
  echo "the server was not signalled: $1." >&2
  echo "It drops the tester with its next request; a job of the tester that runs right now still runs to its end." >&2
}

# The running server looks at the table with its next request anyway. The
# signal makes it look now, which ends a revoked tester's running jobs. A
# server started from an older image has no handler for it and would stop,
# so it only gets the signal when it runs the image the commands just used.
# Every way out without the signal says so.
look_now() {
  local id image running current
  if ! id=$("${compose[@]}" ps -q server 2>/dev/null | head -n1) || [ -z "$id" ]; then
    skipped "no running server found"
    return 0
  fi
  if [ "${#engine[@]}" -eq 0 ]; then
    skipped "set ENGINE to the container command (docker, podman) so the images can be compared"
    return 0
  fi
  if ! image=$("${compose[@]}" config --images server 2>/dev/null | head -n1) || [ -z "$image" ]; then
    skipped "the image of the service is not known"
    return 0
  fi
  if ! running=$("${engine[@]}" inspect -f '{{.Image}}' "$id" 2>/dev/null); then
    skipped "the running container cannot be inspected with '${engine[*]}'"
    return 0
  fi
  if ! current=$("${engine[@]}" image inspect -f '{{.Id}}' "$image" 2>/dev/null); then
    skipped "the image $image cannot be inspected with '${engine[*]}'"
    return 0
  fi
  if [ "$running" != "$current" ]; then
    skipped "it runs an older image than $image; bring it up to date with: $up"
    return 0
  fi
  if ! "${compose[@]}" kill -s HUP server >/dev/null; then
    skipped "the signal could not be sent"
  fi
}

cmd=${1:-}
case "$cmd" in
  add)
    if [ $# -lt 2 ] || [ $# -gt 3 ]; then usage; fi
    name=$2
    qr=${3:-$PWD/$name.png}
    if [ -d "$qr" ]; then
      echo "$qr is a directory; name the file for the QR picture" >&2
      exit 2
    fi
    # the picture is the key to the node: readable by its owner only
    umask 077
    tmp=$(mktemp -- "$qr.XXXXXX")
    trap 'rm -f -- "$tmp"' EXIT
    # picture on stdout, ticket text on stderr (the terminal)
    tester add "$name" --qr - >"$tmp"
    # replaces what is there, a link as the link itself
    mv -f -- "$tmp" "$qr"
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
