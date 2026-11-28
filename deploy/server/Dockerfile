# NurVoice headless server: nurvoice-server plus the transcription child
# nurvoice-asr-<ASR>, without the desktop crates.
# Build from the repository root:
#   docker build -f deploy/server/Dockerfile -t nurvoice-server .
# Router or cache only (no speech engine, no ffmpeg, a much smaller image):
#   docker build -f deploy/server/Dockerfile --build-arg ASR=none --build-arg FFMPEG=0 -t nurvoice-router .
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
# whisper.cpp would otherwise tune its processor code to the build machine
# (AVX-512 on a new desktop) and die with an invalid opcode on an older
# server; OFF targets AVX2/FMA/F16C (Haswell and newer).
ENV GGML_NATIVE=OFF
# whisper.cpp and libopus are built with cmake; bindgen needs libclang
RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake clang libclang-dev pkg-config \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
RUN cargo build --locked --release -p nurvoice-server --bin nurvoice-server \
 && mkdir -p /out/bin /out/data \
 && cp target/release/nurvoice-server /out/bin/ \
 && if [ "$ASR" != none ]; then \
      cargo build --locked --release -p nurvoice-asr --bin nurvoice-asr --no-default-features --features "$ASR" \
      && cp target/release/nurvoice-asr "/out/bin/nurvoice-asr-$ASR"; \
    fi

FROM debian:trixie-slim AS runtime-cpu
FROM runtime-cpu AS runtime-none
FROM runtime-cpu AS runtime-vulkan
# cudart, cuBLAS; the driver library comes from the host through the runtime
FROM nvidia/cuda:${CUDA_VERSION}-runtime-ubuntu24.04 AS runtime-cuda

FROM runtime-${ASR}
ARG FFMPEG
# ffmpeg reads what WAV and Ogg/Opus do not cover (m4a from iOS, mp3, video)
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && if [ "$FFMPEG" = 1 ]; then apt-get install -y --no-install-recommends ffmpeg; fi \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --home-dir /var/lib/nurvoice-server --shell /usr/sbin/nologin nurvoice
COPY --from=build /out/bin/ /usr/lib/nurvoice/
COPY --from=build --chown=10001:10001 /out/data /var/lib/nurvoice-server
COPY deploy/server/server.example.toml /etc/nurvoice-server/server.example.toml
USER 10001:10001
# HTTPS (network) and HTTP (loopback inside the container); iroh uses UDP
EXPOSE 7473
ENTRYPOINT ["/usr/lib/nurvoice/nurvoice-server"]
CMD ["--config", "/etc/nurvoice-server/server.toml"]
