#!/usr/bin/env bash
# Copies a finished build (packaging/linux/build.sh) into DESTDIR as a system
# installation under PREFIX (default /usr). Shared by the PKGBUILD, the .deb
# and the AppImage, so every format gets the same tree:
#   PREFIX/lib/nurvoice/       nurvoiced, nurvoice-asr, nurvoice-ui, nurvoicectl,
#                              ONNX Runtime's GPU provider libraries if built,
#                              nurvoice-keyboard-access and -revoke (root helpers)
#   PREFIX/bin/                symlinks to them (the daemon finds nurvoice-asr
#                              next to its resolved path)
#   PREFIX/lib/systemd/user/   nurvoiced.service
#   PREFIX/lib/udev/rules.d/   70-nurvoice.rules
#   PREFIX/lib/sysusers.d/     nurvoice.conf (group nurvoice)
#   PREFIX/lib/modules-load.d/ nurvoice.conf (uinput)
#   PREFIX/share/polkit-1/actions/ the password prompt for nurvoice-keyboard-access
#   PREFIX/share/applications, icons, licenses
# Usage: packaging/linux/stage.sh DESTDIR [PREFIX] [TARGET_DIR]
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
dest=${1:?usage: stage.sh DESTDIR [PREFIX] [TARGET_DIR]}
prefix=${2:-/usr}
target=${3:-${CARGO_TARGET_DIR:-$root/target}}
rel=$target/release
p=$dest$prefix

install -d "$p/bin" "$p/lib/nurvoice"
for b in nurvoiced nurvoice-asr nurvoicectl; do
  install -Dm755 "$rel/$b" "$p/lib/nurvoice/$b"
done
# the UI comes from the size profile (see Cargo.toml, profile.release-ui)
install -Dm755 "$target/release-ui/nurvoice-ui" "$p/lib/nurvoice/nurvoice-ui"
for f in libonnxruntime_providers_shared.so libonnxruntime_providers_cuda.so; do
  if [ -e "$rel/$f" ]; then
    install -Dm755 "$(readlink -f "$rel/$f")" "$p/lib/nurvoice/$f"
    # the prebuilt provider names its build machine's folders and, with an
    # empty entry, the working directory as places to load libraries from;
    # a package must not ship that
    command -v patchelf >/dev/null || { echo "stage.sh: patchelf is needed to ship $f" >&2; exit 1; }
    patchelf --remove-rpath "$p/lib/nurvoice/$f"
  fi
done
for b in nurvoice-keyboard-access nurvoice-keyboard-revoke; do
  install -Dm755 "$root/packaging/linux/$b" "$p/lib/nurvoice/$b"
done
for b in nurvoiced nurvoice-ui nurvoicectl; do
  ln -sf "../lib/nurvoice/$b" "$p/bin/$b"
done

install -Dm644 "$root/packaging/linux/nurvoiced.service" "$p/lib/systemd/user/nurvoiced.service"
install -Dm644 "$root/packaging/linux/70-nurvoice.rules" "$p/lib/udev/rules.d/70-nurvoice.rules"
install -Dm644 "$root/packaging/linux/nurvoice.sysusers" "$p/lib/sysusers.d/nurvoice.conf"
install -Dm644 "$root/packaging/linux/nurvoice-modules.conf" "$p/lib/modules-load.d/nurvoice.conf"
# polkit reads actions only from /usr/share; the path names the helper of this prefix
install -d "$p/share/polkit-1/actions"
sed "s|/usr/lib/nurvoice/|$prefix/lib/nurvoice/|" "$root/packaging/linux/org.nurrobin.nurvoice.keyboard-access.policy" \
  >"$p/share/polkit-1/actions/org.nurrobin.nurvoice.keyboard-access.policy"
chmod 644 "$p/share/polkit-1/actions/org.nurrobin.nurvoice.keyboard-access.policy"
install -d "$p/share/applications"
if [ "$prefix" = /usr ]; then
  install -m644 "$root/dist/nurvoice.desktop" "$p/share/applications/nurvoice.desktop"
else
  # a prefix like /opt/nurvoice is not in the session's PATH
  sed "s|^Exec=.*|Exec=\"$prefix/bin/nurvoice-ui\"|" "$root/dist/nurvoice.desktop" >"$p/share/applications/nurvoice.desktop"
  chmod 644 "$p/share/applications/nurvoice.desktop"
fi
install -Dm644 "$root/dist/nurvoice.svg" "$p/share/icons/hicolor/scalable/apps/nurvoice.svg"
install -Dm644 "$root/LICENSE" "$p/share/licenses/nurvoice/LICENSE"
install -Dm644 "$root/crates/nurvoice-ui/fonts/OFL.txt" "$p/share/licenses/nurvoice/OFL-fonts.txt"
# the settings page "licenses" opens it from here
install -Dm644 "$root/THIRD-PARTY-LICENSES.md" "$p/share/licenses/nurvoice/THIRD-PARTY-LICENSES.md"
