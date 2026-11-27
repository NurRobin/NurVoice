#!/usr/bin/env bash
# Type-checks the iOS core for aarch64-apple-ios on a machine without Xcode
# (Linux). Only `cargo check`: nothing is linked, so the C parts (SQLite,
# ring) need no iOS SDK. A stand-in C compiler emits an empty object for
# every C/asm file and SDKROOT points at an empty directory, which keeps
# cc-rs from calling xcrun. The real build is scripts/build-ios-core.sh on
# a Mac.
#
#   scripts/check-ios-core.sh [extra cargo args]
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
stub="$root/target/ios-check-stub"
mkdir -p "$stub/sdk"

cat >"$stub/cc" <<'EOF'
#!/bin/sh
# Stand-in compiler for cargo check: preprocessor and version queries go to
# clang, every compile produces an empty object for the iOS target.
out=""
prev=""
for a in "$@"; do
    [ "$prev" = "-o" ] && out="$a"
    case "$a" in
    # cc-rs uses the MSVC spelling for some files
    -Fo?*) out="${a#-Fo}" ;;
    esac
    prev="$a"
done
case " $* " in
*" -E "* | *" --version "* | *" -dM "*) exec clang "$@" ;;
esac
if [ -n "$out" ]; then
    exec clang -target arm64-apple-ios -c -x c /dev/null -o "$out"
fi
exit 0
EOF
chmod +x "$stub/cc"

ar="$(command -v llvm-ar || command -v ar)"
rustup target add aarch64-apple-ios aarch64-apple-ios-sim >/dev/null 2>&1 || true

cd "$root"
SDKROOT="$stub/sdk" \
    CC_aarch64_apple_ios="$stub/cc" \
    CXX_aarch64_apple_ios="$stub/cc" \
    AR_aarch64_apple_ios="$ar" \
    CC_aarch64_apple_ios_sim="$stub/cc" \
    CXX_aarch64_apple_ios_sim="$stub/cc" \
    AR_aarch64_apple_ios_sim="$ar" \
    IPHONEOS_DEPLOYMENT_TARGET=16.0 \
    cargo check -p nurvoice-mobile --target aarch64-apple-ios --target aarch64-apple-ios-sim "$@"
