#!/bin/bash
# Builds the iOS app and uploads it to App Store Connect, from where it goes
# to TestFlight. Runs on a Mac with Xcode, XcodeGen and rustup; the GitHub
# workflow .github/workflows/ios.yml calls it on its self-hosted runner.
#
#   apps/ios/scripts/testflight.sh              archive, upload, wait for Apple
#   apps/ios/scripts/testflight.sh --no-upload  archive and export the .ipa only
#
# The App Store Connect API key comes from ~/.appstoreconnect/asc.env of the
# account it runs as (ASC_KEY_ID, ASC_ISSUER_ID, ASC_KEY_PATH, ASC_TEAM_ID).
# With it Xcode signs in the cloud: certificates and profiles are fetched or
# created on the fly, nothing is installed by hand. Apple keeps one
# development certificate per key and machine, so every build with one key
# has to run as the same account on the Mac.
#
# Under GitHub Actions errors become annotations on the right file and line,
# and the job summary says what was built and what Apple answered; the full
# logs are attached by the workflow.
#
# Settings from the environment:
#   NURVOICE_BUNDLE_PREFIX  bundle id prefix of the team (default: ASC_BUNDLE_PREFIX
#                           from asc.env)
#   NURVOICE_CONNECT_URL    another NurVoice Connect server built into the app than
#                           the one in project.yml (also from asc.env)
#   BUILD_NUMBER            CFBundleVersion (default: UTC time, YYYYMMDDHHMM)
#   APPLE_WAIT_MINUTES      how long to wait for Apple's processing (default 30)
set -euo pipefail

upload=1
[ "${1:-}" = --no-upload ] && upload=0

root=$(cd "$(dirname "$0")/../../.." && pwd)
env_file=$HOME/.appstoreconnect/asc.env
summary=${GITHUB_STEP_SUMMARY:-/dev/null}
gha=0
[ -n "${GITHUB_ACTIONS:-}" ] && gha=1

note() { printf '%s\n' "$*" >> "$summary"; }

# xcodebuild and validation lines -> one annotation each, without duplicates.
# "path:line:col: error: text" points at the file; everything else is general.
report_errors() {
    local log=$1 title=$2
    note "### $title"
    note '```'
    grep -E '(^|: )error: |^error: ' "$log" | sed -E 's/^[0-9-]+ [0-9:.]+ xcodebuild\[[0-9:]+\] //' \
        | sort -u | head -30 | tee -a "$summary" | while IFS= read -r line; do
        [ "$gha" = 1 ] || { echo "$line"; continue; }
        if [[ $line =~ ^([^:]+):([0-9]+):([0-9]+):\ error:\ (.*)$ ]]; then
            file=${BASH_REMATCH[1]#"$root"/}
            echo "::error file=$file,line=${BASH_REMATCH[2]},col=${BASH_REMATCH[3]},title=$title::${BASH_REMATCH[4]}"
        else
            msg=${line#*error: }
            echo "::error title=$title::$msg"
        fi
    done
    note '```'
}

[ -r "$env_file" ] || { echo "::error title=Signing::$env_file missing on the runner"; exit 2; }
# the caller's value wins over the one in asc.env
connect_from_env=${NURVOICE_CONNECT_URL-}
connect_was_set=${NURVOICE_CONNECT_URL+1}
# shellcheck disable=SC1090
. "$env_file"
[ -n "$connect_was_set" ] && NURVOICE_CONNECT_URL=$connect_from_env
connect=${NURVOICE_CONNECT_URL:-}
case "$connect" in
    ''|https://*) ;;
    *) echo "::error title=Connect::NURVOICE_CONNECT_URL must be an https address or empty"; exit 2 ;;
esac

prefix=${NURVOICE_BUNDLE_PREFIX:-${ASC_BUNDLE_PREFIX:-}}
[ -n "$prefix" ] || { echo "::error title=Signing::no bundle prefix: set ASC_BUNDLE_PREFIX in $env_file"; exit 2; }
build=${BUILD_NUMBER:-$(date -u +%Y%m%d%H%M)}
out=$root/apps/ios/build/release
auth=(-allowProvisioningUpdates
      -authenticationKeyPath "$ASC_KEY_PATH"
      -authenticationKeyID "$ASC_KEY_ID"
      -authenticationKeyIssuerID "$ASC_ISSUER_ID")
version=$(sed -n 's/^ *MARKETING_VERSION: *"\{0,1\}\([^"]*\)"\{0,1\}$/\1/p' "$root/apps/ios/project.yml" | head -1)

note "## NurVoice iOS $version ($build)"
# only a value that was set replaces the one of project.yml
connect_arg=()
if [ -n "$connect" ]; then
    connect_arg=(NURVOICE_CONNECT_URL="$connect")
    note "Connect server of the build: $connect"
fi
note "Team $ASC_TEAM_ID, bundle prefix \`$prefix\`, commit \`$(git -C "$root" rev-parse --short HEAD)\`"

# An account without a GUI session (the runner's) has no login keychain; it
# keeps a build keychain whose password sits next to the API key.
# A runner started by launchd has no keychain search list of its own, so the
# keychain is named by path and made the default for this run.
if [ -r "$HOME/.appstoreconnect/keychain.pass" ]; then
    kc=$HOME/Library/Keychains/build.keychain-db
    kcp=$(cat "$HOME/.appstoreconnect/keychain.pass")
    security list-keychains -d user -s "$kc"
    security default-keychain -d user -s "$kc"
    security unlock-keychain -p "$kcp" "$kc"
    security set-keychain-settings "$kc"
    security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$kcp" "$kc" >/dev/null 2>&1 || true
    unset kcp
fi

rm -rf "$out"
mkdir -p "$out"

echo "== Rust core"
"$root/scripts/build-ios-core.sh" > "$out/core.log" 2>&1 || {
    report_errors "$out/core.log" "Rust core"
    tail -20 "$out/core.log"
    exit 1
}

echo "== Xcode project"
cd "$root/apps/ios"
xcodegen generate --quiet

echo "== archive"
xcodebuild archive -project NurVoice.xcodeproj -scheme NurVoice \
    -destination 'generic/platform=iOS' -archivePath "$out/NurVoice.xcarchive" \
    "${auth[@]}" \
    DEVELOPMENT_TEAM="$ASC_TEAM_ID" NURVOICE_BUNDLE_PREFIX="$prefix" CURRENT_PROJECT_VERSION="$build" \
    ${connect_arg[@]+"${connect_arg[@]}"} \
    > "$out/archive.log" 2>&1 || { report_errors "$out/archive.log" "Archive"; exit 1; }
note "- archive: ok"

destination=upload
[ "$upload" = 0 ] && destination=export
cat > "$out/ExportOptions.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>method</key><string>app-store-connect</string>
<key>destination</key><string>$destination</string>
<key>teamID</key><string>$ASC_TEAM_ID</string>
<key>signingStyle</key><string>automatic</string>
<key>manageAppVersionAndBuildNumber</key><false/>
</dict></plist>
EOF

echo "== export ($destination)"
# Xcode's export runs rsync from PATH and fails with Homebrew's rsync 3.x
PATH=/usr/bin:/bin:/usr/sbin:/sbin:$PATH \
xcodebuild -exportArchive -archivePath "$out/NurVoice.xcarchive" \
    -exportOptionsPlist "$out/ExportOptions.plist" -exportPath "$out/export" "${auth[@]}" \
    > "$out/export.log" 2>&1 || { report_errors "$out/export.log" "App Store validation"; exit 1; }

if [ "$upload" = 0 ]; then
    note "- export: .ipa built, not uploaded"
    exit 0
fi
note "- upload: ok"

# Apple checks the build again after the upload (for example App Intent
# wording) and only reports that through the API, so wait for its verdict.
if ! command -v asc-api >/dev/null; then
    note "- Apple processing: not checked (asc-api missing on the runner)"
    exit 0
fi
app=$(asc-api GET "/v1/apps?filter%5BbundleId%5D=$prefix.NurVoice&fields%5Bapps%5D=bundleId" | sed '$d' \
    | /usr/bin/python3 -c 'import json,sys; d=json.load(sys.stdin)["data"]; print(d[0]["id"] if d else "")')
[ -n "$app" ] || { echo "::error title=App Store Connect::no app with bundle id $prefix.NurVoice"; exit 1; }

echo "== waiting for Apple's processing"
deadline=$(( $(date +%s) + ${APPLE_WAIT_MINUTES:-30} * 60 ))
state=
while [ "$(date +%s)" -lt "$deadline" ]; do
    state=$(asc-api GET "/v1/apps/$app/buildUploads?limit=20" | sed '$d' | /usr/bin/python3 -c '
import json, sys
build = sys.argv[1]
for u in json.load(sys.stdin).get("data", []):
    a = u["attributes"]
    if a.get("cfBundleVersion") == build:
        s = a.get("state") or {}
        print(s.get("state", "UNKNOWN"))
        for e in s.get("errors") or []:
            print("E\t%s\t%s" % (e.get("code", ""), e.get("description", "")))
        for w in s.get("warnings") or []:
            print("W\t%s\t%s" % (w.get("code", ""), w.get("description", "")))
        break
' "$build")
    case "$(head -1 <<<"$state")" in
        COMPLETE|FAILED) break ;;
    esac
    sleep 30
done

verdict=$(head -1 <<<"$state")
while IFS=$'\t' read -r kind code text; do
    case "$kind" in
        E) echo "::error title=Apple processing $code::$text"; note "- Apple error $code: $text" ;;
        W) echo "::warning title=Apple processing $code::$text"; note "- Apple warning $code: $text" ;;
    esac
done < <(tail -n +2 <<<"$state")

case "$verdict" in
    COMPLETE) note "- Apple processing: done, build $build is in TestFlight" ;;
    FAILED) note "- Apple processing: **failed**"; exit 1 ;;
    *) note "- Apple processing: still running after ${APPLE_WAIT_MINUTES:-30} min ($verdict)"
       echo "::warning title=Apple processing::not finished after ${APPLE_WAIT_MINUTES:-30} minutes" ;;
esac
