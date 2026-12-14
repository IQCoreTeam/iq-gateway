import { test, expect } from "bun:test";
import { mkdtempSync, mkdirSync, writeFileSync, existsSync, readdirSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Database } from "bun:sqlite";

const dir = mkdtempSync(join(tmpdir(), "gw-backup-"));
process.env.CACHE_DIR = dir;
process.env.ADMIN_TOKEN = "test-admin-token";

test("a backup archives the cache in place, with a consistent database and no leftovers", async () => {
  mkdirSync(join(dir, "media")); mkdirSync(join(dir, "backups"));
  writeFileSync(join(dir, "media", "a.json"), "data:video/mp4;base64,AQIDBA==");
  writeFileSync(join(dir, "media", "b.json.123.tmp"), "half written");
  writeFileSync(join(dir, "backups", "latest.tar.gz.tmp"), "cut off by an earlier deploy");
  const db = new Database(join(dir, "cache.db"));
  db.run("PRAGMA journal_mode = WAL"); db.run("CREATE TABLE t (k TEXT)"); db.run("INSERT INTO t VALUES ('kept')");

  const { cacheRouter } = await import("../src/routes/cache-snapshot");
  expect((await cacheRouter.request("/backup", { method: "POST" })).status).toBe(401);
  const res = await cacheRouter.request("/backup", { method: "POST", headers: { Authorization: "Bearer test-admin-token" } });
  const body = await res.json() as { sizeBytes?: number; error?: string };
  expect(body.error).toBeUndefined();
  expect(res.status).toBe(200);
  expect(readdirSync(join(dir, "backups")).sort()).toEqual(["latest.tar.gz"]); // the stale .tmp and the stage dir are gone

  const out = mkdtempSync(join(tmpdir(), "gw-restore-"));
  expect(Bun.spawnSync(["tar", "-xzf", join(dir, "backups", "latest.tar.gz"), "-C", out]).exitCode).toBe(0);
  expect(existsSync(join(out, "media", "a.json"))).toBe(true);
  expect(existsSync(join(out, "media", "b.json.123.tmp"))).toBe(false);
  expect(existsSync(join(out, "backups"))).toBe(false);
  expect(existsSync(join(out, "cache.db-wal"))).toBe(false);
  expect(new Database(join(out, "cache.db"), { readonly: true }).query("SELECT k FROM t").get()).toEqual({ k: "kept" });
});
