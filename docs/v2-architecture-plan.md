# IQ Gateway v2 Architecture Plan (`vibestack-rust`, Native Rust + Dafny)

> **Scope:** Single-binary native Rust IQ Gateway v2 (`7.75 MiB`, `8,122,560 B`, `#![forbid(unsafe_code)]`, zero `.unwrap()`/`.expect()`/`.panic`) backed by `221/221` Dafny-proved Vibestack specifications (`spec/` + `gen/`), embedding Solana QUIC TPU fanout (`quinn` + `quinn-udp`) and the unified `TxAllowlistFilter` (`ed25519-dalek` + `rayon`) directly in-process with zero external sidecar.
>
> **Background:** Extends [IQCoreTeam/iq6900#3](https://github.com/IQCoreTeam/iq6900/issues/3) (Model B browser burner write-path bottleneck), [IQCoreTeam/iq-gateway#39](https://github.com/IQCoreTeam/iq-gateway/issues/39) (zero-trust `/notify` and verified read-back fast path), and `HOW-IT-WORKS.md` (multi-gateway protocol).
>
> **Status:** Built, formally verified (`221/221` Dafny obligations), clippy-clean (`0` warnings), release-tested (`37/37`), and staged locally on `vibestack-rust`. Zero pushes and zero deploys until reviewed.

---

## 1. Deployment Tracks Side by Side

There are three ways to ship the IQ Gateway v2 upgrades. No decision is forced here on purpose; all three tracks are built, verified, and staged locally for direct side-by-side comparison.

### Track 1: Incremental PR Stack on `IQCoreTeam/iq-gateway` `main`

```mermaid
flowchart LR
    M["origin/main (5db40a0)\nSolTube poster /img"] --> P1["PR #48 (open)\nfeat/notify-media-prewarm\nAsync /notify disk prewarm"]
    P1 --> P2["feat/verified-staged-ingest\n/tpu/blast proxy + gSFA verify"]
    P2 --> P3["feat/stream-to-disk-and-dedup\n64 KiB stream + RFC 9530 + HLS + Dedup"]
```

### Track 2: Unified `vibestack-next` (Bun/TS + Dafny)

```mermaid
flowchart LR
    B["Browser / Client"] --> VN["vibestack-next (Bun/TS)\n221/221 Dafny specs\n238/238 Bun tests"]
    VN -->|"Localhost HTTP proxy\nIQ_TPU_RELAY_URL"| SJ["sol-quic-jet sidecar\nRust QUIC TPU + TxAllowlistFilter"]
    VN -->|"Zero-copy Bun.file().slice()\n+ 451 writeUnlessDenied"| DSK["Disk Cache + SQLite Dedup"]
```

### Track 3: All-in-One `vibestack-rust` (This Repo: Single Binary + Embedded QUIC)

```mermaid
flowchart LR
    B["Browser / Client"] --> VR["vibestack-rust (7.75 MiB Binary)\n#![forbid(unsafe_code)]\n221/221 Dafny specs + 37/37 Rust tests\nIn-process quinn-udp TPU + TxAllowlistFilter"]
    VR -->|"Direct UDP/QUIC\n0 sidecar hop"| TPU["Solana Validator TPU"]
    VR -->|"tokio::fs::File seek/read\n+ 451 write_unless_denied"| DSK["Disk Cache + SQLite Dedup"]
```

### Side-by-Side Comparison

| Property | Track 1: Incremental `main` PRs | Track 2: `vibestack-next` | Track 3: `vibestack-rust` (This Branch) |
|---|---|---|---|
| Runtime & artifact | Bun/TS (`867` modules, `4.0 MB`) | Bun/TS (`852` modules, `3.30 MB`) | **Single native Rust binary (`7.75 MiB`, `8,122,560 B`)** |
| Safety profile | TypeScript strict check | TypeScript + `221/221` Dafny | `#![forbid(unsafe_code)]`, clippy denies `unwrap`/`expect`/`panic`, **`221/221` Dafny** |
| TPU QUIC sender | External `sol-quic-jet` sidecar | External `sol-quic-jet` sidecar | **Embedded in-process (`quinn-udp`, `0` sidecar hop)** |
| `base128` / `z85` streaming codecs | Separate PR `#47` | Built in | Built in (`crates/iq-gateway/src/media.rs`) |
| HTTP 451 moderation + dedup purge | Not on `main` yet | Built in | Built in (`write_unless_denied` + SQLite delete) |
| Origin sandbox + Manifest v2 + Prometheus | Not on `main` yet | Built in | Built in (`site.rs` + `metrics.rs`) |
| Verified Staged Ingest (`gSFA` fast-path) | Yes (`10` gSFA / `0` chunk reads) | Yes (`10` gSFA / `0` chunk reads) | Yes (reuses `TxAllowlistFilter::validate_tx` on `spawn_blocking`) |
| Stream-to-Disk + RFC 9530 + HLS + Dedup | Yes (`Bun.file().slice()`) | Yes (`Bun.file().slice()`) | Yes (`tokio::fs::File` `seek` + `64 KiB` `ReaderStream`) |
| Automated test suite | `196/196` Bun (`1,472` expects) | `238/238` Bun (`1,803` expects) | `37/37` Rust release tests (`0` clippy warnings) |
| Review / ops trade-off | Smallest PR diffs; 2 processes for QUIC | Unified TS + Dafny; 2 processes for QUIC | Single binary, lowest RAM & latency; full Rust review surface |

---

## 2. End-to-End Architecture & Flows

### 2.1 Write Path: Model B Browser Burner -> In-Process QUIC TPU (`0` Sidecar Hop)

```mermaid
sequenceDiagram
    participant W as User Wallet
    participant B as Browser Model B Burner
    participant GW as vibestack-rust ("/tpu/blast")
    participant F as In-Process TxAllowlistFilter
    participant Q as Embedded quinn-udp TPU
    participant V as Solana Validator Leaders
    participant S as ChunkStageStore

    W->>B: 1. One funding transfer (user keeps custody)
    B->>B: 2. Sign all txv1 4 KB post_chunk txs locally (Ed25519)
    B->>GW: 3. POST /tpu/blast (<= 4 MiB, octet-stream or json)
    GW->>F: 4. Parallel rayon parse + Ed25519 verify + IQLabs allowlist
    alt Any tx fails allowlist, v0 ALT, or Ed25519 signature
        F-->>B: HTTP 403 Forbidden (0 packets sent, 0 bytes staged)
    else All txs valid IQLabs instructions
        F->>S: 5. Bounded async stage to <stageDir>/<sessionPda>/<index>.tx
        F->>Q: 6. Deduplicate via RecentSigDedup + select leader slots
        Q->>V: 7. Blast parallel X25519 TLS 1.3 QUIC streams (0 RPC sends)
        Q-->>B: HTTP 200 OK (accepted count, mode, leader slots, elapsed ms)
    end
```

### 2.2 Read-Back Path: Verified `/notify` -> Staged Ingest -> `tokio::fs::File` Streaming

```mermaid
sequenceDiagram
    participant C as Client / SolTube
    participant GW as vibestack-rust ("/notify" & "/media/:id")
    participant M as Dafny Rust Core ("iq_gateway_rust_gen")
    participant RPC as Solana RPC Pool
    participant S as Local Stage Dir
    participant D as Disk Cache + rusqlite Dedup

    C->>GW: 1. POST /table/:pda/notify (txSignature only, body.row ignored)
    GW->>M: 2. Drive notify_and_index_machine (64 KiB cap, chain-only proof)
    GW->>RPC: 3. getTransaction(row_sig) + getTransaction(srcSig)
    GW->>S: 4. spawn_blocking: lstat + TxAllowlistFilter::validate_tx on 0.tx..(N-1).tx
    GW->>RPC: 5. Page getSignaturesForAddress(sessionPda, limit: 1000)
    alt All N chunks valid AND confirmed (err == null)
        GW->>M: 6. Drive cache_lifecycle_machine (HTTP 451 write_unless_denied)
        GW->>D: 7. Stream-decode (base64/z85/base128) in 48 KiB BufWriter flushes -> .bin + .meta.json + content_dedup
        GW->>S: 8. Cleanup <stageDir>/<sessionPda>
        GW-->>C: 9. Stream via tokio::fs::File seek + 64 KiB ReaderStream (HTTP 200/206 + RFC 9530)
    else Missing, tampered, unlanded, or disabled
        GW->>RPC: Fallback to canonical chain read (0 cache poisoning)
    end
```

### 2.3 Read-Back RPC Reduction Ladder (`24.53 MiB` / `9,527` Chunks)

```mermaid
flowchart LR
    L0["Baseline\ngetTransaction per chunk\n9,527 RPC calls\n2 to 3 min -> HTTP 524"] -->|"Batch status"| L1["getSignatureStatuses\n200 sigs/batch\n48 RPC calls"]
    L1 -->|"Session PDA scan\n(Shipped in vibestack-rust)"| L2["getSignaturesForAddress\n1,000 sigs/page\n10 RPC calls"]
    L2 -->|"Optional Anchor v2\n32B rolling hash (iq-gateway#39)"| L3["On-Chain Commitment\n1 getTransaction(srcSig)\n1 RPC call for 10 MB to 10 GB+"]
    L3 -->|"Validator stream"| L4["Geyser / LaserStream\n0 RPC calls"]
```

---

## 3. Formal Verification Coverage (`221/221` Dafny Obligations)

The exact same four Vibestack specifications (`spec/`) compile directly into the Rust crate `iq_gateway_rust_gen` (`gen/`) and are exercised live at runtime by `VerifiedControllers` (`crates/iq-gateway/src/verified.rs`) with `crates/iq-gateway/src/auth.rs` as the sole sender-authentication module:

| Spec Module | Generated Rust Machine | Obligations Proved | Runtime Enforcement |
|---|---|---|---|
| `spec/cacheLifecycle.md` | `cache_lifecycle_machine` | `100 / 100` | Single-flight coalescing, bounded LRU eviction, admin-only HTTP 451 `write_unless_denied` guard, WAL-safe snapshot locks & cleanup |
| `spec/txv1Read.md` | `txv1_read_machine` | `41 / 41` | Linked-list `txv1` chunk walk, `v0` ALT checks, BigInt SPL gate safety (`> 2^53 - 1`), EVM ABI slot indexing, fail-closed `meta.err`, never caching transient RPC errors |
| `spec/notifyAndIndex.md` | `notify_and_index_machine` | `34 / 34` | `64 KiB` `/notify` body cap (`413`), chain-only row proof (`body.row` never trusted), Solana/EVM cursor preservation across sparse pages |
| `spec/siteRouting.md` | `site_routing_machine` | `46 / 46` | `.sol.site` host routing, `/.well-known` reservation, origin sandboxing, Manifest v2, HTTP `206`/`416` range semantics, SVG sandbox CSP, protocol allowlist |
| **Total** | **`iq_gateway_rust_gen`** | **`221 / 221`** | Proved via `pnpm check`; live transition counter exported on `/health` and `/metrics` |

---

## 4. Exact HTTP, Embedded TPU & Storage Contracts

### 4.1 Embedded QUIC TPU Modes (`IQ_TPU_MODE`)

Because TPU dispatch runs in-process inside `axum` with zero external sidecar, mainnet packet transmission is strictly fail-closed:

| `IQ_TPU_MODE` | Behavior | Safety Guard |
|---|---|---|
| Unset / `disabled` (default) | `POST /tpu/blast` returns `501 Not Implemented`; `GET /tpu/health` reports `{ ok: false, configured: false }` | Zero UDP sockets bound |
| `local-mock` | Binds local in-process mock QUIC validators (`IQ_TPU_MOCK_VALIDATORS`, default `2`), executes full `TxAllowlistFilter` + QUIC stream delivery + staging | Safe local benchmarking & E2E tests (`0 SOL`) |
| `mainnet-dry-run` (or `mainnet` without confirm) | Connects leader tracker (`IQ_TPU_RPC_URL`, `IQ_TPU_LOOKAHEAD_SLOTS`), validates & stages txs, **never** sends mainnet QUIC packets | Fail-closed unless `IQ_TPU_CONFIRM_MAINNET_SEND=true` |
| `mainnet` + `IQ_TPU_CONFIRM_MAINNET_SEND=true` | Full X25519-only TLS 1.3 (`solana-tpu` ALPN) `quinn-udp` fanout to upcoming Solana leader TPU sockets (`IQ_TPU_PREFER_FORWARDS` optional) | Armed only when explicitly confirmed |

### 4.2 HTTP & Storage Surface

| Surface | Contract | Security / Integrity Guarantee |
|---|---|---|
| `POST /tpu/blast` | `application/octet-stream` or `application/json`, `<= 4 MiB`, up to `512` txs/batch, `16` max inflight requests | Unified `TxAllowlistFilter` (`ed25519-dalek` + `rayon`): `403` on `NonAllowlistedProgram`, `V0AltUnsupported`, `NoIqlabsInstruction`, or `InvalidSignature`; `400` on malformed; `413` on oversized |
| `GET /tpu/health` | Mode, leader count, blast/reject/dedup/stage counters | Never exposes private keys or internal tokens |
| `POST /table/{pda}/notify` | Solana & EVM (`POST /table/{root}/{name}/notify`), `64 KiB` body cap, `body.row` ignored | Driven through `notify_and_index_machine`; schedules bounded async media prewarm (`2` active / `8` pending) + verified staged ingest |
| `GET /media/{id}` | Streaming `base64`, `z85`, and `base128` decode (`48 KiB` `BufWriter` flush), `IQ_MAX_MEDIA_MIB` up to `1024`, passive HLS (`.m3u8`/`.ts`), `ETag` `304`, `tokio::fs::File` `seek` + `64 KiB` `ReaderStream` | HTTP 451 `write_unless_denied`; RFC 9530 `Repr-Digest` on `200`/`206`/`416`; `Content-Digest` + `X-IQ-Digest: sha256=<hex>` on `200` only; `default-src 'none'; sandbox` CSP; `nosniff` |
| `GET /dedup/{sha256}` | Optional `?network=<name>` validated against `solana`, `sepolia`, `monad`, `monadTestnet`, `robinhood`, `bsc` | Bundled `rusqlite` `content_dedup` with composite `PRIMARY KEY (sha256, network)` (`INSERT OR IGNORE`, automatic atomic legacy single-PK migration on DB open); `POST /admin/block-data` atomically runs `DELETE FROM content_dedup WHERE tx_sig = ?1` and `lookup_dedup_entry` double-checks `blocked_content` |
| `GET /health`, `GET /metrics`, `GET /cache/snapshot` | Health JSON, Prometheus metrics, WAL-safe authenticated snapshot tar.gz | Constant-time SHA-256 `ADMIN_TOKEN` auth via `subtle::ConstantTimeEq` in `auth.rs` |

---

## 5. Code Surface

| File | Role |
|---|---|
| `crates/iq-gateway/src/main.rs` | Entry point (`#![forbid(unsafe_code)]`), CLI/env config, `axum` server with graceful `SIGTERM`/`SIGINT` shutdown and TPU teardown |
| `crates/iq-gateway/src/lib.rs` | Crate root (`#![forbid(unsafe_code)]`) exporting `AppState`, `build_router`, `GatewayConfig`, `TpuConfig`, `TpuMode` |
| `crates/iq-gateway/src/verified.rs` | `VerifiedControllers` driving all 4 Dafny-verified machines in `iq_gateway_rust_gen` (`txv1_read`, `cache_lifecycle`, `site_routing`, `notify_and_index`) |
| `crates/iq-gateway/src/auth.rs` | Sole sender authentication module (`PublicReaderSender`, `AdminOperatorSender`, constant-time SHA-256 bearer verification) |
| `crates/iq-gateway/src/tpu.rs` | Embedded `quinn` + `quinn-udp` (`fast-apple-datapath`) X25519 TLS 1.3 Solana TPU blaster, leader schedule tracker, `local-mock` validators, fail-closed `mainnet-dry-run` gate |
| `crates/iq-gateway/src/tx_filter.rs` | Unified `TxAllowlistFilter` (`ed25519-dalek` + `rayon`), `txv1`/`legacy` parser, `v0` ALT rejection, `ChunkStageStore` (bounded files/bytes/TTL), `RecentSigDedup` |
| `crates/iq-gateway/src/chain.rs` | Solana + EVM RPC pool, `try_read_verified_staged_media()` (`VerifiedStagedSession` reusing `TxAllowlistFilter::validate_tx` + per-chunk SHA-256 TOCTOU checks + bounded `gSFA` 1000/page + `getSignatureStatuses` fallback, zero full-payload concat), `txv1` & EVM readers |
| `crates/iq-gateway/src/media.rs` | Constant-memory `StreamingCodecDecoder` (`base64`/`z85`/`base128`, `48 KiB` flush) + `stream_media_chunks_to_disk()` (split-header & JSON-envelope safe), passive HLS MIME allowlist, bounded background prewarm queue (`2` active / `8` pending) |
| `crates/iq-gateway/src/cache.rs` | Multi-tier L1/L2 cache backed by bundled `rusqlite` WAL, atomic `.bin` + `.meta.json` storage, HTTP 451 `write_unless_denied`, composite `(sha256, network)` `content_dedup` index with automatic legacy DB migration & 451 purge, WAL-safe snapshots |
| `crates/iq-gateway/src/routes.rs` | Full `axum` router (`/health`, `/metrics`, `/data`, `/media`, `/dedup`, `/tpu/blast`, `/tpu/health`, `/img`, `/view`, `/site`, `/search`, `/table/*/notify`, `/table/*/subscribe`, `/table/*/rows`, `/gate`, `/cache/*`, `/admin/block-data`) |
| `crates/iq-gateway/src/site.rs` | `.sol.site` host routing, origin sandboxing, Manifest v2 resolution, SVG CSP enforcement |
| `crates/iq-gateway/src/inflight.rs` | Universal async single-flight deduplicator (`InflightFetches`) preventing thundering-herd RPC bursts |
| `crates/iq-gateway/src/sse.rs` | Bounded RAII `SseHub` enforcing per-table (`64`) and global (`1024`) caps with `HTTP 503` backpressure |
| `crates/iq-gateway/src/config.rs` | Strict network parser (`parse_network`), Solana/EVM validators, `GatewayConfig`, `TpuConfig`, env + CLI loader |
| `crates/iq-gateway/src/metrics.rs` | Atomic counters & Prometheus `/metrics` exposition |
| `crates/iq-gateway/tests/gateway_v2_integration.rs`, `crates/iq-gateway/tests/unit_invariants.rs`, `crates/iq-gateway/tests/v2_unified_features.rs` | End-to-end integration, invariant, embedded TPU, staged ingest, streaming media, compact codecs, HLS, dedup, and 451 tests |

---

## 6. Verification Receipts

| Check | Command | Result |
|---|---|---|
| Dafny + Quint formal verification | `pnpm check` | **`221/221` obligations proved** (`100` cache + `41` chain + `34` ingest + `46` sites), `all green` |
| Rust clippy (strict lints) | `cargo clippy --workspace --all-targets -- -D warnings` | `0` warnings (`unsafe_code = "forbid"`, `unwrap`/`expect`/`panic` denied) |
| Rust release test suite | `cargo test --workspace --release` | **`37/37` tests passed**, `0` failed |
| Release binary artifact | `target/release/iq-gateway` (`opt-level = 3`, `lto = "thin"`, `strip = "symbols"`) | **`7.75 MiB`** (`8,122,560 B`) standalone binary |

---

## 7. Trade-Offs & Open Questions

1. **Deployment track selection (open decision):** `vibestack-rust` delivers the lowest memory footprint, zero sidecar ops, `#![forbid(unsafe_code)]`, and `221/221` Dafny proofs in one `7.75 MiB` binary, but has a larger initial codebase review surface (`~11.6k` LOC Rust) than incremental TypeScript PRs on `main` (Track 1) or unified Bun/TS `vibestack-next` (Track 2).
2. **Staged-ingest incremental streaming (resolved):** `try_read_verified_staged_media()` (`crates/iq-gateway/src/chain.rs`) no longer buffers chunk strings or calls `chunks.concat()`. It retains only per-chunk 32-byte raw SHA-256 digests (`VerifiedStagedSession`, preventing TOCTOU) and streams verified chunks incrementally through `StreamingCodecDecoder` (`stream_media_chunks_to_disk` in `crates/iq-gateway/src/media.rs`) directly into the temp disk file + SHA-256 hasher with split-header parsing, exact `4/5/8`-char remainder buffering, incremental `IQ_MAX_MEDIA_MIB` enforcement, and HTTP 451 `write_unless_denied`.
3. **Composite `(sha256, network)` dedup primary key (resolved):** `content_dedup` (`crates/iq-gateway/src/cache.rs`) uses `PRIMARY KEY (sha256, network)` with automatic atomic `BEGIN IMMEDIATE` migration (`PRAGMA table_info(content_dedup)` check) on DB open for legacy single-PK SQLite databases, enabling lossless Solana + EVM coexistence for identical `sha256` with per-tx HTTP 451 purge and double-check.
4. **Mainnet QUIC TPU opt-in & Linux datapath:** `quinn-udp` compiles cross-platform on macOS and Linux with zero `unsafe` code (`fast-apple-datapath` activates Apple datapath optimizations only on Darwin), and mainnet TPU blasting stays fail-closed until operators explicitly set `IQ_TPU_MODE=mainnet` and `IQ_TPU_CONFIRM_MAINNET_SEND=true`.
5. **Formal spec boundary:** The 4 Dafny specifications (`221/221` proved) formally cover `txv1Read`, `cacheLifecycle`, `notifyAndIndex`, and `siteRouting`. The embedded `tpu.rs` / `tx_filter.rs` / staged-ingest paths compose with `VerifiedControllers` (`write_unless_denied`, `notify_and_index_machine`) and are verified by the `37/37` Rust release test suite rather than separate Dafny state machines.
