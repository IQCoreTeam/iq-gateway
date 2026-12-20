import { mkdir, readFile, rename, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { createHash } from "node:crypto";
import { recordEntry, getEntry, removeEntry } from "./store";

const CACHE_DIR = process.env.CACHE_DIR || "./cache";

// The historical single chain. Its keys + paths stay UNPREFIXED so a pre-
// multichain cache (all Solana) keeps resolving with zero re-fetch and no file
// moves. Every other network is namespaced, which is what stops 0xABC-on-sepolia
// from colliding with 0xABC-on-monad. See store.ts migration note.
const DEFAULT_NETWORK = "solana";

type Network = string;

async function ensureCacheDir(network: Network, subdir: string): Promise<string> {
  const base = network === DEFAULT_NETWORK ? CACHE_DIR : join(CACHE_DIR, network);
  const dir = join(base, subdir);
  await mkdir(dir, { recursive: true });
  return dir;
}

function hashKey(key: string): string {
  return createHash("sha256").update(key).digest("hex").slice(0, 16);
}

// The SQLite key. Default network is unprefixed (back-compat); others carry the
// network so the same (type,key) on two chains are distinct rows.
function storeKey(network: Network, type: string, key: string): string {
  return network === DEFAULT_NETWORK ? `${type}:${key}` : `${network}:${type}:${key}`;
}

// Single source of truth for cache file paths. Used by both writes
// (set) and the read-fallback (get) so we can never disagree on
// "where is network=N type=X key=Y stored on disk". Default network nests
// directly under CACHE_DIR (back-compat); others under CACHE_DIR/{network}/.
function pathFor(network: Network, type: string, key: string): string {
  const ext = type === "img" ? ".bin" : ".json";
  const base = network === DEFAULT_NETWORK ? CACHE_DIR : join(CACHE_DIR, network);
  return join(base, type, hashKey(key) + ext);
}

// Immutable on-chain payloads (meta, img, media, site, site-file) stay permanent on disk.
// Mutable or derived caches (user, rows, sns, ens) expire so stale snapshots do not accumulate.
const ROWS_DISK_TTL_MS = (() => {
  const raw = Number(process.env.ROWS_DISK_TTL_MS);
  return Number.isFinite(raw) && raw > 0 ? raw : 24 * 60 * 60 * 1000;
})();

export const DISK_TTL: Partial<Record<string, number>> = {
  user: 2 * 60 * 1000,      // 2 minutes: mutable profile/connection data
  rows: ROWS_DISK_TTL_MS,   // 24 hours: paginated row snapshots and indexes
  sns: 24 * 60 * 60 * 1000, // 24 hours: mutable SNS domain records
  ens: 24 * 60 * 60 * 1000, // 24 hours: mutable ENS domain records
};

type CacheType = "meta" | "img" | "media" | "rows" | "user" | "render" | "view" | "site" | "site-file" | "signer-index" | "sns" | "ens";

async function resolveDiskEntry(
  type: CacheType,
  key: string,
  network: Network = DEFAULT_NETWORK,
  maxBytes?: number,
): Promise<{ path: string; createdAt: number } | null> {
  const sk = storeKey(network, type, key);
  const entry = await getEntry(sk, DISK_TTL[type]);
  if (!entry || (maxBytes !== undefined && entry.size > maxBytes)) return null;
  // Try the stored path first (fast path for entries written this
  // process); fall back to the canonical pathFor() so caches imported
  // from a peer (where the stored path may be relative to a different
  // CACHE_DIR) still resolve.
  for (const path of [entry.path, pathFor(network, type, key)]) {
    if (await Bun.file(path).exists()) return { path, createdAt: entry.createdAt };
  }
  await removeEntry(sk);
  return null;
}

// Where an entry's file is, or null when there is none. Large payloads are
// read from here in pieces instead of being loaded whole.
export async function diskCachePath(
  type: CacheType,
  key: string,
  network: Network = DEFAULT_NETWORK,
  maxBytes?: number,
): Promise<string | null> {
  return (await resolveDiskEntry(type, key, network, maxBytes))?.path ?? null;
}

export async function getDiskCacheWithMeta(
  type: CacheType,
  key: string,
  network: Network = DEFAULT_NETWORK,
  maxBytes?: number,
): Promise<{ data: Buffer; createdAt: number } | null> {
  const entry = await resolveDiskEntry(type, key, network, maxBytes);
  if (!entry) return null;
  try {
    if (maxBytes === undefined) return { data: await readFile(entry.path), createdAt: entry.createdAt };
    const data = Buffer.from(await Bun.file(entry.path).slice(0, maxBytes + 1).arrayBuffer());
    return data.length <= maxBytes ? { data, createdAt: entry.createdAt } : null;
  } catch {
    return null;
  }
}

export async function getDiskCache(
  type: CacheType,
  key: string,
  network: Network = DEFAULT_NETWORK,
  maxBytes?: number,
): Promise<Buffer | null> {
  return (await getDiskCacheWithMeta(type, key, network, maxBytes))?.data ?? null;
}

let writeSeq = 0;

// Per-key write serialization. Callers fire-and-forget setDiskCache and
// deleteDiskCache, so two writers of the same key (a cold fetch and a
// /notify write-through, for example) can otherwise finish out of call
// order and leave the older page on disk. Chaining per key makes call
// order the apply order, for deletes as well as writes.
const writeTails = new Map<string, Promise<void>>();

async function chainOnKey(sk: string, op: () => Promise<void>): Promise<void> {
  const tail = (writeTails.get(sk) ?? Promise.resolve()).then(op);
  writeTails.set(sk, tail);
  try {
    await tail;
  } finally {
    if (writeTails.get(sk) === tail) writeTails.delete(sk);
  }
}

/** Invalidate one disk entry: removeEntry unlinks the blob and drops the
 *  store row, so the next getDiskCache misses and the caller re-fetches.
 *  Rides the same per-key chain as writes so a delete cannot be silently
 *  lost under a still-in-flight write of the same key. */
export async function deleteDiskCache(
  type: CacheType,
  key: string,
  network: Network = DEFAULT_NETWORK,
): Promise<void> {
  const sk = storeKey(network, type, key);
  await chainOnKey(sk, async () => {
    try {
      await removeEntry(sk);
    } catch {}
  });
}

async function writeDiskEntry(
  type: CacheType,
  key: string,
  data: Buffer | string,
  network: Network,
): Promise<void> {
  try {
    await ensureCacheDir(network, type);
    const filePath = pathFor(network, type, key);
    const buf = typeof data === "string" ? Buffer.from(data) : data;
    // Write-temp-then-rename so a writer can never leave a torn file:
    // rename is atomic, so readers see the old page or the new one, whole.
    const tmpPath = `${filePath}.${process.pid}.${writeSeq++}.tmp`;
    await writeFile(tmpPath, buf);
    await rename(tmpPath, filePath);
    await recordEntry(storeKey(network, type, key), type, filePath, buf.length, network);
  } catch (err) {
    console.error("Disk cache write error:", err);
  }
}

export async function setDiskCache(
  type: CacheType,
  key: string,
  data: Buffer | string,
  network: Network = DEFAULT_NETWORK,
): Promise<void> {
  const sk = storeKey(network, type, key);
  await chainOnKey(sk, () => writeDiskEntry(type, key, data, network));
}

