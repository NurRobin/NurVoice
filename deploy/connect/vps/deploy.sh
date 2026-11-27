#!/usr/bin/env bash
# Rolls NurVoice Connect out to a host over ssh from a commit of this repository.
#   deploy/connect/vps/deploy.sh [commit]     (default: HEAD)
# Streams a git archive of the commit to the host together with install.sh
# and its SHA-256; install.sh checks the archive, builds the image on the
# host and restarts the container. Nothing passes through a shared path on
# the host.
#
# What is the host's own (domain, where the proxy keeps the certificate, the
# container subnet) comes from site.env next to this script, or the file
# NVC_SITE names; site.env.example says what goes in. It is not part of the
# repository. Without it the example values are used, and the host will
# not start the service for want of a certificate.
set -euo pipefail

host=${NVC_HOST:?set NVC_HOST to the ssh host to deploy to}
here=$(cd "$(dirname "$0")" && pwd)
site=${NVC_SITE:-$here/site.env}
site_arg=
if [ -f "$site" ]; then
    # NAME=value lines only; install.sh checks them again before using one
    values=$(grep -Ev '^[[:space:]]*(#|$)' "$site" || true)
    if grep -Evq '^NVC_[A-Z_]+=[A-Za-z0-9._:/@-]*$' <<<"$values"; then
        echo "$site: only lines like NVC_NAME=value (letters, digits, . _ : / @ -)" >&2
        exit 2
    fi
    site_arg=$(base64 -w0 <<<"$values")
else
    echo "deploy.sh: no $site, deploying with the example values of site.env.example" >&2
fi
rev=${1:-HEAD}
repo=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
sha=$(git -C "$repo" rev-parse --verify "$rev^{commit}")

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git -C "$repo" archive --format=tar -o "$work/src.tar" "$sha"
sum=$(sha256sum "$work/src.tar" | cut -d' ' -f1)
# base64 survives the remote shell's word splitting unquoted
script=$(git -C "$repo" show "$sha:deploy/connect/vps/install.sh" | base64 -w0)

echo "deploying $sha to $host (snapshot sha256 $sum)"
ssh "$host" "bash -c \"\$(echo $script | base64 -d)\" install.sh $sha $sum $site_arg" <"$work/src.tar"
