# iq-sender

Standalone native Rust Solana QUIC TPU sender for IQLabs transactions. It runs independently of the TypeScript `iq-gateway` service, exposes a send-only JSON-RPC 2.0 endpoint (`POST /`, `POST /tpu/rpc`) and batch blaster (`POST /tpu/blast`), strictly validates IQLabs transactions and Ed25519 signatures before dispatch, and sleeps with zero RPC calls when idle.

## Features

- **Strict IQLabs Allowlist & Ed25519 Filter**: Validates every legacy and `txv1` wire transaction before any QUIC dispatch (only the IQLabs Code-In program and optional `ComputeBudget` program are allowed; `v0` ALT transactions are rejected).
- **Sleep-on-Idle (0 RPC Calls While Idle)**: By default (`IQ_TPU_IDLE_SLEEP_SECS=60`), mainnet mode boots asleep with zero RPC calls and clears expired leader topology when returning to sleep. On the first incoming `/tpu/rpc` or `/tpu/blast` request, a single-flight `ensure_warm()` barrier refreshes `getClusterNodes` (if empty or older than 300s), `getSlot`, and `getSlotLeaders`, prewarms QUIC connections, and coalesces concurrent arriving requests into one refresh.
- **Fail-Closed RPC Fallback**: If cold wake fails (RPC error, 4s timeout, zero resolved leader addresses, or zero warm QUIC connections in live send mode), the sender returns `HTTP 503` / JSON-RPC `-32005` (`"TPU sender wake failed; fall back to RPC"`) without returning a signature so `@iqlabs-official/solana-sdk` falls back cleanly to standard RPC.
- **Optional Staked swQoS Client Identity**: Set `TPU_IDENTITY_KEYPAIR_PATH` or pass `--tpu-identity-keypair <path>` to load a standard 64-byte `solana-keygen` JSON keypair for staked QUIC client authentication.
- **Optional Async Handoff**: Set `IQ_GATEWAY_HANDOFF_URL` and `IQ_HANDOFF_TOKEN` to asynchronously forward verified `post_chunk` transactions to `iq-gateway`.

## Build & Run

### Local Rust Build

```bash
cd sender
cargo build --release --locked
./target/release/iq-sender
```

### Docker

```bash
docker build -t iq-sender ./sender
docker run --rm -p 3001:3001 \
  -e IQ_TPU_MODE=mainnet \
  -e IQ_TPU_CONFIRM_MAINNET_SEND=1 \
  -e IQ_TPU_RPC_URL=https://api.mainnet-beta.solana.com \
  -e IQ_TPU_IDLE_SLEEP_SECS=60 \
  iq-sender
```

To mount a staked swQoS identity keypair:

```bash
docker run --rm -p 3001:3001 \
  -v /path/to/swqos-identity.json:/etc/iq/swqos-identity.json:ro \
  -e TPU_IDENTITY_KEYPAIR_PATH=/etc/iq/swqos-identity.json \
  -e IQ_TPU_MODE=mainnet \
  -e IQ_TPU_CONFIRM_MAINNET_SEND=1 \
  -e IQ_TPU_RPC_URL=https://api.mainnet-beta.solana.com \
  iq-sender
```

## HTTP Endpoints

| Method | Path | Description |
| --- | --- | --- |
| `GET` | `/health` | Service health including `awake`, `idle_sleep_secs`, uptime, and nested `tpu` status (`200 OK` even while sleeping) |
| `GET` | `/tpu/health` | Detailed TPU relay health (`awake`, `idle_sleep_secs`, `leaders_warmed`, swQoS pubkey, allowlist, counters) |
| `POST` | `/` | JSON-RPC 2.0 `sendTransaction` (single or batch array) |
| `POST` | `/tpu/rpc` | Alias for `POST /` JSON-RPC 2.0 `sendTransaction` |
| `POST` | `/tpu/blast` | Direct batch blast (`application/json` `{ "txs": ["<base64>", ...] }` or `application/octet-stream` u16-LE length-prefixed frames) |

## Environment Variables

| Variable | Default | Description |
| --- | --- | --- |
| `HOST` | `0.0.0.0` | Bind host (ignored when `BIND_ADDR` is set) |
| `PORT` | `3001` | Bind port (ignored when `BIND_ADDR` is set) |
| `BIND_ADDR` | `0.0.0.0:3001` | Explicit `host:port` bind address |
| `IQ_TPU_MODE` | `mainnet` (dry-run) | `mainnet`, `mainnet-dry-run`, `local-mock`, or `disabled` |
| `TPU_BLAST_ENABLED` | unset | Legacy compatibility switch (`true` enables live mainnet send unless `IQ_TPU_CONFIRM_MAINNET_SEND=0`) |
| `IQ_TPU_CONFIRM_MAINNET_SEND` | `0` | Set to `1` / `true` to transmit real QUIC streams on mainnet (defaults to safe dry-run) |
| `IQ_TPU_RPC_URL` | `SOLANA_RPC_URL` / `SOLANA_RPC_ENDPOINT` / public mainnet | Solana RPC URL used for `getClusterNodes`, `getSlot`, and `getSlotLeaders` |
| `SOLANA_RPC_URL` | unset | Fallback RPC URL if `IQ_TPU_RPC_URL` is unset |
| `IQ_TPU_IDLE_SLEEP_SECS` | `60` | Seconds of inactivity before clearing topology and sleeping with 0 RPC calls; set to `0` for always-warm 24/7 polling |
| `IQ_TPU_MAX_INFLIGHT` | `16` | HTTP requests handled at once; further requests are refused so the caller falls back to RPC |
| `IQ_TPU_LOOKAHEAD_SLOTS` | `16` | Leader schedule lookahead window in slots (minimum `4`) |
| `IQ_TPU_PREFER_FORWARDS` | `0` | Prefer `tpuForwardsQuic` addresses over `tpuQuic` when available |
| `TPU_IDENTITY_KEYPAIR_PATH` | unset | Path to a 64-byte `solana-keygen` JSON keypair for staked swQoS QUIC client auth (CLI flag: `--tpu-identity-keypair`) |
| `IQ_GATEWAY_HANDOFF_URL` | unset | Optional `iq-gateway` `POST /tpu/handoff` URL for verified `post_chunk` forwarding |
| `IQ_HANDOFF_TOKEN` | unset | Optional bearer token for `IQ_GATEWAY_HANDOFF_URL` |
| `RUST_LOG` | `info` | `tracing_subscriber` log filter |

## Verification

```bash
cd sender
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
```
