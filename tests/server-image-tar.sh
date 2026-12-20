#!/usr/bin/env bash
# Tests the image export of server-packages.yml: that the pipe `docker save | gzip`
# fails as a whole when the export does (pipefail, the shell of the workflow),
# and that packaging/server/check-image-tar.sh refuses damaged files. Needs Docker.
# shellcheck disable=SC2016  # the single quotes hold code for bash -c
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
check=$root/packaging/server/check-image-tar.sh
work=$(mktemp -d)
trap 'docker image rm -f nurvoice-tartest:1 >/dev/null 2>&1 || true; rm -rf "$work"' EXIT
expect_fail() {
  local status=0
  "$@" >"$work/out" 2>&1 || status=$?
  [ "$status" != 0 ] || { echo "FAIL: succeeded, should not: $*" >&2; cat "$work/out" >&2; exit 1; }
  echo "  refused (exit $status) $(tail -1 "$work/out")"
}

echo "an image to save"
echo hello >"$work/f"
printf 'FROM scratch\nCOPY f /f\n' >"$work/Dockerfile"
docker build -q -t nurvoice-tartest:1 "$work" >/dev/null
docker save nurvoice-tartest:1 | gzip >"$work/good.tar.gz"
"$check" "$work/good.tar.gz" nurvoice-tartest:1

echo "the export of an image that does not exist"
# what the workflow ran before: the exit status of gzip, which is 0
status=0
bash -c 'set -e; docker save nurvoice-tartest:missing 2>/dev/null | gzip >"$1"' _ "$work/nosave.tar.gz" || status=$?
[ "$status" = 0 ] || { echo "FAIL: this docker already fails the pipe without pipefail" >&2; exit 1; }
echo "  without pipefail: exit 0 and a file of $(stat -c %s "$work/nosave.tar.gz") bytes (the bug)"
expect_fail bash -c 'set -eo pipefail; docker save nurvoice-tartest:missing 2>/dev/null | gzip >"$1"' _ "$work/nosave2.tar.gz"
# the shell the workflow files set (defaults.run.shell: bash)
grep -q '^    shell: bash' "$root/.github/workflows/server-packages.yml" || { echo "FAIL: server-packages.yml does not set shell: bash" >&2; exit 1; }

echo "damaged files"
expect_fail "$check" "$work/nosave.tar.gz" nurvoice-tartest:1
head -c 300 "$work/good.tar.gz" >"$work/cut.tar.gz"
expect_fail "$check" "$work/cut.tar.gz" nurvoice-tartest:1
gzip -dc "$work/good.tar.gz" | head -c 2000 | gzip >"$work/cut2.tar.gz"
expect_fail "$check" "$work/cut2.tar.gz" nurvoice-tartest:1
expect_fail "$check" "$work/good.tar.gz" nurvoice-tartest:other
tar -czf "$work/nomanifest.tar.gz" -C "$work" f
expect_fail "$check" "$work/nomanifest.tar.gz" nurvoice-tartest:1
echo "server-image-tar: ok"
