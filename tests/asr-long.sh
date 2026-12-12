#!/usr/bin/env bash
# Optional model test: runs only asr-bench and the built ASR child, never the service.
set -euo pipefail

voice_dir=${NURVOICE_VOICE_DIR:-}
if [[ -n "$voice_dir" ]]; then
  voice_dir=$(realpath "$voice_dir")
fi
cd "$(dirname "$0")/.."
bench=${NURVOICE_ASR_BENCH_BIN:-target/release/asr-bench}
models=${1:-parakeet-v3-int8}
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
export NURVOICE_DATA_DIR="$scratch/data"
export NURVOICE_CONFIG="$scratch/config.toml"

printf 'language = "en"\n' > "$NURVOICE_CONFIG"
"$bench" tests/voice --models "$models" --cpu --check-long --summary-only
if [[ -n "$voice_dir" ]]; then
  printf 'language = "de"\n' > "$NURVOICE_CONFIG"
  "$bench" "$voice_dir" --models "$models" --cpu --check-long --summary-only
fi
