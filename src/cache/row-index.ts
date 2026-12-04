// Durable EVM row index - the gateway's layer-2 database for EVM tables.
// Uses SQL keyset pagination for before cursors so deep pages never load
// tens of thousands of rows into RAM.

import type { Database } from "bun:sqlite";
import { getDb } from "./store";

export interface RowIndexEntry {
  network: string;
  dbroot: string;
  tableName: string;
  txHash: string;
  blockNumber?: number | null;
  logIndex?: number | null;
  blockTime?: number | null;
  signer?: string | null;
  rowJson?: string | null;
}

export interface IndexedRow {
  tx_hash: string;
  block_number: number | null;
  log_index: number | null;
  block_time: number | null;
  signer: string | null;
  row_json: string | null;
}

export interface IndexState {
  syncedFromBlock: number;
  syncedToBlock: number;
  complete: boolean;
}

let preparedDb: Database | null = null;

function prepare(db: Database): void {
  if (preparedDb === db) return;
  db.run(`
    CREATE TABLE IF NOT EXISTS evm_row_index (
      network TEXT NOT NULL,
      dbroot TEXT NOT NULL,
      table_name TEXT NOT NULL,
      tx_hash TEXT NOT NULL,
      block_number INTEGER,
      log_index INTEGER,
      block_time INTEGER,
      signer TEXT,
      row_json TEXT,
      ingested_at INTEGER NOT NULL,
      PRIMARY KEY (network, dbroot, table_name, tx_hash)
    )
  `);
  db.run(`
    CREATE INDEX IF NOT EXISTS idx_evm_row_order
    ON evm_row_index(network, dbroot, table_name, block_number DESC, log_index DESC, ingested_at DESC)
  `);
  db.run(`
    CREATE TABLE IF NOT EXISTS evm_index_state (
      network TEXT NOT NULL,
      dbroot TEXT NOT NULL,
      table_name TEXT NOT NULL,
      synced_from_block INTEGER NOT NULL,
      synced_to_block INTEGER NOT NULL,
      complete INTEGER NOT NULL DEFAULT 0,
      updated_at INTEGER NOT NULL,
      PRIMARY KEY (network, dbroot, table_name)
    )
  `);
  preparedDb = db;
}

/** Batch upsert. New facts fill gaps but never blank out known ones. */
export async function recordRows(entries: RowIndexEntry[]): Promise<void> {
  if (entries.length === 0) return;
  const db = await getDb();
  prepare(db);
  const stmt = db.prepare(`
    INSERT INTO evm_row_index
      (network, dbroot, table_name, tx_hash, block_number, log_index, block_time, signer, row_json, ingested_at)
    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
    ON CONFLICT(network, dbroot, table_name, tx_hash) DO UPDATE SET
      block_number = COALESCE(excluded.block_number, block_number),
      log_index    = COALESCE(excluded.log_index, log_index),
      block_time   = COALESCE(excluded.block_time, block_time),
      signer       = COALESCE(excluded.signer, signer),
      row_json     = COALESCE(excluded.row_json, row_json)
  `);
  const now = Date.now();
  db.transaction((rows: RowIndexEntry[]) => {
    for (const r of rows) {
      stmt.run(
        r.network, r.dbroot, r.tableName, r.txHash,
        r.blockNumber ?? null, r.logIndex ?? null, r.blockTime ?? null,
        r.signer ?? null, r.rowJson ?? null, now,
      );
    }
  })(entries);
}

// Newest first: rows with no block yet (fresh /notify injections) sort on top,
// then by block descending, log position descending, ingest order descending.
const MAX_SQLITE_INT = 9223372036854775807n;
const ORDER_SQL = `
  ORDER BY (block_number IS NULL) DESC, block_number DESC,
           (log_index IS NULL) DESC, log_index DESC,
           ingested_at DESC, rowid DESC
`;

/** SQL keyset page, newest first. Unknown/absent `before` serves from the head. */
export async function listIndexedRows(
  network: string,
  dbroot: string,
  tableName: string,
  opts: { limit: number; before?: string },
): Promise<IndexedRow[]> {
  const db = await getDb();
  prepare(db);

  if (opts.before) {
    const cursor = db
      .query<
        { block_number: number | null; log_index: number | null; ingested_at: number; rowid: number },
        [string, string, string, string]
      >(
        `SELECT block_number, log_index, ingested_at, rowid
         FROM evm_row_index
         WHERE network = ? AND dbroot = ? AND table_name = ? AND tx_hash = ?`,
      )
      .get(network, dbroot, tableName, opts.before);

    if (cursor) {
      const cBlock = cursor.block_number !== null ? BigInt(cursor.block_number) : MAX_SQLITE_INT;
      const cLog = cursor.log_index !== null ? BigInt(cursor.log_index) : MAX_SQLITE_INT;
      return db
        .query<IndexedRow, [string, string, string, bigint, bigint, number, number, number]>(
          `SELECT tx_hash, block_number, log_index, block_time, signer, row_json
           FROM evm_row_index
           WHERE network = ? AND dbroot = ? AND table_name = ?
             AND (
               COALESCE(block_number, 9223372036854775807),
               COALESCE(log_index, 9223372036854775807),
               ingested_at,
               rowid
             ) < (?, ?, ?, ?)
           ${ORDER_SQL}
           LIMIT ?`,
        )
        .all(network, dbroot, tableName, cBlock, cLog, cursor.ingested_at, cursor.rowid, opts.limit);
    }
  }

  return db
    .query<IndexedRow, [string, string, string, number]>(
      `SELECT tx_hash, block_number, log_index, block_time, signer, row_json
       FROM evm_row_index
       WHERE network = ? AND dbroot = ? AND table_name = ?
       ${ORDER_SQL}
       LIMIT ?`,
    )
    .all(network, dbroot, tableName, opts.limit);
}

// Derived bump feed

export interface ThreadFeedEntry {
  threadName: string;
  op: Record<string, unknown> | null;
  replyCount: number;
  lastActivityTime: number | null;
  lastBlock: number | null;
}

const FEED_OP_SCAN_CAP = 5000;

function maxNullable(a: number | null, b: number | null): number | null {
  if (a === null) return b;
  if (b === null) return a;
  return Math.max(a, b);
}
const bumpKey = (b: number | null) => (b === null ? Number.MAX_SAFE_INTEGER : b);

export async function listThreadFeed(
  network: string,
  dbroot: string,
  board: string,
  limit: number,
): Promise<ThreadFeedEntry[]> {
  const db = await getDb();
  prepare(db);

  const opRows = db
    .query<IndexedRow, [string, string, string, number]>(
      `SELECT tx_hash, block_number, log_index, block_time, signer, row_json
       FROM evm_row_index
       WHERE network = ? AND dbroot = ? AND table_name = ?
       ${ORDER_SQL} LIMIT ?`,
    )
    .all(network, dbroot, board, FEED_OP_SCAN_CAP);

  const threads = new Map<string, { op: Record<string, unknown>; opBlock: number | null; opTime: number | null }>();
  for (const r of opRows) {
    if (!r.row_json) continue;
    let op: Record<string, unknown>;
    try { op = JSON.parse(r.row_json); } catch { continue; }
    const threadName = (op.threadPda ?? op.threadSeed) as string | undefined;
    if (!threadName || typeof threadName !== "string") continue;
    const hasSub = !!op.sub;
    const existing = threads.get(threadName);
    if (!existing || (hasSub && !existing.op.sub)) {
      threads.set(threadName, {
        op,
        opBlock: r.block_number ?? null,
        opTime: r.block_time ?? (typeof op.time === "number" ? op.time : null),
      });
    }
  }
  if (threads.size === 0) return [];

  const activity = db
    .query<{ table_name: string; mb: number | null; mt: number | null; cnt: number }, [string, string, string]>(
      `SELECT table_name, MAX(block_number) AS mb, MAX(block_time) AS mt, COUNT(*) AS cnt
       FROM evm_row_index
       WHERE network = ? AND dbroot = ? AND table_name LIKE ?
       GROUP BY table_name`,
    )
    .all(network, dbroot, `${board}-thread-%`);
  const actMap = new Map(activity.map((a) => [a.table_name, a]));

  const out: ThreadFeedEntry[] = [];
  for (const [threadName, t] of threads) {
    const a = actMap.get(threadName);
    out.push({
      threadName,
      op: t.op,
      replyCount: a?.cnt ?? 0,
      lastActivityTime: maxNullable(t.opTime, a?.mt ?? null),
      lastBlock: maxNullable(t.opBlock, a?.mb ?? null),
    });
  }
  out.sort((x, y) => bumpKey(y.lastBlock) - bumpKey(x.lastBlock));
  return out.slice(0, limit);
}

export async function countIndexedRows(network: string, dbroot: string, tableName: string): Promise<number> {
  const db = await getDb();
  prepare(db);
  const r = db
    .query<{ n: number }, [string, string, string]>(
      "SELECT COUNT(*) AS n FROM evm_row_index WHERE network = ? AND dbroot = ? AND table_name = ?",
    )
    .get(network, dbroot, tableName);
  return r?.n ?? 0;
}

export async function getIndexState(network: string, dbroot: string, tableName: string): Promise<IndexState | null> {
  const db = await getDb();
  prepare(db);
  const r = db
    .query<{ synced_from_block: number; synced_to_block: number; complete: number }, [string, string, string]>(
      "SELECT synced_from_block, synced_to_block, complete FROM evm_index_state WHERE network = ? AND dbroot = ? AND table_name = ?",
    )
    .get(network, dbroot, tableName);
  if (!r) return null;
  return { syncedFromBlock: r.synced_from_block, syncedToBlock: r.synced_to_block, complete: !!r.complete };
}

export async function setIndexState(
  network: string,
  dbroot: string,
  tableName: string,
  state: IndexState,
): Promise<void> {
  const db = await getDb();
  prepare(db);
  db.run(
    `INSERT OR REPLACE INTO evm_index_state
       (network, dbroot, table_name, synced_from_block, synced_to_block, complete, updated_at)
     VALUES (?, ?, ?, ?, ?, ?, ?)`,
    [network, dbroot, tableName, state.syncedFromBlock, state.syncedToBlock, state.complete ? 1 : 0, Date.now()],
  );
}

export async function rowIndexStats(): Promise<{ rows: number; tables: number; backfilledTables: number }> {
  const db = await getDb();
  prepare(db);
  const rows = db.query<{ n: number }, []>("SELECT COUNT(*) AS n FROM evm_row_index").get()?.n ?? 0;
  const tables =
    db
      .query<{ n: number }, []>("SELECT COUNT(DISTINCT network || ':' || dbroot || ':' || table_name) AS n FROM evm_row_index")
      .get()?.n ?? 0;
  const backfilledTables =
    db.query<{ n: number }, []>("SELECT COUNT(*) AS n FROM evm_index_state WHERE complete = 1").get()?.n ?? 0;
  return { rows, tables, backfilledTables };
}
