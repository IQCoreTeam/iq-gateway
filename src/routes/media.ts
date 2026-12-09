import { Hono } from "hono";
import { open } from "node:fs/promises";
import { MemoryCache, TTL, deduped, diskCachePath, setDiskCache } from "../cache";
import type { ChainWrapper } from "../chain/wrappers";
import {
  decodeBase128,
  decodeMediaDataUrl,
  decodeZ85,
  type MediaEncoding,
} from "../media-encoding";
import { isSolanaId, isTxHash } from "../utils";
import { parseRange } from "./site";

// Only passive media is served inline. Never fetch URLs embedded in a row.
const MEDIA_TYPES = new Set([
  "image/png", "image/jpeg", "image/gif", "image/webp", "image/avif",
  "audio/mpeg", "audio/mp3", "audio/wav", "audio/x-wav", "audio/ogg",
  "audio/mp4", "audio/aac", "audio/flac", "video/mp4", "video/webm", "video/ogg",
]);
// Code In filename parameters are ignored, never reflected in headers.
const HEAD = /^data:([^;,]+)(?:;name=(?:[A-Za-z0-9_.!~*'()-]|%[0-9A-Fa-f]{2})*)?;(base64|z85|base128),/;

// A stored media file is its data URL as written on chain. All three supported
// ASCII encodings (base64 3:4, z85 4:5, base128 7:8) map fixed byte blocks to
// fixed character blocks, so any byte range is read straight from the file:
// `offset` is where the payload starts, `size` the decoded length. No file is
// ever loaded whole to answer a request.
type Stored = {
  path: string;
  mime: string;
  encoding: MediaEncoding;
  offset: number;
  fileLength: number;
  size: number;
};
export const mediaCache = new MemoryCache<Stored>(2000);
// What an inscription can never be served as. The answer does not change, and
// reaching it means rebuilding the file, so it is kept: a page that embeds
// such a file must not make every visitor pay for the rebuild again.
const refused = new MemoryCache<{ error: string; status: 415 | 422 }>(2000);
type Found = Stored | { error: string; status: 404 | 413 | 415 | 422 | 502 };
const inflight = new Map<string, Promise<Found>>();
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

// Read the stored file's own header and length. null if it is not a data URL
// of an allowed media type and supported encoding.
async function describe(path: string): Promise<Stored | null> {
  const file = await open(path, "r");
  try {
    const { size: length } = await file.stat();
    const head = Buffer.alloc(Math.min(length, 1024));
    await file.read(head, 0, head.length, 0);
    const match = HEAD.exec(head.toString("latin1"));
    if (!match || !MEDIA_TYPES.has(match[1].toLowerCase())) return null;
    const mime = match[1].toLowerCase();
    const encoding = match[2] as MediaEncoding;
    const offset = match[0].length;
    const chars = length - offset;
    if (chars <= 0) return null;

    let size: number;
    if (encoding === "base64") {
      if (chars % 4 !== 0) return null;
      const tail = Buffer.alloc(Math.min(chars, 2));
      await file.read(tail, 0, tail.length, length - tail.length);
      const padding = tail.toString("latin1").split("=").length - 1;
      size = (chars / 4) * 3 - padding;
    } else if (encoding === "z85") {
      if (chars % 5 === 1) return null;
      const full = Math.floor(chars / 5);
      const remChars = chars % 5;
      size = full * 4 + (remChars > 0 ? remChars - 1 : 0);
    } else {
      if (chars % 8 === 1) return null;
      size = Math.floor((chars * 7) / 8);
    }
    if (size <= 0) return null;
    return { path, mime, encoding, offset, fileLength: length, size };
  } finally { await file.close(); }
}

// Decoded bytes [start, end] of a stored file, read in ~3 MB aligned pieces.
function bytesOf(stored: Stored, start: number, end: number): ReadableStream<Uint8Array> {
  const blockBytes = stored.encoding === "base64" ? 3 : stored.encoding === "z85" ? 4 : 7;
  const blockChars = stored.encoding === "base64" ? 4 : stored.encoding === "z85" ? 5 : 8;
  // Piece size is a multiple of blockBytes (~3 MiB) so pieces align to codec groups.
  const PIECE = stored.encoding === "base128" ? 7 * 448 * 1024 : 3 * 1024 * 1024;
  let at = start - (start % blockBytes);
  let file: Awaited<ReturnType<typeof open>> | null = null;
  return new ReadableStream({
    async pull(controller) {
      file ??= await open(stored.path, "r");
      const until = Math.min(at + PIECE, end + 1);
      const fileOffset = stored.offset + (at / blockBytes) * blockChars;
      const neededChars = Math.min(
        Math.ceil((until - at) / blockBytes) * blockChars,
        stored.fileLength - fileOffset,
      );
      const chars = Buffer.alloc(neededChars);
      await file.read(chars, 0, chars.length, fileOffset);

      let piece: Buffer;
      if (stored.encoding === "base64") {
        piece = Buffer.from(chars.toString("latin1"), "base64");
      } else if (stored.encoding === "z85") {
        const dec = decodeZ85(chars.toString("latin1"), Number.MAX_SAFE_INTEGER);
        if (!dec.ok) {
          await file.close();
          file = null;
          controller.error(new Error(dec.error));
          return;
        }
        piece = dec.bytes;
      } else {
        const dec = decodeBase128(chars.toString("latin1"), Number.MAX_SAFE_INTEGER);
        if (!dec.ok) {
          await file.close();
          file = null;
          controller.error(new Error(dec.error));
          return;
        }
        piece = dec.bytes;
      }

      controller.enqueue(new Uint8Array(piece.subarray(Math.max(start - at, 0), until - at)));
      at = until;
      if (at > end) { await file.close(); file = null; controller.close(); }
    },
    async cancel() { await file?.close(); },
  });
}

export const mediaRouter = new Hono<{ Variables: { chain: Pick<ChainWrapper, "kind" | "network" | "readSingleRow"> & { declaredEncodedSize?: (id: string) => Promise<number | null> } } }>();

mediaRouter.get("/:id", async (c) => {
  const id = c.req.param("id");
  const chain = c.get("chain");
  if (chain.kind === "solana" ? !(id.length >= 80 && isSolanaId(id)) : !isTxHash(id)) {
    return c.json({ error: "invalid transaction ID" }, 400);
  }
  const key = `${chain.network}:media:${id}`;
  const no = refused.get(key);
  if (no) return c.json({ error: no.error }, no.status);

  const comeBack = () => c.json(PREPARING, 202, { "Retry-After": String(PREPARING.retryAfterSeconds), "Cache-Control": "no-store", "Access-Control-Allow-Origin": "*" });
  if (preparing.has(key)) return comeBack();

  // What the rebuild found goes into the caches the next request reads.
  const settle = (found: Found): Stored | null => {
    if ("error" in found) {
      if (found.status === 415 || found.status === 422) {
        refused.set(key, { error: found.error, status: found.status }, TTL.META_IMMUTABLE);
      }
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
    const decoded = decodeMediaDataUrl(body, MEDIA_TYPES);
    if (!decoded.ok) return { error: decoded.error, status: decoded.status };
    await setDiskCache("media", id, body, chain.network);
    const path = await diskCachePath("media", id, chain.network);
    return (path && await describe(path)) || { error: "could not store media", status: 502 };
  });

  let media: Stored | null = mediaCache.get(key);
  if (!media) {
    // A file already on disk is served as it is, whatever its size.
    const kept = await diskCachePath("media", id, chain.network);
    media = kept ? await describe(kept) : null;
    if (media) mediaCache.set(key, media, TTL.META_IMMUTABLE);
  }
  if (!media) {
    if (((await chain.declaredEncodedSize?.(id)) ?? 0) > LARGE_ENCODED_BYTES) {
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
