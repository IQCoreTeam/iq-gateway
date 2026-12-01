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

function runIsolatedWithDir(cacheDir: string, script: string, env: Record<string, string> = {}) {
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
  return { stdout, stderr };
}

describe("Compact /rows disk cache, TTL, O(1) store tracking, eviction protection, and per-limit consistency", () => {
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

      const hash = (...parts) => createHash("sha256").update(parts.join(":")).digest("hex").slice(0, 24);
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

      // Wait for serialized head-page pruning and paginated compact disk writes to settle:
      // limit=20 supersedes limit=5 and limit=10 on disk, leaving 1 head ref + 1 head-state + 2 paginated refs = 4.
      const db = await getDb();
      const head20Key = hash(pda, "20", "");
      const page2Key = hash(pda, "5", sigs[9]);
      for (let i = 0; i < 60; i++) {
        const has20 = (await getDiskCache("rows", head20Key)) !== null;
        const hasP2 = (await getDiskCache("rows", page2Key)) !== null;
        const cnt = db.query("SELECT COUNT(*) AS n FROM cache_entries WHERE type = 'rows'").get().n;
        if (has20 && hasP2 && cnt === 4) break;
        await new Promise((r) => setTimeout(r, 10));
      }

      const rowsStats = db.query(
        "SELECT COUNT(*) AS n, COALESCE(SUM(size), 0) AS bytes FROM cache_entries WHERE type = 'rows'"
      ).get();
      const metaStats = db.query(
        "SELECT COUNT(*) AS n, COALESCE(SUM(size), 0) AS bytes FROM cache_entries WHERE type = 'meta'"
      ).get();

      assert.equal(rowsStats.n, 4);
      // 5 pages of 5+10+20+10+5 = 50 duplicated 64KB rows would have been >3.2 MB.
      // As compact v2 signature refs with superseded head pruning, all rows files together stay well under 10 KB.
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
      const rowKey = hash("row", sigs[0]);
      await deleteDiskCache("meta", rowKey);
      const recovered = await tableRouter.request("/" + pda + "/rows?limit=20");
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
      const { DISK_TTL, getDiskCache, setDiskCache, diskCachePath } = await import("./src/cache/disk");

      assert.equal(DISK_TTL.user, 2 * 60 * 1000);
      assert.equal(DISK_TTL.rows, 60);
      assert.equal(DISK_TTL.sns, 24 * 60 * 60 * 1000);
      assert.equal(DISK_TTL.ens, 24 * 60 * 60 * 1000);
      assert.equal(DISK_TTL.meta, undefined);
      assert.equal(DISK_TTL.img, undefined);
      assert.equal(DISK_TTL.media, undefined);
      assert.equal(DISK_TTL.site, undefined);

      await setDiskCache("rows", "page-1", JSON.stringify({ v: 2, signatures: [] }));
      await setDiskCache("meta", "imm-1", JSON.stringify({ data: "forever" }));
      await setDiskCache("media", "vid-1", "data:video/mp4;base64,AQIDBA==");
      assert.ok((await getDiskCache("rows", "page-1")) !== null);
      assert.ok((await diskCachePath("media", "vid-1")) !== null);

      await new Promise((r) => setTimeout(r, 80));
      assert.equal(await getDiskCache("rows", "page-1"), null, "rows entry must expire after TTL");
      assert.ok((await getDiskCache("meta", "imm-1")) !== null, "immutable meta must not expire");
      assert.ok((await diskCachePath("media", "vid-1")) !== null, "immutable media path must remain valid");
    `, { ROWS_DISK_TTL_MS: "60" });
  });

  test("maintains O(1) totalSize, entryCount, FTS5 rowid index, and diskCachePath across writes, evictions, and restart", () => {
    const root = mkdtempSync(join(tmpdir(), "iq-size-track-"));
    const cacheDir = join(root, "cache");
    try {
      const env = { MAX_CACHE_SIZE: "20KB", MAX_ROWS_CACHE_SIZE: "4KB" };
      runIsolatedWithDir(cacheDir, `
        import { strict as assert } from "node:assert";
        const { setDiskCache, deleteDiskCache, diskCachePath } = await import("./src/cache/disk");
        const { getDb, getTotalSize, getStats } = await import("./src/cache/store");

        async function assertExact(label) {
          const db = await getDb();
          const row = db.query("SELECT COUNT(*) AS count, COALESCE(SUM(size), 0) AS total FROM cache_entries").get();
          const ftsCount = db.query("SELECT COUNT(*) AS count FROM cache_entries_fts").get().count;
          const trackedSize = await getTotalSize();
          const stats = await getStats();
          assert.equal(trackedSize, row.total, label + ": size tracked=" + trackedSize + " sql=" + row.total);
          assert.equal(stats.totalSize, row.total, label + ": stats.totalSize");
          assert.equal(stats.entryCount, row.count, label + ": entryCount tracked=" + stats.entryCount + " sql=" + row.count);
          assert.equal(ftsCount, row.count, label + ": ftsCount=" + ftsCount + " sql=" + row.count);
        }

        await assertExact("empty");
        await setDiskCache("meta", "alpha-key-1", Buffer.alloc(1000, 1));
        await assertExact("insert 1KB");
        await setDiskCache("meta", "alpha-key-1", Buffer.alloc(2500, 2));
        await assertExact("overwrite grow 2.5KB");
        await setDiskCache("meta", "alpha-key-1", Buffer.alloc(600, 3));
        await assertExact("overwrite shrink 600B");
        await setDiskCache("img", "img-key-1", Buffer.alloc(1500, 4));
        await setDiskCache("media", "media-key-1", "data:video/mp4;base64,AQIDBA==");
        await assertExact("insert img and media");

        // Verify diskCachePath resolves media cleanly and throttled touch skips hot writes.
        const db = await getDb();
        const beforeTouch = db.query("SELECT last_accessed FROM cache_entries WHERE key = 'media:media-key-1'").get().last_accessed;
        const mediaPath = await diskCachePath("media", "media-key-1");
        assert.ok(mediaPath && mediaPath.endsWith(".json"), "diskCachePath must return stored media path");
        const afterHotRead = db.query("SELECT last_accessed FROM cache_entries WHERE key = 'media:media-key-1'").get().last_accessed;
        assert.equal(afterHotRead, beforeTouch, "hot read within touch window must stay read-only");

        // Backdate last_accessed past the 60s touch interval and verify read updates it.
        db.run("UPDATE cache_entries SET last_accessed = 1000 WHERE key = 'media:media-key-1'");
        assert.ok((await diskCachePath("media", "media-key-1")) !== null);
        const afterColdRead = db.query("SELECT last_accessed FROM cache_entries WHERE key = 'media:media-key-1'").get().last_accessed;
        assert.ok(afterColdRead > 1000, "cold read past touch interval must update last_accessed");

        // Verify FTS5 trigram search stays synced via rowid without full scans.
        const hits = db.query("SELECT key FROM cache_entries_fts WHERE key MATCH '\\"alpha-key-1\\"'").all();
        assert.equal(hits.length, 1);

        await deleteDiskCache("meta", "alpha-key-1");
        await assertExact("delete alpha-key-1");
        const afterDeleteHits = db.query("SELECT key FROM cache_entries_fts WHERE key MATCH '\\"alpha-key-1\\"'").all();
        assert.equal(afterDeleteHits.length, 0);

        // Trigger rows pruning (> 4KB)
        for (let i = 0; i < 10; i++) {
          await setDiskCache("rows", "row-page-" + i, Buffer.alloc(800, i));
        }
        await assertExact("after rows prune");
      `, env);

      // Cold restart in a fresh process: verify getTotalSize and entryCount initialize from SQLite.
      runIsolatedWithDir(cacheDir, `
        import { strict as assert } from "node:assert";
        const { getDb, getTotalSize, getStats } = await import("./src/cache/store");
        const db = await getDb();
        const row = db.query("SELECT COUNT(*) AS count, COALESCE(SUM(size), 0) AS total FROM cache_entries").get();
        const stats = await getStats();
        assert.ok(row.total > 1500);
        assert.equal(await getTotalSize(), row.total);
        assert.equal(stats.entryCount, row.count);
      `, env);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  test("protects immutable meta/img/media/site entries from eviction by transient rows/sns/user floods", () => {
    runIsolated(`
      import { strict as assert } from "node:assert";
      const { getDiskCache, setDiskCache, diskCachePath } = await import("./src/cache/disk");
      const { getDb, getTotalSize } = await import("./src/cache/store");

      // Write older immutable blobs first (total ~4.0 KB inside 6 KB global cap).
      await setDiskCache("meta", "imm-meta", Buffer.alloc(800, 1));
      await setDiskCache("img", "imm-img", Buffer.alloc(800, 2));
      await setDiskCache("media", "imm-media", Buffer.alloc(800, 3));
      await setDiskCache("site", "imm-site", Buffer.alloc(800, 4));
      await setDiskCache("site-file", "imm-file", Buffer.alloc(800, 5));

      // Backdate immutable last_accessed so naive global LRU would evict them first.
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

      // Every single immutable blob must survive untouched despite older last_accessed.
      assert.ok((await getDiskCache("meta", "imm-meta")) !== null, "meta survived");
      assert.ok((await getDiskCache("img", "imm-img")) !== null, "img survived");
      assert.ok((await diskCachePath("media", "imm-media")) !== null, "media survived");
      assert.ok((await getDiskCache("site", "imm-site")) !== null, "site survived");
      assert.ok((await getDiskCache("site-file", "imm-file")) !== null, "site-file survived");

      // Finally, verify immutable entries still prune cleanly when immutable entries alone exceed MAX_CACHE_SIZE.
      for (let i = 0; i < 6; i++) {
        await setDiskCache("meta", "extra-imm-" + i, Buffer.alloc(1000, i));
      }
      assert.ok((await getTotalSize()) <= 6144, "immutable overflow still enforces MAX_CACHE_SIZE");
    `, { MAX_CACHE_SIZE: "6KB", MAX_ROWS_CACHE_SIZE: "1KB" });
  });

  test("keeps /rows?limit=24 and /rows?limit=50 consistent across writes, /notify, refresh, legacy disk entries, and restarts", () => {
    const root = mkdtempSync(join(tmpdir(), "iq-limit-sync-"));
    const cacheDir = join(root, "cache");
    const pda = "7xKXtg2CW87d97TXJSDpbD5jBkheTqA83TZRuJosgAsU";
    try {
      // Phase 1: Reproduce the exact iq6900#22 scenario in-process and on disk.
      runIsolatedWithDir(cacheDir, `
        import { strict as assert } from "node:assert";
        import { mock } from "bun:test";
        import { createHash } from "node:crypto";

        const pda = ${JSON.stringify(pda)};
        const makeSig = (n) => "vid-" + String(n).padStart(2, "0") + "-" + "1".repeat(80);
        const makeRow = (n) => ({ __txSignature: makeSig(n), title: "video-" + n });

        let sigs = Array.from({ length: 14 }, (_, i) => makeSig(14 - i));
        let rowsBySig = new Map(Array.from({ length: 14 }, (_, i) => [makeSig(i + 1), makeRow(i + 1)]));
        let metaTs = 1;
        let sigFetches = 0;

        const solanaChain = await import("./src/chain/solana");
        mock.module("./src/chain/solana", () => ({
          ...solanaChain,
          fetchRecentSignatures: async (_pda, limit = 50, before) => {
            sigFetches++;
            const start = before ? sigs.indexOf(before) + 1 : 0;
            return sigs.slice(start, start + limit);
          },
          readMultipleRows: async (requested) => new Map(requested.map((s) => [s, rowsBySig.get(s) ?? null])),
          readSingleRow: async (sig) => rowsBySig.get(sig) ?? null,
          getTableMetaCached: async () => ({ name: "soltube", columns: [], idCol: "id", lastTimestamp: metaTs, gate: null }),
        }));

        const { tableRouter, rowsCache, lastRefresh } = await import("./src/routes/table");
        const { getDiskCache, setDiskCache } = await import("./src/cache");
        const { getDb } = await import("./src/cache/store");
        const hash = (...parts) => createHash("sha256").update(parts.join(":")).digest("hex").slice(0, 24);

        // 1. Warm limit=50 when table has 14 videos.
        const r50Initial = await (await tableRouter.request("/" + pda + "/rows?limit=50")).json();
        assert.equal(r50Initial.count, 14);
        assert.equal(r50Initial.nextCursor, null);
        for (let i = 0; i < 40; i++) {
          if (await getDiskCache("rows", hash(pda, "50", ""))) break;
          await new Promise((r) => setTimeout(r, 10));
        }

        // 2. Also seed a simulated pre-upgrade legacy disk entry for limit=100 backdated in the past.
        const legacy100Key = hash(pda, "100", "");
        await setDiskCache("rows", legacy100Key, JSON.stringify({
          tablePda: pda,
          rows: sigs.map((s) => rowsBySig.get(s)),
          count: 14,
          limit: 100,
          before: null,
          nextCursor: null,
        }));
        const db = await getDb();
        db.run("UPDATE cache_entries SET created_at = 1000 WHERE key = ?", ["rows:" + legacy100Key]);

        // 3. 7 new videos land on chain (21 total, no /notify). Memory expires.
        for (let n = 15; n <= 21; n++) rowsBySig.set(makeSig(n), makeRow(n));
        sigs = Array.from({ length: 21 }, (_, i) => makeSig(21 - i));
        metaTs = 2;
        rowsCache.clear();
        lastRefresh.clear();

        // 4. Client reads limit=24 -> fetches 21 videos (exhausted, nextCursor=null).
        const r24 = await (await tableRouter.request("/" + pda + "/rows?limit=24")).json();
        assert.equal(r24.count, 21);
        assert.equal(r24.nextCursor, null);

        // Wait for limit=24 disk persistence and stale limit=50 disk pruning.
        for (let i = 0; i < 40; i++) {
          const has24 = (await getDiskCache("rows", hash(pda, "24", ""))) !== null;
          const has50 = (await getDiskCache("rows", hash(pda, "50", ""))) !== null;
          if (has24 && !has50) break;
          await new Promise((r) => setTimeout(r, 10));
        }
        assert.equal(await getDiskCache("rows", hash(pda, "50", "")), null, "stale limit=50 disk page must be pruned");

        // 5. Client reads limit=50 right after -> reuses exhausted limit=24 head with 0 RPC and gets 21 videos!
        const fetchesBefore50 = sigFetches;
        const r50 = await (await tableRouter.request("/" + pda + "/rows?limit=50")).json();
        assert.equal(r50.cached, true);
        assert.equal(r50.count, 21);
        assert.equal(r50.limit, 50);
        assert.equal(sigFetches, fetchesBefore50, "limit=50 should reuse exhausted limit=24 head without RPC");

        // 6. POST /notify with video #22 updates BOTH limit=24 and limit=50 immediately.
        rowsBySig.set(makeSig(22), makeRow(22));
        sigs = [makeSig(22), ...sigs];
        metaTs = 3;
        const notifyRes = await tableRouter.request("/" + pda + "/notify", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ txSignature: makeSig(22) }),
        });
        assert.equal(notifyRes.status, 200);
        const r24AfterNotify = await (await tableRouter.request("/" + pda + "/rows?limit=24")).json();
        const r50AfterNotify = await (await tableRouter.request("/" + pda + "/rows?limit=50")).json();
        assert.equal(r24AfterNotify.count, 22);
        assert.equal(r50AfterNotify.count, 22);
        assert.equal(r24AfterNotify.rows[0].__txSignature, makeSig(22));
        assert.equal(r50AfterNotify.rows[0].__txSignature, makeSig(22));

        // 7. backgroundRefresh on limit=24 discovering video #23 updates limit=50 too.
        rowsBySig.set(makeSig(23), makeRow(23));
        sigs = [makeSig(23), ...sigs];
        metaTs = 4;
        lastRefresh.clear();
        await tableRouter.request("/" + pda + "/rows?limit=24");
        for (let i = 0; i < 40; i++) {
          const check = await (await tableRouter.request("/" + pda + "/rows?limit=50")).json();
          if (check.count === 23) break;
          await new Promise((r) => setTimeout(r, 10));
        }
        const r24AfterBg = await (await tableRouter.request("/" + pda + "/rows?limit=24")).json();
        const r50AfterBg = await (await tableRouter.request("/" + pda + "/rows?limit=50")).json();
        assert.equal(r24AfterBg.count, 23);
        assert.equal(r50AfterBg.count, 23);

        // Wait for disk persistence of limit=24 (23 videos) before cold restart phase.
        for (let i = 0; i < 40; i++) {
          const disk24 = (await getDiskCache("rows", hash(pda, "24", "")))?.toString("utf8") ?? "";
          if (disk24.includes(makeSig(23))) break;
          await new Promise((r) => setTimeout(r, 10));
        }

        // 8. Row-unavailable /notify invalidates custom limit=24 as well as limit=50 in memory.
        await tableRouter.request("/" + pda + "/notify", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ txSignature: "unindexed-missing-sig" }),
        });
        assert.equal(rowsCache.get(hash(pda, "24", "")), null, "limit=24 must be invalidated on row-less notify");
        assert.equal(rowsCache.get(hash(pda, "50", "")), null, "limit=50 must be invalidated on row-less notify");
        process.exit(0);
      `);

      // Phase 2: Full cold process restart with persisted cacheDir!
      // Verify:
      //  - /notify with empty memory still finds non-default limit=24 via persisted head-state and prepends #24.
      //  - Backdated pre-upgrade legacy limit=100 disk entry (14 videos) is rejected as stale, never served!
      //  - Slicing limit=50 (30 videos) down to limit=24 returns 24 videos with exact nextCursor and 0 RPC.
      runIsolatedWithDir(cacheDir, `
        import { strict as assert } from "node:assert";
        import { mock } from "bun:test";

        const pda = ${JSON.stringify(pda)};
        const makeSig = (n) => "vid-" + String(n).padStart(2, "0") + "-" + "1".repeat(80);
        const makeRow = (n) => ({ __txSignature: makeSig(n), title: "video-" + n });

        let sigs = Array.from({ length: 24 }, (_, i) => makeSig(24 - i));
        let rowsBySig = new Map(Array.from({ length: 24 }, (_, i) => [makeSig(i + 1), makeRow(i + 1)]));
        let sigFetches = 0;

        const solanaChain = await import("./src/chain/solana");
        mock.module("./src/chain/solana", () => ({
          ...solanaChain,
          fetchRecentSignatures: async (_pda, limit = 50, before) => {
            sigFetches++;
            const start = before ? sigs.indexOf(before) + 1 : 0;
            return sigs.slice(start, start + limit);
          },
          readMultipleRows: async (requested) => new Map(requested.map((s) => [s, rowsBySig.get(s) ?? null])),
          readSingleRow: async (sig) => rowsBySig.get(sig) ?? null,
          getTableMetaCached: async () => ({ name: "soltube", columns: [], idCol: "id", lastTimestamp: 5, gate: null }),
        }));

        const { tableRouter, rowsCache } = await import("./src/routes/table");

        // 1. After restart (empty memory), /notify discovers disk-persisted limit=24 and prepends #24.
        const notifyRes = await tableRouter.request("/" + pda + "/notify", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ txSignature: makeSig(24) }),
        });
        assert.equal(notifyRes.status, 200);
        const r24 = await (await tableRouter.request("/" + pda + "/rows?limit=24")).json();
        assert.equal(r24.cached, true);
        assert.equal(r24.count, 24);
        assert.equal(r24.rows[0].__txSignature, makeSig(24));

        // 2. Wipe memory and request limit=100: must reject the backdated legacy 14-video disk entry!
        rowsCache.clear();
        const r100 = await (await tableRouter.request("/" + pda + "/rows?limit=100")).json();
        assert.equal(r100.cached, false);
        assert.equal(r100.count, 24);

        // 3. Grow table to 30 videos. Fetch limit=50, then slice limit=24 with 0 RPC and exact nextCursor.
        for (let n = 25; n <= 30; n++) rowsBySig.set(makeSig(n), makeRow(n));
        sigs = Array.from({ length: 30 }, (_, i) => makeSig(30 - i));
        const r50Fresh = await (await tableRouter.request("/" + pda + "/rows?limit=50&fresh=true")).json();
        assert.equal(r50Fresh.count, 30);
        assert.equal(r50Fresh.nextCursor, null);

        const fetchesBeforeSlice = sigFetches;
        const r24Sliced = await (await tableRouter.request("/" + pda + "/rows?limit=24")).json();
        assert.equal(r24Sliced.cached, true);
        assert.equal(r24Sliced.count, 24);
        assert.equal(r24Sliced.rows[0].__txSignature, makeSig(30));
        assert.equal(r24Sliced.nextCursor, makeSig(7), "nextCursor must point to the 24th visible row");
        assert.equal(sigFetches, fetchesBeforeSlice, "limit=24 must slice covering limit=50 without RPC");

        // 4. Verify non-exhausted limit=24 invalidates stale limit=50 when table grows beyond 24 rows.
        for (let n = 31; n <= 32; n++) rowsBySig.set(makeSig(n), makeRow(n));
        sigs = Array.from({ length: 32 }, (_, i) => makeSig(32 - i));
        const r24New = await (await tableRouter.request("/" + pda + "/rows?limit=24&fresh=true")).json();
        assert.equal(r24New.count, 24);
        assert.equal(r24New.rows[0].__txSignature, makeSig(32));
        assert.equal(r24New.nextCursor, makeSig(9));

        const r50AfterGrowth = await (await tableRouter.request("/" + pda + "/rows?limit=50")).json();
        assert.equal(r50AfterGrowth.count, 32, "stale limit=50 (30 rows) must be invalidated and refetched to 32 rows");
        assert.equal(r50AfterGrowth.rows[0].__txSignature, makeSig(32));
        process.exit(0);
      `);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });
});
