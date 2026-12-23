# IQ Gateway v2 (Native Rust + Vibestack v0.3.5)

Formally verified, Dafny-proved (**221/221 obligations**), single-binary native Rust implementation of **IQ Gateway v2** (`#![forbid(unsafe_code)]`, Rust edition 2024, zero `unwrap`/`expect`/`panic` in production code).

One single binary gives you:
- **Multi-chain HTTP cache** (`solana` + `sepolia`, `monad`, `monadTestnet`, `robinhood`, `bsc`)
- **PR `#40` Verified Chunked `/site` streaming** (`HTTP 206`/`416` + `HEAD` + `$CACHE_DIR/site-verified-objects` LRU + sanitized `_site.json` policy)
- **Stream-to-Disk Media & SolTube engine** (`base64`/`z85`/`base128`, flat RAM, passive HLS `.m3u8`/`.ts`, composite `(sha256, network)` `/dedup/:sha256`, SolTube poster `/img` unwrap)
- **Factored QUIC TPU Sender (`crates/iq-sender`) + Verified Staged Ingest**:
  1. **Option 1 - Embedded (`TPU_BLAST_ENABLED=true`)**: in-process `POST /tpu/blast` + `POST /tpu/rpc` JSON-RPC 2.0 send-only batch + zero-network disk chunk staging (`0` `getTransaction` chunk reads on large uploads). Disabled by default (`TPU_BLAST_ENABLED=false`, zero UDP/QUIC sockets and zero leader polling).
  2. **Option 2 - Standalone (`cargo build --release -p iq-sender --bin iq-sender`)**: lightweight send-only TPU half-RPC (`POST /`, `POST /tpu/rpc`, `POST /tpu/blast`, `GET /tpu/health`, `GET /health`) that asynchronously hands off verified `(signature, rawTx)` batches to a plain `iq-gateway`'s `POST /tpu/handoff` (fail-closed unless `IQ_HANDOFF_TOKEN` is configured; local Ed25519/IQ validation with 0 RPC calls + 1 batched `getSignatureStatuses` check before staging).
  3. **Optional Staked swQoS Identity**: set `TPU_IDENTITY_KEYPAIR_PATH` or pass `--tpu-identity-keypair <path>` (supported on both `iq-gateway` and standalone `iq-sender`) to load a standard 64-byte `solana-keygen` JSON keypair for staked QUIC client auth (public key exposed on `GET /tpu/health`, private key never logged).
- **Blockzilla Zero-RPC Engine**:
  1. **Direct R2 Cold-Start Backfill** (`--features blockzilla-r2`, `POST /admin/backfill/blockzilla`) - streams Solana Foundation's free public Compact V2 R2 archive filtered by the IQ Program ID (`9KLLchQVJpGkw4jPuUmnvqESdR7mtNCYr3qS4iQLabs`) with **0 RPC calls**
  2. **Circuit-Broken `getBlock` Cold-Miss Fallback** (`BLOCKZILLA_GETBLOCK_URL`) + `sig_slots` + `ref_index` + **`POST /v1/query`**
- **Hedged Multi-RPC Failover** (`SOLANA_BACKUP_RPC_URL` + `RPC_HEDGE_DELAY_MS` + `HELIUS_API_KEY(S)`)
- **Built-in Terminal Frontend, Self-Host Setup Wizard & Agent Skill**:
  - `GET /` - live terminal dashboard
  - `GET /setup` - interactive generator for **VPS/Ubuntu+Caddy, Akash SDL, Docker Compose, Fly.io/Railway, and Local Dev**
  - `GET /setup/SKILL.md` - copy-pasteable agent skill (see [SETUP_SKILL.md](crates/iq-gateway/assets/SETUP_SKILL.md))
  - `GET /docs` & `GET /openapi.json` - self-hosted OpenAPI 3.1 explorer

---

## Quick Start

### Run Locally (With Native Blockzilla 0-RPC R2 Backfill)
```bash
cp .env.example .env
# Requires Rust >= 1.98 for --features blockzilla-r2 (or omit flag for Rust 1.97)
cargo +1.100.0 run --release --features blockzilla-r2
```
Open `http://127.0.0.1:3000/` (dashboard) or `http://127.0.0.1:3000/setup` (interactive deployment wizard).

### Build & Verify (Dafny + Clippy + Tests)
```bash
pnpm install
pnpm check --frozen                                        # 221/221 Dafny obligations
cargo clippy --workspace --all-targets -- -D warnings      # 0 warnings, #![forbid(unsafe_code)]
cargo test --workspace --release                           # full unit + integration suite
cargo build --release --workspace --bin iq-gateway --bin iq-sender # gateway + standalone TPU sender binaries
cargo +1.100.0 build --release --features blockzilla-r2    # flagship binary with R2 reader
```

### Option 1 (Embedded TPU) vs Option 2 (Standalone `iq-sender` + `POST /tpu/handoff`)
```bash
# Option 1: Single binary with embedded QUIC TPU + optional staked swQoS keypair
TPU_BLAST_ENABLED=true \
TPU_IDENTITY_KEYPAIR_PATH=/etc/iq/swqos-identity.json \
IQ_STAGED_CHUNK_DIR=./cache/staged \
cargo run --release --bin iq-gateway

# Option 2: Plain read/cache iq-gateway (TPU_BLAST_ENABLED=false) + standalone iq-sender
IQ_HANDOFF_TOKEN=<shared-secret> cargo run --release --bin iq-gateway
BIND_ADDR=0.0.0.0:3001 \
TPU_BLAST_ENABLED=true \
SOLANA_RPC_URL=https://api.mainnet-beta.solana.com \
TPU_IDENTITY_KEYPAIR_PATH=/etc/iq/swqos-identity.json \
IQ_GATEWAY_HANDOFF_URL=http://127.0.0.1:3000/tpu/handoff \
IQ_HANDOFF_TOKEN=<shared-secret> \
cargo run --release -p iq-sender --bin iq-sender
```

### Deploy Anywhere (VPS / Akash / Docker / Fly.io)
Read [crates/iq-gateway/assets/SETUP_SKILL.md](crates/iq-gateway/assets/SETUP_SKILL.md) (also served live at `GET /setup/SKILL.md`), or point your AI coding agent at it:
> *"Read `https://<your-gateway>/setup/SKILL.md` and walk me step-by-step through deploying and verifying my own IQ Gateway v2."*

#### Classic Docker Manifest v2 Push (Required for Akash Providers)
```bash
docker buildx build \
  --platform linux/amd64 \
  --provenance=false \
  --sbom=false \
  --output="type=registry,oci-mediatypes=false" \
  -t ghcr.io/<ORG>/iq-gateway-rust:v2 \
  .
```

---

## Architecture & Formal Proofs

- `spec/` - 4 Quint + Dafny specs (`txv1Read`, `cacheLifecycle`, `siteRouting`, `notifyAndIndex`; **221/221 proved**, `unproved: {}`)
- `gen/` - generated `#![no_std]` Rust core (`iq_gateway_rust_gen`)
- `crates/iq-sender/` - standalone QUIC TPU sender library & `iq-sender` binary (`tx_filter`, `tpu`, `StageSink`, `RemoteHandoffSink`, `QuicIdentity` swQoS keypair loader)
- `crates/iq-gateway/` - Axum + Tokio + SQLite WAL/FTS5 + `iq-sender` + `POST /tpu/handoff` + Blockzilla Compact V2 R2 server driving all 4 verified machines via `src/verified.rs` and constant-time SHA-256 auth via `src/auth.rs`
- `docs/v2-architecture-plan.md` - full Track 1 / Track 2 / Track 3 comparison and architecture diagrams
