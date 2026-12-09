import { Database } from "bun:sqlite";
import { join } from "node:path";
import { mkdir, unlink } from "node:fs/promises";
import type { CacheType } from "./disk";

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
const TOUCH_THROTTLE_MS = 30_000;
const PRUNE_BATCH_SIZE = 200;

let db: Database | null = null;
let runningTotalSize: number | null = null;
let pruningLock: Promise<void> | null = null;
const lastTouchAt = new Map<string, number>();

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

function recordCacheSearchKeyByRowid(database: Database, rowid: number, key: string, oldRowid?: number): void {
  try {
    if (oldRowid !== undefined) {
      database.run("DELETE FROM cache_entries_fts WHERE rowid = ?", [oldRowid]);
    }
    database.run("DELETE FROM cache_entries_fts WHERE rowid = ?", [rowid]);
    database.run("INSERT INTO cache_entries_fts(rowid, key) VALUES (?, ?)", [rowid, key]);
  } catch {
    if (!ensureCacheSearchIndex(database)) return;
    if (oldRowid !== undefined) {
      database.run("DELETE FROM cache_entries_fts WHERE rowid = ?", [oldRowid]);
    }
    database.run("DELETE FROM cache_entries_fts WHERE rowid = ?", [rowid]);
    database.run("INSERT INTO cache_entries_fts(rowid, key) VALUES (?, ?)", [rowid, key]);
  }
}

function removeCacheSearchKeyByRowid(database: Database, rowid: number): void {
  try {
    database.run("DELETE FROM cache_entries_fts WHERE rowid = ?", [rowid]);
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
  // Multi-chain migration: existing single-chain DBs predate the network column.
  try {
    db.run(`ALTER TABLE cache_entries ADD COLUMN network TEXT NOT NULL DEFAULT 'solana'`);
  } catch {
    // duplicate column - already migrated
  }
  db.run(`CREATE INDEX IF NOT EXISTS idx_last_accessed ON cache_entries(last_accessed)`);
  db.run(`CREATE INDEX IF NOT EXISTS idx_type ON cache_entries(type)`);
  db.run(`CREATE INDEX IF NOT EXISTS idx_network ON cache_entries(network)`);
  ensureCacheSearchIndex(db);
  const sumRow = db.query<{ total: number }, []>("SELECT COALESCE(SUM(size), 0) as total FROM cache_entries").get();
  runningTotalSize = sumRow?.total || 0;
  return db;
}

export async function initCacheStore(): Promise<void> {
  await getDb();
}

export async function getTotalSize(): Promise<number> {
  const database = await getDb();
  if (runningTotalSize !== null) return runningTotalSize;
  const result = database.query<{ total: number }, []>("SELECT COALESCE(SUM(size), 0) as total FROM cache_entries").get();
  runningTotalSize = result?.total || 0;
  return runningTotalSize;
}

export async function recordEntry(
  key: string,
  type: CacheType,
  path: string,
  size: number,
  network: string = "solana",
): Promise<void> {
  const database = await getDb();
  const now = Date.now();
  const prev = database
    .query<{ rowid: number; size: number }, [string]>("SELECT rowid, size FROM cache_entries WHERE key = ?")
    .get(key);

  if (prev) {
    database.run(
      `UPDATE cache_entries SET type = ?, path = ?, size = ?, created_at = ?, last_accessed = ?, network = ? WHERE rowid = ?`,
      [type, path, size, now, now, network, prev.rowid],
    );
    recordCacheSearchKeyByRowid(database, prev.rowid, key);
    if (runningTotalSize !== null) {
      runningTotalSize = Math.max(0, runningTotalSize - prev.size + size);
    }
  } else {
    database.run(
      `INSERT INTO cache_entries (key, type, path, size, created_at, last_accessed, network)
       VALUES (?, ?, ?, ?, ?, ?, ?)`,
      [key, type, path, size, now, now, network],
    );
    const inserted = database
      .query<{ rowid: number }, [string]>("SELECT rowid FROM cache_entries WHERE key = ?")
      .get(key);
    if (inserted) recordCacheSearchKeyByRowid(database, inserted.rowid, key);
    if (runningTotalSize !== null) {
      runningTotalSize += size;
    }
  }

  lastTouchAt.set(key, now);
  if (MAX_CACHE_SIZE > 0 && (runningTotalSize ?? 0) > MAX_CACHE_SIZE) {
    await pruneIfNeeded();
  }
}

export async function touchEntry(key: string): Promise<void> {
  const now = Date.now();
  const prevTouch = lastTouchAt.get(key);
  if (prevTouch !== undefined && now - prevTouch < TOUCH_THROTTLE_MS) {
    return;
  }
  if (lastTouchAt.size > 10_000) {
    lastTouchAt.clear();
  }
  lastTouchAt.set(key, now);
  const database = await getDb();
  database.run("UPDATE cache_entries SET last_accessed = ? WHERE key = ?", [now, key]);
}

async function unlinkWithMeta(filePath: string): Promise<void> {
  await unlink(filePath).catch(() => {});
  if (filePath.endsWith(".bin")) {
    await unlink(filePath.slice(0, -4) + ".meta.json").catch(() => {});
  }
}

export async function removeEntry(key: string): Promise<void> {
  const database = await getDb();
  const entry = database
    .query<{ rowid: number; path: string; size: number }, [string]>(
      "SELECT rowid, path, size FROM cache_entries WHERE key = ?",
    )
    .get(key);
  if (entry) {
    await unlinkWithMeta(entry.path);
    removeCacheSearchKeyByRowid(database, entry.rowid);
    database.run("DELETE FROM cache_entries WHERE rowid = ?", [entry.rowid]);
    if (runningTotalSize !== null) {
      runningTotalSize = Math.max(0, runningTotalSize - entry.size);
    }
    lastTouchAt.delete(key);
  }
}

export async function getEntry(key: string, maxAgeMs?: number): Promise<{ path: string; size: number } | null> {
  const database = await getDb();
  const entry = database
    .query<{ path: string; size: number; created_at: number }, [string]>(
      "SELECT path, size, created_at FROM cache_entries WHERE key = ?",
    )
    .get(key);
  if (!entry) return null;
  if (maxAgeMs && Date.now() - entry.created_at > maxAgeMs) {
    await removeEntry(key);
    return null;
  }
  await touchEntry(key);
  return entry;
}

async function pruneIfNeeded(): Promise<void> {
  if (MAX_CACHE_SIZE === 0) return;
  if (pruningLock) return pruningLock;

  pruningLock = (async () => {
    try {
      const database = await getDb();
      let total = await getTotalSize();
      if (total <= MAX_CACHE_SIZE) return;
      const target = MAX_CACHE_SIZE * 0.9;

      // Two-tier bounded eviction: evict mutable cache classes before immutable blobs,
      // in bounded batches so we never load the whole table into RAM.
      const phases = [
        "SELECT rowid, key, path, size FROM cache_entries WHERE type IN ('rows', 'index', 'user', 'sns', 'ens') ORDER BY last_accessed ASC LIMIT ?",
        "SELECT rowid, key, path, size FROM cache_entries ORDER BY last_accessed ASC LIMIT ?",
      ];

      for (const sql of phases) {
        while (total > target) {
          const batch = database.query<{ rowid: number; key: string; path: string; size: number }, [number]>(sql).all(PRUNE_BATCH_SIZE);
          if (batch.length === 0) break;
          for (const entry of batch) {
            if (total <= target) break;
            await unlinkWithMeta(entry.path);
            removeCacheSearchKeyByRowid(database, entry.rowid);
            database.run("DELETE FROM cache_entries WHERE rowid = ?", [entry.rowid]);
            lastTouchAt.delete(entry.key);
            total = Math.max(0, total - entry.size);
          }
        }
        if (total <= target) break;
      }
      runningTotalSize = total;
    } finally {
      pruningLock = null;
    }
  })();

  return pruningLock;
}

export async function getStats(): Promise<{
  totalSize: number;
  maxSize: number;
  entryCount: number;
  usagePercent: number;
}> {
  const database = await getDb();
  const agg = database
    .query<{ count: number; total: number }, []>(
      "SELECT COUNT(*) as count, COALESCE(SUM(size), 0) as total FROM cache_entries",
    )
    .get();
  const totalSize = agg?.total || 0;
  runningTotalSize = totalSize;
  const entryCount = agg?.count || 0;
  return {
    totalSize,
    maxSize: MAX_CACHE_SIZE,
    entryCount,
    usagePercent: MAX_CACHE_SIZE > 0 ? (totalSize / MAX_CACHE_SIZE) * 100 : 0,
  };
}
