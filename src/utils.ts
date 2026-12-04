import { PublicKey } from "@solana/web3.js";
import { isAddress } from "ethers";
import bs58 from "bs58";
import { evaluateNotifyBodySize, NOTIFY_BODY_LIMIT_BYTES } from "./verified/ingest";

/** Cheap base58+length check for a Solana pubkey string. Used by every
 *  route that takes a PDA or wallet in the URL so we reject bad input at
 *  the edge rather than constructing an invalid PublicKey mid-handler. */
export function isValidPublicKey(key: string): boolean {
  try { new PublicKey(key); return true; } catch { return false; }
}

/** Is this any Solana on-chain id - a 32-byte pubkey/PDA OR a 64-byte tx
 *  signature? The chain resolver needs both: /user|/table take pubkeys (32B),
 *  /data|/meta|/img take signatures (64B). */
export function isSolanaId(s: string): boolean {
  if (typeof s !== "string" || s.startsWith("0x")) return false;
  try {
    const len = bs58.decode(s).length;
    return len === 32 || len === 64;
  } catch {
    return false;
  }
}

/** Strict Solana 64-byte base58 transaction signature check. */
export function isValidSolanaSignature(s: string): boolean {
  if (typeof s !== "string" || s.length < 80 || s.startsWith("0x")) return false;
  try {
    return bs58.decode(s).length === 64;
  } catch {
    return false;
  }
}

// EVM id validators

/** EVM tx hash: 0x-prefixed 64 hex chars. */
const HASH_RE = /^0x[0-9a-fA-F]{64}$/;

export function isTxHash(s: string): boolean {
  return typeof s === "string" && HASH_RE.test(s);
}

/** EVM 20-byte address. Uses ethers' checksummed validator. */
export function isEvmAddress(s: string): boolean {
  return typeof s === "string" && isAddress(s);
}

/** Accept both ?fresh=1 and ?fresh=true consistently across routes. */
export function isFreshParam(val: string | undefined | null): boolean {
  return val === "1" || val === "true";
}

/** Read and JSON-parse a request body while enforcing a hard byte ceiling before
 *  allocation/parsing so oversize POSTs return 413 Payload Too Large. */
export async function readJsonBodyWithLimit<T = Record<string, unknown>>(
  req: Request,
  maxBytes = NOTIFY_BODY_LIMIT_BYTES,
): Promise<{ ok: true; body: T; bytes: number } | { ok: false; status: 400 | 413; error: string }> {
  const clHeader = req.headers.get("content-length");
  if (clHeader !== null) {
    const declared = Number(clHeader);
    if (Number.isFinite(declared) && declared > maxBytes) {
      const check = evaluateNotifyBodySize(declared, maxBytes);
      if (!check.ok) {
        return { ok: false, status: 413, error: `payload exceeds ${maxBytes} byte limit` };
      }
    }
  }

  const stream = req.body;
  if (!stream) {
    return { ok: false, status: 400, error: "empty request body" };
  }

  const reader = stream.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      if (!value) continue;
      total += value.byteLength;
      const check = evaluateNotifyBodySize(total, maxBytes);
      if (!check.ok) {
        await reader.cancel().catch(() => {});
        return { ok: false, status: 413, error: `payload exceeds ${maxBytes} byte limit` };
      }
      chunks.push(value);
    }
  } catch {
    return { ok: false, status: 400, error: "failed to read request body" };
  }

  const buf = Buffer.concat(chunks, total);
  try {
    const parsed = JSON.parse(buf.toString("utf8")) as T;
    if (!parsed || typeof parsed !== "object") {
      return { ok: false, status: 400, error: "expected JSON object body" };
    }
    return { ok: true, body: parsed, bytes: total };
  } catch {
    return { ok: false, status: 400, error: "invalid JSON body" };
  }
}
