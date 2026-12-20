#!/usr/bin/env bash
# Checks a `docker save | gzip` tarball before it goes onto a release: valid gzip,
# complete tar, a manifest.json, and every given tag in it.
#
#   packaging/server/check-image-tar.sh nurvoice-server-lean_0.2.0_arm64.tar.gz nurvoice-server:lean nurvoice-server:0.2.0-lean
set -euo pipefail
file=${1:?usage: check-image-tar.sh FILE.tar.gz TAG...}
shift
[ -s "$file" ] || { echo "check-image-tar: $file is empty or missing" >&2; exit 1; }
gzip -t "$file" || { echo "check-image-tar: $file is not a complete gzip file" >&2; exit 1; }
tar -tzf "$file" >/dev/null || { echo "check-image-tar: $file is not a complete tar archive" >&2; exit 1; }
tar -tzf "$file" | grep -Fx manifest.json >/dev/null || { echo "check-image-tar: no manifest.json in $file" >&2; exit 1; }
tar -xzOf "$file" manifest.json | python3 -I -c '
import json, sys
tags = {t for image in json.load(sys.stdin) for t in image.get("RepoTags") or []}
missing = [t for t in sys.argv[1:] if t not in tags]
if missing:
    sys.exit("check-image-tar: tags missing in the image file: " + ", ".join(missing) + " (has: " + ", ".join(sorted(tags)) + ")")
' "$@"
echo "check-image-tar: $file ok ($(du -h "$file" | cut -f1))"
