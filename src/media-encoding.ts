// Unified media data-URL parser, allowlist, and 64 KiB LUT chunked codecs
// supporting base64 (+33.33%), z85 (+25%, JSON-safe), and base128 (+14.29%,
// 7-bit ASCII) with strict canonical validation and zero giant regex captures.

export const MAX_MEDIA_BYTES = 100 * 1024 * 1024; // 100 MiB default decoded limit
export const MAX_ENCODED_BYTES = Math.ceil(MAX_MEDIA_BYTES / 3) * 4;
// 65,520 = LCM(4, 5, 8) * 1638: aligned to base64 (4), z85 (5), and base128 (8) quanta.
const STREAM_DECODE_CHUNK_CHARS = 65_520;
const MAX_OUT_CHUNK_BYTES = (STREAM_DECODE_CHUNK_CHARS / 8) * 7; // 57,330 B (largest across 3 codecs)
const MAX_DATA_URL_HEADER_LEN = 4096;

export type MediaEncoding = "base64" | "z85" | "base128";

// Only passive media is served inline (includes passive HLS playlists and
// MPEG-TS segments, served under strict sandbox CSP + nosniff).
export const MEDIA_TYPES = new Set([
  "image/png", "image/jpeg", "image/gif", "image/webp", "image/avif",
  "audio/mpeg", "audio/mp3", "audio/wav", "audio/x-wav", "audio/ogg",
  "audio/mp4", "audio/aac", "audio/flac",
  "video/mp4", "video/webm", "video/ogg",
  "application/vnd.apple.mpegurl", "video/mp2t",
]);

// Applied ONLY to the short prefix before the first comma (<= 4096 chars).
const DATA_URL_HEADER_RE =
  /^data:([^;,]+)(?:;name=(?:[A-Za-z0-9_.!~*'()-]|%[0-9A-Fa-f]{2})*)?;(base64|z85|base128)$/;

// ASCII lookup table for strict base64 decoding: 0..63 sextet, -2 '=', -1 invalid.
const B64_LUT = new Int8Array(128).fill(-1);
for (let i = 0; i < 26; i++) {
  B64_LUT[65 + i] = i;
  B64_LUT[97 + i] = 26 + i;
}
for (let i = 0; i < 10; i++) B64_LUT[48 + i] = 52 + i;
B64_LUT[43] = 62; // +
B64_LUT[47] = 63; // /
B64_LUT[61] = -2; // =

// ZeroMQ Z85 printable ASCII alphabet (85 chars; excludes ", \, ', space, controls).
const Z85_ALPHA =
  "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ.-:+=^!/*?&<>()[]{}@%$#";
const Z85_LUT = new Int8Array(128).fill(-1);
for (let i = 0; i < Z85_ALPHA.length; i++) Z85_LUT[Z85_ALPHA.charCodeAt(i)] = i;

export interface MediaEncodingError {
  ok: false;
  status: 413 | 415 | 422;
  error: string;
}

function scanBase64AlphabetAndPaddingChunks(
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

function computeExpectedBytesChunks(
  chunks: readonly string[],
  startChunkIndex: number,
  startCharOffset: number,
  payloadLength: number,
  encoding: MediaEncoding,
): { ok: true; expectedBytes: number } | { ok: false; status: 415 | 422; error: string } {
  if (payloadLength === 0) return { ok: false, status: 422, error: "invalid media encoding" };

  if (encoding === "base64") {
    if (payloadLength % 4 !== 0) {
      if (!scanBase64AlphabetAndPaddingChunks(chunks, startChunkIndex, startCharOffset)) {
        return { ok: false, status: 415, error: "unsupported media type" };
      }
      return { ok: false, status: 422, error: "invalid media encoding" };
    }
    let last = -1;
    let prev = -1;
    for (let ci = chunks.length - 1; ci >= startChunkIndex && prev === -1; ci--) {
      const chunk = chunks[ci];
      const minIdx = ci === startChunkIndex ? startCharOffset : 0;
      for (let i = chunk.length - 1; i >= minIdx && prev === -1; i--) {
        if (last === -1) last = chunk.charCodeAt(i);
        else prev = chunk.charCodeAt(i);
      }
    }
    const pad = (last === 61 ? 1 : 0) + (last === 61 && prev === 61 ? 1 : 0);
    const expectedBytes = (payloadLength / 4) * 3 - pad;
    if (expectedBytes <= 0) return { ok: false, status: 422, error: "invalid media encoding" };
    return { ok: true, expectedBytes };
  }

  if (encoding === "z85") {
    const rem = payloadLength % 5;
    if (rem === 1) return { ok: false, status: 422, error: "invalid media encoding" };
    const expectedBytes = Math.floor(payloadLength / 5) * 4 + (rem > 0 ? rem - 1 : 0);
    if (expectedBytes <= 0) return { ok: false, status: 422, error: "invalid media encoding" };
    return { ok: true, expectedBytes };
  }

  // base128 (7 bits per ASCII char, MSB-first)
  if (payloadLength % 8 === 1) return { ok: false, status: 422, error: "invalid media encoding" };
  const expectedBytes = Math.floor((payloadLength * 7) / 8);
  if (expectedBytes <= 0) return { ok: false, status: 422, error: "invalid media encoding" };
  return { ok: true, expectedBytes };
}

/** Validate a data-URL media header across an array of string chunks without
 *  concatenating them via chunks.join(""), and compute exact decoded byte size. */
export function parseMediaDataUrlChunksHeader(
  chunks: readonly string[],
  allowedMimes: ReadonlySet<string> = MEDIA_TYPES,
  maxMediaBytes = MAX_MEDIA_BYTES,
):
  | {
      ok: true;
      mime: string;
      encoding: MediaEncoding;
      startChunkIndex: number;
      startCharOffset: number;
      payloadLength: number;
      expectedBytes: number;
    }
  | MediaEncodingError {
  const maxMediaMib = Number((maxMediaBytes / (1024 * 1024)).toFixed(3));
  const maxEncodedChars = Math.ceil(maxMediaBytes / 3) * 4;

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
      return { ok: false, status: 413, error: `media exceeds the ${maxMediaMib} MiB limit` };
    }
    return { ok: false, status: 415, error: "unsupported media type" };
  }

  const payloadLength = totalChars - (headerProbe.length + 1);
  if (payloadLength > maxEncodedChars) {
    return { ok: false, status: 413, error: `media exceeds the ${maxMediaMib} MiB limit` };
  }

  const headerMatch = DATA_URL_HEADER_RE.exec(headerProbe);
  if (!headerMatch) {
    return { ok: false, status: 415, error: "unsupported media type" };
  }
  const mime = headerMatch[1]!.toLowerCase();
  if (!allowedMimes.has(mime)) {
    return { ok: false, status: 415, error: "unsupported media type" };
  }
  const encoding = headerMatch[2] as MediaEncoding;

  let startChunkIndex = commaChunkIndex;
  let startCharOffset = commaCharOffset + 1;
  while (startChunkIndex < chunks.length && startCharOffset >= chunks[startChunkIndex].length) {
    startChunkIndex++;
    startCharOffset = 0;
  }

  const sized = computeExpectedBytesChunks(chunks, startChunkIndex, startCharOffset, payloadLength, encoding);
  if (!sized.ok) return sized;
  if (sized.expectedBytes > maxMediaBytes) {
    return { ok: false, status: 413, error: `media exceeds the ${maxMediaMib} MiB limit` };
  }

  return {
    ok: true,
    mime,
    encoding,
    startChunkIndex,
    startCharOffset,
    payloadLength,
    expectedBytes: sized.expectedBytes,
  };
}

/** Decode one aligned chunk window [pos, chunkEnd) into `out` with strict
 *  canonical checking. Shared by both streaming disk writes and in-memory decode. */
function decodePayloadChunk(
  rawBody: string,
  pos: number,
  chunkEnd: number,
  isFinal: boolean,
  encoding: MediaEncoding,
  out: Uint8Array,
): { ok: true; written: number } | { ok: false; status: 415 | 422; error: string } {
  let outPos = 0;

  if (encoding === "base64") {
    const regularEnd = isFinal ? chunkEnd - 4 : chunkEnd;
    for (let i = pos; i < regularEnd; i += 4) {
      const c0 = rawBody.charCodeAt(i);
      const c1 = rawBody.charCodeAt(i + 1);
      const c2 = rawBody.charCodeAt(i + 2);
      const c3 = rawBody.charCodeAt(i + 3);
      const v0 = c0 < 128 ? B64_LUT[c0] : -1;
      const v1 = c1 < 128 ? B64_LUT[c1] : -1;
      const v2 = c2 < 128 ? B64_LUT[c2] : -1;
      const v3 = c3 < 128 ? B64_LUT[c3] : -1;
      if ((v0 | v1 | v2 | v3) < 0) {
        return { ok: false, status: 415, error: "unsupported media type" };
      }
      out[outPos++] = (v0 << 2) | (v1 >> 4);
      out[outPos++] = ((v1 & 0x0f) << 4) | (v2 >> 2);
      out[outPos++] = ((v2 & 0x03) << 6) | v3;
    }

    if (isFinal) {
      const i = chunkEnd - 4;
      const c0 = rawBody.charCodeAt(i);
      const c1 = rawBody.charCodeAt(i + 1);
      const c2 = rawBody.charCodeAt(i + 2);
      const c3 = rawBody.charCodeAt(i + 3);
      const v0 = c0 < 128 ? B64_LUT[c0] : -1;
      const v1 = c1 < 128 ? B64_LUT[c1] : -1;
      const v2 = c2 < 128 ? B64_LUT[c2] : -1;
      const v3 = c3 < 128 ? B64_LUT[c3] : -1;
      if (v0 < 0 || v1 < 0 || v2 === -1 || v3 === -1 || (v2 === -2 && v3 !== -2)) {
        return { ok: false, status: 415, error: "unsupported media type" };
      }
      if (v2 === -2 && v3 === -2) {
        if ((v1 & 0x0f) !== 0) return { ok: false, status: 422, error: "invalid media encoding" };
        out[outPos++] = (v0 << 2) | (v1 >> 4);
      } else if (v3 === -2) {
        if ((v2 & 0x03) !== 0) return { ok: false, status: 422, error: "invalid media encoding" };
        out[outPos++] = (v0 << 2) | (v1 >> 4);
        out[outPos++] = ((v1 & 0x0f) << 4) | (v2 >> 2);
      } else {
        out[outPos++] = (v0 << 2) | (v1 >> 4);
        out[outPos++] = ((v1 & 0x0f) << 4) | (v2 >> 2);
        out[outPos++] = ((v2 & 0x03) << 6) | v3;
      }
    }
    return { ok: true, written: outPos };
  }

  if (encoding === "z85") {
    const len = chunkEnd - pos;
    const full = Math.floor(len / 5);
    const remChars = len % 5;
    const fullEnd = pos + full * 5;
    for (let i = pos; i < fullEnd; i += 5) {
      const c0 = rawBody.charCodeAt(i);
      const c1 = rawBody.charCodeAt(i + 1);
      const c2 = rawBody.charCodeAt(i + 2);
      const c3 = rawBody.charCodeAt(i + 3);
      const c4 = rawBody.charCodeAt(i + 4);
      const d0 = c0 < 128 ? Z85_LUT[c0] : -1;
      const d1 = c1 < 128 ? Z85_LUT[c1] : -1;
      const d2 = c2 < 128 ? Z85_LUT[c2] : -1;
      const d3 = c3 < 128 ? Z85_LUT[c3] : -1;
      const d4 = c4 < 128 ? Z85_LUT[c4] : -1;
      if ((d0 | d1 | d2 | d3 | d4) < 0) {
        return { ok: false, status: 422, error: "invalid media encoding" };
      }
      const v = (((d0 * 85 + d1) * 85 + d2) * 85 + d3) * 85 + d4;
      if (v > 0xffffffff) return { ok: false, status: 422, error: "invalid media encoding" };
      out[outPos++] = (v >>> 24) & 0xff;
      out[outPos++] = (v >>> 16) & 0xff;
      out[outPos++] = (v >>> 8) & 0xff;
      out[outPos++] = v & 0xff;
    }
    if (remChars > 0) {
      const remBytes = remChars - 1;
      let v = 0;
      for (let j = 0; j < remChars; j++) {
        const code = rawBody.charCodeAt(fullEnd + j);
        const digit = code < 128 ? Z85_LUT[code] : -1;
        if (digit < 0) return { ok: false, status: 422, error: "invalid media encoding" };
        v = v * 85 + digit;
      }
      if (v > (1 << (remBytes * 8)) - 1) {
        return { ok: false, status: 422, error: "invalid media encoding" };
      }
      for (let j = remBytes - 1; j >= 0; j--) {
        out[outPos + j] = v & 0xff;
        v >>>= 8;
      }
      outPos += remBytes;
    }
    return { ok: true, written: outPos };
  }

  // base128: chunk size is a multiple of 8 chars (56 bits = 7 bytes), so bit state
  // always resets cleanly on every non-final window boundary!
  let bitBuf = 0;
  let bitCount = 0;
  for (let i = pos; i < chunkEnd; i++) {
    const code = rawBody.charCodeAt(i);
    if (code > 0x7f) return { ok: false, status: 422, error: "invalid media encoding" };
    bitBuf = (bitBuf << 7) | code;
    bitCount += 7;
    if (bitCount >= 8) {
      bitCount -= 8;
      out[outPos++] = (bitBuf >>> bitCount) & 0xff;
    }
  }
  if (isFinal && bitCount > 0 && (bitBuf & ((1 << bitCount) - 1)) !== 0) {
    return { ok: false, status: 422, error: "invalid media encoding" };
  }
  return { ok: true, written: outPos };
}

/** Stream-decode a validated data-URL payload across arbitrary string chunk
 *  boundaries in exact 65,520-char aligned windows without chunks.join(""). */
export async function streamDecodeMediaPayloadChunks(
  chunks: readonly string[],
  startChunkIndex: number,
  startCharOffset: number,
  payloadLength: number,
  encoding: MediaEncoding,
  onChunk: (chunk: Uint8Array) => Promise<void> | void,
): Promise<{ ok: true; totalBytes: number } | { ok: false; status: 415 | 422; error: string }> {
  const outChunk = new Uint8Array(MAX_OUT_CHUNK_BYTES);
  let totalBytes = 0;
  let remainingChars = payloadLength;

  const pendingParts: string[] = [];
  let pendingLen = 0;

  const flushWindow = async (
    raw: string,
    pos: number,
    end: number,
  ): Promise<{ ok: true } | { ok: false; status: 415 | 422; error: string }> => {
    const windowLen = end - pos;
    remainingChars -= windowLen;
    const isFinal = remainingChars === 0;
    const decoded = decodePayloadChunk(raw, pos, end, isFinal, encoding, outChunk);
    if (!decoded.ok) return decoded;
    if (decoded.written > 0) {
      await onChunk(outChunk.subarray(0, decoded.written));
      totalBytes += decoded.written;
    }
    return { ok: true };
  };

  for (let ci = startChunkIndex; ci < chunks.length && remainingChars > 0; ci++) {
    const chunk = chunks[ci];
    let offset = ci === startChunkIndex ? startCharOffset : 0;
    const chunkLen = chunk.length;

    while (offset < chunkLen && remainingChars > 0) {
      const available = Math.min(chunkLen - offset, remainingChars);

      // Zero-copy fast path when no partial window is pending and this chunk
      // holds a full 65,520-char aligned window (or the entire remaining tail).
      if (pendingLen === 0 && (available >= STREAM_DECODE_CHUNK_CHARS || available === remainingChars)) {
        const take = Math.min(available, STREAM_DECODE_CHUNK_CHARS);
        const flushed = await flushWindow(chunk, offset, offset + take);
        if (!flushed.ok) return flushed;
        offset += take;
        continue;
      }

      const need = STREAM_DECODE_CHUNK_CHARS - pendingLen;
      const take = Math.min(available, need);
      pendingParts.push(offset === 0 && take === chunkLen ? chunk : chunk.slice(offset, offset + take));
      pendingLen += take;
      offset += take;

      if (pendingLen === STREAM_DECODE_CHUNK_CHARS) {
        const windowStr = pendingParts.length === 1 ? pendingParts[0] : pendingParts.join("");
        pendingParts.length = 0;
        pendingLen = 0;
        const flushed = await flushWindow(windowStr, 0, windowStr.length);
        if (!flushed.ok) return flushed;
      }
    }
  }

  if (pendingLen > 0) {
    const windowStr = pendingParts.length === 1 ? pendingParts[0] : pendingParts.join("");
    pendingParts.length = 0;
    pendingLen = 0;
    const flushed = await flushWindow(windowStr, 0, windowStr.length);
    if (!flushed.ok) return flushed;
  }

  if (remainingChars !== 0) {
    return { ok: false, status: 422, error: "invalid media encoding" };
  }

  return { ok: true, totalBytes };
}

function decodePayloadToBuffer(
  rawBody: string,
  payloadStart: number,
  payloadEnd: number,
  encoding: MediaEncoding,
  expectedBytes: number,
): { ok: true; bytes: Buffer } | { ok: false; status: 415 | 422; error: string } {
  const out = Buffer.allocUnsafe(expectedBytes);
  const scratch = new Uint8Array(Math.min(MAX_OUT_CHUNK_BYTES, Math.max(expectedBytes, 8)));
  let pos = payloadStart;
  let offset = 0;

  while (pos < payloadEnd) {
    const chunkEnd = Math.min(pos + STREAM_DECODE_CHUNK_CHARS, payloadEnd);
    const decoded = decodePayloadChunk(rawBody, pos, chunkEnd, chunkEnd === payloadEnd, encoding, scratch);
    if (!decoded.ok) return decoded;
    if (decoded.written > 0) {
      out.set(scratch.subarray(0, decoded.written), offset);
      offset += decoded.written;
    }
    pos = chunkEnd;
  }

  if (offset !== expectedBytes) {
    return { ok: false, status: 422, error: "invalid media encoding" };
  }
  return { ok: true, bytes: out };
}

export function encodeBase128(bytes: Uint8Array): string {
  if (bytes.length === 0) return "";
  const out = Buffer.allocUnsafe(Math.ceil((bytes.length * 8) / 7));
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
  if (bitCount > 0) out[oi++] = (bitBuf << (7 - bitCount)) & 0x7f;
  return out.toString("utf8");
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
    for (let j = 0; j < rem; j++) v = v * 256 + bytes[full * 4 + j];
    const chars = rem + 1;
    for (let j = chars - 1; j >= 0; j--) {
      out[oi + j] = Z85_ALPHA.charCodeAt(v % 85);
      v = Math.floor(v / 85);
    }
  }
  return out.toString("ascii");
}

export function encodeMediaDataUrl(
  mime: string,
  bytes: Uint8Array,
  encoding: MediaEncoding = "base128",
  filename?: string,
): string {
  const nameParam = filename ? `;name=${encodeURIComponent(filename)}` : "";
  const encoded =
    encoding === "base64"
      ? Buffer.from(bytes).toString("base64")
      : encoding === "z85"
        ? encodeZ85(bytes)
        : encodeBase128(bytes);
  return `data:${mime}${nameParam};${encoding},${encoded}`;
}

export function decodeMediaDataUrl(
  body: string,
  allowedMimes: ReadonlySet<string> = MEDIA_TYPES,
  maxMediaBytes = MAX_MEDIA_BYTES,
): { ok: true; mime: string; encoding: MediaEncoding; bytes: Buffer } | MediaEncodingError {
  const header = parseMediaDataUrlChunksHeader([body], allowedMimes, maxMediaBytes);
  if (!header.ok) return header;
  const decoded = decodePayloadToBuffer(
    body,
    body.length - header.payloadLength,
    body.length,
    header.encoding,
    header.expectedBytes,
  );
  if (!decoded.ok) return decoded;
  return { ok: true, mime: header.mime, encoding: header.encoding, bytes: decoded.bytes };
}

/** Decode compact (base128/z85) data URL payloads for generic asset routes,
 *  returning null for non-compact inputs so callers keep base64/raw behavior. */
export function decodeCompactDataUrlPayload(data: string): Buffer | null {
  if (!data.startsWith("data:")) return null;
  const comma = data.indexOf(",");
  if (comma <= 0 || comma > MAX_DATA_URL_HEADER_LEN) return null;
  const match = DATA_URL_HEADER_RE.exec(data.slice(0, comma));
  if (!match || match[2] === "base64") return null;
  const encoding = match[2] as "z85" | "base128";
  const sized = computeExpectedBytesChunks([data], 0, comma + 1, data.length - (comma + 1), encoding);
  if (!sized.ok || sized.expectedBytes > MAX_MEDIA_BYTES) return null;
  const decoded = decodePayloadToBuffer(data, comma + 1, data.length, encoding, sized.expectedBytes);
  return decoded.ok ? decoded.bytes : null;
}
