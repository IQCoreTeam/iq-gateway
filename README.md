# IQ Gateway v2 (Native Rust + Vibestack v0.3.5)

Formally verified, Dafny-proved (**221/221 obligations**), single-binary native Rust implementation of **IQ Gateway v2** (`#![forbid(unsafe_code)]`, Rust edition 2024, zero `unwrap`/`expect`/`panic` in production code).

One single binary gives you:
- **Multi-chain HTTP cache** (`solana` + `sepolia`, `monad`, `monadTestnet`, `robinhood`, `bsc`)
- **PR `#40` Verified Chunked `/site` streaming** (`HTTP 206`/`416` + `HEAD` + `$CACHE_DIR/site-verified-objects` LRU + sanitized `_site.json` policy)
- **Stream-to-Disk Media & SolTube engine** (`base64`/`z85`/`base128`, flat RAM, passive HLS `.m3u8`/`.ts`, composite `(sha256, network)` `/dedup/:sha256`, SolTube poster `/img` unwrap)
- **Embedded In-Process QUIC TPU Relay + Verified Staged Ingest** (`POST /tpu/blast`, `POST /tpu/rpc` JSON-RPC 2.0 send-only batch, + `0` `getTransaction` chunk reads on large uploads - zero sidecar required)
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
cargo +1.100.0 build --release --features blockzilla-r2    # flagship binary with R2 reader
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
- `crates/iq-gateway/` - Axum + Tokio + SQLite WAL/FTS5 + `quinn-udp` + Blockzilla Compact V2 R2 server driving all 4 verified machines via `src/verified.rs` and constant-time SHA-256 admin auth via `src/auth.rs`
- `docs/v2-architecture-plan.md` - full Track 1 / Track 2 / Track 3 comparison and architecture diagrams
