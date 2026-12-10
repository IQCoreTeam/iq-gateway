import { Hono } from "hono";
import { MemoryCache, TTL, deduped, getDiskCache, setDiskCache } from "../cache";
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
// 100 MiB of media. A row carries it as base64, four characters to three bytes.
const MAX_ENCODED_BYTES = Math.ceil(100 * 1024 * 1024 / 3) * 4;
const DATA_URL_RE = /^data:([^;,]+)(?:;name=(?:[A-Za-z0-9_.!~*'()-]|%[0-9A-Fa-f]{2})*)?;base64,([A-Za-z0-9+/]*={0,2})$/;

export const MAX_PREWARM_CONCURRENCY = 2;
export const MAX_PREWARM_PENDING = 8;

export type MediaChain = {
  kind: ChainWrapper["kind"];
  network: string;
  readSingleRow: (id: string, preloaded?: undefined, priority?: Priority) => Promise<Record<string, unknown> | null>;
  readStagedMedia?: (id: string, priority?: Priority) => Promise<StagedMediaResult | null>;
};

export type MediaEntry = { mime: string; bytes: Buffer };

type MediaLoadError = { ok: false; status: 400 | 404 | 413 | 415 | 422 | 502; error: string };
type MediaLoadResult = { ok: true; media: MediaEntry; diskWrite?: Promise<void> } | MediaLoadError;

export const mediaCache = new MemoryCache<MediaEntry>(16);
const inflight = new Map<string, Promise<MediaLoadResult>>();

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

function parseMediaPayload(body: unknown): { ok: true; media: MediaEntry; encoded: string } | { ok: false; status: 413 | 415 | 422; error: string } {
  if (typeof body !== "string") return { ok: false, status: 415, error: "unsupported media payload" };
  if (body.length > MAX_ENCODED_BYTES) return { ok: false, status: 413, error: "media exceeds the 100 MiB limit" };
  // Code In filename parameters are ignored, never reflected in headers.
  const match = DATA_URL_RE.exec(body);
  if (!match || !MEDIA_TYPES.has(match[1].toLowerCase())) return { ok: false, status: 415, error: "unsupported media type" };
  const bytes = Buffer.from(match[2], "base64");
  if (!bytes.length || bytes.toString("base64") !== match[2]) return { ok: false, status: 422, error: "invalid media encoding" };
  return { ok: true, media: { mime: match[1].toLowerCase(), bytes }, encoded: body };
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
          const parsed = parseMediaPayload(staged.body);
          if (!parsed.ok) return parsed;
          mediaCache.set(key, parsed.media, TTL.META_IMMUTABLE);
          const diskWrite = setDiskCache("media", id, parsed.encoded, chain.network)
            .then(() => staged.cleanup())
            .catch(() => {});
          return { ok: true, media: parsed.media, diskWrite };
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
    const parsed = parseMediaPayload(row.body ?? row.data);
    if (!parsed.ok) return parsed;
    mediaCache.set(key, parsed.media, TTL.META_IMMUTABLE);
    const diskWrite = setDiskCache("media", id, parsed.encoded, chain.network).catch(() => {});
    return { ok: true, media: parsed.media, diskWrite };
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
  const cached = mediaCache.get(key);
  if (cached) return { ok: true, media: cached };

  const active = inflight.get(key);
  if (active) return active;

  // The payload is kept on disk once it has passed the checks below. Memory
  // holds a handful and empties on every deploy, and rebuilding one means
  // reading each of its chunk transactions from the chain again.
  const stored = (await getDiskCache("media", id, chain.network))?.toString("utf8");
  if (stored !== undefined) {
    const parsed = parseMediaPayload(stored);
    if (!parsed.ok) return parsed;
    mediaCache.set(key, parsed.media, TTL.META_IMMUTABLE);
    return { ok: true, media: parsed.media };
  }

  const hit = mediaCache.get(key);
  if (hit) return { ok: true, media: hit };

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
    const disk = await getDiskCache("media", job.id, job.chain.network);
    if (disk !== null) {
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
  const result = await loadMedia(c.req.param("id"), c.get("chain"));
  if (!result.ok) return c.json({ error: result.error }, result.status);
  const { media } = result;
  const headers: Record<string, string> = {
    "Content-Type": media.mime, "X-Content-Type-Options": "nosniff",
    "Content-Security-Policy": "default-src 'none'; sandbox",
    "Cache-Control": "public, max-age=31536000, immutable",
    "Accept-Ranges": "bytes", "Access-Control-Allow-Origin": "*",
  };
  const requested = c.req.header("Range");
  const range = parseRange(requested, media.bytes.length);
  if (requested && !range) {
    return new Response(null, { status: 416, headers: { ...headers, "Content-Range": `bytes */${media.bytes.length}` } });
  }
  const body = range ? media.bytes.subarray(range.start, range.end + 1) : media.bytes;
  if (range) headers["Content-Range"] = `bytes ${range.start}-${range.end}/${media.bytes.length}`;
  headers["Content-Length"] = String(body.length);
  return new Response(new Uint8Array(body), { status: range ? 206 : 200, headers });
});
