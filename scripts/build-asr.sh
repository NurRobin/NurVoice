#!/usr/bin/env bash
# Builds the transcription child nurvoice-asr once per variant and puts each
# next to nurvoiced as target/release/nurvoice-asr-<variant>; nurvoiced picks
# one at runtime (NVIDIA driver: cuda, Vulkan switched on: vulkan, else cpu).
#   scripts/build-asr.sh [cpu] [cuda] [vulkan]   (default: cpu)
# cuda needs the CUDA toolkit (CUDA_PATH, default /opt/cuda), vulkan the
# Vulkan headers and glslc. The builds share target/ (Cargo keeps the
# dependencies per feature set apart), only the final binary is copied away.
set -euo pipefail
cd "$(dirname "$0")/.."
[ $# -gt 0 ] || set -- cpu
jobs=${CARGO_BUILD_JOBS:-4}
for v in "$@"; do
  case $v in
    cpu | vulkan)
      CARGO_BUILD_JOBS=$jobs cargo build --release --locked -p nurvoice-asr --bin nurvoice-asr --no-default-features --features "$v" ;;
    cuda)
      cuda=${CUDA_PATH:-/opt/cuda}
      PATH=$cuda/bin:$PATH CUDA_PATH=$cuda CMAKE_CUDA_ARCHITECTURES=${CMAKE_CUDA_ARCHITECTURES:-86} CARGO_BUILD_JOBS=$jobs \
        cargo build --release --locked -p nurvoice-asr --bin nurvoice-asr --no-default-features --features cuda ;;
    *) echo "unknown variant $v (cpu, cuda, vulkan)" >&2; exit 2 ;;
  esac
  install -m755 target/release/nurvoice-asr "target/release/nurvoice-asr-$v"
  echo "built target/release/nurvoice-asr-$v"
done
