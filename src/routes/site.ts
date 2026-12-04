import { Hono } from "hono";
import { readAsset, decodeAssetData, generateETag } from "../chain/solana";
import { MemoryCache, TTL, getDiskCache, setDiskCache, deduped } from "../cache";
import { isSafePath } from "../site-hosts";
import { isValidSolanaSignature } from "../utils";
import { evaluateSiteFileResponse } from "../verified/sites";

export const siteRouter = new Hono();

const manifestCache = new MemoryCache<string>(200, 8 * 1024 * 1024);
const fileCache = new MemoryCache<Buffer>(500, 64 * 1024 * 1024);
const manifestInflight = new Map<string, Promise<Manifest>>();
const fileInflight = new Map<string, Promise<Buffer>>();

// Bounded concurrency semaphore replacing the old global sequential readQueue.
const SITE_READ_CONCURRENCY = Math.max(1, Number(process.env.SITE_READ_CONCURRENCY) || 8);
let activeSiteReads = 0;
const siteReadWaiters: Array<() => void> = [];

async function withBoundedSiteRead<T>(fn: () => Promise<T>): Promise<T> {
  if (activeSiteReads >= SITE_READ_CONCURRENCY) {
    await new Promise<void>((resolve) => siteReadWaiters.push(resolve));
  }
  activeSiteReads++;
  try {
    return await fn();
  } finally {
    activeSiteReads--;
    const next = siteReadWaiters.shift();
    if (next) next();
  }
}

// Normalized internal manifest format.
export interface Manifest {
  indexPath: string;
  files: Record<string, string>; // path -> txId
}

// Gateway format: { index: { path }, paths: { file: { id } } }
// Iqoogle format: { "file": { txId, hash } }
export function parseManifest(raw: Record<string, unknown>): Manifest {
  const files: Record<string, string> = {};
  let indexPath = "index.html";

  if (raw.paths && typeof raw.paths === "object") {
    const paths = raw.paths as Record<string, { id: string }>;
    for (const [p, entry] of Object.entries(paths)) {
      if (entry?.id) files[p] = entry.id;
    }
    if (raw.index && typeof raw.index === "object" && (raw.index as { path?: string }).path) {
      indexPath = (raw.index as { path: string }).path;
    }
  } else {
    for (const [p, entry] of Object.entries(raw)) {
      if (entry && typeof entry === "object" && (entry as { txId?: string }).txId) {
        files[p] = (entry as { txId: string }).txId;
      }
    }
  }

  return { indexPath, files };
}

const MIME_TYPES: Record<string, string> = {
  html: "text/html;charset=UTF-8",
  htm: "text/html;charset=UTF-8",
  css: "text/css;charset=UTF-8",
  js: "application/javascript;charset=UTF-8",
  mjs: "application/javascript;charset=UTF-8",
  json: "application/json;charset=UTF-8",
  txt: "text/plain;charset=UTF-8",
  xml: "application/xml;charset=UTF-8",
  svg: "image/svg+xml",
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  webp: "image/webp",
  ico: "image/x-icon",
  woff: "font/woff",
  woff2: "font/woff2",
  ttf: "font/ttf",
  eot: "application/vnd.ms-fontobject",
  mp4: "video/mp4",
  webm: "video/webm",
  mp3: "audio/mpeg",
  wav: "audio/wav",
  pdf: "application/pdf",
  wasm: "application/wasm",
};

function getMimeType(path: string): string {
  const ext = path.split(".").pop()?.toLowerCase() ?? "";
  return Object.prototype.hasOwnProperty.call(MIME_TYPES, ext)
    ? MIME_TYPES[ext]
    : "application/octet-stream";
}

async function fetchManifest(sig: string): Promise<Manifest> {
  const key = `manifest:${sig}`;
  const cached = manifestCache.get(key);
  if (cached) return JSON.parse(cached) as Manifest;

  const disk = await getDiskCache("site", sig);
  if (disk) {
    const text = new TextDecoder().decode(disk);
    manifestCache.set(key, text, TTL.META_IMMUTABLE);
    return JSON.parse(text) as Manifest;
  }

  const backfillData = await getDiskCache("meta", `data:${sig}`);
  if (backfillData) {
    try {
      const parsed = JSON.parse(new TextDecoder().decode(backfillData));
      if (parsed.data) {
        const decoded = decodeAssetData(parsed.data);
        const text = decoded.toString("utf-8");
        const raw = JSON.parse(text);
        const manifest = parseManifest(raw);
        if (Object.keys(manifest.files).length > 0) {
          const normalized = JSON.stringify(manifest);
          manifestCache.set(key, normalized, TTL.META_IMMUTABLE);
          await setDiskCache("site", sig, Buffer.from(normalized));
          return manifest;
        }
      }
    } catch {}
  }

  return deduped(manifestInflight, key, async () => {
    const { data } = await withBoundedSiteRead(() => readAsset(sig));
    if (!data) throw new Error("manifest not found");

    const decoded = decodeAssetData(data);
    const text = decoded.toString("utf-8");
    const raw = JSON.parse(text);
    const manifest = parseManifest(raw);

    if (Object.keys(manifest.files).length === 0) {
      throw new Error("invalid manifest: no files found");
    }

    const normalized = JSON.stringify(manifest);
    manifestCache.set(key, normalized, TTL.META_IMMUTABLE);
    await setDiskCache("site", sig, Buffer.from(normalized));
    return manifest;
  });
}

async function fetchFile(sig: string): Promise<Buffer> {
  const key = `file:v2:${sig}`;
  const diskKey = `v2:${sig}`;
  const cached = fileCache.get(key);
  if (cached) return cached;

  const disk = await getDiskCache("site-file", diskKey);
  if (disk) {
    fileCache.set(key, disk, TTL.IMAGE);
    return disk;
  }

  const backfillData = await getDiskCache("meta", `data:${sig}`);
  if (backfillData) {
    try {
      const parsed = JSON.parse(new TextDecoder().decode(backfillData));
      if (parsed.data) {
        const buf = decodeAssetData(parsed.data, parsed.metadata);
        fileCache.set(key, buf, TTL.IMAGE);
        await setDiskCache("site-file", diskKey, buf);
        return buf;
      }
    } catch {}
  }

  return deduped(fileInflight, key, () =>
    withBoundedSiteRead(async () => {
      const rechecked = fileCache.get(key);
      if (rechecked) return rechecked;

      const { data, metadata } = await readAsset(sig);
      if (!data) throw new Error("file not found");

      const buf = decodeAssetData(data, metadata);
      fileCache.set(key, buf, TTL.IMAGE);
      await setDiskCache("site-file", diskKey, buf);
      return buf;
    }),
  );
}

// Parse a single-range "bytes=start-end" header against a known total size.
// Returns null for absent/unsatisfiable/multi-range headers — callers fall back
// to a full 200 response. iOS Safari only ever sends a single open range, so we
// deliberately don't support multipart ranges.
export function parseRange(
  range: string | undefined,
  size: number,
): { start: number; end: number } | null {
  if (!range) return null;
  const m = /^bytes=(\d*)-(\d*)$/.exec(range.trim());
  if (!m) return null;
  const [, rawStart, rawEnd] = m;
  if (rawStart === "" && rawEnd === "") return null;

  let start: number;
  let end: number;
  if (rawStart === "") {
    // suffix range: last N bytes
    const suffix = Number(rawEnd);
    if (suffix <= 0) return null;
    start = Math.max(0, size - suffix);
    end = size - 1;
  } else {
    start = Number(rawStart);
    end = rawEnd === "" ? size - 1 : Math.min(Number(rawEnd), size - 1);
  }

  if (!Number.isFinite(start) || !Number.isFinite(end)) return null;
  if (start > end || start >= size) return null;
  return { start, end };
}

export function buildFileResponse(
  buf: Buffer,
  filePath: string,
  range?: string | null,
): Response {
  const mime = getMimeType(filePath);
  const wantRange = Boolean(range);
  const parsed = parseRange(range ?? undefined, buf.length);
  const spec = evaluateSiteFileResponse({
    mime,
    wantRange,
    rangeStart: parsed ? parsed.start : buf.length,
    rangeEnd: parsed ? parsed.end : buf.length,
    assetSize: buf.length,
    manifestVersion: 1,
  });

  if (spec.status === 416) {
    return new Response(null, {
      status: 416,
      headers: {
        "Content-Range": `bytes */${buf.length}`,
        "Accept-Ranges": "bytes",
        "Cache-Control": spec.cacheControl,
        "Access-Control-Allow-Origin": "*",
        "X-Content-Type-Options": "nosniff",
      },
    });
  }

  const headers: Record<string, string> = {
    "Content-Type": mime,
    "Cache-Control": spec.cacheControl,
    "Access-Control-Allow-Origin": "*",
    "Accept-Ranges": "bytes",
    "X-Content-Type-Options": "nosniff",
    ...(spec.cspHeader ? { "Content-Security-Policy": spec.cspHeader } : {}),
    ETag: generateETag(buf),
  };

  if (parsed) {
    const { start, end } = parsed;
    const slice = buf.subarray(start, end + 1);
    headers["Content-Range"] = `bytes ${start}-${end}/${buf.length}`;
    return new Response(new Uint8Array(slice), { status: 206, headers });
  }

  return new Response(new Uint8Array(buf), { status: 200, headers });
}

export function resolveFile(manifest: Manifest, filePath: string): string | null {
  let p = filePath;
  if (!p || p === "/") p = manifest.indexPath;
  if (p.startsWith("/")) p = p.slice(1);
  return Object.prototype.hasOwnProperty.call(manifest.files, p) ? manifest.files[p] : null;
}

// Request-scoped helper. No globals. Each call serves files from the manifest
// passed in — never from any prior request's manifest.
export async function serveManifestPath(input: {
  manifestSig: string;
  filePath: string;
  indexPath?: string;
  spaFallback?: boolean;
  ifNoneMatch?: string | null;
  range?: string | null;
}): Promise<Response> {
  const { manifestSig, filePath, indexPath, spaFallback, ifNoneMatch, range } = input;

  let manifest: Manifest;
  try {
    manifest = await fetchManifest(manifestSig);
  } catch (e) {
    return new Response(
      `manifest error: ${e instanceof Error ? e.message : "unknown"}`,
      { status: 404, headers: { "Content-Type": "text/plain" } },
    );
  }

  const effectiveIndex = indexPath ?? manifest.indexPath;
  const lookupManifest: Manifest =
    indexPath && indexPath !== manifest.indexPath
      ? { ...manifest, indexPath: effectiveIndex }
      : manifest;

  const directTxId = resolveFile(lookupManifest, filePath);
  let targetTxId: string | null = directTxId;
  let servePath: string;
  if (directTxId) {
    servePath = filePath === "" || filePath === "/"
      ? effectiveIndex
      : (filePath.startsWith("/") ? filePath.slice(1) : filePath);
  } else if (spaFallback) {
    targetTxId = resolveFile(lookupManifest, effectiveIndex);
    servePath = effectiveIndex;
  } else {
    return new Response("not found", {
      status: 404,
      headers: { "Content-Type": "text/plain" },
    });
  }

  if (!targetTxId) {
    return new Response("not found", {
      status: 404,
      headers: { "Content-Type": "text/plain" },
    });
  }

  let buf: Buffer;
  try {
    buf = await fetchFile(targetTxId);
  } catch (e) {
    return new Response(
      `file error: ${e instanceof Error ? e.message : "unknown"}`,
      { status: 500, headers: { "Content-Type": "text/plain" } },
    );
  }

  const res = buildFileResponse(buf, servePath, range);
  // A range request wants bytes, not a 304 — only short-circuit to Not Modified
  // for full requests.
  if (res.status !== 206) {
    const etag = res.headers.get("ETag");
    if (etag && ifNoneMatch === etag) {
      return new Response(null, { status: 304, headers: { ETag: etag } });
    }
  }
  return res;
}

// GET /site/:manifestSig/manifest -> returns normalized manifest as JSON
// Registered before the catch-all `:sig{.+}` so it isn't swallowed by it.
// Lets clients (e.g. iq-wide-web) read the file list + indexPath without
// having to parse the two raw manifest formats themselves.
siteRouter.get("/:sig/manifest", async (c) => {
  const sig = c.req.param("sig");
  if (!isValidSolanaSignature(sig)) return c.text("invalid manifest signature", 400);
  try {
    const manifest = await fetchManifest(sig);
    return c.json({ manifestSig: sig, ...manifest });
  } catch (e) {
    return c.text(
      `manifest error: ${e instanceof Error ? e.message : "unknown"}`,
      404,
    );
  }
});

// GET /site/:manifestSig          -> serves index
// GET /site/:manifestSig/*path    -> serves file at path
siteRouter.get("/:sig{.+}", async (c) => {
  const raw = c.req.param("sig");
  const slashIdx = raw.indexOf("/");
  const manifestSig = slashIdx > 0 ? raw.slice(0, slashIdx) : raw;
  const filePath = slashIdx > 0 ? raw.slice(slashIdx + 1) : "";

  if (!isValidSolanaSignature(manifestSig)) {
    return c.text("invalid manifest signature", 400);
  }
  if (!isSafePath(filePath)) {
    return c.text("unsafe path", 400);
  }

  const response = await serveManifestPath({
    manifestSig,
    filePath,
    spaFallback: true,
    ifNoneMatch: c.req.header("If-None-Match") ?? null,
    range: c.req.header("Range") ?? null,
  });

  if (response.status === 304) return c.body(null, 304);

  const headers: Record<string, string> = {};
  response.headers.forEach((v, k) => { headers[k] = v; });
  const body = await response.arrayBuffer();
  return c.body(body, response.status as 200 | 206 | 416, headers);
});
