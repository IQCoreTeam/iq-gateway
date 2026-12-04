// Unified /dbroots route for Solana and EVM.
// Solana: getProgramAccounts with Anchor DbRoot discriminator via SolanaRpcPool.
// EVM:    seed file (config/known-dbroots.json) + dynamic seeds hydrated via SDK.

import { Hono } from "hono";
import { PublicKey } from "@solana/web3.js";
import { BorshAccountsCoder } from "@coral-xyz/anchor";
import bs58 from "bs58";
import { readFile } from "node:fs/promises";
import { id as keccak } from "ethers";
import { contract, utils } from "@iqlabs-official/solana-sdk";
import { MemoryCache } from "../cache";
import { withSolanaRpc } from "../chain/solana/rpc-pool";
import { resolveAdapter, type AdapterEnv } from "../chain/adapter";
import type { EvmWrapper } from "../chain/wrappers";

export const dbrootsRouter = new Hono<AdapterEnv>();

// ─── Solana DbRoots ──────────────────────────────────────────────────────────

const PROGRAM_ID = new PublicKey(contract.DEFAULT_ANCHOR_PROGRAM_ID);
const accountCoder = new BorshAccountsCoder(contract.IQ_IDL);
const DBROOT_DISCRIMINATOR = accountCoder.accountDiscriminator("DbRoot");

export interface TableHint {
  label: string | null;
  hex: string;
  tablePda: string | null;
}

export interface DbRootEntry {
  pda: string;
  id: string | null;
  idHex: string;
  creator: string | null;
  tableCreators: string[];
  extCreators: string[];
  tableSeeds: TableHint[];
  globalTableSeeds: TableHint[];
}

export interface DbRootsPayload {
  dbroots: DbRootEntry[];
  fetchedAt: number;
  count: number;
}

const cache = new MemoryCache<string>(1);
const TTL_MS = 30 * 60 * 1000;
const CACHE_KEY = "dbroots:all";
let inflight: Promise<DbRootsPayload> | null = null;

function toBuffer(v: unknown): Buffer {
  if (Buffer.isBuffer(v)) return v;
  if (v instanceof Uint8Array) return Buffer.from(v);
  if (Array.isArray(v)) return Buffer.from(v as number[]);
  if (v && typeof v === "object" && Array.isArray((v as { data?: number[] }).data)) {
    return Buffer.from((v as { data: number[] }).data);
  }
  return Buffer.alloc(0);
}

function isPrintableUtf8(buf: Buffer): boolean {
  if (buf.length === 0) return false;
  for (const b of buf) {
    if (b === 0x09 || b === 0x0a || b === 0x0d) continue;
    if (b < 0x20 || b > 0x7e) return false;
  }
  return true;
}

function toHint(dbRootPda: PublicKey, v: unknown): TableHint {
  const buf = toBuffer(v);
  const printable = isPrintableUtf8(buf);
  const label = printable ? buf.toString("utf8") : null;
  const hex = buf.toString("hex");

  let tablePda: string | null = null;
  try {
    const seedInput = label ?? hex;
    const seed = utils.toSeedBytes(seedInput);
    tablePda = contract.getTablePda(dbRootPda, seed, PROGRAM_ID).toBase58();
  } catch {
    tablePda = null;
  }

  return { label, hex, tablePda };
}

function toPubkeyList(v: unknown): string[] {
  if (!Array.isArray(v)) return [];
  return v.map((pk) => {
    try {
      return pk instanceof PublicKey ? pk.toBase58() : new PublicKey(pk as never).toBase58();
    } catch {
      return "";
    }
  }).filter(Boolean);
}

function decodeDbRoot(pda: PublicKey, raw: Buffer): DbRootEntry {
  const decoded = accountCoder.decode("DbRoot", raw) as Record<string, unknown>;
  const tableSeeds = (decoded.table_seeds ?? decoded.tableSeeds ?? []) as unknown[];
  const globalTableSeeds = (decoded.global_table_seeds ?? decoded.globalTableSeeds ?? []) as unknown[];
  const creator = decoded.creator as PublicKey | undefined;

  const idBuf = toBuffer(decoded.id);
  const idPrintable = isPrintableUtf8(idBuf);
  return {
    pda: pda.toBase58(),
    id: idPrintable ? idBuf.toString("utf8") : null,
    idHex: idBuf.toString("hex"),
    creator: creator ? new PublicKey(creator).toBase58() : null,
    tableCreators: toPubkeyList(decoded.table_creators ?? decoded.tableCreators),
    extCreators: toPubkeyList(decoded.ext_creators ?? decoded.extCreators),
    tableSeeds: tableSeeds.map((s) => toHint(pda, s)),
    globalTableSeeds: globalTableSeeds.map((s) => toHint(pda, s)),
  };
}

async function fetchAllDbRoots(): Promise<DbRootsPayload> {
  const accounts = await withSolanaRpc((conn) =>
    conn.getProgramAccounts(PROGRAM_ID, {
      filters: [
        {
          memcmp: {
            offset: 0,
            bytes: bs58.encode(DBROOT_DISCRIMINATOR),
          },
        },
      ],
    }),
  );

  const dbroots: DbRootEntry[] = [];
  for (const { pubkey, account } of accounts) {
    try {
      dbroots.push(decodeDbRoot(pubkey, account.data));
    } catch (e) {
      console.warn(`[dbroots] failed to decode ${pubkey.toBase58()}: ${e instanceof Error ? e.message : e}`);
    }
  }

  dbroots.sort((a, b) => {
    if (a.id && b.id) return a.id.localeCompare(b.id);
    if (a.id) return -1;
    if (b.id) return 1;
    return a.pda.localeCompare(b.pda);
  });

  return {
    dbroots,
    fetchedAt: Date.now(),
    count: dbroots.length,
  };
}

export async function getCachedDbRoots(): Promise<DbRootsPayload> {
  const cached = cache.get(CACHE_KEY);
  if (cached) return JSON.parse(cached) as DbRootsPayload;

  if (!inflight) {
    inflight = (async () => {
      try {
        return await fetchAllDbRoots();
      } finally {
        inflight = null;
      }
    })();
  }
  const payload = await inflight;
  cache.set(CACHE_KEY, JSON.stringify(payload), TTL_MS);
  return payload;
}

// ─── EVM DbRoots ─────────────────────────────────────────────────────────────

type GetTablelistFn = (id: string) => Promise<any>;

interface DbRootSeed {
  id: string;
}

export interface EvmTableEntry {
  name: string;
  seedHex: string;
}

export interface EvmDbRootEntry {
  id: string;
  seedHex: string;
  creator: string | null;
  tables: EvmTableEntry[];
  globalTables: EvmTableEntry[];
}

export interface EvmDbRootsPayload {
  dbroots: EvmDbRootEntry[];
  fetchedAt: number;
  count: number;
}

const evmCacheByNet = new Map<string, { at: number; payload: EvmDbRootsPayload }>();
const evmInflightByNet = new Map<string, Promise<EvmDbRootsPayload>>();
const SEED_FILE = process.env.KNOWN_DBROOTS_FILE || "./config/known-dbroots.json";
const dynamicSeeds = new Set<string>();

export function noteDbRootId(id: string): void {
  if (id && typeof id === "string") dynamicSeeds.add(id);
}

async function loadSeedFile(): Promise<DbRootSeed[]> {
  try {
    const text = await readFile(SEED_FILE, "utf8");
    const parsed = JSON.parse(text) as { dbroots?: DbRootSeed[] };
    return Array.isArray(parsed.dbroots) ? parsed.dbroots : [];
  } catch {
    return [];
  }
}

async function fetchAllEvmDbRoots(getTablelist: GetTablelistFn): Promise<EvmDbRootsPayload> {
  const seeds = await loadSeedFile();
  const ids = new Set<string>([
    ...seeds.map((s) => s.id),
    ...dynamicSeeds,
  ]);

  const dbroots: EvmDbRootEntry[] = [];
  for (const id of ids) {
    try {
      const root = await getTablelist(id);
      dbroots.push({
        id,
        seedHex: keccak(id),
        creator: root.creator ?? null,
        tables: root.tables,
        globalTables: root.globalTables,
      });
    } catch (e) {
      console.warn(`[dbroots] skipping ${id}: ${e instanceof Error ? e.message : e}`);
    }
  }

  dbroots.sort((a, b) => a.id.localeCompare(b.id));

  return {
    dbroots,
    fetchedAt: Date.now(),
    count: dbroots.length,
  };
}

export async function getCachedEvmDbRoots(
  network: string,
  getTablelist: GetTablelistFn,
): Promise<EvmDbRootsPayload> {
  const hit = evmCacheByNet.get(network);
  if (hit && Date.now() - hit.at < TTL_MS) return hit.payload;

  let pending = evmInflightByNet.get(network);
  if (!pending) {
    pending = (async () => {
      try {
        return await fetchAllEvmDbRoots(getTablelist);
      } finally {
        evmInflightByNet.delete(network);
      }
    })();
    evmInflightByNet.set(network, pending);
  }
  const payload = await pending;
  evmCacheByNet.set(network, { at: Date.now(), payload });
  return payload;
}

// ─── Unified HTTP handler ────────────────────────────────────────────────────

dbrootsRouter.get("/", async (c) => {
  const { chain, network } = resolveAdapter(c);
  try {
    if (chain.kind === "evm") {
      const evm = chain as EvmWrapper;
      return c.json(await getCachedEvmDbRoots(network ?? evm.network, evm.getTablelistFromRoot));
    }
    return c.json(await getCachedDbRoots());
  } catch (e) {
    console.error("[dbroots] failed:", e instanceof Error ? e.message : e);
    return c.json({ error: "failed to read DbRoots" }, 500);
  }
});
