FROM rust:1.97-slim AS builder
WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY gen ./gen
COPY crates ./crates

RUN cargo build --release -p iq-gateway

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=builder /app/target/release/iq-gateway /usr/local/bin/iq-gateway

ENV HOST=0.0.0.0
ENV PORT=3000
ENV CACHE_DIR=/data/cache
EXPOSE 3000
CMD ["iq-gateway"]
