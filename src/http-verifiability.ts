// Wayfinder verifiability headers, RFC 9530 Content-Digest / Repr-Digest,
// standardized SHA-256 ETag + RFC 9110 If-None-Match matching, and optional
// RFC 9421 Ed25519 HTTP Message Signatures (when GATEWAY_SIGNING_KEY is set).

import { createHash, createPrivateKey, sign as cryptoSign, type KeyObject } from "node:crypto";

export const VERIFIABILITY_EXPOSE_HEADERS = [
  "Content-Digest",
  "Repr-Digest",
  "ETag",
  "X-IQ-Digest",
  "X-IQ-Resolved-Id",
  "X-IQ-Verified",
  "X-IQ-Chain",
  "X-IQ-Slot",
  "X-IQ-Resolved-TTL",
  "Server-Timing",
  "Signature",
  "Signature-Input",
].join(", ");

export function sha256Bytes(data: Buffer | Uint8Array | string): Buffer {
  return createHash("sha256").update(data).digest();
}

export function sha256Hex(data: Buffer | Uint8Array | string): string {
  return sha256Bytes(data).toString("hex");
}

export function sha256Base64(data: Buffer | Uint8Array | string): string {
  return sha256Bytes(data).toString("base64");
}

export function computeSha256ETag(data: Buffer | Uint8Array | string): string {
  return `"sha256-${sha256Hex(data)}"`;
}

/** RFC 9110 weak/strong ETag matcher supporting `*` and comma-separated lists. */
export function etagMatches(ifNoneMatch: string | null | undefined, etag: string): boolean {
  if (!ifNoneMatch) return false;
  const trimmed = ifNoneMatch.trim();
  if (!trimmed) return false;
  if (trimmed === "*") return true;
  const norm = (t: string) => t.trim().replace(/^W\//i, "");
  const target = norm(etag);
  return trimmed.split(",").some((part) => norm(part) === target);
}

let cachedKeyRaw: string | undefined;
let cachedKeyObj: KeyObject | null = null;

function getSigningKey(): KeyObject | null {
  const raw = process.env.GATEWAY_SIGNING_KEY?.trim();
  if (!raw) {
    cachedKeyRaw = undefined;
    cachedKeyObj = null;
    return null;
  }
  if (raw === cachedKeyRaw && cachedKeyObj) return cachedKeyObj;
  try {
    if (raw.includes("BEGIN PRIVATE KEY")) {
      cachedKeyObj = createPrivateKey(raw);
    } else {
      cachedKeyObj = createPrivateKey({
        key: Buffer.from(raw, "base64"),
        format: "der",
        type: "pkcs8",
      });
    }
    cachedKeyRaw = raw;
    return cachedKeyObj;
  } catch {
    cachedKeyRaw = raw;
    cachedKeyObj = null;
    return null;
  }
}

export interface VerifiabilityOptions {
  /** Full representation bytes (used for ETag, X-IQ-Digest, and Repr-Digest). */
  body: Buffer | Uint8Array | string;
  /** Optional partial slice bytes when status is 206 (used for Content-Digest if provided). */
  partialBody?: Buffer | Uint8Array;
  resolvedId: string;
  chain: string;
  isPartial?: boolean;
  slot?: number | null;
  resolvedTtlSeconds?: number | null;
  includeETag?: boolean;
  status?: number;
}

export function buildVerifiabilityHeaders(opts: VerifiabilityOptions): Record<string, string> {
  const fullDigest = sha256Bytes(opts.body);
  const fullHex = fullDigest.toString("hex");
  const fullB64 = fullDigest.toString("base64");

  const headers: Record<string, string> = {
    "X-IQ-Digest": `sha256=${fullHex}`,
    "X-IQ-Resolved-Id": opts.resolvedId,
    "X-IQ-Verified": "true",
    "X-IQ-Chain": opts.chain,
    "Access-Control-Expose-Headers": VERIFIABILITY_EXPOSE_HEADERS,
  };

  if (opts.includeETag !== false) {
    headers["ETag"] = `"sha256-${fullHex}"`;
  }

  if (opts.isPartial) {
    // RFC 9530: Repr-Digest carries the full representation digest on 206 Partial Content.
    headers["Repr-Digest"] = `sha-256=:${fullB64}:`;
    if (opts.partialBody) {
      headers["Content-Digest"] = `sha-256=:${sha256Base64(opts.partialBody)}:`;
    }
  } else {
    headers["Content-Digest"] = `sha-256=:${fullB64}:`;
  }

  if (typeof opts.slot === "number" && Number.isSafeInteger(opts.slot) && opts.slot >= 0) {
    headers["X-IQ-Slot"] = String(opts.slot);
  }
  if (
    typeof opts.resolvedTtlSeconds === "number" &&
    Number.isFinite(opts.resolvedTtlSeconds) &&
    opts.resolvedTtlSeconds > 0
  ) {
    headers["X-IQ-Resolved-TTL"] = String(Math.round(opts.resolvedTtlSeconds));
  }

  const signingKey = getSigningKey();
  if (signingKey) {
    const created = Math.floor(Date.now() / 1000);
    const keyid = process.env.GATEWAY_SIGNING_KEY_ID || "iq-gateway-ed25519";
    const digestHeader = opts.isPartial ? "repr-digest" : "content-digest";
    const digestVal = opts.isPartial ? headers["Repr-Digest"] : headers["Content-Digest"];
    const status = opts.status ?? (opts.isPartial ? 206 : 200);
    const sigParams = `("@status" "${digestHeader}" "x-iq-resolved-id");created=${created};keyid="${keyid}";alg="ed25519"`;
    const sigBase = [
      `"@status": ${status}`,
      `"${digestHeader}": ${digestVal}`,
      `"x-iq-resolved-id": ${opts.resolvedId}`,
      `"@signature-params": ${sigParams}`,
    ].join("\n");
    try {
      const sigBytes = cryptoSign(null, Buffer.from(sigBase, "utf8"), signingKey);
      headers["Signature-Input"] = `sig1=${sigParams}`;
      headers["Signature"] = `sig1=:${sigBytes.toString("base64")}:`;
    } catch {
      // Non-fatal: do not fail response if signing key is incompatible.
    }
  }

  return headers;
}
