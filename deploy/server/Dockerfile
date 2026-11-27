# NurVoice headless server: nurvoice-server plus the transcription child
# nurvoice-asr-cpu, without the desktop crates.
# Build from the repository root:
#   docker build -f deploy/server/Dockerfile -t nurvoice-server .
# Router or cache only (no speech engine, no ffmpeg, a much smaller image):
#   docker build -f deploy/server/Dockerfile --build-arg ASR=none --build-arg FFMPEG=0 -t nurvoice-router .

ARG ASR=cpu
ARG FFMPEG=1

FROM rust:1.96-bookworm AS build
ARG ASR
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

FROM debian:bookworm-slim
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
