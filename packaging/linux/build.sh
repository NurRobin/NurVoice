#!/usr/bin/env bash
# Release build of everything the packages ship: nurvoiced, nurvoicectl and
# nurvoice-asr in one cargo call into target/release, the UI in a second one
# (so it does not pick up the daemon's backend features) with the size
# profile release-ui into target/release-ui.
#
# NURVOICE_ASR_FEATURES selects the speech engines of nurvoice-asr:
#   onnx (default)       whisper.cpp and ONNX Runtime on the CPU, runs everywhere
#   cuda,onnx,ort-cuda   NVIDIA GPU; needs the CUDA toolkit to build and
#                        CUDA 13 plus cuDNN 9 on the user's system to run
set -euo pipefail
cd "$(dirname "$0")/../.."
feat=${NURVOICE_ASR_FEATURES-onnx}
# no build machine paths (home directory, checkout) in the binaries
cargo_home=${CARGO_HOME:-$HOME/.cargo}
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$PWD=/nurvoice --remap-path-prefix=$cargo_home=/cargo"
export CFLAGS="${CFLAGS:-} -ffile-prefix-map=$PWD=/nurvoice -ffile-prefix-map=$cargo_home=/cargo"
export CXXFLAGS="${CXXFLAGS:-} -ffile-prefix-map=$PWD=/nurvoice -ffile-prefix-map=$cargo_home=/cargo"
args=()
if [ -n "$feat" ]; then
  args=(--features "$(echo "$feat" | sed 's/[^,][^,]*/nurvoice-asr\/&/g')")
fi
cargo build --release --locked \
  -p nurvoiced --bin nurvoiced -p nurvoice-ipc --bin nurvoicectl -p nurvoice-asr --bin nurvoice-asr \
  --no-default-features "${args[@]}"
cargo build --profile release-ui --locked -p nurvoice-ui
