// /site/:manifestSig/* - on-chain static site hosting with:
//   - Path Manifest v1 (legacy) and v2 (version "0.2.0": fallback.id, per-file sha256 -> 422,
//     bounded single-hop redirects with loop guard, sanitized headers allowlist, strict 404)
//   - Extended MIME types (.md, .otf, .avif, .webmanifest)
//   - Strict RFC 7233 Range (206 with Repr-Digest, 416 unsatisfiable)
//   - Wayfinder verifiability headers (Content-Digest / Repr-Digest, ETag "sha256-...", X-IQ-*)
//   - HTTP 451 moderation + writeUnlessDenied race-free cache guard
//   - Origin sandboxing (SITE_SANDBOX_DOMAIN -> 302 to https://<base32>.<sandbox>/site/<sig>/...)

import { createHash } from "node:crypto";
import { Hono } from "hono";
import { readAsset, decodeAssetData } from "../chain/solana";
import { MemoryCache, TTL, getDiskCache, setDiskCache, deduped } from "../cache";
import {
  getBlockedContent,
  blockedContentResponse,
  writeUnlessDenied,
  registerModerationPurgeHook,
} from "../cache/moderation";
import { isSafePath } from "../site-hosts";
import { evaluateSiteSandbox, applySandboxHeaders, sandboxRedirectResponse } from "../site-sandbox";
import { buildVerifiabilityHeaders, etagMatches, sha256Hex } from "../http-verifiability";
import { isValidSolanaSignature } from "../utils";
import { evaluateSiteFileResponse } from "../verified/sites";
import { verifiedObjectDiskCache } from "../cache/verified-objects";
import {
  parseChunkedSiteFile,
  SiteChunkError,
  SiteChunkStore,
  type ChunkedSiteFile,
} from "../site-chunked-file";
import { applySitePolicyHeaders, parseSitePolicy, type SitePolicy } from "../site-policy";

export const siteRouter = new Hono();

const siteChunkStore = new SiteChunkStore(
  async (id) => {
    const res = await withBoundedSiteRead(() => readAsset(id));
    return { data: res.data ?? null };
  },
  verifiedObjectDiskCache,
  async (id) => Boolean(await getBlockedContent(id)),
);

const manifestCache = new MemoryCache<string>(200, 8 * 1024 * 1024);
const fileCache = new MemoryCache<Buffer>(500, 64 * 1024 * 1024);
const manifestInflight = new Map<string, Promise<Manifest>>();
const fileInflight = new Map<string, Promise<Buffer>>();

registerModerationPurgeHook((id) => {
  manifestCache.delete(`manifest:${id}`);
  fileCache.delete(`file:v2:${id}`);
});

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

export interface ManifestFileEntry {
  id: string;
  sha256?: string;
  contentType?: string;
}

export interface ManifestRedirect {
  to: string;
  status?: number;
}

export interface Manifest {
  version: 1 | 2;
  indexPath: string;
  files: Record<string, string>; // path -> txId (preserved for backwards compat)
  fileMeta?: Record<string, ManifestFileEntry>;
  chunkedFiles?: Record<string, ChunkedSiteFile>;
  fallbackId?: string;
  redirects?: Record<string, ManifestRedirect>;
  headers?: Record<string, Record<string, string>>;
}

const ALLOWED_REDIRECT_STATUSES = new Set([301, 302, 307, 308]);
const ALLOWED_MANIFEST_HEADERS = new Set([
  "cache-control",
  "content-security-policy",
  "content-type",
  "referrer-policy",
  "x-robots-tag",
]);

function normalizeManifestKey(raw: string): string {
  return raw.replace(/^\/+/, "");
}

function sanitizeHeaderValue(name: string, rawVal: string): string | null {
  if (typeof rawVal !== "string") return null;
  if (/[\r\n\0]/.test(rawVal)) return null;
  const val = rawVal.trim();
  if (!val || val.length > 2048) return null;
  if (name === "cache-control") {
    // Clamp max-age to a sane upper bound (1 year) and strip unknown control chars.
    return val.replace(/max-age=(\d+)/gi, (_, n) => `max-age=${Math.min(Number(n), 31536000)}`);
  }
  return val;
}

export function parseManifest(raw: Record<string, unknown>): Manifest {
  const files: Record<string, string> = {};
  const fileMeta: Record<string, ManifestFileEntry> = {};
  const chunkedFiles: Record<string, ChunkedSiteFile> = {};
  let indexPath = "index.html";

  const rawVersion = typeof raw.version === "string" ? raw.version.trim() : "";
  const hasV2Fields =
    rawVersion.startsWith("0.2") ||
    rawVersion === "2" ||
    raw.fallback !== undefined ||
    raw.redirects !== undefined ||
    raw.headers !== undefined;

  let hasSha256 = false;

  if (raw.paths && typeof raw.paths === "object") {
    const paths = raw.paths as Record<string, { id?: string; sha256?: string; contentType?: string; chunked?: unknown }>;
    for (const [rawPath, entry] of Object.entries(paths)) {
      if (!entry || typeof entry !== "object") continue;
      const p = normalizeManifestKey(rawPath);
      if (entry.chunked !== undefined) {
        const parsedChunked = parseChunkedSiteFile(entry.chunked);
        if (parsedChunked) {
          chunkedFiles[p] = parsedChunked;
          files[p] = parsedChunked.index.id;
          continue;
        }
      }
      if (typeof entry.id !== "string" || !entry.id) continue;
      files[p] = entry.id;
      const meta: ManifestFileEntry = { id: entry.id };
      if (typeof entry.sha256 === "string" && entry.sha256.trim()) {
        meta.sha256 = entry.sha256.trim().replace(/^sha256:/i, "").toLowerCase();
        hasSha256 = true;
      }
      if (typeof entry.contentType === "string" && entry.contentType.trim() && !/[\r\n\0]/.test(entry.contentType)) {
        meta.contentType = entry.contentType.trim();
      }
      fileMeta[p] = meta;
    }
    if (raw.index && typeof raw.index === "object" && typeof (raw.index as { path?: unknown }).path === "string") {
      indexPath = normalizeManifestKey((raw.index as { path: string }).path) || "index.html";
    }
  } else {
    for (const [rawPath, entry] of Object.entries(raw)) {
      if (entry && typeof entry === "object" && typeof (entry as { txId?: unknown }).txId === "string") {
        const p = normalizeManifestKey(rawPath);
        const txId = (entry as { txId: string }).txId;
        files[p] = txId;
        fileMeta[p] = { id: txId };
      }
    }
  }

  const version: 1 | 2 = hasV2Fields || hasSha256 ? 2 : 1;
  const manifest: Manifest = { version, indexPath, files };
  if (version === 2) {
    manifest.fileMeta = fileMeta;
  }
  if (Object.keys(chunkedFiles).length > 0) {
    manifest.chunkedFiles = chunkedFiles;
  }

  if (raw.fallback && typeof raw.fallback === "object") {
    const fbId = (raw.fallback as { id?: unknown }).id;
    if (typeof fbId === "string" && fbId.trim()) {
      manifest.fallbackId = fbId.trim();
    }
  }

  if (raw.redirects && typeof raw.redirects === "object") {
    const redirects: Record<string, ManifestRedirect> = {};
    for (const [fromRaw, target] of Object.entries(raw.redirects as Record<string, unknown>)) {
      const from = normalizeManifestKey(fromRaw);
      if (typeof target === "string" && target.trim()) {
        redirects[from] = { to: target.trim(), status: 302 };
      } else if (target && typeof target === "object") {
        const t = target as { to?: unknown; status?: unknown };
        if (typeof t.to === "string" && t.to.trim()) {
          const st = typeof t.status === "number" && ALLOWED_REDIRECT_STATUSES.has(t.status) ? t.status : 302;
          redirects[from] = { to: t.to.trim(), status: st };
        }
      }
    }
    if (Object.keys(redirects).length > 0) manifest.redirects = redirects;
  }

  if (raw.headers && typeof raw.headers === "object") {
    const sanitizedHeaders: Record<string, Record<string, string>> = {};
    for (const [pathRaw, hdrs] of Object.entries(raw.headers as Record<string, unknown>)) {
      if (!hdrs || typeof hdrs !== "object") continue;
      const clean: Record<string, string> = {};
      for (const [k, v] of Object.entries(hdrs as Record<string, unknown>)) {
        const lower = k.toLowerCase();
        if (!ALLOWED_MANIFEST_HEADERS.has(lower)) continue;
        if (typeof v !== "string") continue;
        const okVal = sanitizeHeaderValue(lower, v);
        if (okVal) clean[lower] = okVal;
      }
      if (Object.keys(clean).length > 0) {
        sanitizedHeaders[normalizeManifestKey(pathRaw)] = clean;
      }
    }
    if (Object.keys(sanitizedHeaders).length > 0) manifest.headers = sanitizedHeaders;
  }

  return manifest;
}

const MIME_TYPES: Record<string, string> = {
  html: "text/html;charset=UTF-8",
  htm: "text/html;charset=UTF-8",
  css: "text/css;charset=UTF-8",
  js: "application/javascript;charset=UTF-8",
  mjs: "application/javascript;charset=UTF-8",
  json: "application/json;charset=UTF-8",
  webmanifest: "application/manifest+json",
  txt: "text/plain;charset=UTF-8",
  md: "text/plain;charset=UTF-8",
  markdown: "text/plain;charset=UTF-8",
  xml: "application/xml;charset=UTF-8",
  svg: "image/svg+xml",
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  webp: "image/webp",
  avif: "image/avif",
  ico: "image/x-icon",
  woff: "font/woff",
  woff2: "font/woff2",
  ttf: "font/ttf",
  otf: "font/otf",
  eot: "application/vnd.ms-fontobject",
  mp4: "video/mp4",
  webm: "video/webm",
  mp3: "audio/mpeg",
  wav: "audio/wav",
  pdf: "application/pdf",
  wasm: "application/wasm",
};

export function getMimeType(path: string): string {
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
    const parsed = JSON.parse(text) as Manifest;
    if (!parsed.version) parsed.version = 1;
    manifestCache.set(key, JSON.stringify(parsed), TTL.META_IMMUTABLE);
    return parsed;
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
        if (Object.keys(manifest.files).length > 0 || manifest.fallbackId) {
          const normalized = JSON.stringify(manifest);
          await writeUnlessDenied(sig, async () => {
            manifestCache.set(key, normalized, TTL.META_IMMUTABLE);
            await setDiskCache("site", sig, Buffer.from(normalized));
          });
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

    if (Object.keys(manifest.files).length === 0 && !manifest.fallbackId) {
      throw new Error("invalid manifest: no files found");
    }

    const normalized = JSON.stringify(manifest);
    await writeUnlessDenied(sig, async () => {
      manifestCache.set(key, normalized, TTL.META_IMMUTABLE);
      await setDiskCache("site", sig, Buffer.from(normalized));
    });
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
        await writeUnlessDenied(sig, async () => {
          fileCache.set(key, buf, TTL.IMAGE);
          await setDiskCache("site-file", diskKey, buf);
        });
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
      await writeUnlessDenied(sig, async () => {
        fileCache.set(key, buf, TTL.IMAGE);
        await setDiskCache("site-file", diskKey, buf);
      });
      return buf;
    }),
  );
}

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
  opts?: {
    resolvedId?: string;
    manifestVersion?: 1 | 2;
    contentTypeOverride?: string;
    customHeaders?: Record<string, string>;
    resolvedTtlSeconds?: number | null;
  },
): Response {
  const mime = opts?.contentTypeOverride || getMimeType(filePath);
  const wantRange = Boolean(range);
  const parsed = parseRange(range ?? undefined, buf.length);
  const spec = evaluateSiteFileResponse({
    mime,
    wantRange,
    rangeStart: parsed ? parsed.start : buf.length,
    rangeEnd: parsed ? parsed.end : buf.length,
    assetSize: buf.length,
    manifestVersion: opts?.manifestVersion ?? 1,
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

  const isPartial = Boolean(parsed);
  const slice = parsed ? buf.subarray(parsed.start, parsed.end + 1) : buf;
  const verifHeaders = buildVerifiabilityHeaders({
    body: buf,
    partialBody: isPartial ? slice : undefined,
    resolvedId: opts?.resolvedId || filePath,
    chain: "solana",
    isPartial,
    resolvedTtlSeconds: opts?.resolvedTtlSeconds,
    status: isPartial ? 206 : 200,
  });

  const headers: Record<string, string> = {
    "Content-Type": mime,
    "Cache-Control": spec.cacheControl,
    "Access-Control-Allow-Origin": "*",
    "Accept-Ranges": "bytes",
    "X-Content-Type-Options": "nosniff",
    ...(spec.cspHeader ? { "Content-Security-Policy": spec.cspHeader } : {}),
    ...verifHeaders,
  };

  if (opts?.customHeaders) {
    for (const [k, v] of Object.entries(opts.customHeaders)) {
      if (k === "content-type") headers["Content-Type"] = v;
      else if (k === "cache-control") headers["Cache-Control"] = v;
      else if (k === "content-security-policy") headers["Content-Security-Policy"] = v;
      else headers[k] = v;
    }
  }

  if (parsed) {
    headers["Content-Range"] = `bytes ${parsed.start}-${parsed.end}/${buf.length}`;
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

function isSafeRedirectLocation(to: string, currentPath: string): boolean {
  if (!to || /[\r\n\0]/.test(to)) return false;
  if (to.startsWith("//")) return false;
  if (/^(javascript|data|vbscript):/i.test(to)) return false;
  const normTo = to.replace(/^\/+/, "");
  const normCur = currentPath.replace(/^\/+/, "");
  // Prevent trivial self-redirect loops.
  if (normTo === normCur) return false;
  return true;
}

export async function serveManifestPath(input: {
  manifestSig: string;
  filePath: string;
  method?: string;
  origin?: string | null;
  indexPath?: string;
  spaFallback?: boolean;
  ifNoneMatch?: string | null;
  range?: string | null;
  resolvedTtlSeconds?: number | null;
}): Promise<Response> {
  const { manifestSig, filePath, method = "GET", origin, indexPath, spaFallback, ifNoneMatch, range, resolvedTtlSeconds } = input;

  // Check HTTP 451 moderation BEFORE fetching manifest.
  const blockedManifest = await getBlockedContent(manifestSig);
  if (blockedManifest) return blockedContentResponse(blockedManifest);

  let manifest: Manifest;
  try {
    manifest = await fetchManifest(manifestSig);
  } catch (e) {
    return new Response(
      `manifest error: ${e instanceof Error ? e.message : "unknown"}`,
      { status: 404, headers: { "Content-Type": "text/plain" } },
    );
  }

  const normalizedReqPath =
    filePath === "" || filePath === "/"
      ? indexPath ?? manifest.indexPath
      : normalizeManifestKey(filePath);

  // Manifest v2 single-hop redirects (loop-guarded).
  if (manifest.version === 2 && manifest.redirects) {
    const redir = Object.prototype.hasOwnProperty.call(manifest.redirects, normalizedReqPath)
      ? manifest.redirects[normalizedReqPath]
      : undefined;
    if (redir && isSafeRedirectLocation(redir.to, normalizedReqPath)) {
      const status = redir.status && ALLOWED_REDIRECT_STATUSES.has(redir.status) ? redir.status : 302;
      return new Response(null, {
        status,
        headers: {
          Location: redir.to,
          "Cache-Control": "public, max-age=300",
          "X-Content-Type-Options": "nosniff",
        },
      });
    }
  }

  const effectiveIndex = indexPath ?? manifest.indexPath;
  const lookupManifest: Manifest =
    indexPath && indexPath !== manifest.indexPath
      ? { ...manifest, indexPath: effectiveIndex }
      : manifest;

  let sitePolicy: SitePolicy | null = null;
  const policyTxId = resolveFile(lookupManifest, "_site.json");
  if (policyTxId && !manifest.chunkedFiles?.["_site.json"]) {
    try {
      const policyBuf = await fetchFile(policyTxId);
      sitePolicy = parseSitePolicy(policyBuf);
    } catch {}
  }

  const directTxId = resolveFile(lookupManifest, filePath);
  let targetTxId: string | null = directTxId;
  let servePath: string;
  let expectedSha256: string | undefined;
  let contentTypeOverride: string | undefined;

  if (directTxId) {
    servePath =
      filePath === "" || filePath === "/"
        ? effectiveIndex
        : normalizeManifestKey(filePath);
    const entryMeta = manifest.fileMeta?.[servePath];
    expectedSha256 = entryMeta?.sha256;
    contentTypeOverride = entryMeta?.contentType;
  } else if (sitePolicy && sitePolicy.spaFallback !== undefined) {
    if (sitePolicy.spaFallback === false) {
      return new Response("not found", { status: 404, headers: { "Content-Type": "text/plain" } });
    }
    const targetPath = typeof sitePolicy.spaFallback === "string" ? sitePolicy.spaFallback : effectiveIndex;
    targetTxId = resolveFile(lookupManifest, targetPath);
    servePath = targetPath;
  } else if (manifest.version === 2) {
    // Manifest v2: strict 404 unless fallback.id is explicitly declared.
    if (manifest.fallbackId) {
      targetTxId = manifest.fallbackId;
      servePath = effectiveIndex;
    } else {
      return new Response("not found", {
        status: 404,
        headers: { "Content-Type": "text/plain" },
      });
    }
  } else if (spaFallback) {
    // Legacy Manifest v1 SPA fallback preserved for backwards compatibility.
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

  // Check HTTP 451 moderation on the resolved asset file ID too!
  const blockedFile = await getBlockedContent(targetTxId);
  if (blockedFile) return blockedContentResponse(blockedFile);

  // PR #40 Verified Chunked /site File Streaming (HEAD / GET / 206 / 416 / 422)
  const chunkedEntry = manifest.chunkedFiles?.[servePath];
  if (chunkedEntry) {
    const mime = getMimeType(servePath);
    const parsed = range ? parseRange(range, chunkedEntry.bytes) : null;
    if (range && !parsed) {
      return new Response(null, {
        status: 416,
        headers: {
          "Content-Range": `bytes */${chunkedEntry.bytes}`,
          "Accept-Ranges": "bytes",
          "Cache-Control": "no-store",
          "Access-Control-Allow-Origin": "*",
          "X-Content-Type-Options": "nosniff",
        },
      });
    }
    if (method === "HEAD") {
      const hdrs = new Headers({
        "Content-Type": mime,
        "Content-Length": String(chunkedEntry.bytes),
        "Accept-Ranges": "bytes",
        "Cache-Control": "public, max-age=31536000, immutable",
        "Access-Control-Allow-Origin": "*",
        "X-Content-Type-Options": "nosniff",
        "X-IQ-Verified": "true",
        "X-IQ-Resolved-Id": chunkedEntry.index.id,
      });
      if (sitePolicy) applySitePolicyHeaders(hdrs, sitePolicy, origin, false);
      return new Response(null, { status: 200, headers: hdrs });
    }
    const start = parsed ? parsed.start : 0;
    const end = parsed ? parsed.end : chunkedEntry.bytes - 1;
    try {
      const payload = await siteChunkStore.readRange(chunkedEntry, start, end);
      const isPartial = Boolean(parsed);
      const digestB64 = createHash("sha256").update(payload).digest("base64");
      const hdrs = new Headers({
        "Content-Type": mime,
        "Content-Length": String(payload.length),
        "Accept-Ranges": "bytes",
        "Content-Digest": `sha-256=:${digestB64}:`,
        ...(isPartial ? { "Content-Range": `bytes ${start}-${end}/${chunkedEntry.bytes}` } : { "Repr-Digest": `sha-256=:${digestB64}:` }),
        "Cache-Control": "public, max-age=31536000, immutable",
        "Access-Control-Allow-Origin": "*",
        "X-Content-Type-Options": "nosniff",
        "X-IQ-Verified": "true",
        "X-IQ-Resolved-Id": chunkedEntry.index.id,
      });
      if (sitePolicy) applySitePolicyHeaders(hdrs, sitePolicy, origin, false);
      return new Response(new Uint8Array(payload), { status: isPartial ? 206 : 200, headers: hdrs });
    } catch (e) {
      if (e instanceof SiteChunkError) {
        return new Response(JSON.stringify({ error: e.message }), {
          status: e.status,
          headers: { "Content-Type": "application/json; charset=UTF-8", "Cache-Control": "no-store" },
        });
      }
      return new Response(`chunk error: ${e instanceof Error ? e.message : "unknown"}`, { status: 500 });
    }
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

  // Manifest v2 integrity check: verify declared per-file sha256 against decoded bytes.
  if (expectedSha256) {
    const actualSha256 = sha256Hex(buf);
    if (actualSha256 !== expectedSha256) {
      return new Response(
        JSON.stringify({
          error: "manifest integrity mismatch",
          path: servePath,
          expected: expectedSha256,
          actual: actualSha256,
        }),
        {
          status: 422,
          headers: {
            "Content-Type": "application/json; charset=UTF-8",
            "Cache-Control": "no-store",
          },
        },
      );
    }
  }

  const customHeaders = manifest.headers
    ? {
        ...(manifest.headers["*"] ?? {}),
        ...(manifest.headers[servePath] ?? {}),
      }
    : undefined;

  const res = buildFileResponse(buf, servePath, range, {
    resolvedId: targetTxId,
    manifestVersion: manifest.version,
    contentTypeOverride,
    customHeaders,
    resolvedTtlSeconds,
  });

  if (sitePolicy) {
    const isSvg = (res.headers.get("Content-Type") || "").includes("image/svg+xml");
    applySitePolicyHeaders(res.headers, sitePolicy, origin, isSvg);
  }

  if (method === "HEAD" && res.status === 200) {
    res.headers.set("Content-Length", String(buf.length));
    return new Response(null, { status: 200, headers: res.headers });
  }

  if (res.status === 200) {
    const etag = res.headers.get("ETag");
    if (etag && etagMatches(ifNoneMatch, etag)) {
      return new Response(null, {
        status: 304,
        headers: {
          ETag: etag,
          "Cache-Control": res.headers.get("Cache-Control") || "public, max-age=300",
          "X-IQ-Resolved-Id": targetTxId,
          "X-IQ-Chain": "solana",
        },
      });
    }
  }
  return res;
}

siteRouter.get("/:sig/manifest", async (c) => {
  const sig = c.req.param("sig");
  if (!isValidSolanaSignature(sig)) return c.text("invalid manifest signature", 400);
  const blocked = await getBlockedContent(sig);
  if (blocked) return blockedContentResponse(blocked);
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

siteRouter.on(["GET", "HEAD"], "/:sig{.+}", async (c) => {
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

  // Pre-redirect HTTP 451 moderation check.
  const blocked = await getBlockedContent(manifestSig);
  if (blocked) return blockedContentResponse(blocked);

  const reqUrl = new URL(c.req.url, "http://localhost");
  const sandbox = evaluateSiteSandbox({
    host: c.req.header("host"),
    route: "site",
    id: manifestSig,
    rawPath: c.req.path,
    filePath,
    search: reqUrl.search,
    method: c.req.method,
    accept: c.req.header("accept"),
    secFetchDest: c.req.header("sec-fetch-dest"),
  });

  if (sandbox.action === "reject") {
    return c.text(sandbox.message, sandbox.status);
  }
  if (sandbox.action === "redirect") {
    return sandboxRedirectResponse(sandbox.location);
  }

  let response = await serveManifestPath({
    manifestSig,
    filePath,
    method: c.req.method,
    origin: c.req.header("origin") ?? null,
    spaFallback: true,
    ifNoneMatch: c.req.header("If-None-Match") ?? null,
    range: c.req.header("Range") ?? null,
  });

  if (sandbox.action === "serve") {
    response = applySandboxHeaders(response, sandbox.sandboxHost);
  }

  if (response.status === 304) {
    const hdrs: Record<string, string> = {};
    response.headers.forEach((v, k) => { hdrs[k] = v; });
    return c.body(null, 304, hdrs);
  }

  return response;
});
