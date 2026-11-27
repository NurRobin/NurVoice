#!/usr/bin/env bash
# The job `build` of .github/workflows/windows.yml on Linux: tests of the
# platform-neutral crates and of the tray symbol under Wine, release build for x86_64-pc-windows-msvc
# with cargo-xwin, then packaging/windows/make-zip.ps1 in a PowerShell
# container and the setup (packaging/windows/nurvoice.iss) with Inno Setup's
# ISCC.exe under Wine. Result: target/packages/NurVoice-<version>-windows-x64.zip
# and target/packages/NurVoice-<version>-Setup.exe.
#
# Usage: scripts/windows-cross.sh [--no-test] [--no-build]
#   --no-build  only package what an earlier run built
# NURVOICE_VERSION (e.g. 0.1.0-dev.5+abc1234) sets the version the programs
# show and the packages are named after; default: Cargo.toml.
#
# Needs rustup (target x86_64-pc-windows-msvc), cargo-xwin, clang-cl and
# lld-link, cmake, wine and xvfb-run (tests), docker (zip), curl and
# cabextract (Visual C++ runtime). The first run downloads the MSVC CRT and
# Windows SDK (cargo-xwin, accepting their license), ninja into a venv and
# vc_redist.x64.exe and Inno Setup 6 (installed into a Wine prefix of its
# own); all of it except the cargo-xwin cache stays below target/tools. Inno
# Setup and the PowerShell image are pinned by checksum. vc_redist comes from
# Microsoft's own address, which always serves the newest runtime and so has
# no checksum to pin; the release builds on GitHub take the runner's runtime. Wine runs in its own prefixes and on a virtual X display.
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
triple=x86_64-pc-windows-msvc
test=1
build=1
for a in "$@"; do
  case $a in
    --no-test) test=0 ;;
    --no-build) build=0 test=0 ;;
    *) echo "usage: $0 [--no-test] [--no-build]" >&2; exit 2 ;;
  esac
done
version=${NURVOICE_VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)}
export NURVOICE_VERSION=$version

# Wine never reaches the desktop this runs on: a virtual X display only
wine_headless() { env -u WAYLAND_DISPLAY -u DISPLAY xvfb-run -a "$@"; }

export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$root/target}
case $CARGO_TARGET_DIR in
  "$root"/*) ;;
  *) echo "CARGO_TARGET_DIR must lie inside $root (make-zip.ps1 takes it relative)" >&2; exit 1 ;;
esac
tools=$CARGO_TARGET_DIR/tools
mkdir -p "$tools"
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-8}

for t in clang-cl lld-link cmake docker curl cabextract wine xvfb-run sha256sum; do
  command -v "$t" >/dev/null || { echo "missing $t" >&2; exit 1; }
done
# cargo also finds subcommands in ~/.cargo/bin, which need not be on PATH
cargo xwin --version >/dev/null 2>&1 || { echo "missing cargo-xwin (cargo install --locked cargo-xwin)" >&2; exit 1; }
rustup target list --installed | grep -qx $triple || rustup target add $triple

# cargo-xwin makes CMake use Ninja
if ! command -v ninja >/dev/null; then
  [ -x "$tools/venv/bin/ninja" ] || { uv venv -q "$tools/venv" && uv pip install -q --python "$tools/venv/bin/python" ninja; }
  export PATH=$tools/venv/bin:$PATH
fi

# ONNX Runtime asks for DirectML.lib and PathCch.lib; the SDK cargo-xwin
# unpacks has them only in lower and upper case, and lld-link on Linux
# matches case.
xwin_um=${XWIN_CACHE_DIR:-$HOME/.cache/cargo-xwin/xwin}/sdk/lib/um/x86_64
winlibs=$tools/winlibs
mkdir -p "$winlibs"
ln -sf "$xwin_um/directml.lib" "$winlibs/DirectML.lib"
ln -sf "$xwin_um/pathcch.lib" "$winlibs/PathCch.lib"
# no build machine paths (home directory, checkout) in the binaries
export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-Lnative=$winlibs --remap-path-prefix=$root=/nurvoice --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"

# The Visual C++ runtime for the zip, from Microsoft's redistributable: the
# exe carries a cabinet with the MSIs and their cabinets.
crt=$tools/vcredist/x64
if [ ! -f "$crt/vcruntime140.dll" ]; then
  work=$(mktemp -d)
  curl -sSfL -o "$work/vc_redist.x64.exe" https://aka.ms/vs/17/release/vc_redist.x64.exe
  # Microsoft replaces this file with every runtime update, so no checksum
  # is fixed here. VCREDIST_SHA256 pins the one you have checked (its
  # Authenticode signature, on Windows or with osslsigncode); without it
  # the checksum is printed, and the DLLs are taken on the word of TLS.
  crt_sum=$(sha256sum "$work/vc_redist.x64.exe" | cut -d' ' -f1)
  if [ -n "${VCREDIST_SHA256:-}" ]; then
    [ "$crt_sum" = "$VCREDIST_SHA256" ] || { echo "vc_redist.x64.exe is $crt_sum, expected $VCREDIST_SHA256" >&2; exit 1; }
  else
    echo "vc_redist.x64.exe sha256 $crt_sum (not pinned: set VCREDIST_SHA256 to require it)" >&2
  fi
  # the attached container is the last cabinet in the file
  off=$(grep -obUaP 'MSCF\x00\x00\x00\x00' "$work/vc_redist.x64.exe" | tail -1 | cut -d: -f1)
  tail -c +$((off + 1)) "$work/vc_redist.x64.exe" > "$work/attached.cab"
  cabextract -q -d "$work/attached" "$work/attached.cab" 2>/dev/null || true
  inner=$(grep -l 'msvcp140.dll_amd64' "$work"/attached/* | head -1)
  cabextract -q -d "$work/crt" "$inner" 2>/dev/null || true
  mkdir -p "$crt"
  for f in "$work"/crt/*_amd64; do cp "$f" "$crt/$(basename "$f" _amd64)"; done
  rm -rf "$work"
  [ -f "$crt/vcruntime140.dll" ] || { echo "no vcruntime140.dll in vc_redist.x64.exe" >&2; exit 1; }
fi

xwin() { cargo xwin "$@" --locked --target $triple; }

if [ $test = 1 ]; then
  export WINEPREFIX=$tools/wine WINEDEBUG=-all WINEDLLOVERRIDES="mscoree,mshtml="
  mkdir -p "$WINEPREFIX"
  wine_headless cargo xwin test --locked --target $triple -p nurvoice-base -p nurvoice-ipc
  # the tray symbol on Wine's notification area: states, clicks, TaskbarCreated
  wine_headless cargo xwin test --locked --target $triple -p nurvoice-platform --lib -- tray
  wineserver -k 2>/dev/null || true
fi

if [ $build = 1 ]; then
xwin build --release -p nurvoiced --bin nurvoiced -p nurvoice-ipc --bin nurvoicectl \
  -p nurvoice-asr --bin nurvoice-asr --no-default-features --features nurvoice-asr/onnx
xwin build --profile release-ui -p nurvoice-ui
fi

# make-zip.ps1 as on Windows, in PowerShell for Linux. The DLLs of ONNX
# Runtime are links into its download cache, which the container sees at the
# same path.
ort_cache=${ORT_CACHE_DIR:-$HOME/.cache/ort.pyke.io}
rel=${CARGO_TARGET_DIR#"$root"/}
docker run --rm --user "$(id -u):$(id -g)" -e HOME=/tmp \
  -v "$root:$root" -v "$ort_cache:$ort_cache:ro" -w "$root" \
  mcr.microsoft.com/powershell:lts-ubuntu-22.04@sha256:663a172849444279d8e7b50e19977b6e42380eae6856bdc8931ca08e2e03e92a \
  pwsh -NoProfile -File packaging/windows/make-zip.ps1 -TargetDir "$rel/$triple" -VcRuntimeDir "$crt" -Version "$version"

# Inno Setup 6 in a Wine prefix of its own, from its GitHub release
inno_version=6.7.4
inno_sha256=a549929319f9120716677c685535ca4671e4b937b5fdc87e2585f32d8eb30e8c
inno_prefix=$tools/inno-wine
iscc=$inno_prefix/drive_c/InnoSetup6/ISCC.exe
if [ ! -f "$iscc" ] || [ "$(cat "$inno_prefix/.version" 2>/dev/null)" != $inno_version ]; then
  work=$(mktemp -d)
  exe=$work/innosetup-$inno_version.exe
  curl -sSfL -o "$exe" "https://github.com/jrsoftware/issrc/releases/download/is-${inno_version//./_}/innosetup-$inno_version.exe"
  echo "$inno_sha256  $exe" | sha256sum -c --quiet || { echo "innosetup-$inno_version.exe: checksum mismatch" >&2; exit 1; }
  rm -rf "$inno_prefix"
  mkdir -p "$inno_prefix"
  WINEPREFIX=$inno_prefix WINEDEBUG=-all WINEDLLOVERRIDES="mscoree,mshtml=" \
    wine_headless wine "$exe" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP- /CURRENTUSER '/DIR=C:\InnoSetup6' /NOICONS
  WINEPREFIX=$inno_prefix wineserver -w
  rm -rf "$work"
  [ -f "$iscc" ] || { echo "Inno Setup did not install into $inno_prefix" >&2; exit 1; }
  echo $inno_version >"$inno_prefix/.version"
fi
file_version=${version%%+*}
stage=$root/target/packages/NurVoice-$file_version-windows-x64
w() { WINEPREFIX=$inno_prefix winepath -w "$1"; }
WINEPREFIX=$inno_prefix WINEDEBUG=-all wine_headless wine 'C:\InnoSetup6\ISCC.exe' /Q \
  "/DVersion=$version" "/DStage=$(w "$stage")" "/DRoot=$(w "$root")" "/O$(w "$root/target/packages")" \
  "$(w "$root/packaging/windows/nurvoice.iss")"
WINEPREFIX=$inno_prefix wineserver -w
ls -l "$root/target/packages/NurVoice-$file_version-windows-x64.zip" "$root/target/packages/NurVoice-$file_version-Setup.exe"
