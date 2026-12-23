#!/usr/bin/env bash
# Photographs the own devices (settings page 01), the collection and a
# recording in the simulator, on an iPhone and an iPad, light and dark, with
# the built-in sample data of Debug builds (`-nvSample`, see SampleData.swift).
# Needs a Mac with Xcode, the built Rust core and the generated project.
#
#   apps/ios/scripts/shots.sh OUT_DIR
#   apps/ios/scripts/shots.sh --boot     only starts the simulators
set -euo pipefail

out="${1:?usage: shots.sh OUT_DIR | --boot}"
bundle=org.nurvoice.NurVoice

# The simulators Xcode comes with: the first start of a new one takes minutes.
device() {
    xcrun simctl list devices available -j | python3 -c '
import json, sys
found = {}
for runtime, devices in sorted(json.load(sys.stdin)["devices"].items()):
    if ".iOS-" in runtime:
        found.update({d["name"]: d["udid"] for d in devices})
print(next(found[n] for n in sys.argv[1:] if n in found))' "$@"
}

iphone="$(device 'iPhone 17' 'iPhone 17 Pro' 'iPhone 16')"
ipad="$(device 'iPad Pro 11-inch (M5)' 'iPad Pro 11-inch (M4)' 'iPad Air 11-inch (M3)')"
trap 'xcrun simctl shutdown all >/dev/null 2>&1 || true' EXIT
for d in "$iphone" "$ipad"; do xcrun simctl boot "$d" 2>/dev/null || true; done
# the first start takes many minutes: `shots.sh --boot` early in a CI job
[ "$out" = --boot ] && trap - EXIT && exit
mkdir -p "$out"
out="$(cd "$out" && pwd)"
cd "$(dirname "$0")/.."

if ! xcodebuild build -quiet -project NurVoice.xcodeproj -scheme NurVoice -configuration Debug \
    -destination 'generic/platform=iOS Simulator' -derivedDataPath build/shots >"$out/build.log" 2>&1; then
    grep -E 'error:' "$out/build.log" | sort -u
    exit 1
fi
app="build/shots/Build/Products/Debug-iphonesimulator/NurVoice.app"

for d in "$iphone" "$ipad"; do
    xcrun simctl bootstatus "$d" -b >/dev/null
    xcrun simctl install "$d" "$app"
    xcrun simctl status_bar "$d" override --time 10:31 --batteryState charged --batteryLevel 100 \
        --wifiBars 3 --cellularBars 4 --cellularMode active
done

quer=""
# shot DEVICE NAME SCENE light|dark [LANGUAGE] [TEXT SIZE]
shot() {
    local d="$1" file="$out/$2.png" scene="$3" look="$4" lang="${5:-de}" size="${6:-large}"
    local locale=de_DE last="" now="" same=0 data
    [ "$lang" = en ] && locale=en_US
    xcrun simctl terminate "$d" "$bundle" >/dev/null 2>&1 || true
    xcrun simctl ui "$d" appearance "$look"
    xcrun simctl ui "$d" content_size "$size"
    # without the picture of the last run that iOS shows while the app starts
    data="$(xcrun simctl get_app_container "$d" "$bundle" data)"
    rm -rf "$data/Library/SplashBoard"
    xcrun simctl launch "$d" "$bundle" -nvSample "$scene" -AppleLanguages "($lang)" -AppleLocale "$locale" >/dev/null
    sleep 3
    # stands still: three equal pictures in a row, and not the empty window
    # of an app that is still starting (a small file)
    for _ in $(seq 40); do
        xcrun simctl io "$d" screenshot "$file" >/dev/null 2>&1
        now="$(shasum "$file")"
        if [ "$now" = "$last" ] && [ "$(stat -f %z "$file")" -gt 120000 ]; then same=$((same + 1)); else same=0; fi
        [ "$same" -ge 2 ] && break
        last="$now"
        sleep 0.4
    done
    # a turned device is still photographed upright
    [ "$d" = "$ipad" ] && [ -n "$quer" ] && sips -r 270 "$file" >/dev/null
    echo "$2"
}

scenes() {
    local d="$1" p="$2" look name
    for look in light dark; do
        name=hell
        [ "$look" = dark ] && name=dunkel
        shot "$d" "$p-01-uebersicht-$name" schwarm "$look"
        shot "$d" "$p-02-ende-$name" schwarmUnten "$look"
        shot "$d" "$p-03-einzeln-$name" schwarmEinzeln "$look"
        shot "$d" "$p-04-abgleich-$name" schwarmFehler "$look"
        shot "$d" "$p-05-fern-$name" schwarmFern "$look"
        shot "$d" "$p-06-eigen-$name" schwarmEigen "$look"
        shot "$d" "$p-07-server-$name" schwarmServer "$look"
        shot "$d" "$p-08-entfernen-$name" schwarmEntfernen "$look"
        shot "$d" "$p-09-liste-$name" schwarmListe "$look"
        shot "$d" "$p-10-aufnahme-$name" schwarmAufnahme "$look"
        shot "$d" "$p-11-empfangen-$name" schwarmEmpfangen "$look"
        shot "$d" "$p-12-ausstehend-$name" schwarmAusstehend "$look"
    done
    shot "$d" "$p-13-erneuern" schwarmErneuern light
    shot "$d" "$p-14-ohne-regeln" schwarmAlt light
    shot "$d" "$p-15-englisch" schwarmFehler light en
    shot "$d" "$p-16-englisch-fern" schwarmFern dark en
    shot "$d" "$p-17-gross" schwarm light de accessibility-large
    shot "$d" "$p-18-gross-fern" schwarmFern light de accessibility-large
    shot "$d" "$p-19-gross-aufnahme" schwarmAufnahme light de accessibility-large
    shot "$d" "$p-20-start" start light
    shot "$d" "$p-21-koppeln" zuordnung light
}

scenes "$iphone" iphone &
phone=$!
shot "$ipad" ipad-22-hochformat schwarm light
shot "$ipad" ipad-23-hochformat-fern schwarmFern dark
# simctl cannot turn a device; the Simulator's menu can
open -a Simulator --args -CurrentDeviceUDID "$ipad"
sleep 8
osascript -e 'tell application "Simulator" to activate' \
    -e 'tell application "System Events" to tell process "Simulator"' \
    -e 'perform action "AXRaise" of (first window whose name contains "iPad")' \
    -e 'click menu item "Rotate Left" of menu "Device" of menu bar 1' -e 'end tell'
sleep 3
quer=1
scenes "$ipad" ipad
wait "$phone"
echo "$(find "$out" -name '*.png' | wc -l | tr -d ' ') pictures in $out"
