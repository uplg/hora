# syntax=docker/dockerfile:1

# --- Build stage: fully static musl binary via BlackDex's musl toolchain ---
# Per-arch builder images run natively on the build host and cross-compile.
# Pinned by digest, like the Actions in CI: these images compile and carry the
# published binary, and a tag can be moved. `just deps` says when one is behind.
FROM --platform=$BUILDPLATFORM ghcr.io/blackdex/rust-musl:x86_64-musl-stable@sha256:d9adb48ff8da0a57b2f3630008b061482ed797e6dfac17b7fe2cb78709a04430 AS build-amd64
ENV CARGO_BUILD_TARGET=x86_64-unknown-linux-musl

FROM --platform=$BUILDPLATFORM ghcr.io/blackdex/rust-musl:aarch64-musl-stable@sha256:d9b0223f471988eed2cdf422e91f65b57e4b71ed05f2913ba4a8203bb0fc978e AS build-arm64
ENV CARGO_BUILD_TARGET=aarch64-unknown-linux-musl

FROM build-${TARGETARCH} AS builder
ARG TARGETARCH
USER root
WORKDIR /build
COPY . .
# Migrations and templates are embedded at compile time; the binary is static.
# --locked honours the committed Cargo.lock for reproducible builds. The cache
# mounts keep the crate registry and incremental artifacts across local builds
# (per architecture for target/); the binary is copied out because a cache
# mount is not part of the image layer.
RUN --mount=type=cache,id=hora-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=hora-target-${TARGETARCH},target=/build/target,sharing=locked \
    cargo build --release --locked -p hora \
    && cp "target/${CARGO_BUILD_TARGET}/release/hora" /hora

# --- Runtime stage: Alpine + CA certs (a few MB) --------------------------
FROM alpine:3.25@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e AS runtime

# A non-root user owns /data (a fresh named volume inherits this ownership).
RUN apk add --no-cache ca-certificates \
    && addgroup -S hora \
    && adduser -S -G hora -u 10001 hora \
    && mkdir -p /data \
    && chown hora:hora /data

COPY --from=builder /hora /usr/local/bin/hora

# Config is mounted at /etc/hora; the SQLite database lives on the /data volume.
ENV HORA_CONFIG=/etc/hora/config.toml \
    HORA_DATABASE_PATH=/data/hora.db \
    HORA_BIND=0.0.0.0:8787

VOLUME ["/data"]
EXPOSE 8787
USER 10001:10001
# /healthz answers 503 when the node is degraded (stalled scheduler, broken
# database), which makes wget exit non-zero and the container unhealthy.
# On the port of HORA_BIND, whatever it was set to.
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s \
    CMD bind="${HORA_BIND:-:8787}"; wget -qO /dev/null "http://127.0.0.1:${bind##*:}/healthz" || exit 1
ENTRYPOINT ["/usr/local/bin/hora"]
