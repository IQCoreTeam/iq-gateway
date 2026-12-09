import { Hono } from "hono";
import {
  INLINE_MEDIA_MAX_BYTES,
  MemoryCache,
  TTL,
  deduped,
  getMaxMediaBytes,
  getMaxMediaMib,
  hasMediaOnDisk,
  readMediaDiskEntry,
  streamMediaToDisk,
  type MediaDiskRecord,
} from "../cache";
import {
  getBlockedContent,
  blockedContentResponse,
  isContentBlocked,
  registerModerationPurgeHook,
} from "../cache/moderation";
import { buildVerifiabilityHeaders, etagMatches } from "../http-verifiability";
import type { Priority } from "../chain/rpc-queue";
import type { StagedMediaResult } from "../chain/solana/staged-ingest";
import type { ChainWrapper } from "../chain/wrappers";
import { isValidSolanaSignature, isTxHash } from "../utils";
import { parseRange } from "./site";

export const MAX_PREWARM_CONCURRENCY = 2;
export const MAX_PREWARM_PENDING = 8;

export interface MediaChain {
  kind: ChainWrapper["kind"];
  network: string;
  readSingleRow: (id: string, preloaded?: undefined, priority?: Priority) => Promise<Record<string, unknown> | null>;
  readStagedMedia?: (id: string, priority?: Priority) => Promise<StagedMediaResult | null>;
}

type MediaLoadResult =
  | { ok: true; media: MediaDiskRecord }
  | { ok: false; status: 400 | 404 | 413 | 415 | 422 | 451 | 502; error: string };

// Holds only small media (<= 8 MiB) in RAM; larger files stream zero-copy from disk.
export const mediaCache = new MemoryCache<MediaDiskRecord>(16);
const inflight = new Map<string, Promise<MediaLoadResult>>();

registerModerationPurgeHook((id) => {
  for (const entry of mediaCache.snapshot(false)) {
    if (entry.key.includes(id)) mediaCache.delete(entry.key);
  }
});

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
  return kind === "solana" ? isValidSolanaSignature(id) : isTxHash(id);
}

function mediaKey(network: string, id: string): string {
  return `${network}:media:${id}`;
}

function maybeCacheSmallMedia(key: string, media: MediaDiskRecord): void {
  if (media.byteLength <= INLINE_MEDIA_MAX_BYTES && media.bytes) {
    mediaCache.set(key, media, TTL.META_IMMUTABLE);
  }
}

function fetchMediaFromChain(
  id: string,
  chain: MediaChain,
  key: string,
  priority: Priority,
): Promise<MediaLoadResult> {
  return deduped(inflight, key, async (): Promise<MediaLoadResult> => {
    if (chain.kind === "solana" && chain.readStagedMedia) {
      try {
        const staged = await chain.readStagedMedia(id, priority);
        if (staged) {
          const streamed = await streamMediaToDisk(id, chain.network, staged.body);
          if (!streamed.ok) return streamed;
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
      row = priority === "background"
        ? await chain.readSingleRow(id, undefined, "background")
        : await chain.readSingleRow(id);
    } catch {
      return { ok: false, status: 502, error: "could not read inscription" };
    }
    if (!row) return { ok: false, status: 404, error: "inscription not found" };
    const streamed = await streamMediaToDisk(id, chain.network, row.body ?? row.data);
    if (!streamed.ok) return streamed;
    maybeCacheSmallMedia(key, streamed.media);
    return { ok: true, media: streamed.media };
  });
}

function checkCachedMedia(key: string): MediaLoadResult | null {
  const cached = mediaCache.get(key);
  if (!cached) return null;
  if (cached.byteLength > getMaxMediaBytes()) {
    return { ok: false, status: 413, error: `media exceeds the ${getMaxMediaMib()} MiB limit` };
  }
  return { ok: true, media: cached };
}

async function loadMedia(id: string, chain: MediaChain): Promise<MediaLoadResult> {
  const key = mediaKey(chain.network, id);
  const memHit = checkCachedMedia(key);
  if (memHit) return memHit;

  const active = inflight.get(key);
  if (active) return active;

  const stored = await readMediaDiskEntry(id, chain.network);
  if (stored !== null) {
    if (!stored.ok) return stored;
    maybeCacheSmallMedia(key, stored.media);
    return { ok: true, media: stored.media };
  }

  return checkCachedMedia(key) ?? fetchMediaFromChain(id, chain, key, "interactive");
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
    if (mediaCache.get(next.key) || inflight.has(next.key) || activePrewarmKeys.has(next.key)) {
      prewarmCounters.skipped++;
      continue;
    }
    startPrewarm(next);
  }
}

async function runPrewarm(job: PrewarmJob): Promise<void> {
  try {
    if (mediaCache.get(job.key) || inflight.has(job.key) || (await isContentBlocked(job.id))) {
      prewarmCounters.skipped++;
      return;
    }
    if (await hasMediaOnDisk(job.id, job.chain.network)) {
      prewarmCounters.skipped++;
      return;
    }
    if (mediaCache.get(job.key) || inflight.has(job.key)) {
      prewarmCounters.skipped++;
      return;
    }
    const result = await fetchMediaFromChain(job.id, job.chain, job.key, "background");
    if (!result.ok) {
      prewarmCounters.failed++;
      console.warn(`[media:prewarm] skipped ${job.id.slice(0, 12)}... (${result.status}: ${result.error})`);
      return;
    }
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
// cache, inflight dedup map, size limit, allowlist, and codec validation with
// GET /media/:id while staying bounded against unauthenticated /notify spam.
export function prewarmMedia(id: string, chain: MediaChain): boolean {
  if (!isValidMediaId(id, chain.kind)) {
    prewarmCounters.skipped++;
    return false;
  }
  const key = mediaKey(chain.network, id);
  if (mediaCache.get(key) || inflight.has(key) || activePrewarmKeys.has(key) || queuedPrewarmKeys.has(key)) {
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

  const blocked = await getBlockedContent(id);
  if (blocked) return blockedContentResponse(blocked);

  const result = await loadMedia(id, chain);
  if (!result.ok) {
    if (result.status === 451) {
      const entry = await getBlockedContent(id);
      if (entry) return blockedContentResponse(entry);
    }
    return c.json({ error: result.error }, result.status);
  }

  const blockedAfter = await getBlockedContent(id);
  if (blockedAfter) return blockedContentResponse(blockedAfter);

  const { media } = result;
  const requested = c.req.header("Range");
  const range = parseRange(requested, media.byteLength);

  if (requested && !range) {
    const verif416 = buildVerifiabilityHeaders({
      sha256Hex: media.sha256,
      resolvedId: id,
      chain: chain.network,
      isPartial: false,
      status: 416,
      includeETag: false,
    });
    return new Response(null, {
      status: 416,
      headers: {
        "Content-Type": media.mime,
        "Content-Range": `bytes */${media.byteLength}`,
        "Accept-Ranges": "bytes",
        "X-Content-Type-Options": "nosniff",
        "Content-Security-Policy": "default-src 'none'; sandbox",
        "Cache-Control": "public, max-age=31536000, immutable",
        "Access-Control-Allow-Origin": "*",
        ...verif416,
      },
    });
  }

  const verif = buildVerifiabilityHeaders({
    sha256Hex: media.sha256,
    resolvedId: id,
    chain: chain.network,
    isPartial: Boolean(range),
    status: range ? 206 : 200,
  });

  if (!range && etagMatches(c.req.header("If-None-Match"), verif.ETag)) {
    return c.body(null, 304, { ETag: verif.ETag, "X-IQ-Resolved-Id": id, "X-IQ-Chain": chain.network });
  }

  const headers: Record<string, string> = {
    "Content-Type": media.mime,
    "X-Content-Type-Options": "nosniff",
    "Content-Security-Policy": "default-src 'none'; sandbox",
    "Cache-Control": "public, max-age=31536000, immutable",
    "Accept-Ranges": "bytes",
    "Access-Control-Allow-Origin": "*",
    ...verif,
    "Content-Length": String(range ? range.end - range.start + 1 : media.byteLength),
  };
  if (range) {
    headers["Content-Range"] = `bytes ${range.start}-${range.end}/${media.byteLength}`;
  }

  // Fast in-memory path for small media (<= 8 MiB); zero-copy disk slice for large media.
  if (media.bytes) {
    const slice = range ? media.bytes.subarray(range.start, range.end + 1) : media.bytes;
    const view = slice.buffer instanceof ArrayBuffer
      ? new Uint8Array(slice.buffer, slice.byteOffset, slice.byteLength)
      : new Uint8Array(slice);
    return new Response(view, { status: range ? 206 : 200, headers });
  }

  const file = Bun.file(media.binPath);
  const body = range ? file.slice(range.start, range.end + 1) : file;
  return new Response(body, { status: range ? 206 : 200, headers });
});
