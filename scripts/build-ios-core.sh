#!/usr/bin/env bash
# Builds the iOS core on a Mac with Xcode: the Rust static library for the
# device (aarch64-apple-ios) and the simulator (aarch64-apple-ios-sim),
# fresh Swift bindings, and NurVoiceCoreFFI.xcframework for the app.
#
#   scripts/build-ios-core.sh            # release build
#   PROFILE=dev scripts/build-ios-core.sh
#   IPHONEOS_DEPLOYMENT_TARGET=17.0 scripts/build-ios-core.sh
#
# Output (apps/ios/NurVoiceCore/):
#   nurvoice_mobile.swift            generated Swift API (checked in)
#   nurvoice_mobileFFI.h/.modulemap  generated C header and module map (checked in)
#   NurVoiceCoreFFI.xcframework      the libraries (build output, not checked in)
#
# On Linux, scripts/check-ios-core.sh type-checks the same targets.
set -euo pipefail

if [ "$(uname -s)" != "Darwin" ]; then
    echo "build-ios-core.sh needs macOS with Xcode (xcodebuild, the iOS SDKs)." >&2
    echo "On Linux use scripts/check-ios-core.sh." >&2
    exit 1
fi
command -v xcodebuild >/dev/null || {
    echo "xcodebuild not found: install Xcode and run xcode-select" >&2
    exit 1
}

root="$(cd "$(dirname "$0")/.." && pwd)"
out="$root/apps/ios/NurVoiceCore"
profile="${PROFILE:-release}"
export IPHONEOS_DEPLOYMENT_TARGET="${IPHONEOS_DEPLOYMENT_TARGET:-17.0}"
targets=(aarch64-apple-ios aarch64-apple-ios-sim)
lib=libnurvoice_mobile.a

case "$profile" in
release) dir=release flag=(--release) ;;
dev) dir=debug flag=() ;;
*) dir="$profile" flag=(--profile "$profile") ;;
esac

cd "$root"
rustup target add "${targets[@]}" aarch64-apple-darwin

for t in "${targets[@]}"; do
    echo "== $t"
    cargo build --locked -p nurvoice-mobile --lib --target "$t" ${flag[@]+"${flag[@]}"}
done

# Bindings from the host library's metadata (library mode): the same
# crate, so the same interface as the iOS libraries.
echo "== bindings"
cargo build --locked -p nurvoice-mobile --lib --target aarch64-apple-darwin ${flag[@]+"${flag[@]}"}
cargo run --locked -q -p nurvoice-mobile --features bindgen --bin uniffi-bindgen -- \
    generate --library "target/aarch64-apple-darwin/$dir/libnurvoice_mobile.dylib" \
    --language swift --out-dir "$out"

# The XCFramework wants the module map as module.modulemap next to the header.
headers="$(mktemp -d)"
trap 'rm -rf "$headers"' EXIT
cp "$out/nurvoice_mobileFFI.h" "$headers/"
cp "$out/nurvoice_mobileFFI.modulemap" "$headers/module.modulemap"

echo "== xcframework"
rm -rf "$out/NurVoiceCoreFFI.xcframework"
args=()
for t in "${targets[@]}"; do
    args+=(-library "target/$t/$dir/$lib" -headers "$headers")
done
xcodebuild -create-xcframework "${args[@]}" -output "$out/NurVoiceCoreFFI.xcframework"

echo "done: $out/NurVoiceCoreFFI.xcframework and $out/nurvoice_mobile.swift"
