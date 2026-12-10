# Stream-to-Disk Media Engine, RFC 9530 Digests, Passive HLS & SHA-256 Dedup

> **Scope:** Streaming 64 KiB base64 disk decoder (`IQ_MAX_MEDIA_MIB` up to `1024`), zero-copy `Bun.file().slice()` HTTP 206 streaming, RFC 9530 `Repr-Digest` / `Content-Digest` / `X-IQ-Digest` verifiability headers, passive HLS (`.m3u8` / `.ts`) allowlist, and SQLite content-addressed dedup (`GET /dedup/:sha256`).
>
> **Stack:** Builds cleanly on `feat/verified-staged-ingest` (which stacks on `feat/notify-media-prewarm` PR #48, `603dfa4`). Also hardens `staged-ingest.ts` with an explicit `lstat(sessionDir)` symlink check and shared `isValidPublicKey` / `cacheBaseDir` helpers.
>
> **Status:** Implemented, unit-tested (`200/200`), typechecked, built, and staged locally on `feat/stream-to-disk-and-dedup`. Zero breaking changes to existing `/media/:id` callers, legacy `.json` disk cache entries, or legacy single-column `content_dedup` SQLite databases.

---

## 1. Context & Problem Statement

Raising `iq-gateway` media limits to `100 MiB` (and toward `1 GiB` for long-form SolTube video) exposed three bottlenecks in the original in-memory media path:

1. **JS heap spikes on large media decode:** Capturing multi-megabyte data URLs with a regex, calling `Buffer.from(b64, "base64")`, caching full decoded buffers in RAM, and writing JSON strings to disk produced a **`+112 MiB` JS heap spike** on a `48 MiB` file. Concurrent cold reads risked OOM kills on small VPS instances.
2. **Duplicate inscription waste:** Re-uploading the same media asset inscribed identical bytes repeatedly because clients had no gateway lookup to check whether a verified SHA-256 already existed on chain.
3. **Range-request digest ambiguity:** Clients verifying media integrity (such as `@iqlabs/wayfinder`) need cryptographic digests over HTTP, but sending a full-representation `Content-Digest` on a partial `HTTP 206` byte slice violates RFC 9530 Section 3 and triggers false `digest_mismatch` failures.

This branch replaces in-memory media decoding with a constant-memory 64 KiB disk streaming pipeline, serves `> 8 MiB` files zero-copy straight from disk, aligns digest headers strictly with RFC 9530, adds passive HLS media types, and maintains a durable SQLite SHA-256 deduplication index.

---

## 2. Streaming Media & Dedup Pipeline

```mermaid
flowchart LR
    IN["Verified Row or Staged Chunks\ndata:{mime};base64,..."] --> HDR["Prefix Header Check\nFirst 4096 chars across chunks\nMIME allowlist + IQ_MAX_MEDIA_MIB"]
    HDR -->|"64 KiB aligned window\nB64_LUT strict check"| DEC["48 KiB Reusable Output Buffer\nIncremental SHA-256 Hasher\n0.00 MiB JS heap delta"]
    DEC -->|"Atomic .tmp -> rename"| DISK["Disk Cache\n{hash}.bin + {hash}.meta.json\nSQLite cache_entries"]
    DEC -->|"INSERT OR IGNORE\n(sha256, network)"| DEDUP["SQLite content_dedup\nGET /dedup/:sha256"]
    DISK -->|"<= 8 MiB"| RAM["RAM mediaCache LRU (16)\nSubarray slice"]
    DISK -->|"> 8 MiB\nZero-copy fd"| ZC["Bun.file(binPath).slice()\nHTTP 200 / 206 / 416\nRFC 9530 Repr-Digest"]
```

### Legacy Cache Migration & Eviction

- Existing `.json` data-URL disk cache entries are detected automatically by `readMediaDiskEntry()` and migrated transparently into `.bin` + `.meta.json` + `content_dedup` on first hit, unlinking the stale `.json` file after atomic commit.
- `removeEntry()` and LRU `pruneIfNeeded()` in `src/cache/store.ts` call `unlinkWithMeta()` so evicting a `.bin` file always cleans up its paired `.meta.json` sidecar.

---

## 3. Design Options Side by Side

No decision is forced here on purpose. Each subsystem documents the exact trade-offs of the shipped behavior alongside alternatives.

### 3.1 Media Decode & Storage Strategy

| Property | Previous Path (`main`) | Stream-to-Disk Engine (This Branch) |
|---|---|---|
| Header validation | Regex across full data-URL string | `DATA_URL_HEADER_RE` on first `4,096` chars only |
| Base64 decoding | Full-payload `Buffer.from(..., "base64")` | `64 KiB` (`65,536` chars) `B64_LUT` window -> `48 KiB` output buffer |
| Measured `48 MiB` decode JS heap delta | `+112 MiB` peak | **`0.00 MiB` JS heap delta** (`153.5 ms` decode) |
| On-disk format | Encoded base64 JSON blob (`.json`) | Raw decoded `.bin` + tiny `.meta.json` (`mime`, `byteLength`, `sha256`) |
| RAM caching rule | Cached full media buffers in RAM | Only `<= 8 MiB` (`INLINE_MEDIA_MAX_BYTES`) enters 16-entry RAM LRU; `> 8 MiB` streams zero-copy via `Bun.file().slice()` |
| Size cap (`IQ_MAX_MEDIA_MIB`) | Fixed `100 MiB` | Configurable `1` to `1024 MiB` (default `100 MiB`) |

### 3.2 RFC 9530 Digest Header Contract (`GET /media/:id`)

Per RFC 9530 Section 3, `Repr-Digest` describes the full underlying representation (valid on `200`, `206`, and `416`), whereas `Content-Digest` (and Wayfinder's `X-IQ-Digest`) describe the exact transmitted message body (emitted only on `200 OK` so zero-copy `206` byte-range streams never trigger false mismatches):

| HTTP Status | `Repr-Digest` | `Content-Digest` | `X-IQ-Digest` | Body Source |
|---|---|---|---|---|
| `200 OK` (full file) | `sha-256=:<b64>:` | `sha-256=:<b64>:` | `sha256=<64-hex>` | `media.bytes` (`<= 8 MiB`) or `Bun.file(binPath)` (`> 8 MiB`) |
| `206 Partial Content` | `sha-256=:<b64>:` | Omitted | Omitted | `media.bytes.subarray(...)` or `Bun.file(binPath).slice(start, end + 1)` |
| `416 Range Not Satisfiable` | `sha-256=:<b64>:` | Omitted | Omitted | Empty body + `Content-Range: bytes */<total>` |

All three statuses include:
- `Access-Control-Allow-Origin: *`
- `Access-Control-Expose-Headers: Content-Digest, Repr-Digest, X-IQ-Digest, Content-Range, Content-Length, Accept-Ranges`
- `Content-Security-Policy: default-src 'none'; sandbox`
- `X-Content-Type-Options: nosniff`
- `Accept-Ranges: bytes`

---

## 4. Passive HLS & SQLite Deduplication Contracts

### 4.1 Passive HLS Media Types (`GET /media/:id`)

`MEDIA_TYPES` in `src/cache/media-disk.ts` adds passive HTTP Live Streaming types alongside existing image, audio, and video MIME types:

- `application/vnd.apple.mpegurl` (`.m3u8` playlists)
- `video/mp2t` (`.ts` MPEG-TS media segments)

Security invariants:
- Served strictly as passive bytes under `Content-Security-Policy: default-src 'none'; sandbox` and `X-Content-Type-Options: nosniff`.
- Code-In `;name=...` parameters are validated on the short header prefix and **never** reflected in `Content-Disposition` or other response headers.
- The gateway never fetches external URLs embedded inside a row and performs zero server-side transcoding.

### 4.2 SQLite Dedup Index (`GET /dedup/:sha256`)

Table created idempotently inside `CACHE_DIR/cache.db`:

```sql
CREATE TABLE IF NOT EXISTS content_dedup (
  sha256 TEXT NOT NULL,
  network TEXT NOT NULL,
  tx_sig TEXT NOT NULL,
  mime TEXT NOT NULL,
  byte_length INTEGER NOT NULL,
  indexed_at INTEGER NOT NULL,
  PRIMARY KEY (sha256, network)
);
CREATE INDEX IF NOT EXISTS idx_content_dedup_network ON content_dedup(network);
CREATE INDEX IF NOT EXISTS idx_content_dedup_tx_sig ON content_dedup(tx_sig);
```

- **Schema migration:** `ensureDedupSchema()` detects legacy single-column `sha256 TEXT PRIMARY KEY` tables via `PRAGMA table_info(content_dedup)` and migrates them atomically inside `BEGIN IMMEDIATE ... COMMIT` to composite `PRIMARY KEY (sha256, network)`, preserving all existing rows (defaulting empty network values to `solana`) and recreating both indexes.
- **Population:** `streamMediaToDisk()` and `readMediaDiskEntry()` call `recordDedupEntry()` using `INSERT OR IGNORE`, so only chain-verified or cryptographically staged-verified media populates the index and the first canonical `tx_sig` per `(sha256, network)` stays immutable across duplicate uploads.
- **HTTP route (`src/routes/dedup.ts`):** Mounted at `/dedup`, reserved in `src/site-hosts.ts` (`/dedup`), and documented in `src/openapi.ts`.
  - `GET /dedup/:sha256` (optional `?network=<name>`):
    - `400 Bad Request` (`Cache-Control: no-store`) if `:sha256` is not 64 hex chars.
    - `404 Not Found` (`{ "found": false }`, `Cache-Control: no-store`) on cache miss.
    - `200 OK` (`Cache-Control: public, max-age=31536000, immutable`) returning `{ found: true, txSig, mime, byteLength, sha256, network, indexedAt }` (deterministic `ORDER BY indexed_at ASC, network ASC` when `?network=` is omitted).
- **Observability:** `GET /health` exposes `dedup: { entries, totalBytes }`.
- **HTTP 451 takedown purge contract:** `removeDedupEntriesForTx(txSig)` deletes blocked rows by transaction signature (exact match for Solana base58, case-insensitive `LOWER(tx_sig)` for EVM `0x` hashes) without affecting rows for the same `sha256` on other networks. Because `origin/main` does not yet include the HTTP 451 moderation table, that helper is ready for any moderation hook and is already wired end-to-end in `vibestack-next` (`registerModerationPurgeHook` + `getBlockedContent`) and `vibestack-rust` (`DELETE FROM content_dedup WHERE tx_sig = ?1`).

---

## 5. Code Surface

| File | Role |
|---|---|
| `src/cache/media-disk.ts` | `streamMediaToDisk()` (single string or unjoined chunk arrays), `decodeBase64Window()` 64 KiB streaming decoder, `readMediaDiskEntry()`, `hasMediaOnDisk()`, `getMediaDiskMeta()`, `MEDIA_TYPES` (incl. HLS), `IQ_MAX_MEDIA_MIB`, `formatContentDigest()`, `formatIqDigest()` |
| `src/cache/dedup-index.ts` | Composite `PRIMARY KEY (sha256, network)` `content_dedup` SQLite table, `ensureDedupSchema()` atomic migration, `recordDedupEntry()`, `lookupDedupEntry()`, `removeDedupEntriesForTx()`, `normalizeSha256Hex()`, `getDedupStats()` |
| `src/cache/disk.ts` | Exports `DEFAULT_NETWORK`, `cacheBaseDir()`, `ensureCacheDir()`, `hashKey()`, `storeKey()`, `chainOnKey()` for shared disk locking and `.bin` lookup |
| `src/cache/store.ts` | `unlinkWithMeta()` paired `.bin` + `.meta.json` cleanup in `removeEntry()` and `pruneIfNeeded()` |
| `src/cache/index.ts` | Re-exports media-disk and dedup-index APIs |
| `src/routes/media.ts` | Zero-copy `Bun.file().slice()` serving, `<= 8 MiB` RAM tiering, RFC 9530 `Repr-Digest` / `Content-Digest` / `X-IQ-Digest` headers, `streamMediaToDisk()` integration |
| `src/routes/dedup.ts` | `GET /dedup/:sha256[?network=...]` read-only deduplication route |
| `src/routes/health.ts` | Exposes `dedup` stats (`entries`, `totalBytes`) on `GET /health` |
| `src/routes/index.ts` | Exports `dedupRouter` |
| `src/routes/tpu.ts` | Shared `forwardUpstreamJson()` helper removing duplicated proxy logic across `/tpu/blast` and `/tpu/health` |
| `src/chain/solana/staged-ingest.ts` | Explicit `lstat(sessionDir)` directory/non-symlink guard, shared `isValidPublicKey`, and unjoined `chunks` passthrough into `streamMediaToDisk()` |
| `src/openapi.ts` | Documents `/dedup/{sha256}` in the OpenAPI schema |
| `src/server.ts` | Mounts `/dedup` router |
| `src/site-hosts.ts` | Adds `/dedup` to `RESERVED_PATHS` |
| `tests/stream-media-and-dedup.test.ts` | Tests 10 MiB streaming decode, RAM non-buffering (`> 8 MiB`), `HTTP 206`/`416`/`200` RFC 9530 headers, strict canonical base64 rejection, legacy `.json` migration, HLS MIME types, `IQ_MAX_MEDIA_MIB`, multi-network `(sha256, network)` dedup isolation + purge, and atomic legacy SQLite PK migration |
| `tests/media-prewarm.test.ts` | Updated prewarm assertions for `.bin` + `.meta.json` storage |
| `tests/staged-ingest.test.ts` | Adds symlinked `sessionDir` regression test plus multi-chunk non-4-char-aligned incremental streaming and JSON-envelope compatibility tests |

---

## 6. Verification Receipts

| Check | Command / Harness | Result |
|---|---|---|
| Unit & integration tests | `bun test` | `200 pass`, `0 fail`, `1,517 expect() calls` across `27` files |
| TypeScript check | `bunx tsc --noEmit` | `0` errors |
| Production bundle | `bun run build` | `Bundled 867 modules`, `dist/server.js` (`4.0 MB`) |
| `48 MiB` stream-to-disk benchmark | Local Bun heap measurement on `48 MiB` base64 data URL | `153.5 ms` decode, **`0.00 MiB` JS heap delta** (down from `+112 MiB` buffered decode) |

---

## 7. Trade-Offs & Open Questions

1. **Transient `chunks.join("")` peak on staged ingest (`src/chain/solana/staged-ingest.ts`, resolved):** `tryReadVerifiedStagedMedia()` now passes verified `chunks: readonly string[]` directly to `streamMediaToDisk()`, which scans headers across chunk boundaries and decodes arbitrary non-4-char-aligned seams in `64 KiB` aligned windows via `decodeBase64Window()` without allocating a concatenated full-file string (JSON-enveloped metadata rows still unwrap cleanly via `JSON.parse`).
2. **Dedup primary key scope (`src/cache/dedup-index.ts`, resolved):** `content_dedup` now uses composite `PRIMARY KEY (sha256, network)` with automatic atomic SQLite migration (`ensureDedupSchema()` via `BEGIN IMMEDIATE ... COMMIT`) from legacy `sha256 TEXT PRIMARY KEY` databases, deterministic network-less ordering (`ORDER BY indexed_at ASC, network ASC`), and per-`tx_sig` purge via `removeDedupEntriesForTx()` so Solana and EVM (`robinhood`, `monad`, etc.) share one DB without colliding.
3. **HTTP 451 moderation purge integration:** `origin/main` has no 451 moderation table yet, so `removeDedupEntriesForTx()` is exposed and tested in `src/cache/dedup-index.ts` ready to wire into any future moderation callback (already wired end-to-end in `vibestack-next` and `vibestack-rust`).
4. **Compact media codecs (`z85`, `base128`):** This branch stays strictly on standard `base64` data URLs to keep the PR diff small and reviewable. Compact `z85` (`+25%`) and `base128` (`+14.29%`) streaming decoders live in PR #47 on `main` and are already unified in `vibestack-next` and `vibestack-rust`.
