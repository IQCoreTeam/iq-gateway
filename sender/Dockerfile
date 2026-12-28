FROM rust:1-slim-bookworm AS builder
WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN cargo build --release --locked --bin iq-sender

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home --shell /usr/sbin/nologin iqsender

COPY --from=builder /app/target/release/iq-sender /usr/local/bin/iq-sender

USER iqsender
WORKDIR /home/iqsender

ENV HOST=0.0.0.0
ENV PORT=3001
ENV RUST_LOG=info

EXPOSE 3001
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS http://127.0.0.1:3001/health >/dev/null || exit 1

CMD ["iq-sender"]
