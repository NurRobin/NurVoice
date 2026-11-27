#!/usr/bin/env bash
# Builds nurvoiced and its transcription child nurvoice-asr, installs both side
# by side to ~/.local/bin (nurvoiced starts the child from its own folder),
# with nurvoicectl (the daemon from the command line) and the systemd user
# unit. Enable it once so it starts with the session:
#   systemctl --user enable --now nurvoiced
#
# The child comes in builds per graphics card (scripts/build-asr.sh); nurvoiced
# picks one at runtime:
#   nurvoice-asr-cpu      always; Whisper and the ONNX models on the processor
#   nurvoice-asr-cuda     with the NVIDIA driver: Whisper on the graphics card
#   nurvoice-asr-vulkan   without NVIDIA, when the Vulkan headers and glslc are
#                         there; used only after its self-test in the settings
# The ONNX models (Parakeet, Canary, Cohere) run on the processor; on most
# machines that is faster than CUDA and needs no 900 MB of cuDNN.
# NURVOICE_ONNX_GPU=1 also installs ONNX Runtime's CUDA provider and, if the
# system lacks it, cuDNN 9; the settings switch the ONNX models to the
# graphics card only after a self-test found it faster.
# NURVOICE_VARIANTS="cpu vulkan" overrides the choice, NURVOICE_NVIDIA=0|1 the
# driver check.
set -euo pipefail
cd "$(dirname "$0")/.."
bin=~/.local/bin

nvidia=${NURVOICE_NVIDIA:-0}
if [ -z "${NURVOICE_NVIDIA:-}" ] && { [ -e /proc/driver/nvidia/version ] || command -v nvidia-smi >/dev/null; }; then nvidia=1; fi
vulkan_sdk=0
if command -v glslc >/dev/null && { [ -f /usr/include/vulkan/vulkan.h ] || pkg-config --exists vulkan 2>/dev/null; }; then vulkan_sdk=1; fi
if [ -n "${NURVOICE_VARIANTS:-}" ]; then
  read -r -a variants <<<"$NURVOICE_VARIANTS"
else
  variants=(cpu)
  if [ "$nvidia" = 1 ]; then variants+=(cuda); elif [ $vulkan_sdk = 1 ]; then variants+=(vulkan); fi
fi
echo "transcription builds: ${variants[*]}"

CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4} cargo build --release --locked -p nurvoiced --bin nurvoiced -p nurvoice-ipc --bin nurvoicectl
scripts/build-asr.sh "${variants[@]}"

install -Dm755 target/release/nurvoiced $bin/nurvoiced
install -Dm755 target/release/nurvoicectl $bin/nurvoicectl
# for the setup by hand (sudo); SET UP in the app never starts this file,
# which the user can change, but hands pkexec its built-in copy
install -Dm755 packaging/linux/nurvoice-keyboard-access $bin/nurvoice-keyboard-access
best=cpu
for v in "${variants[@]}"; do
  install -Dm755 "target/release/nurvoice-asr-$v" "$bin/nurvoice-asr-$v"
  [ "$v" = cuda ] && best=cuda
done
# a daemon from before the builds (still running until its restart) starts
# the plain name; it points at the build this machine uses
ln -sfn "nurvoice-asr-$best" $bin/nurvoice-asr

if [ "${NURVOICE_ONNX_GPU:-0}" = 1 ] && [[ " ${variants[*]} " == *" cuda "* ]]; then
  # ONNX Runtime is linked into nurvoice-asr; its CUDA provider comes as two
  # shared libraries that ORT loads from the folder of the executable
  for f in libonnxruntime_providers_shared.so libonnxruntime_providers_cuda.so; do
    install -Dm755 "$(readlink -f "target/release/$f")" $bin/$f
    # the prebuilt provider names its build machine's folders and, with an
    # empty entry, the working directory as places to load libraries from
    if command -v patchelf >/dev/null; then
      patchelf --remove-rpath $bin/$f
    else
      echo "warning: patchelf is missing; $f keeps the library search path of its build machine" >&2
    fi
  done
  # cuDNN 9 for that provider when the system has none
  if ! ldconfig -p | grep -q 'libcudnn.so.9 '; then
    scripts/fetch-cudnn.sh $bin/nurvoice-libs
  fi
fi

install -Dm644 dist/nurvoiced.service ~/.config/systemd/user/nurvoiced.service
systemctl --user daemon-reload

models=${XDG_DATA_HOME:-$HOME/.local/share}/nurvoice/models
mkdir -p "$models"
if [ "$nvidia" = 1 ]; then
  # Whisper turbo q8_0 on the graphics card (the default without a model line;
  # an install that has only the full-size turbo keeps using it)
  # through the catalog downloader: a pinned revision, every file checked
  # against its checksum before it gets its name
  if [ ! -f "$models/ggml-large-v3-turbo-q8_0.bin" ] || [ ! -f "$models/ggml-silero-v5.1.2.bin" ]; then
    CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4} cargo run --release --locked -q -p nurvoice-models --example fetch -- whisper-turbo-q8 silero-vad
  fi
else
  # without NVIDIA: Parakeet v3 on the processor, through the catalog downloader
  CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4} cargo run --release --locked -q -p nurvoice-models --example fetch -- parakeet-v3-int8 silero-vad-onnx
  cfg=${XDG_CONFIG_HOME:-$HOME/.config}/nurvoice/config.toml
  if [ ! -e "$cfg" ]; then
    mkdir -p "$(dirname "$cfg")"
    printf 'model = "%s"\n' "$models/parakeet-v3-int8" >"$cfg"
  fi
fi
echo "installed. start with: systemctl --user enable --now nurvoiced"
if [ ! -w /dev/uinput ]; then
  echo "keyboard access: SET UP in the app, or: sudo $bin/nurvoice-keyboard-access \"\$USER\""
fi
