#!/usr/bin/env bash
# Builds target/packages/nurvoice_VERSION_ARCH.deb from a finished build
# (packaging/linux/build.sh). Uses dpkg-deb when it is there (Debian, Ubuntu,
# CI), otherwise assembles the ar archive itself, so it also runs elsewhere.
# Usage: packaging/deb/build-deb.sh [TARGET_DIR]
# NURVOICE_MAINTAINER sets the Maintainer field.
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
target=${1:-${CARGO_TARGET_DIR:-$root/target}}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
# The Debian revision. 0.2.0-1 is the first desktop package that provides nurvoice-cli;
# the 0.2.0 built before it (no revision) carries nurvoicectl without providing it, and
# packaging/server/control-cli.in breaks exactly the versions before 0.2.0-1. The Cargo
# version stays 0.2.0. Raise the revision for a rebuild of the same release.
revision=${NURVOICE_DEB_REVISION:-1}
case $(uname -m) in x86_64) arch=amd64 ;; aarch64) arch=arm64 ;; *) arch=$(uname -m) ;; esac
out=$root/target/packages
mkdir -p "$out"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

"$root/packaging/linux/stage.sh" "$work/root" /usr "$target"
strip --strip-unneeded "$work/root"/usr/lib/nurvoice/{nurvoiced,nurvoice-asr,nurvoice-ui,nurvoicectl}
install -Dm644 "$root/LICENSE" "$work/root/usr/share/doc/nurvoice/copyright"
# Debian keeps license texts under /usr/share/doc; the app looks there too
install -Dm644 "$work/root/usr/share/licenses/nurvoice/OFL-fonts.txt" "$work/root/usr/share/licenses/nurvoice/THIRD-PARTY-LICENSES.md" -t "$work/root/usr/share/doc/nurvoice/"
rm -rf "$work/root/usr/share/licenses"

# the highest GLIBC_x.y symbol version any binary needs
# the helpers are scripts, objdump fails on them
glibc=$({ objdump -T "$work"/root/usr/lib/nurvoice/* 2>/dev/null || true; } | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -1)
size=$(du -sk "$work/root" | cut -f1)
mkdir -p "$work/DEBIAN"
sed -e "s/@VERSION@/$version-$revision/" -e "s/@ARCH@/$arch/" -e "s/@SIZE@/$size/" -e "s/@GLIBC@/${glibc:-2.35}/" \
    -e "s/@MAINTAINER@/${NURVOICE_MAINTAINER:-NurVoice <nurvoice@users.noreply.github.com>}/" \
    "$root/packaging/deb/control.in" >"$work/DEBIAN/control"
install -m755 "$root/packaging/deb/postinst" "$root/packaging/deb/postrm" "$work/DEBIAN/"
(cd "$work/root" && find . -type f -printf '%P\0' | sort -z | xargs -0 md5sum) >"$work/DEBIAN/md5sums"

deb=$out/nurvoice_${version}-${revision}_${arch}.deb
rm -f "$deb"
if command -v dpkg-deb >/dev/null; then
  cp -a "$work/DEBIAN" "$work/root/DEBIAN"
  dpkg-deb --root-owner-group -Zxz --build "$work/root" "$deb"
else
  tarflags=(--owner=0 --group=0 --numeric-owner --sort=name --mtime="@${SOURCE_DATE_EPOCH:-$(git -C "$root" log -1 --format=%ct)}")
  tar -C "$work/DEBIAN" "${tarflags[@]}" -cJf "$work/control.tar.xz" .
  tar -C "$work/root" "${tarflags[@]}" -cJf "$work/data.tar.xz" .
  echo 2.0 >"$work/debian-binary"
  (cd "$work" && ar rcD "$deb" debian-binary control.tar.xz data.tar.xz)
fi
echo "$deb"
