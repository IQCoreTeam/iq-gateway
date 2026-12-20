import { Hono, type Context } from "hono";
import { streamSSE, type SSEStreamingApi } from "hono/streaming";
import { Connection, PublicKey } from "@solana/web3.js";
import { BorshAccountsCoder } from "@coral-xyz/anchor";
import { createHash } from "node:crypto";
import iqlabs from "@iqlabs-official/solana-sdk";
import { fetchSignatureIndex, readRowsBySignatures, fetchRecentSignatures, readMultipleRows, readSingleRow, getTableMetaCached } from "../chain/solana";
import { readOuterNotifyTx } from "../chain/solana/reader";
import { MemoryCache, TTL, getDiskCache, getDiskCacheWithMeta, setDiskCache, deleteDiskCache, deduped } from "../cache";
import { ingestRow } from "../cache/catalog-ingest";
import { invalidateUserAssets } from "./user";
import { isValidPublicKey, readJsonBodyWithLimit } from "../utils";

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
  tablePda?: string;
  limit?: number;
  kind?: "rows" | "threads";
}

const rowsCache = new MemoryCache<RowsCacheEntry>(500);
const indexCache = new MemoryCache<string>(50);
const sliceCache = new MemoryCache<string>(2000);

// Inflight dedup: concurrent requests for the same operation share one Promise.
// The Map is shared by /rows, /thread, /index, /slice, and background refresh.
// Route prefixes keep different work shapes from colliding.
const inflight = new Map<string, Promise<unknown>>();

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
function rowSignature(row: Row): string | undefined {
  const sig = (row as { __txSignature?: unknown; signature?: unknown }).__txSignature
    ?? (row as { signature?: unknown }).signature;
  return typeof sig === "string" && sig.length > 0 ? sig : undefined;
}

function buildHeadEntry(
  tablePda: string,
  rows: Row[],
  limit: number,
  fallbackCursor: string | null,
  lastTimestamp?: number,
): RowsCacheEntry {
  const nextCursor = rows.length > limit || (rows.length === limit && fallbackCursor !== null)
    ? (rowSignature(rows[limit - 1]) ?? fallbackCursor)
    : fallbackCursor;
  const pageRows = rows.slice(0, limit);
  return {
    json: JSON.stringify(buildRowsResponse(tablePda, pageRows, limit, undefined, nextCursor)),
    rows: pageRows,
    nextCursor,
    lastTimestamp,
    tablePda,
    limit,
    kind: "rows",
  };
}

interface TableHeadState {
  limits: number[];
  updatedAt: number;
}

const headStateCache = new Map<string, TableHeadState>();
const headPersistTails = new Map<string, Promise<void>>();
const pendingDiskDeletes = new Map<string, number>();
let headDeleteSeq = 0;

function chainHeadPersist(tablePda: string, op: () => Promise<void>): Promise<void> {
  const tail = (headPersistTails.get(tablePda) ?? Promise.resolve()).then(op, op);
  headPersistTails.set(tablePda, tail);
  return tail.finally(() => {
    if (headPersistTails.get(tablePda) === tail) headPersistTails.delete(tablePda);
  });
}

// Synchronously update in-memory head state and mark superseded limits as pending
// deletion so an immediate request for an older limit cannot promote its still-on-disk
// file before the queued disk delete completes.
function markHeadUpdated(tablePda: string, keptLimits: number[], updatedAt: number): {
  gen: number;
  staleLimits: number[];
  nextState: TableHeadState;
} {
  const gen = ++headDeleteSeq;
  const prev = headStateCache.get(tablePda);
  const keptSet = new Set(keptLimits);
  const staleLimits: number[] = [];
  for (const limit of keptSet) {
    pendingDiskDeletes.delete(cacheKey(tablePda, String(limit), ""));
  }
  if (prev) {
    for (const oldLimit of prev.limits) {
      if (!keptSet.has(oldLimit)) {
        staleLimits.push(oldLimit);
        pendingDiskDeletes.set(cacheKey(tablePda, String(oldLimit), ""), gen);
      }
    }
  }
  const nextState: TableHeadState = {
    limits: Array.from(keptSet),
    updatedAt: Math.max(updatedAt, prev?.updatedAt ?? 0),
  };
  headStateCache.set(tablePda, nextState);
  return { gen, staleLimits, nextState };
}

function findCoveringHead(tablePda: string, limit: number): { key: string; entry: RowsCacheEntry } | null {
  let best: { key: string; entry: RowsCacheEntry } | null = null;
  for (const item of rowsCache.snapshot(true)) {
    const entry = item.value;
    if (!entry || entry.kind !== "rows" || entry.tablePda !== tablePda || !entry.rows) continue;
    const entryLimit = entry.limit ?? entry.rows.length;
    if (entryLimit < limit && entry.nextCursor !== null) continue;
    if (!best || (entry.limit ?? 0) > (best.entry.limit ?? 0)) {
      best = { key: item.key, entry };
    }
  }
  return best;
}

function syncSiblingMemoryHeads(
  tablePda: string,
  sourceKey: string,
  sourceLimit: number,
  sourceRows: Row[],
  sourceNextCursor: string | null,
  sourceLastTimestamp?: number,
): void {
  const now = Date.now();
  for (const item of rowsCache.snapshot(true)) {
    const entry = item.value;
    if (item.key === sourceKey || !entry || entry.kind !== "rows" || entry.tablePda !== tablePda) continue;
    const siblingLimit = entry.limit ?? entry.rows?.length ?? 0;
    if (siblingLimit > 0 && (sourceLimit >= siblingLimit || sourceNextCursor === null)) {
      const updated = buildHeadEntry(tablePda, sourceRows, siblingLimit, sourceNextCursor, sourceLastTimestamp);
      rowsCache.set(item.key, updated, HEAD_TTL);
      lastRefresh.set(item.key, now);
    } else {
      rowsCache.delete(item.key);
      lastRefresh.delete(item.key);
    }
  }
}

function parseHeadState(disk: Buffer | null): TableHeadState | null {
  if (!disk) return null;
  try {
    const parsed = JSON.parse(disk.toString("utf8")) as Partial<TableHeadState>;
    if (!Array.isArray(parsed.limits) || typeof parsed.updatedAt !== "number") return null;
    return {
      limits: parsed.limits.filter((n): n is number => typeof n === "number" && Number.isFinite(n)),
      updatedAt: parsed.updatedAt,
    };
  } catch {
    return null;
  }
}

async function readHeadState(tablePda: string): Promise<TableHeadState | null> {
  const mem = headStateCache.get(tablePda);
  if (mem) return mem;
  const state = parseHeadState(await getDiskCache("rows", cacheKey("head-state", tablePda)));
  if (state) headStateCache.set(tablePda, state);
  return state;
}

async function flushHeadLimits(
  tablePda: string,
  keptLimits: number[],
  mark: { gen: number; staleLimits: number[]; nextState: TableHeadState },
): Promise<void> {
  const diskPrev = parseHeadState(await getDiskCache("rows", cacheKey("head-state", tablePda)));
  const toDelete = new Set<number>(mark.staleLimits);
  const keptSet = new Set(keptLimits);
  if (diskPrev) {
    for (const l of diskPrev.limits) {
      if (!keptSet.has(l)) toDelete.add(l);
    }
  }
  if (toDelete.size > 0) {
    await Promise.all(Array.from(toDelete).map(async (oldLimit) => {
      const oldKey = cacheKey(tablePda, String(oldLimit), "");
      try {
        await deleteDiskCache("rows", oldKey);
      } catch {} finally {
        if (pendingDiskDeletes.get(oldKey) === mark.gen) pendingDiskDeletes.delete(oldKey);
      }
    }));
  }
  await setDiskCache("rows", cacheKey("head-state", tablePda), JSON.stringify(mark.nextState)).catch(() => {});
}

function persistHeadDiskPage(
  key: string,
  tablePda: string,
  rows: Row[],
  limit: number,
  nextCursor: string | null,
  pendingMetaWrites: Promise<void>[] = [],
): Promise<void> {
  const mark = markHeadUpdated(tablePda, [limit], Date.now());
  return chainHeadPersist(tablePda, async () => {
    await flushHeadLimits(tablePda, [limit], mark);
    await persistRowsDiskPage(key, tablePda, rows, limit, undefined, nextCursor, pendingMetaWrites);
  });
}

function queueRowMetaWrite(sig: string, row: Row, writes: Promise<void>[]): void {
  const rk = cacheKey("row", sig);
  if (sliceCache.get(rk)) return;
  const rowJson = JSON.stringify(row);
  sliceCache.set(rk, rowJson, SLICE_ROW_TTL);
  writes.push(setDiskCache("meta", rk, rowJson));
}

/** Persist a /rows page to disk as a compact v2 signature reference instead of
 *  duplicating full row payloads across every limit/before page. Each row stays
 *  stored once under immutable per-signature `meta` cache entries. */
async function persistRowsDiskPage(
  key: string,
  tablePda: string,
  rows: Row[],
  limit: number,
  before: string | undefined,
  nextCursor: string | null,
  pendingMetaWrites: Promise<void>[] = [],
): Promise<void> {
  if (rows.length === 0) return;
  const signatures: string[] = [];
  const metaWrites: Promise<void>[] = [...pendingMetaWrites];
  for (const row of rows) {
    const sig = rowSignature(row);
    if (!sig) {
      // Fall back to legacy full-body snapshot only if a row lacks any tx signature.
      const json = JSON.stringify(buildRowsResponse(tablePda, rows, limit, before, nextCursor));
      await setDiskCache("rows", key, json);
      return;
    }
    signatures.push(sig);
    queueRowMetaWrite(sig, row, metaWrites);
  }
  if (metaWrites.length > 0) await Promise.all(metaWrites);
  const ref = JSON.stringify({
    v: 2,
    tablePda,
    limit,
    before: before || null,
    nextCursor,
    signatures,
  });
  await setDiskCache("rows", key, ref);
}

/** Hydrate a /rows disk entry (compact v2 signature reference or legacy full-row
 *  JSON) into a RowsCacheEntry. Returns null if a v2 entry references a missing
 *  row so the caller transparently refetches from chain. */
async function hydrateRowsDiskPage(
  rawJson: string,
  isHead: boolean,
  tablePda: string,
  limit: number,
): Promise<RowsCacheEntry | null> {
  const body = JSON.parse(rawJson) as {
    v?: number;
    tablePda?: string;
    limit?: number;
    before?: string | null;
    nextCursor?: string | null;
    signatures?: string[];
    rows?: Row[];
  };

  if (body.v === 2 && Array.isArray(body.signatures) && typeof body.tablePda === "string" && typeof body.limit === "number") {
    const resolved = await Promise.all(body.signatures.map(async (sig) => {
      const rk = cacheKey("row", sig);
      const mem = sliceCache.get(rk);
      if (mem) return mem;
      const disk = await getDiskCache("meta", rk);
      if (!disk) return null;
      const rowJson = disk.toString("utf8");
      sliceCache.set(rk, rowJson, SLICE_ROW_TTL);
      return rowJson;
    }));
    const rows: Row[] = [];
    for (const rowJson of resolved) {
      if (rowJson === null) return null;
      if (rowJson === "null") continue;
      rows.push(JSON.parse(rowJson) as Row);
    }
    const nextCursor = body.nextCursor ?? null;
    const json = JSON.stringify(buildRowsResponse(body.tablePda, rows, body.limit, body.before ?? undefined, nextCursor));
    return isHead ? { json, rows, nextCursor, tablePda: body.tablePda, limit: body.limit, kind: "rows" } : { json };
  }

  // Legacy full-row disk entry: keep serving cleanly and backfill per-sig meta entries
  // so subsequent write-throughs (e.g. /notify) can safely store compact v2 refs.
  const rows = Array.isArray(body.rows) ? body.rows : [];
  if (rows.length > 0) {
    const backfills: Promise<void>[] = [];
    for (const row of rows) {
      const sig = rowSignature(row);
      if (sig) queueRowMetaWrite(sig, row, backfills);
    }
    if (backfills.length > 0) await Promise.all(backfills);
  }
  if (!isHead) return { json: rawJson };
  return {
    json: rawJson,
    rows,
    nextCursor: body.nextCursor ?? null,
    tablePda: typeof body.tablePda === "string" ? body.tablePda : tablePda,
    limit: typeof body.limit === "number" ? body.limit : limit,
    kind: "rows",
  };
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

  const cached = await Promise.all(signatures.map(async (sig) => {
    const rowKey = cacheKey("row", sig);
    const mem = sliceCache.get(rowKey);
    if (mem) return { sig, json: mem };
    const disk = await getDiskCache("meta", rowKey);
    if (!disk) return { sig, json: null };
    const json = disk.toString("utf8");
    sliceCache.set(rowKey, json, SLICE_ROW_TTL);
    return { sig, json };
  }));
  for (const item of cached) {
    if (item.json === null) {
      uncached.push(item.sig);
    } else if (item.json !== "null") {
      rows.push(JSON.parse(item.json));
    }
  }

  if (uncached.length > 0) {
    const fetched = await readMultipleRows(uncached);
    const metaWrites: Promise<void>[] = [];
    for (const sig of uncached) {
      const row = fetched.get(sig) ?? null;
      const rowKey = cacheKey("row", sig);
      if (row) {
        const txSig = rowSignature(row) || sig;
        const rowJson = JSON.stringify(row);
        const rk = cacheKey("row", txSig);
        sliceCache.set(rk, rowJson, SLICE_ROW_TTL);
        metaWrites.push(setDiskCache("meta", rk, rowJson).catch(() => {}));
        rows.push(row);
      } else {
        sliceCache.set(rowKey, "null", SLICE_ROW_TTL);
      }
    }
    if (metaWrites.length > 0) await Promise.all(metaWrites);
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
    : { json, rows, nextCursor, lastTimestamp: await fetchLastTimestamp(tablePda), tablePda, limit, kind: "rows" };
  rowsCache.set(key, entry, ttl);
  // A successful chain read starts the refresh window too. Otherwise the
  // first cache hit immediately repeats the scan we just completed.
  if (!before) {
    lastRefresh.set(key, Date.now());
    syncSiblingMemoryHeads(tablePda, key, limit, rows, nextCursor, entry.lastTimestamp);
  }
  if (rows.length > 0) {
    if (before) {
      persistRowsDiskPage(key, tablePda, rows, limit, before, nextCursor).catch(() => {});
    } else {
      persistHeadDiskPage(key, tablePda, rows, limit, nextCursor).catch(() => {});
    }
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
  const metaWrites: Promise<void>[] = [];
  for (const sig of trulyNew) {
    const row = newRowsMap.get(sig);
    if (row) {
      newRows.push(row);
      const rowJson = JSON.stringify(row);
      const rk = cacheKey("row", sig);
      sliceCache.set(rk, rowJson, SLICE_ROW_TTL);
      metaWrites.push(setDiskCache("meta", rk, rowJson).catch(() => {}));
    }
  }

  if (newRows.length === 0) return;

  const mergedRows = [...newRows, ...entry.rows];
  const nextLastTimestamp = overlapFound && meta ? meta.lastTimestamp : entry.lastTimestamp;
  const updated = buildHeadEntry(tablePda, mergedRows, limit, entry.nextCursor ?? null, nextLastTimestamp);
  rowsCache.set(key, updated, ttl);
  syncSiblingMemoryHeads(tablePda, key, limit, updated.rows!, updated.nextCursor ?? null, updated.lastTimestamp);
  persistHeadDiskPage(key, tablePda, updated.rows!, limit, updated.nextCursor ?? null, metaWrites).catch(() => {});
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
  const fresh = c.req.query("fresh") === "true";

  if (!isValidPublicKey(tablePda)) {
    return c.json({ error: "invalid table PDA" }, 400);
  }

  const key = cacheKey(tablePda, String(limit), before || "");
  const isHead = !before;
  const ttl = isHead ? HEAD_TTL : TTL.ROWS;

  if (!fresh) {
    // Memory cache hit
    const mem = rowsCache.get(key);
    if (mem) {
      if (isHead) refreshHead(tablePda, key, limit, ttl);
      return respondWithEtag(c, { ...JSON.parse(mem.json), cached: true }, etagFor(mem.json));
    }

    // Covering in-memory head page for another limit on the same table:
    // slice down to `limit` (or reuse an exhausted scan) so different limits
    // stay consistent without redundant RPC fetches.
    if (isHead) {
      const donor = findCoveringHead(tablePda, limit);
      if (donor && donor.entry.rows) {
        const sliced = buildHeadEntry(
          tablePda,
          donor.entry.rows,
          limit,
          donor.entry.nextCursor ?? null,
          donor.entry.lastTimestamp,
        );
        rowsCache.set(key, sliced, ttl);
        const donorRefresh = lastRefresh.get(donor.key);
        if (donorRefresh !== undefined) lastRefresh.set(key, donorRefresh);
        refreshHead(tablePda, key, limit, ttl);
        return respondWithEtag(c, { ...JSON.parse(sliced.json), cached: true }, etagFor(sliced.json));
      }
    }

    // Disk cache hit: reject pending-deleted or older disk snapshots invalidated
    // by a newer head write for another limit, then hydrate compact v2 ref.
    const disk = pendingDiskDeletes.has(key) ? null : await getDiskCacheWithMeta("rows", key);
    if (disk) {
      const headState = isHead ? await readHeadState(tablePda) : null;
      if (headState && !headState.limits.includes(limit) && disk.createdAt < headState.updatedAt) {
        deleteDiskCache("rows", key).catch(() => {});
      } else {
        const entry = await hydrateRowsDiskPage(disk.data.toString("utf8"), isHead, tablePda, limit).catch(() => null);
        if (entry) {
          rowsCache.set(key, entry, ttl);
          // Lazy ingest on disk promote: the FTS5 index lives in a separate
          // table that disk-cache promotion alone doesn't touch.
          if (isHead && entry.rows) lazyIngestRows(tablePda, entry.rows);
          // A client polling at or past the memory TTL only ever lands here, so
          // the promoted page must catch up too or it never sees a new row.
          if (isHead) refreshHead(tablePda, key, limit, ttl);
          return respondWithEtag(c, { ...JSON.parse(entry.json), cached: true }, etagFor(entry.json));
        }
      }
    }
  }

  try {
    const entry = await deduped(inflight, rowsInflightKey("fetch", key), () => fetchRowsCold(tablePda, key, limit, before, ttl));
    return respondWithEtag(c, { ...JSON.parse(entry.json), cached: false }, etagFor(entry.json));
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
      const entry = await hydrateRowsDiskPage(stale.toString("utf8"), isHead, tablePda, limit).catch(() => null);
      if (entry) {
        rowsCache.set(key, entry, ttl);
        console.warn(`[table] RPC failed for ${tablePda}, serving stale cache`);
        return respondWithEtag(c, { ...JSON.parse(entry.json), cached: true }, etagFor(entry.json));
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

const subscribers = new Map<string, Set<SSEStreamingApi>>();

/** Publish a new row to every open SSE stream for this PDA. Silent on failure
 *  (a dead stream shouldn't break /notify for others). */
function publishToSubscribers(tablePda: string, row: Record<string, unknown>): void {
  const set = subscribers.get(tablePda);
  if (!set || set.size === 0) return;
  const data = JSON.stringify({ row });
  for (const stream of set) {
    stream.writeSSE({ event: "row", data }).catch(() => {});
  }
}

tableRouter.get("/:tablePda/subscribe", (c) => {
  const tablePda = c.req.param("tablePda");
  if (!isValidPublicKey(tablePda)) return c.json({ error: "invalid table PDA" }, 400);

  return streamSSE(c, async (stream) => {
    let set = subscribers.get(tablePda);
    if (!set) { set = new Set(); subscribers.set(tablePda, set); }
    set.add(stream);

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
      set.delete(stream);
      if (set.size === 0) subscribers.delete(tablePda);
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

  const key = cacheKey("thread", feedPda, threadPda, String(replyLimit), String(feedScan));

  // /thread entries skip background incremental refresh (two PDAs, composite
  // shape). They get a vanilla 60s memory TTL — full re-fetch on miss.
  async function fetchThread(): Promise<RowsCacheEntry> {
    const [feedSigs, threadSigs] = await Promise.all([
      fetchRecentSignatures(feedPda, feedScan),
      fetchRecentSignatures(threadPda, replyLimit),
    ]);
    const [feedRows, threadRows] = await Promise.all([
      resolveRowsFromSignatures(feedSigs),
      resolveRowsFromSignatures(threadSigs),
    ]);
    // Edits and other instructions can reference the thread PDA. Only posts
    // carry a post timestamp, independent of the transaction's block time.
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
    rowsCache.set(key, entry, HEAD_TTL);
    lastRefresh.set(key, Date.now());
    console.log(`[thread] ${threadPda.slice(0, 8)} op=${!!op} replies=${replies.length}`);
    return entry;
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
    const entry: RowsCacheEntry = { json, rows, tablePda, limit, kind: "threads" };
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
    setDiskCache("rows", key, json).catch(() => {});
    return json;
  }

  // Memory cache
  const mem = indexCache.get(key);
  if (mem) return c.json({ ...JSON.parse(mem), cached: true });

  // Disk cache — serve stale, NO background refresh
  // Memory TTL handles staleness; next miss after 2 min triggers fresh fetch
  const disk = await getDiskCache("rows", key);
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

const LEGACY_NOTIFY_LIMITS = [50, 100, 20, 10, 5];
const THREADS_NOTIFY_LIMITS = [100, 500, 50, 20, 10, 5];
const NOTIFY_MAX_BYTES = 64 * 1024;

tableRouter.post("/:tablePda/notify", async (c) => {
  const tablePda = c.req.param("tablePda");
  const parsed = await readJsonBodyWithLimit(c.req.raw, NOTIFY_MAX_BYTES);
  if (parsed.tooLarge) return c.json({ error: "payload too large" }, 413, { Connection: "close" });
  const body = parsed.body;
  const txSig = body?.txSignature;
  const signer = body?.signer;

  if (!txSig || typeof txSig !== "string") {
    return c.json({ error: "txSignature required" }, 400);
  }

  if (!isValidPublicKey(tablePda)) {
    return c.json({ error: "invalid table PDA" }, 400);
  }

  // /notify is unauthenticated: fetch the single finalized outer tx once and
  // enforce (a) meta.err === null and (b) :tablePda is referenced in accountKeys,
  // then pass the fetched tx straight into readSingleRow so live /notify never
  // makes a second getTransaction RPC call. Any body.row remains ignored.
  const outer = await readOuterNotifyTx(txSig).catch(() => ({ found: false as const }));
  if (outer?.found) {
    if (outer.err !== null && outer.err !== undefined) {
      return c.json({ error: "transaction failed on chain" }, 400);
    }
    if (!outer.accountKeys.includes(tablePda)) {
      return c.json({ error: "transaction does not reference target table" }, 403);
    }
  }

  // Drop the writer's cached assets list only after tx/table checks pass.
  if (typeof signer === "string") invalidateUserAssets(signer);

  const row = outer && !outer.found
    ? null
    : await readSingleRow(
        txSig,
        outer?.found ? { signer: outer.signer, blockTime: outer.blockTime, tx: outer.tx } : undefined,
      ).catch(() => null);

  if (!row) {
    // Even if we can't get the row, invalidate all cached pages for this table
    // across every limit so no limit stays stale separately. Memory only: the
    // disk copy may carry earlier notified rows the RPC has not indexed yet.
    for (const item of rowsCache.snapshot(true)) {
      if (item.value?.tablePda === tablePda) {
        rowsCache.delete(item.key);
        lastRefresh.delete(item.key);
      }
    }
    for (const limit of LEGACY_NOTIFY_LIMITS) {
      const key = cacheKey(tablePda, String(limit), "");
      rowsCache.delete(key);
      lastRefresh.delete(key);
    }
    for (const limit of THREADS_NOTIFY_LIMITS) {
      const key = cacheKey("threads", tablePda, String(limit));
      rowsCache.delete(key);
      lastRefresh.delete(key);
    }
    console.log(`[notify] ${tablePda.slice(0, 12)}… tx:${txSig.slice(0, 12)}… invalidated (row not available)`);
    return c.json({ ok: true, cached: false });
  }

  // Cache the individual row on memory and disk before persisting page refs.
  const rowJson = JSON.stringify(row);
  const rowKey = cacheKey("row", txSig);
  sliceCache.set(rowKey, rowJson, SLICE_ROW_TTL);
  await setDiskCache("meta", rowKey, rowJson).catch(() => {});

  // Collect every cached head limit for this table (memory, tracked disk state,
  // and legacy default limits for pre-seeded disk entries) so custom limits
  // like limit=24 stay in lockstep with limit=50.
  const headState = await readHeadState(tablePda);
  const candidateLimits = new Set<number>(LEGACY_NOTIFY_LIMITS);
  if (headState) {
    for (const l of headState.limits) candidateLimits.add(l);
  }
  const memoryThreads: Array<{ key: string; limit: number; entry: RowsCacheEntry }> = [];
  for (const item of rowsCache.snapshot(true)) {
    const entry = item.value;
    if (!entry || entry.tablePda !== tablePda || !entry.limit) continue;
    if (entry.kind === "rows") candidateLimits.add(entry.limit);
    else if (entry.kind === "threads") memoryThreads.push({ key: item.key, limit: entry.limit, entry });
  }

  // Prepend row to every cached head-page entry for this table.
  const touched: Array<{ key: string; limit: number }> = [];
  for (const limit of candidateLimits) {
    const key = cacheKey(tablePda, String(limit), "");
    let existing = rowsCache.get(key);
    if (!existing || !existing.rows) {
      // Nothing in memory to prepend into. Promote the disk copy instead of
      // dropping it: it may carry earlier notified rows the RPC has not
      // indexed yet, and this row must join them, not replace them with a
      // cold fetch that has neither.
      const disk = pendingDiskDeletes.has(key) ? null : await getDiskCacheWithMeta("rows", key);
      if (!disk) continue;
      if (headState && !headState.limits.includes(limit) && disk.createdAt < headState.updatedAt) {
        deleteDiskCache("rows", key).catch(() => {});
        continue;
      }
      try {
        existing = await hydrateRowsDiskPage(disk.data.toString("utf8"), true, tablePda, limit);
      } catch {
        deleteDiskCache("rows", key).catch(() => {});
        continue;
      }
      if (!existing || !existing.rows) continue;
    }
    const pageRows = existing.rows ?? [];
    if (pageRows.some((r) => rowSignature(r) === txSig)) continue;
    const updated = buildHeadEntry(tablePda, [row, ...pageRows], limit, existing.nextCursor ?? null, existing.lastTimestamp);
    rowsCache.set(key, updated, HEAD_TTL);
    touched.push({ key, limit });
  }

  const now = Date.now();
  // Write-through as compact v2 signature refs: the disk copy is what a restart
  // or eviction promotes, so it has to carry the prepended row too.
  if (touched.length > 0) {
    const keptLimits = touched.map((t) => t.limit);
    const mark = markHeadUpdated(tablePda, keptLimits, now);
    void chainHeadPersist(tablePda, async () => {
      await flushHeadLimits(tablePda, keptLimits, mark);
      await Promise.all(touched.map(({ key, limit }) => {
        const entry = rowsCache.get(key);
        return entry?.rows
          ? persistRowsDiskPage(key, tablePda, entry.rows, limit, undefined, entry.nextCursor ?? null)
          : Promise.resolve();
      }));
    }).catch(() => {});
  }

  // Set refresh timestamp to NOW so background refresh doesn't overwrite
  // the injected cache for 30s (gives RPC time to index the new sig).
  for (const limit of candidateLimits) {
    lastRefresh.set(cacheKey(tablePda, String(limit), ""), now);
  }

  // Same injection for every cached /threads entry for this table (any limit).
  const seenThreadKeys = new Set<string>();
  for (const { key, limit, entry } of memoryThreads) {
    seenThreadKeys.add(key);
    lastRefresh.set(key, now);
    if (!entry.rows || entry.rows.some((r) => (r as { __txSignature?: string }).__txSignature === txSig)) continue;
    entry.rows.unshift(row);
    entry.rows = entry.rows.slice(0, limit);
    entry.json = JSON.stringify({
      tablePda,
      threads: groupThreads(entry.rows as NoteRow[]),
      count: entry.rows.length,
    });
    rowsCache.set(key, entry, HEAD_TTL);
  }
  for (const limit of THREADS_NOTIFY_LIMITS) {
    const key = cacheKey("threads", tablePda, String(limit));
    if (!seenThreadKeys.has(key)) lastRefresh.set(key, now);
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

  console.log(`[notify] ${tablePda.slice(0, 12)}… tx:${txSig.slice(0, 12)}… injected`);
  return c.json({ ok: true, cached: true });
});

// ─── /table/:tablePda/meta ───────────────────────────────────────────────────

import { contract } from "@iqlabs-official/solana-sdk";
const accountCoder = new BorshAccountsCoder(contract.IQ_IDL);
const metaRpc = new Connection(
  process.env.SOLANA_RPC_ENDPOINT || "https://api.mainnet-beta.solana.com",
);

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

const DB_ROOT_ID = "iqchan";

tableRouter.get("/dbroot", async (c) => {
  const key = "dbroot:" + DB_ROOT_ID;
  const cached = dbrootCache.get(key);
  if (cached) return c.json(JSON.parse(cached));

  try {
    const dbRootSeed = iqlabs.utils.toSeedBytes(DB_ROOT_ID);
    const dbRootKey = iqlabs.contract.getDbRootPda(Buffer.from(dbRootSeed));

    const info = await metaRpc.getAccountInfo(dbRootKey);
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

    // Batch-fetch table names for all global seeds (server-side, avoids N client requests)
    const tableNames: Record<string, string> = {};
    await Promise.allSettled(
      globalHexes.map(async (hex: string) => {
        try {
          const seedBytes = Buffer.from(hex, "hex");
          const tablePda = iqlabs.contract.getTablePda(dbRootKey, seedBytes);
          const tInfo = await metaRpc.getAccountInfo(tablePda);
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
