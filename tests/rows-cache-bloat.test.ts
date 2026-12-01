import { describe, expect, test } from "bun:test";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

function runIsolated(script: string, env: Record<string, string> = {}) {
  const root = mkdtempSync(join(tmpdir(), "iq-rows-bloat-"));
  const cacheDir = join(root, "cache");
  try {
    const res = Bun.spawnSync([process.execPath, "--eval", script], {
      cwd: process.cwd(),
      env: { ...process.env, CACHE_DIR: cacheDir, ...env },
      stdout: "pipe",
      stderr: "pipe",
    });
    const stdout = new TextDecoder().decode(res.stdout);
    const stderr = new TextDecoder().decode(res.stderr);
    if (res.exitCode !== 0) {
      throw new Error(`isolated test failed (${res.exitCode}):\nSTDOUT:\n${stdout}\nSTDERR:\n${stderr}`);
    }
    return { stdout, stderr, cacheDir };
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}

describe("Branch 2: compact /rows disk cache, TTL, O(1) size tracking, and eviction protection", () => {
  test("stores /rows pages as compact signature refs without duplicating base64 media payloads", () => {
    runIsolated(`
      import { strict as assert } from "node:assert";
      import { mock } from "bun:test";
      import { Keypair } from "@solana/web3.js";
      import { createHash } from "node:crypto";

      const pda = Keypair.generate().publicKey.toBase58();
      const bigBody = "data:image/png;base64," + "A".repeat(64 * 1024);
      const sigs = Array.from({ length: 20 }, (_, i) => "sig-" + String(i).padStart(2, "0") + "-" + "1".repeat(80));
      const rowsBySig = new Map(sigs.map((sig, i) => [sig, {
        __txSignature: sig,
        kind: "image",
        idx: i,
        body: bigBody,
      }]));
      let rpcRowReads = 0;

      const solanaChain = await import("./src/chain/solana");
      mock.module("./src/chain/solana", () => ({
        ...solanaChain,
        fetchRecentSignatures: async (_pda, limit = 50, before) => {
          const start = before ? sigs.indexOf(before) + 1 : 0;
          return sigs.slice(start, start + limit);
        },
        readMultipleRows: async (requested) => {
          rpcRowReads += requested.length;
          return new Map(requested.map((s) => [s, rowsBySig.get(s) ?? null]));
        },
        readSingleRow: async (sig) => rowsBySig.get(sig) ?? null,
        getTableMetaCached: async () => ({ name: "feed", columns: [], idCol: "id", lastTimestamp: 1, gate: null }),
      }));

      const { tableRouter, rowsCache, sliceCache } = await import("./src/routes/table");
      const { getDb } = await import("./src/cache/store");
      const { getDiskCache, deleteDiskCache } = await import("./src/cache");

      const pageUrls = [
        "/" + pda + "/rows?limit=5",
        "/" + pda + "/rows?limit=10",
        "/" + pda + "/rows?limit=20",
        "/" + pda + "/rows?limit=10&before=" + sigs[4],
        "/" + pda + "/rows?limit=5&before=" + sigs[9],
      ];
      for (const url of pageUrls) {
        const res = await tableRouter.request(url);
        assert.equal(res.status, 200);
      }

      // Wait for async compact disk writes to settle.
      const db = await getDb();
      for (let i = 0; i < 40; i++) {
        const cnt = db.query("SELECT COUNT(*) AS n FROM cache_entries WHERE type = 'rows'").get().n;
        if (cnt === 5) break;
        await new Promise((r) => setTimeout(r, 10));
      }

      const rowsStats = db.query(
        "SELECT COUNT(*) AS n, COALESCE(SUM(size), 0) AS bytes FROM cache_entries WHERE type = 'rows'"
      ).get();
      const metaStats = db.query(
        "SELECT COUNT(*) AS n, COALESCE(SUM(size), 0) AS bytes FROM cache_entries WHERE type = 'meta'"
      ).get();

      assert.equal(rowsStats.n, 5);
      // 5 pages of 5+10+20+10+5 = 50 duplicated 64KB rows would have been >3.2 MB.
      // As compact v2 signature refs, all 5 disk files together stay well under 10 KB!
      assert.ok(rowsStats.bytes < 10_000, "expected compact rows refs <10KB, got " + rowsStats.bytes);
      assert.equal(metaStats.n, 20);
      assert.ok(metaStats.bytes > 20 * 60_000, "immutable per-sig meta stores each row once");

      // Simulate cold restart: wipe both memory caches and verify zero-RPC hydration from disk.
      rowsCache.clear();
      sliceCache.clear();
      const readsBeforeHydrate = rpcRowReads;
      const hydrated = await tableRouter.request("/" + pda + "/rows?limit=10&before=" + sigs[4]);
      assert.equal(hydrated.status, 200);
      const body = await hydrated.json();
      assert.equal(body.cached, true);
      assert.equal(body.rows.length, 10);
      assert.equal(body.rows[0].__txSignature, sigs[5]);
      assert.equal(body.rows[0].body, bigBody);
      assert.equal(rpcRowReads, readsBeforeHydrate, "disk hydration must not trigger RPC");

      // If a referenced meta entry is missing on disk, hydration safely misses and refetches from chain.
      rowsCache.clear();
      sliceCache.clear();
      const rowKey = createHash("sha256").update("row:" + sigs[0]).digest("hex").slice(0, 24);
      await deleteDiskCache("meta", rowKey);
      const recovered = await tableRouter.request("/" + pda + "/rows?limit=5");
      assert.equal(recovered.status, 200);
      const recoveredBody = await recovered.json();
      assert.equal(recoveredBody.cached, false);
      assert.equal(recoveredBody.rows[0].__txSignature, sigs[0]);
      assert.ok(rpcRowReads > readsBeforeHydrate);
      process.exit(0);
    `);
  });

  test("expires transient rows/sns/ens/user entries on disk while keeping immutable entries permanent", () => {
    runIsolated(`
      import { strict as assert } from "node:assert";
      const { DISK_TTL, getDiskCache, setDiskCache } = await import("./src/cache/disk");

      assert.equal(DISK_TTL.user, 2 * 60 * 1000);
      assert.equal(DISK_TTL.rows, 60);
      assert.equal(DISK_TTL.sns, 24 * 60 * 60 * 1000);
      assert.equal(DISK_TTL.ens, 24 * 60 * 60 * 1000);
      assert.equal(DISK_TTL.meta, undefined);
      assert.equal(DISK_TTL.img, undefined);
      assert.equal(DISK_TTL.site, undefined);

      await setDiskCache("rows", "page-1", JSON.stringify({ v: 2, signatures: [] }));
      await setDiskCache("meta", "imm-1", JSON.stringify({ data: "forever" }));
      assert.ok((await getDiskCache("rows", "page-1")) !== null);

      await new Promise((r) => setTimeout(r, 80));
      assert.equal(await getDiskCache("rows", "page-1"), null, "rows entry must expire after TTL");
      assert.ok((await getDiskCache("meta", "imm-1")) !== null, "immutable meta must not expire");
    `, { ROWS_DISK_TTL_MS: "60" });
  });

  test("maintains O(1) running totalSize accurately across inserts, overwrites, deletes, evictions, and restart", () => {
    const root = mkdtempSync(join(tmpdir(), "iq-size-track-"));
    const cacheDir = join(root, "cache");
    try {
      const env = { ...process.env, CACHE_DIR: cacheDir, MAX_CACHE_SIZE: "20KB", MAX_ROWS_CACHE_SIZE: "4KB" };
      const phase1 = Bun.spawnSync([process.execPath, "--eval", `
        import { strict as assert } from "node:assert";
        const { setDiskCache, deleteDiskCache } = await import("./src/cache/disk");
        const { getDb, getTotalSize } = await import("./src/cache/store");

        async function assertExact(label) {
          const db = await getDb();
          const sqlSum = db.query("SELECT COALESCE(SUM(size), 0) AS total FROM cache_entries").get().total;
          const tracked = await getTotalSize();
          assert.equal(tracked, sqlSum, label + ": tracked=" + tracked + " sql=" + sqlSum);
        }

        await assertExact("empty");
        await setDiskCache("meta", "k1", Buffer.alloc(1000, 1));
        await assertExact("insert 1KB");
        await setDiskCache("meta", "k1", Buffer.alloc(2500, 2));
        await assertExact("overwrite grow 2.5KB");
        await setDiskCache("meta", "k1", Buffer.alloc(600, 3));
        await assertExact("overwrite shrink 600B");
        await setDiskCache("img", "i1", Buffer.alloc(1500, 4));
        await assertExact("insert img");
        await deleteDiskCache("meta", "k1");
        await assertExact("delete k1");
        // Trigger rows pruning (> 4KB)
        for (let i = 0; i < 10; i++) {
          await setDiskCache("rows", "r" + i, Buffer.alloc(800, i));
        }
        await assertExact("after rows prune");
      `], { cwd: process.cwd(), env, stdout: "pipe", stderr: "pipe" });
      if (phase1.exitCode !== 0) {
        throw new Error(new TextDecoder().decode(phase1.stderr));
      }

      // Cold restart in a fresh process: verify getTotalSize initializes from existing SQLite state.
      const phase2 = Bun.spawnSync([process.execPath, "--eval", `
        import { strict as assert } from "node:assert";
        const { getDb, getTotalSize } = await import("./src/cache/store");
        const db = await getDb();
        const sqlSum = db.query("SELECT COALESCE(SUM(size), 0) AS total FROM cache_entries").get().total;
        const tracked = await getTotalSize();
        assert.ok(sqlSum > 1500);
        assert.equal(tracked, sqlSum);
      `], { cwd: process.cwd(), env, stdout: "pipe", stderr: "pipe" });
      if (phase2.exitCode !== 0) {
        throw new Error(new TextDecoder().decode(phase2.stderr));
      }
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  test("protects immutable meta/img/site entries from eviction by transient rows/sns/user floods", () => {
    runIsolated(`
      import { strict as assert } from "node:assert";
      const { getDiskCache, setDiskCache } = await import("./src/cache/disk");
      const { getDb, getTotalSize } = await import("./src/cache/store");

      // Write older immutable blobs first (total ~3.2 KB inside 6 KB global cap).
      await setDiskCache("meta", "imm-meta", Buffer.alloc(800, 1));
      await setDiskCache("img", "imm-img", Buffer.alloc(800, 2));
      await setDiskCache("site", "imm-site", Buffer.alloc(800, 3));
      await setDiskCache("site-file", "imm-file", Buffer.alloc(800, 4));

      // Backdate immutable last_accessed so naive global LRU would evict them first!
      const db = await getDb();
      db.run("UPDATE cache_entries SET last_accessed = 1000");

      // Flood transient rows (> 1 KB rows cap) and sns/user (> 6 KB total cap).
      for (let i = 0; i < 12; i++) {
        await setDiskCache("rows", "page-" + i, Buffer.alloc(300, i));
      }
      for (let i = 0; i < 12; i++) {
        await setDiskCache("sns", "domain-" + i, Buffer.alloc(400, i));
      }
      for (let i = 0; i < 8; i++) {
        await setDiskCache("user", "wallet-" + i, Buffer.alloc(400, i));
      }

      const rowsBytes = db.query(
        "SELECT COALESCE(SUM(size), 0) AS total FROM cache_entries WHERE type = 'rows'"
      ).get().total;
      assert.ok(rowsBytes <= 1024, "rows must stay within dedicated 1KB budget, got " + rowsBytes);
      assert.ok((await getTotalSize()) <= 6144, "total size must stay within 6KB budget");

      // Every single immutable blob must survive untouched despite older last_accessed!
      assert.ok((await getDiskCache("meta", "imm-meta")) !== null, "meta survived");
      assert.ok((await getDiskCache("img", "imm-img")) !== null, "img survived");
      assert.ok((await getDiskCache("site", "imm-site")) !== null, "site survived");
      assert.ok((await getDiskCache("site-file", "imm-file")) !== null, "site-file survived");

      // Finally, verify immutable entries DO prune cleanly when immutable entries alone exceed MAX_CACHE_SIZE.
      for (let i = 0; i < 6; i++) {
        await setDiskCache("meta", "extra-imm-" + i, Buffer.alloc(1000, i));
      }
      assert.ok((await getTotalSize()) <= 6144, "immutable overflow still enforces MAX_CACHE_SIZE");
    `, { MAX_CACHE_SIZE: "6KB", MAX_ROWS_CACHE_SIZE: "1KB" });
  });
});
