#!/usr/bin/env bash
# Builds a dev build of HEAD and puts it on the rolling pre-release `dev` of
# the repository, as .github/workflows/dev.yml does on a push to main:
#   - Windows setup and zip (scripts/windows-cross.sh, Wine and Docker)
#   - Linux AppImage (packaging/linux/build.sh, build-appimage.sh); built on
#     this machine it needs a glibc as new as this machine's
#   - SHA256SUMS signed with the dev key (never the release key), upload
#     (scripts/dev-release.sh)
# The version is <Cargo version>-dev.<commits>+<sha>; the programs show it.
#
# Usage: scripts/publish-dev.sh [--no-linux] [--no-windows] [--no-upload]
#   --no-upload  build and sign into target/dev only
# HEAD has to be pushed (the tag dev points at it). The signing key and gh as
# in scripts/dev-release.sh.
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
linux=1 windows=1 upload=1
for a in "$@"; do
  case $a in
    --no-linux) linux=0 ;;
    --no-windows) windows=0 ;;
    --no-upload) upload=0 ;;
    *) echo "usage: $0 [--no-linux] [--no-windows] [--no-upload]" >&2; exit 2 ;;
  esac
done
[ -z "$(git status --porcelain --untracked-files=no)" ] || { echo "uncommitted changes: a dev build is a commit" >&2; exit 1; }
version=$(scripts/dev-release.sh version)
file_version=${version%%+*}
export NURVOICE_VERSION=$version
echo "== NurVoice $version"
out=$root/target/dev
rm -rf "$out"
mkdir -p "$out"

if [ $windows = 1 ]; then
  scripts/windows-cross.sh --no-test
  cp target/packages/NurVoice-"$file_version"-Setup.exe target/packages/NurVoice-"$file_version"-windows-x64.zip "$out/"
fi
if [ $linux = 1 ]; then
  packaging/linux/build.sh
  packaging/appimage/build-appimage.sh
  cp target/packages/NurVoice-"$file_version"-"$(uname -m)".AppImage "$out/"
fi
ls -l "$out"
if [ $upload = 1 ]; then
  scripts/dev-release.sh upload "$out"
fi
