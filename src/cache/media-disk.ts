import { createHash } from "node:crypto";
import { open, readFile, rename, stat, unlink, writeFile, type FileHandle } from "node:fs/promises";
import { join } from "node:path";
import {
  MEDIA_TYPES,
  parseMediaDataUrlChunksHeader,
  streamDecodeMediaPayloadChunks,
} from "../media-encoding";
import { DEFAULT_NETWORK, cacheBaseDir, chainOnKey, ensureCacheDir, hashKey, storeKey } from "./disk";
import { normalizeSha256Hex, recordDedupEntry } from "./dedup-index";
import { isContentBlocked, writeUnlessDenied } from "./moderation";
import { getEntry, recordEntry, removeEntry } from "./store";

const MIB = 1024 * 1024;

export const DEFAULT_MAX_MEDIA_MIB = 100;
export const MAX_ALLOWED_MEDIA_MIB = 1024;
export const INLINE_MEDIA_MAX_BYTES = 8 * 1024 * 1024; // Keep only <= 8 MiB in RAM LRU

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
  | { ok: false; status: 413 | 415 | 422 | 451 | 502; error: string };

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

async function writeAll(fh: FileHandle, buf: Uint8Array): Promise<void> {
  let offset = 0;
  while (offset < buf.byteLength) {
    const { bytesWritten } = await fh.write(buf, offset, buf.byteLength - offset);
    if (bytesWritten <= 0) throw new Error("short write while streaming media to disk");
    offset += bytesWritten;
  }
}

/** Validate a data-URL media payload (single string or verified chunk strings,
 *  encoded in base64, z85, or base128) and stream its decoded bytes into an
 *  atomic `.bin` + `.meta.json` pair in 65,520-char aligned windows (zero
 *  full-file RAM decode for > 8 MiB, zero chunks.join("") peak), guarded by
 *  writeUnlessDenied (451). */
export async function streamMediaToDisk(
  id: string,
  network: string,
  body: unknown,
): Promise<MediaStreamResult> {
  if (await isContentBlocked(id)) {
    return { ok: false, status: 451, error: "Unavailable For Legal Reasons" };
  }

  let chunks: readonly string[];
  if (typeof body === "string") {
    chunks = [body];
  } else if (Array.isArray(body) && body.every((item): item is string => typeof item === "string")) {
    chunks = body;
  } else {
    return { ok: false, status: 415, error: "unsupported media payload" };
  }

  const maxMib = getMaxMediaMib();
  const maxBytes = getMaxMediaBytes();
  const checked = parseMediaDataUrlChunksHeader(chunks, MEDIA_TYPES, maxBytes);
  if (!checked.ok) return checked;

  const { mime, encoding, startChunkIndex, startCharOffset, payloadLength, expectedBytes } = checked;
  const sk = storeKey(network, "media", id);
  let result: MediaStreamResult = { ok: false, status: 502, error: "failed to persist media" };

  await chainOnKey(sk, async () => {
    await ensureCacheDir(network, "media");
    const { binPath, metaPath } = mediaPathsFor(network, id);
    const seq = mediaWriteSeq++;
    const binTmpPath = `${binPath}.${process.pid}.${seq}.tmp`;
    const metaTmpPath = `${metaPath}.${process.pid}.${seq}.tmp`;

    const inlineBuffer = expectedBytes <= INLINE_MEDIA_MAX_BYTES ? Buffer.allocUnsafe(expectedBytes) : null;
    const hasher = createHash("sha256");

    let fh: FileHandle | null = null;
    let totalWritten = 0;

    try {
      fh = await open(binTmpPath, "w");
      const activeFh = fh;
      let overflow = false;

      const decoded = await streamDecodeMediaPayloadChunks(
        chunks,
        startChunkIndex,
        startCharOffset,
        payloadLength,
        encoding,
        async (chunk) => {
          if (totalWritten + chunk.byteLength > maxBytes) {
            overflow = true;
            return;
          }
          hasher.update(chunk);
          if (inlineBuffer) inlineBuffer.set(chunk, totalWritten);
          await writeAll(activeFh, chunk);
          totalWritten += chunk.byteLength;
        },
      );

      if (overflow) {
        result = { ok: false, status: 413, error: `media exceeds the ${maxMib} MiB limit` };
        return;
      }
      if (!decoded.ok) {
        result = decoded;
        return;
      }
      if (totalWritten !== expectedBytes) {
        result = { ok: false, status: 422, error: "invalid media encoding" };
        return;
      }

      await fh.close();
      fh = null;

      const sha256 = hasher.digest("hex");
      const meta: MediaDiskMeta = { mime, byteLength: totalWritten, sha256 };
      await writeFile(metaTmpPath, JSON.stringify(meta));

      const admitted = await writeUnlessDenied(
        id,
        async () => {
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
        },
        async () => {
          await unlink(binTmpPath).catch(() => {});
          await unlink(metaTmpPath).catch(() => {});
        },
      );

      if (!admitted) {
        result = { ok: false, status: 451, error: "Unavailable For Legal Reasons" };
        return;
      }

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
    if (typeof parsed.byteLength !== "number" || !Number.isInteger(parsed.byteLength) || parsed.byteLength <= 0) {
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
    if (!meta || binStat.size !== meta.byteLength) return null;
    return { binPath, meta };
  } catch {
    return null;
  }
}

async function resolveBinAndMeta(
  entryPath: string,
  network: string,
  id: string,
): Promise<{ binPath: string; meta: MediaDiskMeta } | null> {
  const canonical = mediaPathsFor(network, id);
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

/** Inspect validated `.meta.json` + `.bin` pair on disk without loading binary bytes into RAM. */
export async function getMediaDiskMeta(
  id: string,
  network: string = DEFAULT_NETWORK,
): Promise<(MediaDiskMeta & { binPath: string }) | null> {
  const entry = await getEntry(storeKey(network, "media", id));
  if (!entry) return null;
  const found = await resolveBinAndMeta(entry.path, network, id);
  return found ? { ...found.meta, binPath: found.binPath } : null;
}

/** Check if media exists on disk (`.bin` + `.meta.json` or legacy `.json`) without loading bytes into RAM. */
export async function hasMediaOnDisk(
  id: string,
  network: string = DEFAULT_NETWORK,
): Promise<boolean> {
  const sk = storeKey(network, "media", id);
  const entry = await getEntry(sk);
  if (!entry) return false;

  if (await resolveBinAndMeta(entry.path, network, id)) return true;

  const { legacyJsonPath } = mediaPathsFor(network, id);
  for (const legacyPath of [entry.path, legacyJsonPath]) {
    if (!legacyPath.endsWith(".json") || legacyPath.endsWith(".meta.json")) continue;
    try {
      const st = await stat(legacyPath);
      if (st.isFile() && st.size > 0) return true;
    } catch {}
  }

  await removeEntry(sk);
  return false;
}

/** Read media metadata from disk (and transparently migrate legacy `.json` data-URL
 *  entries into `.bin` + `.meta.json`). Loads `bytes` into RAM only when
 *  `byteLength <= INLINE_MEDIA_MAX_BYTES`; larger media streams zero-copy from disk. */
export async function readMediaDiskEntry(
  id: string,
  network: string = DEFAULT_NETWORK,
): Promise<MediaStreamResult | null> {
  const sk = storeKey(network, "media", id);
  const entry = await getEntry(sk);
  if (!entry) return null;

  const maxBytes = getMaxMediaBytes();
  const maxMib = getMaxMediaMib();
  const found = await resolveBinAndMeta(entry.path, network, id);

  if (found) {
    if (found.meta.byteLength > maxBytes) {
      return { ok: false, status: 413, error: `media exceeds the ${maxMib} MiB limit` };
    }

    if (!(await isContentBlocked(id))) {
      await recordDedupEntry({
        sha256: found.meta.sha256,
        network,
        txSig: id,
        mime: found.meta.mime,
        byteLength: found.meta.byteLength,
      }).catch(() => {});
    }

    const bytes =
      found.meta.byteLength <= INLINE_MEDIA_MAX_BYTES
        ? await readFile(found.binPath).catch(() => undefined)
        : undefined;

    return {
      ok: true,
      media: {
        ...found.meta,
        binPath: found.binPath,
        ...(bytes ? { bytes } : {}),
      },
    };
  }

  // Legacy data-URL `.json` cache entry migration path.
  const { legacyJsonPath } = mediaPathsFor(network, id);
  for (const legacyPath of [entry.path, legacyJsonPath]) {
    if (!legacyPath.endsWith(".json") || legacyPath.endsWith(".meta.json")) continue;
    let legacyBody: string;
    try {
      legacyBody = await readFile(legacyPath, "utf8");
    } catch {
      continue;
    }
    const migrated = await streamMediaToDisk(id, network, legacyBody);
    if (migrated.ok) {
      await unlink(legacyPath).catch(() => {});
    }
    return migrated;
  }

  await removeEntry(sk);
  return null;
}
