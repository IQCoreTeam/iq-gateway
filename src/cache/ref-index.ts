// Durable SQLite sig_slots + ref_index powering Blockzilla slot hints and POST /v1/query.
// Automatically purges blocked IDs via registerModerationPurgeHook (HTTP 451 safe).

import type { Database } from "bun:sqlite";
import { getDb } from "./store";
import { ensureModerationTable, getBlockedContent, registerModerationPurgeHook } from "./moderation";

let preparedDb: Database | null = null;

function prepare(db: Database): void {
  if (preparedDb === db) return;
  ensureModerationTable(db);
  db.run(`
    CREATE TABLE IF NOT EXISTS sig_slots (
      sig TEXT PRIMARY KEY,
      slot INTEGER NOT NULL,
      block_time INTEGER,
      updated_at INTEGER NOT NULL
    )
  `);
  db.run(`CREATE INDEX IF NOT EXISTS idx_sig_slots_slot ON sig_slots(slot DESC)`);
  db.run(`
    CREATE TABLE IF NOT EXISTS ref_index (
      sig TEXT NOT NULL,
      network TEXT NOT NULL,
      writer TEXT,
      table_pda TEXT,
      ref_key TEXT,
      instruction TEXT,
      kind TEXT,
      slot INTEGER,
      block_time INTEGER,
      metadata_json TEXT,
      updated_at INTEGER NOT NULL,
      PRIMARY KEY (sig, network)
    )
  `);
  db.run(`CREATE INDEX IF NOT EXISTS idx_ref_index_slot ON ref_index(slot DESC, sig DESC)`);
  db.run(`CREATE INDEX IF NOT EXISTS idx_ref_index_writer ON ref_index(writer)`);
  db.run(`CREATE INDEX IF NOT EXISTS idx_ref_index_table ON ref_index(table_pda)`);
  db.run(`CREATE INDEX IF NOT EXISTS idx_ref_index_kind ON ref_index(kind)`);
  preparedDb = db;
}

registerModerationPurgeHook((id) => {
  void getDb()
    .then((db) => {
      prepare(db);
      db.run("DELETE FROM ref_index WHERE sig = ?", [id]);
    })
    .catch(() => {});
});

export interface RefIndexItem {
  sig: string;
  network: string;
  writer?: string | null;
  tablePda?: string | null;
  refKey?: string | null;
  instruction?: string | null;
  kind?: string | null;
  slot?: number | null;
  blockTime?: number | null;
  metadataJson?: string | null;
}

export interface RefQueryInput {
  writers?: string[];
  tables?: string[];
  refKeys?: string[];
  instructions?: string[];
  kinds?: string[];
  slotRange?: { min?: number; max?: number };
  blockTimeRange?: { min?: number; max?: number };
  sort?: "slot_desc" | "slot_asc";
  limit?: number;
  cursor?: string;
  includeMetadata?: boolean;
}

export async function recordSigSlot(sig: string, slot: number, blockTime?: number | null): Promise<void> {
  if (!sig || !Number.isFinite(slot)) return;
  const db = await getDb();
  prepare(db);
  db.run(
    `INSERT INTO sig_slots(sig, slot, block_time, updated_at)
     VALUES (?, ?, ?, ?)
     ON CONFLICT(sig) DO UPDATE SET
       slot = excluded.slot,
       block_time = COALESCE(excluded.block_time, sig_slots.block_time),
       updated_at = excluded.updated_at`,
    [sig, Math.floor(slot), blockTime ?? null, Date.now()],
  );
}

export async function getSigSlot(sig: string): Promise<number | null> {
  const db = await getDb();
  prepare(db);
  const row = db.query<{ slot: number }, [string]>("SELECT slot FROM sig_slots WHERE sig = ?").get(sig);
  return row ? row.slot : null;
}

export async function recordRefIndexItem(item: RefIndexItem): Promise<void> {
  const blocked = await getBlockedContent(item.sig);
  if (blocked) return;
  const db = await getDb();
  prepare(db);
  const now = Date.now();
  if (typeof item.slot === "number" && Number.isFinite(item.slot)) {
    db.run(
      `INSERT INTO sig_slots(sig, slot, block_time, updated_at)
       VALUES (?, ?, ?, ?)
       ON CONFLICT(sig) DO UPDATE SET
         slot = excluded.slot,
         block_time = COALESCE(excluded.block_time, sig_slots.block_time),
         updated_at = excluded.updated_at`,
      [item.sig, Math.floor(item.slot), item.blockTime ?? null, now],
    );
  }
  db.run(
    `INSERT INTO ref_index(sig, network, writer, table_pda, ref_key, instruction, kind, slot, block_time, metadata_json, updated_at)
     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
     ON CONFLICT(sig, network) DO UPDATE SET
       writer = COALESCE(excluded.writer, ref_index.writer),
       table_pda = COALESCE(excluded.table_pda, ref_index.table_pda),
       ref_key = COALESCE(excluded.ref_key, ref_index.ref_key),
       instruction = COALESCE(excluded.instruction, ref_index.instruction),
       kind = COALESCE(excluded.kind, ref_index.kind),
       slot = COALESCE(excluded.slot, ref_index.slot),
       block_time = COALESCE(excluded.block_time, ref_index.block_time),
       metadata_json = COALESCE(excluded.metadata_json, ref_index.metadata_json),
       updated_at = excluded.updated_at`,
    [
      item.sig,
      item.network,
      item.writer ?? null,
      item.tablePda ?? null,
      item.refKey ?? null,
      item.instruction ?? null,
      item.kind ?? null,
      typeof item.slot === "number" ? Math.floor(item.slot) : null,
      item.blockTime ?? null,
      item.metadataJson ?? null,
      now,
    ],
  );
}

export async function queryIndexedItems(input: RefQueryInput): Promise<{
  items: RefIndexItem[];
  nextCursor: string | null;
  tookMs: number;
}> {
  const started = Date.now();
  const db = await getDb();
  prepare(db);

  const clauses: string[] = [
    "NOT EXISTS (SELECT 1 FROM blocked_content b WHERE b.id = r.sig)",
  ];
  const params: Array<string | number> = [];

  const addIn = (col: string, vals?: string[]) => {
    if (!vals || vals.length === 0) return;
    clauses.push(`r.${col} IN (${vals.map(() => "?").join(",")})`);
    params.push(...vals);
  };
  addIn("writer", input.writers);
  addIn("table_pda", input.tables);
  addIn("ref_key", input.refKeys);
  addIn("instruction", input.instructions);
  addIn("kind", input.kinds);

  if (input.slotRange?.min !== undefined) {
    clauses.push("r.slot >= ?");
    params.push(input.slotRange.min);
  }
  if (input.slotRange?.max !== undefined) {
    clauses.push("r.slot <= ?");
    params.push(input.slotRange.max);
  }
  if (input.blockTimeRange?.min !== undefined) {
    clauses.push("r.block_time >= ?");
    params.push(input.blockTimeRange.min);
  }
  if (input.blockTimeRange?.max !== undefined) {
    clauses.push("r.block_time <= ?");
    params.push(input.blockTimeRange.max);
  }

  const limit = Math.min(Math.max(input.limit ?? 50, 1), 200);
  const offset = input.cursor ? Math.max(0, Number.parseInt(input.cursor, 10) || 0) : 0;
  const order = input.sort === "slot_asc"
    ? "ORDER BY COALESCE(r.slot, 0) ASC, r.sig ASC"
    : "ORDER BY COALESCE(r.slot, 0) DESC, r.sig DESC";

  const sql = `
    SELECT r.sig, r.network, r.writer, r.table_pda, r.ref_key, r.instruction, r.kind, r.slot, r.block_time, r.metadata_json
    FROM ref_index r
    WHERE ${clauses.join(" AND ")}
    ${order}
    LIMIT ? OFFSET ?
  `;
  const rows = db.query<
    {
      sig: string;
      network: string;
      writer: string | null;
      table_pda: string | null;
      ref_key: string | null;
      instruction: string | null;
      kind: string | null;
      slot: number | null;
      block_time: number | null;
      metadata_json: string | null;
    },
    Array<string | number>
  >(sql).all(...params, limit + 1, offset);

  const hasMore = rows.length > limit;
  const page = hasMore ? rows.slice(0, limit) : rows;
  return {
    items: page.map((r) => ({
      sig: r.sig,
      network: r.network,
      writer: r.writer,
      tablePda: r.table_pda,
      refKey: r.ref_key,
      instruction: r.instruction,
      kind: r.kind,
      slot: r.slot,
      blockTime: r.block_time,
      ...(input.includeMetadata ? { metadataJson: r.metadata_json } : {}),
    })),
    nextCursor: hasMore ? String(offset + limit) : null,
    tookMs: Date.now() - started,
  };
}

export async function getQueryIndexStats(): Promise<{
  totalItems: number;
  sigSlotsCount: number;
  distinctWriters: number;
  distinctTables: number;
}> {
  const db = await getDb();
  prepare(db);
  const total = db.query<{ c: number }, []>("SELECT COUNT(*) AS c FROM ref_index").get()?.c ?? 0;
  const slots = db.query<{ c: number }, []>("SELECT COUNT(*) AS c FROM sig_slots").get()?.c ?? 0;
  const writers = db.query<{ c: number }, []>("SELECT COUNT(DISTINCT writer) AS c FROM ref_index WHERE writer IS NOT NULL").get()?.c ?? 0;
  const tables = db.query<{ c: number }, []>("SELECT COUNT(DISTINCT table_pda) AS c FROM ref_index WHERE table_pda IS NOT NULL").get()?.c ?? 0;
  return { totalItems: total, sigSlotsCount: slots, distinctWriters: writers, distinctTables: tables };
}
