import { createHash } from "node:crypto";
import { open, readFile, rename, stat, unlink, writeFile, type FileHandle } from "node:fs/promises";
import { join } from "node:path";
import { DEFAULT_NETWORK, cacheBaseDir, chainOnKey, ensureCacheDir, hashKey, storeKey } from "./disk";
import { normalizeSha256Hex, recordDedupEntry } from "./dedup-index";
import { getEntry, recordEntry, removeEntry } from "./store";

const MIB = 1024 * 1024;

export const DEFAULT_MAX_MEDIA_MIB = 100;
export const MAX_ALLOWED_MEDIA_MIB = 1024;
export const INLINE_MEDIA_MAX_BYTES = 8 * 1024 * 1024; // Keep only <= 8 MiB in RAM LRU
export const STREAM_DECODE_CHUNK_CHARS = 64 * 1024; // 64 KiB base64 input window (multiple of 4)
const STREAM_DECODE_OUT_BYTES = (STREAM_DECODE_CHUNK_CHARS / 4) * 3; // 48 KiB binary flush chunk
const MAX_DATA_URL_HEADER_LEN = 4096;

// Only passive media is served inline. Never fetch URLs embedded in a row.
// Includes passive HLS playlists and MPEG-TS segments (served with strict
// sandbox CSP + nosniff).
export const MEDIA_TYPES = new Set([
  "image/png", "image/jpeg", "image/gif", "image/webp", "image/avif",
  "audio/mpeg", "audio/mp3", "audio/wav", "audio/x-wav", "audio/ogg",
  "audio/mp4", "audio/aac", "audio/flac",
  "video/mp4", "video/webm", "video/ogg",
  "application/vnd.apple.mpegurl", "video/mp2t",
]);

// Applied ONLY to the short prefix before the first comma (<= 4096 chars),
// never across the multi-MB base64 body.
const DATA_URL_HEADER_RE =
  /^data:([^;,]+)(?:;name=(?:[A-Za-z0-9_.!~*'()-]|%[0-9A-Fa-f]{2})*)?;base64$/;

// ASCII lookup table for strict base64 decoding:
//   0..63 = valid base64 sextet
//   -2    = '=' padding character
//   -1    = invalid character
const B64_LUT = new Int8Array(128).fill(-1);
for (let i = 0; i < 26; i++) {
  B64_LUT[65 + i] = i; // A-Z
  B64_LUT[97 + i] = 26 + i; // a-z
}
for (let i = 0; i < 10; i++) {
  B64_LUT[48 + i] = 52 + i; // 0-9
}
B64_LUT[43] = 62; // +
B64_LUT[47] = 63; // /
B64_LUT[61] = -2; // =

export interface MediaDiskMeta {
  mime: string;
  byteLength: number;
  sha256: string;
}

export interface MediaDiskRecord extends MediaDiskMeta {
  binPath: string;
  bytes?: Buffer;
}

export type MediaStreamResult =
  | { ok: true; media: MediaDiskRecord }
  | { ok: false; status: 413 | 415 | 422 | 502; error: string };

let mediaWriteSeq = 0;

export function getMaxMediaMib(): number {
  const raw = process.env.IQ_MAX_MEDIA_MIB;
  if (raw === undefined || raw.trim() === "") return DEFAULT_MAX_MEDIA_MIB;
  const parsed = Number(raw.trim());
  if (!Number.isFinite(parsed) || parsed <= 0 || Math.floor(parsed * MIB) < 1) {
    return DEFAULT_MAX_MEDIA_MIB;
  }
  return Math.min(parsed, MAX_ALLOWED_MEDIA_MIB);
}

export function getMaxMediaBytes(): number {
  return Math.floor(getMaxMediaMib() * MIB);
}

export function getMaxEncodedBase64Chars(): number {
  return Math.ceil(getMaxMediaBytes() / 3) * 4;
}

/**
 * Formats an RFC 9530 Content-Digest header value (`sha-256=:<base64>:`)
 * from a validated 64-character hex SHA-256 digest.
 */
export function formatContentDigest(sha256Hex: string): string {
  const b64 = Buffer.from(sha256Hex, "hex").toString("base64");
  return `sha-256=:${b64}:`;
}

export function formatIqDigest(sha256Hex: string): string {
  return `sha256=${sha256Hex}`;
}

export function mediaPathsFor(
  network: string,
  id: string,
): { binPath: string; metaPath: string; legacyJsonPath: string } {
  const base = cacheBaseDir(network);
  const hashed = hashKey(id);
  return {
    binPath: join(base, "media", `${hashed}.bin`),
    metaPath: join(base, "media", `${hashed}.meta.json`),
    legacyJsonPath: join(base, "media", `${hashed}.json`),
  };
}

function scanBase64AlphabetAndPadding(
  chunks: readonly string[],
  startChunkIndex: number,
  startCharOffset: number,
): boolean {
  let padCount = 0;
  for (let ci = startChunkIndex; ci < chunks.length; ci++) {
    const chunk = chunks[ci];
    const start = ci === startChunkIndex ? startCharOffset : 0;
    for (let i = start; i < chunk.length; i++) {
      const code = chunk.charCodeAt(i);
      const v = code < 128 ? B64_LUT[code] : -1;
      if (v === -1) return false;
      if (v === -2) {
        padCount++;
        if (padCount > 2) return false;
      } else if (padCount > 0) {
        return false;
      }
    }
  }
  return true;
}

async function writeAll(fh: FileHandle, buf: Uint8Array, length: number): Promise<void> {
  let offset = 0;
  while (offset < length) {
    const { bytesWritten } = await fh.write(buf, offset, length - offset);
    if (bytesWritten <= 0) {
      throw new Error("short write while streaming media to disk");
    }
    offset += bytesWritten;
  }
}

function validateDataUrlHeader(
  body: unknown,
):
  | {
      ok: true;
      chunks: readonly string[];
      mime: string;
      startChunkIndex: number;
      startCharOffset: number;
      payloadLength: number;
      expectedBytes: number;
      maxMib: number;
      maxBytes: number;
    }
  | { ok: false; status: 413 | 415 | 422; error: string } {
  let chunks: readonly string[];
  if (typeof body === "string") {
    chunks = [body];
  } else if (Array.isArray(body) && body.every((item): item is string => typeof item === "string")) {
    chunks = body;
  } else {
    return { ok: false, status: 415, error: "unsupported media payload" };
  }

  const maxMib = getMaxMediaMib();
  const maxBytes = Math.floor(maxMib * MIB);
  const maxEncodedChars = Math.ceil(maxBytes / 3) * 4;

  let totalChars = 0;
  for (let i = 0; i < chunks.length; i++) {
    totalChars += chunks[i].length;
  }

  let headerProbe = "";
  let commaChunkIndex = -1;
  let commaCharOffset = -1;
  let scannedChars = 0;

  for (let i = 0; i < chunks.length && scannedChars < MAX_DATA_URL_HEADER_LEN; i++) {
    const chunk = chunks[i];
    if (chunk.length === 0) continue;
    const take = Math.min(chunk.length, MAX_DATA_URL_HEADER_LEN - scannedChars);
    const localComma = chunk.indexOf(",");
    if (localComma !== -1 && localComma < take) {
      headerProbe += chunk.slice(0, localComma);
      commaChunkIndex = i;
      commaCharOffset = localComma;
      break;
    }
    headerProbe += take === chunk.length ? chunk : chunk.slice(0, take);
    scannedChars += take;
  }

  if (commaChunkIndex === -1 || headerProbe.length === 0) {
    if (totalChars > maxEncodedChars) {
      return { ok: false, status: 413, error: `media exceeds the ${maxMib} MiB limit` };
    }
    return { ok: false, status: 415, error: "unsupported media type" };
  }

  const payloadLength = totalChars - (headerProbe.length + 1);
  if (payloadLength > maxEncodedChars) {
    return { ok: false, status: 413, error: `media exceeds the ${maxMib} MiB limit` };
  }

  // Code In filename parameters are ignored, never reflected in headers.
  const headerMatch = DATA_URL_HEADER_RE.exec(headerProbe);
  if (!headerMatch) {
    return { ok: false, status: 415, error: "unsupported media type" };
  }
  const mime = headerMatch[1]!.toLowerCase();
  if (!MEDIA_TYPES.has(mime)) {
    return { ok: false, status: 415, error: "unsupported media type" };
  }

  if (payloadLength === 0) {
    return { ok: false, status: 422, error: "invalid media encoding" };
  }

  let startChunkIndex = commaChunkIndex;
  let startCharOffset = commaCharOffset + 1;
  while (startChunkIndex < chunks.length && startCharOffset >= chunks[startChunkIndex].length) {
    startChunkIndex++;
    startCharOffset = 0;
  }

  if (payloadLength % 4 !== 0) {
    if (!scanBase64AlphabetAndPadding(chunks, startChunkIndex, startCharOffset)) {
      return { ok: false, status: 415, error: "unsupported media type" };
    }
    return { ok: false, status: 422, error: "invalid media encoding" };
  }

  let lastCode = -1;
  let prevCode = -1;
  for (let ci = chunks.length - 1; ci >= startChunkIndex && prevCode === -1; ci--) {
    const chunk = chunks[ci];
    const minIdx = ci === startChunkIndex ? startCharOffset : 0;
    for (let i = chunk.length - 1; i >= minIdx && prevCode === -1; i--) {
      if (lastCode === -1) lastCode = chunk.charCodeAt(i);
      else prevCode = chunk.charCodeAt(i);
    }
  }
  const padding = (lastCode === 61 ? 1 : 0) + (lastCode === 61 && prevCode === 61 ? 1 : 0);
  const expectedBytes = (payloadLength / 4) * 3 - padding;
  if (expectedBytes <= 0) {
    return { ok: false, status: 422, error: "invalid media encoding" };
  }
  if (expectedBytes > maxBytes) {
    return { ok: false, status: 413, error: `media exceeds the ${maxMib} MiB limit` };
  }

  return {
    ok: true,
    chunks,
    mime,
    startChunkIndex,
    startCharOffset,
    payloadLength,
    expectedBytes,
    maxMib,
    maxBytes,
  };
}

function decodeBase64Window(
  raw: string,
  pos: number,
  end: number,
  isFinal: boolean,
  outChunk: Uint8Array,
): { ok: true; written: number } | { ok: false; status: 415 | 422; error: string } {
  const regularEnd = isFinal ? end - 4 : end;
  let outPos = 0;

  for (let i = pos; i < regularEnd; i += 4) {
    const c0 = raw.charCodeAt(i);
    const c1 = raw.charCodeAt(i + 1);
    const c2 = raw.charCodeAt(i + 2);
    const c3 = raw.charCodeAt(i + 3);
    const v0 = c0 < 128 ? B64_LUT[c0] : -1;
    const v1 = c1 < 128 ? B64_LUT[c1] : -1;
    const v2 = c2 < 128 ? B64_LUT[c2] : -1;
    const v3 = c3 < 128 ? B64_LUT[c3] : -1;
    if ((v0 | v1 | v2 | v3) < 0) {
      return { ok: false, status: 415, error: "unsupported media type" };
    }
    outChunk[outPos++] = (v0 << 2) | (v1 >> 4);
    outChunk[outPos++] = ((v1 & 0x0f) << 4) | (v2 >> 2);
    outChunk[outPos++] = ((v2 & 0x03) << 6) | v3;
  }

  if (isFinal) {
    const i = end - 4;
    const c0 = raw.charCodeAt(i);
    const c1 = raw.charCodeAt(i + 1);
    const c2 = raw.charCodeAt(i + 2);
    const c3 = raw.charCodeAt(i + 3);
    const v0 = c0 < 128 ? B64_LUT[c0] : -1;
    const v1 = c1 < 128 ? B64_LUT[c1] : -1;
    const v2 = c2 < 128 ? B64_LUT[c2] : -1;
    const v3 = c3 < 128 ? B64_LUT[c3] : -1;

    // First two chars can never be invalid or '='; third can only be '=' if fourth is '='.
    if (v0 < 0 || v1 < 0 || v2 === -1 || v3 === -1 || (v2 === -2 && v3 !== -2)) {
      return { ok: false, status: 415, error: "unsupported media type" };
    }

    if (v2 === -2 && v3 === -2) {
      // Double padding "==": lower 4 bits of v1 MUST be 0 (strict canonical base64).
      if ((v1 & 0x0f) !== 0) {
        return { ok: false, status: 422, error: "invalid media encoding" };
      }
      outChunk[outPos++] = (v0 << 2) | (v1 >> 4);
    } else if (v3 === -2) {
      // Single padding "=": lower 2 bits of v2 MUST be 0 (strict canonical base64).
      if ((v2 & 0x03) !== 0) {
        return { ok: false, status: 422, error: "invalid media encoding" };
      }
      outChunk[outPos++] = (v0 << 2) | (v1 >> 4);
      outChunk[outPos++] = ((v1 & 0x0f) << 4) | (v2 >> 2);
    } else {
      outChunk[outPos++] = (v0 << 2) | (v1 >> 4);
      outChunk[outPos++] = ((v1 & 0x0f) << 4) | (v2 >> 2);
      outChunk[outPos++] = ((v2 & 0x03) << 6) | v3;
    }
  }

  return { ok: true, written: outPos };
}

/**
 * Validates a data URL media payload (single string or verified chunk strings)
 * and streams its base64 bytes directly into an atomic `.bin` + `.meta.json`
 * pair on disk using a reusable 64 KiB aligned chunk window (zero giant regex
 * captures, zero full-file RAM decode for payloads > 8 MiB, zero chunks.join("")
 * peak). Populates `cache_entries` and `content_dedup` atomically upon success.
 */
export async function streamMediaToDisk(
  id: string,
  network: string,
  body: unknown,
): Promise<MediaStreamResult> {
  const checked = validateDataUrlHeader(body);
  if (!checked.ok) return checked;

  const {
    chunks,
    mime,
    startChunkIndex,
    startCharOffset,
    payloadLength,
    expectedBytes,
    maxBytes,
    maxMib,
  } = checked;

  const sk = storeKey(network, "media", id);
  let result: MediaStreamResult = { ok: false, status: 502, error: "failed to persist media" };

  await chainOnKey(sk, async () => {
    await ensureCacheDir(network, "media");
    const { binPath, metaPath } = mediaPathsFor(network, id);
    const seq = mediaWriteSeq++;
    const binTmpPath = `${binPath}.${process.pid}.${seq}.tmp`;
    const metaTmpPath = `${metaPath}.${process.pid}.${seq}.tmp`;

    const outChunk = new Uint8Array(STREAM_DECODE_OUT_BYTES);
    const inlineBuffer = expectedBytes <= INLINE_MEDIA_MAX_BYTES ? Buffer.allocUnsafe(expectedBytes) : null;
    const hasher = createHash("sha256");

    let fh: FileHandle | null = null;
    let totalWritten = 0;

    try {
      fh = await open(binTmpPath, "w");
      const activeFh = fh;
      let remainingChars = payloadLength;
      const pendingParts: string[] = [];
      let pendingLen = 0;

      const flushWindow = async (
        raw: string,
        pos: number,
        end: number,
      ): Promise<boolean> => {
        remainingChars -= end - pos;
        const decoded = decodeBase64Window(raw, pos, end, remainingChars === 0, outChunk);
        if (!decoded.ok) {
          result = decoded;
          return false;
        }
        if (totalWritten + decoded.written > maxBytes) {
          result = { ok: false, status: 413, error: `media exceeds the ${maxMib} MiB limit` };
          return false;
        }
        if (decoded.written > 0) {
          const view = outChunk.subarray(0, decoded.written);
          hasher.update(view);
          if (inlineBuffer) {
            inlineBuffer.set(view, totalWritten);
          }
          await writeAll(activeFh, outChunk, decoded.written);
          totalWritten += decoded.written;
        }
        return true;
      };

      for (let ci = startChunkIndex; ci < chunks.length && remainingChars > 0; ci++) {
        const chunk = chunks[ci];
        let offset = ci === startChunkIndex ? startCharOffset : 0;
        const chunkLen = chunk.length;

        while (offset < chunkLen && remainingChars > 0) {
          const available = Math.min(chunkLen - offset, remainingChars);

          // Zero-copy fast path when no partial window is pending and this chunk
          // holds a full 64 KiB aligned window (or the entire remaining tail).
          if (pendingLen === 0 && (available >= STREAM_DECODE_CHUNK_CHARS || available === remainingChars)) {
            const take = Math.min(available, STREAM_DECODE_CHUNK_CHARS);
            if (!(await flushWindow(chunk, offset, offset + take))) return;
            offset += take;
            continue;
          }

          const take = Math.min(available, STREAM_DECODE_CHUNK_CHARS - pendingLen);
          pendingParts.push(offset === 0 && take === chunkLen ? chunk : chunk.slice(offset, offset + take));
          pendingLen += take;
          offset += take;

          if (pendingLen === STREAM_DECODE_CHUNK_CHARS) {
            const windowStr = pendingParts.length === 1 ? pendingParts[0] : pendingParts.join("");
            pendingParts.length = 0;
            pendingLen = 0;
            if (!(await flushWindow(windowStr, 0, windowStr.length))) return;
          }
        }
      }

      if (pendingLen > 0) {
        const windowStr = pendingParts.length === 1 ? pendingParts[0] : pendingParts.join("");
        pendingParts.length = 0;
        pendingLen = 0;
        if (!(await flushWindow(windowStr, 0, windowStr.length))) return;
      }

      if (remainingChars !== 0 || totalWritten !== expectedBytes) {
        result = { ok: false, status: 422, error: "invalid media encoding" };
        return;
      }

      await fh.close();
      fh = null;

      const sha256 = hasher.digest("hex");
      const meta: MediaDiskMeta = { mime, byteLength: totalWritten, sha256 };
      await writeFile(metaTmpPath, JSON.stringify(meta));

      await rename(binTmpPath, binPath);
      await rename(metaTmpPath, metaPath);

      await recordEntry(sk, "media", binPath, totalWritten, network);
      await recordDedupEntry({
        sha256,
        network,
        txSig: id,
        mime,
        byteLength: totalWritten,
      });

      result = {
        ok: true,
        media: {
          mime,
          byteLength: totalWritten,
          sha256,
          binPath,
          ...(inlineBuffer ? { bytes: inlineBuffer } : {}),
        },
      };
    } catch (err) {
      console.error("[media:disk] stream write error:", err);
      result = { ok: false, status: 502, error: "failed to store media on disk" };
    } finally {
      if (fh) await fh.close().catch(() => {});
      if (!result.ok) {
        await unlink(binTmpPath).catch(() => {});
        await unlink(metaTmpPath).catch(() => {});
      }
    }
  });

  return result;
}

function parseMetaJson(raw: string): MediaDiskMeta | null {
  try {
    const parsed = JSON.parse(raw) as Partial<MediaDiskMeta>;
    if (!parsed || typeof parsed !== "object") return null;
    if (typeof parsed.mime !== "string" || !MEDIA_TYPES.has(parsed.mime)) return null;
    if (
      typeof parsed.byteLength !== "number" ||
      !Number.isInteger(parsed.byteLength) ||
      parsed.byteLength <= 0
    ) {
      return null;
    }
    const sha256 = normalizeSha256Hex(parsed.sha256);
    if (!sha256) return null;
    return { mime: parsed.mime, byteLength: parsed.byteLength, sha256 };
  } catch {
    return null;
  }
}

async function tryReadBinAndMeta(
  binPath: string,
  metaPath: string,
): Promise<{ binPath: string; meta: MediaDiskMeta } | null> {
  try {
    const [metaRaw, binStat] = await Promise.all([readFile(metaPath, "utf8"), stat(binPath)]);
    if (!binStat.isFile()) return null;
    const meta = parseMetaJson(metaRaw);
    if (!meta) return null;
    if (binStat.size !== meta.byteLength) return null;
    return { binPath, meta };
  } catch {
    return null;
  }
}

async function findBinAndMeta(
  entryPath: string,
  canonical: { binPath: string; metaPath: string },
): Promise<{ binPath: string; meta: MediaDiskMeta } | null> {
  const candidates: Array<[string, string]> = [];
  if (entryPath.endsWith(".bin")) {
    candidates.push([entryPath, entryPath.slice(0, -4) + ".meta.json"]);
  }
  candidates.push([canonical.binPath, canonical.metaPath]);

  for (const [binPath, metaPath] of candidates) {
    const found = await tryReadBinAndMeta(binPath, metaPath);
    if (found) return found;
  }
  return null;
}

function legacyJsonCandidates(entryPath: string, legacyJsonPath: string): string[] {
  return [entryPath, legacyJsonPath].filter(
    (p) => p.endsWith(".json") && !p.endsWith(".meta.json"),
  );
}

/**
 * Inspect validated `.meta.json` + `.bin` pair on disk without loading binary
 * payload bytes into memory.
 */
export async function getMediaDiskMeta(
  id: string,
  network: string = DEFAULT_NETWORK,
): Promise<(MediaDiskMeta & { binPath: string }) | null> {
  const entry = await getEntry(storeKey(network, "media", id));
  if (!entry) return null;

  const found = await findBinAndMeta(entry.path, mediaPathsFor(network, id));
  return found ? { ...found.meta, binPath: found.binPath } : null;
}

/**
 * Checks if media already exists on disk (either new `.bin` + `.meta.json`
 * format or legacy `.json` data-URL format) without loading media bytes into RAM.
 */
export async function hasMediaOnDisk(
  id: string,
  network: string = DEFAULT_NETWORK,
): Promise<boolean> {
  const sk = storeKey(network, "media", id);
  const entry = await getEntry(sk);
  if (!entry) return false;

  const canonical = mediaPathsFor(network, id);
  if (await findBinAndMeta(entry.path, canonical)) return true;

  for (const legacyPath of legacyJsonCandidates(entry.path, canonical.legacyJsonPath)) {
    try {
      const st = await stat(legacyPath);
      if (st.isFile() && st.size > 0) return true;
    } catch {}
  }

  await removeEntry(sk);
  return false;
}

/**
 * Reads media metadata from disk (and transparently migrates any legacy `.json`
 * data-URL disk entry into `.bin` + `.meta.json`). Only loads `bytes` into RAM
 * when `loadInlineBytes` is true AND `byteLength <= INLINE_MEDIA_MAX_BYTES`.
 */
export async function readMediaDiskEntry(
  id: string,
  network: string = DEFAULT_NETWORK,
  opts?: { loadInlineBytes?: boolean },
): Promise<MediaStreamResult | null> {
  const sk = storeKey(network, "media", id);
  const entry = await getEntry(sk);
  if (!entry) return null;

  const maxMib = getMaxMediaMib();
  const maxBytes = Math.floor(maxMib * MIB);
  const canonical = mediaPathsFor(network, id);
  const found = await findBinAndMeta(entry.path, canonical);

  if (found) {
    if (found.meta.byteLength > maxBytes) {
      return { ok: false, status: 413, error: `media exceeds the ${maxMib} MiB limit` };
    }

    await recordDedupEntry({
      sha256: found.meta.sha256,
      network,
      txSig: id,
      mime: found.meta.mime,
      byteLength: found.meta.byteLength,
    }).catch(() => {});

    let bytes: Buffer | undefined;
    if (opts?.loadInlineBytes && found.meta.byteLength <= INLINE_MEDIA_MAX_BYTES) {
      try {
        bytes = await readFile(found.binPath);
      } catch {
        // Fall through to legacy check / removal if the file disappeared mid-read.
        bytes = undefined;
      }
      if (bytes) {
        return { ok: true, media: { ...found.meta, binPath: found.binPath, bytes } };
      }
    } else {
      return { ok: true, media: { ...found.meta, binPath: found.binPath } };
    }
  }

  // Legacy data-URL `.json` cache entry migration path.
  for (const legacyPath of legacyJsonCandidates(entry.path, canonical.legacyJsonPath)) {
    let legacyBody: string;
    try {
      legacyBody = await readFile(legacyPath, "utf8");
    } catch {
      continue;
    }
    const migrated = await streamMediaToDisk(id, network, legacyBody);
    if (migrated.ok) {
      await unlink(legacyPath).catch(() => {});
      if (!opts?.loadInlineBytes && migrated.media.bytes) {
        const { bytes: _discard, ...diskOnly } = migrated.media;
        return { ok: true, media: diskOnly };
      }
    }
    return migrated;
  }

  await removeEntry(sk);
  return null;
}
