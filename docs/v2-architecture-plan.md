# IQ Gateway v2 Architecture Plan (`vibestack-next`, Bun/TS + Dafny)

> **Scope:** Unified Bun/TypeScript Gateway v2 branch backed by `221/221` Dafny-proved Vibestack specifications (`spec/` + `gen/`), unifying multi-chain `ChainAdapter` routing (Solana + EVM), origin sandboxing, HTTP 451 moderation, Manifest v2, Wayfinder RFC 9530 verifiability headers, compact streaming media codecs (`base64`, `z85`, `base128`), 64 KiB stream-to-disk media, verified staged ingest, opt-in `/tpu/blast` sidecar proxying, passive HLS, and SQLite SHA-256 deduplication.
>
> **Background:** Extends [IQCoreTeam/iq6900#3](https://github.com/IQCoreTeam/iq6900/issues/3) (Model B browser burner write-path bottleneck), [IQCoreTeam/iq-gateway#39](https://github.com/IQCoreTeam/iq-gateway/issues/39) (zero-trust `/notify` and verified read-back fast path), and `HOW-IT-WORKS.md` (multi-gateway protocol).
>
> **Status:** Built, formally verified (`221/221` Dafny obligations), unit-tested (`243/243`), typechecked, and staged locally on `vibestack-next`. Zero pushes and zero deploys until reviewed.

---

## 1. Deployment Tracks Side by Side

There are three ways to ship the IQ Gateway v2 upgrades. No decision is forced here on purpose; all three tracks are built, verified, and staged locally for direct side-by-side evaluation.

### Track 1: Incremental PR Stack on `IQCoreTeam/iq-gateway` `main`

```mermaid
flowchart LR
    M["origin/main (5db40a0)\nSolTube poster /img"] --> P1["PR #48 (open)\nfeat/notify-media-prewarm\nAsync /notify disk prewarm"]
    P1 --> P2["feat/verified-staged-ingest\n/tpu/blast proxy + gSFA verify"]
    P2 --> P3["feat/stream-to-disk-and-dedup\n64 KiB stream + RFC 9530 + HLS + Dedup"]
```

### Track 2: Unified `vibestack-next` (This Repo: Bun/TS + Dafny)

```mermaid
flowchart LR
    B["Browser / Client"] --> VN["vibestack-next (Bun/TS)\n221/221 Dafny specs\n243/243 Bun tests"]
    VN -->|"Localhost HTTP proxy\nIQ_TPU_RELAY_URL"| SJ["sol-quic-jet sidecar\nRust QUIC TPU + TxAllowlistFilter"]
    VN -->|"Zero-copy Bun.file().slice()\n+ 451 writeUnlessDenied"| DSK["Disk Cache + SQLite Dedup"]
```

### Track 3: All-in-One `vibestack-rust` (Native Rust Binary + Embedded QUIC)

```mermaid
flowchart LR
    B["Browser / Client"] --> VR["vibestack-rust (7.71 MiB Binary)\n#![forbid(unsafe_code)]\n221/221 Dafny specs + 35/35 Rust tests\nIn-process quinn-udp TPU + TxAllowlistFilter"]
    VR -->|"Direct UDP/QUIC\n0 sidecar hop"| TPU["Solana Validator TPU"]
    VR -->|"tokio::fs::File seek/read\n+ 451 write_unless_denied"| DSK["Disk Cache + SQLite Dedup"]
```

### Side-by-Side Comparison

| Property | Track 1: Incremental `main` PRs | Track 2: `vibestack-next` (This Branch) | Track 3: `vibestack-rust` |
|---|---|---|---|
| Runtime & build output | Bun/TS (`867` modules, `4.0 MB`) | Bun/TS (`852` modules, `3.31 MB`) | Single native Rust binary (`7.71 MiB`, `8,089,040 B`) |
| Formal Dafny proofs | None | **221/221 proved** (`npx spec check`) | **221/221 proved** (`pnpm check`) |
| TPU QUIC sender | External `sol-quic-jet` sidecar | External `sol-quic-jet` sidecar | **Embedded in-process (`quinn-udp`, `0` sidecar)** |
| `base128` / `z85` streaming codecs | Separate PR `#47` | Built in (`src/media-encoding.ts`) | Built in (`crates/iq-gateway/src/media.rs`) |
| HTTP 451 moderation + dedup purge | Not on `main` yet | Built in (`writeUnlessDenied` + purge hook) | Built in (`write_unless_denied` + SQLite delete) |
| Origin sandbox + Manifest v2 + Prometheus | Not on `main` yet | Built in | Built in |
| Verified Staged Ingest (`gSFA` fast-path) | Yes (`10` gSFA / `0` chunk reads) | Yes (`10` gSFA / `0` chunk reads) | Yes (`10` gSFA / `0` chunk reads) |
| Stream-to-Disk + RFC 9530 + HLS + Dedup | Yes (`0.00 MiB` JS heap delta) | Yes (`0.00 MiB` JS heap delta) | Yes (`tokio::fs::File` 64 KiB stream) |
| Automated test suite | `200/200` Bun (`1,517` expects) | `243/243` Bun (`1,871` expects) | `35/35` Rust release (`0` clippy warnings) |
| Review / ops trade-off | Smallest PR diffs; 2 processes for QUIC | Keeps Bun/TS codebase + Dafny; 2 processes for QUIC | Single binary, lowest RAM; full Rust review |

---

## 2. End-to-End Architecture & Flows

### 2.1 Write Path: Model B Browser Burner -> `/tpu/blast` -> Validator TPU

```mermaid
sequenceDiagram
    participant W as User Wallet
    participant B as Browser Model B Burner
    participant GW as vibestack-next ("/tpu/blast")
    participant R as sol-quic-jet Sidecar
    participant V as Solana Validator Leaders
    participant S as Local Stage Dir

    W->>B: 1. One funding transfer (user keeps custody)
    B->>B: 2. Sign all txv1 4 KB post_chunk txs locally (Ed25519)
    B->>GW: 3. POST /tpu/blast (<= 4 MiB, octet-stream or json)
    GW->>GW: 4. Validate operator IQ_TPU_RELAY_URL (no redirects, 15s timeout)
    GW->>R: 5. Proxy raw signed bundle to local sidecar
    R->>R: 6. TxAllowlistFilter: reject v0 ALTs, non-IQ programs, bad Ed25519
    alt Any tx fails allowlist or signature
        R-->>GW: HTTP 403 Forbidden (0 sent, 0 staged)
        GW-->>B: Forward exact 403 JSON + CORS
    else All txs valid IQLabs instructions
        R->>S: 7. Stage {sessionPda}/{index}.tx on local disk
        R->>V: 8. Blast parallel QUIC streams to leader schedule (0 RPC sends)
        R-->>GW: HTTP 200 OK (accepted count, leader slots, elapsed ms)
        GW-->>B: Forward exact 200 JSON + CORS
    end
```

### 2.2 Read-Back Path: Verified `/notify` -> Staged Ingest -> Stream-to-Disk + 451 Guard

```mermaid
sequenceDiagram
    participant C as Client / SolTube
    participant GW as vibestack-next ("/notify" & "/media/:id")
    participant V as Dafny Verified Core ("src/verified/")
    participant RPC as Solana RPC Pool
    participant S as Local Stage Dir
    participant D as Disk Cache + SQLite Dedup

    C->>GW: 1. POST /table/:pda/notify (txSignature only, body.row ignored)
    GW->>V: 2. Enforce notify body cap + chain-only proof invariant
    GW->>RPC: 3. getTransaction(row_sig) + getTransaction(srcSig)
    GW->>S: 4. lstat(sessionDir) + lstat(0.tx..N-1.tx) [reject symlinks]
    GW->>GW: 5. Verify Ed25519 + IQLabs allowlist + writer/session/index
    GW->>RPC: 6. Page getSignaturesForAddress(sessionPda, limit: 1000)
    alt All N chunks confirmed (err == null) and valid
        GW->>V: 7. Check HTTP 451 moderation + writeUnlessDenied guard
        GW->>D: 8. Stream-decode (base64/z85/base128) in 65,520-char slices -> .bin + .meta.json + content_dedup
        GW->>S: 9. Cleanup {stageDir}/{sessionPda}
        GW-->>C: 10. Serve HTTP 200/206 zero-copy + RFC 9530 Repr-Digest / Content-Digest / X-IQ-Digest
    else Missing, tampered, unlanded, or unconfigured
        GW->>RPC: Fallback to canonical chain read (0 cache poisoning)
    end
```

### 2.3 Read-Back RPC Reduction Ladder (`24.53 MiB` / `9,527` Chunks)

```mermaid
flowchart LR
    L0["Baseline\ngetTransaction per chunk\n9,527 RPC calls\n2 to 3 min -> HTTP 524"] -->|"Batch status"| L1["getSignatureStatuses\n200 sigs/batch\n48 RPC calls"]
    L1 -->|"Session PDA scan\n(Shipped in vibestack-next)"| L2["getSignaturesForAddress\n1,000 sigs/page\n10 RPC calls"]
    L2 -->|"Optional Anchor v2\n32B rolling hash (iq-gateway#39)"| L3["On-Chain Commitment\n1 getTransaction(srcSig)\n1 RPC call for 10 MB to 10 GB+"]
    L3 -->|"Validator stream"| L4["Geyser / LaserStream\n0 RPC calls"]
```

---

## 3. Formal Verification Coverage (`221/221` Dafny Obligations)

All four core gateway state machines are formally specified under `spec/`, verified with Dafny and Quint replay via `npx spec check`, and bridged into runtime code under `src/verified/`:

| Spec Module | Runtime Bridge | Obligations Proved | Key Invariants Enforced |
|---|---|---|---|
| `spec/cache/cacheLifecycle.md` | `src/verified/cache.ts` | `100 / 100` | Single-flight leader coalescing, bounded LRU eviction, `writeUnlessDenied` HTTP 451 race guard, WAL-safe snapshot locks & cleanup |
| `spec/chain/txv1Read.md` | `src/verified/chain.ts` | `41 / 41` | Linked-list `txv1` chunk walk, `v0` ALT checks, BigInt SPL gate safety (`> 2^53 - 1`), EVM ABI slot indexing, fail-closed `meta.err`, never caching transient RPC errors |
| `spec/ingest/notifyAndIndex.md` | `src/verified/ingest.ts` | `34 / 34` | `POST /notify` body-size 413 guard, chain-only row proof (`body.row` never trusted), Solana/EVM cursor preservation across sparse pages |
| `spec/sites/siteRouting.md` | `src/verified/sites.ts` | `46 / 46` | `.sol.site` host routing, `/.well-known` reservation, origin sandboxing, Manifest v2, HTTP `206`/`416` range semantics, SVG sandbox CSP, protocol allowlist |
| **Total** | **`src/verified/index.ts`** | **`221 / 221`** | Plus `48,000` simulated traces (`12,000` x 4) and `1,622` Quint-to-TS replay traces |

---

## 4. Exact HTTP, Codec & Storage Contracts

| Surface | Contract | Security / Integrity Guarantee |
|---|---|---|
| `POST /tpu/blast` | Raw length-prefixed signed `txv1`/legacy bundle (`<= 4 MiB`, `octet-stream` or `json`) | Operator-only `IQ_TPU_RELAY_URL` (`501` when unset); `parseTpuRelayUrl()` rejects credentials/queries/fragments/traversal; `redirect: "manual"` rejects `3xx` as `502`; upstream sidecar rejects `v0` ALT / non-IQ / bad Ed25519 with `403` |
| `GET /tpu/health` | Relay health status (`5s` timeout) | Returns `{ ok: false, configured: false }` when unset; forwards upstream JSON otherwise |
| `POST /table/:pda/notify` | Accepts `txSignature` only; ignores `body.row` (`iq-gateway#39`) | Dafny-verified ingest guard + non-blocking bounded media prewarm (`2` active / `8` pending) + verified staged ingest |
| `GET /media/:id` | Supports `base64` (`+33.33%`), `z85` (`+25%`), and `base128` (`+14.29%`) decoded in `65,520`-char (`LCM(4,5,8)`) streaming windows; `IQ_MAX_MEDIA_MIB` up to `1024`; passive HLS (`.m3u8`/`.ts`) | HTTP 451 check before and after load; `writeUnlessDenied` atomic disk commit; `<= 8 MiB` RAM LRU / `> 8 MiB` zero-copy `Bun.file().slice()`; RFC 9530 `Repr-Digest` on `200`/`206`/`416`, `Content-Digest` + `X-IQ-Digest: sha256=<hex>` on `200` only; `default-src 'none'; sandbox` CSP |
| `GET /dedup/:sha256` | Optional `?network=<name>` filter against SQLite `content_dedup` (`PRIMARY KEY (sha256, network)`) | Populated via `INSERT OR IGNORE` only from verified ingests (with automatic atomic migration from legacy single-column PK); `registerModerationPurgeHook` deletes `WHERE tx_sig = ?` on 451 takedown and `dedupRouter` deterministically filters candidates with `getBlockedContent(entry.txSig)` |
| `GET /health`, `GET /metrics` | JSON health + Prometheus metrics | Exposes `stagedIngest`, `tpuRelay`, `dedup`, `prewarm`, RPC pool health, and disk/memory stats |

---

## 5. Code Surface

| File | Role |
|---|---|
| `src/verified/index.ts`, `src/verified/cache.ts`, `src/verified/chain.ts`, `src/verified/ingest.ts`, `src/verified/sites.ts` | Runtime bridges into the Dafny-verified `gen/` state machines (`221/221` obligations) |
| `src/chain/adapter.ts`, `src/chain/solana/rpc-pool.ts`, `src/chain/solana/reader.ts`, `src/chain/evm/reader.ts` | Unified Solana + EVM `ChainAdapter`, resilient RPC pool, and chain readers |
| `src/chain/solana/staged-ingest.ts` | Cryptographically verified staged ingest (`lstat` on `sessionDir` and `0.tx..(N-1).tx`, Ed25519 + allowlist + `gSFA` 1000/page + `getSignatureStatuses` fallback) |
| `src/media-encoding.ts` | Streaming `base64`, `z85`, and `base128` data-URL header parser and `65,520`-char aligned decoder + passive HLS `MEDIA_TYPES` |
| `src/cache/media-disk.ts` | Constant-memory disk streamer (`.bin` + `.meta.json`), `IQ_MAX_MEDIA_MIB`, legacy `.json` migration, `writeUnlessDenied` 451 guard |
| `src/cache/dedup-index.ts`, `src/routes/dedup.ts` | SQLite `content_dedup` table, 451 moderation purge hook (`removeDedupEntriesForTx`), and `GET /dedup/:sha256` route |
| `src/cache/moderation.ts`, `src/cache/disk.ts`, `src/cache/store.ts` | HTTP 451 denylist, `writeUnlessDenied`, `cacheBaseDir()`, and paired `.bin` + `.meta.json` eviction |
| `src/http-verifiability.ts` | Wayfinder + RFC 9530 `Repr-Digest`, `Content-Digest`, `X-IQ-Digest`, `ETag`, and CORS exposure headers |
| `src/routes/media.ts`, `src/routes/img.ts`, `src/routes/table.ts` | Zero-copy `GET /media/:id` streaming, SolTube poster `/img`, and verified `/notify` background prewarm |
| `src/routes/tpu.ts` | Opt-in `POST /tpu/blast` and `GET /tpu/health` sidecar proxy with SSRF, body-cap, and manual-redirect enforcement |
| `src/routes/site.ts`, `src/site-sandbox.ts`, `src/site-hosts.ts`, `src/routes/sse-hub.ts` | `.sol.site` host routing, origin sandboxing, reserved paths (`/tpu`, `/dedup`, `/.well-known`), and bounded SSE hub |
| `src/routes/health.ts`, `src/metrics.ts`, `src/openapi.ts`, `src/server.ts` | Route composition, `/health`, Prometheus `/metrics`, and OpenAPI docs |
| `tests/vibestack-spec-parity.test.ts`, `tests/staged-ingest.test.ts`, `tests/tpu-relay-proxy.test.ts`, `tests/stream-media-and-dedup.test.ts`, `tests/media-prewarm.test.ts`, `tests/media-route.test.ts` | Spec parity, staged ingest, TPU proxy, streaming media, compact codecs, HLS, dedup, and 451 tests |

---

## 6. Verification Receipts

| Check | Command | Result |
|---|---|---|
| Dafny + Quint formal verification | `npx spec check` | **`221/221` obligations proved** (`100` cache + `41` chain + `34` ingest + `46` sites), `48,000` traces, `1,622` replay traces, `all green` |
| Unit & integration tests | `bun test` | **`243 pass`, `0 fail`**, `1,871 expect() calls` across `31` files |
| TypeScript check | `bunx tsc --noEmit` | `0` errors |
| Production bundle | `bun run build` | `Bundled 852 modules`, `dist/server.js` (`3.31 MB`) |

---

## 7. Trade-Offs & Open Questions

1. **Deployment track selection (open decision):** `vibestack-next` preserves TypeScript/Bun ergonomics and adds `221/221` Dafny proofs, 451 moderation, compact codecs, and origin sandboxing in one branch. If minimal per-PR review diffs on `main` are preferred, pick Track 1; if single-binary deployment with zero sidecar is preferred, pick Track 3 (`vibestack-rust`).
2. **Sidecar process for QUIC TPU:** Because Bun/TS does not speak Solana's X25519 TLS 1.3 QUIC TPU directly, enabling `/tpu/blast` requires running `sol-quic-jet` as a second process sharing `IQ_STAGED_CHUNK_DIR`. (`vibestack-rust` eliminates this sidecar hop by embedding `quinn-udp` in-process.)
3. **Transient `chunks.join("")` peak on staged ingest (resolved):** `src/chain/solana/staged-ingest.ts` now hands verified chunk strings directly to `streamMediaToDisk()`, which validates headers and streams `base64`/`z85`/`base128` payloads across arbitrary chunk boundaries in exact `65,520`-char aligned windows via `parseMediaDataUrlChunksHeader()` and `streamDecodeMediaPayloadChunks()` without joining chunks into a single giant string.
4. **Dedup primary key scope (`src/cache/dedup-index.ts`, resolved):** `content_dedup` now uses a composite `PRIMARY KEY (sha256, network)` with automatic atomic SQLite migration (`BEGIN IMMEDIATE` -> swap -> recreate indexes -> `COMMIT`) from legacy `sha256 TEXT PRIMARY KEY` databases, deterministic ordering (`ORDER BY indexed_at ASC, network ASC`) on network-less lookups, and per-`tx_sig` HTTP 451 moderation isolation.
5. **Formal spec boundary:** The 4 Dafny specs (`221/221`) formally prove cache lifecycle/451/snapshot, `txv1` read/gates, `/notify` cursor/proof safety, and `.sol.site` routing. The newer `/tpu/blast` proxy and `staged-ingest.ts` module compose with those verified guards (`writeUnlessDenied`, chain-only `/notify`) and are covered by Bun unit tests + Surfpool E2E proofs rather than separate Dafny state machines.
