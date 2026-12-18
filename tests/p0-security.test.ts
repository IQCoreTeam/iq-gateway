import { afterEach, describe, expect, spyOn, test } from "bun:test";
import { Database } from "bun:sqlite";
import { Hono } from "hono";
import { Interface, JsonRpcProvider, id as keccakId } from "ethers";
import { existsSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import iqlabs from "@iqlabs-official/ethereum-sdk";

import { CACHE_DIR } from "./helpers/cache-fixture";
import { imageCache, TTL } from "../src/cache";
import { listIndexedRows } from "../src/cache/row-index";
import { createEvmReader, detectImageType as evmDetectImageType, generateETag as evmGenerateETag } from "../src/chain/evm/reader";
import { tableRouter as evmTableRouter } from "../src/routes/evm/table";
import { viewRouter as evmViewRouter } from "../src/routes/evm/view";
import { imgRouter as evmImgRouter } from "../src/routes/evm/img";
import { tableRouter as solTableRouter } from "../src/routes/table";
import { cacheRouter as solCacheRouter } from "../src/routes/cache-snapshot";
import { cacheRouter as evmCacheRouter } from "../src/routes/evm/cache-snapshot";
import type { EvmEnv, EvmWrapper } from "../src/chain/wrappers";

const abi = new Interface(iqlabs.contract.CODEIN_ABI);
const restoreFns: Array<() => void> = [];
const originalAdminToken = process.env.ADMIN_TOKEN;

afterEach(() => {
  for (const fn of restoreFns.splice(0).reverse()) fn();
  if (originalAdminToken === undefined) delete process.env.ADMIN_TOKEN;
  else process.env.ADMIN_TOKEN = originalAdminToken;
});

function listSnapshotTmpDirs(): string[] {
  const tmpDirs = readdirSync("/tmp")
    .filter((name) => name.startsWith("cache-snapshot-"))
    .map((name) => `/tmp/${name}`);
  const backupDir = join(CACHE_DIR, "backups");
  const backupStageDirs = existsSync(backupDir)
    ? readdirSync(backupDir)
        .filter((name) => name.startsWith(".snapshot-stage-") || name.startsWith(".backup-stage-") || name.startsWith(".stage-"))
        .map((name) => join(backupDir, name))
    : [];
  return [...tmpDirs, ...backupStageDirs];
}

function seedCacheDb(dir: string): void {
  const db = new Database(join(dir, "cache.db"));
  try {
    db.run("PRAGMA journal_mode = WAL");
    db.run(`
      CREATE TABLE IF NOT EXISTS cache_entries (
        key TEXT PRIMARY KEY,
        type TEXT NOT NULL,
        path TEXT NOT NULL,
        size INTEGER NOT NULL,
        created_at INTEGER NOT NULL,
        last_accessed INTEGER NOT NULL
      )
    `);
    const now = Date.now();
    db.run(
      "INSERT OR REPLACE INTO cache_entries (key, type, path, size, created_at, last_accessed) VALUES (?, ?, ?, ?, ?, ?)",
      ["meta:p0-snap-test", "meta", join(dir, "meta", "sample.json"), 12, now, now],
    );
  } finally {
    db.close();
  }
}

describe("P0 #1: /cache/snapshot auth, single-flight, cleanup, and no WAL fallback", () => {
  for (const [label, router] of [
    ["solana", solCacheRouter],
    ["evm", evmCacheRouter],
  ] as const) {
    test(`${label}: fails closed with 403 when ADMIN_TOKEN is unset or invalid`, async () => {
      delete process.env.ADMIN_TOKEN;
      expect((await router.request("/snapshot")).status).toBe(403);
      expect((await router.request("/snapshot", { headers: { Authorization: "Bearer anything" } })).status).toBe(403);

      process.env.ADMIN_TOKEN = "super-secret-token";
      expect((await router.request("/snapshot")).status).toBe(403);
      expect((await router.request("/snapshot", { headers: { Authorization: "Bearer wrong" } })).status).toBe(403);
      expect((await router.request("/snapshot", { headers: { Authorization: "Bearer super-secret-tokeX" } })).status).toBe(403);
    });

    test(`${label}: enforces single-flight guard, cleans up /tmp on completion and abort`, async () => {
      seedCacheDb(CACHE_DIR);
      process.env.ADMIN_TOKEN = "snap-token-123";
      const beforeTmp = new Set(listSnapshotTmpDirs());

      const first = await router.request("/snapshot", {
        headers: { Authorization: "Bearer snap-token-123" },
      });
      expect(first.status).toBe(200);
      expect(first.headers.get("content-type")).toBe("application/gzip");

      // Second concurrent snapshot while first stream is open must be rejected.
      const concurrent = await router.request("/snapshot", {
        headers: { Authorization: "Bearer snap-token-123" },
      });
      expect(concurrent.status).toBe(429);

      // Cancel stream mid-flight and confirm stage dir + lock are released.
      await first.body?.cancel();
      const afterCancelTmp = listSnapshotTmpDirs().filter((d) => !beforeTmp.has(d));
      expect(afterCancelTmp).toEqual([]);

      // Normal full stream succeeds and returns gzip bytes with zero /tmp leftovers.
      const second = await router.request("/snapshot", {
        headers: { Authorization: "Bearer snap-token-123" },
      });
      expect(second.status).toBe(200);
      const bytes = new Uint8Array(await second.arrayBuffer());
      expect(bytes.length).toBeGreaterThan(20);
      expect(bytes[0]).toBe(0x1f);
      expect(bytes[1]).toBe(0x8b);
      const afterCompleteTmp = listSnapshotTmpDirs().filter((d) => !beforeTmp.has(d));
      expect(afterCompleteTmp).toEqual([]);

      // Aborted request signal mid-stream cleans up /tmp and releases single-flight lock.
      const abortCtrl = new AbortController();
      const aborted = await router.request(
        new Request("http://localhost/snapshot", {
          headers: { Authorization: "Bearer snap-token-123" },
          signal: abortCtrl.signal,
        }),
      );
      expect(aborted.status).toBe(200);
      abortCtrl.abort();
      await aborted.body?.cancel().catch(() => {});
      await Bun.sleep(25);
      const afterAbortTmp = listSnapshotTmpDirs().filter((d) => !beforeTmp.has(d));
      expect(afterAbortTmp).toEqual([]);
      const recovered = await router.request("/snapshot", {
        headers: { Authorization: "Bearer snap-token-123" },
      });
      expect(recovered.status).toBe(200);
      await recovered.arrayBuffer();

      // Pre-aborted AbortSignal (never reading/canceling body) must not leak /tmp or lock single-flight.
      const preAbortedCtrl = new AbortController();
      preAbortedCtrl.abort();
      const preAbortedRes = await router.request(
        new Request("http://localhost/snapshot", {
          headers: { Authorization: "Bearer snap-token-123" },
          signal: preAbortedCtrl.signal,
        }),
      );
      expect(preAbortedRes.status).toBe(499);
      expect(listSnapshotTmpDirs().filter((d) => !beforeTmp.has(d))).toEqual([]);
      const afterPreAbort = await router.request("/snapshot", {
        headers: { Authorization: "Bearer snap-token-123" },
      });
      expect(afterPreAbort.status).toBe(200);
      await afterPreAbort.arrayBuffer();

      // Abort during buildSnapshotStage (before stream handoff, never touching body) must also clean up.
      const midBuildCtrl = new AbortController();
      const midBuildPromise = router.request(
        new Request("http://localhost/snapshot", {
          headers: { Authorization: "Bearer snap-token-123" },
          signal: midBuildCtrl.signal,
        }),
      );
      setTimeout(() => midBuildCtrl.abort(), 1);
      const midBuildRes = await midBuildPromise;
      expect([200, 499]).toContain(midBuildRes.status);
      await Bun.sleep(50);
      expect(listSnapshotTmpDirs().filter((d) => !beforeTmp.has(d))).toEqual([]);
      const afterMidBuild = await router.request("/snapshot", {
        headers: { Authorization: "Bearer snap-token-123" },
      });
      expect(afterMidBuild.status).toBe(200);
      await afterMidBuild.arrayBuffer();

      // GET /info succeeds and closes its readonly DB handle cleanly.
      const infoRes = await router.request("/info");
      expect(infoRes.status).toBe(200);
      expect((await infoRes.json()).entries).toBeGreaterThanOrEqual(1);
    });
  }

  test("returns 503 and cleans up stage when VACUUM INTO fails (no raw cp fallback)", () => {
    const dir = mkdtempSync(join(tmpdir(), "iq-p0-corrupt-cache-"));
    try {
      // Non-SQLite file causes VACUUM INTO to fail deterministically.
      writeFileSync(join(dir, "cache.db"), "not-a-valid-sqlite-database");
      const result = Bun.spawnSync(
        [
          process.execPath,
          "--eval",
          `
          import { strict as assert } from "node:assert";
          import { existsSync, readdirSync } from "node:fs";
          import { join } from "node:path";
          process.env.CACHE_DIR = ${JSON.stringify(dir)};
          process.env.ADMIN_TOKEN = "corrupt-test-token";
          const backupDir = join(${JSON.stringify(dir)}, "backups");
          const before = new Set(readdirSync("/tmp").filter((n) => n.startsWith("cache-snapshot-")));
          const { cacheRouter: solRouter } = await import("./src/routes/cache-snapshot");
          const { cacheRouter: evmRouter } = await import("./src/routes/evm/cache-snapshot");
          for (const router of [solRouter, evmRouter]) {
            const res = await router.request("/snapshot", {
              headers: { Authorization: "Bearer corrupt-test-token" },
            });
            assert.equal(res.status, 503);
            const leakedTmp = readdirSync("/tmp").filter((n) => n.startsWith("cache-snapshot-") && !before.has(n));
            const leakedBackupStage = existsSync(backupDir)
              ? readdirSync(backupDir).filter((n) => n.startsWith(".snapshot-stage-") || n.startsWith(".backup-stage-") || n.startsWith(".stage-"))
              : [];
            assert.deepEqual([...leakedTmp, ...leakedBackupStage], []);
          }
          process.exit(0);
          `,
        ],
        { cwd: process.cwd(), stdout: "pipe", stderr: "pipe", timeout: 10_000 },
      );
      expect(new TextDecoder().decode(result.stderr)).not.toContain("AssertionError");
      expect(result.exitCode).toBe(0);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("P0 #2: Gateway-origin XSS (X-Forwarded-Proto allowlist + SVG CSP sandbox)", () => {
  test("Solana /view sanitizes X-Forwarded-Proto and Host, and /img sandboxes SVG", () => {
    // Run in an isolated process so other test files' solana module mocks do not override detectImageType.
    const result = Bun.spawnSync(
      [
        process.execPath,
        "--eval",
        `
        import { strict as assert } from "node:assert";
        import { mkdtempSync, rmSync } from "node:fs";
        import { tmpdir } from "node:os";
        import { join } from "node:path";
        const dir = mkdtempSync(join(tmpdir(), "iq-p0-xss-"));
        process.env.CACHE_DIR = dir;
        try {
          const { viewRouter } = await import("./src/routes/view");
          const { imgRouter } = await import("./src/routes/img");
          const { imageCache, TTL } = await import("./src/cache");

          const sig = "2".repeat(88);
          imageCache.set("view:" + sig, Buffer.from("hello world"), TTL.IMAGE);

          const xssRes = await viewRouter.request("/" + sig, {
            headers: {
              "X-Forwarded-Proto": 'https"><script>alert(1)</script><meta x="',
              Host: 'evil.example"><script>alert(2)</script>',
            },
          });
          assert.equal(xssRes.status, 200);
          const html = await xssRes.text();
          assert.equal(html.includes("<script>alert(1)</script>"), false);
          assert.equal(html.includes("<script>alert(2)</script>"), false);
          assert.equal(html.includes("https://gateway.iqlabs.dev/render/" + sig), true);

          const httpRes = await viewRouter.request("/" + sig, {
            headers: { "X-Forwarded-Proto": "http", Host: "local.test:3000" },
          });
          assert.equal(httpRes.status, 200);
          assert.equal((await httpRes.text()).includes("http://local.test:3000/render/" + sig), true);

          const jsProtoRes = await viewRouter.request("/" + sig, {
            headers: { "X-Forwarded-Proto": "javascript", Host: "local.test:3000" },
          });
          assert.equal((await jsProtoRes.text()).includes("https://local.test:3000/render/" + sig), true);

          const svgSig = "3".repeat(88);
          const svg = Buffer.from('<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>');
          imageCache.set("img:" + svgSig, svg, TTL.IMAGE);
          const svgRes = await imgRouter.request("/" + svgSig);
          assert.equal(svgRes.status, 200);
          assert.equal(svgRes.headers.get("content-type"), "image/svg+xml");
          assert.equal(svgRes.headers.get("content-security-policy"), "default-src 'none'; sandbox");
          assert.equal(svgRes.headers.get("x-content-type-options"), "nosniff");
        } finally {
          rmSync(dir, { recursive: true, force: true });
        }
        process.exit(0);
        `,
      ],
      { cwd: process.cwd(), stdout: "pipe", stderr: "pipe", timeout: 10_000 },
    );
    expect(new TextDecoder().decode(result.stderr)).not.toContain("AssertionError");
    expect(result.exitCode).toBe(0);
  });

  test("EVM /view sanitizes X-Forwarded-Proto and Host, and EVM /img sandboxes SVG", async () => {
    const app = new Hono<EvmEnv>();
    const fakeChain = {
      detectImageType: evmDetectImageType,
      generateETag: evmGenerateETag,
    } as unknown as EvmWrapper;
    app.use("*", async (c, next) => {
      c.set("chain", fakeChain);
      c.set("network", "sepolia");
      await next();
    });
    app.route("/view", evmViewRouter);
    app.route("/img", evmImgRouter);

    const txHash = "0x" + "11".repeat(32);
    imageCache.set(`sepolia:view:${txHash}`, Buffer.from("hello evm"), TTL.IMAGE);

    const xssRes = await app.request(`/view/${txHash}`, {
      headers: {
        "X-Forwarded-Proto": 'https"><script>alert(1)</script><meta x="',
        Host: 'bad.host"><script>alert(2)</script>',
      },
    });
    expect(xssRes.status).toBe(200);
    const html = await xssRes.text();
    expect(html).not.toContain("<script>alert(1)</script>");
    expect(html).not.toContain("<script>alert(2)</script>");
    expect(html).toContain(`https://localhost:3000/render/${txHash}`);

    const httpRes = await app.request(`/view/${txHash}`, {
      headers: { "X-Forwarded-Proto": "HTTP", Host: "evm.example:8080" },
    });
    expect(await httpRes.text()).toContain(`http://evm.example:8080/render/${txHash}`);

    const svgHash = "0x" + "22".repeat(32);
    const svg = Buffer.from('<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>');
    imageCache.set(`sepolia:img:${svgHash}`, svg, TTL.IMAGE);

    const svgRes = await app.request(`/img/${svgHash}`);
    expect(svgRes.status).toBe(200);
    expect(svgRes.headers.get("content-type")).toBe("image/svg+xml");
    expect(svgRes.headers.get("content-security-policy")).toBe("default-src 'none'; sandbox");
    expect(svgRes.headers.get("x-content-type-options")).toBe("nosniff");
  });
});

describe("P0 #3: 64 KiB cap on POST /table/*/notify (Content-Length and chunked)", () => {
  const solPda = "11111111111111111111111111111111";

  function buildEvmTableApp(chain: EvmWrapper) {
    const app = new Hono<EvmEnv>();
    app.use("*", async (c, next) => {
      c.set("chain", chain);
      c.set("network", "sepolia");
      await next();
    });
    app.route("/table", evmTableRouter);
    return app;
  }

  test("Solana /notify rejects >64 KiB via Content-Length and chunked stream with 413", async () => {
    const oversizedPayload = JSON.stringify({ txSignature: "a".repeat(88), pad: "x".repeat(70_000) });
    const clRes = await solTableRouter.request(`/${solPda}/notify`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        "Content-Length": String(Buffer.byteLength(oversizedPayload)),
      },
      body: oversizedPayload,
    });
    expect(clRes.status).toBe(413);

    let chunksEmitted = 0;
    const chunkedStream = new ReadableStream<Uint8Array>({
      pull(controller) {
        chunksEmitted++;
        controller.enqueue(new Uint8Array(16_384).fill(0x61));
        if (chunksEmitted >= 200) controller.close();
      },
    });
    const streamRes = await solTableRouter.request(
      new Request(`http://localhost/${solPda}/notify`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: chunkedStream,
      }),
    );
    expect(streamRes.status).toBe(413);
    // Must abort once total exceeds 65536 bytes instead of draining all 200 chunks.
    expect(chunksEmitted).toBeLessThan(10);

    // Exact 65536-byte boundary must NOT return 413.
    const exactPrefix = '{"pad":"';
    const exactSuffix = '"}';
    const exactBody = exactPrefix + "a".repeat(65536 - exactPrefix.length - exactSuffix.length) + exactSuffix;
    expect(Buffer.byteLength(exactBody)).toBe(65536);
    const boundaryRes = await solTableRouter.request(`/${solPda}/notify`, {
      method: "POST",
      headers: { "Content-Type": "application/json", "Content-Length": "65536" },
      body: exactBody,
    });
    expect(boundaryRes.status).toBe(400);
  });

  test("EVM /notify rejects >64 KiB via Content-Length and chunked stream with 413", async () => {
    const reader = createEvmReader("sepolia", "http://127.0.0.1:1");
    const app = buildEvmTableApp({
      ...reader,
      kind: "evm",
    } as unknown as EvmWrapper);

    const oversized = JSON.stringify({ txHash: "0x" + "aa".repeat(32), pad: "x".repeat(70_000) });
    const clRes = await app.request("/table/iqchan/general/notify", {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        "Content-Length": String(Buffer.byteLength(oversized)),
      },
      body: oversized,
    });
    expect(clRes.status).toBe(413);

    let chunksEmitted = 0;
    const chunkedStream = new ReadableStream<Uint8Array>({
      pull(controller) {
        chunksEmitted++;
        controller.enqueue(new Uint8Array(16_384).fill(0x61));
        if (chunksEmitted >= 200) controller.close();
      },
    });
    const streamRes = await app.request(
      new Request("http://localhost/table/iqchan/general/notify", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: chunkedStream,
      }),
    );
    expect(streamRes.status).toBe(413);
    expect(chunksEmitted).toBeLessThan(10);
  });
});

describe("P0 #4: EVM ABI arg indices + contract/receipt/table verification", () => {
  const reader = createEvmReader("sepolia", "http://127.0.0.1:1");
  const contractAddr = reader.config.contractAddress;
  const sender = "0x" + "12".repeat(20);
  const attackerContract = "0x" + "99".repeat(20);

  function buildApp() {
    const app = new Hono<EvmEnv>();
    app.use("*", async (c, next) => {
      c.set("chain", {
        ...reader,
        kind: "evm",
      } as unknown as EvmWrapper);
      c.set("network", "sepolia");
      await next();
    });
    app.route("/table", evmTableRouter);
    return app;
  }

  test("dbInstructionCodeIn and walletConnectionCodeIn read onChainPath at args[3] and honor isEnd", async () => {
    const txHash = "0x" + "ab".repeat(32);
    const chainTail = "0x" + "ef".repeat(32);
    const targetTx = "0x" + "cd".repeat(32);
    const connSeed = "0x" + "55".repeat(32);

    // 1. dbInstructionCodeIn linked: args[2]=targetTx, args[3]=onChainPath, args[4]=metadata
    const instrLinkedData = abi.encodeFunctionData("dbInstructionCodeIn", [
      keccakId("root-abi"),
      keccakId("table-abi"),
      targetTx,
      chainTail,
      '{"total_chunks":2}',
      "Genesis",
    ]);
    const txSpy = spyOn(JsonRpcProvider.prototype, "getTransaction").mockResolvedValue({
      to: contractAddr,
      from: sender,
      blockNumber: null,
      data: instrLinkedData,
    } as never);
    const rcptSpy = spyOn(JsonRpcProvider.prototype, "getTransactionReceipt").mockResolvedValue({
      status: 1,
    } as never);
    const readCodeInSpy = spyOn(iqlabs.reader, "readCodeIn").mockRejectedValue(
      new Error("Unexpected function: dbInstructionCodeIn"),
    );
    const chainSpy = spyOn(iqlabs.reader, "readSendCodeChain").mockResolvedValue('{"msg":"linked-instr"}');
    restoreFns.push(
      () => txSpy.mockRestore(),
      () => rcptSpy.mockRestore(),
      () => readCodeInSpy.mockRestore(),
      () => chainSpy.mockRestore(),
    );

    const singleLinked = await reader.readSingleRow(txHash);
    expect(singleLinked?.msg).toBe("linked-instr");
    expect(chainSpy).toHaveBeenCalledWith(chainTail);

    const assetLinked = await reader.readAsset(txHash);
    expect(assetLinked.data).toBe('{"msg":"linked-instr"}');
    expect(chainSpy).toHaveBeenLastCalledWith(chainTail);

    // 2. dbInstructionCodeIn inline with onChainPath="Genesis" -> must NOT call readSendCodeChain
    chainSpy.mockClear();
    const instrInlineData = abi.encodeFunctionData("dbInstructionCodeIn", [
      keccakId("root-abi"),
      keccakId("table-abi"),
      targetTx,
      "Genesis",
      '{"msg":"inline-genesis"}',
      "Genesis",
    ]);
    txSpy.mockResolvedValue({
      to: contractAddr,
      from: sender,
      blockNumber: null,
      data: instrInlineData,
    } as never);

    expect((await reader.readSingleRow(txHash))?.msg).toBe("inline-genesis");
    expect((await reader.readAsset(txHash)).data).toBe('{"msg":"inline-genesis"}');
    expect(chainSpy).not.toHaveBeenCalled();

    // 3. walletConnectionCodeIn linked: args[2]=connectionSeed, args[3]=onChainPath, args[4]=metadata
    const connLinkedData = abi.encodeFunctionData("walletConnectionCodeIn", [
      sender,
      keccakId("root-abi"),
      connSeed,
      chainTail,
      '{"total_chunks":3}',
      "Genesis",
    ]);
    txSpy.mockResolvedValue({
      to: contractAddr,
      from: sender,
      blockNumber: null,
      data: connLinkedData,
    } as never);
    readCodeInSpy.mockRejectedValue(new Error("Unexpected function: walletConnectionCodeIn"));
    chainSpy.mockResolvedValue('{"msg":"linked-conn"}');

    expect((await reader.readSingleRow(txHash))?.msg).toBe("linked-conn");
    expect(chainSpy).toHaveBeenCalledWith(chainTail);
    expect((await reader.readAsset(txHash)).data).toBe('{"msg":"linked-conn"}');
  });

  test("rejects wrong contract, reverted tx, wrong table, and non-table tx on /notify and /slice without polluting evm_row_index", async () => {
    const app = buildApp();
    const root = "p0-sec-root";
    const tableA = "p0-table-a";
    const tableB = "p0-table-b";

    const txForeign = "0x" + "31".repeat(32);
    const txReverted = "0x" + "32".repeat(32);
    const txPending = "0x" + "33".repeat(32);
    const txTableB = "0x" + "34".repeat(32);
    const txWrongRoot = "0x" + "35".repeat(32);
    const txConn = "0x" + "36".repeat(32);
    const txValidA = "0x" + "37".repeat(32);
    const txValidInstrA = "0x" + "38".repeat(32);

    const encodeDbCodeIn = (r: string, t: string, body: string) =>
      abi.encodeFunctionData("dbCodeIn", [keccakId(r), keccakId(t), "Genesis", body, "Genesis"]);

    const txMap = new Map<string, { to: string; from: string; blockNumber: number | null; data: string }>([
      [txForeign, { to: attackerContract, from: sender, blockNumber: 100, data: encodeDbCodeIn(root, tableA, '{"v":"foreign"}') }],
      [txReverted, { to: contractAddr, from: sender, blockNumber: 101, data: encodeDbCodeIn(root, tableA, '{"v":"reverted"}') }],
      [txPending, { to: contractAddr, from: sender, blockNumber: null, data: encodeDbCodeIn(root, tableA, '{"v":"pending"}') }],
      [txTableB, { to: contractAddr, from: sender, blockNumber: 102, data: encodeDbCodeIn(root, tableB, '{"v":"table-b"}') }],
      [txWrongRoot, { to: contractAddr, from: sender, blockNumber: 103, data: encodeDbCodeIn("other-root", tableA, '{"v":"other-root"}') }],
      [txConn, {
        to: contractAddr,
        from: sender,
        blockNumber: 104,
        data: abi.encodeFunctionData("walletConnectionCodeIn", [sender, keccakId(root), keccakId("dm"), "Genesis", '{"v":"conn"}', "Genesis"]),
      }],
      [txValidA, { to: contractAddr, from: sender, blockNumber: 105, data: encodeDbCodeIn(root, tableA, '{"v":"valid-a"}') }],
      [txValidInstrA, {
        to: contractAddr,
        from: sender,
        blockNumber: 106,
        data: abi.encodeFunctionData("dbInstructionCodeIn", [keccakId(root), keccakId(tableA), txValidA, "Genesis", '{"v":"valid-instr-a"}', txValidA]),
      }],
    ]);
    const rcptMap = new Map<string, { status: number } | null>([
      [txForeign, { status: 1 }],
      [txReverted, { status: 0 }],
      [txPending, null],
      [txTableB, { status: 1 }],
      [txWrongRoot, { status: 1 }],
      [txConn, { status: 1 }],
      [txValidA, { status: 1 }],
      [txValidInstrA, { status: 1 }],
    ]);

    const txSpy = spyOn(JsonRpcProvider.prototype, "getTransaction").mockImplementation(
      (async (h: string) => txMap.get(h) ?? null) as never,
    );
    const rcptSpy = spyOn(JsonRpcProvider.prototype, "getTransactionReceipt").mockImplementation(
      (async (h: string) => rcptMap.get(h) ?? null) as never,
    );
    const blockSpy = spyOn(JsonRpcProvider.prototype, "getBlock").mockResolvedValue({ timestamp: 1700000000 } as never);
    restoreFns.push(
      () => txSpy.mockRestore(),
      () => rcptSpy.mockRestore(),
      () => blockSpy.mockRestore(),
    );

    // First cache txTableB legitimately on tableB so we also test cross-table /slice cache isolation.
    const validTableBSlice = await app.request(`/table/${root}/${tableB}/slice?sigs=${txTableB}`);
    expect(validTableBSlice.status).toBe(200);
    expect((await validTableBSlice.json()).rows[0].v).toBe("table-b");

    // All 6 invalid/mismatched txs must be rejected with 422 on BOTH /notify and /slice.
    for (const badTx of [txForeign, txReverted, txPending, txTableB, txWrongRoot, txConn]) {
      const notifyRes = await app.request(`/table/${root}/${tableA}/notify`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ txHash: badTx }),
      });
      expect(notifyRes.status).toBe(422);

      const sliceRes = await app.request(`/table/${root}/${tableA}/slice?sigs=${badTx}`);
      expect(sliceRes.status).toBe(422);
    }

    // Confirm ZERO bad txs leaked into evm_row_index for tableA.
    expect(await listIndexedRows("sepolia", root, tableA, { limit: 50 })).toHaveLength(0);

    // Valid dbCodeIn on /notify and valid dbInstructionCodeIn on /slice must succeed and index cleanly.
    const okNotify = await app.request(`/table/${root}/${tableA}/notify`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ txHash: txValidA }),
    });
    expect(okNotify.status).toBe(200);
    expect(await okNotify.json()).toEqual({ ok: true, cached: true });

    const okSlice = await app.request(`/table/${root}/${tableA}/slice?sigs=${txValidInstrA}`);
    expect(okSlice.status).toBe(200);
    expect((await okSlice.json()).rows[0].v).toBe("valid-instr-a");

    // Give async recordLiveRows from /slice a tick to settle, then confirm only the 2 valid rows exist.
    await Bun.sleep(25);
    const indexed = await listIndexedRows("sepolia", root, tableA, { limit: 50 });
    expect(indexed.map((r) => r.tx_hash).sort()).toEqual([txValidA, txValidInstrA].sort());
  });
});
