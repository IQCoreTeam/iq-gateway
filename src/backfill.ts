// Backfill historical IQ Labs transactions using Helius gTFA.
// Single pass: scan program txs, decode everything, cache full content.
// After backfill, all historical data is served from disk — zero RPC needed.

import { isHeliusEnabled, HELIUS_RPC, heliusGetTransactionsForAddress, heliusGetTransactionsForAddressPage } from "./chain/solana";
import { getDiskCache, setDiskCache } from "./cache";
import { existsSync, readFileSync, writeFileSync, unlinkSync } from "node:fs";
import { join } from "node:path";

const PROGRAM_ID = "9KLLchQVJpGkw4jPuUmnvqESdR7mtNCYr3qS4iQLabs";
const CODE_IN_INSTRUCTIONS = new Set([
  "user_inventory_code_in",
  "db_code_in",
  "db_instruction_code_in",
  "wallet_connection_code_in",
  "user_inventory_code_in_for_free",
]);
const BACKFILL_FROM_SLOT = process.env.BACKFILL_FROM_SLOT;
const CHECKPOINT_PATH = join(process.env.CACHE_DIR || "./cache", "backfill-checkpoint.json");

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

function normalizeKey(key: unknown): string {
  if (typeof key === "string") return key;
  if (key && typeof key === "object" && "pubkey" in key && typeof (key as { pubkey: unknown }).pubkey === "string") {
    return (key as { pubkey: string }).pubkey;
  }
  if (key && typeof key === "object" && "toBase58" in key && typeof (key as { toBase58: () => string }).toBase58 === "function") {
    return (key as { toBase58: () => string }).toBase58();
  }
  return "";
}

function extractTxKeys(tx: any): { staticKeys: string[]; allKeys: string[] } {
  const msg = tx?.transaction?.message;
  const rawStatic = msg?.accountKeys ?? msg?.staticAccountKeys ?? [];
  const staticKeys: string[] = Array.isArray(rawStatic) ? rawStatic.map(normalizeKey) : [];
  const loaded = tx?.meta?.loadedAddresses;
  const writable: string[] = Array.isArray(loaded?.writable) ? loaded.writable.map(normalizeKey) : [];
  const readonly: string[] = Array.isArray(loaded?.readonly) ? loaded.readonly.map(normalizeKey) : [];
  return {
    staticKeys,
    allKeys: writable.length > 0 || readonly.length > 0 ? [...staticKeys, ...writable, ...readonly] : staticKeys,
  };
}

function extractTxInstructions(tx: any): Array<{ programIdIndex: number; data: string }> {
  const msg = tx?.transaction?.message;
  return msg?.instructions ?? msg?.compiledInstructions ?? [];
}

/** Match SDK 0.3.7 signer verification: writer must appear in the first numRequiredSignatures static keys. */
export function isTxSignedBy(tx: any, writer: string): boolean {
  const msg = tx?.transaction?.message;
  const nSig = msg?.header?.numRequiredSignatures ?? 0;
  if (nSig <= 0) return false;
  const { staticKeys } = extractTxKeys(tx);
  for (let i = 0; i < nSig && i < staticKeys.length; i++) {
    if (staticKeys[i] === writer) return true;
  }
  return false;
}

/** Decode an outer inscription tx, skipping failed transactions. */
export function decodeBackfillOuterTx(
  tx: any,
  decodeIx: (ixData: string) => { name: string; data: Record<string, any> } | null = decodeIqInstruction,
): { onChainPath: string; metadata: string; inlineData: string | null; writer?: string; expectedTotalChunks?: number } | null {
  if (tx?.meta?.err) return null;
  const { staticKeys, allKeys } = extractTxKeys(tx);
  const ixs = extractTxInstructions(tx);
  const writer = staticKeys[0] || undefined;

  let foundCodeIn = false;
  let onChainPath = "";
  let metadata = "";
  let inlineData: string | null = null;
  let expectedTotalChunks: number | undefined;

  for (const ix of ixs) {
    if (allKeys[ix.programIdIndex] !== PROGRAM_ID) continue;
    const decoded = decodeIx(ix.data);
    if (!decoded || !CODE_IN_INSTRUCTIONS.has(decoded.name)) continue;

    foundCodeIn = true;
    onChainPath = decoded.data.on_chain_path ?? "";
    metadata = decoded.data.metadata ?? "";

    try {
      const parsed = JSON.parse(metadata);
      if (!onChainPath && parsed && typeof parsed === "object" && parsed.data !== undefined && parsed.data !== null) {
        inlineData = typeof parsed.data === "string" ? parsed.data : JSON.stringify(parsed.data);
      }
      const rawTotal = parsed?.total_chunks;
      if (typeof rawTotal === "number" && Number.isInteger(rawTotal) && rawTotal > 0) {
        expectedTotalChunks = rawTotal;
      } else if (typeof rawTotal === "string") {
        const parsedTotal = Number.parseInt(rawTotal, 10);
        if (Number.isInteger(parsedTotal) && parsedTotal > 0) expectedTotalChunks = parsedTotal;
      }
    } catch {}
  }

  if (!foundCodeIn) return null;
  return { onChainPath, metadata, inlineData, writer, expectedTotalChunks };
}

/** Reassemble session chunks from gTFA results, rejecting failed txs and non-writer chunks. */
export function reassembleSessionChunks(
  sessionTxs: any[],
  writer?: string,
  expectedTotalChunks?: number,
  decodeIx: (ixData: string) => { name: string; data: Record<string, any> } | null = decodeIqInstruction,
): string | null {
  const chunkMap = new Map<number, string>();

  for (const stx of sessionTxs) {
    if (stx?.meta?.err) continue;
    if (writer && !isTxSignedBy(stx, writer)) continue;

    const { allKeys } = extractTxKeys(stx);
    const sIxs = extractTxInstructions(stx);
    for (const ix of sIxs) {
      if (allKeys[ix.programIdIndex] !== PROGRAM_ID) continue;
      const decoded = decodeIx(ix.data);
      if (decoded?.name === "post_chunk") {
        chunkMap.set(decoded.data.index, decoded.data.chunk);
      }
    }
  }

  if (chunkMap.size === 0) return null;
  const ordered = Array.from(chunkMap.entries()).sort(([a], [b]) => a - b);
  if (
    (expectedTotalChunks !== undefined && ordered.length !== expectedTotalChunks) ||
    ordered[0][0] !== 0 ||
    ordered[ordered.length - 1][0] !== ordered.length - 1
  ) {
    return null;
  }
  return ordered.map(([, chunk]) => chunk).join("");
}

export async function startBackfill() {
  if (!BACKFILL_FROM_SLOT || !isHeliusEnabled() || !HELIUS_RPC) return;

  const fromSlot = parseInt(BACKFILL_FROM_SLOT, 10);
  if (isNaN(fromSlot)) {
    console.warn("[backfill] Invalid BACKFILL_FROM_SLOT:", BACKFILL_FROM_SLOT);
    return;
  }

  // Resume from checkpoint if cache is intact
  let startSlot = fromSlot;
  if (existsSync(CHECKPOINT_PATH)) {
    try {
      const cp = JSON.parse(readFileSync(CHECKPOINT_PATH, "utf-8"));
      if (cp.lastSlot > fromSlot) {
        // Verify cache DB exists
        const cacheDb = join(process.env.CACHE_DIR || "./cache", "cache.db");
        if (existsSync(cacheDb)) {
          startSlot = cp.lastSlot + 1;
          console.log(`[backfill] Resuming from checkpoint slot ${startSlot} (${cp.totalCached} previously cached)`);
        } else {
          console.log(`[backfill] Checkpoint found but cache DB missing — rescanning from ${fromSlot}`);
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

  // Seed pagination token from slot so gTFA starts there (format: "slot:position")
  let paginationToken: string | undefined = fromSlot > 398615411 ? `${fromSlot}:0` : undefined;
  let scanned = 0;
  let cached = 0;
  let skipped = 0;
  let sessions = 0;
  let firstSig = "";
  const startTime = Date.now();

  while (true) {
    const page = await heliusGetTransactionsForAddressPage(PROGRAM_ID, {
      limit: 100,
      sortOrder: "asc",
      paginationToken,
      priority: "background",
    }).catch((e) => {
      console.error(`[backfill] gTFA failed: ${e instanceof Error ? e.message : e}`);
      return null;
    });
    if (!page) break;

    const data = page.data as any[];
    if (data.length === 0) break;
    scanned += data.length;

    for (const tx of data) {
      if ((tx.slot as number) < fromSlot) continue;

      const sig = tx.transaction?.signatures?.[0] as string;
      if (!sig) continue;

      const cacheKey = `data:${sig}`;
      const existing = await getDiskCache("meta", cacheKey);
      if (existing) {
        if (!firstSig) firstSig = sig;
        skipped++;
        continue;
      }

      const outer = decodeBackfillOuterTx(tx, decodeIqInstruction);
      if (!outer) continue;

      let { inlineData } = outer;
      const { onChainPath, metadata, writer, expectedTotalChunks } = outer;

      // For session files: read all chunks via gTFA on the session PDA
      if (onChainPath && onChainPath.length < 80) {
        try {
          const sessionTxs = await heliusGetTransactionsForAddress(onChainPath, 10000, "background");
          const reassembled = reassembleSessionChunks(
            sessionTxs,
            writer,
            expectedTotalChunks,
            decodeIqInstruction,
          );
          if (reassembled !== null) {
            inlineData = reassembled;
            sessions++;
          }
        } catch { /* session read failed, defer to on-demand fetch */ }
      }

      // Skip caching unresolved off-tx payloads (failed session or linked-list)
      // so on-demand /data/:sig fetches them from chain instead of serving null.
      if (onChainPath && inlineData === null) continue;

      await setDiskCache("meta", cacheKey, Buffer.from(JSON.stringify({
        data: inlineData,
        metadata,
        signature: sig,
      })));
      cached++;
      if (!firstSig) firstSig = sig;
    }

    paginationToken = page.paginationToken;
    const lastSlot = data[data.length - 1]?.slot ?? 0;
    const elapsed = ((Date.now() - startTime) / 1000).toFixed(1);
    console.log(`[backfill] ${scanned} scanned, ${cached} cached (${sessions} sessions), ${skipped} hit, slot ${lastSlot}, ${elapsed}s`);

    // Save checkpoint after each batch
    try {
      writeFileSync(CHECKPOINT_PATH, JSON.stringify({ lastSlot, totalCached: cached + skipped, firstSig, timestamp: Date.now() }));
    } catch {}

    if (!paginationToken || data.length < 100) break;
    await new Promise((r) => setTimeout(r, 50));
  }

  const elapsed = ((Date.now() - startTime) / 1000).toFixed(1);
  console.log(`[backfill] Complete: ${scanned} scanned, ${cached} new (${sessions} sessions decoded), ${skipped} already cached, ${elapsed}s`);
}
