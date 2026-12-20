# NurVoice headless server: nurvoice-server plus the transcription child
# nurvoice-asr-<ASR>, without the desktop crates.
# Build from the repository root:
#   docker build -f deploy/server/Dockerfile -t nurvoice-server .
# nurvoicectl (join, pair, ...) is in every image: docker exec <container> nurvoicectl ...
# Lean image, as the .deb: router, cache and collection, without the worker
# feature (no speech engine, no libopus, no cmake or clang to build it, no
# ffmpeg). The CI builds it on an x86-64 and on an arm64 machine:
#   docker build -f deploy/server/Dockerfile --build-arg LEAN=1 --build-arg ASR=none -t nurvoice-server:lean .
# (ASR=none alone still builds the worker feature, only the engine is left out)
# NVIDIA (whisper.cpp on CUDA; run with the nvidia container runtime and
# worker.gpu = true). Builds on the CUDA devel image, runs on the CUDA
# runtime image; the host driver must support CUDA_VERSION (13.0: driver 580
# or newer). CUDA_ARCHS names the GPU generations compiled in (75 Turing,
# 80/86 Ampere, 89 Ada, 120 Blackwell); one entry builds much faster:
#   docker build -f deploy/server/Dockerfile --build-arg ASR=cuda -t nurvoice-server:cuda .
# ONNX models (Parakeet and others) stay on the processor in that image: the
# ONNX Runtime CUDA provider and cuDNN (about 1 GB) are left out.

ARG ASR=cpu
ARG FFMPEG=1
# 1: cargo build --no-default-features (no worker, no ffmpeg); needs ASR=none
ARG LEAN=0
# haswell: whisper.cpp targets AVX2, FMA, F16C and BMI2 (Haswell, 2013, and
# newer; the fast default). ivybridge: AVX and F16C only (Ivy Bridge, 2012,
# and newer), for older servers; the CPU engine is slower there and on every
# newer machine too. No runtime dispatch: ggml would need its dynamic backend
# build for that. Only the whisper.cpp of the CPU, CUDA and Vulkan variants cares.
ARG CPU_BASELINE=haswell
ARG CUDA_VERSION=13.0.3
ARG RUST_VERSION=1.96

# trixie: the static ONNX Runtime that ort links needs glibc 2.38 or newer
FROM rust:${RUST_VERSION}-trixie AS build-base-cpu
FROM build-base-cpu AS build-base-none
FROM build-base-cpu AS build-base-vulkan

FROM nvidia/cuda:${CUDA_VERSION}-devel-ubuntu24.04 AS build-base-cuda
ARG RUST_VERSION
ARG CUDA_ARCHS="75;80;86;89;120"
# whisper-rs-sys hands CMAKE_* variables to whisper.cpp's cmake
ENV CMAKE_CUDA_ARCHITECTURES=${CUDA_ARCHS} \
    RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:/usr/local/cuda/bin:$PATH
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl build-essential libssl-dev \
 && rm -rf /var/lib/apt/lists/* \
 && curl -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal --default-toolchain "$RUST_VERSION"

FROM build-base-${ASR} AS build
ARG ASR
ARG LEAN
ARG CPU_BASELINE
# --build-arg CARGO_BUILD_JOBS=3 limits the build (unset: all processors)
ARG CARGO_BUILD_JOBS
# the version the programs report (nurvoice-server in /health, nurvoicectl --version),
# for a dev build 0.2.0-dev.5+abc1234; unset: the version of Cargo.toml
ARG NURVOICE_VERSION
# whisper.cpp would otherwise tune its processor code to the build machine
# (AVX-512 on a new desktop) and die with an invalid opcode on an older
# server; OFF targets AVX2/FMA/F16C (Haswell and newer).
ENV GGML_NATIVE=OFF
# whisper.cpp and libopus are built with cmake; bindgen needs libclang.
# The lean build has no C++ and no bindgen: the rust image's compiler is enough.
RUN if [ "$LEAN" != 1 ]; then \
      apt-get update \
      && apt-get install -y --no-install-recommends cmake clang libclang-dev pkg-config \
      && rm -rf /var/lib/apt/lists/*; \
    fi
WORKDIR /src
COPY . .
RUN case "$CPU_BASELINE" in \
      haswell) ;; \
      ivybridge) export GGML_AVX2=OFF GGML_FMA=OFF GGML_BMI2=OFF ;; \
      *) echo "CPU_BASELINE is haswell or ivybridge" >&2; exit 1 ;; \
    esac \
 && if [ "$LEAN" = 1 ]; then \
      [ "$ASR" = none ] || { echo "LEAN=1 needs ASR=none" >&2; exit 1; }; \
      features=--no-default-features; \
    else features=; fi \
 && cargo build --locked --release -p nurvoice-server --bin nurvoice-server $features \
 && mkdir -p /out/bin /out/data \
 && cp target/release/nurvoice-server /out/bin/ \
 && cargo build --locked --release -p nurvoice-ipc --bin nurvoicectl \
 && cp target/release/nurvoicectl /out/bin/ \
 && if [ "$ASR" != none ]; then \
      cargo build --locked --release -p nurvoice-asr --bin nurvoice-asr --no-default-features --features "$ASR" \
      && cp target/release/nurvoice-asr "/out/bin/nurvoice-asr-$ASR" \
      && if [ "$CPU_BASELINE" = ivybridge ]; then \
           libs=$(find target/release/build -path '*whisper-rs-sys*' \( -name 'libggml*.a' -o -name 'libwhisper*.a' \)) \
           && [ -n "$libs" ] \
           && packaging/server/check-baseline.sh $libs; \
         fi; \
    fi

FROM debian:trixie-slim AS runtime-cpu
FROM runtime-cpu AS runtime-none
FROM runtime-cpu AS runtime-vulkan
# cudart, cuBLAS; the driver library comes from the host through the runtime
FROM nvidia/cuda:${CUDA_VERSION}-runtime-ubuntu24.04 AS runtime-cuda

FROM runtime-${ASR}
ARG FFMPEG
ARG LEAN
# Optional fallback for WebM and other containers or codecs not built in.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && if [ "$FFMPEG" = 1 ] && [ "$LEAN" != 1 ]; then apt-get install -y --no-install-recommends ffmpeg; fi \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --home-dir /var/lib/nurvoice-server --shell /usr/sbin/nologin nurvoice \
 && ln -s /usr/lib/nurvoice/nurvoicectl /usr/bin/nurvoicectl
COPY --from=build /out/bin/ /usr/lib/nurvoice/
COPY --from=build --chown=10001:10001 /out/data /var/lib/nurvoice-server
COPY deploy/server/server.example.toml deploy/server/server.lean.example.toml \
     deploy/server/server.gateway.example.toml deploy/server/server.gpu.example.toml \
     deploy/server/server.home.example.toml deploy/server/server.cloud.example.toml /etc/nurvoice-server/
USER 10001:10001
# HTTPS (network) and HTTP (loopback inside the container); iroh uses UDP
EXPOSE 7473
ENTRYPOINT ["/usr/lib/nurvoice/nurvoice-server"]
CMD ["--config", "/etc/nurvoice-server/server.toml"]
