#!/usr/bin/env bash
# Builds target/packages/NurVoice-VERSION-ARCH.AppImage from a finished build
# (packaging/linux/build.sh). The AppImage carries the programs and the files
# of stage.sh; glibc, PipeWire, D-Bus, xkbcommon and fontconfig come from the
# system. Build on the oldest distribution it should run on (glibc).
# APPIMAGETOOL points at appimagetool; otherwise version 1.9.1 is downloaded
# once into ~/.cache/nurvoice-build and checked.
# Usage: packaging/appimage/build-appimage.sh [TARGET_DIR]
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
target=${1:-${CARGO_TARGET_DIR:-$root/target}}
# NURVOICE_VERSION names a dev build; build metadata (+sha) stays out of the name
version=${NURVOICE_VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)}
version=${version%%+*}
arch=$(uname -m)
out=$root/target/packages
mkdir -p "$out"

tool=${APPIMAGETOOL:-}
if [ -z "$tool" ]; then
  [ "$arch" = x86_64 ] || { echo "set APPIMAGETOOL for $arch" >&2; exit 1; }
  tool=${XDG_CACHE_HOME:-$HOME/.cache}/nurvoice-build/appimagetool-1.9.1-x86_64.AppImage
  sha=ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0
  if ! echo "$sha  $tool" | sha256sum -c --status 2>/dev/null; then
    mkdir -p "$(dirname "$tool")"
    curl -fL -o "$tool" https://github.com/AppImage/appimagetool/releases/download/1.9.1/appimagetool-x86_64.AppImage
    echo "$sha  $tool" | sha256sum -c --quiet
    chmod +x "$tool"
  fi
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
app=$work/NurVoice.AppDir
"$root/packaging/linux/stage.sh" "$app" /usr "$target"
strip --strip-unneeded "$app"/usr/lib/nurvoice/{nurvoiced,nurvoice-asr,nurvoice-ui,nurvoicectl}
install -m755 "$root/packaging/appimage/AppRun" "$app/AppRun"
install -m644 "$root/dist/nurvoice.desktop" "$app/nurvoice.desktop"
install -m644 "$root/dist/nurvoice.svg" "$app/nurvoice.svg"
ln -s nurvoice.svg "$app/.DirIcon"

img=$out/NurVoice-$version-$arch.AppImage
rm -f "$img"
# without FUSE (containers, CI) the tool runs from its extracted copy
ARCH=$arch APPIMAGE_EXTRACT_AND_RUN=1 "$tool" --no-appstream "$app" "$img"
echo "$img"
