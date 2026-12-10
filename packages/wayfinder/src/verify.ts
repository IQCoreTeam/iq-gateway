import type { DigestHeaderSource, SiteManifest, VerificationErrorCode } from "./types.ts";

const HEX_64 = /^[0-9a-f]{64}$/;
const UTF8_ENCODER = new TextEncoder();
const UTF8_DECODER = new TextDecoder("utf-8", { fatal: true });

export function bytesToHex(bytes: Uint8Array): string {
  let out = "";
  for (let i = 0; i < bytes.length; i++) {
    out += bytes[i]!.toString(16).padStart(2, "0");
  }
  return out;
}

export function hexToBytes(hex: string): Uint8Array {
  const out = new Uint8Array(hex.length / 2);
  for (let i = 0; i < out.length; i++) {
    out[i] = Number.parseInt(hex.slice(i * 2, i * 2 + 2), 16);
  }
  return out;
}

/**
 * Runs an async operation under a combined timeout and optional parent AbortSignal.
 */
export async function withTimeout<T>(
  timeoutMs: number,
  parentSignal: AbortSignal | undefined,
  fn: (signal: AbortSignal) => Promise<T>,
  timeoutReason = "wayfinder_timeout",
): Promise<T> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(new Error(timeoutReason)), timeoutMs);
  const signal = parentSignal
    ? AbortSignal.any([parentSignal, controller.signal])
    : controller.signal;
  try {
    return await fn(signal);
  } finally {
    clearTimeout(timer);
  }
}

export function utf8Encode(text: string): Uint8Array<ArrayBuffer> {
  const encoded = UTF8_ENCODER.encode(text);
  const copy = new Uint8Array(encoded.byteLength);
  copy.set(encoded);
  return copy;
}

export function utf8Decode(bytes: Uint8Array): string {
  return UTF8_DECODER.decode(bytes);
}

/**
 * Universal base64 decoder (works identically in Browser, Node, and Bun with zero Node Buffer deps).
 */
export function base64ToBytes(encoded: string): Uint8Array {
  const clean = encoded.trim();
  if (clean.length === 0) return new Uint8Array(0);
  if (clean.length % 4 !== 0 || !/^[A-Za-z0-9+/]*={0,2}$/.test(clean)) {
    throw new Error("Invalid base64 encoding.");
  }
  const binary = globalThis.atob(clean);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) {
    bytes[i] = binary.charCodeAt(i);
  }
  return bytes;
}

/**
 * Universal base64 encoder (works identically in Browser, Node, and Bun).
 */
export function bytesToBase64(bytes: Uint8Array): string {
  let binary = "";
  const chunkSize = 0x8000;
  for (let i = 0; i < bytes.length; i += chunkSize) {
    const slice = bytes.subarray(i, i + chunkSize);
    binary += String.fromCharCode(...slice);
  }
  return globalThis.btoa(binary);
}

/**
 * Decodes canonical base64 Code-In payloads (strict roundtrip equality).
 */
export function decodeCodeInBase64(encoded: string): Uint8Array {
  const bytes = base64ToBytes(encoded);
  if (bytesToBase64(bytes) !== encoded) {
    throw new Error("Invalid canonical base64 Code-In payload.");
  }
  return bytes;
}

/**
 * Universal SHA-256 hex digest using Web Crypto API (Browser + Node 20+ + Bun).
 */
export async function sha256Hex(bytes: Uint8Array): Promise<string> {
  if (!globalThis.crypto?.subtle) {
    throw new Error("Web Crypto SubtleCrypto is unavailable in this runtime.");
  }
  // Create a clean ArrayBuffer-backed copy so SharedArrayBuffer views never fail WebCrypto.
  const copy = new Uint8Array(bytes.byteLength);
  copy.set(bytes);
  const digest = await globalThis.crypto.subtle.digest("SHA-256", copy);
  return bytesToHex(new Uint8Array(digest));
}

/**
 * Formats an RFC 9530 Content-Digest / Repr-Digest header value (`sha-256=:<base64>:`) from raw bytes.
 */
export async function formatContentDigestHeader(bytes: Uint8Array): Promise<string> {
  return formatContentDigestFromHex(await sha256Hex(bytes));
}

/**
 * Formats an RFC 9530 Content-Digest / Repr-Digest header value from a 64-char hex SHA-256 string.
 */
export function formatContentDigestFromHex(hex: string): string {
  const normalized = normalizeExpectedSha256(hex);
  return `sha-256=:${bytesToBase64(hexToBytes(normalized))}:`;
}

export interface ParsedDigest {
  ok: true;
  algorithm: "sha256";
  hex: string;
}

export interface DigestParseFailure {
  ok: false;
  code: "missing_digest" | "malformed_digest";
  message: string;
}

/**
 * Parses `X-IQ-Digest: sha256=<64-hex>` header strictly.
 */
export function parseIqDigestHeader(
  headerValue: string | null,
): ParsedDigest | DigestParseFailure {
  if (headerValue === null || headerValue.trim() === "") {
    return { ok: false, code: "missing_digest", message: "Missing X-IQ-Digest header." };
  }
  const match = /^sha256\s*=\s*([0-9a-fA-F]{64})$/.exec(headerValue.trim());
  if (!match) {
    return {
      ok: false,
      code: "malformed_digest",
      message: `Malformed X-IQ-Digest header: ${headerValue}`,
    };
  }
  return { ok: true, algorithm: "sha256", hex: match[1]!.toLowerCase() };
}

/**
 * Parses an RFC 9530 structured digest header (`Content-Digest` or `Repr-Digest`)
 * for a `sha-256=:<base64>:` member.
 */
export function parseContentDigestHeader(
  headerValue: string | null,
  headerName = "Content-Digest",
): ParsedDigest | DigestParseFailure {
  if (headerValue === null || headerValue.trim() === "") {
    return { ok: false, code: "missing_digest", message: `Missing ${headerName} header.` };
  }

  const members = headerValue
    .split(",")
    .map((m) => m.trim())
    .filter((m) => m.length > 0);

  let foundSha256 = false;
  for (const member of members) {
    const eqIndex = member.indexOf("=");
    if (eqIndex <= 0) {
      return {
        ok: false,
        code: "malformed_digest",
        message: `Malformed ${headerName} member: ${member}`,
      };
    }
    const key = member.slice(0, eqIndex).trim().toLowerCase();
    const rawVal = member.slice(eqIndex + 1).trim();
    if (key !== "sha-256") continue;

    foundSha256 = true;
    const match = /^:([A-Za-z0-9+/=]+):$/.exec(rawVal);
    if (!match) {
      return {
        ok: false,
        code: "malformed_digest",
        message: `Malformed RFC 9530 sha-256 byte sequence in ${headerName}: ${rawVal}`,
      };
    }
    try {
      const decoded = base64ToBytes(match[1]!);
      if (decoded.byteLength !== 32) {
        return {
          ok: false,
          code: "malformed_digest",
          message: `${headerName} sha-256 must decode to 32 bytes, got ${decoded.byteLength}.`,
        };
      }
      return { ok: true, algorithm: "sha256", hex: bytesToHex(decoded) };
    } catch {
      return {
        ok: false,
        code: "malformed_digest",
        message: `Invalid base64 in ${headerName}: ${rawVal}`,
      };
    }
  }

  if (!foundSha256) {
    return {
      ok: false,
      code: "missing_digest",
      message: `${headerName} header did not contain a sha-256 member.`,
    };
  }

  return {
    ok: false,
    code: "malformed_digest",
    message: `Could not parse ${headerName} header: ${headerValue}`,
  };
}

export type CombinedDigestResult =
  | {
      ok: true;
      hex?: string;
      reprHex?: string;
      source: DigestHeaderSource;
    }
  | { ok: false; code: "missing_digest" | "malformed_digest" | "digest_mismatch"; message: string };

/**
 * Extracts and cross-checks RFC 9530 `Repr-Digest`, `Content-Digest`, and `X-IQ-Digest` headers.
 * - On `HTTP 200` (default): all present headers describe the full body and MUST agree; any conflict
 *   immediately flags `digest_mismatch` (tampering).
 * - On `HTTP 206` Partial Content: `Repr-Digest` describes the full representation while
 *   `Content-Digest` / `X-IQ-Digest` describe the partial byte slice.
 */
export function parseResponseDigests(headers: Headers, status = 200): CombinedDigestResult {
  const rawContentDigest = headers.get("content-digest");
  const rawReprDigest = headers.get("repr-digest");
  const rawIqDigest = headers.get("x-iq-digest");

  const parsedContent =
    rawContentDigest !== null
      ? parseContentDigestHeader(rawContentDigest, "Content-Digest")
      : null;
  const parsedRepr =
    rawReprDigest !== null ? parseContentDigestHeader(rawReprDigest, "Repr-Digest") : null;
  const parsedIq = rawIqDigest !== null ? parseIqDigestHeader(rawIqDigest) : null;

  if (parsedContent && !parsedContent.ok && parsedContent.code === "malformed_digest") {
    return parsedContent;
  }
  if (parsedRepr && !parsedRepr.ok && parsedRepr.code === "malformed_digest") {
    return parsedRepr;
  }
  if (parsedIq && !parsedIq.ok && parsedIq.code === "malformed_digest") {
    return parsedIq;
  }

  const contentHex = parsedContent?.ok ? parsedContent.hex : undefined;
  const reprHex = parsedRepr?.ok ? parsedRepr.hex : undefined;
  const iqHex = parsedIq?.ok ? parsedIq.hex : undefined;

  if (contentHex && iqHex && contentHex !== iqHex) {
    return {
      ok: false,
      code: "digest_mismatch",
      message: `Conflicting digest headers: Content-Digest=${contentHex} vs X-IQ-Digest=${iqHex}`,
    };
  }
  const bodyHex = contentHex ?? iqHex;
  const presentCount = (contentHex ? 1 : 0) + (reprHex ? 1 : 0) + (iqHex ? 1 : 0);
  if (presentCount === 0) {
    return {
      ok: false,
      code: "missing_digest",
      message: "Missing Repr-Digest, Content-Digest, and X-IQ-Digest headers.",
    };
  }
  const source: DigestHeaderSource =
    presentCount >= 2
      ? "both"
      : contentHex
        ? "content-digest"
        : reprHex
          ? "repr-digest"
          : "x-iq-digest";

  if (status === 206) {
    return { ok: true, hex: bodyHex, reprHex, source };
  }

  // On full responses (e.g. HTTP 200), Repr-Digest describes the exact same bytes as Content-Digest / X-IQ-Digest.
  if (reprHex && bodyHex && reprHex !== bodyHex) {
    return {
      ok: false,
      code: "digest_mismatch",
      message: `Conflicting digest headers: Repr-Digest=${reprHex} vs body digest=${bodyHex}`,
    };
  }

  return { ok: true, hex: bodyHex ?? reprHex, reprHex, source };
}

export function normalizeExpectedSha256(hex: string): string {
  const normalized = hex.trim().toLowerCase();
  if (!HEX_64.test(normalized)) {
    throw new Error(`Invalid expected SHA-256 hex digest: ${hex}`);
  }
  return normalized;
}

/**
 * Validates HTTP 206 Partial Content Range headers when a caller requested a specific byte slice.
 */
export function verifyByteRangeResponse(
  requestedRange: string,
  status: number,
  headers: Headers,
  bodyLength: number,
):
  | { ok: true; start: number; end: number; totalLength: number | null; isFullRepresentation: boolean }
  | { ok: false; message: string } {
  if (status !== 206) {
    return {
      ok: false,
      message: `Expected HTTP 206 Partial Content for Range ${requestedRange}, received HTTP ${status}.`,
    };
  }
  const contentRange = headers.get("content-range");
  if (!contentRange) {
    return { ok: false, message: "Missing Content-Range header on HTTP 206 response." };
  }
  const crMatch = /^bytes\s+(\d+)-(\d+)\/(\d+|\*)$/.exec(contentRange.trim());
  if (!crMatch) {
    return { ok: false, message: `Malformed Content-Range header: ${contentRange}` };
  }
  const start = Number(crMatch[1]);
  const end = Number(crMatch[2]);
  const totalLength = crMatch[3] === "*" ? null : Number(crMatch[3]);
  if (end < start || (totalLength !== null && end >= totalLength)) {
    return { ok: false, message: `Invalid Content-Range bounds: ${contentRange}` };
  }
  const expectedLen = end - start + 1;
  if (bodyLength !== expectedLen) {
    return {
      ok: false,
      message: `Range body length ${bodyLength} does not match Content-Range length ${expectedLen}.`,
    };
  }
  const reqMatch = /^bytes=(\d+)-(\d*)$/.exec(requestedRange.trim());
  if (reqMatch) {
    const reqStart = Number(reqMatch[1]);
    if (start !== reqStart) {
      return {
        ok: false,
        message: `Content-Range start ${start} does not match requested start ${reqStart}.`,
      };
    }
    if (reqMatch[2]) {
      const reqEnd = Number(reqMatch[2]);
      if (end > reqEnd) {
        return {
          ok: false,
          message: `Content-Range end ${end} exceeds requested end ${reqEnd}.`,
        };
      }
    }
  }
  return {
    ok: true,
    start,
    end,
    totalLength,
    isFullRepresentation: totalLength !== null && start === 0 && end + 1 === totalLength,
  };
}

function extractOptionalSha256(rec: { sha256?: unknown; hash?: unknown }): string | undefined {
  const rawHash =
    typeof rec.sha256 === "string"
      ? rec.sha256
      : typeof rec.hash === "string"
        ? rec.hash
        : undefined;
  if (!rawHash) return undefined;
  const normalized = rawHash.trim().toLowerCase();
  return HEX_64.test(normalized) ? normalized : undefined;
}

/**
 * Parses both IQ Gateway `{ index: { path }, paths: { p: { id, sha256? } } }`
 * and Iqoogle `{ p: { txId, hash? } }` site manifests into a normalized representation.
 */
export function parseSiteManifest(raw: Record<string, unknown>): SiteManifest {
  const files: Record<string, { id: string; sha256?: string }> = {};
  let indexPath = "index.html";

  if (raw.paths && typeof raw.paths === "object" && !Array.isArray(raw.paths)) {
    const paths = raw.paths as Record<
      string,
      { id?: unknown; sha256?: unknown; hash?: unknown }
    >;
    for (const [p, entry] of Object.entries(paths)) {
      if (entry && typeof entry.id === "string" && entry.id.length > 0) {
        files[p.replace(/^\/+/, "")] = { id: entry.id, sha256: extractOptionalSha256(entry) };
      }
    }
    if (
      raw.index &&
      typeof raw.index === "object" &&
      typeof (raw.index as { path?: unknown }).path === "string"
    ) {
      indexPath = (raw.index as { path: string }).path.replace(/^\/+/, "");
    }
  } else {
    for (const [p, entry] of Object.entries(raw)) {
      if (entry && typeof entry === "object" && !Array.isArray(entry)) {
        const rec = entry as { txId?: unknown; sha256?: unknown; hash?: unknown };
        if (typeof rec.txId === "string" && rec.txId.length > 0) {
          files[p.replace(/^\/+/, "")] = { id: rec.txId, sha256: extractOptionalSha256(rec) };
        }
      }
    }
  }

  return { indexPath, files };
}

/**
 * Streams a Fetch Response body chunk-by-chunk while enforcing `maxBytes` strictly before buffering,
 * then computes SHA-256 via Web Crypto.
 */
export async function streamAndHashResponse(
  response: Response,
  maxBytes: number,
): Promise<
  | { ok: true; bytes: Uint8Array; sha256: string }
  | { ok: false; code: VerificationErrorCode; message: string }
> {
  const contentLengthHeader = response.headers.get("content-length");
  if (contentLengthHeader !== null) {
    const declared = Number(contentLengthHeader);
    if (Number.isFinite(declared) && declared > maxBytes) {
      await response.body?.cancel().catch(() => {});
      return {
        ok: false,
        code: "size_exceeded",
        message: `Declared content-length ${declared} exceeds maxBytes ${maxBytes}.`,
      };
    }
  }

  if (!response.body) {
    const empty = new Uint8Array(0);
    return { ok: true, bytes: empty, sha256: await sha256Hex(empty) };
  }

  const reader = response.body.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;

  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      if (!value) continue;
      total += value.byteLength;
      if (total > maxBytes) {
        await reader.cancel().catch(() => {});
        return {
          ok: false,
          code: "size_exceeded",
          message: `Streamed body exceeded maxBytes ${maxBytes}.`,
        };
      }
      chunks.push(value);
    }
  } finally {
    reader.releaseLock();
  }

  const combined = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    combined.set(chunk, offset);
    offset += chunk.byteLength;
  }

  const digest = await sha256Hex(combined);
  return { ok: true, bytes: combined, sha256: digest };
}
