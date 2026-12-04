// Backfill historical IQ Labs transactions using Helius gTFA.
// Supports txv1 (maxSupportedTransactionVersion: 1), filters meta.err !== null,
// verifies session chunk writer + contiguous 0..N-1 indices, and never writes
// `{ data: null }` to permanent disk cache.

import { isHeliusEnabled, HELIUS_RPC, heliusGetTransactionsForAddress, enqueueRpc } from "./chain/solana";
import { collectAccountKeys } from "./chain/solana/reader";
import { getDiskCache, setDiskCache } from "./cache";
import { existsSync, readFileSync, writeFileSync, unlinkSync } from "node:fs";
import { join } from "node:path";

const PROGRAM_ID = "9KLLchQVJpGkw4jPuUmnvqESdR7mtNCYr3qS4iQLabs";
const BACKFILL_FROM_SLOT = process.env.BACKFILL_FROM_SLOT;
const CHECKPOINT_PATH = join(process.env.CACHE_DIR || "./cache", "backfill-checkpoint.json");

const CODE_IN_FNS = new Set([
  "user_inventory_code_in",
  "db_code_in",
  "db_instruction_code_in",
  "wallet_connection_code_in",
  "user_inventory_code_in_for_free",
]);

let coder: any = null;
let decode58: (s: string) => Uint8Array;

async function initDecoder() {
  if (coder) return;
  const { BorshInstructionCoder } = await import("@coral-xyz/anchor");
  const { contract } = await import("@iqlabs-official/solana-sdk");
  const { default: bs58 } = await import("bs58");
  coder = new BorshInstructionCoder(contract.IQ_IDL as any);
  decode58 = bs58.decode;
}

function decodeIqInstruction(ixData: string): { name: string; data: Record<string, any> } | null {
  try {
    return coder.decode(Buffer.from(decode58(ixData)));
  } catch {
    return null;
  }
}

/** Verify and reassemble contiguous 0..N-1 session chunks authored by `expectedWriter`. */
export function assembleVerifiedSessionChunks(
  sessionTxs: any[],
  expectedWriter: string,
  expectedTotalChunks?: number,
  decodeFn: (ixData: string) => { name: string; data: Record<string, any> } | null = decodeIqInstruction,
): string | null {
  const chunkMap = new Map<number, string>();
  for (const stx of sessionTxs) {
    if (stx?.meta?.err !== null && stx?.meta?.err !== undefined) continue;
    const sKeys = collectAccountKeys(stx);
    if (!sKeys[0] || sKeys[0] !== expectedWriter) continue;
    const sIxs = stx?.transaction?.message?.instructions ?? stx?.transaction?.message?.compiledInstructions ?? [];
    for (const ix of sIxs) {
      if (sKeys[ix.programIdIndex] !== PROGRAM_ID) continue;
      const decoded = decodeFn(ix.data);
      if (decoded?.name === "post_chunk") {
        const idx = Number(decoded.data.index);
        if (Number.isInteger(idx) && idx >= 0 && typeof decoded.data.chunk === "string") {
          if (!chunkMap.has(idx)) chunkMap.set(idx, decoded.data.chunk);
        }
      }
    }
  }
  const targetCount = expectedTotalChunks ?? chunkMap.size;
  if (targetCount <= 0 || chunkMap.size < targetCount) return null;
  const parts: string[] = [];
  for (let i = 0; i < targetCount; i++) {
    const chunk = chunkMap.get(i);
    if (chunk === undefined) return null; // gap detected -> fail closed
    parts.push(chunk);
  }
  return parts.join("");
}

export async function startBackfill() {
  if (!BACKFILL_FROM_SLOT || !isHeliusEnabled() || !HELIUS_RPC) return;

  const fromSlot = parseInt(BACKFILL_FROM_SLOT, 10);
  if (isNaN(fromSlot)) {
    console.warn("[backfill] Invalid BACKFILL_FROM_SLOT:", BACKFILL_FROM_SLOT);
    return;
  }

  let startSlot = fromSlot;
  if (existsSync(CHECKPOINT_PATH)) {
    try {
      const cp = JSON.parse(readFileSync(CHECKPOINT_PATH, "utf-8"));
      if (cp.lastSlot > fromSlot) {
        const cacheDb = join(process.env.CACHE_DIR || "./cache", "cache.db");
        if (existsSync(cacheDb)) {
          startSlot = cp.lastSlot + 1;
          console.log(`[backfill] Resuming from checkpoint slot ${startSlot} (${cp.totalCached} previously cached)`);
        } else {
          console.log(`[backfill] Checkpoint found but cache DB missing - rescanning from ${fromSlot}`);
          unlinkSync(CHECKPOINT_PATH);
        }
      }
    } catch {}
  }

  console.log(`[backfill] Scanning from slot ${startSlot}`);
  backfill(startSlot).catch((e) => {
    console.error("[backfill] Failed:", e instanceof Error ? e.message : e);
  });
}

async function backfill(fromSlot: number) {
  await initDecoder();

  let paginationToken: string | undefined = fromSlot > 398615411 ? `${fromSlot}:0` : undefined;
  let scanned = 0;
  let cached = 0;
  let skipped = 0;
  let sessions = 0;
  let firstSig = "";
  const startTime = Date.now();

  while (true) {
    const json = await enqueueRpc("background", async () => {
      const res = await fetch(HELIUS_RPC!, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          jsonrpc: "2.0",
          id: 1,
          method: "getTransactionsForAddress",
          params: [
            PROGRAM_ID,
            {
              limit: 100,
              transactionDetails: "full",
              maxSupportedTransactionVersion: 1,
              sortOrder: "asc",
              ...(paginationToken ? { paginationToken } : {}),
            },
          ],
        }),
      });
      if (!res.ok) throw new Error(`gTFA HTTP ${res.status}`);
      return (await res.json()) as { result?: { data?: any[]; paginationToken?: string } };
    }).catch((e) => {
      console.error(`[backfill] gTFA failed: ${e instanceof Error ? e.message : e}`);
      return null;
    });
    if (!json) break;

    const data = json.result?.data ?? [];
    if (data.length === 0) break;
    scanned += data.length;

    for (const tx of data) {
      if ((tx.slot as number) < fromSlot) continue;
      if (tx.meta?.err !== null && tx.meta?.err !== undefined) continue;

      const sig = tx.transaction?.signatures?.[0] as string;
      if (!sig) continue;

      const cacheKey = `data:${sig}`;
      const existing = await getDiskCache("meta", cacheKey);
      if (existing) {
        if (!firstSig) firstSig = sig;
        skipped++;
        continue;
      }

      const keys = collectAccountKeys(tx);
      const writer = keys[0];
      const ixs = tx.transaction?.message?.instructions ?? tx.transaction?.message?.compiledInstructions ?? [];
      let foundCodeIn = false;
      let onChainPath = "";
      let metadata = "";
      let expectedChunks: number | undefined;
      let inlineData: string | null = null;

      for (const ix of ixs) {
        if (keys[ix.programIdIndex] !== PROGRAM_ID) continue;
        const decoded = decodeIqInstruction(ix.data);
        if (!decoded) continue;

        if (CODE_IN_FNS.has(decoded.name)) {
          foundCodeIn = true;
          onChainPath = decoded.data.on_chain_path ?? "";
          metadata = decoded.data.metadata ?? "";
          const rawTotal = decoded.data.session?.total_chunks;
          if (typeof rawTotal === "number" && rawTotal > 0) expectedChunks = rawTotal;

          if (!onChainPath) {
            try {
              const parsed = JSON.parse(metadata);
              inlineData = parsed.data ?? null;
            } catch {}
          }
          break;
        }
      }

      if (!foundCodeIn) continue;

      // Session files: fetch chunks and verify writer + contiguous 0..N-1 indices
      if (onChainPath && onChainPath.length < 80 && writer) {
        try {
          const sessionTxs = await heliusGetTransactionsForAddress(onChainPath, 10000, "background");
          const assembled = assembleVerifiedSessionChunks(sessionTxs, writer, expectedChunks);
          if (assembled !== null) {
            inlineData = assembled;
            sessions++;
          }
        } catch {
          // Do not cache null on session read failure; allow on-demand readAsset to fetch.
        }
      }

      // Never poison permanent disk cache with `{ data: null }` (for linked-list or failed sessions).
      if (inlineData === null) continue;

      await setDiskCache(
        "meta",
        cacheKey,
        Buffer.from(
          JSON.stringify({
            data: inlineData,
            metadata,
            signature: sig,
            signer: writer,
            blockTime: tx.blockTime ?? null,
            slot: tx.slot,
          }),
        ),
      );
      cached++;
      if (!firstSig) firstSig = sig;
    }

    paginationToken = json.result?.paginationToken;
    const lastSlot = data[data.length - 1]?.slot ?? 0;
    const elapsed = ((Date.now() - startTime) / 1000).toFixed(1);
    console.log(`[backfill] ${scanned} scanned, ${cached} cached (${sessions} sessions), ${skipped} hit, slot ${lastSlot}, ${elapsed}s`);

    try {
      writeFileSync(CHECKPOINT_PATH, JSON.stringify({ lastSlot, totalCached: cached + skipped, firstSig, timestamp: Date.now() }));
    } catch {}

    if (!paginationToken || data.length < 100) break;
    await new Promise((r) => setTimeout(r, 50));
  }

  const elapsed = ((Date.now() - startTime) / 1000).toFixed(1);
  console.log(`[backfill] Complete: ${scanned} scanned, ${cached} new (${sessions} sessions decoded), ${skipped} already cached, ${elapsed}s`);
}
