import { Hono } from "hono";
import { createHash } from "node:crypto";
import { open } from "node:fs/promises";
import { MemoryCache, TTL, deduped, diskCachePath, setDiskCache } from "../cache";
import type { ChainWrapper } from "../chain/wrappers";
import { isSolanaId, isTxHash } from "../utils";
import { parseRange } from "./site";

const BINARY_TYPE = "application/octet-stream";
const EXPOSED_HEADERS = "Content-Length, Content-Range, Accept-Ranges, Content-Disposition, Repr-Digest, X-IQ-Digest";
// Only passive media is served inline; application/octet-stream is served as a
// sandboxed attachment download. Never fetch URLs embedded in a row.
const MEDIA_TYPES = new Set([
  "image/png", "image/jpeg", "image/gif", "image/webp", "image/avif",
  "audio/mpeg", "audio/mp3", "audio/wav", "audio/x-wav", "audio/ogg",
  "audio/mp4", "audio/aac", "audio/flac", "video/mp4", "video/webm", "video/ogg",
  BINARY_TYPE,
]);
// Short binary/model filetype labels allowed before inspecting the payload header.
const BINARY_FILETYPES = new Set([
  "octet-stream", "bin", "gguf", "onnx", "onnx_data", "safetensors",
]);
export function isDeclaredNonMedia(filetype?: string): boolean {
  if (!filetype) return false;
  const base = filetype.split(";")[0]?.trim().toLowerCase() ?? "";
  if (!base) return false;
  const ext = base.startsWith(".") ? base.slice(1) : base;
  return !MEDIA_TYPES.has(base) && !BINARY_FILETYPES.has(ext);
}
// Code In filename parameters are ignored, never reflected in headers.
const HEAD = /^data:([^;,]+)(?:;name=(?:[A-Za-z0-9_.!~*'()-]|%[0-9A-Fa-f]{2})*)?;base64,/;
const PIECE = 3 * 1024 * 1024; // a multiple of three: pieces align to base64 groups

// A stored media file is its data URL as written on chain. Base64 maps every
// three bytes to four characters at fixed positions, so any byte range is read
// straight from the file: `offset` is where the base64 starts, `size` the
// decoded length. No file is ever loaded whole to answer a request.
type Stored = { path: string; mime: string; offset: number; size: number; sha256: string; reprDigest: string };
export const mediaCache = new MemoryCache<Stored>(2000);
// What an inscription can never be served as. The answer does not change, and
// reaching it means rebuilding the file, so it is kept: a page that embeds
// such a file must not make every visitor pay for the rebuild again.
const refused = new MemoryCache<string>(2000);
type Found = Stored | { error: string; status: 404 | 415 | 502 };
const inflight = new Map<string, Promise<Found>>();
const describing = new Map<string, Promise<unknown>>();
// Large files being rebuilt right now. A request for one is told to come back
// instead of being held open for minutes: the first starts the rebuild, every
// later one is answered at once and starts nothing.
const preparing = new Set<string>();
const PREPARING = { status: "preparing", retryAfterSeconds: 5 };

// Rebuilding a large file reads thousands of transactions and decodes each.
// Large rebuilds wait their turn here, one at a time, so they never pile up;
// small ones do not queue and so are always served first.
export const LARGE_ENCODED_BYTES = 8 * 1024 * 1024;
let largeTail: Promise<unknown> = Promise.resolve();
export function oneLargeAtATime<T>(work: () => Promise<T>): Promise<T> {
  const run = largeTail.then(work, work);
  largeTail = run.catch(() => {});
  return run;
}

// Read the stored file's own header, decoded length, and streaming SHA-256.
// null if it is not a data URL of an allowed media or binary type.
async function describe(path: string): Promise<Stored | null> {
  const file = await open(path, "r");
  try {
    const { size: length } = await file.stat();
    const head = Buffer.alloc(Math.min(length, 1024));
    await file.read(head, 0, head.length, 0);
    const match = HEAD.exec(head.toString("latin1"));
    if (!match || !MEDIA_TYPES.has(match[1].toLowerCase())) return null;
    const offset = match[0].length;
    const chars = length - offset;
    if (chars <= 0 || chars % 4) return null;
    const hash = createHash("sha256");
    const chunk = Buffer.allocUnsafe(Math.min(chars, PIECE / 3 * 4));
    let pos = 0, size = 0;
    while (pos < chars) {
      const want = Math.min(chunk.length, chars - pos);
      let got = 0;
      while (got < want) {
        const { bytesRead } = await file.read(chunk, got, want - got, offset + pos + got);
        if (bytesRead === 0) return null;
        got += bytesRead;
      }
      const decoded = Buffer.from(chunk.toString("latin1", 0, want), "base64");
      hash.update(decoded);
      size += decoded.length;
      pos += want;
    }
    if (size <= 0) return null;
    const digest = hash.digest();
    return {
      path,
      mime: match[1].toLowerCase(),
      offset,
      size,
      sha256: digest.toString("hex"),
      reprDigest: `sha-256=:${digest.toString("base64")}:`,
    };
  } finally { await file.close(); }
}

// Decoded bytes [start, end] of a stored file, read in pieces of at most 3 MB.
function bytesOf(stored: Stored, start: number, end: number): ReadableStream<Uint8Array> {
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

export const mediaRouter = new Hono<{ Variables: { chain: Pick<ChainWrapper, "kind" | "network" | "readSingleRow"> & { declaredEncodedSize?: (id: string) => Promise<number | null>; declaredMediaMeta?: (id: string) => Promise<{ encodedBytes: number | null; filetype?: string } | null> } } }>();

mediaRouter.get("/:id", async (c) => {
  const id = c.req.param("id");
  const chain = c.get("chain");
  if (chain.kind === "solana" ? !(id.length >= 80 && isSolanaId(id)) : !isTxHash(id)) {
    return c.json({ error: "invalid transaction ID" }, 400);
  }
  const key = `${chain.network}:media:${id}`;
  const no = refused.get(key);
  if (no) return c.json({ error: no }, 415);

  const comeBack = () => c.json(PREPARING, 202, {
    "Retry-After": String(PREPARING.retryAfterSeconds),
    "Cache-Control": "no-store",
    "Access-Control-Allow-Origin": "*",
    "Access-Control-Expose-Headers": "Retry-After",
  });
  if (preparing.has(key)) return comeBack();

  // What the rebuild found goes into the caches the next request reads.
  const settle = (found: Found): Stored | null => {
    if ("error" in found) {
      if (found.status === 415) refused.set(key, found.error, TTL.META_IMMUTABLE);
      return null;
    }
    mediaCache.set(key, found, TTL.META_IMMUTABLE);
    return found;
  };
  const rebuild = (large: boolean) => deduped(inflight, key, async (): Promise<Found> => {
    let row;
    try { row = await (large ? oneLargeAtATime(() => chain.readSingleRow(id)) : chain.readSingleRow(id)); }
    catch { return { error: "could not read inscription", status: 502 }; }
    if (!row) return { error: "inscription not found", status: 404 };
    const body = row.body ?? row.data;
    if (typeof body !== "string") return { error: "unsupported media payload", status: 415 };
    const head = HEAD.exec(body.slice(0, 1024));
    if (!head || !MEDIA_TYPES.has(head[1].toLowerCase())) return { error: "unsupported media type", status: 415 };
    // The payload must be well-formed base64, since ranges are cut from it by position.
    const chars = body.length - head[0].length;
    const base64 = /[A-Za-z0-9+/]*={0,2}/y;
    base64.lastIndex = head[0].length;
    if (!chars || chars % 4 || !base64.test(body) || base64.lastIndex !== body.length) return { error: "unsupported media type", status: 415 };
    await setDiskCache("media", id, body, chain.network);
    const path = await diskCachePath("media", id, chain.network);
    return (path && await describe(path)) || { error: "could not store media", status: 502 };
  });

  let media: Stored | null = mediaCache.get(key);
  if (!media) {
    // A file already on disk is served as it is, whatever its size.
    const kept = await diskCachePath("media", id, chain.network);
    media = kept ? await deduped(describing, kept, () => describe(kept)) : null;
    if (media) mediaCache.set(key, media, TTL.META_IMMUTABLE);
  }
  if (!media) {
    const meta = await chain.declaredMediaMeta?.(id);
    if (meta && isDeclaredNonMedia(meta.filetype)) {
      refused.set(key, "unsupported media type", TTL.META_IMMUTABLE);
      return c.json({ error: "unsupported media type" }, 415);
    }
    const declaredSize = chain.declaredMediaMeta
      ? (meta?.encodedBytes ?? 0)
      : ((await chain.declaredEncodedSize?.(id)) ?? 0);
    if (declaredSize > LARGE_ENCODED_BYTES) {
      if (!preparing.has(key)) {
        preparing.add(key);
        rebuild(true).then(settle, () => {}).finally(() => preparing.delete(key));
      }
      return comeBack();
    }
    const found = await rebuild(false);
    media = settle(found);
    if ("error" in found) return c.json({ error: found.error }, found.status);
  }
  if (!media) return c.json({ error: "could not read inscription" }, 502);

  const headers: Record<string, string> = {
    "Content-Type": media.mime,
    "X-Content-Type-Options": "nosniff",
    "Content-Security-Policy": "default-src 'none'; sandbox",
    "Cache-Control": "public, max-age=31536000, immutable",
    "Accept-Ranges": "bytes",
    "Access-Control-Allow-Origin": "*",
    "Access-Control-Expose-Headers": EXPOSED_HEADERS,
    "Repr-Digest": media.reprDigest,
  };
  if (media.mime === BINARY_TYPE) headers["Content-Disposition"] = "attachment";
  const requested = c.req.header("Range");
  const range = parseRange(requested, media.size);
  if (requested && !range) {
    return new Response(null, { status: 416, headers: { ...headers, "Content-Range": `bytes */${media.size}` } });
  }
  const start = range ? range.start : 0, end = range ? range.end : media.size - 1;
  if (range) headers["Content-Range"] = `bytes ${start}-${end}/${media.size}`;
  else headers["X-IQ-Digest"] = `sha256=${media.sha256}`;
  headers["Content-Length"] = String(end - start + 1);
  return new Response(c.req.method === "HEAD" ? null : bytesOf(media, start, end), { status: range ? 206 : 200, headers });
});
