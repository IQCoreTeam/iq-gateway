import { Connection, PublicKey } from "@solana/web3.js";
import { reader as sdkReader } from "@iqlabs-official/solana-sdk";
import { MemoryCache } from "../../cache";

const NULL_MINT = "11111111111111111111111111111111";
const META_TTL = 5 * 60 * 1000; // 5min - table metadata rarely changes
const MAX_SAFE_BIGINT = BigInt(Number.MAX_SAFE_INTEGER);

const metaRpc = new Connection(
  process.env.SOLANA_RPC_ENDPOINT || "https://api.mainnet-beta.solana.com",
);
const metaCache = new MemoryCache<string>(500);

export interface SolanaTableMeta {
  name: string;
  columns: string[];
  idCol: string;
  lastTimestamp: number;
  gate: { mint: string; amount: number | string; gateType: number } | null;
}

/** Read and decode on-chain table metadata. Uses BigInt for u64 gate amounts
 *  so thresholds above Number.MAX_SAFE_INTEGER (2^53 - 1) never throw. */
export async function readTableMeta(
  conn: Connection,
  tablePda: string,
): Promise<SolanaTableMeta | null> {
  const info = await conn.getAccountInfo(new PublicKey(tablePda));
  if (!info) return null;
  let decoded;
  try {
    decoded = sdkReader.decodeTableMeta(info.data);
  } catch {
    return null;
  }
  const mint = decoded.gate.mint.toBase58();
  let gate: SolanaTableMeta["gate"] = null;
  if (mint !== NULL_MINT) {
    const rawAmount = BigInt(decoded.gate.amount.toString());
    const amount = rawAmount <= MAX_SAFE_BIGINT ? Number(rawAmount) : rawAmount.toString();
    gate = { mint, amount, gateType: decoded.gate.gateType };
  }
  return {
    name: decoded.name,
    columns: decoded.columns,
    idCol: decoded.idCol,
    lastTimestamp: decoded.lastTimestamp,
    gate,
  };
}

/** Cached wrapper around readTableMeta. Keyed on PDA only. */
export async function getTableMetaCached(
  tablePda: string,
): Promise<SolanaTableMeta | null> {
  const cached = metaCache.get(tablePda);
  if (cached !== null) return JSON.parse(cached);
  const meta = await readTableMeta(metaRpc, tablePda);
  metaCache.set(tablePda, JSON.stringify(meta), META_TTL);
  return meta;
}
