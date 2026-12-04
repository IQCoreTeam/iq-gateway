import { MemoryCache } from "../../cache";
import { fetchTableMeta as defaultFetchTableMeta } from "./reader";

const META_TTL = 5 * 60 * 1000;

export interface TableMeta {
  dbRootId: string;
  tableName: string;
  /** keccak256(tableName) - table's mapping key on chain. */
  seedHex: string;
  /** tx-chain tail; "0x0...0" / "Genesis" when empty. */
  txChainTail: string;
  /** Optional token/NFT gate. ERC-20 amount stored in wei as a BigInt decimal string. */
  gate: { mint: string; amount: string; gateType: number } | null;
  lastTimestamp: number;
}

function keyFor(dbRootId: string, tableName: string): string {
  return `${dbRootId}::${tableName}`;
}

export function normalizeGate(
  raw: { tokenAddress?: string; mint?: string; amount?: bigint | string | number; gateType?: number | bigint } | null,
): TableMeta["gate"] {
  if (!raw) return null;
  // CodeIn.sol ABI exposes `tokenAddress`; support `mint` fallback for legacy/mock callers.
  const tokenAddr = (raw.tokenAddress ?? raw.mint ?? "").toString().trim();
  if (!tokenAddr || /^0x0+$/i.test(tokenAddr)) return null;
  let amountStr = "0";
  try {
    amountStr = BigInt(raw.amount ?? 0n).toString();
  } catch {
    amountStr = "0";
  }
  return {
    mint: tokenAddr,
    amount: amountStr,
    gateType: Number(raw.gateType ?? 0),
  };
}

function parseTimestamp(raw: unknown): number {
  if (typeof raw === "bigint") {
    const n = Number(raw);
    if (Number.isFinite(n) && n > 0) return n;
  } else if (typeof raw === "number" && Number.isFinite(raw) && raw > 0) {
    return raw;
  } else if (typeof raw === "string" && /^\d+$/.test(raw)) {
    const n = Number(raw);
    if (Number.isFinite(n) && n > 0) return n;
  }
  return Date.now();
}

type FetchTableMetaFn = (dbRootId: string, tableName: string) => Promise<any>;

/** Build a table-meta cache bound to one network's reader. */
export function createMetaCache(fetchTableMeta: FetchTableMetaFn) {
  const metaCache = new MemoryCache<string>(500);
  return async function getTableMetaCached(dbRootId: string, tableName: string): Promise<TableMeta | null> {
    const k = keyFor(dbRootId, tableName);
    const cached = metaCache.get(k);
    if (cached !== null) {
      const parsed = JSON.parse(cached);
      return parsed === null ? null : parsed;
    }
    try {
      const table = await fetchTableMeta(dbRootId, tableName);
      const meta: TableMeta = {
        dbRootId,
        tableName,
        seedHex: table.tableSeed ?? table.seedHex ?? "",
        txChainTail: table.txChainTail,
        gate: normalizeGate(table.gate ?? null),
        lastTimestamp: parseTimestamp(table.lastTimestamp),
      };
      metaCache.set(k, JSON.stringify(meta), META_TTL);
      return meta;
    } catch (e) {
      const msg = e instanceof Error ? e.message : String(e);
      if (msg.includes("not found") || msg.includes("Table not found")) {
        metaCache.set(k, JSON.stringify(null), META_TTL);
        return null;
      }
      throw e;
    }
  };
}

// Back-compat module-level cache, bound to the default reader instance.
export const getTableMetaCached = createMetaCache(defaultFetchTableMeta);
