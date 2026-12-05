// /cache/* - read-only cache explorer APIs + authenticated WAL-safe snapshot/backup.
// Drives SnapshotLifecycleController (Dafny-proved cache/cacheLifecycle state machine):
//   - Requires ADMIN_TOKEN Bearer auth (or explicit PUBLIC_SNAPSHOT_ENABLED=true)
//   - Single-flight concurrency lock (429 if already active)
//   - PRAGMA busy_timeout = 5000 with guaranteed db.close()
//   - Fail-closed 503 if VACUUM INTO fails (ZERO raw WAL-stripping cp fallback!)
//   - Zero sh -c shell interpolation (argv-array Bun.spawn + fs/promises)

import { Hono } from "hono";
import { Database } from "bun:sqlite";
import { createHash, randomBytes } from "node:crypto";
import { existsSync, mkdirSync } from "node:fs";
import { cp, lstat, mkdir, open, readdir, realpath, rename, rm, stat } from "node:fs/promises";
import { join, relative, resolve } from "node:path";
import { metaCache, imageCache, userStateCache } from "../cache/memory";
import { snsCache, snsInflight } from "../chain/solana/sns";
import { ensCache, ensInflight } from "../chain/evm/ens";
import { rowsCache, indexCache, sliceCache, inflight as tableInflight } from "./table";
import {
  rowsCache as evmRowsCache,
  indexCache as evmIndexCache,
  sliceCache as evmSliceCache,
  inflight as evmTableInflight,
} from "./evm/table";
import { checkAdminAuth } from "./admin";
import { SnapshotLifecycleController, SNAPSHOT_MIN_BUSY_TIMEOUT_MS } from "../verified/cache";

const CACHE_DIR = process.env.CACHE_DIR || "./cache";
const CACHE_ROOT = resolve(CACHE_DIR);
const DEFAULT_LIMIT = 100;
const MAX_LIMIT = 500;
const MIN_QUERY_CHARS = 3;
const MAX_QUERY_CHARS = 256;
const PREVIEW_BYTES = 64 * 1024;
const MEMORY_PREVIEW_BYTES = 8 * 1024;
const MAX_MEMORY_VALUE_LIMIT = 50;
const CACHE_TYPES = [
  "meta",
  "img",
  "rows",
  "index",
  "user",
  "render",
  "view",
  "site",
  "site-file",
  "signer-index",
  "sns",
  "ens",
] as const;

export const cacheRouter = new Hono();
const snapshotCtrl = new SnapshotLifecycleController();

type CacheType = typeof CACHE_TYPES[number];

interface CacheRow {
  key: string;
  type: CacheType;
  path: string;
  size: number;
  created_at: number;
  last_accessed: number;
}

interface Cursor {
  lastAccessed: number;
  key: string;
}

function dbPath(): string {
  return join(CACHE_DIR, "cache.db");
}

function openReadonlyDb(): Database | null {
  const p = dbPath();
  if (!existsSync(p)) return null;
  const db = new Database(p, { readonly: true });
  db.run(`PRAGMA busy_timeout = ${SNAPSHOT_MIN_BUSY_TIMEOUT_MS}`);
  return db;
}

function parseLimit(raw: string | undefined): number {
  const n = Number(raw);
  if (!Number.isFinite(n) || n <= 0) return DEFAULT_LIMIT;
  return Math.min(Math.floor(n), MAX_LIMIT);
}

function parseOffsetCursor(raw: string | undefined): number | null {
  if (!raw) return 0;
  const n = Number(raw);
  if (!Number.isInteger(n) || n < 0) return null;
  return n;
}

function parseSearchQuery(raw: string | undefined): string | null {
  const q = raw?.trim();
  return q ? q : null;
}

function isSearchQueryTooShort(q: string | null): boolean {
  return !!q && q.length < MIN_QUERY_CHARS;
}

function isSearchQueryTooLong(raw: string | undefined): boolean {
  return !!raw && raw.length > MAX_QUERY_CHARS;
}

function isCacheType(raw: string | undefined): raw is CacheType {
  return !!raw && (CACHE_TYPES as readonly string[]).includes(raw);
}

function toBase64Url(raw: string): string {
  return Buffer.from(raw, "utf8")
    .toString("base64")
    .replaceAll("+", "-")
    .replaceAll("/", "_")
    .replace(/=+$/, "");
}

function fromBase64Url(encoded: string): string | null {
  if (!/^[A-Za-z0-9_-]+$/.test(encoded)) return null;
  const normalized = encoded.replaceAll("-", "+").replaceAll("_", "/");
  const padded = normalized.padEnd(Math.ceil(normalized.length / 4) * 4, "=");
  try {
    return Buffer.from(padded, "base64").toString("utf8");
  } catch {
    return null;
  }
}

function encodeCursor(row: CacheRow): string {
  return toBase64Url(JSON.stringify({ lastAccessed: row.last_accessed, key: row.key }));
}

function decodeCursor(raw: string | undefined): Cursor | null {
  if (!raw) return null;
  const decoded = fromBase64Url(raw);
  if (!decoded) return null;
  try {
    const parsed = JSON.parse(decoded) as Partial<Cursor>;
    if (typeof parsed.lastAccessed !== "number" || typeof parsed.key !== "string") return null;
    return { lastAccessed: parsed.lastAccessed, key: parsed.key };
  } catch {
    return null;
  }
}

function ftsPhrase(raw: string): string {
  return `"${raw.replaceAll('"', '""')}"`;
}

function hashKey(key: string): string {
  return createHash("sha256").update(key).digest("hex").slice(0, 16);
}

function cacheKeyWithoutType(row: CacheRow): string {
  const prefix = `${row.type}:`;
  return row.key.startsWith(prefix) ? row.key.slice(prefix.length) : row.key;
}

function canonicalPath(row: CacheRow): string {
  const ext = row.type === "img" ? ".bin" : ".json";
  return join(CACHE_DIR, row.type, hashKey(cacheKeyWithoutType(row)) + ext);
}

function isInsideRoot(root: string, path: string): boolean {
  const rel = relative(root, resolve(path));
  return rel === "" || (!rel.startsWith("..") && !rel.startsWith("/") && !rel.includes("\0"));
}

function isInsideCacheDir(path: string): boolean {
  return isInsideRoot(CACHE_ROOT, path);
}

async function realCacheRoot(): Promise<string | null> {
  try {
    return await realpath(CACHE_ROOT);
  } catch {
    return null;
  }
}

async function resolveCandidatePath(path: string): Promise<string | null> {
  if (!isInsideCacheDir(path)) return null;

  try {
    const st = await lstat(path);
    if (!st.isFile()) return null;

    const [root, real] = await Promise.all([realCacheRoot(), realpath(path)]);
    if (!root || !isInsideRoot(root, real)) return null;
    return real;
  } catch {
    return null;
  }
}

async function candidatePaths(row: CacheRow): Promise<string[]> {
  const out: string[] = [];
  for (const p of Array.from(new Set([row.path, canonicalPath(row)]))) {
    const resolved = await resolveCandidatePath(p);
    if (resolved) out.push(resolved);
  }
  return out;
}

function publicEntry(row: CacheRow) {
  return {
    id: toBase64Url(row.key),
    key: row.key,
    cacheKey: cacheKeyWithoutType(row),
    type: row.type,
    size: row.size,
    createdAt: row.created_at,
    lastAccessed: row.last_accessed,
  };
}

function contentTypeFor(row: CacheRow): string {
  if (row.type === "img") return "application/octet-stream";
  if (["meta", "rows", "index", "user", "site", "signer-index", "sns", "ens"].includes(row.type)) return "application/json";
  if (["render", "view", "site-file"].includes(row.type)) return "application/octet-stream";
  return "application/octet-stream";
}

function summarizeText(text: string, truncated: boolean) {
  try {
    return { kind: "json", value: JSON.parse(text), truncated };
  } catch {
    return { kind: "text", text, truncated };
  }
}

function summarizeValue(value: unknown, previewBytes = PREVIEW_BYTES) {
  if (Buffer.isBuffer(value)) {
    return { kind: "binary", bytes: value.length };
  }
  if (typeof value === "string") {
    const truncated = Buffer.byteLength(value) > previewBytes;
    const text = truncated ? Buffer.from(value).subarray(0, previewBytes).toString("utf8") : value;
    return summarizeText(text, truncated);
  }
  let json: string;
  try {
    json = JSON.stringify(value) ?? "null";
  } catch {
    json = String(value);
  }
  if (Buffer.byteLength(json) <= previewBytes) {
    return { kind: "json", value, truncated: false };
  }
  return { kind: "json", text: Buffer.from(json).subarray(0, previewBytes).toString("utf8"), truncated: true };
}

async function previewForPath(path: string) {
  const file = await open(path, "r");
  try {
    const st = await file.stat();
    const length = Math.min(st.size, PREVIEW_BYTES);
    const buffer = Buffer.alloc(length);
    await file.read(buffer, 0, length, 0);
    const truncated = st.size > length;
    if (buffer.includes(0)) {
      return { kind: "binary", bytes: st.size, truncated };
    }
    return { ...summarizeText(buffer.toString("utf8"), truncated), bytes: st.size };
  } finally {
    await file.close();
  }
}

function rowByEncodedId(encodedId: string): CacheRow | null {
  const key = fromBase64Url(encodedId);
  if (!key) return null;
  const db = openReadonlyDb();
  if (!db) return null;
  try {
    return db.query<CacheRow, [string]>(
      "SELECT key, type, path, size, created_at, last_accessed FROM cache_entries WHERE key = ?",
    ).get(key) ?? null;
  } finally {
    db.close();
  }
}

function hasExplorerSearchIndex(): boolean {
  const db = openReadonlyDb();
  if (!db) return false;
  try {
    return !!db.query<{ name: string }, []>(
      "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'cache_entries_fts'",
    ).get();
  } finally {
    db.close();
  }
}

cacheRouter.get("/info", (c) => {
  const db = openReadonlyDb();
  if (!db) return c.json({ entries: 0, totalSize: 0, byType: {} });
  try {
    const total = db.query<{ n: number; bytes: number }, []>(
      "SELECT COUNT(*) AS n, COALESCE(SUM(size), 0) AS bytes FROM cache_entries",
    ).get();
    const byType: Record<string, { entries: number; bytes: number }> = {};
    for (const row of db.query<{ type: string; n: number; bytes: number }, []>(
      "SELECT type, COUNT(*) AS n, COALESCE(SUM(size), 0) AS bytes FROM cache_entries GROUP BY type ORDER BY n DESC",
    ).all()) {
      byType[row.type] = { entries: row.n, bytes: row.bytes };
    }
    return c.json({
      entries: total?.n ?? 0,
      totalSize: total?.bytes ?? 0,
      byType,
    });
  } finally {
    db.close();
  }
});

cacheRouter.get("/entries", (c) => {
  const limit = parseLimit(c.req.query("limit"));
  const type = c.req.query("type");
  const q = parseSearchQuery(c.req.query("q"));
  const cursor = decodeCursor(c.req.query("cursor"));

  if (isSearchQueryTooLong(c.req.query("q"))) {
    return c.json({ error: "q is too long", maxChars: MAX_QUERY_CHARS }, 400);
  }
  if (isSearchQueryTooShort(q)) {
    return c.json({ error: "q is too short", minChars: MIN_QUERY_CHARS }, 400);
  }
  if (type && !isCacheType(type)) {
    return c.json({ error: "invalid cache type", types: CACHE_TYPES }, 400);
  }
  if (c.req.query("cursor") && !cursor) {
    return c.json({ error: "invalid cursor" }, 400);
  }
  if (q && !hasExplorerSearchIndex()) {
    return c.json({ error: "cache search index unavailable" }, 503);
  }

  const db = openReadonlyDb();
  if (!db) {
    return c.json({ entries: [], count: 0, limit, nextCursor: null });
  }

  const where: string[] = [];
  const params: Array<string | number> = [];
  if (type) {
    where.push("ce.type = ?");
    params.push(type);
  }
  if (q) {
    where.push("fts.key MATCH ?");
    params.push(ftsPhrase(q));
  }
  if (cursor) {
    where.push("(ce.last_accessed < ? OR (ce.last_accessed = ? AND ce.key > ?))");
    params.push(cursor.lastAccessed, cursor.lastAccessed, cursor.key);
  }

  const sql = [
    "SELECT ce.key, ce.type, ce.path, ce.size, ce.created_at, ce.last_accessed FROM cache_entries ce",
    q ? "JOIN cache_entries_fts fts ON fts.rowid = ce.rowid" : "",
    where.length ? `WHERE ${where.join(" AND ")}` : "",
    "ORDER BY ce.last_accessed DESC, ce.key ASC",
    "LIMIT ?",
  ].filter(Boolean).join(" ");
  params.push(limit);

  try {
    const rows = db.query<CacheRow, Array<string | number>>(sql).all(...params);
    return c.json({
      entries: rows.map(publicEntry),
      count: rows.length,
      limit,
      nextCursor: rows.length === limit ? encodeCursor(rows[rows.length - 1]) : null,
    });
  } finally {
    db.close();
  }
});

cacheRouter.get("/entries/:id", async (c) => {
  const row = rowByEncodedId(c.req.param("id"));
  if (!row) return c.json({ error: "cache entry not found" }, 404);

  const paths = await candidatePaths(row);
  const path = paths[0];
  const preview = path ? await previewForPath(path).catch(() => null) : null;

  return c.json({
    entry: publicEntry(row),
    hasBlob: !!path,
    contentType: contentTypeFor(row),
    preview,
  });
});

cacheRouter.get("/blob/:id", async (c) => {
  const row = rowByEncodedId(c.req.param("id"));
  if (!row) return c.json({ error: "cache entry not found" }, 404);

  const path = (await candidatePaths(row))[0];
  if (!path) return c.json({ error: "cache blob missing" }, 404);

  const file = Bun.file(path);
  return new Response(file.stream(), {
    headers: {
      "content-type": contentTypeFor(row),
      "content-disposition": `inline; filename="${row.type}-${toBase64Url(cacheKeyWithoutType(row)).slice(0, 24)}"`,
      "x-cache-entry-id": toBase64Url(row.key),
      "x-cache-entry-type": row.type,
    },
  });
});

const memoryCaches = {
  meta: metaCache,
  images: imageCache,
  userState: userStateCache,
  sns: snsCache,
  ens: ensCache,
  tableRows: rowsCache,
  tableIndex: indexCache,
  tableSlice: sliceCache,
  evmTableRows: evmRowsCache,
  evmTableIndex: evmIndexCache,
  evmTableSlice: evmSliceCache,
};

type MemoryCacheName = keyof typeof memoryCaches;

function isMemoryCacheName(raw: string | undefined): raw is MemoryCacheName {
  return !!raw && Object.prototype.hasOwnProperty.call(memoryCaches, raw);
}

cacheRouter.get("/memory", (c) => {
  const cache = c.req.query("cache");
  const includeValues = c.req.query("includeValues") === "true";
  const requestedLimit = parseLimit(c.req.query("limit"));
  const limit = includeValues ? Math.min(requestedLimit, MAX_MEMORY_VALUE_LIMIT) : requestedLimit;
  const offset = parseOffsetCursor(c.req.query("cursor"));
  const q = parseSearchQuery(c.req.query("q"));

  if (isSearchQueryTooLong(c.req.query("q"))) {
    return c.json({ error: "q is too long", maxChars: MAX_QUERY_CHARS }, 400);
  }
  if (isSearchQueryTooShort(q)) {
    return c.json({ error: "q is too short", minChars: MIN_QUERY_CHARS }, 400);
  }
  if (offset === null) {
    return c.json({ error: "invalid cursor" }, 400);
  }
  if (!cache || cache === "all") {
    return c.json({
      caches: Object.fromEntries(
        Object.entries(memoryCaches).map(([name, mem]) => [name, { entries: mem.snapshot(false).length }]),
      ),
      inflight: {
        table: tableInflight.size,
        evmTable: evmTableInflight.size,
        sns: snsInflight.size,
        ens: ensInflight.size,
      },
    });
  }

  if (!isMemoryCacheName(cache)) {
    return c.json({ error: "invalid memory cache", caches: Object.keys(memoryCaches) }, 400);
  }

  const needle = q?.toLowerCase();
  const all = memoryCaches[cache]
    .snapshot(includeValues)
    .filter((entry) => !needle || entry.key.toLowerCase().includes(needle));
  const page = all.slice(offset, offset + limit);

  return c.json({
    cache,
    entries: page.map((entry) => ({
      key: entry.key,
      expiresAt: entry.expiresAt,
      ttlMs: entry.ttlMs,
      ...(includeValues && "value" in entry ? { preview: summarizeValue(entry.value, MEMORY_PREVIEW_BYTES) } : {}),
    })),
    count: page.length,
    total: all.length,
    limit,
    nextCursor: offset + limit < all.length ? String(offset + limit) : null,
  });
});

const EXCLUDED_STAGE_NAMES = new Set(["cache.db", "cache.db-shm", "cache.db-wal", "backups"]);

/** Stage CACHE_DIR's blobs + a WAL-consistent VACUUM INTO cache.db without shell
 *  interpolation and without any raw WAL-stripping copy fallback. */
export async function buildSnapshotStage(
  cacheDir = CACHE_DIR,
): Promise<{ stage: string } | { error: string; status: 500 | 503 }> {
  const tag = `${Date.now()}-${randomBytes(4).toString("hex")}`;
  const stage = join("/tmp", `cache-snapshot-${tag}`);

  try {
    await mkdir(stage, { recursive: true });
    if (existsSync(cacheDir)) {
      const entries = await readdir(cacheDir);
      for (const name of entries) {
        if (EXCLUDED_STAGE_NAMES.has(name)) continue;
        await cp(join(cacheDir, name), join(stage, name), { recursive: true });
      }
    }

    const liveDb = join(cacheDir, "cache.db");
    if (existsSync(liveDb)) {
      const db = new Database(liveDb, { readonly: true });
      try {
        db.run(`PRAGMA busy_timeout = ${SNAPSHOT_MIN_BUSY_TIMEOUT_MS}`);
        const stageDb = join(stage, "cache.db").replace(/'/g, "''");
        db.run(`VACUUM INTO '${stageDb}'`);
      } catch (e) {
        await rm(stage, { recursive: true, force: true }).catch(() => {});
        const msg = e instanceof Error ? e.message : String(e);
        console.error("[cache] VACUUM INTO failed (fail-closed, no raw copy fallback):", msg);
        return { error: `snapshot vacuum failed: ${msg}`, status: 503 };
      } finally {
        db.close();
      }
    }

    return { stage };
  } catch (e) {
    await rm(stage, { recursive: true, force: true }).catch(() => {});
    return { error: e instanceof Error ? e.message : String(e), status: 500 };
  }
}

function isSnapshotAuthorized(authHeader: string | undefined): boolean {
  if (process.env.PUBLIC_SNAPSHOT_ENABLED === "true") return true;
  return checkAdminAuth(authHeader);
}

cacheRouter.get("/snapshot", async (c) => {
  const authorized = isSnapshotAuthorized(c.req.header("authorization"));
  const acquired = snapshotCtrl.tryBegin(authorized, SNAPSHOT_MIN_BUSY_TIMEOUT_MS);
  if (!acquired.ok) {
    if (acquired.reason === "unauthorized") {
      return c.json({ error: "unauthorized" }, 401);
    }
    return c.json({ error: "snapshot already in progress" }, 429);
  }

  const built = await buildSnapshotStage();
  if ("error" in built) {
    snapshotCtrl.markVacuumFailed();
    return c.json({ error: built.error }, built.status);
  }

  snapshotCtrl.markVacuumComplete();
  const stage = built.stage;
  const tar = Bun.spawn(["tar", "-czf", "-", "-C", stage, "."], {
    stdout: "pipe",
    stderr: "pipe",
  });

  let cleaned = false;
  const cleanup = async () => {
    if (cleaned) return;
    cleaned = true;
    try { tar.kill(); } catch {}
    await tar.exited.catch(() => {});
    await rm(stage, { recursive: true, force: true }).catch(() => {});
    snapshotCtrl.complete();
  };

  const rawReader = tar.stdout.getReader();
  const bodyStream = new ReadableStream<Uint8Array>({
    async pull(controller) {
      try {
        const { done, value } = await rawReader.read();
        if (done) {
          await cleanup();
          controller.close();
          return;
        }
        controller.enqueue(value);
      } catch (err) {
        await cleanup();
        controller.error(err);
      }
    },
    async cancel() {
      try { await rawReader.cancel(); } catch {}
      await cleanup();
    },
  });

  return new Response(bodyStream, {
    headers: {
      "content-type": "application/gzip",
      "content-disposition": 'attachment; filename="cache-snapshot.tar.gz"',
      "x-cache-snapshot-version": "2",
    },
  });
});

const BACKUP_DIR = process.env.BACKUP_DIR || join(CACHE_DIR, "backups");
const BACKUP_FILE = join(BACKUP_DIR, "latest.tar.gz");

let backupRunning = false;

cacheRouter.post("/backup", async (c) => {
  if (!checkAdminAuth(c.req.header("authorization"))) {
    return c.json({ error: "unauthorized" }, 401);
  }
  if (backupRunning) {
    return c.json({ error: "backup already in progress" }, 409);
  }
  backupRunning = true;
  let stage: string | null = null;
  const tmp = `${BACKUP_FILE}.tmp`;
  try {
    mkdirSync(BACKUP_DIR, { recursive: true });
    const built = await buildSnapshotStage();
    if ("error" in built) return c.json({ error: built.error }, built.status);
    stage = built.stage;

    const tar = Bun.spawn(["tar", "-czf", tmp, "-C", stage, "."], {
      stdout: "pipe",
      stderr: "pipe",
    });
    const exit = await tar.exited;
    if (exit !== 0) {
      const stderr = await new Response(tar.stderr).text();
      await rm(tmp, { force: true }).catch(() => {});
      return c.json({ error: "tar failed", stderr }, 500);
    }

    await rename(tmp, BACKUP_FILE);
    const info = await stat(BACKUP_FILE);
    return c.json({
      path: BACKUP_FILE,
      sizeBytes: info.size,
      writtenAt: Date.now(),
    });
  } finally {
    if (stage) await rm(stage, { recursive: true, force: true }).catch(() => {});
    backupRunning = false;
  }
});

cacheRouter.get("/backup", async (c) => {
  try {
    const info = await stat(BACKUP_FILE);
    return c.json({
      exists: true,
      path: BACKUP_FILE,
      sizeBytes: info.size,
      modifiedAt: info.mtimeMs,
    });
  } catch {
    return c.json({ exists: false, path: BACKUP_FILE });
  }
});

async function sha256File(filePath: string): Promise<string> {
  const hash = createHash("sha256");
  const file = Bun.file(filePath);
  const buf = new Uint8Array(await file.arrayBuffer());
  hash.update(buf);
  return hash.digest("hex");
}

// Authenticated SHA-256 manifest of cached blobs and SQLite index for
// incremental/verifiable snapshot syncing.
cacheRouter.get("/manifest.json", async (c) => {
  if (!isSnapshotAuthorized(c.req.header("authorization"))) {
    return c.json({ error: "unauthorized" }, 401);
  }

  const db = openReadonlyDb();
  const entries: Array<{ key: string; type: string; size: number; sha256: string }> = [];
  if (db) {
    try {
      const rows = db.query<CacheRow, []>(
        "SELECT key, type, path, size, created_at, last_accessed FROM cache_entries ORDER BY key ASC LIMIT 10000",
      ).all();
      for (const row of rows) {
        const paths = await candidatePaths(row);
        if (paths.length === 0) continue;
        try {
          const sha256 = await sha256File(paths[0]);
          entries.push({ key: row.key, type: row.type, size: row.size, sha256 });
        } catch {
          // Skip concurrently evicted blob.
        }
      }
    } finally {
      db.close();
    }
  }

  let dbSha256: string | null = null;
  const liveDb = dbPath();
  if (existsSync(liveDb)) {
    try {
      dbSha256 = await sha256File(liveDb);
    } catch {}
  }

  return c.json({
    version: 1,
    generatedAt: Date.now(),
    dbSha256,
    count: entries.length,
    entries,
  });
});
