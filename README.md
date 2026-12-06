# IQ Gateway v2 (Native Rust + Vibestack v0.3.5)

Formally verified, Dafny-proved native Rust implementation of IQ Gateway v2 built on the Vibestack `v0.3.5` Rust target (`#![forbid(unsafe_code)]`, edition 2024, zero `unwrap`/`expect`/`panic` in production code).

## Architecture

- `spec/` contains four formally verified Quint + Dafny specifications covering on-chain `txv1` reads, multi-tier caching and WAL-safe snapshots, decentralized `.sol.site` routing and content security, and fail-closed Solana/EVM `/notify` ingestion (221/221 Dafny obligations proved, `unproved: {}`).
- `gen/` is the generated `#![no_std]` Rust core crate (`iq_gateway_rust_gen`) with typed state machines, role-checked capabilities, Quint replay verification, and `proptest` suites.
- `crates/iq-gateway/` is the single-binary Axum + Tokio + SQLite WAL/FTS5 server crate that directly imports and drives all four generated Dafny-proved Rust state machines via `src/verified.rs` and enforces sole sender authentication in `src/auth.rs`.

## Quick Commands

```sh
pnpm install
pnpm gen
pnpm check --frozen
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release
pnpm studio
```

## Key Capabilities

- **Multi-Chain Routing:** Supports `solana` plus four EVM networks (`sepolia`, `monad`, `monadTestnet`, `robinhood`) with strict `?network=` validation (HTTP `400` on unknown or prototype keys).
- **SQLite WAL + FTS5 + Single-Flight:** Bounded O(1) disk LRU pruning, explicit per-type TTLs (`rows`, `index`, `sns`, `ens`, `user`), 3-state negative-cache lattice (never persists `TransientError`), `rowid`-keyed FTS5 `/search` with length/token caps, and `InflightFetches` single-flight coalescing.
- **Moderation & WAL-Safe Snapshots:** Constant-time SHA-256 `ADMIN_TOKEN` bearer auth (`subtle::ConstantTimeEq`), `/admin/block-data` CRUD, HTTP `451`, race-free `write_unless_denied`, pure Rust single-flight `VACUUM INTO` + `tar`/`flate2` `GET /cache/snapshot` (zero `sh -c`, zero raw WAL copy), and `GET /cache/manifest.json` SHA-256 blob manifest.
- **Hardened Routes:** RFC 9530 `Content-Digest` + `ETag`/`304` + `X-IQ-*` headers on `/data/:id`; JSON envelope unwrapping and mandatory `Content-Security-Policy: default-src 'none'; sandbox` + `nosniff` for SVGs on `/img/:id` and `/site/:sig/*`; strict `X-Forwarded-Proto` allowlist (`http`/`https`) and HTML escaping on `/view/:id`; Manifest v1 + v2 (`fallback.id`, per-file SHA-256 -> `422`), RFC 7233 `Range` `206`/`416` with `Repr-Digest`, opt-in `SITE_SANDBOX_DOMAIN` 302 base32 redirects with pre-redirect `451` and `/.well-known/*` bypass; 64 KiB capped fail-closed `/notify` verification on Solana and EVM; `tokenAddress` + `u128` BigInt-safe `/gate` checks; bounded SSE `/subscribe` hub (`503` when full); Prometheus `/metrics` + `Server-Timing` middleware.
