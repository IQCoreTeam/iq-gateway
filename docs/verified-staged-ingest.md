# Verified Staged Ingest & Opt-In TPU Relay Proxy

> **Scope:** Cryptographically verified staged media ingest (`IQ_STAGED_CHUNK_DIR`) and opt-in browser-to-TPU relay proxy routes (`POST /tpu/blast`, `GET /tpu/health` gated by `IQ_TPU_RELAY_URL`) stacked on top of `feat/notify-media-prewarm` (`603dfa4`, PR #48).
>
> **Background:** Addresses the write-path RPC bottleneck identified in [IQCoreTeam/iq6900#3](https://github.com/IQCoreTeam/iq6900/issues/3) (Model B browser burner signing `txv1` 4 KB chunks) and the cold read-back RPC bottleneck in [IQCoreTeam/iq-gateway#39](https://github.com/IQCoreTeam/iq-gateway/issues/39) without weakening zero-trust `/notify` verification or Model B custody.
>
> **Status:** Implemented, unit-tested, Surfpool E2E verified, and staged locally on `feat/verified-staged-ingest`. Zero breaking changes when `IQ_STAGED_CHUNK_DIR` and `IQ_TPU_RELAY_URL` are unset.

---

## 1. Context & Problem Statement

[IQCoreTeam/iq6900#3](https://github.com/IQCoreTeam/iq6900/issues/3) established **Model B** (deterministic browser burner wallet signing `txv1` 4 KB chunks locally so the server never holds user keys or SOL) and identified two scaling walls for large media (such as `24.53 MiB` `1080p` SolTube uploads at `9,527` chunks):

1. **Write-path RPC bottleneck (`iq6900#3`):** Sending `9,527` individual `sendTransaction` calls from a browser through public JSON-RPC triggers `HTTP 429` rate limits and forces user-supplied RPC keys or centralized server queues.
2. **Read-back RPC bottleneck (`iq-gateway#39`):** After a finalized media row lands and `POST /table/:pda/notify` triggers background media prewarm (PR #48), cold gateway assembly previously called `getTransaction` once per chunk (`9,527` RPC calls -> 2 to 3 minutes -> Cloudflare `HTTP 524` timeout).

[IQCoreTeam/iq-gateway#39](https://github.com/IQCoreTeam/iq-gateway/issues/39) sets the non-negotiable security rule for any fast path: **correctness first, never trust client request bodies**. Any staged bytes must be treated as untrusted hints until cryptographically verified against canonical on-chain state.

This branch introduces two orthogonal, opt-in building blocks that stay fail-closed by default:

- **Opt-in `/tpu/blast` + `/tpu/health` proxy (`IQ_TPU_RELAY_URL`):** Forwards length-prefixed signed `txv1`/legacy bundles from the browser burner to an operator-configured QUIC TPU sidecar (for example `sol-quic-jet`), which enforces an IQLabs-only `TxAllowlistFilter` before dispatching QUIC streams directly to Solana leaders (`0` RPC `sendTransaction` calls) and staging raw verified tx bytes on local disk.
- **Cryptographically verified staged ingest (`IQ_STAGED_CHUNK_DIR`):** Reads staged `0.tx..(totalChunks-1).tx` files off disk, re-verifies every Ed25519 signature, program allowlist, Anchor `post_chunk` discriminator, writer pubkey, session PDA, and chunk index locally, and confirms on-chain inclusion via bounded `getSignaturesForAddress(sessionPda, { limit: 1000 })` pagination (`0` per-chunk `getTransaction` calls). Any discrepancy falls back transparently to `readSingleRow` with zero cache poisoning.

---

## 2. End-to-End Architecture

### 2.1 Write Path: Model B Browser Burner -> `/tpu/blast` -> Validator TPU

```mermaid
sequenceDiagram
    participant W as User Wallet
    participant B as Browser Model B Burner
    participant GW as IQ Gateway ("/tpu/blast")
    participant R as TPU Relay Sidecar ("IQ_TPU_RELAY_URL")
    participant V as Solana Validator Leaders
    participant S as Local Stage Dir ("IQ_STAGED_CHUNK_DIR")

    W->>B: 1. One funding transfer (user keeps custody)
    B->>B: 2. Sign all txv1 4 KB post_chunk txs locally (Ed25519)
    B->>GW: 3. POST /tpu/blast (<= 4 MiB, octet-stream or json)
    GW->>GW: 4. Validate Content-Type, body <= 4 MiB, operator URL (no redirects)
    GW->>R: 5. Forward to <IQ_TPU_RELAY_URL>/tpu/blast (15s timeout)
    R->>R: 6. Parse legacy/txv1, reject v0 ALTs & non-IQ programs, verify Ed25519
    alt Any tx fails allowlist or Ed25519 signature
        R-->>GW: HTTP 403 Forbidden (0 packets sent, 0 bytes staged)
        GW-->>B: Forward exact 403 JSON + CORS
    else All txs valid IQLabs instructions
        R->>S: 7. Write verified raw tx bytes to <sessionPda>/<index>.tx
        R->>V: 8. Blast parallel QUIC streams to leader schedule (0 RPC sends)
        R-->>GW: HTTP 200 OK (accepted count, leader slots, elapsed ms)
        GW-->>B: Forward exact 200 JSON + CORS
    end
```

### 2.2 Read-Back Path: Zero-Trust `/notify` -> Verified Staged Ingest

```mermaid
sequenceDiagram
    participant C as Client / SolTube
    participant GW as IQ Gateway ("/table/:pda/notify" & "/media/:id")
    participant RPC as Solana RPC
    participant S as Local Stage Dir
    participant D as Disk + Memory Cache

    C->>GW: 1. POST /table/:pda/notify (txSignature only, body.row ignored)
    GW->>RPC: 2. getTransaction(row_sig) -> decode canonical row + media srcSig
    GW->>RPC: 3. getTransaction(srcSig) -> extract (sessionPda, totalChunks, writerPubkey)
    GW->>S: 4. Resolve <stageDir>/<sessionPda>/0.tx..(N-1).tx + lstat each file
    GW->>GW: 5. Parse txv1/legacy, verify Ed25519 + allowlist + post_chunk + writer/session/index
    GW->>RPC: 6. Page getSignaturesForAddress(sessionPda, limit: 1000) [max ceil(N/1000)+2 pages]
    alt Any sig still unconfirmed after gSFA window or RPC error
        GW->>RPC: 6b. Fallback getSignatureStatuses(missingSigs, 200/batch)
    end
    alt All N chunks cryptographically valid AND confirmed/finalized (err == null)
        GW->>D: 7. Assemble payload, validate media, write immutable cache
        GW->>S: 8. Cleanup <stageDir>/<sessionPda> after disk persist
        GW-->>C: 9. Serve GET /media/:id (HTTP 200 / 206, 0 getTransaction chunk reads)
    else Missing file, symlink, tampered sig, mismatch, or unlanded/errored tx
        GW->>RPC: Fallback to canonical chain.readSingleRow (0 cache poisoning)
    end
```

### 2.3 Read-Back RPC Reduction Ladder (`24.53 MiB` / `9,527` Chunks)

```mermaid
flowchart LR
    L0["Baseline\ngetTransaction per chunk\n9,527 RPC calls\n2 to 3 min -> HTTP 524"] -->|"Batch status check"| L1["getSignatureStatuses\n200 sigs per batch\n48 RPC calls"]
    L1 -->|"Session PDA scan\n(Shipped in this branch)"| L2["getSignaturesForAddress\n1,000 sigs per page\n10 RPC calls"]
    L2 -->|"Optional Anchor v2\n32B rolling hash (iq-gateway#39)"| L3["On-Chain Commitment\n1 getTransaction(srcSig)\n1 RPC call for 10 MB to 10 GB+"]
    L3 -->|"Validator stream"| L4["Geyser / LaserStream\n0 RPC calls"]
```

---

## 3. Design Options Side by Side

No decision is forced here on purpose. Both the read-back verification strategy and the TPU dispatch topology have clean upgrade paths depending on deployment constraints.

### 3.1 Read-Back Verification Options (for `9,527` Chunks)

| Option | RPC Calls (Read-Back) | Contract Change Needed? | Trust Model | Status |
|---|---|---|---|---|
| Legacy chain decode (`readSingleRow`) | `9,527` (`getTransaction` x N) | None | On-chain canonical | Automatic fallback |
| Batched `getSignatureStatuses` (`200/batch`) | `48` + `1` `srcSig` | None | Local Ed25519 + RPC status | Built-in fallback in `staged-ingest.ts` |
| Bounded `getSignaturesForAddress(sessionPda)` (`1000/page`) | `10` + `1` `srcSig` | None | Local Ed25519 + confirmed session scan | **Primary fast-path in this branch** |
| On-chain 32B rolling hash / Merkle root (`iq-gateway#39`) | `1` (`getTransaction(srcSig)`) | Anchor v2 program upgrade | Single-tx cryptographic commitment | Complementary future upgrade |
| Geyser / LaserStream ingest | `0` RPC calls | None (validator gRPC feed) | Direct validator stream | Complementary operator feed |

### 3.2 Write-Path TPU Dispatch Options

| Option | RPC `sendTransaction` Calls | Operational Footprint | Custody |
|---|---|---|---|
| Browser direct JSON-RPC | `9,527` (hits public `429` limits) | Gateway unchanged | Model B browser burner |
| Gateway `/tpu/blast` proxy -> `sol-quic-jet` sidecar (this branch) | `0` | 2 processes (`iq-gateway` + `sol-quic-jet`), opt-in via `IQ_TPU_RELAY_URL` | Model B browser burner |
| Embedded Rust QUIC TPU (`vibestack-rust`) | `0` | Single native Rust binary, zero sidecar hop | Model B browser burner |

---

## 4. Exact HTTP, Security & Disk Contracts

### 4.1 Opt-In TPU Proxy (`src/routes/tpu.ts`)

Mounted at `/tpu` in `src/server.ts` (Solana-only route prefix; `/tpu` added to `SOLANA_ONLY` in `src/server.ts` and `RESERVED_PATHS` in `src/site-hosts.ts` so `.sol.site` host middleware never intercepts it).

| Endpoint | Request Contract | Response & Guardrails |
|---|---|---|
| `POST /tpu/blast` | `Content-Type: application/octet-stream` or `application/json`; raw body `<= 4 MiB` (`MAX_TPU_BLAST_BODY_BYTES`) | `501` if `IQ_TPU_RELAY_URL` is unset or invalid; `415` on unsupported `Content-Type`; `400` on non-numeric `Content-Length`; `413` if `Content-Length` or streamed body exceeds `4 MiB`; `504` on `15s` timeout (`TPU_RELAY_TIMEOUT_MS`); `502` on upstream redirect (`3xx`), non-JSON, `> 1 MiB` response (`MAX_TPU_RESPONSE_BYTES`), or network error; otherwise forwards exact upstream status + JSON body |
| `GET /tpu/health` | No body | `200` `{ "ok": false, "configured": false }` when `IQ_TPU_RELAY_URL` is unset; otherwise proxies `GET <IQ_TPU_RELAY_URL>/health` with `5s` timeout (`TPU_HEALTH_TIMEOUT_MS`) |
| `OPTIONS /tpu/blast`, `/tpu/health` | CORS preflight | `204` with `Access-Control-Allow-Origin: *`, `Access-Control-Allow-Methods: GET, POST, OPTIONS`, `Access-Control-Max-Age: 86400` |

**SSRF & Allowlist Protections:**

- `parseTpuRelayUrl()` reads only the operator environment variable `IQ_TPU_RELAY_URL` (never a client header or query parameter).
- Only `http:` and `https:` schemes are accepted. Embedded credentials (`user:pass@`), query strings (`?...`), fragments (`#...`), ASCII control characters, backslashes, and path traversal tokens (`..`, `%2e`, `%2f`, `%5c`) are rejected and treated as unconfigured (`501`).
- Upstream `fetch()` runs with `redirect: "manual"`; any `3xx` response from the relay is rejected with `502` to prevent redirect-based SSRF.
- All JSON responses emit `Cache-Control: no-store`, `X-Content-Type-Options: nosniff`, and CORS headers.
- Upstream relay allowlist (`TxAllowlistFilter`) accepts only `9KLLchQVJpGkw4jPuUmnvqESdR7mtNCYr3qS4iQLabs` (IQLabs Code-In) and `ComputeBudget111111111111111111111111111111`. Any `v0` ALT transaction (`0x80`), non-allowlisted program, or invalid Ed25519 signature returns `HTTP 403` with `0` packets sent and `0` bytes staged.

### 4.2 Verified Staged Ingest (`src/chain/solana/staged-ingest.ts`)

Enabled only when `IQ_STAGED_CHUNK_DIR` is set to a non-empty local directory path.

- **On-disk layout:** `<IQ_STAGED_CHUNK_DIR>/<sessionPda>/<index>.tx` for `index` in `0 .. totalChunks - 1`.
- **Canonical pointer resolution (`Step a`):** Calls `getTransaction(srcSig)` once (`1` RPC call) and requires `meta.err === null` plus a finalized IQLabs `code_in` instruction (`user_inventory_code_in`, `user_inventory_code_in_for_free`, `db_code_in`, `db_instruction_code_in`, or `wallet_connection_code_in`) yielding `(sessionPda, totalChunks, writerPubkey, metadata)` with `1 <= totalChunks <= 100_000`.
- **Filesystem safety (`Step b`):** Resolves `sessionDir` and each `${i}.tx` under `resolve(stageDir)` with strict `startsWith(parent + sep)` containment checks, plus `lstat()` on every chunk file rejecting symlinks, non-regular files, empty files, and files `> 4096 B` (`MAX_TX_V1_SIZE`).
- **Cryptographic verification (`Step c`):** Parses raw `txv1` (`0x81`, `<= 4096 B`) or legacy (`<= 1232 B`) wire bytes, rejects `v0` (`0x80`) messages, verifies every required Ed25519 signature via `node:crypto`, enforces the `ALLOWED_PROGRAMS` set (`IQLABS_PROGRAM_ID` + `COMPUTE_BUDGET_PROGRAM_ID`), decodes the Anchor `post_chunk` discriminator `[209, 8, 101, 123, 165, 205, 108, 54]`, and checks exact equality for `feePayer === writerPubkey`, `userPubkey === writerPubkey`, `sessionPda === pointer.sessionPda`, and `index === i`.
- **On-chain inclusion confirmation (`Step d`):** Pages `getSignaturesForAddress(sessionPda, { limit: 1000 })` for at most `Math.ceil(totalChunks / 1000) + 2` pages, requiring `err === null` and `confirmationStatus === "confirmed" || "finalized"`. Immediately aborts if any chunk signature reports `err !== null`. Any signature still unconfirmed after the bounded `gSFA` window (or on `gSFA` RPC error) falls back automatically to batched `getSignatureStatuses` (`200` signatures/batch) before concluding unlanded.
- **Cleanup & observability (`Step e`):** Removes `<stageDir>/<sessionPda>` only after immutable media disk caching completes. Exposes live counters under `GET /health` -> `stagedIngest` (`enabled`, `attempts`, `verified`, `fallbacks`, `missingChunkFallbacks`, `rejectedTampered`, `rejectedMismatch`, `rejectedUnlanded`, `totalChunksVerified`, `totalSigAddressPages`, `totalStatusBatches`, `getTransactionChunkReads`) and `tpuRelay: { configured }`.

---

## 5. Code Surface

| File | Role |
|---|---|
| `src/chain/solana/staged-ingest.ts` | `tryReadVerifiedStagedMedia()`, `parseAndVerifyStagedChunkTx()`, `extractFinalizedSessionPointer()`, bounded `gSFA` + `getSignatureStatuses` confirmation, `getStagedIngestStats()` |
| `src/chain/solana/reader.ts` | `readStagedMedia()` wiring `staged-ingest.ts` into the Solana RPC retry/queue pool (`getTransaction`, `getSignaturesForAddress`, `getSignatureStatuses`) |
| `src/chain/solana/index.ts` | Re-exports `readStagedMedia`, `getStagedChunkDir`, `getStagedIngestStats`, `resetStagedIngestStats`, and staged types |
| `src/chain/wrappers.ts` | Exposes `readStagedMedia` on `buildSolanaWrapper()` |
| `src/routes/tpu.ts` | `createTpuRouter()`, `tpuRouter`, `parseTpuRelayUrl()`, `getTpuRelayUrl()`, `isTpuRelayConfigured()`, body-limit streaming, SSRF/redirect/timeout enforcement |
| `src/routes/media.ts` | Calls `chain.readStagedMedia(id, priority)` before `chain.readSingleRow` in `fetchMediaFromChain()`, cleans up staged directory after `setDiskCache` |
| `src/routes/table.ts` | Attaches `readStagedMedia` to `solanaMediaChain` so verified `/notify` background prewarm uses the staged fast-path |
| `src/routes/health.ts` | Exposes `stagedIngest` counters and `tpuRelay: { configured }` on `GET /health` |
| `src/routes/index.ts` | Exports TPU router and helpers |
| `src/server.ts` | Mounts `/tpu` router and adds `/tpu` to `SOLANA_ONLY` path routing |
| `src/site-hosts.ts` | Adds `/tpu` to `RESERVED_PATHS` for `.sol.site` host isolation |
| `tests/staged-ingest.test.ts` | Unit tests for `txv1`/legacy parsing, Ed25519 forgery, writer/session/index mismatch, symlink rejection, `gSFA` pagination, `getSignatureStatuses` fallback, and `err !== null` rejection |
| `tests/tpu-relay-proxy.test.ts` | Unit tests for `parseTpuRelayUrl` SSRF vectors, `501`/`415`/`400`/`413`/`502`/`504` status contracts, manual redirect rejection, upstream `403` forwarding, and CORS |

---

## 6. Verification Receipts

### 6.1 Local Unit, Typecheck & Build Suite

| Check | Command | Result |
|---|---|---|
| Unit & integration tests | `bun test` | `188 pass`, `0 fail`, `1,274 expect() calls` across `26` files |
| TypeScript check | `bunx tsc --noEmit` | `0` errors |
| Production bundle | `bun run build` | `Bundled 864 modules`, `dist/server.js` (`4.00 MB`) |

### 6.2 Surfpool End-to-End Proof (`0` Real SOL)

Verified end to end against a local Surfpool mainnet fork running the real IQLabs program (`9KLLchQVJpGkw4jPuUmnvqESdR7mtNCYr3qS4iQLabs`) with `txv1` (`0x81`) transactions (`91,331 B` faststart MP4, `35` chunks of `3,500 B`):

| Assertion | Measured Result |
|---|---|
| `POST /tpu/blast` upload via gateway | `35/35` chunks blasted and staged (`0` stream errors, CORS `*`, `0` real SOL spent) |
| `POST /table/:pda/notify` + verified prewarm | `HTTP 200` in `18.79 ms`; verified staged ingest completed in `947.45 ms` |
| Per-chunk `getTransaction` reads | **`0`** (`2` total `getTransaction` calls: `row_sig` + `src_sig` only) |
| Confirmation RPC calls | **`1`** `getSignaturesForAddress(sessionPda, { limit: 1000 })` call, `0` `getSignatureStatuses` batches |
| `GET /media/:sig` Range playback | Two `HTTP 206` slices reassembled to `91,331 B`, SHA-256 `76d1a88a9f2c1d777c24feeaa1feb558ee9abe00f4910764f3951d9096692b77` exact match, `0` extra RPC calls, stage dir cleaned up |
| Attack 1: Forged non-IQLabs transfer (`1111...1111`) | Blocked at `/tpu/blast` with `HTTP 403` (`NonAllowlistedProgram`, `0` sent, `0` staged) |
| Attack 2: Forged bad-signature IQLabs tx | Blocked at `/tpu/blast` with `HTTP 403` (`InvalidSignature`, `0` sent, `0` staged) |
| Attack 3: Unlanded spoofed staged chunk | Rejected (`rejectedUnlanded`), `HTTP 502`, zero cache poisoning on repeat requests |
| Attack 4: Disk byte-flip tamper on staged chunk | Rejected (`rejectedTampered`), automatic fallback to authentic on-chain read (`HTTP 200`, SHA-256 exact match, zero cache poisoning) |

---

## 7. Trade-Offs & Open Questions

1. **Transient string join during reassembly (`src/chain/solana/staged-ingest.ts`):** `chunks.join("")` concatenates decoded chunk strings in JS heap before returning to `routes/media.ts`. The stacked branch `feat/stream-to-disk-and-dedup` eliminates the post-decode binary buffer spike (`0.00 MiB` JS heap delta on `48 MiB`), and streaming chunk slices directly into the decoder would remove the transient `chunks.join("")` peak for `>100 MiB` files as well.
2. **Symlink hardening on `sessionDir`:** On this branch, `lstat()` validates every chunk file `0.tx..(N-1).tx` against symlinks while checking `sessionDir` via lexical prefix containment (`resolve`). `feat/stream-to-disk-and-dedup` adds an explicit `lstat(sessionDir)` directory/non-symlink check and replaces the local base58 regex with shared `isValidPublicKey`; if `feat/verified-staged-ingest` ships standalone without the stacked branch, cherry-picking that guard is a small isolated diff.
3. **Two-process deployment for `/tpu/blast`:** Enabling `IQ_TPU_RELAY_URL` requires operating a sidecar (`sol-quic-jet`) sharing `IQ_STAGED_CHUNK_DIR` on the same host/volume. Leaving both env vars unset keeps single-process gateway operation unchanged; running `vibestack-rust` embeds QUIC TPU in-process with zero sidecar.
4. **Remaining `O(N / 1000)` `gSFA` pagination:** For `9,527` chunks, `gSFA` reduces read-back RPC calls from `9,527` to `10` (a `99.9%` reduction) with zero contract changes. Reaching `1` RPC call for arbitrary `10 MB` to `10 GB+` files requires an on-chain session commitment in the IQLabs program (`iq-gateway#39`).
