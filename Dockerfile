# Native Rust IQ Gateway v2 (Vibestack + Embedded QUIC TPU + Blockzilla 0-RPC R2 Backfill)
#
# CRITICAL FOR AKASH DEPLOYMENTS (classic Docker Manifest v2 required):
#   docker buildx build --platform linux/amd64 \
#     --provenance=false --sbom=false \
#     --output="type=registry,oci-mediatypes=false" \
#     -t ghcr.io/<ORG>/iq-gateway-rust:v2 .

FROM rust:1.100-slim-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends git pkg-config ca-certificates && rm -rf /var/lib/apt/lists/*
WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY gen ./gen
COPY crates ./crates

ARG TARGETARCH
ARG CARGO_FEATURES=blockzilla-r2
RUN case "${TARGETARCH}" in \
      amd64) export RUSTFLAGS="-C target-feature=+aes,+sse2" ;; \
      arm64) export RUSTFLAGS="-C target-feature=+aes,+neon" ;; \
    esac && \
    cargo build --release -p iq-gateway --features "${CARGO_FEATURES}"

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=builder /app/target/release/iq-gateway /usr/local/bin/iq-gateway

ENV HOST=0.0.0.0
ENV PORT=3000
ENV CACHE_DIR=/app/cache
ENV MAX_CACHE_SIZE=10GB
ENV SITE_CHUNK_CACHE_BYTES=268435456
EXPOSE 3000
HEALTHCHECK --interval=30s --timeout=5s --retries=3 CMD curl -fsS http://127.0.0.1:3000/health >/dev/null || exit 1
CMD ["iq-gateway"]
