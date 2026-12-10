// Opt-in circuit-broken Blockzilla getblock cold-miss fallback.
// Disabled by default when BLOCKZILLA_GETBLOCK_URL is unset.

import bs58 from "bs58";
import { CODE_IN_INSTRUCTION_NAMES, IQLABS_PROGRAM_ID, instructionCoder } from "./staged-ingest";

export type CircuitState = "closed" | "open" | "half_open";

export class CircuitBreaker {
  private state: CircuitState = "closed";
  private consecutiveFailures = 0;
  private openedAt = 0;

  constructor(
    private readonly failureThreshold = 3,
    private readonly cooldownMs = 30_000,
    private readonly now: () => number = () => Date.now(),
  ) {}

  getState(): CircuitState {
    if (this.state === "open" && this.now() - this.openedAt >= this.cooldownMs) {
      this.state = "half_open";
    }
    return this.state;
  }

  canAttempt(): boolean {
    const s = this.getState();
    return s === "closed" || s === "half_open";
  }

  recordSuccess(): void {
    this.consecutiveFailures = 0;
    this.state = "closed";
  }

  recordFailure(): void {
    this.consecutiveFailures += 1;
    if (this.state === "half_open" || this.consecutiveFailures >= this.failureThreshold) {
      this.state = "open";
      this.openedAt = this.now();
    }
  }
}

const breaker = new CircuitBreaker();
const stats = { hits: 0, misses: 0, errors: 0 };

export function getBlockzillaGetBlockUrl(): string | null {
  const raw = process.env.BLOCKZILLA_GETBLOCK_URL?.trim().replace(/\/+$/, "");
  return raw || null;
}

export function getBlockzillaStats() {
  const url = getBlockzillaGetBlockUrl();
  if (!url) return { enabled: false };
  return {
    enabled: true,
    circuit: breaker.getState(),
    ...stats,
  };
}

function readShortVecLen(buf: Uint8Array, pos: number): { len: number; next: number } | null {
  let len = 0;
  let shift = 0;
  let p = pos;
  while (p < buf.length && shift <= 14) {
    const b = buf[p++];
    len |= (b & 0x7f) << shift;
    if ((b & 0x80) === 0) return { len, next: p };
    shift += 7;
  }
  return null;
}

function decodeIqInstructionBytes(ixBytes: Buffer): { data: string; metadata: string } | null {
  try {
    const decoded = instructionCoder.decode(ixBytes);
    if (!decoded || !CODE_IN_INSTRUCTION_NAMES.has(decoded.name)) return null;
    const args = decoded.data as Record<string, unknown>;
    const onChainPath = typeof args.on_chain_path === "string"
      ? args.on_chain_path
      : typeof args.onChainPath === "string"
        ? args.onChainPath
        : null;
    const metadata = typeof args.metadata === "string" ? args.metadata : "";
    if (onChainPath === null) return null;
    return { data: onChainPath, metadata };
  } catch {
    return null;
  }
}

function decodeWireTx(wire: Uint8Array): { signature: string; signer?: string; data: string; metadata: string } | null {
  if (wire.length < 70) return null;
  const iqProgramBytes = bs58.decode(IQLABS_PROGRAM_ID);

  const bytesEqual = (a: Uint8Array, b: Uint8Array) =>
    a.length === b.length && a.every((v, i) => v === b[i]);

  if (wire[0] === 0x81) {
    // SIMD-0385 txv1 (tail signatures)
    const numReqSigs = wire[1];
    const numAccounts = wire[4];
    const numInstructions = wire[5];
    if (!numReqSigs || !numAccounts) return null;
    const configMask = new DataView(wire.buffer, wire.byteOffset + 6, 4).getUint32(0, true);
    let mask = configMask >>> 0;
    let configWords = 0;
    while (mask !== 0) {
      mask &= mask - 1;
      configWords += 1;
    }
    let pos = 10 + 32 + configWords * 4;
    if (pos + numAccounts * 32 > wire.length) return null;
    const keys: Uint8Array[] = [];
    for (let i = 0; i < numAccounts; i++) {
      keys.push(wire.subarray(pos, pos + 32));
      pos += 32;
    }
    const sigStart = wire.length - numReqSigs * 64;
    if (sigStart < pos + numInstructions * 4) return null;
    const headers: Array<[number, number, number]> = [];
    for (let i = 0; i < numInstructions; i++) {
      const pidIdx = wire[pos];
      const accLen = wire[pos + 1];
      const dataLen = wire[pos + 2] | (wire[pos + 3] << 8);
      headers.push([pidIdx, accLen, dataLen]);
      pos += 4;
    }
    const signature = bs58.encode(wire.subarray(sigStart, sigStart + 64));
    const signer = keys[0] ? bs58.encode(keys[0]) : undefined;
    for (const [pidIdx, accLen, dataLen] of headers) {
      pos += accLen;
      if (pos + dataLen > sigStart) return null;
      const ixBytes = Buffer.from(wire.subarray(pos, pos + dataLen));
      pos += dataLen;
      if (keys[pidIdx] && bytesEqual(keys[pidIdx], iqProgramBytes)) {
        const iq = decodeIqInstructionBytes(ixBytes);
        if (iq) return { signature, signer, ...iq };
      }
    }
    return null;
  }

  let pos = 0;
  const sigCount = readShortVecLen(wire, pos);
  if (!sigCount || sigCount.len === 0) return null;
  pos = sigCount.next;
  if (pos + sigCount.len * 64 > wire.length) return null;
  const signature = bs58.encode(wire.subarray(pos, pos + 64));
  pos += sigCount.len * 64;
  if (wire[pos] === 0x80) pos += 1;
  else if ((wire[pos] & 0x80) !== 0) return null;
  pos += 3;
  const keyCount = readShortVecLen(wire, pos);
  if (!keyCount) return null;
  pos = keyCount.next;
  if (pos + keyCount.len * 32 > wire.length) return null;
  const keys: Uint8Array[] = [];
  for (let i = 0; i < keyCount.len; i++) {
    keys.push(wire.subarray(pos, pos + 32));
    pos += 32;
  }
  const signer = keys[0] ? bs58.encode(keys[0]) : undefined;
  pos += 32; // blockhash
  const ixCount = readShortVecLen(wire, pos);
  if (!ixCount) return null;
  pos = ixCount.next;
  for (let i = 0; i < ixCount.len; i++) {
    const pidIdx = wire[pos++];
    const accLen = readShortVecLen(wire, pos);
    if (!accLen) return null;
    pos = accLen.next + accLen.len;
    const dataLen = readShortVecLen(wire, pos);
    if (!dataLen || dataLen.next + dataLen.len > wire.length) return null;
    const ixBytes = Buffer.from(wire.subarray(dataLen.next, dataLen.next + dataLen.len));
    pos = dataLen.next + dataLen.len;
    if (keys[pidIdx] && bytesEqual(keys[pidIdx], iqProgramBytes)) {
      const iq = decodeIqInstructionBytes(ixBytes);
      if (iq) return { signature, signer, ...iq };
    }
  }
  return null;
}

export async function tryBlockzillaGetBlockAsset(
  slot: number,
  targetSig: string,
): Promise<{ data: string; metadata: string; signer?: string; blockTime: number | null; slot: number } | null> {
  const baseUrl = getBlockzillaGetBlockUrl();
  if (!baseUrl || !breaker.canAttempt()) return null;

  const timeoutMs = Math.max(100, Number(process.env.BLOCKZILLA_TIMEOUT_MS) || 2500);
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    const resp = await fetch(`${baseUrl}/block-lite/${slot}.json`, { signal: controller.signal });
    if (resp.status === 404) {
      breaker.recordSuccess();
      stats.misses += 1;
      return null;
    }
    if (!resp.ok) {
      breaker.recordFailure();
      stats.errors += 1;
      return null;
    }
    const body = (await resp.json()) as { blockTime?: number; transactions?: unknown[] };
    breaker.recordSuccess();
    const blockTime = typeof body.blockTime === "number" ? body.blockTime : null;
    for (const entry of body.transactions ?? []) {
      const rec = typeof entry === "object" && entry !== null ? (entry as Record<string, unknown>) : null;
      if (rec && (rec.err != null || (rec.meta as { err?: unknown } | undefined)?.err != null)) continue;

      if (rec && rec.signature === targetSig && Array.isArray(rec.instructions)) {
        for (const ix of rec.instructions as Array<Record<string, unknown>>) {
          if (ix.programId !== IQLABS_PROGRAM_ID) continue;
          const rawBytes = typeof ix.dataBase64 === "string"
            ? Buffer.from(ix.dataBase64, "base64")
            : typeof ix.data === "string"
              ? Buffer.from(bs58.decode(ix.data))
              : null;
          if (!rawBytes) continue;
          const iq = decodeIqInstructionBytes(rawBytes);
          if (iq) {
            stats.hits += 1;
            return {
              ...iq,
              signer: typeof rec.signer === "string" ? rec.signer : undefined,
              blockTime,
              slot,
            };
          }
        }
      }

      const wireB64 = typeof entry === "string"
        ? entry
        : typeof rec?.wireBase64 === "string"
          ? rec.wireBase64
          : Array.isArray(rec?.transaction) && typeof rec.transaction[0] === "string"
            ? rec.transaction[0]
            : null;
      if (!wireB64) continue;
      const decoded = decodeWireTx(Buffer.from(wireB64, "base64"));
      if (decoded && decoded.signature === targetSig) {
        stats.hits += 1;
        return {
          data: decoded.data,
          metadata: decoded.metadata,
          signer: decoded.signer,
          blockTime,
          slot,
        };
      }
    }
    stats.misses += 1;
    return null;
  } catch {
    breaker.recordFailure();
    stats.errors += 1;
    return null;
  } finally {
    clearTimeout(timer);
  }
}
