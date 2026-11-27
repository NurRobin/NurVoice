# NurVoice Connect: one static binary (musl) in an empty image.
# Build from the repository root:
#   docker build -f deploy/connect/Dockerfile -t nurvoice-connect .
# or with deploy/connect/docker-compose.yml.

FROM rust:1.96-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY . .
# Parallel compile jobs; leave empty for one per core. A shared host sets it
# lower so the build does not starve the services running next to it.
ARG BUILD_JOBS=
RUN cargo build --locked --release -p nurvoice-connect ${BUILD_JOBS:+-j "$BUILD_JOBS"} \
 && mkdir -p /out/data /out/etc \
 && cp target/release/nurvoice-connect /out/nurvoice-connect \
 && cp deploy/connect/connect.example.toml /out/etc/connect.toml

FROM scratch
COPY --from=build /out/nurvoice-connect /nurvoice-connect
# defaults that work without a mounted config: push in disabled mode
COPY --from=build /out/etc/connect.toml /etc/nurvoice-connect/connect.toml
# owned by the service user, so a fresh named volume inherits it
COPY --from=build --chown=10001:10001 /out/data /var/lib/nurvoice-connect
USER 10001:10001
# 8080: push and bridge API (behind the reverse proxy); 3340: relay over HTTP
EXPOSE 8080 3340
ENTRYPOINT ["/nurvoice-connect"]
CMD ["--config", "/etc/nurvoice-connect/connect.toml"]
