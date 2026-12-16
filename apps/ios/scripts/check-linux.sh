#!/usr/bin/env bash
# What can be checked of the iOS app without a Mac:
#
#  1. NurVoiceKit builds and its tests pass (swift test).
#  2. The generated core bindings and the Foundation-only glue (CoreHost,
#     CoreMapping, CoreBox, ShareInbox, InboxEntry, SecondMicLinker)
#     compile against NurVoiceKit, link to the Linux host build of
#     nurvoice-mobile and pass a smoke run against the real core.
#  3. Every other Swift file of the app, its extensions and the
#     NurVoiceDesign package (SwiftUI, so Apple-only) parses
#     (swiftc -parse: syntax only; SwiftUI, UIKit, AVFoundation and the
#     other Apple frameworks do not exist on Linux, so no type check).
#  4. Every text of the string catalogs has its German translation with
#     the same placeholders (scripts/check-strings.py).
#
#   apps/ios/scripts/check-linux.sh            all four
#   SKIP_SMOKE=1 apps/ios/scripts/check-linux.sh   without the Rust build
set -euo pipefail

ios="$(cd "$(dirname "$0")/.." && pwd)"
root="$(cd "$ios/../.." && pwd)"
out="$ios/.linux-check"
kit="$ios/Packages/NurVoiceKit"
mkdir -p "$out"

echo "== 1. NurVoiceKit: swift test"
swift test --package-path "$kit" 2>&1 | grep -E "^(✔|✘|error|.*error:)|Test run" | tail -5
swift test --package-path "$kit" >/dev/null 2>&1 || { echo "NurVoiceKit tests failed" >&2; exit 1; }

if [ -z "${SKIP_SMOKE:-}" ]; then
    echo "== 2. core glue against the Rust core"
    (cd "$root" && cargo build -q -p nurvoice-mobile --lib)
    lib="${CARGO_TARGET_DIR:-$root/target}/debug"

    # NurVoiceKit as a static library with its module
    rm -rf "$out/kit" "$out/ffi"
    mkdir -p "$out/kit" "$out/ffi"
    swiftc -parse-as-library -emit-library -static -emit-module \
        -module-name NurVoiceKit -swift-version 6 \
        -emit-module-path "$out/kit/NurVoiceKit.swiftmodule" \
        -o "$out/kit/libNurVoiceKit.a" "$kit"/Sources/NurVoiceKit/*.swift

    # The C module of the bindings; the checked-in module map names
    # Darwin, which Linux does not have.
    cp "$ios/NurVoiceCore/nurvoice_mobileFFI.h" "$out/ffi/"
    cat >"$out/ffi/module.modulemap" <<'EOF'
module nurvoice_mobileFFI {
    header "nurvoice_mobileFFI.h"
    export *
}
EOF

    swiftc -swift-version 6 -module-name NurVoiceSmoke \
        -I "$out/ffi" -I "$out/kit" -L "$out/kit" -lNurVoiceKit \
        -L "$lib" -lnurvoice_mobile \
        "$ios/NurVoiceCore/nurvoice_mobile.swift" \
        "$ios/NurVoice/Core/CoreMapping.swift" \
        "$ios/NurVoice/Core/CoreHost.swift" \
        "$ios/NurVoice/Core/CoreBox.swift" \
        "$ios/NurVoice/Core/CloudConfig.swift" \
        "$ios/NurVoice/System/SecondMicLinker.swift" \
        "$ios/NurVoice/Services/ShareInbox.swift" \
        "$ios/Shared/Group/InboxEntry.swift" \
        "$ios/scripts/linux-smoke/main.swift" \
        -o "$out/smoke"
    LD_LIBRARY_PATH="$lib" "$out/smoke"
fi

echo "== 3. syntax of the Apple-only files"
n=0
while IFS= read -r -d '' f; do
    swiftc -parse "$f" >/dev/null
    n=$((n + 1))
done < <(find "$ios/NurVoice" "$ios/Shared" "$ios/NurVoiceWidgets" "$ios/NurVoiceShare" \
    "$ios/NurVoiceNotify" "$ios/NurVoiceWatch" "$ios/Packages/NurVoiceDesign" \
    -name '*.swift' -print0 2>/dev/null)
echo "parsed $n files"

echo "== 4. string catalogs"
python3 "$ios/scripts/check-strings.py"
echo "check-linux: ok"
