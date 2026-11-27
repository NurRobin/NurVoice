#!/usr/bin/env bash
# Puts cuDNN 9 (for CUDA 13) into DEST, the nurvoice-libs folder next to
# nurvoice-asr. ONNX Runtime's CUDA provider needs it for Parakeet, Canary and
# Cohere on the GPU; without it they run on the CPU. Downloads NVIDIA's
# redistributable archive once into ~/.cache/nurvoice/dl and checks it.
# Usage: scripts/fetch-cudnn.sh DEST
set -euo pipefail
dest=${1:?usage: fetch-cudnn.sh DEST}
ver=9.28.1.4
name=cudnn-linux-x86_64-${ver}_cuda13-archive
sha=324d85cd0f3415c28cf5b193584ea5a2903feb92ac77fb8995017fd3ecbb4283
url=https://developer.download.nvidia.com/compute/cudnn/redist/cudnn/linux-x86_64/$name.tar.xz
cache=${XDG_CACHE_HOME:-$HOME/.cache}/nurvoice/dl
if [ -e "$dest/libcudnn.so.9" ] && [ "$(cat "$dest/.cudnn-version" 2>/dev/null)" = "$ver" ]; then
  exit 0
fi
mkdir -p "$cache" "$dest"
if ! echo "$sha  $cache/$name.tar.xz" | sha256sum -c --status 2>/dev/null; then
  echo "downloading cuDNN $ver (about 900 MB) ..."
  curl -fL -C - -o "$cache/$name.tar.xz" "$url"
  echo "$sha  $cache/$name.tar.xz" | sha256sum -c --quiet
fi
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
# only the shared libraries; headers and static libraries stay out
tar -xJf "$cache/$name.tar.xz" -C "$tmp" --wildcards "$name/lib/libcudnn*.so*" "$name/LICENSE"
cp -a "$tmp/$name"/lib/libcudnn*.so* "$dest/"
cp "$tmp/$name/LICENSE" "$dest/cudnn-LICENSE"
echo "$ver" >"$dest/.cudnn-version"
echo "cuDNN $ver in $dest"
