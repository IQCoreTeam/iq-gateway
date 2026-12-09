// Compact media data-URL codecs for /media/:id and chain asset decoding.
//
// Deployed IQ on-chain contracts (Solana Anchor post_chunk/send_code and EVM
// CodeIn.sendCode) type chunk payloads as UTF-8 strings, so raw arbitrary bytes
// are rejected on-chain (Anchor String::from_utf8) and on read (Borsh/ethers).
// Beyond legacy base64 (+33.33% overhead), two valid single-byte UTF-8 codecs
// cut chunk counts and SOL fees with zero contract or SDK changes:
//   - base128: 7-bit ASCII (0x00..0x7F), +14.29% over raw (-14.29% vs base64).
//              Best for standalone codeIn inscriptions (e.g. SolTube videos).
//   - z85:     ZeroMQ printable ASCII, +25.00% over raw (-6.25% vs base64).
//              100% JSON-safe (zero escaping inside writeRow JSON envelopes).

export const MAX_MEDIA_BYTES = 100 * 1024 * 1024; // 100 MiB decoded media limit
// Preserves the historical outer cap for base64 payloads (4 chars per 3 bytes).
export const MAX_ENCODED_BYTES = Math.ceil(MAX_MEDIA_BYTES / 3) * 4;

export type MediaEncoding = "base64" | "z85" | "base128";

export type MediaDecodeResult =
  | { ok: true; mime: string; encoding: MediaEncoding; bytes: Buffer }
  | { ok: false; status: 413 | 415 | 422; error: string };

const MAX_HEADER_LEN = 1024;
// Code In filename parameters are validated and ignored, never reflected in headers.
const HEADER_RE =
  /^data:([^;,]+)(?:;name=(?:[A-Za-z0-9_.!~*'()-]|%[0-9A-Fa-f]{2})*)?;(base64|z85|base128)$/;

// Lookup table for standard base64 alphabet (A-Z, a-z, 0-9, +, /).
const B64_ALPHA = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_DECODE = new Int8Array(128).fill(-1);
for (let i = 0; i < B64_ALPHA.length; i++) B64_DECODE[B64_ALPHA.charCodeAt(i)] = i;

// ZeroMQ Z85 printable ASCII alphabet (85 chars; excludes ", \, ', space, controls).
const Z85_ALPHA =
  "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ.-:+=^!/*?&<>()[]{}@%$#";
const Z85_DECODE = new Int8Array(128).fill(-1);
for (let i = 0; i < Z85_ALPHA.length; i++) Z85_DECODE[Z85_ALPHA.charCodeAt(i)] = i;

export function encodeBase128(bytes: Uint8Array): string {
  if (bytes.length === 0) return "";
  const outLen = Math.ceil((bytes.length * 8) / 7);
  const out = Buffer.allocUnsafe(outLen);
  let bitBuf = 0;
  let bitCount = 0;
  let oi = 0;
  for (let i = 0; i < bytes.length; i++) {
    bitBuf = (bitBuf << 8) | bytes[i];
    bitCount += 8;
    while (bitCount >= 7) {
      bitCount -= 7;
      out[oi++] = (bitBuf >>> bitCount) & 0x7f;
    }
  }
  if (bitCount > 0) {
    out[oi++] = (bitBuf << (7 - bitCount)) & 0x7f;
  }
  return out.toString("utf8");
}

export function decodeBase128(
  payload: string,
  maxBytes = MAX_MEDIA_BYTES,
): { ok: true; bytes: Buffer } | { ok: false; status: 413 | 422; error: string } {
  const len = payload.length;
  if (len === 0 || len % 8 === 1) {
    return { ok: false, status: 422, error: "invalid media encoding" };
  }
  const outLen = Math.floor((len * 7) / 8);
  if (outLen === 0) {
    return { ok: false, status: 422, error: "invalid media encoding" };
  }
  if (outLen > maxBytes) {
    return { ok: false, status: 413, error: "media exceeds the 100 MiB limit" };
  }
  const out = Buffer.allocUnsafe(outLen);
  let bitBuf = 0;
  let bitCount = 0;
  let oi = 0;
  for (let i = 0; i < len; i++) {
    const code = payload.charCodeAt(i);
    if (code > 0x7f) {
      return { ok: false, status: 422, error: "invalid media encoding" };
    }
    bitBuf = (bitBuf << 7) | code;
    bitCount += 7;
    if (bitCount >= 8) {
      bitCount -= 8;
      out[oi++] = (bitBuf >>> bitCount) & 0xff;
    }
  }
  // Canonical check: trailing zero-pad bits (0..6 bits) must all be zero.
  if (bitCount > 0 && (bitBuf & ((1 << bitCount) - 1)) !== 0) {
    return { ok: false, status: 422, error: "invalid media encoding" };
  }
  return { ok: true, bytes: out };
}

export function encodeZ85(bytes: Uint8Array): string {
  if (bytes.length === 0) return "";
  const full = Math.floor(bytes.length / 4);
  const rem = bytes.length % 4;
  const out = Buffer.allocUnsafe(full * 5 + (rem > 0 ? rem + 1 : 0));
  let oi = 0;
  for (let i = 0; i < full * 4; i += 4) {
    let v = ((bytes[i] << 24) | (bytes[i + 1] << 16) | (bytes[i + 2] << 8) | bytes[i + 3]) >>> 0;
    out[oi + 4] = Z85_ALPHA.charCodeAt(v % 85);
    v = Math.floor(v / 85);
    out[oi + 3] = Z85_ALPHA.charCodeAt(v % 85);
    v = Math.floor(v / 85);
    out[oi + 2] = Z85_ALPHA.charCodeAt(v % 85);
    v = Math.floor(v / 85);
    out[oi + 1] = Z85_ALPHA.charCodeAt(v % 85);
    v = Math.floor(v / 85);
    out[oi] = Z85_ALPHA.charCodeAt(v);
    oi += 5;
  }
  if (rem > 0) {
    let v = 0;
    for (let j = 0; j < rem; j++) {
      v = v * 256 + bytes[full * 4 + j];
    }
    for (let j = rem; j >= 0; j--) {
      out[oi + j] = Z85_ALPHA.charCodeAt(v % 85);
      v = Math.floor(v / 85);
    }
  }
  return out.toString("ascii");
}

export function decodeZ85(
  payload: string,
  maxBytes = MAX_MEDIA_BYTES,
): { ok: true; bytes: Buffer } | { ok: false; status: 413 | 422; error: string } {
  const len = payload.length;
  if (len === 0 || len % 5 === 1) {
    return { ok: false, status: 422, error: "invalid media encoding" };
  }
  const full = Math.floor(len / 5);
  const remChars = len % 5;
  const remBytes = remChars > 0 ? remChars - 1 : 0;
  const outLen = full * 4 + remBytes;
  if (outLen === 0) {
    return { ok: false, status: 422, error: "invalid media encoding" };
  }
  if (outLen > maxBytes) {
    return { ok: false, status: 413, error: "media exceeds the 100 MiB limit" };
  }
  const out = Buffer.allocUnsafe(outLen);
  let oi = 0;
  for (let i = 0; i < full * 5; i += 5) {
    let v = 0;
    for (let j = 0; j < 5; j++) {
      const code = payload.charCodeAt(i + j);
      const digit = code < 128 ? Z85_DECODE[code] : -1;
      if (digit < 0) {
        return { ok: false, status: 422, error: "invalid media encoding" };
      }
      v = v * 85 + digit;
    }
    if (v > 0xffffffff) {
      return { ok: false, status: 422, error: "invalid media encoding" };
    }
    out[oi] = (v >>> 24) & 0xff;
    out[oi + 1] = (v >>> 16) & 0xff;
    out[oi + 2] = (v >>> 8) & 0xff;
    out[oi + 3] = v & 0xff;
    oi += 4;
  }
  if (remChars > 0) {
    let v = 0;
    for (let j = 0; j < remChars; j++) {
      const code = payload.charCodeAt(full * 5 + j);
      const digit = code < 128 ? Z85_DECODE[code] : -1;
      if (digit < 0) {
        return { ok: false, status: 422, error: "invalid media encoding" };
      }
      v = v * 85 + digit;
    }
    const maxTail = (1 << (remBytes * 8)) - 1;
    if (v > maxTail) {
      return { ok: false, status: 422, error: "invalid media encoding" };
    }
    for (let j = remBytes - 1; j >= 0; j--) {
      out[oi + j] = v & 0xff;
      v >>>= 8;
    }
  }
  return { ok: true, bytes: out };
}

function decodeBase64Strict(
  payload: string,
  maxBytes = MAX_MEDIA_BYTES,
): { ok: true; bytes: Buffer } | { ok: false; status: 413 | 415 | 422; error: string } {
  const len = payload.length;
  // Validate RFC 4648 character set and padding syntax without regex backtracking.
  // Preserve 415 on syntax violations (e.g. "A===" or illegal chars) to match
  // the original single-regex route behavior.
  let pad = 0;
  if (len > 0 && payload.charCodeAt(len - 1) === 61 /* '=' */) {
    pad = 1;
    if (len > 1 && payload.charCodeAt(len - 2) === 61 /* '=' */) {
      pad = 2;
    }
  }
  const dataLen = len - pad;
  for (let i = 0; i < dataLen; i++) {
    const code = payload.charCodeAt(i);
    if (code >= 128 || B64_DECODE[code] < 0) {
      return { ok: false, status: 415, error: "unsupported media type" };
    }
  }
  if (len === 0 || len % 4 !== 0) {
    return { ok: false, status: 422, error: "invalid media encoding" };
  }
  // Canonical check on trailing unused bits before decoding.
  if (pad === 1 && (B64_DECODE[payload.charCodeAt(len - 2)] & 0x03) !== 0) {
    return { ok: false, status: 422, error: "invalid media encoding" };
  }
  if (pad === 2 && (B64_DECODE[payload.charCodeAt(len - 3)] & 0x0f) !== 0) {
    return { ok: false, status: 422, error: "invalid media encoding" };
  }
  const decodedLen = (len / 4) * 3 - pad;
  if (decodedLen === 0) {
    return { ok: false, status: 422, error: "invalid media encoding" };
  }
  if (decodedLen > maxBytes) {
    return { ok: false, status: 413, error: "media exceeds the 100 MiB limit" };
  }
  const bytes = Buffer.from(payload, "base64");
  if (bytes.length !== decodedLen) {
    return { ok: false, status: 422, error: "invalid media encoding" };
  }
  return { ok: true, bytes };
}

export function encodeMediaDataUrl(
  mime: string,
  bytes: Uint8Array,
  encoding: MediaEncoding = "base128",
  filename?: string,
): string {
  const nameParam = filename ? `;name=${encodeURIComponent(filename)}` : "";
  let encoded: string;
  if (encoding === "base64") {
    encoded = Buffer.from(bytes).toString("base64");
  } else if (encoding === "z85") {
    encoded = encodeZ85(bytes);
  } else {
    encoded = encodeBase128(bytes);
  }
  return `data:${mime}${nameParam};${encoding},${encoded}`;
}

export function decodeMediaDataUrl(
  body: string,
  allowedMimes: ReadonlySet<string>,
  maxMediaBytes = MAX_MEDIA_BYTES,
  maxEncodedBytes = MAX_ENCODED_BYTES,
): MediaDecodeResult {
  if (body.length > maxEncodedBytes) {
    return { ok: false, status: 413, error: "media exceeds the 100 MiB limit" };
  }
  const comma = body.indexOf(",");
  if (comma <= 0 || comma > MAX_HEADER_LEN) {
    return { ok: false, status: 415, error: "unsupported media type" };
  }
  const header = body.slice(0, comma);
  const match = HEADER_RE.exec(header);
  if (!match) {
    return { ok: false, status: 415, error: "unsupported media type" };
  }
  const mime = match[1].toLowerCase();
  if (!allowedMimes.has(mime)) {
    return { ok: false, status: 415, error: "unsupported media type" };
  }
  const encoding = match[2] as MediaEncoding;
  const payload = body.slice(comma + 1);

  const decoded =
    encoding === "base64"
      ? decodeBase64Strict(payload, maxMediaBytes)
      : encoding === "z85"
        ? decodeZ85(payload, maxMediaBytes)
        : decodeBase128(payload, maxMediaBytes);

  if (!decoded.ok) return decoded;
  return { ok: true, mime, encoding, bytes: decoded.bytes };
}

/** Decode any compact (base128/z85) data URL payload for generic asset routes,
 *  returning null if the string is not a compact data URL so callers keep their
 *  existing base64/raw fallback behavior. */
export function decodeCompactDataUrlPayload(data: string): Buffer | null {
  if (!data.startsWith("data:")) return null;
  const comma = data.indexOf(",");
  if (comma <= 0 || comma > MAX_HEADER_LEN) return null;
  const header = data.slice(0, comma);
  const match = HEADER_RE.exec(header);
  if (!match || match[2] === "base64") return null;
  const payload = data.slice(comma + 1);
  const decoded = match[2] === "z85" ? decodeZ85(payload) : decodeBase128(payload);
  return decoded.ok ? decoded.bytes : null;
}
