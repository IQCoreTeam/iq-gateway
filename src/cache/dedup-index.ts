import type { Database } from "bun:sqlite";
import { getDb } from "./store";
import { registerModerationPurgeHook } from "./moderation";

const SHA256_HEX_RE = /^[0-9a-fA-F]{64}$/;

let preparedDb: Database | null = null;

function prepare(db: Database): void {
  if (preparedDb === db) return;
  db.run(`
    CREATE TABLE IF NOT EXISTS content_dedup (
      sha256 TEXT PRIMARY KEY,
      network TEXT NOT NULL,
      tx_sig TEXT NOT NULL,
      mime TEXT NOT NULL,
      byte_length INTEGER NOT NULL,
      indexed_at INTEGER NOT NULL
    )
  `);
  db.run(`CREATE INDEX IF NOT EXISTS idx_content_dedup_network ON content_dedup(network)`);
  db.run(`CREATE INDEX IF NOT EXISTS idx_content_dedup_tx_sig ON content_dedup(tx_sig)`);
  preparedDb = db;
}

export function normalizeSha256Hex(raw: string | undefined | null): string | null {
  if (typeof raw !== "string") return null;
  if (!SHA256_HEX_RE.test(raw)) return null;
  return raw.toLowerCase();
}

/** Record a verified content-addressed media entry in SQLite.
 *  INSERT OR IGNORE preserves the first verified canonical tx_sig for a SHA-256. */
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

export async function removeDedupEntriesForTx(txSig: string): Promise<void> {
  if (!txSig) return;
  const db = await getDb();
  prepare(db);
  db.run(`DELETE FROM content_dedup WHERE tx_sig = ?`, [txSig]);
}

registerModerationPurgeHook((id) => {
  void removeDedupEntriesForTx(id).catch(() => {});
});

export async function lookupDedupEntry(
  sha256: string,
  network?: string,
): Promise<{
  sha256: string;
  network: string;
  txSig: string;
  mime: string;
  byteLength: number;
  indexedAt: number;
} | null> {
  const normalized = normalizeSha256Hex(sha256);
  if (!normalized) return null;

  const db = await getDb();
  prepare(db);

  const row = network
    ? db
        .query<
          { sha256: string; network: string; tx_sig: string; mime: string; byte_length: number; indexed_at: number },
          [string, string]
        >(
          `SELECT sha256, network, tx_sig, mime, byte_length, indexed_at
           FROM content_dedup
           WHERE sha256 = ? AND network = ?`,
        )
        .get(normalized, network)
    : db
        .query<
          { sha256: string; network: string; tx_sig: string; mime: string; byte_length: number; indexed_at: number },
          [string]
        >(
          `SELECT sha256, network, tx_sig, mime, byte_length, indexed_at
           FROM content_dedup
           WHERE sha256 = ?`,
        )
        .get(normalized);

  if (!row) return null;
  return {
    sha256: row.sha256,
    network: row.network,
    txSig: row.tx_sig,
    mime: row.mime,
    byteLength: row.byte_length,
    indexedAt: row.indexed_at,
  };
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
