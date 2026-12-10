import { Hono, type Context } from "hono";
import { streamSSE } from "hono/streaming";
import { PublicKey } from "@solana/web3.js";
import { BorshAccountsCoder } from "@coral-xyz/anchor";
import { createHash } from "node:crypto";
import iqlabs from "@iqlabs-official/solana-sdk";
import { fetchSignatureIndex, readRowsBySignatures, fetchRecentSignatures, readMultipleRows, readSingleRow, readStagedMedia, readOuterNotifyTx, getTableMetaCached } from "../chain/solana";
import { withSolanaRpc } from "../chain/solana/rpc-pool";
import { MemoryCache, TTL, getDiskCache, setDiskCache, deleteDiskCache, deduped } from "../cache";
import { ingestRow } from "../cache/catalog-ingest";
import { invalidateUserAssets } from "./user";
import { prewarmMedia, type MediaChain } from "./media";
import { sseHub } from "./sse-hub";
import { isValidPublicKey, isValidSolanaSignature, isFreshParam, readJsonBodyWithLimit } from "../utils";
import { evaluateNotifyProof } from "../verified/ingest";

export const tableRouter = new Hono();

// Cache entry shape:
//   `json` is the pre-serialized response body — reused for ETag generation
//   and HTTP responses without re-stringifying on every hit.
//   `rows` is populated for /rows head pages (with `nextCursor` and
//   `lastTimestamp`, letting backgroundRefresh do timestamp-gated incremental
//   updates and letting in-place rebuilds (refresh, /notify) keep the
//   scan-derived paging cursor) and for /threads entries (flat note rows,
//   letting /notify prepend a fresh note and re-group without a chain fetch).
//   /thread, /rows pagination (`before=...`), and disk-cache migrations leave
//   them undefined; backgroundRefresh and /notify skip those entries.
type Row = Record<string, unknown>;
interface RowsCacheEntry {
  json: string;
  rows?: Row[];
  nextCursor?: string | null;
  lastTimestamp?: number;
}

const rowsCache = new MemoryCache<RowsCacheEntry>(500);
const indexCache = new MemoryCache<string>(50);
const sliceCache = new MemoryCache<string>(2000);

// Inflight dedup: concurrent requests for the same operation share one Promise.
// The Map is shared by /rows, /thread, /index, /slice, and background refresh.
// Route prefixes keep different work shapes from colliding.
const inflight = new Map<string, Promise<unknown>>();
const threadReads = new Map<string, object>();

// Invalidate all cached singular /:feedPda/thread/:threadPda entries referencing tablePda
// (as either feedPda or threadPda) and cancel any in-flight pre-notify reads.
function invalidateThreads(tablePda: string): void {
  for (const key of new Set([...rowsCache.keys(), ...threadReads.keys()])) {
    if (!key.startsWith("thread:")) continue;
    try {
      const [feedPda, threadPda] = JSON.parse(key.slice(7)) as string[];
      if (feedPda !== tablePda && threadPda !== tablePda) continue;
    } catch {
      continue;
    }
    rowsCache.delete(key);
    lastRefresh.delete(key);
    inflight.delete(key);
    threadReads.delete(key);
  }
}

function cacheKey(...parts: string[]): string {
  return createHash("sha256").update(parts.join(":")).digest("hex").slice(0, 24);
}

function rowsInflightKey(kind: "fetch" | "refresh", key: string): string {
  return `rows:${kind}:${key}`;
}

/** Weak ETag derived from the cached JSON body. Stable across cache hits
 *  (doesn't depend on the `cached` envelope flag). */
function etagFor(json: string): string {
  return `W/"${createHash("sha256").update(json).digest("hex").slice(0, 16)}"`;
}

/** 304 on If-None-Match, otherwise set the ETag header and return the body.
 *  Used by any endpoint that wants conditional GET on its JSON response. */
function respondWithEtag(c: Context, body: Record<string, unknown>, etag: string): Response {
  if (c.req.header("if-none-match") === etag) {
    return new Response(null, { status: 304, headers: { ETag: etag } });
  }
  c.header("ETag", etag);
  return c.json(body);
}

// ─── Throttled background refresh ────────────────────────────────────────────
// Only allow one background refresh per key per interval.
// Prevents thundering herd when many clients poll the same head page.

const lastRefresh = new Map<string, number>();
const REFRESH_INTERVAL = 30_000; // Min 30s between background refreshes per key

function shouldRefresh(key: string): boolean {
  const now = Date.now();
  const last = lastRefresh.get(key) || 0;
  if (now - last < REFRESH_INTERVAL) return false;
  lastRefresh.set(key, now);
  return true;
}

// Periodic cleanup of stale refresh timestamps (every 5 min)
setInterval(() => {
  const cutoff = Date.now() - REFRESH_INTERVAL * 4;
  for (const [k, t] of lastRefresh) {
    if (t < cutoff) lastRefresh.delete(k);
  }
}, 5 * 60 * 1000);

// ─── /table/:tablePda/rows ───────────────────────────────────────────────────

interface SignatureCatchup {
  signatures: string[];
  overlapFound: boolean;
}

const SIGNATURE_PAGE_LIMIT = 1000;
const MAX_BACKGROUND_SIG_PAGES = 3;

// Page through getSignaturesForAddress until we either:
//   - find `knownNewestSig` in a page (overlap → return only sigs above it)
//   - hit the bounded catch-up limit or end of history
// Cold-cache case (knownNewestSig=null): just return the first page.
async function fetchSigsUntilOverlap(
  tablePda: string,
  knownNewestSig: string | null,
): Promise<SignatureCatchup> {
  if (!knownNewestSig) {
    return {
      signatures: await fetchRecentSignatures(tablePda, SIGNATURE_PAGE_LIMIT),
      overlapFound: true,
    };
  }

  const collected: string[] = [];
  let before: string | undefined;

  for (let pageNo = 0; pageNo < MAX_BACKGROUND_SIG_PAGES; pageNo++) {
    const page = await fetchRecentSignatures(tablePda, SIGNATURE_PAGE_LIMIT, before);
    if (page.length === 0) return { signatures: collected, overlapFound: false };

    const idx = page.indexOf(knownNewestSig);
    if (idx >= 0) {
      return { signatures: [...collected, ...page.slice(0, idx)], overlapFound: true };
    }

    collected.push(...page);
    if (page.length < SIGNATURE_PAGE_LIMIT) {
      return { signatures: collected, overlapFound: false };
    }
    before = page[page.length - 1];
  }

  return { signatures: collected, overlapFound: false };
}

// `nextCursor` is derived by the caller from its signature scan, never from
// counting decoded rows: failed txs and non-row sigs (table creation, rejected
// decodes) drop out of `rows`, so a count-based cursor would report
// end-of-history on any page with a bad sig and paging clients would silently
// skip everything older.
function buildRowsResponse(tablePda: string, rows: Record<string, unknown>[], limit: number, before: string | undefined, nextCursor: string | null) {
  const pageRows = rows.slice(0, limit);
  return {
    tablePda,
    rows: pageRows,
    count: pageRows.length,
    limit,
    before: before || null,
    nextCursor,
  };
}

/** Continuation cursor for a head page rebuilt in place (/notify prepend,
 *  backgroundRefresh), paths that have no signature scan of their own.
 *  A full page makes its last visible row the continuation point: everything
 *  at or above it has been scanned. A short page dropped nothing, so the
 *  cursor from the entry's original scan still holds.
 *
 *  Metadata-only and non-JSON-data rows carry their tx sig under `signature`,
 *  not `__txSignature` (formatRow in chain/solana/reader.ts), and the
 *  sig-order sort pins them to the page bottom, so fall back through
 *  `signature`, then the stored cursor, before concluding end-of-history.
 *  Never null a valid scan cursor because of a decoded-row shape. */
function updateHeadCursor(entry: RowsCacheEntry, limit: number): string | null {
  const rows = entry.rows ?? [];
  if (rows.length === limit) {
    const last = rows[rows.length - 1] as { __txSignature?: string; signature?: string };
    entry.nextCursor = last.__txSignature ?? last.signature ?? entry.nextCursor ?? null;
  }
  return entry.nextCursor ?? null;
}

/** Rebuild a cache entry from a serialized /rows body (disk promote, stale
 *  fallback). Head pages keep `rows` and the scan-derived `nextCursor` so
 *  in-place rebuilds work; lastTimestamp stays undefined and gets stamped on
 *  the first refresh pass. */
function entryFromJson(json: string, isHead: boolean): RowsCacheEntry {
  if (!isHead) return { json };
  const body = JSON.parse(json) as { rows?: Row[]; nextCursor?: string | null };
  return { json, rows: body.rows ?? [], nextCursor: body.nextCursor ?? null };
}

function rowSigOf(row: Row): string | undefined {
  const r = row as { __txSignature?: string; signature?: string };
  return r.__txSignature ?? r.signature;
}

interface CompactRowsDiskV2 {
  v: 2;
  tablePda: string;
  limit: number;
  before: string | null;
  nextCursor: string | null;
  sigs: string[];
}

function serializeRowsForDisk(
  tablePda: string,
  rows: Row[],
  limit: number,
  before: string | undefined,
  nextCursor: string | null,
): string {
  const sigs = rows.map(rowSigOf).filter((s): s is string => typeof s === "string" && s.length > 0);
  // Write compact v2 signature-ref format when every row has a signature; otherwise fallback to v1.
  if (sigs.length === rows.length && sigs.length > 0) {
    const compact: CompactRowsDiskV2 = {
      v: 2,
      tablePda,
      limit,
      before: before || null,
      nextCursor,
      sigs,
    };
    return JSON.stringify(compact);
  }
  return JSON.stringify(buildRowsResponse(tablePda, rows, limit, before, nextCursor));
}

async function hydrateRowsFromDisk(rawText: string, isHead: boolean): Promise<RowsCacheEntry | null> {
  const parsed = JSON.parse(rawText) as Partial<CompactRowsDiskV2> & { rows?: Row[]; nextCursor?: string | null };
  if (parsed.v === 2 && Array.isArray(parsed.sigs) && typeof parsed.tablePda === "string" && typeof parsed.limit === "number") {
    const rows = await resolveRowsFromSignatures(parsed.sigs);
    const json = JSON.stringify(
      buildRowsResponse(parsed.tablePda, rows, parsed.limit, parsed.before ?? undefined, parsed.nextCursor ?? null),
    );
    return isHead ? { json, rows, nextCursor: parsed.nextCursor ?? null } : { json };
  }
  const entry = entryFromJson(rawText, isHead);
  // Seed per-row cache for legacy v1 disk pages so subsequent v2 compact writes remain lossless.
  if (Array.isArray(parsed.rows)) {
    for (const r of parsed.rows) {
      const sig = rowSigOf(r);
      if (!sig) continue;
      const rk = cacheKey("row", sig);
      if (!sliceCache.get(rk)) {
        const rj = JSON.stringify(r);
        sliceCache.set(rk, rj, SLICE_ROW_TTL);
        setDiskCache("meta", rk, rj).catch(() => {});
      }
    }
  }
  return entry;
}

const HEAD_TTL = 60_000; // 60s memory TTL for head page
const SLICE_ROW_TTL = 24 * 60 * 60 * 1000; // 24h — on-chain rows are immutable

/**
 * Given a signature list, return the corresponding rows in signature order.
 * Checks memory cache → disk cache → RPC, fills each tier going back, and
 * records null-rows (non-row sigs like table creation) so we don't refetch.
 * Shared by /rows and /thread so the per-sig cache works across both.
 */
async function resolveRowsFromSignatures(signatures: string[]): Promise<Record<string, unknown>[]> {
  const rows: Record<string, unknown>[] = [];
  const uncached: string[] = [];

  for (const sig of signatures) {
    const rowKey = cacheKey("row", sig);
    const mem = sliceCache.get(rowKey);
    if (mem) {
      if (mem !== "null") rows.push(JSON.parse(mem));
      continue;
    }
    const disk = await getDiskCache("meta", rowKey);
    if (disk) {
      const json = disk.toString("utf8");
      sliceCache.set(rowKey, json, SLICE_ROW_TTL);
      if (json !== "null") rows.push(JSON.parse(json));
      continue;
    }
    uncached.push(sig);
  }

  if (uncached.length > 0) {
    const fetched = await readMultipleRows(uncached);
    for (const sig of uncached) {
      // 3-state cache admission: only negative-cache when sig is explicitly mapped to null
      // (confirmed missing/failed). Omitted sig means transient RPC error -> never pin "null".
      if (!fetched.has(sig)) continue;
      const row = fetched.get(sig) ?? null;
      const rowKey = cacheKey("row", sig);
      if (row) {
        const txSig = (row as { __txSignature?: string }).__txSignature || sig;
        const rowJson = JSON.stringify(row);
        const rk = cacheKey("row", txSig);
        sliceCache.set(rk, rowJson, SLICE_ROW_TTL);
        setDiskCache("meta", rk, rowJson).catch(() => {});
        rows.push(row);
      } else {
        sliceCache.set(rowKey, "null", SLICE_ROW_TTL);
      }
    }
  }

  const sigOrder = new Map(signatures.map((s, i) => [s, i]));
  rows.sort((a, b) => {
    const aIdx = sigOrder.get((a as { __txSignature?: string }).__txSignature || "") ?? 999;
    const bIdx = sigOrder.get((b as { __txSignature?: string }).__txSignature || "") ?? 999;
    return aIdx - bIdx;
  });
  return rows;
}

// Cold path: full fetch (sigs + rows). Used on cache miss and on disk-cache
// hits that need to be re-promoted to memory. Returns the entry so callers
// can respond immediately without re-reading the cache.
// Fire-and-forget catalog ingest for a freshly-loaded batch of rows. Used by
// both the cold-fetch path and the disk-cache promote path so the FTS5 index
// catches up with whatever the cache layer just learned.
function lazyIngestRows(tablePda: string, rows: Row[]): void {
  if (rows.length === 0) return;
  void (async () => {
    try {
      const meta = await getTableMetaCached(tablePda);
      const tableLabel = meta?.name ?? tablePda;
      for (const row of rows) {
        const sig = (row as { __txSignature?: string }).__txSignature;
        if (!sig) continue;
        await ingestRow({ row: row as Record<string, unknown>, sig, dbrootLabel: "", tableLabel });
      }
    } catch (e) {
      console.warn("[catalog] lazy ingest failed:", e instanceof Error ? e.message : e);
    }
  })();
}

async function fetchRowsCold(
  tablePda: string,
  key: string,
  limit: number,
  before: string | undefined,
  ttl: number,
): Promise<RowsCacheEntry> {
  const signatures = await fetchRecentSignatures(tablePda, limit, before);
  const rows = await resolveRowsFromSignatures(signatures);
  // A full signature page means the scan wasn't exhausted; continue from the
  // last sig examined, even when some of its txs decoded to no row.
  const nextCursor = signatures.length === limit ? signatures[signatures.length - 1] : null;
  const json = JSON.stringify(buildRowsResponse(tablePda, rows, limit, before, nextCursor));
  // Only head-page entries carry rows/nextCursor/lastTimestamp; paginated
  // requests are immutable and don't need background refresh.
  const entry: RowsCacheEntry = before
    ? { json }
    : { json, rows, nextCursor, lastTimestamp: await fetchLastTimestamp(tablePda) };
  rowsCache.set(key, entry, ttl);
  // A successful chain read starts the refresh window too. Otherwise the
  // first cache hit immediately repeats the scan we just completed.
  if (!before) lastRefresh.set(key, Date.now());
  if (rows.length > 0) {
    const diskPayload = serializeRowsForDisk(tablePda, rows, limit, before, nextCursor);
    setDiskCache("rows", key, diskPayload).catch(() => {});
  }
  console.log(`[rows] ${tablePda.slice(0,8)} sigs=${signatures.length} rows=${rows.length}`);

  // Lazy catalog ingest: cold fetches mean these rows weren't in our search
  // index yet. Stamp them now so future searches find them without us
  // having to walk every row at boot.
  lazyIngestRows(tablePda, rows);

  return entry;
}

async function fetchLastTimestamp(tablePda: string): Promise<number> {
  const meta = await getTableMetaCached(tablePda);
  return meta?.lastTimestamp ?? 0;
}

// Background refresh — runs out-of-band when shouldRefresh() passes (every 30s).
//
// Cheap path: meta cache hit (5min TTL) → 0 RPC if last_timestamp unchanged.
// We use the cached meta because /notify already handles the hot path:
// in-app writers POST /notify after a commit, prepending rows directly. This
// refresh is the safety net for external writers (CLI/bots) that bypass
// /notify — at worst they're visible after meta cache expires (~5min).
//
// Entries from disk-cache (or any pre-upgrade caches) land here with
// `lastTimestamp` undefined. That falls through the "different" branch
// naturally: first run fetches sigs, finds no truly-new ones, and stamps
// lastTimestamp. From there it behaves like any other entry.
async function backgroundRefresh(
  tablePda: string,
  key: string,
  limit: number,
  ttl: number,
): Promise<void> {
  const entry = rowsCache.get(key);
  if (!entry || !entry.rows) return;

  // Feed anchors are signature anchors with no Table account, so meta is null
  // for them. They still need the catch-up scan: without it a feed head page
  // that misses /notify stays stale forever (the disk cache re-seeds memory
  // with the same pre-refresh page on every promote). No meta just means no
  // cheap timestamp gate, so fall through to the signature overlap scan.
  const meta = await getTableMetaCached(tablePda);
  if (meta && meta.lastTimestamp === entry.lastTimestamp) return;

  const newestSig = entry.rows[0]?.__txSignature as string | undefined;
  const { signatures: newSigs, overlapFound } = await fetchSigsUntilOverlap(tablePda, newestSig ?? null);

  if (newSigs.length === 0) {
    // Overlap at index 0 means the cache already has the newest indexed sig
    // (common after /notify). No overlap means likely RPC indexing lag, so
    // hold off stamping lastTimestamp and retry on the next refresh.
    if (overlapFound && meta) {
      entry.lastTimestamp = meta.lastTimestamp;
      rowsCache.set(key, entry, ttl);
    }
    return;
  }

  const existing = new Set(entry.rows.map(r => (r as { __txSignature?: string }).__txSignature));
  const trulyNew = newSigs.filter(s => !existing.has(s)).slice(0, limit);

  if (trulyNew.length === 0) {
    // Either /notify already prepended these, or we just migrated an entry
    // whose rows already covered current chain state. Only stamp when the
    // indexed sig list actually overlapped the cache.
    if (overlapFound && meta) {
      entry.lastTimestamp = meta.lastTimestamp;
      rowsCache.set(key, entry, ttl);
    }
    return;
  }

  const newRowsMap = await readMultipleRows(trulyNew);
  const newRows: Row[] = [];
  for (const sig of trulyNew) {
    const row = newRowsMap.get(sig);
    if (row) {
      newRows.push(row);
      const rowJson = JSON.stringify(row);
      const rk = cacheKey("row", sig);
      sliceCache.set(rk, rowJson, SLICE_ROW_TTL);
      setDiskCache("meta", rk, rowJson).catch(() => {});
    }
  }

  if (newRows.length === 0) return;

  entry.rows = [...newRows, ...entry.rows].slice(0, limit);
  if (overlapFound && meta) entry.lastTimestamp = meta.lastTimestamp;
  const nextCur = updateHeadCursor(entry, limit);
  entry.json = JSON.stringify(buildRowsResponse(tablePda, entry.rows, limit, undefined, nextCur));
  rowsCache.set(key, entry, ttl);
  setDiskCache("rows", key, serializeRowsForDisk(tablePda, entry.rows, limit, undefined, nextCur)).catch(() => {});
  console.log(`[rows:bg] ${tablePda.slice(0,8)} +${newRows.length} rows`);
}

// Head page catch-up, out of band and throttled to one pass per 30s per key.
function refreshHead(tablePda: string, key: string, limit: number, ttl: number): void {
  if (!shouldRefresh(key)) return;
  deduped(inflight, rowsInflightKey("refresh", key), () => backgroundRefresh(tablePda, key, limit, ttl)).catch(() => {});
}

tableRouter.get("/:tablePda/rows", async (c) => {
  const tablePda = c.req.param("tablePda");
  const limit = Math.min(Number(c.req.query("limit")) || 50, 100);
  const before = c.req.query("before") || undefined;
  const kindFilter = c.req.query("kind")?.trim() || undefined;
  const fresh = isFreshParam(c.req.query("fresh"));

  if (!isValidPublicKey(tablePda)) {
    return c.json({ error: "invalid table PDA" }, 400);
  }

  const filterRowsPayload = (rawJson: string, cached: boolean) => {
    const parsed = JSON.parse(rawJson) as Record<string, unknown>;
    if (!kindFilter) return { ...parsed, cached };
    const rows = Array.isArray(parsed.rows)
      ? parsed.rows.filter((r) => r && typeof r === "object" && (r as Record<string, unknown>).kind === kindFilter)
      : [];
    return { ...parsed, kind: kindFilter, rows, count: rows.length, cached };
  };

  const key = cacheKey(tablePda, String(limit), before || "");
  const isHead = !before;
  const ttl = isHead ? HEAD_TTL : TTL.ROWS;

  if (!fresh) {
    // Memory cache hit
    const mem = rowsCache.get(key);
    if (mem) {
      if (isHead) refreshHead(tablePda, key, limit, ttl);
      const body = filterRowsPayload(mem.json, true);
      return respondWithEtag(c, body, etagFor(kindFilter ? JSON.stringify(body) : mem.json));
    }

    // Disk cache hit - promote to memory, then serve.
    const disk = await getDiskCache("rows", key);
    if (disk) {
      const entry = await hydrateRowsFromDisk(disk.toString("utf8"), isHead).catch(() => null);
      if (entry) {
        rowsCache.set(key, entry, ttl);
        if (isHead && entry.rows) lazyIngestRows(tablePda, entry.rows);
        // A client polling at or past the memory TTL only ever lands here, so
        // the promoted page must catch up too or it never sees a new row.
        if (isHead) refreshHead(tablePda, key, limit, ttl);
        const body = filterRowsPayload(entry.json, true);
        return respondWithEtag(c, body, etagFor(kindFilter ? JSON.stringify(body) : entry.json));
      }
    }
  }

  try {
    const entry = await deduped(inflight, rowsInflightKey("fetch", key), () => fetchRowsCold(tablePda, key, limit, before, ttl));
    const body = filterRowsPayload(entry.json, false);
    return respondWithEtag(c, body, etagFor(kindFilter ? JSON.stringify(body) : entry.json));
  } catch (e) {
    const message = e instanceof Error ? e.message : "unknown error";
    if (message.includes("not found") || message.includes("Invalid public key")) {
      return c.json({ error: "table not found", tablePda }, 404);
    }
    // An explicitly fresh read must not conceal an RPC failure as success.
    // Leave the disk copy intact for ordinary offline/cache-tolerant reads.
    if (fresh) {
      console.warn(`[table] fresh read failed for ${tablePda}:`, message);
      return c.json({ error: "fresh table read unavailable", tablePda }, 503);
    }
    // Serve stale disk cache on RPC failure instead of 500
    const stale = await getDiskCache("rows", key);
    if (stale) {
      const entry = await hydrateRowsFromDisk(stale.toString("utf8"), isHead).catch(() => null);
      if (entry) {
        rowsCache.set(key, entry, ttl);
        console.warn(`[table] RPC failed for ${tablePda}, serving stale cache`);
        const body = filterRowsPayload(entry.json, true);
        return respondWithEtag(c, body, etagFor(kindFilter ? JSON.stringify(body) : entry.json));
      }
    }
    console.error(`[table] failed to read ${tablePda}:`, message);
    return c.json({ error: "failed to read table" }, 500);
  }
});

// ─── /table/:tablePda/subscribe (SSE) ────────────────────────────────────────
// Live stream of new rows for a table PDA. When /notify fires for the same
// PDA, every open subscriber receives an SSE event. Clients listen via the
// browser-native EventSource API and `refresh()` on each message — replaces
// the client-side polling loop in thread/board views.

/** Publish a new row to every open SSE stream for this PDA. Silent on failure
 *  (a dead stream shouldn't break /notify for others). */
function publishToSubscribers(tablePda: string, row: Record<string, unknown>): void {
  sseHub.publish(`sol:${tablePda}`, "row", JSON.stringify({ row }));
}

tableRouter.get("/:tablePda/subscribe", (c) => {
  const tablePda = c.req.param("tablePda");
  if (!isValidPublicKey(tablePda)) return c.json({ error: "invalid table PDA" }, 400);

  const topic = `sol:${tablePda}`;
  if (!sseHub.canAccept(topic)) {
    return c.json({ error: "too many active SSE streams" }, 503);
  }

  return streamSSE(c, async (stream) => {
    if (!sseHub.add(topic, stream)) {
      await stream.writeSSE({ event: "error", data: JSON.stringify({ error: "too many active SSE streams" }) });
      return;
    }

    await stream.writeSSE({ event: "hello", data: JSON.stringify({ tablePda }) });
    try {
      // Heartbeat every 30s keeps proxies from dropping idle streams. Loop
      // exits when the client disconnects (stream.aborted flips true).
      while (!stream.aborted) {
        await stream.sleep(30_000);
        if (stream.aborted) break;
        await stream.writeSSE({ event: "ping", data: "{}" });
      }
    } finally {
      sseHub.remove(topic, stream);
    }
  });
});

// ─── /table/:feedPda/thread/:threadPda ───────────────────────────────────────
// One call returns {op, replies, totalReplies} — moves iq-chan's OP-picker
// logic server-side so the client makes a single request instead of two.
// feedPda is the board-scoped feed table; threadPda is the thread's own table.

/**
 * Pick the canonical OP out of a candidate list. Mirrors iq-chan's isMoreLikelyOp:
 * prefer rows with non-empty `sub` (OPs have a subject, reply-bumps hardcode ""),
 * tiebreak by earliest time (OP is posted before its replies).
 */
function pickOp<T extends { sub?: unknown; time?: unknown; threadSeed?: unknown }>(
  candidates: T[],
): T | undefined {
  return candidates.reduce<T | undefined>((best, r) => {
    if (!r.threadSeed) return best;
    if (!best) return r;
    const bHasSub = !!best.sub;
    const rHasSub = !!r.sub;
    if (rHasSub !== bHasSub) return rHasSub ? r : best;
    return (r.time as number ?? 0) < (best.time as number ?? 0) ? r : best;
  }, undefined);
}

tableRouter.get("/:feedPda/thread/:threadPda", async (c) => {
  const feedPda = c.req.param("feedPda");
  const threadPda = c.req.param("threadPda");
  const replyLimit = Math.min(Number(c.req.query("replyLimit")) || 100, 500);
  const feedScan = Math.min(Number(c.req.query("feedScan")) || 100, 500);

  if (!isValidPublicKey(feedPda) || !isValidPublicKey(threadPda)) {
    return c.json({ error: "invalid PDA" }, 400);
  }

  const key = `thread:${JSON.stringify([feedPda, threadPda, replyLimit, feedScan])}`;

  // /thread entries skip background incremental refresh (two PDAs, composite
  // shape). They get a vanilla 60s memory TTL with an in-flight guard so a read
  // started before /notify cannot repopulate stale cache afterward.
  async function fetchThread(): Promise<RowsCacheEntry> {
    const read = {};
    threadReads.set(key, read);
    try {
      const [feedSigs, threadSigs] = await Promise.all([
        fetchRecentSignatures(feedPda, feedScan),
        fetchRecentSignatures(threadPda, replyLimit),
      ]);
      const [feedRows, threadRows] = await Promise.all([
        resolveRowsFromSignatures(feedSigs),
        resolveRowsFromSignatures(threadSigs),
      ]);
      const threadPosts = threadRows.filter(
        (row): row is Record<string, unknown> & { time: number } =>
          typeof row.time === "number" && Number.isFinite(row.time),
      );

      const feedForThread = feedRows.filter(
        (r) => (r as { threadPda?: string }).threadPda === threadPda,
      );
      const op = pickOp(feedForThread as Array<Record<string, unknown>>)
        ?? pickOp(threadPosts)
        ?? null;

      const opSig = (op as { __txSignature?: string } | null)?.__txSignature;
      const replies = threadPosts
        .filter((row) => row.__txSignature !== opSig)
        .sort((a, b) => a.time - b.time);

      const json = JSON.stringify({
        threadPda,
        feedPda,
        op,
        replies,
        totalReplies: replies.length,
      });
      const entry: RowsCacheEntry = { json };
      if (threadReads.get(key) === read) {
        rowsCache.set(key, entry, HEAD_TTL);
        lastRefresh.set(key, Date.now());
      }
      console.log(`[thread] ${threadPda.slice(0, 8)} op=${!!op} replies=${replies.length}`);
      return entry;
    } finally {
      if (threadReads.get(key) === read) threadReads.delete(key);
    }
  }

  const mem = rowsCache.get(key);
  if (mem) {
    if (shouldRefresh(key)) deduped(inflight, key, fetchThread).catch(() => {});
    return respondWithEtag(c, { ...JSON.parse(mem.json), cached: true }, etagFor(mem.json));
  }

  try {
    const entry = await deduped(inflight, key, fetchThread);
    return respondWithEtag(c, { ...JSON.parse(entry.json), cached: false }, etagFor(entry.json));
  } catch (e) {
    const message = e instanceof Error ? e.message : "unknown error";
    console.error(`[thread] failed for ${threadPda}:`, message);
    return c.json({ error: "failed to read thread" }, 500);
  }
});

// ─── /table/:tablePda/threads ────────────────────────────────────────────────
// AgentNet reviews model (GH #101): a comment section is ONE table, and a reply
// is an ordinary row carrying meta.parentId = id of the row it answers. This
// returns the whole section grouped into threads in one call, so mobile / vscode
// / cli render instead of each re-deriving the tree from a flat list. Mirrors
// core threadReplies (AgentNet packages/core notes.ts): 2-level render cap (every
// descendant flattens under its top-level ancestor, keeping parentAuthor for an
// @author ref), orphan parentId → top-level, cycle-safe. Distinct from
// /:feedPda/thread/:threadPda above, which is iq-chan's two-table + `sub` model.

type NoteRow = Record<string, unknown> & { id?: string; author?: string; timestamp?: number };

// parentId lives inside the note's `meta` (no top-level column — see AgentNet
// seed.ts REVIEW_COLUMNS). `meta` may arrive as an object or a JSON string; a
// row with malformed meta just reads as top-level rather than failing the call.
function noteParentId(row: NoteRow): string | undefined {
  if (typeof row.parentId === "string") return row.parentId;
  const meta = row.meta;
  const obj =
    meta && typeof meta === "object"
      ? (meta as Record<string, unknown>)
      : typeof meta === "string"
        ? tryParseObject(meta)
        : undefined;
  const parentId = obj?.parentId;
  return typeof parentId === "string" ? parentId : undefined;
}

function tryParseObject(s: string): Record<string, unknown> | undefined {
  try {
    const v = JSON.parse(s);
    return v && typeof v === "object" ? (v as Record<string, unknown>) : undefined;
  } catch {
    return undefined;
  }
}

interface Thread {
  op: NoteRow;
  replies: NoteRow[];
  totalReplies: number;
}

// Group flat rows into threads by parentId. Same rules as core threadReplies so
// the server result and the client fallback agree. Top-level order follows input
// order (newest-first from the signature scan); replies sort oldest-first.
function groupThreads(rows: NoteRow[]): Thread[] {
  const byId = new Map<string, NoteRow>();
  for (const r of rows) if (typeof r.id === "string") byId.set(r.id, r);

  const rootOf = (n: NoteRow): NoteRow => {
    let cur = n;
    for (let hops = 0; hops < byId.size; hops++) {
      const pid = noteParentId(cur);
      const parent = pid ? byId.get(pid) : undefined;
      if (!parent) return cur; // no/orphan parent → top-level
      cur = parent;
    }
    return cur; // cycle guard: bounded by row count
  };

  const nodes = new Map<string, Thread>();
  const order: string[] = [];
  const ensure = (op: NoteRow): Thread => {
    const id = op.id as string;
    let node = nodes.get(id);
    if (!node) {
      node = { op, replies: [], totalReplies: 0 };
      nodes.set(id, node);
      order.push(id);
    }
    return node;
  };

  for (const n of rows) {
    if (typeof n.id !== "string") continue;
    const root = rootOf(n);
    if (root.id === n.id) {
      ensure(n);
    } else {
      const pid = noteParentId(n);
      const parentAuthor = pid ? byId.get(pid)?.author : undefined;
      ensure(root).replies.push({ ...n, parentAuthor });
    }
  }

  for (const node of nodes.values()) {
    node.replies.sort((a, b) => (a.timestamp ?? 0) - (b.timestamp ?? 0));
    node.totalReplies = node.replies.length;
  }
  return order.map((id) => nodes.get(id)!);
}

tableRouter.get("/:tablePda/threads", async (c) => {
  const tablePda = c.req.param("tablePda");
  const limit = Math.min(Number(c.req.query("limit")) || 100, 500);

  if (!isValidPublicKey(tablePda)) {
    return c.json({ error: "invalid table PDA" }, 400);
  }

  const key = cacheKey("threads", tablePda, String(limit));

  async function fetchThreads(): Promise<RowsCacheEntry> {
    const sigOf = (r: Row) => (r as { __txSignature?: string }).__txSignature;
    // Snapshot the sigs cached before the RPC round-trips, so rows /notify
    // injects while they're in flight can be told apart from rows that were
    // already cached (those the fetched list either re-includes or has paged
    // out; neither should be re-prepended).
    const preFetchSigs = new Set((rowsCache.get(key)?.rows ?? []).map(sigOf));
    const signatures = await fetchRecentSignatures(tablePda, limit);
    const fetched = (await resolveRowsFromSignatures(signatures)) as NoteRow[];
    // Merge, don't clobber: the fetched signature list may be RPC-lagged, so
    // a row /notify injected during the awaits above won't be in it yet,
    // and wholesale-replacing the entry would make the just-posted note
    // vanish while notify's lastRefresh stamp suppresses the corrective
    // refresh for 30s. Same discipline as backgroundRefresh's merge on the
    // /rows head page: keep concurrently injected rows, dedupe by sig.
    const fetchedSigs = new Set(fetched.map(sigOf));
    const injected = ((rowsCache.get(key)?.rows ?? []) as NoteRow[]).filter((r) => {
      const sig = sigOf(r);
      return !fetchedSigs.has(sig) && !preFetchSigs.has(sig);
    });
    const rows = [...injected, ...fetched].slice(0, limit);
    const threads = groupThreads(rows);
    const json = JSON.stringify({ tablePda, threads, count: rows.length });
    // Keep the flat rows so /notify can inject a just-posted note and re-group
    // without waiting for the RPC to index its signature.
    const entry: RowsCacheEntry = { json, rows };
    rowsCache.set(key, entry, HEAD_TTL);
    lastRefresh.set(key, Date.now());
    console.log(`[threads] ${tablePda.slice(0, 8)} rows=${rows.length} threads=${threads.length}`);
    return entry;
  }

  const mem = rowsCache.get(key);
  if (mem) {
    if (shouldRefresh(key)) deduped(inflight, key, fetchThreads).catch(() => {});
    return respondWithEtag(c, { ...JSON.parse(mem.json), cached: true }, etagFor(mem.json));
  }

  try {
    const entry = await deduped(inflight, key, fetchThreads);
    return respondWithEtag(c, { ...JSON.parse(entry.json), cached: false }, etagFor(entry.json));
  } catch (e) {
    const message = e instanceof Error ? e.message : "unknown error";
    console.error(`[threads] failed for ${tablePda}:`, message);
    return c.json({ error: "failed to read threads" }, 500);
  }
});

// ─── /table/:tablePda/index ──────────────────────────────────────────────────

const INDEX_TTL = 2 * 60 * 1000; // 2 min
const INDEX_MAX_SIGS = 10000;

tableRouter.get("/:tablePda/index", async (c) => {
  const tablePda = c.req.param("tablePda");

  if (!isValidPublicKey(tablePda)) {
    return c.json({ error: "invalid table PDA" }, 400);
  }

  const key = cacheKey("index", tablePda);

  async function fetchIndex(): Promise<string> {
    const signatures = await fetchSignatureIndex(tablePda, INDEX_MAX_SIGS);
    const json = JSON.stringify({ tablePda, signatures, total: signatures.length });
    indexCache.set(key, json, INDEX_TTL);
    setDiskCache("index", key, json).catch(() => {});
    return json;
  }

  // Memory cache
  const mem = indexCache.get(key);
  if (mem) return c.json({ ...JSON.parse(mem), cached: true });

  // Disk cache (explicit 2m TTL on "index" type prevents silent freeze)
  const disk = await getDiskCache("index", key);
  if (disk) {
    const json = disk.toString("utf8");
    indexCache.set(key, json, INDEX_TTL);
    return c.json({ ...JSON.parse(json), cached: true });
  }

  try {
    const json = await deduped(inflight, key, fetchIndex);
    return c.json({ ...JSON.parse(json), cached: false });
  } catch (e) {
    const message = e instanceof Error ? e.message : "unknown error";
    if (message.includes("not found") || message.includes("Invalid public key")) {
      return c.json({ error: "table not found", tablePda }, 404);
    }
    console.error(`[table/index] failed for ${tablePda}:`, message);
    return c.json({ error: "failed to fetch index" }, 500);
  }
});

// ─── /table/:tablePda/slice ──────────────────────────────────────────────────

const SLICE_MAX = 50;

tableRouter.get("/:tablePda/slice", async (c) => {
  const tablePda = c.req.param("tablePda");
  const sigsParam = c.req.query("sigs");

  if (!isValidPublicKey(tablePda)) {
    return c.json({ error: "invalid table PDA" }, 400);
  }

  if (!sigsParam) {
    return c.json({ error: "sigs query parameter required" }, 400);
  }

  const sigs = sigsParam.split(",").filter(Boolean);
  if (sigs.length === 0) {
    return c.json({ error: "no signatures provided" }, 400);
  }
  if (sigs.length > SLICE_MAX) {
    return c.json({ error: `max ${SLICE_MAX} signatures per request` }, 400);
  }

  const key = cacheKey("slice", tablePda, ...sigs);

  async function fetchSlice(): Promise<string> {
    const rows: Array<Record<string, unknown>> = [];
    const uncached: string[] = [];

    for (const sig of sigs) {
      const rowKey = cacheKey("row", sig);
      const mem = sliceCache.get(rowKey);
      if (mem) {
        if (mem !== "null") rows.push(JSON.parse(mem));
        continue;
      }
      const disk = await getDiskCache("meta", rowKey);
      if (disk) {
        const json = disk.toString("utf8");
        sliceCache.set(rowKey, json, SLICE_ROW_TTL);
        if (json !== "null") rows.push(JSON.parse(json));
        continue;
      }
      uncached.push(sig);
    }

    if (uncached.length > 0) {
      const freshRows = await readRowsBySignatures(uncached);
      const freshMap = new Map<string, Record<string, unknown>>();
      for (const row of freshRows) {
        const sig = (row as { __txSignature?: string }).__txSignature;
        if (sig) {
          freshMap.set(sig, row);
          const rowJson = JSON.stringify(row);
          const rowKey = cacheKey("row", sig);
          sliceCache.set(rowKey, rowJson, SLICE_ROW_TTL);
          setDiskCache("meta", rowKey, rowJson).catch(() => {});
        }
      }
      for (const sig of uncached) {
        const row = freshMap.get(sig);
        if (row) rows.push(row);
      }
    }

    const sigOrder = new Map(sigs.map((s, i) => [s, i]));
    rows.sort((a, b) => {
      const aIdx = sigOrder.get((a as { __txSignature?: string }).__txSignature || "") ?? 999;
      const bIdx = sigOrder.get((b as { __txSignature?: string }).__txSignature || "") ?? 999;
      return aIdx - bIdx;
    });

    return JSON.stringify({ tablePda, rows, count: rows.length });
  }

  try {
    const json = await deduped(inflight, key, fetchSlice);
    return c.json({ ...JSON.parse(json), cached: false });
  } catch (e) {
    const message = e instanceof Error ? e.message : "unknown error";
    console.error(`[table/slice] failed for ${tablePda}:`, message);
    return c.json({ error: "failed to decode rows" }, 500);
  }
});

// ─── POST /table/:tablePda/notify ────────────────────────────────────────────
// Frontend calls this after posting a tx. Gateway decodes that one row from
// chain (never from the request body),
// prepends it to the cached rows response so the next /rows request includes
// it immediately, even before the RPC indexes the new signature. Cached
// /threads entries get the same injection (re-grouped, so replies land under
// their parentId thread), so the compound read stays in sync with /rows.

// /threads cache keys embed the client's limit, which /notify can't know;
// same trick as the hardcoded /rows limit list below: cover the route default
// (100), the max (500), and the common small pages.
const THREADS_NOTIFY_LIMITS = [100, 500, 50, 20, 10, 5];

// Delegate through live module bindings so test mocks of chain/solana stay wired.
const solanaMediaChain: MediaChain = {
  kind: "solana",
  network: "solana",
  readSingleRow: (id, preloaded, priority) => readSingleRow(id, preloaded, priority),
  readStagedMedia: (id, priority) => readStagedMedia(id, priority),
};

// Extract the media tx signature from a chain-verified SolTube/media row.
function mediaPrewarmSrc(row: Row, txSig: string): string | null {
  const src = row.src;
  if (typeof src !== "string" || src === txSig || !isValidSolanaSignature(src)) return null;
  const isMediaRow =
    typeof row.poster === "string" ||
    (typeof row.dur === "number" && Number.isFinite(row.dur)) ||
    (typeof row.res === "number" && Number.isFinite(row.res)) ||
    typeof row.res === "string" ||
    (typeof row.size === "number" && Number.isFinite(row.size));
  return isMediaRow ? src : null;
}

tableRouter.post("/:tablePda/notify", async (c) => {
  const tablePda = c.req.param("tablePda");
  const parsedBody = await readJsonBodyWithLimit<{ txSignature?: unknown; signer?: unknown }>(c.req.raw);
  if (!parsedBody.ok) {
    return c.json({ error: parsedBody.error }, parsedBody.status);
  }
  const body = parsedBody.body;
  const txSig = body?.txSignature;
  const signer = body?.signer;

  if (!txSig || typeof txSig !== "string") {
    return c.json({ error: "txSignature required" }, 400);
  }

  if (!isValidPublicKey(tablePda)) {
    return c.json({ error: "invalid table PDA" }, 400);
  }

  // /notify is unauthenticated: fetch the single outer tx once and enforce
  // (a) meta.err === null (400) and (b) :tablePda is referenced in accountKeys (403),
  // driven through the Dafny-proved ingest/notifyAndIndex machine.
  const outer = await readOuterNotifyTx(txSig).catch(() => ({ found: false as const }));
  if (outer?.found) {
    const receiptSucceeded = outer.err === null || outer.err === undefined;
    const tableMatched = outer.accountKeys.includes(tablePda);
    const proof = evaluateNotifyProof({
      chain: "solana",
      bodyBytes: parsedBody.bytes,
      txFound: true,
      receiptSucceeded,
      contractMatched: true,
      tableMatched,
    });
    if (!proof.allowIndexWrite) {
      if (!receiptSucceeded) {
        return c.json({ error: "transaction failed on chain" }, 400);
      }
      return c.json({ error: "transaction does not reference target table" }, 403);
    }
  }

  // Defer writer user-asset invalidation until tx and table checks pass.
  if (typeof signer === "string") invalidateUserAssets(signer);

  const row =
    outer && !outer.found
      ? null
      : await readSingleRow(
          txSig,
          outer?.found ? { signer: outer.signer, blockTime: outer.blockTime, tx: outer.tx } : undefined,
        ).catch(() => null);

  if (!row) {
    invalidateThreads(tablePda);
    for (const limit of [50, 100, 20, 10, 5]) {
      const key = cacheKey(tablePda, String(limit), "");
      rowsCache.delete(key);
      lastRefresh.delete(key);
    }
    for (const limit of THREADS_NOTIFY_LIMITS) {
      const key = cacheKey("threads", tablePda, String(limit));
      rowsCache.delete(key);
      lastRefresh.delete(key);
    }
    console.log(`[notify] ${tablePda.slice(0, 12)}... tx:${txSig.slice(0, 12)}... invalidated (row not available)`);
    return c.json({ ok: true, cached: false });
  }

  // Cache the individual row
  const rowJson = JSON.stringify(row);
  const rowKey = cacheKey("row", txSig);
  sliceCache.set(rowKey, rowJson, SLICE_ROW_TTL);
  setDiskCache("meta", rowKey, rowJson).catch(() => {});

  // Invalidate any cached singular /:feedPda/thread/:threadPda entries referencing tablePda.
  invalidateThreads(tablePda);

  const touchedKeys: Array<{ key: string; limit: number }> = [];
  for (const limit of [50, 100, 20, 10, 5]) {
    const key = cacheKey(tablePda, String(limit), "");
    let existing = rowsCache.get(key);
    if (!existing || !existing.rows) {
      const disk = await getDiskCache("rows", key);
      if (!disk) continue;
      try {
        const hydrated = await hydrateRowsFromDisk(disk.toString("utf8"), true);
        if (!hydrated) continue;
        existing = hydrated;
      } catch {
        deleteDiskCache("rows", key).catch(() => {});
        continue;
      }
    }
    const pageRows = existing.rows ?? [];
    if (pageRows.some((r) => (r as { __txSignature?: string }).__txSignature === txSig)) continue;
    existing.rows = [row, ...pageRows].slice(0, limit);
    const nextCur = updateHeadCursor(existing, limit);
    existing.json = JSON.stringify(buildRowsResponse(tablePda, existing.rows, limit, undefined, nextCur));
    rowsCache.set(key, existing, HEAD_TTL);
    touchedKeys.push({ key, limit });
  }

  for (const { key, limit } of touchedKeys) {
    const entry = rowsCache.get(key);
    if (entry?.rows) {
      const diskPayload = serializeRowsForDisk(tablePda, entry.rows, limit, undefined, entry.nextCursor ?? null);
      setDiskCache("rows", key, diskPayload).catch(() => {});
    }
  }

  // Set refresh timestamp to NOW so background refresh doesn't overwrite
  // the injected cache for 30s (gives RPC time to index the new sig)
  const now = Date.now();
  for (const limit of [50, 100, 20, 10, 5]) {
    lastRefresh.set(cacheKey(tablePda, String(limit), ""), now);
  }

  // Same injection for cached /threads entries: prepend the flat row and
  // re-group, so a new comment (or a reply, which parentId-groups under its
  // thread) is visible on the compound read before the RPC indexes the sig.
  // lastRefresh is stamped for the same throttling reason as /rows above.
  for (const limit of THREADS_NOTIFY_LIMITS) {
    const key = cacheKey("threads", tablePda, String(limit));
    lastRefresh.set(key, now);
    const existing = rowsCache.get(key);
    if (!existing || !existing.rows) continue;
    if (existing.rows.some((r) => (r as { __txSignature?: string }).__txSignature === txSig)) continue;
    existing.rows.unshift(row);
    existing.rows = existing.rows.slice(0, limit);
    existing.json = JSON.stringify({
      tablePda,
      threads: groupThreads(existing.rows as NoteRow[]),
      count: existing.rows.length,
    });
    rowsCache.set(key, existing, HEAD_TTL);
  }

  publishToSubscribers(tablePda, row);

  // Fire-and-forget search index update. We have the row's tablePda but not
  // its dbroot label cheaply — leave that blank and let the periodic backfill
  // attach it via the parent dbroot entry. Best-effort: failures don't break
  // the notify response.
  (async () => {
    try {
      const meta = await getTableMetaCached(tablePda);
      const tableLabel = meta?.name ?? tablePda;
      await ingestRow({ row, sig: txSig, dbrootLabel: "", tableLabel });
    } catch (e) {
      console.warn("[catalog] ingestRow failed:", e instanceof Error ? e.message : e);
    }
  })();

  // Fire-and-forget media prewarm for chain-verified SolTube/media rows so the
  // first GET /media/:id serves from disk cache instead of assembling chunks cold.
  const mediaSrc = mediaPrewarmSrc(row, txSig);
  if (mediaSrc) {
    try {
      prewarmMedia(mediaSrc, solanaMediaChain);
    } catch (e) {
      console.warn("[notify] media prewarm trigger failed:", e instanceof Error ? e.message : e);
    }
  }

  console.log(`[notify] ${tablePda.slice(0, 12)}… tx:${txSig.slice(0, 12)}… injected`);
  return c.json({ ok: true, cached: true });
});

// ─── /table/:tablePda/meta ───────────────────────────────────────────────────

import { contract } from "@iqlabs-official/solana-sdk";
const accountCoder = new BorshAccountsCoder(contract.IQ_IDL);

tableRouter.get("/:tablePda/meta", async (c) => {
  const tablePda = c.req.param("tablePda");
  if (!isValidPublicKey(tablePda)) return c.json({ error: "invalid PDA" }, 400);

  try {
    const meta = await getTableMetaCached(tablePda);
    if (!meta) return c.json({ error: "account not found" }, 404);
    return c.json(meta);
  } catch {
    return c.json({ error: "failed to decode table" }, 500);
  }
});

// ─── /dbroot ─────────────────────────────────────────────────────────────────
// Returns table_seeds, global_table_seeds, creator, and table_creators from the
// on-chain DbRoot account. Cached 5 min. Eliminates direct RPC from the frontend.

const dbrootCache = new MemoryCache<string>(10);
const DBROOT_TTL = 5 * 60 * 1000;

const DB_ROOT_ID = process.env.IQ_DB_ROOT_ID || "iqchan";

tableRouter.get("/dbroot", async (c) => {
  const requestedId = c.req.query("id") || DB_ROOT_ID;
  const key = "dbroot:" + requestedId;
  const cached = dbrootCache.get(key);
  if (cached) return c.json(JSON.parse(cached));

  try {
    const dbRootSeed = iqlabs.utils.toSeedBytes(requestedId);
    const dbRootKey = iqlabs.contract.getDbRootPda(Buffer.from(dbRootSeed));

    const info = await withSolanaRpc((conn) => conn.getAccountInfo(dbRootKey));
    if (!info) return c.json({ error: "DbRoot not found" }, 404);

    const decoded = accountCoder.decode("DbRoot", info.data) as any;

    const toHex = (v: any): string => {
      if (v instanceof Uint8Array) return Buffer.from(v).toString("hex");
      if (Array.isArray(v)) return Buffer.from(v).toString("hex");
      if (v?.data && Array.isArray(v.data)) return Buffer.from(v.data).toString("hex");
      return "";
    };

    const rawTableSeeds = decoded.table_seeds ?? decoded.tableSeeds ?? [];
    const rawGlobalSeeds = decoded.global_table_seeds ?? decoded.globalTableSeeds ?? [];
    const rawCreators = decoded.table_creators ?? [];

    const globalHexes = rawGlobalSeeds.map(toHex);

    // Batch-fetch table names for all global seeds; handle both raw 32-byte seeds
    // and post-upgrade UTF-8 hint seeds via toSeedBytes.
    const tableNames: Record<string, string> = {};
    await Promise.allSettled(
      globalHexes.map(async (hex: string) => {
        try {
          const rawBuf = Buffer.from(hex, "hex");
          const seedBytes =
            rawBuf.length === 32
              ? rawBuf
              : Buffer.from(iqlabs.utils.toSeedBytes(rawBuf.toString("utf8")));
          const tablePda = iqlabs.contract.getTablePda(dbRootKey, seedBytes);
          const tInfo = await withSolanaRpc((conn) => conn.getAccountInfo(tablePda));
          if (tInfo) {
            const tDecoded = accountCoder.decode("Table", tInfo.data) as any;
            const raw = tDecoded.name;
            const toBuf = (v: any) => Buffer.isBuffer(v) ? v : Buffer.from(v?.data ?? v ?? []);
            const name = toBuf(raw).toString("utf8").replace(/\0/g, "");
            if (name) tableNames[hex] = name;
          }
        } catch { /* not a valid table account */ }
      }),
    );

    const result = {
      creator: decoded.creator ? new PublicKey(decoded.creator).toBase58() : null,
      tableSeeds: rawTableSeeds.map(toHex),
      globalTableSeeds: globalHexes,
      tableCreators: rawCreators.map((pk: any) =>
        pk instanceof PublicKey ? pk.toBase58() : new PublicKey(pk).toBase58()
      ),
      tableNames,
    };

    const json = JSON.stringify(result);
    dbrootCache.set(key, json, DBROOT_TTL);
    return c.json(result);
  } catch (e) {
    console.error("[dbroot] failed:", e instanceof Error ? e.message : e);
    return c.json({ error: "failed to read DbRoot" }, 500);
  }
});

// ─── Cache stats ─────────────────────────────────────────────────────────────

tableRouter.get("/cache/stats", (c) => {
  return c.json({
    rows: { entries: rowsCache.size(), ttl: HEAD_TTL },
    index: { entries: indexCache.size(), ttl: INDEX_TTL },
    slice: { entries: sliceCache.size(), ttl: SLICE_ROW_TTL },
    inflight: inflight.size,
    refreshThrottles: lastRefresh.size,
  });
});

export { rowsCache, indexCache, sliceCache, inflight, lastRefresh };
