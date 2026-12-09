import { Hono } from "hono";
import {
  INLINE_MEDIA_MAX_BYTES,
  MEDIA_TYPES,
  MemoryCache,
  TTL,
  deduped,
  formatContentDigest,
  formatIqDigest,
  getMaxMediaBytes,
  getMaxMediaMib,
  hasMediaOnDisk,
  readMediaDiskEntry,
  streamMediaToDisk,
  type MediaDiskRecord,
} from "../cache";
import type { Priority } from "../chain/rpc-queue";
import type { StagedMediaResult } from "../chain/solana/staged-ingest";
import type { ChainWrapper } from "../chain/wrappers";
import { isSolanaId, isTxHash } from "../utils";
import { parseRange } from "./site";

export { INLINE_MEDIA_MAX_BYTES, MEDIA_TYPES, getMaxMediaBytes, getMaxMediaMib };

export const MAX_PREWARM_CONCURRENCY = 2;
export const MAX_PREWARM_PENDING = 8;

export type MediaChain = {
  kind: ChainWrapper["kind"];
  network: string;
  readSingleRow: (id: string, preloaded?: undefined, priority?: Priority) => Promise<Record<string, unknown> | null>;
  declaredEncodedSize?: (id: string) => Promise<number | null>;
  readStagedMedia?: (id: string, priority?: Priority) => Promise<StagedMediaResult | null>;
};

export type MediaEntry = MediaDiskRecord;

type MediaLoadError = { ok: false; status: 400 | 404 | 413 | 415 | 422 | 502; error: string };
type MediaLoadResult = { ok: true; media: MediaEntry; diskWrite?: Promise<void> } | MediaLoadError;

// Only holds small media (<= 8 MiB) in RAM. Larger files stream directly from disk.
export const mediaCache = new MemoryCache<MediaEntry>(16);
// Remember permanent 415 refusals so bad inscriptions are not rebuilt per request.
const refused = new MemoryCache<string>(2000);
const inflight = new Map<string, Promise<MediaLoadResult>>();
// Large files being rebuilt right now. The first request starts the rebuild
// and returns 202; subsequent askers get 202 immediately without duplicating work.
const preparing = new Set<string>();
const PREPARING = { status: "preparing", retryAfterSeconds: 5 };

// Large rebuilds wait their turn one at a time so they never pile up; small
// rebuilds skip the queue and are always served first.
export const LARGE_ENCODED_BYTES = 8 * 1024 * 1024;
let largeTail: Promise<unknown> = Promise.resolve();
export function oneLargeAtATime<T>(work: () => Promise<T>): Promise<T> {
  const run = largeTail.then(work, work);
  largeTail = run.catch(() => {});
  return run;
}

interface PrewarmJob {
  id: string;
  key: string;
  chain: MediaChain;
}

let activePrewarms = 0;
const prewarmQueue: PrewarmJob[] = [];
const activePrewarmKeys = new Set<string>();
const queuedPrewarmKeys = new Set<string>();
const prewarmCounters = {
  scheduled: 0,
  completed: 0,
  skipped: 0,
  dropped: 0,
  failed: 0,
};

function isValidMediaId(id: string, kind: MediaChain["kind"]): boolean {
  return kind === "solana" ? id.length >= 80 && isSolanaId(id) : isTxHash(id);
}

function mediaKey(network: string, id: string): string {
  return `${network}:media:${id}`;
}

function maybeCacheSmallMedia(key: string, media: MediaEntry): void {
  if (media.byteLength <= INLINE_MEDIA_MAX_BYTES && media.bytes) {
    mediaCache.set(key, media, TTL.META_IMMUTABLE);
  }
}

function recordRefusal(key: string, result: MediaLoadResult): MediaLoadResult {
  if (!result.ok && result.status === 415) {
    refused.set(key, result.error, TTL.META_IMMUTABLE);
  }
  return result;
}

function fetchMediaFromChain(
  id: string,
  chain: MediaChain,
  key: string,
  priority: Priority,
  large = false,
): Promise<MediaLoadResult> {
  return deduped(inflight, key, async (): Promise<MediaLoadResult> => {
    if (chain.kind === "solana" && chain.readStagedMedia) {
      try {
        const staged = await chain.readStagedMedia(id, priority);
        if (staged) {
          const streamed = await streamMediaToDisk(id, chain.network, staged.body);
          if (!streamed.ok) return recordRefusal(key, streamed);
          maybeCacheSmallMedia(key, streamed.media);
          await staged.cleanup().catch(() => {});
          return { ok: true, media: streamed.media };
        }
      } catch (e) {
        console.warn(
          `[media:staged] failed for ${id.slice(0, 12)}..., falling back to chain read:`,
          e instanceof Error ? e.message : e,
        );
      }
    }

    let row: Record<string, unknown> | null;
    try {
      const doRead = () =>
        priority === "background"
          ? chain.readSingleRow(id, undefined, "background")
          : chain.readSingleRow(id);
      row = await (large ? oneLargeAtATime(doRead) : doRead());
    } catch {
      return { ok: false, status: 502, error: "could not read inscription" };
    }
    if (!row) return { ok: false, status: 404, error: "inscription not found" };
    const streamed = await streamMediaToDisk(id, chain.network, row.body ?? row.data);
    if (!streamed.ok) return recordRefusal(key, streamed);
    maybeCacheSmallMedia(key, streamed.media);
    return { ok: true, media: streamed.media };
  });
}

export async function loadMedia(
  id: string,
  chain: MediaChain,
  priority: Priority = "interactive",
): Promise<MediaLoadResult> {
  if (!isValidMediaId(id, chain.kind)) {
    return { ok: false, status: 400, error: "invalid transaction ID" };
  }
  const key = mediaKey(chain.network, id);
  const no = refused.get(key);
  if (no) return { ok: false, status: 415, error: no };

  const cached = mediaCache.get(key);
  if (cached) {
    if (cached.byteLength > getMaxMediaBytes()) {
      return { ok: false, status: 413, error: `media exceeds the ${getMaxMediaMib()} MiB limit` };
    }
    return { ok: true, media: cached };
  }

  const active = inflight.get(key);
  if (active) return active;

  // Media is stored as raw decoded binary (.bin + .meta.json) on disk once
  // validated. Small media (<= 8 MiB) may warm mediaCache; larger media is
  // served zero-copy straight from disk via Bun.file().slice().
  const stored = await readMediaDiskEntry(id, chain.network, { loadInlineBytes: true });
  if (stored !== null) {
    if (!stored.ok) return recordRefusal(key, stored);
    maybeCacheSmallMedia(key, stored.media);
    return { ok: true, media: stored.media };
  }

  const hit = mediaCache.get(key);
  if (hit) {
    if (hit.byteLength > getMaxMediaBytes()) {
      return { ok: false, status: 413, error: `media exceeds the ${getMaxMediaMib()} MiB limit` };
    }
    return { ok: true, media: hit };
  }

  return fetchMediaFromChain(id, chain, key, priority);
}

function startPrewarm(job: PrewarmJob): void {
  activePrewarms++;
  activePrewarmKeys.add(job.key);
  void runPrewarm(job);
}

function drainPrewarmQueue(): void {
  while (activePrewarms < MAX_PREWARM_CONCURRENCY && prewarmQueue.length > 0) {
    const next = prewarmQueue.shift()!;
    queuedPrewarmKeys.delete(next.key);
    if (mediaCache.get(next.key) || refused.get(next.key) || preparing.has(next.key) || inflight.has(next.key) || activePrewarmKeys.has(next.key)) {
      prewarmCounters.skipped++;
      continue;
    }
    startPrewarm(next);
  }
}

async function runPrewarm(job: PrewarmJob): Promise<void> {
  try {
    if (mediaCache.get(job.key) || refused.get(job.key) || preparing.has(job.key) || inflight.has(job.key)) {
      prewarmCounters.skipped++;
      return;
    }
    const onDisk = await hasMediaOnDisk(job.id, job.chain.network);
    if (onDisk) {
      prewarmCounters.skipped++;
      return;
    }
    if (mediaCache.get(job.key) || refused.get(job.key) || preparing.has(job.key) || inflight.has(job.key)) {
      prewarmCounters.skipped++;
      return;
    }
    const large = ((await job.chain.declaredEncodedSize?.(job.id)) ?? 0) > LARGE_ENCODED_BYTES;
    const result = await fetchMediaFromChain(job.id, job.chain, job.key, "background", large);
    if (!result.ok) {
      prewarmCounters.failed++;
      console.warn(`[media:prewarm] skipped ${job.id.slice(0, 12)}... (${result.status}: ${result.error})`);
      return;
    }
    if (result.diskWrite) await result.diskWrite;
    prewarmCounters.completed++;
  } catch (e) {
    prewarmCounters.failed++;
    console.warn(`[media:prewarm] failed ${job.id.slice(0, 12)}...:`, e instanceof Error ? e.message : e);
  } finally {
    activePrewarmKeys.delete(job.key);
    activePrewarms--;
    drainPrewarmQueue();
  }
}

// Non-blocking background prewarm for newly-notified media rows. Shares the
// exact cache, inflight dedup map, size limit, allowlist, and base64 checks
// with GET /media/:id while staying bounded against unauthenticated /notify spam.
export function prewarmMedia(id: string, chain: MediaChain): boolean {
  if (!isValidMediaId(id, chain.kind)) {
    prewarmCounters.skipped++;
    return false;
  }
  const key = mediaKey(chain.network, id);
  if (mediaCache.get(key) || refused.get(key) || preparing.has(key) || inflight.has(key) || activePrewarmKeys.has(key) || queuedPrewarmKeys.has(key)) {
    prewarmCounters.skipped++;
    return false;
  }
  if (activePrewarms >= MAX_PREWARM_CONCURRENCY && prewarmQueue.length >= MAX_PREWARM_PENDING) {
    prewarmCounters.dropped++;
    console.warn(`[media:prewarm] dropped ${id.slice(0, 12)}... (active=${activePrewarms}, pending=${prewarmQueue.length})`);
    return false;
  }
  prewarmCounters.scheduled++;
  if (activePrewarms < MAX_PREWARM_CONCURRENCY) {
    startPrewarm({ id, key, chain });
  } else {
    queuedPrewarmKeys.add(key);
    prewarmQueue.push({ id, key, chain });
  }
  return true;
}

export function getPrewarmStats() {
  return {
    active: activePrewarms,
    pending: prewarmQueue.length,
    maxConcurrency: MAX_PREWARM_CONCURRENCY,
    maxPending: MAX_PREWARM_PENDING,
    ...prewarmCounters,
  };
}

export function resetPrewarmState(): void {
  prewarmQueue.length = 0;
  queuedPrewarmKeys.clear();
  prewarmCounters.scheduled = 0;
  prewarmCounters.completed = 0;
  prewarmCounters.skipped = 0;
  prewarmCounters.dropped = 0;
  prewarmCounters.failed = 0;
}

export const mediaRouter = new Hono<{ Variables: { chain: MediaChain } }>();

mediaRouter.get("/:id", async (c) => {
  const id = c.req.param("id");
  const chain = c.get("chain");
  if (!isValidMediaId(id, chain.kind)) {
    return c.json({ error: "invalid transaction ID" }, 400);
  }
  const key = mediaKey(chain.network, id);
  const no = refused.get(key);
  if (no) return c.json({ error: no }, 415);

  const comeBack = () =>
    c.json(PREPARING, 202, {
      "Retry-After": String(PREPARING.retryAfterSeconds),
      "Cache-Control": "no-store",
      "Access-Control-Allow-Origin": "*",
    });
  if (preparing.has(key)) return comeBack();

  let result: MediaLoadResult | null = null;
  const cached = mediaCache.get(key);
  if (cached) {
    if (cached.byteLength > getMaxMediaBytes()) {
      result = { ok: false, status: 413, error: `media exceeds the ${getMaxMediaMib()} MiB limit` };
    } else {
      result = { ok: true, media: cached };
    }
  }
  if (!result) {
    const active = inflight.get(key);
    if (active) {
      result = await active;
    }
  }
  if (!result) {
    const stored = await readMediaDiskEntry(id, chain.network, { loadInlineBytes: true });
    if (stored !== null) {
      if (!stored.ok) {
        result = recordRefusal(key, stored);
      } else {
        maybeCacheSmallMedia(key, stored.media);
        result = { ok: true, media: stored.media };
      }
    }
  }
  if (!result) {
    if (((await chain.declaredEncodedSize?.(id)) ?? 0) > LARGE_ENCODED_BYTES) {
      if (!preparing.has(key)) {
        preparing.add(key);
        fetchMediaFromChain(id, chain, key, "interactive", true)
          .catch(() => {})
          .finally(() => preparing.delete(key));
      }
      return comeBack();
    }
    result = await fetchMediaFromChain(id, chain, key, "interactive", false);
  }

  if (!result.ok) return c.json({ error: result.error }, result.status);
  const { media } = result;
  const reprDigest = formatContentDigest(media.sha256);
  const headers: Record<string, string> = {
    "Content-Type": media.mime,
    "X-Content-Type-Options": "nosniff",
    "Content-Security-Policy": "default-src 'none'; sandbox",
    "Cache-Control": "public, max-age=31536000, immutable",
    "Accept-Ranges": "bytes",
    "Access-Control-Allow-Origin": "*",
    "Access-Control-Expose-Headers": "Content-Digest, Repr-Digest, X-IQ-Digest, Content-Range, Content-Length, Accept-Ranges",
    "Repr-Digest": reprDigest,
  };
  const requested = c.req.header("Range");
  const range = parseRange(requested, media.byteLength);
  if (requested && !range) {
    return new Response(null, {
      status: 416,
      headers: { ...headers, "Content-Range": `bytes */${media.byteLength}` },
    });
  }
  if (range) {
    headers["Content-Range"] = `bytes ${range.start}-${range.end}/${media.byteLength}`;
    headers["Content-Length"] = String(range.end - range.start + 1);
  } else {
    // Per RFC 9530 Section 3, Content-Digest (and X-IQ-Digest) cover the full
    // transmitted message body on 200 OK; partial 206 and empty 416 responses
    // emit Repr-Digest only so zero-copy Range streaming never mismatches.
    headers["Content-Digest"] = reprDigest;
    headers["X-IQ-Digest"] = formatIqDigest(media.sha256);
    headers["Content-Length"] = String(media.byteLength);
  }

  // Fast in-memory path for small media (<= 8 MiB); zero-copy disk slice for large media.
  if (media.bytes) {
    const slice = range ? media.bytes.subarray(range.start, range.end + 1) : media.bytes;
    const view = slice.buffer instanceof ArrayBuffer
      ? new Uint8Array(slice.buffer, slice.byteOffset, slice.byteLength)
      : new Uint8Array(slice);
    return new Response(view, {
      status: range ? 206 : 200,
      headers,
    });
  }

  const file = Bun.file(media.binPath);
  const body = range ? file.slice(range.start, range.end + 1) : file;
  return new Response(body, { status: range ? 206 : 200, headers });
});
