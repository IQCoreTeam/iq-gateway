// /table/:dbRootId/:tableName/* — paginated rows, index, slice, meta,
// notify (cache warm + SSE push), subscribe (SSE), thread resolver.
//
// Multi-chain: chain funcs come from ctx (c.get("chain")) — the per-network EVM
// wrapper chosen by the resolver — and `network` (c.get("network")) is folded
// into every cache key + disk call so the same (dbRootId,tableName) / row tx
// hash on sepolia vs monad never share a cache entry.

import { Hono, type Context } from "hono";
import { streamSSE, type SSEStreamingApi } from "hono/streaming";
import { createHash } from "node:crypto";
import { MemoryCache, TTL, getDiskCache, setDiskCache, deduped } from "../../cache";
import { ingestRow } from "../../cache/catalog-ingest.evm";
import {
  recordRows, listIndexedRows, listThreadFeed, getIndexState, rowIndexStats,
  type IndexedRow, type RowIndexEntry,
} from "../../cache/row-index";
import { scheduleTableBackfill } from "../../chain/evm/log-index";
import { invalidateUserAssets } from "./user";
import { isTxHash, isEvmAddress, isFreshParam, readJsonBodyWithLimit } from "../../utils";
import { EvmVerificationError } from "../../chain/evm/reader";
import { evaluateNotifyProof } from "../../verified/ingest";
import type { EvmEnv, EvmWrapper } from "../../chain/wrappers";

export const tableRouter = new Hono<EvmEnv>();

type Row = Record<string, unknown>;
// `rows`, `nextCursor`, and `lastTimestamp` are only populated for /rows
// head-page entries; they let backgroundRefresh do timestamp-gated incremental
// updates and let in-place rebuilds (refresh, /notify) keep the walk-derived
// paging cursor. Pagination (`before=...`) entries leave them undefined.
interface RowsCacheEntry {
  json: string;
  rows?: Row[];
  nextCursor?: string | null;
  lastTimestamp?: number;
}

const rowsCache = new MemoryCache<RowsCacheEntry>(500);
const indexCache = new MemoryCache<string>(50);
const sliceCache = new MemoryCache<string>(2000);
const inflight = new Map<string, Promise<unknown>>();
const threadReads = new Map<string, object>();

// Compound thread responses depend on both the board OP and thread replies.
// Keep their in-memory keys addressable so notify invalidates every limit variant.
function invalidateThreads(network: string, dbRootId: string, tableName: string): void {
  for (const key of new Set([...rowsCache.keys(), ...threadReads.keys()])) {
    if (!key.startsWith("thread:")) continue;
    const [net, root, feed, thread] = JSON.parse(key.slice(7)) as string[];
    if (net !== network || root !== dbRootId || (feed !== tableName && thread !== tableName)) continue;
    rowsCache.delete(key);
    lastRefresh.delete(key);
    inflight.delete(key);
    // A read started before notify must not repopulate the cache afterward.
    threadReads.delete(key);
  }
}

// network is the first component of every key, so memory caches (which are
// process-shared across networks) stay network-isolated.
function cacheKey(...parts: string[]): string {
  return createHash("sha256").update(parts.join(":")).digest("hex").slice(0, 24);
}

function rowsInflightKey(kind: "fetch" | "refresh", key: string): string {
  return `rows:${kind}:${key}`;
}

function etagFor(json: string): string {
  return `W/"${createHash("sha256").update(json).digest("hex").slice(0, 16)}"`;
}

function respondWithEtag(c: Context, body: Record<string, unknown>, etag: string): Response {
  if (c.req.header("if-none-match") === etag) {
    return new Response(null, { status: 304, headers: { ETag: etag } });
  }
  c.header("ETag", etag);
  return c.json(body);
}

const lastRefresh = new Map<string, number>();
const REFRESH_INTERVAL = 30_000;

function shouldRefresh(key: string): boolean {
  const now = Date.now();
  const last = lastRefresh.get(key) || 0;
  if (now - last < REFRESH_INTERVAL) return false;
  lastRefresh.set(key, now);
  return true;
}

setInterval(() => {
  const cutoff = Date.now() - REFRESH_INTERVAL * 4;
  for (const [k, t] of lastRefresh) if (t < cutoff) lastRefresh.delete(k);
}, 5 * 60 * 1000);

// ─── /table/:dbRootId/:tableName/rows ────────────────────────────────────────

const HEAD_TTL = 60_000;
const SLICE_ROW_TTL = 24 * 60 * 60 * 1000;

// Every walked tx yields a row, but only JSON-object data rows carry
// `__txHash`; failed/undecodable and non-JSON-data rows keep their hash under
// plain `txHash` (formatRow in chain/evm/reader.ts). Cursor and dedupe logic
// must resolve through both, never conclude anything from a row's shape.
function rowTxHash(row: Row): string | undefined {
  const r = row as { __txHash?: string; txHash?: string };
  return r.__txHash ?? r.txHash;
}

// `nextCursor` is derived by the caller from its tx-chain walk position, never
// from the decoded rows: a failed/undecodable tx at the page bottom has no
// `__txHash`, so a shape/count-based cursor would report end-of-history there
// and paging clients would silently skip everything older.
function buildRowsResponse(dbRootId: string, tableName: string, rows: Row[], limit: number, before: string | undefined, nextCursor: string | null) {
  const pageRows = rows.slice(0, limit);
  return {
    dbRootId,
    tableName,
    rows: pageRows,
    count: pageRows.length,
    limit,
    before: before || null,
    nextCursor,
  };
}

/** Continuation cursor for a head page rebuilt in place (/notify prepend,
 *  backgroundRefresh), paths that have no tx-chain walk of their own.
 *  A full page makes its last visible row the continuation point: everything
 *  at or above it has been walked. A short page dropped nothing, so the
 *  cursor from the entry's original walk still holds. Fall through the row's
 *  plain `txHash`, then the stored cursor; never null a valid walk cursor
 *  because of a decoded-row shape. */
function updateHeadCursor(entry: RowsCacheEntry, limit: number): string | null {
  const rows = entry.rows ?? [];
  if (rows.length === limit) {
    entry.nextCursor = rowTxHash(rows[rows.length - 1]) ?? entry.nextCursor ?? null;
  }
  return entry.nextCursor ?? null;
}

/** Rebuild a cache entry from a serialized /rows body (disk promote, stale
 *  fallback). Head pages keep `rows` and the walk-derived `nextCursor` so
 *  in-place rebuilds work; lastTimestamp stays undefined and gets stamped on
 *  the first refresh pass. */
function entryFromJson(json: string, isHead: boolean): RowsCacheEntry {
  if (!isHead) return { json };
  const body = JSON.parse(json) as { rows?: Row[]; nextCursor?: string | null };
  return { json, rows: body.rows ?? [], nextCursor: body.nextCursor ?? null };
}

function lazyIngestRows(network: string, dbRootId: string, tableName: string, rows: Row[]): void {
  if (rows.length === 0) return;
  void (async () => {
    try {
      for (const row of rows) {
        const txHash = (row as { __txHash?: string }).__txHash;
        if (!txHash) continue;
        await ingestRow({ row: row as Record<string, unknown>, txHash, dbrootLabel: dbRootId, tableLabel: tableName, network });
      }
    } catch (e) {
      console.warn("[catalog] lazy ingest failed:", e instanceof Error ? e.message : e);
    }
  })();
}

// ─── Durable row index glue ──────────────────────────────────────────────────

function toIndexEntry(network: string, dbRootId: string, tableName: string, row: Row): RowIndexEntry | null {
  const r = row as { __txHash?: string; __signer?: string; __blockTime?: number; __blockNumber?: number };
  if (!r.__txHash) return null;
  return {
    network, dbroot: dbRootId, tableName,
    txHash: r.__txHash,
    blockNumber: r.__blockNumber ?? null,
    blockTime: r.__blockTime ?? null,
    signer: r.__signer ?? null,
    rowJson: JSON.stringify(row),
  };
}

function recordLiveRows(network: string, dbRootId: string, tableName: string, rows: Row[]): void {
  const entries = rows
    .map((row) => toIndexEntry(network, dbRootId, tableName, row))
    .filter((e): e is RowIndexEntry => e !== null);
  if (entries.length === 0) return;
  recordRows(entries).catch((e) =>
    console.warn("[row-index] record failed:", e instanceof Error ? e.message : e));
}

/** Turn an index page into served rows: parse hydrated payloads, fetch the
 *  missing ones (parallel; the rpc-queue bounds concurrency), and persist
 *  what was fetched. "null" marks a tx confirmed non-decodable. */
async function hydrateIndexedRows(
  chain: EvmWrapper, network: string, dbRootId: string, tableName: string, page: IndexedRow[],
): Promise<Row[]> {
  const out = await Promise.all(page.map(async (e) => {
    if (e.row_json === "null") return null;
    if (e.row_json) {
      try { return JSON.parse(e.row_json) as Row; } catch { return null; }
    }
    let row: Row | null;
    try {
      row = await chain.readSingleRow(e.tx_hash);
    } catch (err) {
      if (err instanceof EvmVerificationError) {
        await recordRows([{
          network, dbroot: dbRootId, tableName, txHash: e.tx_hash,
          rowJson: "null",
        }]).catch(() => {});
      }
      // Transient RPC error: never write "null" sentinel to evm_row_index!
      return null;
    }
    await recordRows([{
      network, dbroot: dbRootId, tableName, txHash: e.tx_hash,
      rowJson: row ? JSON.stringify(row) : "null",
    }]).catch(() => {});
    return row;
  }));
  return out.filter((r): r is Row => r !== null);
}

async function fetchRowsCold(
  chain: EvmWrapper,
  network: string,
  dbRootId: string,
  tableName: string,
  key: string,
  limit: number,
  before: string | undefined,
  ttl: number,
): Promise<RowsCacheEntry> {
  // Deep pages: once the log backfill has fully enumerated the table, the
  // durable index answers `before` cursors in O(1) instead of re-walking the
  // tx-chain past the cursor.
  if (before) {
    const state = await getIndexState(network, dbRootId, tableName);
    if (state?.complete) {
      const page = await listIndexedRows(network, dbRootId, tableName, { limit, before });
      const rows = await hydrateIndexedRows(chain, network, dbRootId, tableName, page);
      // hydrateIndexedRows drops confirmed non-decodable txs, so the cursor
      // comes from the index page, not the served rows: a full page continues
      // from its last indexed tx, a short one ends the enumerated history.
      const nextCursor = page.length === limit ? page[page.length - 1].tx_hash : null;
      const json = JSON.stringify(buildRowsResponse(dbRootId, tableName, rows, limit, before, nextCursor));
      const entry: RowsCacheEntry = { json };
      rowsCache.set(key, entry, ttl);
      if (rows.length > 0) setDiskCache("rows", key, json, network).catch(() => {});
      console.log(`[rows] ${network}/${dbRootId}/${tableName} rows=${rows.length} (index)`);
      lazyIngestRows(network, dbRootId, tableName, rows);
      return entry;
    }
  }

  // SDK walks the tx-chain. Apply `before` cursor in-memory since the SDK
  // doesn't accept one yet (pull a window, slice past the cursor hash). An
  // unknown cursor serves the head page.
  const window = before ? limit * 4 : limit;
  const walked = await chain.readTableRows(dbRootId, tableName, { limit: window });
  const idx = before ? walked.findIndex((r) => rowTxHash(r) === before) : -1;
  const start = idx >= 0 ? idx + 1 : 0;
  const rows = walked.slice(start, start + limit);
  recordLiveRows(network, dbRootId, tableName, rows);

  // The walk itself knows whether history continues: a full window means the
  // tx-chain wasn't exhausted, a short one that the page consumed to its end
  // means it really was. Continue from the last row served (its hash is the
  // walk position), never from counting decoded rows.
  const exhausted = walked.length < window && start + rows.length >= walked.length;
  const nextCursor = rows.length > 0 && !exhausted ? rowTxHash(rows[rows.length - 1]) ?? null : null;

  const json = JSON.stringify(buildRowsResponse(dbRootId, tableName, rows, limit, before, nextCursor));
  const entry: RowsCacheEntry = before
    ? { json }
    : { json, rows, nextCursor, lastTimestamp: (await chain.getTableMetaCached(dbRootId, tableName))?.lastTimestamp ?? 0 };
  rowsCache.set(key, entry, ttl);
  if (rows.length > 0) setDiskCache("rows", key, json, network).catch(() => {});
  console.log(`[rows] ${network}/${dbRootId}/${tableName} rows=${rows.length}`);
  lazyIngestRows(network, dbRootId, tableName, rows);
  return entry;
}

async function backgroundRefresh(
  chain: EvmWrapper,
  network: string,
  dbRootId: string,
  tableName: string,
  key: string,
  limit: number,
  ttl: number,
): Promise<void> {
  const entry = rowsCache.get(key);
  if (!entry || !entry.rows) return;

  const meta = await chain.getTableMetaCached(dbRootId, tableName);
  if (!meta) return;

  if (meta.lastTimestamp === entry.lastTimestamp) return;

  // Cheap path: pull the newest head page and merge anything we haven't seen.
  let newRows: Row[] = [];
  try {
    newRows = await chain.readTableRows(dbRootId, tableName, { limit });
  } catch (e) {
    console.warn("[rows:bg] refresh fetch failed:", e instanceof Error ? e.message : e);
    return;
  }
  // Dedupe by rowTxHash, not `__txHash` alone: undecodable rows all have an
  // undefined `__txHash` and would collide into one Set slot, dropping rows.
  const existing = new Set(entry.rows.map(rowTxHash));
  const trulyNew = newRows.filter((r) => !existing.has(rowTxHash(r)));
  if (trulyNew.length === 0) {
    entry.lastTimestamp = meta.lastTimestamp;
    rowsCache.set(key, entry, ttl);
    return;
  }
  entry.rows = [...trulyNew, ...entry.rows].slice(0, limit);
  entry.lastTimestamp = meta.lastTimestamp;
  entry.json = JSON.stringify(buildRowsResponse(dbRootId, tableName, entry.rows, limit, undefined, updateHeadCursor(entry, limit)));
  rowsCache.set(key, entry, ttl);
  setDiskCache("rows", key, entry.json, network).catch(() => {});
  recordLiveRows(network, dbRootId, tableName, trulyNew);
  console.log(`[rows:bg] ${network}/${dbRootId}/${tableName} +${trulyNew.length}`);
}

// ─── /table/:dbRootId/:board/threads — derived bump feed ─────────────────────
// EVM has no feed PDA, so thread bump order is derived from the durable row
// index (board OPs + per-thread latest activity), not read from chain. See
// cache/row-index.ts listThreadFeed. Distinct last segment ("threads") so it
// never collides with /rows, /index, /thread/:threadName.
tableRouter.get("/:dbRootId/:board/threads", async (c) => {
  const dbRootId = c.req.param("dbRootId");
  const board = c.req.param("board");
  const chain = c.get("chain");
  const network = c.get("network");
  const limit = Math.min(Number(c.req.query("limit")) || 60, 200);

  // Keep the board table (OP rows) converging in the durable index; thread
  // tables get backfilled when opened. Feed reflects whatever is indexed.
  scheduleTableBackfill(
    { network, getProvider: chain.getProvider, config: chain.config },
    dbRootId, board,
  );

  try {
    const threads = await listThreadFeed(network, dbRootId, board, limit);
    return c.json({ threads, derived: true });
  } catch (e) {
    console.error(`[table] thread feed failed for ${dbRootId}/${board}:`, e instanceof Error ? e.message : e);
    return c.json({ error: "failed to build thread feed" }, 500);
  }
});

tableRouter.get("/:dbRootId/:tableName/rows", async (c) => {
  const dbRootId = c.req.param("dbRootId");
  const tableName = c.req.param("tableName");
  const chain = c.get("chain");
  const network = c.get("network");
  const limit = Math.min(Number(c.req.query("limit")) || 50, 100);
  const before = c.req.query("before") || undefined;
  const fresh = isFreshParam(c.req.query("fresh"));

  const key = cacheKey(network, dbRootId, tableName, String(limit), before || "");
  const isHead = !before;
  const ttl = isHead ? HEAD_TTL : TTL.ROWS;

  // Keep the durable index converging toward full enumeration for any table
  // that gets read (throttled + deduped inside; background rpc priority).
  scheduleTableBackfill(
    { network, getProvider: chain.getProvider, config: chain.config },
    dbRootId, tableName,
  );

  if (!fresh) {
    const mem = rowsCache.get(key);
    if (mem) {
      if (isHead && shouldRefresh(key)) {
        deduped(inflight, rowsInflightKey("refresh", key), () =>
          backgroundRefresh(chain, network, dbRootId, tableName, key, limit, ttl),
        ).catch(() => {});
      }
      return respondWithEtag(c, { ...JSON.parse(mem.json), cached: true }, etagFor(mem.json));
    }

    const disk = await getDiskCache("rows", key, network);
    if (disk) {
      const json = disk.toString("utf8");
      const entry = entryFromJson(json, isHead);
      rowsCache.set(key, entry, ttl);
      if (isHead && entry.rows) lazyIngestRows(network, dbRootId, tableName, entry.rows);
      return respondWithEtag(c, { ...JSON.parse(json), cached: true }, etagFor(json));
    }
  }

  try {
    const entry = await deduped(inflight, rowsInflightKey("fetch", key), () =>
      fetchRowsCold(chain, network, dbRootId, tableName, key, limit, before, ttl),
    );
    return respondWithEtag(c, { ...JSON.parse(entry.json), cached: false }, etagFor(entry.json));
  } catch (e) {
    const message = e instanceof Error ? e.message : "unknown error";
    if (message.includes("Table not found") || message.includes("DbRoot not found")) {
      return c.json({ error: "table not found", dbRootId, tableName }, 404);
    }
    if (fresh) {
      console.warn(`[table] fresh read failed for ${dbRootId}/${tableName}:`, message);
      return c.json({ error: "fresh table read unavailable", dbRootId, tableName }, 503);
    }
    const stale = await getDiskCache("rows", key, network);
    if (stale) {
      const json = stale.toString("utf8");
      const entry = entryFromJson(json, isHead);
      rowsCache.set(key, entry, ttl);
      console.warn(`[table] RPC failed for ${dbRootId}/${tableName}, serving stale`);
      return respondWithEtag(c, { ...JSON.parse(json), cached: true }, etagFor(json));
    }
    console.error(`[table] failed:`, message);
    return c.json({ error: "failed to read table" }, 500);
  }
});

// ─── /table/:dbRootId/:tableName/subscribe (SSE) ─────────────────────────────

const subscribers = new Map<string, Set<SSEStreamingApi>>();

function subKey(network: string, dbRootId: string, tableName: string): string {
  return `${network}::${dbRootId}::${tableName}`;
}

function publishToSubscribers(network: string, dbRootId: string, tableName: string, row: Row): void {
  const set = subscribers.get(subKey(network, dbRootId, tableName));
  if (!set || set.size === 0) return;
  const data = JSON.stringify({ row });
  for (const stream of set) stream.writeSSE({ event: "row", data }).catch(() => {});
}

tableRouter.get("/:dbRootId/:tableName/subscribe", (c) => {
  const dbRootId = c.req.param("dbRootId");
  const tableName = c.req.param("tableName");
  const network = c.get("network");

  return streamSSE(c, async (stream) => {
    const k = subKey(network, dbRootId, tableName);
    let set = subscribers.get(k);
    if (!set) { set = new Set(); subscribers.set(k, set); }
    set.add(stream);

    await stream.writeSSE({ event: "hello", data: JSON.stringify({ dbRootId, tableName, network }) });
    try {
      while (!stream.aborted) {
        await stream.sleep(30_000);
        if (stream.aborted) break;
        await stream.writeSSE({ event: "ping", data: "{}" });
      }
    } finally {
      set.delete(stream);
      if (set.size === 0) subscribers.delete(k);
    }
  });
});

// ─── /table/:dbRootId/:feedName/thread/:threadName ──────────────────────────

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

/** Read a table's rows from the durable index (payload from row_json), so
 *  notified/indexed rows are served without a cold chain walk. */
async function indexedAsRows(
  network: string, dbRootId: string, tableName: string, limit: number,
): Promise<Array<Record<string, unknown>>> {
  const idx = await listIndexedRows(network, dbRootId, tableName, { limit });
  const out: Array<Record<string, unknown>> = [];
  for (const r of idx) {
    if (!r.row_json) continue;
    try {
      const row = JSON.parse(r.row_json) as Record<string, unknown>;
      row.__txHash = r.tx_hash;
      if (r.signer && !row.__signer) row.__signer = r.signer;
      if (r.block_time != null && row.__blockTime == null) row.__blockTime = r.block_time;
      out.push(row);
    } catch { /* skip undecodable */ }
  }
  return out;
}

tableRouter.get("/:dbRootId/:feedName/thread/:threadName", async (c) => {
  const dbRootId = c.req.param("dbRootId");
  const feedName = c.req.param("feedName");
  const threadName = c.req.param("threadName");
  const chain = c.get("chain");
  const network = c.get("network");
  const replyLimit = Math.min(Number(c.req.query("replyLimit")) || 100, 500);
  const feedScan = Math.min(Number(c.req.query("feedScan")) || 100, 500);

  const key = `thread:${JSON.stringify([network, dbRootId, feedName, threadName, replyLimit, feedScan])}`;

  async function fetchThread(): Promise<RowsCacheEntry> {
    const read = {};
    threadReads.set(key, read);
    try {
      // Serve from the durable index first (notified/indexed rows, no cold walk);
      // fall back to a chain walk only if the index has nothing yet.
      let feedRows = await indexedAsRows(network, dbRootId, feedName, feedScan);
      let threadRows = await indexedAsRows(network, dbRootId, threadName, replyLimit);
      if (feedRows.length === 0) {
        feedRows = (await chain.readTableRows(dbRootId, feedName, { limit: feedScan }).catch(() => [])) as Array<Record<string, unknown>>;
        if (feedRows.length) recordLiveRows(network, dbRootId, feedName, feedRows as Row[]);
      }
      if (threadRows.length === 0) {
        threadRows = (await chain.readTableRows(dbRootId, threadName, { limit: replyLimit }).catch(() => [])) as Array<Record<string, unknown>>;
        if (threadRows.length) recordLiveRows(network, dbRootId, threadName, threadRows as Row[]);
      }

      // The OP lives in the feed (board) table. Match this thread by whichever
      // key the client wrote: threadPda / threadSeed (iq-chan) or threadName.
      const belongs = (r: Record<string, unknown>) => {
        const t = (r.threadName ?? r.threadPda ?? r.threadSeed) as string | undefined;
        return t === threadName;
      };
      const op = pickOp(feedRows.filter(belongs))
        ?? pickOp(threadRows)
        ?? null;

      const opTx = (op as { __txHash?: string } | null)?.__txHash;
      const replies = threadRows
        .filter((r) => (r as { __txHash?: string }).__txHash !== opTx)
        .sort((a, b) => ((a as { time?: number }).time ?? 0) - ((b as { time?: number }).time ?? 0));

      const json = JSON.stringify({
        dbRootId, feedName, threadName,
        op, replies, totalReplies: replies.length,
      });
      const entry: RowsCacheEntry = { json };
      if (threadReads.get(key) === read) rowsCache.set(key, entry, HEAD_TTL);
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
    console.error(`[thread] failed:`, e instanceof Error ? e.message : e);
    return c.json({ error: "failed to read thread" }, 500);
  }
});

// ─── /table/:dbRootId/:tableName/index ───────────────────────────────────────

const INDEX_TTL = 2 * 60 * 1000;
const INDEX_MAX_ROWS = 10000;

tableRouter.get("/:dbRootId/:tableName/index", async (c) => {
  const dbRootId = c.req.param("dbRootId");
  const tableName = c.req.param("tableName");
  const chain = c.get("chain");
  const network = c.get("network");
  const key = cacheKey(network, "index", dbRootId, tableName);

  async function fetchIndex(): Promise<string> {
    // Fully-backfilled tables answer from the durable index (no chain walk);
    // it also lists rows the pointer walk cannot reach (orphaned tails).
    const state = await getIndexState(network, dbRootId, tableName);
    if (state?.complete) {
      const page = await listIndexedRows(network, dbRootId, tableName, { limit: INDEX_MAX_ROWS });
      const txHashes = page.map((r) => r.tx_hash);
      const json = JSON.stringify({ dbRootId, tableName, txHashes, total: txHashes.length });
      indexCache.set(key, json, INDEX_TTL);
      setDiskCache("index", key, json, network).catch(() => {});
      return json;
    }
    const rows = await chain.readTableRows(dbRootId, tableName, { limit: INDEX_MAX_ROWS });
    recordLiveRows(network, dbRootId, tableName, rows);
    const txHashes = rows.map((r) => (r as { __txHash?: string }).__txHash).filter(Boolean);
    const json = JSON.stringify({ dbRootId, tableName, txHashes, total: txHashes.length });
    indexCache.set(key, json, INDEX_TTL);
    setDiskCache("index", key, json, network).catch(() => {});
    return json;
  }

  const mem = indexCache.get(key);
  if (mem) return c.json({ ...JSON.parse(mem), cached: true });

  const disk = await getDiskCache("index", key, network);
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
    if (message.includes("Table not found")) return c.json({ error: "table not found" }, 404);
    console.error("[table/index] failed:", message);
    return c.json({ error: "failed to fetch index" }, 500);
  }
});

// ─── /table/:dbRootId/:tableName/slice ───────────────────────────────────────

const SLICE_MAX = 50;

tableRouter.get("/:dbRootId/:tableName/slice", async (c) => {
  const dbRootId = c.req.param("dbRootId");
  const tableName = c.req.param("tableName");
  const chain = c.get("chain");
  const network = c.get("network");
  const sigsParam = c.req.query("sigs") || c.req.query("txHashes");
  if (!sigsParam) return c.json({ error: "sigs query parameter required" }, 400);

  const hashes = sigsParam.split(",").filter(Boolean);
  if (hashes.length === 0) return c.json({ error: "no tx hashes provided" }, 400);
  if (hashes.length > SLICE_MAX) return c.json({ error: `max ${SLICE_MAX} hashes per request` }, 400);
  for (const h of hashes) if (!isTxHash(h)) return c.json({ error: `invalid tx hash: ${h}` }, 400);

  const key = cacheKey(network, "slice", dbRootId, tableName, ...hashes);

  async function fetchSlice(): Promise<string> {
    const rows: Row[] = [];
    const uncached: string[] = [];

    for (const h of hashes) {
      const rowKey = cacheKey(network, "row", h);
      const mem = sliceCache.get(rowKey);
      if (mem) {
        if (mem !== "null") rows.push(JSON.parse(mem));
        continue;
      }
      const disk = await getDiskCache("meta", rowKey, network);
      if (disk) {
        const json = disk.toString("utf8");
        sliceCache.set(rowKey, json, SLICE_ROW_TTL);
        if (json !== "null") rows.push(JSON.parse(json));
        continue;
      }
      uncached.push(h);
    }

    for (const h of uncached) {
      let row: Row | null;
      try {
        row = await chain.readSingleRow(h, { dbRootId, tableName });
      } catch (err) {
        if (err instanceof EvmVerificationError) {
          // Verified foreign/reverted tx: never record in evm_row_index.
          continue;
        }
        // Transient RPC error: never negative-cache "null".
        continue;
      }
      const rowKey = cacheKey(network, "row", h);
      if (row) {
        const rowJson = JSON.stringify(row);
        sliceCache.set(rowKey, rowJson, SLICE_ROW_TTL);
        setDiskCache("meta", rowKey, rowJson, network).catch(() => {});
        recordLiveRows(network, dbRootId, tableName, [row]);
        rows.push(row);
      } else {
        sliceCache.set(rowKey, "null", SLICE_ROW_TTL);
      }
    }

    const order = new Map(hashes.map((s, i) => [s, i]));
    rows.sort((a, b) => {
      const aIdx = order.get((a as { __txHash?: string }).__txHash || "") ?? 999;
      const bIdx = order.get((b as { __txHash?: string }).__txHash || "") ?? 999;
      return aIdx - bIdx;
    });

    return JSON.stringify({ dbRootId, tableName, rows, count: rows.length });
  }

  try {
    const json = await deduped(inflight, key, fetchSlice);
    return c.json({ ...JSON.parse(json), cached: false });
  } catch (e) {
    console.error("[table/slice] failed:", e instanceof Error ? e.message : e);
    return c.json({ error: "failed to decode rows" }, 500);
  }
});

// ─── /table/:dbRootId/:tableName/meta ────────────────────────────────────────

tableRouter.get("/:dbRootId/:tableName/meta", async (c) => {
  const dbRootId = c.req.param("dbRootId");
  const tableName = c.req.param("tableName");
  const chain = c.get("chain");
  try {
    const meta = await chain.getTableMetaCached(dbRootId, tableName);
    if (!meta) return c.json({ error: "table not found" }, 404);
    return c.json(meta);
  } catch {
    return c.json({ error: "failed to decode table" }, 500);
  }
});

// ─── POST /table/:dbRootId/:tableName/notify ─────────────────────────────────

tableRouter.post("/:dbRootId/:tableName/notify", async (c) => {
  const dbRootId = c.req.param("dbRootId");
  const tableName = c.req.param("tableName");
  const chain = c.get("chain");
  const network = c.get("network");
  const parsedBody = await readJsonBodyWithLimit<{ txHash?: unknown; txSignature?: unknown; signer?: unknown }>(c.req.raw);
  if (!parsedBody.ok) {
    return c.json({ error: parsedBody.error }, parsedBody.status);
  }
  const body = parsedBody.body;
  const txHash = (typeof body.txHash === "string" ? body.txHash : typeof body.txSignature === "string" ? body.txSignature : undefined);
  const signer = typeof body.signer === "string" ? body.signer : undefined;

  if (!txHash || !isTxHash(txHash)) return c.json({ error: "valid txHash required" }, 400);

  // /notify is unauthenticated: verify contract, receipt.status === 1, chainId,
  // blockHash, DbCodeInEvent log, and (dbRootId, tableName) ownership before indexing.
  let row: Row | null = null;
  try {
    row = await chain.readSingleRow(txHash, { dbRootId, tableName });
  } catch (err) {
    if (err instanceof EvmVerificationError) {
      const proof = evaluateNotifyProof({
        chain: "evm",
        bodyBytes: parsedBody.bytes,
        txFound: true,
        receiptSucceeded: err.code !== "tx_reverted" && err.code !== "missing_receipt",
        contractMatched: err.code !== "wrong_contract" && err.code !== "wrong_chain",
        tableMatched: err.code !== "wrong_table" && err.code !== "missing_event" && err.code !== "not_table_write",
      });
      return c.json({ error: err.message, code: err.code }, proof.status as 400);
    }
    row = null;
  }

  // Defer user-asset invalidation until after tx verification passes.
  if (signer && isEvmAddress(signer)) invalidateUserAssets(signer, network);

  if (!row) {
    invalidateThreads(network, dbRootId, tableName);
    for (let limit = 1; limit <= 100; limit++) {
      const key = cacheKey(network, dbRootId, tableName, String(limit), "");
      rowsCache.delete(key);
      lastRefresh.delete(key);
    }
    return c.json({ ok: true, cached: false });
  }

  const rowJson = JSON.stringify(row);
  const rowKey = cacheKey(network, "row", txHash);
  sliceCache.set(rowKey, rowJson, SLICE_ROW_TTL);
  setDiskCache("meta", rowKey, rowJson, network).catch(() => {});
  // A successful acknowledgement guarantees the next indexed feed/thread read
  // can see this row. Background persistence races the posting client's refresh.
  const entry = toIndexEntry(network, dbRootId, tableName, row);
  try {
    if (entry) await recordRows([entry]);
  } catch (e) {
    console.error("[notify] row-index write failed:", e instanceof Error ? e.message : e);
    return c.json({ error: "failed to index notified row" }, 503);
  }
  invalidateThreads(network, dbRootId, tableName);

  for (let limit = 1; limit <= 100; limit++) {
    const key = cacheKey(network, dbRootId, tableName, String(limit), "");
    const existing = rowsCache.get(key);
    if (!existing || !existing.rows) continue;
    if (existing.rows.some((r) => rowTxHash(r) === txHash)) continue;
    existing.rows.unshift(row);
    existing.rows = existing.rows.slice(0, limit);
    existing.json = JSON.stringify(buildRowsResponse(dbRootId, tableName, existing.rows, limit, undefined, updateHeadCursor(existing, limit)));
    rowsCache.set(key, existing, HEAD_TTL);
  }

  const now = Date.now();
  for (let limit = 1; limit <= 100; limit++) {
    lastRefresh.set(cacheKey(network, dbRootId, tableName, String(limit), ""), now);
  }

  publishToSubscribers(network, dbRootId, tableName, row);

  (async () => {
    try {
      await ingestRow({ row, txHash, dbrootLabel: dbRootId, tableLabel: tableName, network });
    } catch {}
  })();

  return c.json({ ok: true, cached: true });
});

// ─── /table/dbroot ───────────────────────────────────────────────────────────
// Single-dbroot inspector; ?id= so any dbRootId can be inspected.

const dbrootSingleCache = new MemoryCache<string>(20);
const DBROOT_TTL = 5 * 60 * 1000;

tableRouter.get("/dbroot", async (c) => {
  const id = c.req.query("id");
  if (!id) return c.json({ error: "id query parameter required" }, 400);
  const chain = c.get("chain");
  const network = c.get("network");
  const cacheKeyStr = `${network}:dbroot:${id}`;
  const cached = dbrootSingleCache.get(cacheKeyStr);
  if (cached) return c.json(JSON.parse(cached));

  try {
    const root = await chain.getTablelistFromRoot(id);
    const result = {
      id,
      creator: root.creator ?? null,
      tables: root.tables,
      globalTables: root.globalTables,
      tableCreationFeeOverride: root.tableCreationFeeOverride.toString(),
      tableCreationFeeIsSet: root.tableCreationFeeIsSet,
    };
    const json = JSON.stringify(result);
    dbrootSingleCache.set(cacheKeyStr, json, DBROOT_TTL);
    return c.json(result);
  } catch (e) {
    console.error("[dbroot] failed:", e instanceof Error ? e.message : e);
    return c.json({ error: "failed to read dbRoot" }, 500);
  }
});

// ─── Cache stats ─────────────────────────────────────────────────────────────

tableRouter.get("/cache/stats", async (c) => {
  const durable = await rowIndexStats().catch(() => null);
  return c.json({
    rows: { entries: rowsCache.size(), ttl: HEAD_TTL },
    index: { entries: indexCache.size(), ttl: INDEX_TTL },
    slice: { entries: sliceCache.size(), ttl: SLICE_ROW_TTL },
    inflight: inflight.size,
    refreshThrottles: lastRefresh.size,
    rowIndex: durable,
  });
});

export { rowsCache, indexCache, sliceCache, inflight };
