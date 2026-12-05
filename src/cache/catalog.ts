// Catalog search index.
//
// Lives in the same SQLite file (cache.db) as the cache LRU store but in its
// own virtual table so cache eviction doesn't drop search results - once a
// row is on chain it's chain-truth and should stay searchable forever.
//
// Uses an indexed side table (catalog_keys) mapping (kind, id, network) -> fts_rowid
// so upserts and deletes remove prior FTS5 rows by rowid in O(log N) instead of
// scanning the entire virtual table.

import type { Database } from "bun:sqlite";
import { getDb } from "./store";
import { getBlockedIdSet, normalizeModerationId } from "./moderation";

export interface CatalogEntry {
  kind: "dbroot" | "table" | "row";
  id: string;        // pda for dbroot/table, tx signature for row
  dbroot: string;    // dbroot label or pda, "" if not applicable
  label: string;     // short display name shown on the result card
  snippet: string;   // longer one-line preview
  body: string;      // full text we want searchable
  network?: string;  // chain/network the entry came from; defaults to 'solana'
}

export interface SearchHit extends CatalogEntry {
  rank: number;
}

export const MAX_SEARCH_QUERY_CHARS = 200;
export const MAX_SEARCH_TOKENS = 8;

let preparedDb: Database | null = null;

const DEFAULT_NETWORK = "solana";

function hasNetworkColumn(db: Database): boolean {
  try {
    const cols = db.query<{ name: string }, []>("PRAGMA table_info(catalog_fts)").all();
    return cols.some((c) => c.name === "network");
  } catch {
    return false;
  }
}

function prepare(db: Database) {
  if (preparedDb === db) return;
  const exists = db
    .query<{ n: number }, []>("SELECT count(*) AS n FROM sqlite_master WHERE name='catalog_fts'")
    .get();
  if (exists && exists.n > 0 && !hasNetworkColumn(db)) {
    db.run("DROP TABLE catalog_fts");
    db.run("DROP TABLE IF EXISTS catalog_keys");
  }
  db.run(`
    CREATE VIRTUAL TABLE IF NOT EXISTS catalog_fts USING fts5(
      kind UNINDEXED,
      id UNINDEXED,
      network UNINDEXED,
      dbroot,
      label,
      snippet,
      body,
      tokenize='trigram'
    )
  `);
  db.run(`
    CREATE TABLE IF NOT EXISTS catalog_keys (
      kind TEXT NOT NULL,
      id TEXT NOT NULL,
      network TEXT NOT NULL,
      fts_rowid INTEGER NOT NULL,
      PRIMARY KEY (kind, id, network)
    )
  `);
  // Backfill catalog_keys from any pre-existing catalog_fts rows once.
  const keyCount = db.query<{ n: number }, []>("SELECT count(*) AS n FROM catalog_keys").get()?.n ?? 0;
  if (keyCount === 0) {
    const ftsCount = db.query<{ n: number }, []>("SELECT count(*) AS n FROM catalog_fts").get()?.n ?? 0;
    if (ftsCount > 0) {
      db.run(`
        INSERT OR REPLACE INTO catalog_keys(kind, id, network, fts_rowid)
        SELECT kind, id, network, rowid FROM catalog_fts
      `);
    }
  }
  preparedDb = db;
}

/** Insert or replace a single catalog entry. O(log N) rowid-keyed delete. */
export async function upsertCatalogEntry(entry: CatalogEntry): Promise<void> {
  const db = await getDb();
  prepare(db);
  const net = entry.network ?? DEFAULT_NETWORK;
  const existing = db
    .query<{ fts_rowid: number }, [string, string, string]>(
      "SELECT fts_rowid FROM catalog_keys WHERE kind = ? AND id = ? AND network = ?",
    )
    .get(entry.kind, entry.id, net);
  if (existing) {
    db.run("DELETE FROM catalog_fts WHERE rowid = ?", [existing.fts_rowid]);
  }
  const info = db.run(
    "INSERT INTO catalog_fts(kind, id, network, dbroot, label, snippet, body) VALUES (?, ?, ?, ?, ?, ?, ?)",
    [entry.kind, entry.id, net, entry.dbroot, entry.label, entry.snippet, entry.body],
  );
  db.run(
    "INSERT OR REPLACE INTO catalog_keys(kind, id, network, fts_rowid) VALUES (?, ?, ?, ?)",
    [entry.kind, entry.id, net, Number(info.lastInsertRowid)],
  );
}

/** Batch upsert. Wraps in a single transaction with O(log N) rowid deletes. */
export async function upsertCatalogEntries(entries: CatalogEntry[]): Promise<void> {
  if (entries.length === 0) return;
  const db = await getDb();
  prepare(db);
  const findKey = db.prepare<{ fts_rowid: number }, [string, string, string]>(
    "SELECT fts_rowid FROM catalog_keys WHERE kind = ? AND id = ? AND network = ?",
  );
  const delFts = db.prepare("DELETE FROM catalog_fts WHERE rowid = ?");
  const insFts = db.prepare(
    "INSERT INTO catalog_fts(kind, id, network, dbroot, label, snippet, body) VALUES (?, ?, ?, ?, ?, ?, ?)",
  );
  const putKey = db.prepare(
    "INSERT OR REPLACE INTO catalog_keys(kind, id, network, fts_rowid) VALUES (?, ?, ?, ?)",
  );
  db.transaction((rows: CatalogEntry[]) => {
    for (const r of rows) {
      const net = r.network ?? DEFAULT_NETWORK;
      const existing = findKey.get(r.kind, r.id, net);
      if (existing) delFts.run(existing.fts_rowid);
      const info = insFts.run(r.kind, r.id, net, r.dbroot, r.label, r.snippet, r.body);
      putKey.run(r.kind, r.id, net, Number(info.lastInsertRowid));
    }
  })(entries);
}

export async function removeCatalogEntry(
  kind: CatalogEntry["kind"],
  id: string,
  network?: string,
): Promise<void> {
  const db = await getDb();
  prepare(db);
  if (network) {
    const existing = db
      .query<{ fts_rowid: number }, [string, string, string]>(
        "SELECT fts_rowid FROM catalog_keys WHERE kind = ? AND id = ? AND network = ?",
      )
      .get(kind, id, network);
    if (existing) {
      db.run("DELETE FROM catalog_fts WHERE rowid = ?", [existing.fts_rowid]);
      db.run("DELETE FROM catalog_keys WHERE kind = ? AND id = ? AND network = ?", [kind, id, network]);
    }
    return;
  }
  const rows = db
    .query<{ fts_rowid: number; network: string }, [string, string]>(
      "SELECT fts_rowid, network FROM catalog_keys WHERE kind = ? AND id = ?",
    )
    .all(kind, id);
  for (const r of rows) {
    db.run("DELETE FROM catalog_fts WHERE rowid = ?", [r.fts_rowid]);
    db.run("DELETE FROM catalog_keys WHERE kind = ? AND id = ? AND network = ?", [kind, id, r.network]);
  }
}

/** Full-text search with bounded query length (<= 200 chars) and token count (<= 8). */
export async function searchCatalog(
  q: string,
  opts: { kind?: CatalogEntry["kind"]; limit?: number; network?: string } = {},
): Promise<SearchHit[]> {
  const term = q.trim().slice(0, MAX_SEARCH_QUERY_CHARS);
  if (!term) return [];
  const db = await getDb();
  prepare(db);

  const limit = Math.min(Math.max(opts.limit ?? 20, 1), 100);
  const tokens = term.split(/\s+/).filter(Boolean).slice(0, MAX_SEARCH_TOKENS);
  if (tokens.length === 0) return [];
  const tooShort = tokens.some((t) => t.length < 3);

  const blockedIds = await getBlockedIdSet();
  const filterBlocked = (hits: SearchHit[]): SearchHit[] =>
    blockedIds.size === 0
      ? hits
      : hits.filter((h) => !blockedIds.has(normalizeModerationId(h.id)));

  if (tooShort) {
    const escape = (s: string) => s.replace(/[\\%_]/g, "\\$&");
    const patterns = tokens.map((t) => `%${escape(t)}%`);
    const where = patterns
      .map(() => `(label LIKE ? ESCAPE '\\' OR snippet LIKE ? ESCAPE '\\' OR body LIKE ? ESCAPE '\\')`)
      .join(" AND ");
    const args: (string | number)[] = [];
    for (const p of patterns) args.push(p, p, p);
    const kindClause = opts.kind ? " AND kind = ?" : "";
    if (opts.kind) args.push(opts.kind);
    const netClause = opts.network ? " AND network = ?" : "";
    if (opts.network) args.push(opts.network);
    args.push(limit);

    try {
      const stmt = db.prepare(
        `SELECT kind, id, network, dbroot, label, snippet, body, 0 AS rank
           FROM catalog_fts WHERE ${where}${kindClause}${netClause}
           ORDER BY label LIMIT ?`,
      );
      return filterBlocked(stmt.all(...args) as SearchHit[]);
    } catch (e) {
      console.warn("[catalog] LIKE search error:", e instanceof Error ? e.message : e);
      return [];
    }
  }

  const safe = tokens.map((t) => `"${t.replace(/"/g, '""')}"*`).join(" ");

  const kindClause = opts.kind ? " AND kind = ?" : "";
  const netClause = opts.network ? " AND network = ?" : "";
  const sql = `SELECT kind, id, network, dbroot, label, snippet, body, rank
         FROM catalog_fts WHERE catalog_fts MATCH ?${kindClause}${netClause}
         ORDER BY rank LIMIT ?`;
  const args: (string | number)[] = [safe];
  if (opts.kind) args.push(opts.kind);
  if (opts.network) args.push(opts.network);
  args.push(limit);

  try {
    const stmt = db.prepare(sql);
    return filterBlocked(stmt.all(...args) as SearchHit[]);
  } catch (e) {
    console.warn("[catalog] FTS search error:", e instanceof Error ? e.message : e);
    return [];
  }
}

export async function catalogStats(): Promise<{
  total: number;
  byKind: Record<string, number>;
  byNetwork: Record<string, number>;
}> {
  const db = await getDb();
  prepare(db);
  const total = (db.query<{ n: number }, []>("SELECT count(*) AS n FROM catalog_fts").get())?.n ?? 0;
  const rows = db.query<{ kind: string; n: number }, []>(
    "SELECT kind, count(*) AS n FROM catalog_fts GROUP BY kind",
  ).all();
  const byKind: Record<string, number> = {};
  for (const r of rows) byKind[r.kind] = r.n;
  const netRows = db.query<{ network: string; n: number }, []>(
    "SELECT network, count(*) AS n FROM catalog_fts GROUP BY network",
  ).all();
  const byNetwork: Record<string, number> = {};
  for (const r of netRows) byNetwork[r.network] = r.n;
  return { total, byKind, byNetwork };
}
