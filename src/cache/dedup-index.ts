import type { Database } from "bun:sqlite";
import { DEFAULT_NETWORK } from "./disk";
import { getDb } from "./store";
import { registerModerationPurgeHook } from "./moderation";

const SHA256_HEX_RE = /^[0-9a-fA-F]{64}$/;

export interface DedupEntry {
  sha256: string;
  network: string;
  txSig: string;
  mime: string;
  byteLength: number;
  indexedAt: number;
}

let preparedDb: Database | null = null;

function createDedupIndexes(db: Database): void {
  db.run(`CREATE INDEX IF NOT EXISTS idx_content_dedup_network ON content_dedup(network)`);
  db.run(`CREATE INDEX IF NOT EXISTS idx_content_dedup_tx_sig ON content_dedup(tx_sig)`);
}

function readDedupColumns(db: Database): Array<{ name: string; pk: number }> {
  return db.query<{ name: string; pk: number }, []>(`PRAGMA table_info(content_dedup)`).all();
}

function isLegacySinglePkSchema(cols: ReadonlyArray<{ name: string; pk: number }>): boolean {
  const shaCol = cols.find((c) => c.name === "sha256");
  const netCol = cols.find((c) => c.name === "network");
  return !shaCol || shaCol.pk !== 1 || !netCol || netCol.pk === 0;
}

/** Ensure `content_dedup` exists with composite `PRIMARY KEY (sha256, network)`.
 *  Automatically migrates legacy `sha256 TEXT PRIMARY KEY` tables inside an
 *  atomic `BEGIN IMMEDIATE` transaction without losing existing rows.
 *  Returns true if a legacy table migration was performed. */
export function ensureDedupSchema(db: Database): boolean {
  const cols = readDedupColumns(db);
  if (cols.length === 0) {
    db.run(`
      CREATE TABLE IF NOT EXISTS content_dedup (
        sha256 TEXT NOT NULL,
        network TEXT NOT NULL,
        tx_sig TEXT NOT NULL,
        mime TEXT NOT NULL,
        byte_length INTEGER NOT NULL,
        indexed_at INTEGER NOT NULL,
        PRIMARY KEY (sha256, network)
      )
    `);
    createDedupIndexes(db);
    return false;
  }

  if (!isLegacySinglePkSchema(cols)) {
    createDedupIndexes(db);
    return false;
  }

  db.run("BEGIN IMMEDIATE");
  try {
    const currentCols = readDedupColumns(db);
    if (currentCols.length > 0 && !isLegacySinglePkSchema(currentCols)) {
      db.run("COMMIT");
      createDedupIndexes(db);
      return false;
    }

    db.run(`DROP TABLE IF EXISTS content_dedup_v2`);
    db.run(`
      CREATE TABLE content_dedup_v2 (
        sha256 TEXT NOT NULL,
        network TEXT NOT NULL,
        tx_sig TEXT NOT NULL,
        mime TEXT NOT NULL,
        byte_length INTEGER NOT NULL,
        indexed_at INTEGER NOT NULL,
        PRIMARY KEY (sha256, network)
      )
    `);
    db.run(
      `INSERT OR IGNORE INTO content_dedup_v2
        (sha256, network, tx_sig, mime, byte_length, indexed_at)
       SELECT sha256, COALESCE(NULLIF(TRIM(network), ''), ?), tx_sig, mime, byte_length, indexed_at
       FROM content_dedup`,
      [DEFAULT_NETWORK],
    );
    db.run(`DROP TABLE content_dedup`);
    db.run(`ALTER TABLE content_dedup_v2 RENAME TO content_dedup`);
    createDedupIndexes(db);
    db.run("COMMIT");
    return true;
  } catch (err) {
    try {
      db.run("ROLLBACK");
    } catch {}
    throw err;
  }
}

function prepare(db: Database): void {
  if (preparedDb === db) return;
  ensureDedupSchema(db);
  preparedDb = db;
}

export function normalizeSha256Hex(raw: string | undefined | null): string | null {
  if (typeof raw !== "string") return null;
  if (!SHA256_HEX_RE.test(raw)) return null;
  return raw.toLowerCase();
}

/** Record a verified content-addressed media entry in SQLite.
 *  INSERT OR IGNORE preserves the first verified canonical tx_sig per (sha256, network). */
export async function recordDedupEntry(input: {
  sha256: string;
  network: string;
  txSig: string;
  mime: string;
  byteLength: number;
}): Promise<boolean> {
  const sha256 = normalizeSha256Hex(input.sha256);
  if (!sha256) return false;
  if (!input.txSig || !input.network || !input.mime) return false;
  if (!Number.isInteger(input.byteLength) || input.byteLength <= 0) return false;

  const db = await getDb();
  prepare(db);
  db.run(
    `INSERT OR IGNORE INTO content_dedup
       (sha256, network, tx_sig, mime, byte_length, indexed_at)
     VALUES (?, ?, ?, ?, ?, ?)`,
    [sha256, input.network, input.txSig, input.mime, input.byteLength, Date.now()],
  );
  return true;
}

function removeDedupEntriesForTxOnDb(db: Database, txSig: string): void {
  if (!txSig) return;
  prepare(db);
  if (txSig.startsWith("0x") || txSig.startsWith("0X")) {
    db.run(`DELETE FROM content_dedup WHERE LOWER(tx_sig) = ?`, [txSig.toLowerCase()]);
  } else {
    db.run(`DELETE FROM content_dedup WHERE tx_sig = ?`, [txSig]);
  }
}

export async function removeDedupEntriesForTx(txSig: string): Promise<void> {
  if (!txSig) return;
  const db = await getDb();
  removeDedupEntriesForTxOnDb(db, txSig);
}

registerModerationPurgeHook((id) => {
  if (preparedDb) {
    try {
      removeDedupEntriesForTxOnDb(preparedDb, id);
      return;
    } catch {}
  }
  void removeDedupEntriesForTx(id).catch(() => {});
});

export async function lookupDedupEntries(
  sha256: string,
  network?: string,
): Promise<DedupEntry[]> {
  const normalized = normalizeSha256Hex(sha256);
  if (!normalized) return [];

  const db = await getDb();
  prepare(db);

  const baseSelect = `SELECT sha256, network, tx_sig, mime, byte_length, indexed_at FROM content_dedup WHERE sha256 = ?`;
  const orderBy = ` ORDER BY indexed_at ASC, network ASC`;
  const rows = db
    .query<
      { sha256: string; network: string; tx_sig: string; mime: string; byte_length: number; indexed_at: number },
      string[]
    >(network ? `${baseSelect} AND network = ?${orderBy}` : `${baseSelect}${orderBy}`)
    .all(...(network ? [normalized, network] : [normalized]));

  return rows.map((row) => ({
    sha256: row.sha256,
    network: row.network,
    txSig: row.tx_sig,
    mime: row.mime,
    byteLength: row.byte_length,
    indexedAt: row.indexed_at,
  }));
}

export async function lookupDedupEntry(
  sha256: string,
  network?: string,
): Promise<DedupEntry | null> {
  const entries = await lookupDedupEntries(sha256, network);
  return entries[0] ?? null;
}

export async function getDedupStats(): Promise<{ entries: number; totalBytes: number }> {
  const db = await getDb();
  prepare(db);
  const row = db
    .query<{ entries: number; totalBytes: number }, []>(
      `SELECT COUNT(*) AS entries, COALESCE(SUM(byte_length), 0) AS totalBytes
       FROM content_dedup`,
    )
    .get();
  return {
    entries: row?.entries ?? 0,
    totalBytes: row?.totalBytes ?? 0,
  };
}
