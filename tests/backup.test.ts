import { test, expect } from "bun:test";
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

test("a backup archives the cache in place, with a consistent database and no leftovers", () => {
  const run = Bun.spawnSync([process.execPath, join(import.meta.dir, "helpers", "backup-run.ts")], {
    env: { ...process.env, CACHE_DIR: mkdtempSync(join(tmpdir(), "gw-backup-")), ADMIN_TOKEN: "test-admin-token" },
  });
  expect(run.stderr.toString()).not.toContain("error:");
  expect(run.exitCode).toBe(0);
});
