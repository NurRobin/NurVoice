#!/usr/bin/env bash
# The rolling pre-release `dev` of the repository: what the app's
# channel dev installs.
#
#   scripts/dev-release.sh version      prints the dev version of HEAD,
#                                       <Cargo version>-dev.<commits>+<sha>
#   scripts/dev-release.sh upload DIR   signs DIR's files and puts them on
#                                       the release dev, replacing older ones
#
# upload writes DIR/SHA256SUMS and DIR/SHA256SUMS.minisig (trusted comment
# "nurvoice version=<version>", which the app checks), checks the signature
# against the key built into the app, moves the tag dev to HEAD, uploads,
# renames the release to "NurVoice dev <version>" (the app reads the version
# from the title) and removes files of earlier dev builds. The version comes
# from NURVOICE_VERSION, else from `version`.
#
# The signing key is the DEV key, never the release key of stable and beta
# builds: NURVOICE_DEV_MINISIGN_KEY_FILE, default
# ~/.local/share/nurvoice-release/nurvoice-dev.key (the CI writes its secret
# NURVOICE_DEV_MINISIGN_KEY into a file). The app trusts it only for the
# release dev with a -dev.N version. A key with a password takes it from
# NURVOICE_DEV_MINISIGN_PASSWORD (minisign only); without the variable the
# key must have none. Needs gh (logged in, or GH_TOKEN), sha256sum and
# minisign or rsign.
set -euo pipefail
cd "$(dirname "$0")/.."
repo=${NURVOICE_REPO:-NurRobin/NurVoice}
tag=dev

dev_version() {
  local base n sha
  base=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
  n=$(git rev-list --count HEAD)
  sha=$(git rev-parse --short=7 HEAD)
  echo "$base-dev.$n+$sha"
}

case ${1:-} in
version)
  dev_version
  exit 0
  ;;
upload)
  dir=${2:?usage: $0 upload DIR}
  ;;
*)
  echo "usage: $0 version | upload DIR" >&2
  exit 2
  ;;
esac

version=${NURVOICE_VERSION:-$(dev_version)}
case $version in *-dev.*) ;; *) echo "$version is no dev version" >&2; exit 1 ;; esac
key=${NURVOICE_DEV_MINISIGN_KEY_FILE:-$HOME/.local/share/nurvoice-release/nurvoice-dev.key}
[ -r "$key" ] || { echo "no signing key at $key" >&2; exit 1; }
# the public half the app carries for dev builds
pub=$(sed -n 's/^pub const DEV_PUBLIC_KEY: &str = "\(.*\)";/\1/p' crates/nurvoice-models/src/update.rs)
[ -n "$pub" ] || { echo "no DEV_PUBLIC_KEY in crates/nurvoice-models/src/update.rs" >&2; exit 1; }

sha=$(git rev-parse HEAD)
# the tag needs the commit on GitHub
gh api "repos/$repo/commits/$sha" --silent 2>/dev/null || { echo "commit $sha is not on GitHub; push it first" >&2; exit 1; }

cd "$dir"
rm -f SHA256SUMS SHA256SUMS.minisig
mapfile -t files < <(find . -maxdepth 1 -type f -printf '%f\n' | sort)
[ ${#files[@]} -gt 0 ] || { echo "nothing in $dir" >&2; exit 1; }
sha256sum -- "${files[@]}" >SHA256SUMS
comment="nurvoice version=$version"
if command -v minisign >/dev/null; then
  if [ -n "${NURVOICE_DEV_MINISIGN_PASSWORD:-}" ]; then
    # minisign reads the password from standard input when that is no terminal
    printf '%s\n' "$NURVOICE_DEV_MINISIGN_PASSWORD" |
      minisign -S -s "$key" -m SHA256SUMS -x SHA256SUMS.minisig -t "$comment" >/dev/null
  else
    minisign -S -s "$key" -m SHA256SUMS -x SHA256SUMS.minisig -t "$comment" </dev/null >/dev/null
  fi
  minisign -V -P "$pub" -m SHA256SUMS -x SHA256SUMS.minisig -q
elif command -v rsign >/dev/null; then
  rsign sign -W -s "$key" -x SHA256SUMS.minisig -t "$comment" SHA256SUMS >/dev/null
  rsign verify -q -P "$pub" -x SHA256SUMS.minisig SHA256SUMS
else
  echo "needs minisign or rsign" >&2
  exit 1
fi
echo "signed SHA256SUMS for $version:"
cat SHA256SUMS

title="NurVoice dev $version"
notes="Rolling development build of the main branch ($sha), not tested. The app installs it in the channel dev after checking SHA256SUMS.minisig."
if gh release view "$tag" -R "$repo" >/dev/null 2>&1; then
  # the rolling tag moves to this commit
  gh api -X PATCH "repos/$repo/git/refs/tags/$tag" -f sha="$sha" -F force=true --silent
  gh release upload "$tag" -R "$repo" --clobber "${files[@]}"
  gh release upload "$tag" -R "$repo" --clobber SHA256SUMS SHA256SUMS.minisig
  gh release edit "$tag" -R "$repo" --prerelease --title "$title" --notes "$notes"
else
  gh release create "$tag" -R "$repo" --prerelease --target "$sha" --title "$title" --notes "$notes" \
    "${files[@]}" SHA256SUMS SHA256SUMS.minisig
fi
keep=" ${files[*]} SHA256SUMS SHA256SUMS.minisig "
gh release view "$tag" -R "$repo" --json assets -q '.assets[].name' | while read -r a; do
  case "$keep" in *" $a "*) ;; *) gh release delete-asset "$tag" "$a" -R "$repo" -y ;; esac
done
gh release view "$tag" -R "$repo" --json name,isPrerelease,isDraft,url,assets -q '{name, isPrerelease, isDraft, url, assets: [.assets[].name]}'
