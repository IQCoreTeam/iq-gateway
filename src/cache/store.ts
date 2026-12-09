import { Database } from "bun:sqlite";
import { join } from "node:path";
import { mkdir, unlink } from "node:fs/promises";

const CACHE_DIR = process.env.CACHE_DIR || "./cache";
const DB_PATH = join(CACHE_DIR, "cache.db");

// Parse size string like "10GB", "500MB" to bytes
function parseSize(size: string): number {
  const match = size.match(/^(\d+(?:\.\d+)?)\s*(B|KB|MB|GB|TB)$/i);
  if (!match) return 0;
  const num = parseFloat(match[1]);
  const unit = match[2].toUpperCase();
  const multipliers: Record<string, number> = {
    B: 1,
    KB: 1024,
    MB: 1024 ** 2,
    GB: 1024 ** 3,
    TB: 1024 ** 4,
  };
  return Math.floor(num * multipliers[unit]);
}

const MAX_CACHE_SIZE = parseSize(process.env.MAX_CACHE_SIZE || "10GB");
const MAX_ROWS_CACHE_SIZE = process.env.MAX_ROWS_CACHE_SIZE !== undefined
  ? parseSize(process.env.MAX_ROWS_CACHE_SIZE)
  : Math.floor(MAX_CACHE_SIZE * 0.1);
const PRUNE_BATCH_SIZE = 500;
const TRANSIENT_TYPES_SQL = "'rows', 'user', 'sns', 'ens'";

let db: Database | null = null;
let totalSize = 0;
const typeSizes = new Map<string, number>();
let pruneTail: Promise<void> = Promise.resolve();

function adjustSize(type: string, delta: number): void {
  if (delta === 0) return;
  totalSize = Math.max(0, totalSize + delta);
  const next = Math.max(0, (typeSizes.get(type) ?? 0) + delta);
  if (next === 0) typeSizes.delete(type);
  else typeSizes.set(type, next);
}

export function ensureCacheSearchIndex(database: Database): boolean {
  try {
    database.run(`CREATE VIRTUAL TABLE IF NOT EXISTS cache_entries_fts USING fts5(key, tokenize='trigram')`);
    database.run(`
      INSERT INTO cache_entries_fts(rowid, key)
      SELECT rowid, key
      FROM cache_entries
      WHERE rowid NOT IN (SELECT rowid FROM cache_entries_fts)
    `);
    return true;
  } catch (e) {
    console.warn("[cache] search index unavailable:", e);
    return false;
  }
}

function recordCacheSearchKey(database: Database, key: string): void {
  try {
    const row = database.query<{ rowid: number }, [string]>("SELECT rowid FROM cache_entries WHERE key = ?").get(key);
    if (!row) return;
    database.run("DELETE FROM cache_entries_fts WHERE key = ?", [key]);
    database.run("INSERT INTO cache_entries_fts(rowid, key) VALUES (?, ?)", [row.rowid, key]);
  } catch {
    if (!ensureCacheSearchIndex(database)) return;
    const row = database.query<{ rowid: number }, [string]>("SELECT rowid FROM cache_entries WHERE key = ?").get(key);
    if (!row) return;
    database.run("DELETE FROM cache_entries_fts WHERE key = ?", [key]);
    database.run("INSERT INTO cache_entries_fts(rowid, key) VALUES (?, ?)", [row.rowid, key]);
  }
}

function removeCacheSearchKey(database: Database, key: string): void {
  try {
    database.run("DELETE FROM cache_entries_fts WHERE key = ?", [key]);
  } catch {
    ensureCacheSearchIndex(database);
  }
}

export async function getDb(): Promise<Database> {
  if (db) return db;
  await mkdir(CACHE_DIR, { recursive: true });
  db = new Database(DB_PATH);
  db.run("PRAGMA journal_mode = WAL");
  db.run("PRAGMA busy_timeout = 5000");
  db.run(`
    CREATE TABLE IF NOT EXISTS cache_entries (
      key TEXT PRIMARY KEY,
      type TEXT NOT NULL,
      path TEXT NOT NULL,
      size INTEGER NOT NULL,
      created_at INTEGER NOT NULL,
      last_accessed INTEGER NOT NULL,
      network TEXT NOT NULL DEFAULT 'solana'
    )
  `);
  // Multi-chain migration: existing single-chain DBs predate the `network`
  // column. Add it idempotently — every existing row defaults to 'solana'
  // (current prod is Solana-only), so it's lossless and nothing moves. The
  // default-network ('solana') key/path stay unprefixed (see disk.ts), so old
  // entries keep resolving by their original key; only non-default networks get
  // a prefix, which is what prevents 0xABC-on-sepolia colliding with 0xABC-on-monad.
  try {
    db.run(`ALTER TABLE cache_entries ADD COLUMN network TEXT NOT NULL DEFAULT 'solana'`);
  } catch {
    // duplicate column — already migrated (or created fresh above). Expected.
  }
  db.run(`CREATE INDEX IF NOT EXISTS idx_last_accessed ON cache_entries(last_accessed)`);
  db.run(`CREATE INDEX IF NOT EXISTS idx_type ON cache_entries(type)`);
  db.run(`CREATE INDEX IF NOT EXISTS idx_type_last_accessed ON cache_entries(type, last_accessed)`);
  db.run(`CREATE INDEX IF NOT EXISTS idx_network ON cache_entries(network)`);
  ensureCacheSearchIndex(db);
  totalSize = 0;
  typeSizes.clear();
  for (const row of db.query<{ type: string; total: number }, []>(
    "SELECT type, COALESCE(SUM(size), 0) AS total FROM cache_entries GROUP BY type",
  ).all()) {
    typeSizes.set(row.type, row.total);
    totalSize += row.total;
  }
  return db;
}

export async function initCacheStore(): Promise<void> {
  await getDb();
}

export async function getTotalSize(): Promise<number> {
  await getDb();
  return totalSize;
}

export async function recordEntry(
  key: string,
  type: "meta" | "img" | "media" | "rows" | "user" | "render" | "view" | "site" | "site-file" | "signer-index" | "sns" | "ens",
  path: string,
  size: number,
  network: string = "solana"
): Promise<void> {
  const db = await getDb();
  const now = Date.now();
  const prev = db.query<{ type: string; size: number }, [string]>(
    "SELECT type, size FROM cache_entries WHERE key = ?",
  ).get(key);
  db.run(
    `INSERT OR REPLACE INTO cache_entries (key, type, path, size, created_at, last_accessed, network)
     VALUES (?, ?, ?, ?, ?, ?, ?)`,
    [key, type, path, size, now, now, network]
  );
  if (prev) adjustSize(prev.type, -prev.size);
  adjustSize(type, size);
  recordCacheSearchKey(db, key);
  await pruneIfNeeded();
}

export async function touchEntry(key: string): Promise<void> {
  const db = await getDb();
  db.run("UPDATE cache_entries SET last_accessed = ? WHERE key = ?", [Date.now(), key]);
}

export async function removeEntry(key: string): Promise<void> {
  const db = await getDb();
  const entry = db.query<{ type: string; path: string; size: number }, [string]>(
    "SELECT type, path, size FROM cache_entries WHERE key = ?",
  ).get(key);
  if (entry) {
    db.run("DELETE FROM cache_entries WHERE key = ?", [key]);
    adjustSize(entry.type, -entry.size);
    removeCacheSearchKey(db, key);
    await unlink(entry.path).catch(() => {});
  }
}

export async function getEntry(key: string, maxAgeMs?: number): Promise<{ path: string; size: number } | null> {
  const db = await getDb();
  const entry = db.query<{ path: string; size: number; created_at: number }, [string]>(
    "SELECT path, size, created_at FROM cache_entries WHERE key = ?"
  ).get(key);
  if (!entry) return null;
  if (maxAgeMs && Date.now() - entry.created_at > maxAgeMs) {
    await removeEntry(key);
    return null;
  }
  await touchEntry(key);
  return entry;
}

async function evictOldest(
  database: Database,
  whereSql: string,
  shouldStop: () => boolean,
): Promise<void> {
  while (!shouldStop()) {
    const batch = database.query<{ key: string; type: string; path: string; size: number }, [number]>(
      `SELECT key, type, path, size FROM cache_entries ${whereSql} ORDER BY last_accessed ASC LIMIT ?`,
    ).all(PRUNE_BATCH_SIZE);
    if (batch.length === 0) break;

    const toUnlink: string[] = [];
    for (const entry of batch) {
      if (shouldStop()) break;
      database.run("DELETE FROM cache_entries WHERE key = ?", [entry.key]);
      adjustSize(entry.type, -entry.size);
      removeCacheSearchKey(database, entry.key);
      toUnlink.push(entry.path);
    }
    if (toUnlink.length === 0) break;
    await Promise.all(toUnlink.map((p) => unlink(p).catch(() => {})));
  }
}

async function pruneIfNeeded(): Promise<void> {
  const needsRowsPrune = MAX_ROWS_CACHE_SIZE > 0 && (typeSizes.get("rows") ?? 0) > MAX_ROWS_CACHE_SIZE;
  const needsTotalPrune = MAX_CACHE_SIZE > 0 && totalSize > MAX_CACHE_SIZE;
  if (!needsRowsPrune && !needsTotalPrune) return;

  pruneTail = pruneTail.catch(() => {}).then(async () => {
    const database = await getDb();

    // Enforce dedicated budget for transient rows cache first so it cannot crowd out immutable entries.
    if (MAX_ROWS_CACHE_SIZE > 0 && (typeSizes.get("rows") ?? 0) > MAX_ROWS_CACHE_SIZE) {
      const target = MAX_ROWS_CACHE_SIZE * 0.9;
      await evictOldest(database, "WHERE type = 'rows'", () => (typeSizes.get("rows") ?? 0) <= target);
    }

    if (MAX_CACHE_SIZE === 0 || totalSize <= MAX_CACHE_SIZE) return;

    const target = MAX_CACHE_SIZE * 0.9;
    // Evict transient entries first, preserving immutable blobs (meta, img, site, site-file) whenever possible.
    await evictOldest(database, `WHERE type IN (${TRANSIENT_TYPES_SQL})`, () => totalSize <= target);
    if (totalSize > target) {
      await evictOldest(database, `WHERE type NOT IN (${TRANSIENT_TYPES_SQL})`, () => totalSize <= target);
    }
  });
  await pruneTail;
}

export async function getStats(): Promise<{
  totalSize: number;
  maxSize: number;
  entryCount: number;
  usagePercent: number;
}> {
  const db = await getDb();
  const totalSize = await getTotalSize();
  const countResult = db.query<{ count: number }, []>("SELECT COUNT(*) as count FROM cache_entries").get();
  const entryCount = countResult?.count || 0;
  return {
    totalSize,
    maxSize: MAX_CACHE_SIZE,
    entryCount,
    usagePercent: MAX_CACHE_SIZE > 0 ? (totalSize / MAX_CACHE_SIZE) * 100 : 0,
  };
}
