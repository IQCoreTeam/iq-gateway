// Helius RPC helpers — uses gTFA (getTransactionsForAddress) for fast bulk reads.
// Requires a paid Helius plan. Gracefully disabled when no API key is set.
//
// Every HTTP call is admitted through the in-process queue (rpc-queue.ts) so
// concurrency/min-time/depth are enforced at the only chokepoint that matters
// (the outbound HTTP). Multi-page operations enqueue per page — that way a
// 10k-sig scan doesn't sit on one slot for 30s while live requests starve.

import type { VersionedTransactionResponse } from "@solana/web3.js";
import { enqueueRpc, type Priority } from "../rpc-queue";

const cluster = process.env.SOLANA_CLUSTER || "devnet";

const HELIUS_RPC_BASE =
  cluster === "mainnet-beta"
    ? "https://mainnet.helius-rpc.com"
    : cluster === "devnet"
      ? "https://devnet.helius-rpc.com"
      : null;

// supports single HELIUS_API_KEY or comma-separated HELIUS_API_KEYS with 429 fallback
const HELIUS_KEYS: string[] = (
  process.env.HELIUS_API_KEYS?.split(",").map(k => k.trim()).filter(Boolean) ??
  (process.env.HELIUS_API_KEY ? [process.env.HELIUS_API_KEY] : [])
);

export const HELIUS_RPC = HELIUS_KEYS.length > 0 && HELIUS_RPC_BASE
  ? `${HELIUS_RPC_BASE}/?api-key=${HELIUS_KEYS[0]}`
  : null;

export function isHeliusEnabled(): boolean {
  return HELIUS_KEYS.length > 0 && HELIUS_RPC_BASE !== null;
}

if (HELIUS_KEYS.length > 1) {
  console.log(`[helius] ${HELIUS_KEYS.length} keys loaded (fallback on 429)`);
}

// ─── JSON-RPC helper with key fallback on 429 ─────────────────────────────

async function rpc(body: object, priority: Priority): Promise<any> {
  if (!HELIUS_RPC_BASE || HELIUS_KEYS.length === 0) throw new Error("Helius not configured");

  return enqueueRpc(priority, async () => {
    for (let i = 0; i < HELIUS_KEYS.length; i++) {
      const url = `${HELIUS_RPC_BASE}/?api-key=${HELIUS_KEYS[i]}`;
      const res = await fetch(url, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
      });
      if (res.status === 429 && i < HELIUS_KEYS.length - 1) continue;
      if (!res.ok) throw new Error(`Helius RPC error: HTTP ${res.status}`);
      return res.json();
    }
  });
}

// ─── gTFA: getTransactionsForAddress ───────────────────────────────────────
// Returns up to 100 full transactions per call with cursor-based pagination.
// Combines getSignaturesForAddress + getTransaction into one fast call.
// Paid plans only.

export async function heliusGetTransactionsForAddressPage(
  address: string,
  opts: {
    limit?: number;
    paginationToken?: string;
    sortOrder?: "asc" | "desc";
    priority?: Priority;
  } = {},
): Promise<{ data: VersionedTransactionResponse[]; paginationToken?: string }> {
  const json = await rpc({
    jsonrpc: "2.0",
    id: 1,
    method: "getTransactionsForAddress",
    params: [address, {
      limit: opts.limit ?? 100,
      transactionDetails: "full",
      maxSupportedTransactionVersion: 1,
      ...(opts.sortOrder ? { sortOrder: opts.sortOrder } : {}),
      ...(opts.paginationToken ? { paginationToken: opts.paginationToken } : {}),
    }],
  }, opts.priority ?? "background");

  const result = json.result;
  if (!result) return { data: [] };
  return {
    data: (result.data ?? []) as VersionedTransactionResponse[],
    paginationToken: result.paginationToken,
  };
}

export async function heliusGetTransactionsForAddress(
  address: string,
  maxTxs = 10000,
  priority: Priority = "background",
): Promise<VersionedTransactionResponse[]> {
  const all: VersionedTransactionResponse[] = [];
  let paginationToken: string | undefined;

  while (all.length < maxTxs) {
    const page = await heliusGetTransactionsForAddressPage(address, {
      limit: 100,
      paginationToken,
      priority,
    });

    if (page.data.length === 0) break;

    all.push(...page.data);
    paginationToken = page.paginationToken;
    if (!paginationToken || page.data.length < 100) break;
  }

  return all;
}

// ─── Batch transaction fetching (for table row reads) ──────────────────────

export async function heliusBatchGetTransactions(
  signatures: string[],
  priority: Priority = "background",
): Promise<Map<string, VersionedTransactionResponse | null>> {
  const results = new Map<string, VersionedTransactionResponse | null>();
  if (signatures.length === 0) return results;

  const batch = signatures.map((sig, i) => ({
    jsonrpc: "2.0" as const,
    id: i,
    method: "getTransaction",
    params: [sig, { maxSupportedTransactionVersion: 1, encoding: "json" }],
  }));

  const responses = await rpc(batch, priority) as Array<{ id: number; result?: VersionedTransactionResponse | null; error?: unknown }>;

  for (const resp of responses) {
    const sig = signatures[resp.id];
    results.set(sig, resp.result ?? null);
  }

  return results;
}

// ─── Signature fetching (fallback for non-gTFA uses) ───────────────────────

export async function heliusGetSignatures(
  address: string,
  limit = 50,
  before?: string,
  priority: Priority = "interactive",
): Promise<string[]> {
  const json = await rpc({
    jsonrpc: "2.0",
    id: 1,
    method: "getSignaturesForAddress",
    params: [address, { limit, ...(before && { before }) }],
  }, priority);
  const sigs = (json.result || []).map((s: { signature: string }) => s.signature);
  return sigs;
}

export async function heliusGetAllSignatures(
  address: string,
  maxSigs = 10000,
  priority: Priority = "background",
): Promise<string[]> {
  const allSigs: string[] = [];
  let before: string | undefined;

  while (allSigs.length < maxSigs) {
    const limit = Math.min(1000, maxSigs - allSigs.length);
    const page = await heliusGetSignatures(address, limit, before, priority);
    if (page.length === 0) break;

    allSigs.push(...page);
    before = page[page.length - 1];
    if (page.length < limit) break;
  }

  return allSigs;
}
