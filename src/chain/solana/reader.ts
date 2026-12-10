import { PublicKey, type VersionedTransactionResponse } from "@solana/web3.js";
import iqlabs from "@iqlabs-official/solana-sdk";
import { createHash } from "node:crypto";
import bs58 from "bs58";
import {
  isHeliusEnabled,
  heliusGetAllSignatures,
  heliusGetSignatures,
  heliusBatchGetTransactions,
} from "./helius";
import { getQueueConfig, type Priority } from "../rpc-queue";
import { getSolanaRpcPool, withSolanaRpc } from "./rpc-pool";
import { recordSignerSig } from "./signer-index";
import {
  CODE_IN_INSTRUCTION_NAMES,
  IQLABS_PROGRAM_ID,
  collectAccountKeys,
  getStagedChunkDir,
  instructionCoder,
  tryReadVerifiedStagedMedia,
  type StagedMediaResult,
} from "./staged-ingest";
import { decodeCompactDataUrlPayload } from "../../media-encoding";
import { getSigSlot, recordRefIndexItem } from "../../cache/ref-index";
import { tryBlockzillaGetBlockAsset } from "./blockzilla-getblock";
import { isSolanaId } from "../../utils";
import { evaluateReadOutcome } from "../../verified/chain";

export { collectAccountKeys };

iqlabs.setRpcUrl(getSolanaRpcPool().getPrimaryUrl());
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
  heliusCalls: 0,
};

export function getRpcMetrics() {
  const pool = getSolanaRpcPool().getMetrics();
  return {
    totalCalls: pool.totalCalls,
    rateLimited: pool.rateLimited,
    errors: pool.errors,
    fallbacks: pool.rotations,
    hedgedWins: pool.hedgedWins,
    endpointCount: pool.endpointCount,
    heliusCalls: metrics.heliusCalls,
    heliusEnabled: isHeliusEnabled(),
    queue: pool.queue,
  };
}

// Execute through the unified SolanaRpcPool (backoff sleeps happen OUTSIDE
// enqueueRpc slots, and endpoints rotate without mutating shared globals).
function withRetry<T>(
  fn: (conn: import("@solana/web3.js").Connection, url: string) => Promise<T>,
  priority: Priority = "interactive",
  maxRetries = 2,
): Promise<T> {
  return withSolanaRpc(fn, priority, maxRetries);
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
    const compact = decodeCompactDataUrlPayload(data);
    if (compact) return compact;
    const comma = data.indexOf(",");
    return Buffer.from(comma >= 0 ? data.slice(comma + 1) : "", "base64");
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

function isTxFailed(tx: any): boolean {
  return tx?.meta?.err !== null && tx?.meta?.err !== undefined;
}

export async function readAsset(txSig: string) {
  const slotHint = await getSigSlot(txSig).catch(() => null);
  if (slotHint !== null) {
    const bz = await tryBlockzillaGetBlockAsset(slotHint, txSig);
    if (bz) {
      let parsedKind: string | null = null;
      try {
        const obj = JSON.parse(bz.data);
        if (obj && typeof obj === "object" && typeof obj.kind === "string") parsedKind = obj.kind;
      } catch {}
      void recordRefIndexItem({
        sig: txSig,
        network: "solana",
        writer: bz.signer ?? null,
        instruction: "code_in",
        kind: parsedKind,
        slot: bz.slot,
        blockTime: bz.blockTime,
        metadataJson: bz.metadata || null,
      }).catch(() => {});
      return bz;
    }
  }

  const tx = await withRetry((conn) =>
    conn.getTransaction(txSig, { maxSupportedTransactionVersion: 1 }),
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

  let parsedKind: string | null = null;
  if (typeof result.data === "string") {
    try {
      const obj = JSON.parse(result.data);
      if (obj && typeof obj === "object" && typeof obj.kind === "string") parsedKind = obj.kind;
    } catch {}
  }
  void recordRefIndexItem({
    sig: txSig,
    network: "solana",
    writer: signer ?? null,
    instruction: "code_in",
    kind: parsedKind,
    slot: tx.slot,
    blockTime: tx.blockTime ?? null,
    metadataJson: result.metadata || null,
  }).catch(() => {});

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
      return await heliusGetSignatures(tablePda, limit, before, "interactive");
    } catch (e) {
      console.warn("[reader] Helius sig fetch failed, falling back:", e instanceof Error ? e.message : e);
    }
  }

  return withRetry(async (conn) => {
    const sigs = await conn.getSignaturesForAddress(new PublicKey(tablePda), {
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
  return withRetry(async (conn) => {
    const tx = await conn.getTransaction(txSig, {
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

export async function readStagedMedia(
  srcSig: string,
  priority: Priority = "interactive",
): Promise<StagedMediaResult | null> {
  if (!getStagedChunkDir()) return null;
  return tryReadVerifiedStagedMedia(
    srcSig,
    {
      getTransaction: (sig, p) =>
        withRetry(
          (conn) => conn.getTransaction(sig, { maxSupportedTransactionVersion: 1, commitment: "confirmed" }),
          p ?? priority,
        ),
      getSignaturesForAddress: (address, options, p) =>
        withRetry(
          (conn) =>
            conn.getSignaturesForAddress(
              new PublicKey(address),
              {
                limit: options?.limit ?? 1000,
                ...(options?.before ? { before: options.before } : {}),
              },
              "confirmed",
            ),
          p ?? priority,
        ),
      getSignatureStatuses: async (sigs, p) => {
        const res = await withRetry(
          (conn) => conn.getSignatureStatuses(sigs, { searchTransactionHistory: true }),
          p ?? priority,
        );
        return res.value;
      },
    },
    priority,
  );
}

export async function readSingleRow(
  sig: string,
  preloaded?: {
    signer?: string;
    blockTime?: number;
    onChainPath?: string;
    tx?: VersionedTransactionResponse;
  },
  priority: Priority = "interactive",
): Promise<Record<string, unknown> | null> {
  return withRetry(async (conn) => {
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

      const tx = await conn.getTransaction(sig, { maxSupportedTransactionVersion: 1 });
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
  }, priority);
}

// Decode code_in instructions from raw Helius batch JSON (no web3.js class methods).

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
    if (accountKeys[ix.programIdIndex] !== IQLABS_PROGRAM_ID) continue;
    let decoded: ReturnType<typeof instructionCoder.decode> = null;
    try {
      decoded = instructionCoder.decode(Buffer.from(bs58.decode(ix.data)));
    } catch {
      continue;
    }
    if (!decoded || !CODE_IN_INSTRUCTION_NAMES.has(decoded.name)) continue;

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

export interface CodeInRecord { kind?: string; body?: string; who?: string; src?: string; poster?: string; [k: string]: unknown; }
export function parseRecord(buf: Buffer): CodeInRecord | null {
  if (!/^\s*\{/.test(buf.subarray(0, 64).toString("utf8"))) return null;
  try {
    const o = JSON.parse(buf.toString("utf8"));
    if (o && typeof o === "object" && ("kind" in o || "body" in o || "who" in o || ("src" in o && "poster" in o))) {
      return o as CodeInRecord;
    }
  } catch { /* not a record */ }
  return null;
}
