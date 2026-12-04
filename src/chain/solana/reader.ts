import { Connection, PublicKey, type VersionedTransactionResponse } from "@solana/web3.js";
import { BorshInstructionCoder } from "@coral-xyz/anchor";
import iqlabs, { contract } from "@iqlabs-official/solana-sdk";
import { createHash } from "node:crypto";
import bs58 from "bs58";
import {
  isHeliusEnabled,
  HELIUS_RPC,
  heliusGetAllSignatures,
  heliusGetSignatures,
  heliusBatchGetTransactions,
} from "./helius";
import { enqueueRpc, getQueueStats, getQueueConfig, type Priority } from "../rpc-queue";
import { recordSignerSig } from "./signer-index";
import { isSolanaId } from "../../utils";
import { evaluateReadOutcome } from "../../verified/chain";

const PRIMARY_RPC = HELIUS_RPC || process.env.SOLANA_RPC_ENDPOINT || "https://api.mainnet-beta.solana.com";
const FALLBACK_RPC = process.env.SOLANA_RPC_ENDPOINT || "https://api.mainnet-beta.solana.com";

iqlabs.setRpcUrl(PRIMARY_RPC);
let solConnection = new Connection(PRIMARY_RPC);
const assetReadRps =
  process.env.SOLANA_ASSET_READ_RPS === undefined
    ? undefined
    : Number(process.env.SOLANA_ASSET_READ_RPS);
if (assetReadRps !== undefined && (!Number.isFinite(assetReadRps) || assetReadRps <= 0)) {
  throw new Error("SOLANA_ASSET_READ_RPS must be positive");
}

if (isHeliusEnabled()) {
  console.log("[reader] Helius RPC enabled - using batch transactions + enhanced endpoints");
}

// RPC metrics

const metrics = {
  totalCalls: 0,
  rateLimited: 0,
  errors: 0,
  fallbacks: 0,
  heliusCalls: 0,
};

export function getRpcMetrics() {
  return {
    ...metrics,
    heliusEnabled: isHeliusEnabled(),
    queue: getQueueStats(),
  };
}

async function withRetry<T>(
  fn: () => Promise<T>,
  priority: Priority = "interactive",
  maxRetries = 2,
): Promise<T> {
  return enqueueRpc(priority, async () => {
    metrics.totalCalls++;
    for (let i = 0; i <= maxRetries; i++) {
      try {
        return await fn();
      } catch (e) {
        const msg = e instanceof Error ? e.message : String(e);

        if (msg.includes("429") && i < maxRetries) {
          metrics.rateLimited++;
          const delay = 1000 * 2 ** i;
          console.warn(`[reader] 429 rate-limited, retry ${i + 1}/${maxRetries} after ${delay}ms`);
          await new Promise((r) => setTimeout(r, delay));
          continue;
        }

        if (
          i === 0 &&
          (msg.includes("fetch failed") ||
            msg.includes("ECONNREFUSED") ||
            msg.includes("503") ||
            msg.includes("max usage reached"))
        ) {
          metrics.fallbacks++;
          console.warn(`[reader] Primary RPC failed (${msg}), trying fallback`);
          iqlabs.setRpcUrl(FALLBACK_RPC);
          solConnection = new Connection(FALLBACK_RPC);
          try {
            return await fn();
          } finally {
            iqlabs.setRpcUrl(PRIMARY_RPC);
            solConnection = new Connection(PRIMARY_RPC);
          }
        }

        metrics.errors++;
        throw e;
      }
    }
    throw new Error("unreachable");
  });
}

// Pure helpers

export function generateETag(content: string | Buffer): string {
  return `"${createHash("sha256").update(content).digest("hex").slice(0, 16)}"`;
}

export function decodeAssetData(data: string, metadata?: string): Buffer {
  let iqGitBlob = false;
  if (metadata) {
    try {
      const parsed = JSON.parse(metadata);
      iqGitBlob =
        parsed.filetype === "application/octet-stream" &&
        typeof parsed.filename === "string" &&
        parsed.filename.startsWith("iqgit-blob:");
    } catch { /* Older assets may not have JSON metadata. */ }
  }
  if (iqGitBlob) {
    const decoded = Buffer.from(data, "base64");
    if (decoded.toString("base64") !== data) throw new Error("invalid IQ Git blob encoding");
    return decoded;
  }
  if (data.startsWith("data:")) {
    return Buffer.from(data.split(",")[1], "base64");
  }
  if (/^[A-Za-z0-9+/=]+$/.test(data.slice(0, 100)) && data.length > 100) {
    return Buffer.from(data, "base64");
  }
  return Buffer.from(data);
}

export function detectImageType(buf: Buffer): string | null {
  if (buf.length < 4) return null;
  if (buf[0] === 0x89 && buf[1] === 0x50) return "image/png";
  if (buf[0] === 0xff && buf[1] === 0xd8) return "image/jpeg";
  if (buf[0] === 0x47 && buf[1] === 0x49) return "image/gif";
  if (buf.length > 10 && buf[8] === 0x57 && buf[9] === 0x45) return "image/webp";
  const head = buf.subarray(0, 256).toString("utf8").replace(/^\uFEFF/, "").trimStart();
  if (/^<(\?xml|svg[\s>])/i.test(head) && /<svg[\s>]/i.test(head)) return "image/svg+xml";
  return null;
}

function toBase58Key(k: any): string {
  if (typeof k === "string") return k;
  if (k && typeof k.toBase58 === "function") return k.toBase58();
  if (k?.pubkey) return toBase58Key(k.pubkey);
  return String(k ?? "");
}

/** Collect all static + ALT loaded account keys from a web3.js or raw JSON tx
 *  without ever crashing on versioned v0/v1 transactions using ALTs. */
export function collectAccountKeys(tx: any): string[] {
  const msg = tx?.transaction?.message;
  if (!msg) return [];
  if (typeof msg.getAccountKeys === "function") {
    try {
      const keys = msg.getAccountKeys({ accountKeysFromLookups: tx.meta?.loadedAddresses });
      const out: string[] = [];
      for (let i = 0; i < keys.length; i++) {
        const k = keys.get(i);
        if (k) out.push(k.toBase58());
      }
      if (out.length > 0) return out;
    } catch {
      // Fallback to static + loadedAddresses below when lookups are absent
    }
  }
  const baseKeys: any[] = msg.staticAccountKeys ?? msg.accountKeys ?? [];
  const out = baseKeys.map(toBase58Key).filter(Boolean);
  for (const k of tx.meta?.loadedAddresses?.writable ?? []) out.push(toBase58Key(k));
  for (const k of tx.meta?.loadedAddresses?.readonly ?? []) out.push(toBase58Key(k));
  return out;
}

function isTxFailed(tx: any): boolean {
  return tx?.meta?.err !== null && tx?.meta?.err !== undefined;
}

export async function readAsset(txSig: string) {
  const tx = await withRetry(() =>
    solConnection.getTransaction(txSig, { maxSupportedTransactionVersion: 1 }),
  );
  if (!tx) {
    evaluateReadOutcome("solana", "missing");
    throw new Error("transaction not found");
  }
  if (isTxFailed(tx)) {
    evaluateReadOutcome("solana", "failed");
    throw new Error("transaction failed on chain");
  }

  const result = await iqlabs.reader.readUserInventoryCodeInFromTx(
    tx,
    assetReadRps === undefined
      ? undefined
      : { maxRps: assetReadRps, maxConcurrency: getQueueConfig().concurrency },
  );
  const accountKeys = collectAccountKeys(tx);
  const signer = accountKeys[0];
  evaluateReadOutcome("solana", "ok", {
    isVersionedV0: tx.version === 0,
    altLookupsProvided: Boolean(tx.meta?.loadedAddresses) || tx.version !== 0,
  });

  return {
    ...result,
    signer,
    blockTime: tx.blockTime ?? null,
    slot: tx.slot,
  };
}

export async function listUserAssets(userPubkey: string, limit = 20, before?: string) {
  return withRetry(() => iqlabs.reader.fetchInventoryTransactions(new PublicKey(userPubkey), limit, before));
}

export async function listUserSessions(userPubkey: string) {
  return withRetry(() => iqlabs.reader.getSessionPdaList(userPubkey));
}

export async function readUserState(userPubkey: string) {
  return withRetry(() => iqlabs.reader.readUserState(userPubkey));
}

export async function fetchUserConnections(userPubkey: string) {
  return withRetry(() => iqlabs.reader.fetchUserConnections(userPubkey, { speed: "medium" }));
}

export async function fetchRecentSignatures(
  tablePda: string,
  limit = 50,
  before?: string,
): Promise<string[]> {
  if (isHeliusEnabled()) {
    try {
      metrics.heliusCalls++;
      metrics.totalCalls++;
      return await heliusGetSignatures(tablePda, limit, before, "interactive");
    } catch (e) {
      console.warn("[reader] Helius sig fetch failed, falling back:", e instanceof Error ? e.message : e);
    }
  }

  return withRetry(async () => {
    const sigs = await solConnection.getSignaturesForAddress(new PublicKey(tablePda), {
      limit,
      ...(before && { before }),
    });
    return sigs
      .filter((s: { err?: unknown }) => s.err === null || s.err === undefined)
      .map((s: { signature: string }) => s.signature);
  });
}

function formatRow(
  sig: string,
  data: string | null,
  metadata: string,
  signer?: string,
  blockTime?: number,
  onChainPath?: string,
): Record<string, unknown> {
  let row: Record<string, unknown>;
  if (!data) {
    row = { signature: sig, metadata, data: null };
  } else {
    let parsed: unknown;
    try { parsed = JSON.parse(data); } catch {}
    row =
      parsed && typeof parsed === "object" && !Array.isArray(parsed)
        ? { ...(parsed as Record<string, unknown>), __txSignature: sig }
        : { signature: sig, metadata, data };
  }
  if (signer) row.__signer = signer;
  if (typeof blockTime === "number") row.__blockTime = blockTime;
  if (typeof onChainPath === "string") row.__onChainPath = onChainPath;
  if (signer) recordSignerSig(signer, sig);
  return row;
}

function extractRawTxMeta(raw: any): { signer?: string; blockTime?: number; accountKeys: string[] } {
  const accountKeys = collectAccountKeys(raw);
  return {
    signer: accountKeys[0],
    blockTime: typeof raw?.blockTime === "number" ? raw.blockTime : undefined,
    accountKeys,
  };
}

/**
 * Fetch a single transaction for /notify validation (meta.err and table-PDA
 * membership) and return the fetched VersionedTransactionResponse so
 * readSingleRow can decode it directly without a second getTransaction call.
 * Returns undefined for non-Solana test signatures, { found: false } if the
 * RPC cannot serve the tx yet, or { found: true, ... } when present.
 */
export async function readOuterNotifyTx(txSig: string): Promise<
  | undefined
  | { found: false }
  | {
      found: true;
      tx: VersionedTransactionResponse;
      err: unknown;
      accountKeys: string[];
      signer?: string;
      blockTime?: number;
    }
> {
  if (!isSolanaId(txSig) || txSig.length < 80) return undefined;
  return withRetry(async () => {
    const tx = await solConnection.getTransaction(txSig, {
      maxSupportedTransactionVersion: 1,
      commitment: "confirmed",
    });
    if (!tx) return { found: false as const };
    const accountKeys = collectAccountKeys(tx);
    return {
      found: true as const,
      tx,
      err: tx.meta?.err ?? null,
      accountKeys,
      signer: accountKeys[0],
      blockTime: typeof tx.blockTime === "number" ? tx.blockTime : undefined,
    };
  });
}

export async function readSingleRow(
  sig: string,
  preloaded?: {
    signer?: string;
    blockTime?: number;
    onChainPath?: string;
    tx?: VersionedTransactionResponse;
  },
): Promise<Record<string, unknown> | null> {
  return withRetry(async () => {
    try {
      const readOpts =
        assetReadRps === undefined
          ? undefined
          : { maxRps: assetReadRps, maxConcurrency: getQueueConfig().concurrency };
      if (preloaded?.tx) {
        if (isTxFailed(preloaded.tx)) {
          evaluateReadOutcome("solana", "failed");
          return null;
        }
        const codeIn = await iqlabs.reader.readUserInventoryCodeInFromTx(preloaded.tx, readOpts);
        const keys = collectAccountKeys(preloaded.tx);
        const signer = preloaded.signer ?? keys[0];
        const blockTime =
          preloaded.blockTime ?? (typeof preloaded.tx.blockTime === "number" ? preloaded.tx.blockTime : undefined);
        evaluateReadOutcome("solana", "ok");
        return formatRow(sig, codeIn.data, codeIn.metadata, signer, blockTime, preloaded.onChainPath);
      }

      const tx = await solConnection.getTransaction(sig, { maxSupportedTransactionVersion: 1 });
      if (!tx) {
        evaluateReadOutcome("solana", "missing");
        return null;
      }
      if (isTxFailed(tx)) {
        evaluateReadOutcome("solana", "failed");
        return null;
      }
      const codeIn = await iqlabs.reader.readUserInventoryCodeInFromTx(tx, readOpts);
      const keys = collectAccountKeys(tx);
      const signer = preloaded?.signer ?? keys[0];
      const blockTime = preloaded?.blockTime ?? (typeof tx.blockTime === "number" ? tx.blockTime : undefined);
      evaluateReadOutcome("solana", "ok", {
        isVersionedV0: tx.version === 0,
        altLookupsProvided: Boolean(tx.meta?.loadedAddresses) || tx.version !== 0,
      });
      return formatRow(sig, codeIn.data, codeIn.metadata, signer, blockTime, preloaded?.onChainPath);
    } catch (err) {
      if (err instanceof Error && err.message.includes("instruction not found")) {
        evaluateReadOutcome("solana", "missing");
        return null;
      }
      evaluateReadOutcome("solana", "transient");
      throw err;
    }
  });
}

// Decode code_in instructions from raw Helius batch JSON (no web3.js class methods).

const PROGRAM_ID_B58 = "9KLLchQVJpGkw4jPuUmnvqESdR7mtNCYr3qS4iQLabs";
const instructionCoder = new BorshInstructionCoder(contract.IQ_IDL);
const CODE_IN_NAMES = new Set([
  "user_inventory_code_in",
  "user_inventory_code_in_for_free",
  "db_code_in",
  "db_instruction_code_in",
  "wallet_connection_code_in",
]);

export function decodeRawTxRow(
  sig: string,
  raw: any,
  meta: { signer?: string; blockTime?: number; accountKeys: string[] },
): { row: Record<string, unknown> | null; onChainPath?: string; failed?: boolean } {
  if (!raw?.transaction?.message) return { row: null };
  if (isTxFailed(raw)) {
    evaluateReadOutcome("solana", "failed");
    return { row: null, failed: true };
  }
  const { signer, blockTime, accountKeys } = meta;
  const msg = raw.transaction.message;
  const ixs: Array<{ programIdIndex: number; data: string }> =
    msg.instructions ?? msg.compiledInstructions ?? [];

  for (const ix of ixs) {
    if (accountKeys[ix.programIdIndex] !== PROGRAM_ID_B58) continue;
    let decoded: ReturnType<typeof instructionCoder.decode> = null;
    try {
      decoded = instructionCoder.decode(Buffer.from(bs58.decode(ix.data)));
    } catch {
      continue;
    }
    if (!decoded || !CODE_IN_NAMES.has(decoded.name)) continue;

    const d = decoded.data as { on_chain_path?: string; metadata?: string };
    const onChainPath = d.on_chain_path ?? "";
    const metadata = d.metadata ?? "";

    if (onChainPath.length > 0) return { row: null, onChainPath };

    try {
      const parsed = JSON.parse(metadata);
      if (parsed?.data) {
        const rowData = typeof parsed.data === "string" ? parsed.data : JSON.stringify(parsed.data);
        return { row: formatRow(sig, rowData, metadata, signer, blockTime, onChainPath) };
      }
    } catch {}
    return { row: formatRow(sig, null, metadata, signer, blockTime, onChainPath) };
  }
  return { row: null };
}

export async function fetchSignatureIndex(
  tablePda: string,
  maxSignatures = 10000,
): Promise<string[]> {
  if (isHeliusEnabled()) {
    try {
      metrics.heliusCalls++;
      metrics.totalCalls++;
      return await heliusGetAllSignatures(tablePda, maxSignatures, "background");
    } catch (e) {
      console.warn("[reader] Helius index fetch failed, falling back:", e instanceof Error ? e.message : e);
    }
  }

  return withRetry(() => iqlabs.reader.collectSignatures(tablePda, maxSignatures), "background");
}

export async function readRowsBySignatures(
  signatures: string[],
  _tablePda?: string,
): Promise<Array<Record<string, unknown>>> {
  if (signatures.length === 0) return [];
  const map = await readMultipleRows(signatures);
  const rows: Array<Record<string, unknown>> = [];
  for (const sig of signatures) {
    const row = map.get(sig);
    if (row) rows.push(row);
  }
  return rows;
}

/**
 * Batch-decode rows for a list of signatures.
 * 3-state semantics:
 *   - Map has sig -> Row: confirmed row decoded
 *   - Map has sig -> null: confirmed non-row or failed on-chain tx (safe to negative-cache)
 *   - Map omits sig: transient RPC error (MUST NOT be negative-cached!)
 */
export async function readMultipleRows(
  signatures: string[],
): Promise<Map<string, Record<string, unknown> | null>> {
  const results = new Map<string, Record<string, unknown> | null>();
  if (signatures.length === 0) return results;

  const needsFullDecode: string[] = [];
  const preloadMap = new Map<string, { signer?: string; blockTime?: number; onChainPath?: string }>();

  if (isHeliusEnabled()) {
    try {
      metrics.heliusCalls++;
      metrics.totalCalls++;
      const txMap = await heliusBatchGetTransactions(signatures, "background");
      for (const sig of signatures) {
        const raw = txMap.get(sig);
        if (!raw) {
          results.set(sig, null);
          continue;
        }
        if (isTxFailed(raw)) {
          evaluateReadOutcome("solana", "failed");
          results.set(sig, null);
          continue;
        }
        const meta = extractRawTxMeta(raw);
        const { row, onChainPath, failed } = decodeRawTxRow(sig, raw, meta);
        if (failed) {
          results.set(sig, null);
        } else if (row) {
          results.set(sig, row);
        } else {
          preloadMap.set(sig, { signer: meta.signer, blockTime: meta.blockTime, onChainPath });
          needsFullDecode.push(sig);
        }
      }
    } catch {
      needsFullDecode.push(...signatures.filter((s) => !results.has(s)));
    }
  } else {
    needsFullDecode.push(...signatures);
  }

  const CONCURRENCY = isHeliusEnabled() ? 20 : 5;
  for (let i = 0; i < needsFullDecode.length; i += CONCURRENCY) {
    const chunk = needsFullDecode.slice(i, i + CONCURRENCY);
    const settled = await Promise.allSettled(
      chunk.map(async (sig) => ({ sig, row: await readSingleRow(sig, preloadMap.get(sig)) })),
    );
    for (let j = 0; j < settled.length; j++) {
      const r = settled[j];
      if (r.status === "fulfilled") {
        results.set(r.value.sig, r.value.row);
      } else {
        // Transient RPC error: omit from map so callers do NOT pin "null" for 24h.
        evaluateReadOutcome("solana", "transient");
      }
    }
  }

  return results;
}

export interface CodeInRecord { kind?: string; body?: string; who?: string; [k: string]: unknown; }
export function parseRecord(buf: Buffer): CodeInRecord | null {
  if (!/^\s*\{/.test(buf.subarray(0, 64).toString("utf8"))) return null;
  try {
    const o = JSON.parse(buf.toString("utf8"));
    if (o && typeof o === "object" && ("kind" in o || "body" in o || "who" in o)) return o as CodeInRecord;
  } catch { /* not a record */ }
  return null;
}
