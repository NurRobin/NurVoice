#!/usr/bin/env bash
# Builds two packages in target/packages for the architecture this machine is
# (amd64 on x86_64, arm64 on aarch64; build natively on a machine of that
# architecture):
#   nurvoice-server_VERSION_ARCH.deb  the lean headless server (router, cache,
#       collection; no worker, so no recognition library, no libopus, no cmake
#       or clang), the systemd unit and example configurations
#   nurvoice-cli_VERSION_ARCH.deb     nurvoicectl (pair, join, status), which
#       nurvoice-server depends on
# The desktop package nurvoice carries nurvoicectl too. It declares
# Provides, Conflicts and Replaces nurvoice-cli, so a computer with the desktop
# app satisfies the dependency with it and never has both files.
#
#   packaging/server/build-deb.sh [--no-build]
#
# --no-build packages existing target/release/nurvoice-server (built with
# --no-default-features) and nurvoicectl. NURVOICE_VERSION (0.2.0-dev.5+abc1234)
# names a dev build: the .deb is then 0.2.0~dev.5, which sorts before 0.2.0, and
# the +sha stays out of the file name. Every version gets the Debian revision -1
# (NURVOICE_DEB_REVISION), as the desktop package has it: 0.2.0-1, 0.2.0~dev.5-1.
# The dependencies name fixed floors, not this build's version (control-server.in).
# NURVOICE_MAINTAINER sets the Maintainer field. NURVOICE_OUT_DIR is where the .deb
# files go (default target/packages). Uses dpkg-deb when it is there, otherwise
# assembles the ar archive itself.
#
# nurvoice-server installs:
#   /usr/lib/nurvoice/nurvoice-server        the program (the unit starts it there)
#   /usr/bin/nurvoice-server                 symlink
#   /usr/lib/systemd/system/nurvoice-server.service   deploy/server/nurvoice-server.service
#   /usr/lib/sysusers.d/nurvoice-server.conf          the group nurvoice-config (reads /etc/nurvoice-server)
#   /usr/share/nurvoice-server/server.example.toml       lean example (router, cache, socket)
#   /usr/share/nurvoice-server/server.full.example.toml  every option, with the worker
#   /usr/share/nurvoice-server/server.PROFILE.example.toml  the four init templates
#   (all also linked from /usr/share/doc/nurvoice-server)
# nurvoice-cli installs /usr/lib/nurvoice/nurvoicectl and /usr/bin/nurvoicectl.
# Nothing starts and no /etc/nurvoice-server/server.toml is written: the server
# needs a configuration first (see the message after the install).
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
target=${CARGO_TARGET_DIR:-$root/target}
case $(uname -m) in x86_64) arch=amd64 ;; aarch64) arch=arm64 ;; *) arch=$(uname -m) ;; esac

if [ "${1:-}" != --no-build ]; then
  (cd "$root" && cargo build --locked --release -p nurvoice-server --bin nurvoice-server -p nurvoice-ipc --bin nurvoicectl --no-default-features)
fi
for b in nurvoice-server nurvoicectl; do
  [ -x "$target/release/$b" ] || { echo "no $target/release/$b (build it, nurvoice-server with --no-default-features)" >&2; exit 1; }
done

cargo_version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
version=${NURVOICE_VERSION:-$cargo_version}
version=${version%%+*}
name_version=$version
case $version in *-*) version=${version/-/\~} ;; esac
# the Debian revision, as the desktop package has it (packaging/deb/build-deb.sh)
revision=${NURVOICE_DEB_REVISION:-1}
version=$version-$revision
name_version=$name_version-$revision

out=$(realpath -m "${NURVOICE_OUT_DIR:-$root/target/packages}")
mkdir -p "$out"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# pack NAME ROOTDIR: DEBIAN/control from control-NAME.in, then the archive
pack() {
  local name=$1 r=$2 glibc size deb
  # the highest GLIBC_x.y symbol version the programs need
  glibc=$({ objdump -T "$r"/usr/lib/nurvoice/* 2>/dev/null || true; } | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -1)
  size=$(du -sk "$r" | cut -f1)
  mkdir -p "$work/$name.DEBIAN"
  sed -e "s/@VERSION@/$version/g" -e "s/@ARCH@/$arch/" -e "s/@SIZE@/$size/" -e "s/@GLIBC@/${glibc:-2.35}/" \
      -e "s/@MAINTAINER@/${NURVOICE_MAINTAINER:-NurVoice <nurvoice@users.noreply.github.com>}/" \
      "$root/packaging/server/control-$name.in" >"$work/$name.DEBIAN/control"
  for f in postinst prerm postrm; do
    [ ! -f "$root/packaging/server/$f.$name" ] || install -m755 "$root/packaging/server/$f.$name" "$work/$name.DEBIAN/$f"
  done
  (cd "$r" && find . -type f -printf '%P\0' | sort -z | xargs -0 md5sum) >"$work/$name.DEBIAN/md5sums"
  deb=$out/nurvoice-${name}_${name_version}_${arch}.deb
  rm -f "$deb"
  if command -v dpkg-deb >/dev/null; then
    cp -a "$work/$name.DEBIAN" "$r/DEBIAN"
    dpkg-deb --root-owner-group -Zxz --build "$r" "$deb"
  else
    local tarflags=(--owner=0 --group=0 --numeric-owner --sort=name --mtime="@${SOURCE_DATE_EPOCH:-$(git -C "$root" log -1 --format=%ct)}")
    tar -C "$work/$name.DEBIAN" "${tarflags[@]}" -cJf "$work/$name.control.tar.xz" .
    tar -C "$r" "${tarflags[@]}" -cJf "$work/$name.data.tar.xz" .
    echo 2.0 >"$work/debian-binary"
    (cd "$work" && cp "$name.control.tar.xz" control.tar.xz && cp "$name.data.tar.xz" data.tar.xz && ar rcD "$deb" debian-binary control.tar.xz data.tar.xz && rm control.tar.xz data.tar.xz)
  fi
  echo "$deb"
}

# --- nurvoice-server
r=$work/server
install -Dm755 "$target/release/nurvoice-server" "$r/usr/lib/nurvoice/nurvoice-server"
strip --strip-unneeded "$r/usr/lib/nurvoice/nurvoice-server"
install -d "$r/usr/bin"
ln -s ../lib/nurvoice/nurvoice-server "$r/usr/bin/nurvoice-server"
install -Dm644 "$root/deploy/server/nurvoice-server.service" "$r/usr/lib/systemd/system/nurvoice-server.service"
install -Dm644 "$root/packaging/server/nurvoice-server.sysusers" "$r/usr/lib/sysusers.d/nurvoice-server.conf"
d=$r/usr/share/doc/nurvoice-server
# the examples live in /usr/share/nurvoice-server too: slim systems leave /usr/share/doc out
install -Dm644 "$root/deploy/server/server.lean.example.toml" "$r/usr/share/nurvoice-server/server.example.toml"
install -Dm644 "$root/deploy/server/server.example.toml" "$r/usr/share/nurvoice-server/server.full.example.toml"
mkdir -p "$d"
for profile in gateway gpu home cloud; do
  file=server.$profile.example.toml
  install -m644 "$root/deploy/server/$file" "$r/usr/share/nurvoice-server/$file"
done
for f in "$r"/usr/share/nurvoice-server/*.example.toml; do
  ln -s "../../nurvoice-server/${f##*/}" "$d/${f##*/}"
done
install -Dm644 "$root/LICENSE" "$d/copyright"
install -Dm644 "$root/THIRD-PARTY-LICENSES.md" "$d/THIRD-PARTY-LICENSES.md"
pack server "$r"

# --- nurvoice-cli
r=$work/cli
install -Dm755 "$target/release/nurvoicectl" "$r/usr/lib/nurvoice/nurvoicectl"
strip --strip-unneeded "$r/usr/lib/nurvoice/nurvoicectl"
install -d "$r/usr/bin"
ln -s ../lib/nurvoice/nurvoicectl "$r/usr/bin/nurvoicectl"
d=$r/usr/share/doc/nurvoice-cli
install -Dm644 "$root/LICENSE" "$d/copyright"
install -Dm644 "$root/THIRD-PARTY-LICENSES.md" "$d/THIRD-PARTY-LICENSES.md"
pack cli "$r"
