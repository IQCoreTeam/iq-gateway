// SQLite-backed content moderation (HTTP 451 Unavailable For Legal Reasons)
// and race-free writeUnlessDenied cache admission wired through Dafny-proved
// evaluateWriteAdmission (src/verified/cache.ts).

import type { Database } from "bun:sqlite";
import { getDb, removeEntry } from "./store";
import { metaCache, imageCache, userStateCache } from "./memory";
import { evaluateWriteAdmission } from "../verified/cache";

export interface BlockedContentEntry {
  id: string;
  reason: string;
  source: string;
  createdAt: number;
}

let preparedDb: Database | null = null;
let blockedCache: Map<string, BlockedContentEntry> | null = null;
const purgeHooks = new Set<(id: string) => void>();

/** Allow route modules with local MemoryCaches (data, view, render, site) to
 *  register an immediate L1 purge callback when an ID is blocked. */
export function registerModerationPurgeHook(fn: (id: string) => void): void {
  purgeHooks.add(fn);
}

export function normalizeModerationId(id: string): string {
  const trimmed = id.trim();
  return trimmed.startsWith("0x") || trimmed.startsWith("0X") ? trimmed.toLowerCase() : trimmed;
}

export function ensureModerationTable(db: Database): void {
  if (preparedDb === db) return;
  db.run(`
    CREATE TABLE IF NOT EXISTS blocked_content (
      id TEXT PRIMARY KEY,
      reason TEXT NOT NULL DEFAULT '',
      source TEXT NOT NULL DEFAULT 'admin',
      created_at INTEGER NOT NULL
    )
  `);
  db.run(`CREATE INDEX IF NOT EXISTS idx_blocked_content_created_at ON blocked_content(created_at DESC)`);
  preparedDb = db;
  blockedCache = null;
}

async function getModerationCache(): Promise<Map<string, BlockedContentEntry>> {
  const db = await getDb();
  ensureModerationTable(db);
  if (blockedCache) return blockedCache;
  const rows = db.query<{ id: string; reason: string; source: string; created_at: number }, []>(
    "SELECT id, reason, source, created_at FROM blocked_content",
  ).all();
  const next = new Map<string, BlockedContentEntry>();
  for (const r of rows) {
    next.set(r.id, { id: r.id, reason: r.reason, source: r.source, createdAt: r.created_at });
  }
  blockedCache = next;
  return next;
}

export async function getBlockedContent(id: string): Promise<BlockedContentEntry | null> {
  const normalized = normalizeModerationId(id);
  if (!normalized) return null;
  const cache = await getModerationCache();
  return cache.get(normalized) ?? null;
}

export async function isContentBlocked(id: string): Promise<boolean> {
  return (await getBlockedContent(id)) !== null;
}

export function getBlockedIdSetSync(): Set<string> {
  return blockedCache ? new Set(blockedCache.keys()) : new Set();
}

export async function getBlockedIdSet(): Promise<Set<string>> {
  const cache = await getModerationCache();
  return new Set(cache.keys());
}

/** Immediately purge L1 memory caches and L2 disk cache entries for a blocked ID. */
export async function purgeBlockedIdFromCaches(rawId: string): Promise<void> {
  const id = normalizeModerationId(rawId);
  if (!id) return;

  // Purge global memory caches (both unprefixed Solana keys and network-prefixed EVM keys).
  for (const cache of [metaCache, imageCache, userStateCache]) {
    for (const entry of cache.snapshot(false)) {
      if (entry.key === id || entry.key.includes(id)) {
        cache.delete(entry.key);
      }
    }
  }

  for (const hook of purgeHooks) {
    try { hook(id); } catch {}
  }

  // Purge matching L2 disk cache entries from SQLite + filesystem.
  try {
    const db = await getDb();
    const rows = db.query<{ key: string }, [string]>(
      "SELECT key FROM cache_entries WHERE key LIKE ?",
    ).all(`%${id}%`);
    for (const r of rows) {
      await removeEntry(r.key).catch(() => {});
    }
  } catch {}
}

export async function blockContent(input: {
  id: string;
  reason?: string;
  source?: string;
}): Promise<BlockedContentEntry> {
  const id = normalizeModerationId(input.id);
  if (!id) throw new Error("id is required");
  const reason = (input.reason ?? "").trim();
  const source = (input.source ?? "admin").trim() || "admin";
  const createdAt = Date.now();

  const db = await getDb();
  ensureModerationTable(db);
  db.run(
    "INSERT OR REPLACE INTO blocked_content (id, reason, source, created_at) VALUES (?, ?, ?, ?)",
    [id, reason, source, createdAt],
  );
  const entry: BlockedContentEntry = { id, reason, source, createdAt };
  const cache = await getModerationCache();
  cache.set(id, entry);
  await purgeBlockedIdFromCaches(id);
  return entry;
}

export async function unblockContent(id: string): Promise<boolean> {
  const normalized = normalizeModerationId(id);
  if (!normalized) return false;
  const db = await getDb();
  ensureModerationTable(db);
  const result = db.run("DELETE FROM blocked_content WHERE id = ?", [normalized]);
  const cache = await getModerationCache();
  const hadCached = cache.delete(normalized);
  return result.changes > 0 || hadCached;
}

export async function listBlockedContent(opts: { limit?: number; offset?: number } = {}): Promise<BlockedContentEntry[]> {
  const db = await getDb();
  ensureModerationTable(db);
  const limit = Math.min(Math.max(opts.limit ?? 200, 1), 1000);
  const offset = Math.max(opts.offset ?? 0, 0);
  const rows = db.query<{ id: string; reason: string; source: string; created_at: number }, [number, number]>(
    "SELECT id, reason, source, created_at FROM blocked_content ORDER BY created_at DESC LIMIT ? OFFSET ?",
  ).all(limit, offset);
  return rows.map((r) => ({ id: r.id, reason: r.reason, source: r.source, createdAt: r.created_at }));
}

export function blockedContentResponse(entry: BlockedContentEntry): Response {
  return new Response(
    JSON.stringify({
      error: "Unavailable For Legal Reasons",
      id: entry.id,
      ...(entry.reason ? { reason: entry.reason } : {}),
    }),
    {
      status: 451,
      headers: {
        "Content-Type": "application/json; charset=UTF-8",
        "Cache-Control": "no-store",
      },
    },
  );
}

/**
 * Race-free cache write guard driven by the Dafny-proved cacheLifecycle machine.
 * Re-checks whether `id` was blocked while an upstream fetch was in flight.
 * If denied, skips `writeFn`, invokes optional `onDenied` purge, and returns false.
 */
export async function writeUnlessDenied(
  id: string,
  writeFn: () => void | Promise<void>,
  onDenied?: () => void | Promise<void>,
): Promise<boolean> {
  const denied = await isContentBlocked(id);
  const decision = evaluateWriteAdmission({
    denied451: denied,
    kind: "immutable",
    blobBytes: 1024,
  });
  if (!decision.allowed) {
    if (onDenied) await onDenied();
    return false;
  }
  await writeFn();
  // Re-check once after async write in case blockContent raced with disk write.
  if (await isContentBlocked(id)) {
    if (onDenied) await onDenied();
    await purgeBlockedIdFromCaches(id);
    return false;
  }
  return true;
}
