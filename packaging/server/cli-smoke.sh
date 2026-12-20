#!/usr/bin/env bash
# Three real calls of nurvoicectl to a lean server over its Unix socket, the way the
# gateway instructions use it: `pair NAME --client` makes a pairing code, `join -`
# refuses what is no code, `transcribe` uploads audio and the router answers that no
# node can take it (a router without PCs). It does not join a PC: that needs a PC.
#
#   packaging/server/cli-smoke.sh WAV CTL...
#
# CTL... is how nurvoicectl is run where the server is, for example
#   nurvoicectl                                  (as root next to the service)
#   docker exec -i NAME nurvoicectl              (in the container)
# WAV is an audio file as that command sees it (packaging/server/make-wav.sh).
# The server's [listen] needs a public_urls entry, or `pair --client` has no route.
set -euo pipefail
wav=${1:?usage: cli-smoke.sh WAV CTL...}
shift
[ $# -gt 0 ] || { echo "usage: cli-smoke.sh WAV CTL..." >&2; exit 2; }
err=$(mktemp)
trap 'rm -f "$err"' EXIT

out=$("$@" pair smoke --client) || { echo "cli-smoke: pair smoke --client failed" >&2; exit 1; }
grep -q '^code: NV1' <<<"$out" || { echo "cli-smoke: pair printed no code:" >&2; echo "$out" >&2; exit 1; }
echo "cli-smoke: pair smoke --client: $(grep -m1 '^code: ' <<<"$out" | cut -c1-24)..."

if printf 'garbage\n' | "$@" join - >/dev/null 2>"$err"; then echo "cli-smoke: join accepted garbage" >&2; exit 1; fi
grep -q 'not a NurVoice v1 pairing ticket' "$err" || { echo "cli-smoke: join failed for another reason:" >&2; cat "$err" >&2; exit 1; }
echo "cli-smoke: join - refused garbage: $(head -c 100 "$err" | head -1)"

if "$@" --server transcribe "$wav" >/dev/null 2>"$err"; then echo "cli-smoke: transcribe worked without any node" >&2; exit 1; fi
grep -q 'no_node' "$err" || { echo "cli-smoke: transcribe failed for another reason:" >&2; cat "$err" >&2; exit 1; }
echo "cli-smoke: transcribe reached the router: no node can take the job"
