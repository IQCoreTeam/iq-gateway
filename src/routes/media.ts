import { Hono } from "hono";
import { open } from "node:fs/promises";
import { MemoryCache, TTL, deduped, diskCachePath, setDiskCache } from "../cache";
import type { Priority } from "../chain/rpc-queue";
import type { StagedMediaResult } from "../chain/solana/staged-ingest";
import type { ChainWrapper } from "../chain/wrappers";
import { isSolanaId, isTxHash } from "../utils";
import { parseRange } from "./site";

// Only passive media is served inline. Never fetch URLs embedded in a row.
const MEDIA_TYPES = new Set([
  "image/png", "image/jpeg", "image/gif", "image/webp", "image/avif",
  "audio/mpeg", "audio/mp3", "audio/wav", "audio/x-wav", "audio/ogg",
  "audio/mp4", "audio/aac", "audio/flac", "video/mp4", "video/webm", "video/ogg",
]);
// Code In filename parameters are ignored, never reflected in headers.
const HEAD = /^data:([^;,]+)(?:;name=(?:[A-Za-z0-9_.!~*'()-]|%[0-9A-Fa-f]{2})*)?;base64,/;

export const MAX_PREWARM_CONCURRENCY = 2;
export const MAX_PREWARM_PENDING = 8;

export type MediaChain = {
  kind: ChainWrapper["kind"];
  network: string;
  readSingleRow: (id: string, preloaded?: undefined, priority?: Priority) => Promise<Record<string, unknown> | null>;
  declaredEncodedSize?: (id: string) => Promise<number | null>;
  readStagedMedia?: (id: string, priority?: Priority) => Promise<StagedMediaResult | null>;
};

export type Stored = { path: string; mime: string; offset: number; size: number };
export const mediaCache = new MemoryCache<Stored>(2000);
const refused = new MemoryCache<string>(2000);
type MediaLoadResult =
  | { ok: true; media: Stored }
  | { ok: false; status: 400 | 404 | 413 | 415 | 422 | 502; error: string };
const inflight = new Map<string, Promise<MediaLoadResult>>();
const preparing = new Set<string>();
const PREPARING = { status: "preparing", retryAfterSeconds: 5 };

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

async function describe(path: string): Promise<Stored | null> {
  const file = await open(path, "r");
  try {
    const { size: length } = await file.stat();
    const head = Buffer.alloc(Math.min(length, 1024));
    await file.read(head, 0, head.length, 0);
    const match = HEAD.exec(head.toString("latin1"));
    if (!match || !MEDIA_TYPES.has(match[1].toLowerCase())) return null;
    const chars = length - match[0].length;
    const tail = Buffer.alloc(Math.min(chars, 2));
    await file.read(tail, 0, tail.length, length - tail.length);
    const padding = tail.toString("latin1").split("=").length - 1;
    if (chars <= 0 || chars % 4) return null;
    return { path, mime: match[1].toLowerCase(), offset: match[0].length, size: chars / 4 * 3 - padding };
  } finally { await file.close(); }
}

function bytesOf(stored: Stored, start: number, end: number): ReadableStream<Uint8Array> {
  const PIECE = 3 * 1024 * 1024;
  let at = start - (start % 3);
  let file: Awaited<ReturnType<typeof open>> | null = null;
  return new ReadableStream({
    async pull(controller) {
      file ??= await open(stored.path, "r");
      const until = Math.min(at + PIECE, end + 1);
      const chars = Buffer.alloc(Math.ceil((until - at) / 3) * 4);
      await file.read(chars, 0, chars.length, stored.offset + at / 3 * 4);
      const piece = Buffer.from(chars.toString("latin1"), "base64");
      controller.enqueue(new Uint8Array(piece.subarray(Math.max(start - at, 0), until - at)));
      at = until;
      if (at > end) { await file.close(); file = null; controller.close(); }
    },
    async cancel() { await file?.close(); },
  });
}

function settle(key: string, found: MediaLoadResult): MediaLoadResult {
  if (!found.ok) {
    if (found.status === 415) refused.set(key, found.error, TTL.META_IMMUTABLE);
    return found;
  }
  mediaCache.set(key, found.media, TTL.META_IMMUTABLE);
  return found;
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
          const stored = await storeMediaBody(id, chain.network, key, staged.body);
          if (!stored.ok) return stored;
          await staged.cleanup().catch(() => {});
          return stored;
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
    return storeMediaBody(id, chain.network, key, row.body ?? row.data);
  });
}

async function storeMediaBody(
  id: string,
  network: string,
  key: string,
  body: unknown,
): Promise<MediaLoadResult> {
  if (typeof body !== "string") return { ok: false, status: 415, error: "unsupported media payload" };
  const head = HEAD.exec(body.slice(0, 1024));
  if (!head || !MEDIA_TYPES.has(head[1].toLowerCase())) return { ok: false, status: 415, error: "unsupported media type" };
  const chars = body.length - head[0].length;
  const base64 = /[A-Za-z0-9+/]*={0,2}/y;
  base64.lastIndex = head[0].length;
  if (!chars || chars % 4 || !base64.test(body) || base64.lastIndex !== body.length) return { ok: false, status: 415, error: "unsupported media type" };
  await setDiskCache("media", id, body, network);
  const path = await diskCachePath("media", id, network);
  const stored = path ? await describe(path) : null;
  if (!stored) return { ok: false, status: 502, error: "could not store media" };
  mediaCache.set(key, stored, TTL.META_IMMUTABLE);
  return { ok: true, media: stored };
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
  if (cached) return { ok: true, media: cached };

  const active = inflight.get(key);
  if (active) return active;

  const kept = await diskCachePath("media", id, chain.network);
  const stored = kept ? await describe(kept) : null;
  if (stored) {
    mediaCache.set(key, stored, TTL.META_IMMUTABLE);
    return { ok: true, media: stored };
  }

  return settle(key, await fetchMediaFromChain(id, chain, key, priority));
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
    if (mediaCache.get(job.key) || inflight.has(job.key)) {
      prewarmCounters.skipped++;
      return;
    }
    const kept = await diskCachePath("media", job.id, job.chain.network);
    if (kept !== null) {
      prewarmCounters.skipped++;
      return;
    }
    if (mediaCache.get(job.key) || inflight.has(job.key)) {
      prewarmCounters.skipped++;
      return;
    }
    const large = ((await job.chain.declaredEncodedSize?.(job.id)) ?? 0) > LARGE_ENCODED_BYTES;
    const result = settle(job.key, await fetchMediaFromChain(job.id, job.chain, job.key, "background", large));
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

  const comeBack = () => c.json(PREPARING, 202, { "Retry-After": String(PREPARING.retryAfterSeconds), "Cache-Control": "no-store", "Access-Control-Allow-Origin": "*" });
  if (preparing.has(key)) return comeBack();

  let media: Stored | null = mediaCache.get(key);
  if (!media) {
    const kept = await diskCachePath("media", id, chain.network);
    media = kept ? await describe(kept) : null;
    if (media) mediaCache.set(key, media, TTL.META_IMMUTABLE);
  }
  if (!media) {
    if (((await chain.declaredEncodedSize?.(id)) ?? 0) > LARGE_ENCODED_BYTES) {
      if (!preparing.has(key)) {
        preparing.add(key);
        fetchMediaFromChain(id, chain, key, "interactive", true)
          .then((found) => settle(key, found), () => {})
          .finally(() => preparing.delete(key));
      }
      return comeBack();
    }
    const result = settle(key, await fetchMediaFromChain(id, chain, key, "interactive", false));
    if (!result.ok) return c.json({ error: result.error }, result.status);
    media = result.media;
  }

  const headers: Record<string, string> = {
    "Content-Type": media.mime, "X-Content-Type-Options": "nosniff",
    "Content-Security-Policy": "default-src 'none'; sandbox",
    "Cache-Control": "public, max-age=31536000, immutable",
    "Accept-Ranges": "bytes", "Access-Control-Allow-Origin": "*",
  };
  const requested = c.req.header("Range");
  const range = parseRange(requested, media.size);
  if (requested && !range) {
    return new Response(null, { status: 416, headers: { ...headers, "Content-Range": `bytes */${media.size}` } });
  }
  const start = range ? range.start : 0, end = range ? range.end : media.size - 1;
  if (range) headers["Content-Range"] = `bytes ${start}-${end}/${media.size}`;
  headers["Content-Length"] = String(end - start + 1);
  return new Response(bytesOf(media, start, end), { status: range ? 206 : 200, headers });
});
