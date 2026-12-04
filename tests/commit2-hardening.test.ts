import { afterEach, describe, expect, spyOn, test } from "bun:test";
import { Hono } from "hono";
import { Interface, JsonRpcProvider, id as keccakId } from "ethers";
import { existsSync, readdirSync } from "node:fs";
import iqlabs from "@iqlabs-official/ethereum-sdk";

import "./helpers/cache-fixture";
import { normalizeGate, createMetaCache } from "../src/chain/evm/meta";
import { createEvmReader, EvmVerificationError } from "../src/chain/evm/reader";
import { NETWORKS, isNetworkMode } from "../src/chain/evm/networks";
import { gateRouter as evmGateRouter } from "../src/routes/gate";
import { resolveChain } from "../src/resolver";
import { checkAdminAuth } from "../src/routes/admin";
import { cacheRouter } from "../src/routes/cache-snapshot";
import { MemoryCache } from "../src/cache/memory";
import { DISK_TTL, getDiskCache, setDiskCache } from "../src/cache/disk";
import { upsertCatalogEntry, searchCatalog, removeCatalogEntry } from "../src/cache/catalog";
import { recordRows, listIndexedRows } from "../src/cache/row-index";
import { collectAccountKeys, decodeRawTxRow } from "../src/chain/solana/reader";
import { assembleVerifiedSessionChunks } from "../src/backfill";
import {
  verifySplGateBigInt,
  evaluateReadOutcome,
  evaluateViewProto,
  sanitizeHostHeader,
  evaluateGatewayImageSecurity,
  evaluateNotifyBodySize,
  evaluateNotifyProof,
  SnapshotLifecycleController,
} from "../src/verified";
import { readJsonBodyWithLimit } from "../src/utils";
import { recordSignerSig as recordSolSigner, getSignerSigs as getSolSigners } from "../src/chain/solana/signer-index";
import { recordSignerSig as recordEvmSigner, getSignerSigs as getEvmSigners } from "../src/chain/evm/signer-index";

const restore: Array<() => void> = [];
afterEach(() => {
  for (const undo of restore.splice(0).reverse()) undo();
});

describe("P0 EVM Token Gate Fix (tokenAddress vs mint)", () => {
  test("normalizeGate reads CodeIn.sol ABI tokenAddress and preserves BigInt amount", () => {
    const token = "0x1111111111111111111111111111111111111111";
    const bigWei = 1000000000000000000000000n; // 1e24 wei (> MAX_SAFE_INTEGER)
    const gate = normalizeGate({ tokenAddress: token, amount: bigWei, gateType: 0 });
    expect(gate).toEqual({ mint: token, amount: bigWei.toString(), gateType: 0 });
    expect(normalizeGate({ tokenAddress: "0x0000000000000000000000000000000000000000", amount: 1n })).toBeNull();
  });

  test("EVM /gate/:root/:table/check/:wallet rejects under-funded wallet and accepts funded wallet", async () => {
    const tokenAddr = "0x2222222222222222222222222222222222222222";
    const walletLow = "0x3333333333333333333333333333333333333333";
    const walletHigh = "0x4444444444444444444444444444444444444444";
    const requiredWei = 500n;

    const getTableMetaCached = createMetaCache(async () => ({
      tableSeed: "0x" + "11".repeat(32),
      txChainTail: "0x" + "22".repeat(32),
      lastTimestamp: 1700001234n,
      gate: { tokenAddress: tokenAddr, amount: requiredWei, gateType: 0 },
    }));

    const provider = {
      getBalance: async () => 10n ** 17n,
      call: async (tx: { data?: string }) => {
        const data = (tx.data ?? "").toLowerCase();
        const bal = data.includes(walletHigh.slice(2).toLowerCase()) ? 750n : 100n;
        return "0x" + bal.toString(16).padStart(64, "0");
      },
    };

    const app = new Hono();
    app.use("*", async (c, next) => {
      c.set("chain" as never, {
        kind: "evm",
        network: "sepolia",
        config: NETWORKS.sepolia,
        getTableMetaCached,
        getProvider: () => provider,
      } as never);
      c.set("network" as never, "sepolia" as never);
      await next();
    });
    app.route("/gate", evmGateRouter);

    const lowRes = await app.request(`/gate/iqchan/gated/check/${walletLow}`);
    expect(lowRes.status).toBe(200);
    const lowBody = await lowRes.json();
    expect(lowBody.meetsGate).toBe(false);
    expect(lowBody.tokenBalance).toBe("100");
    expect(lowBody.gate.mint).toBe(tokenAddr);

    const highRes = await app.request(`/gate/iqchan/gated/check/${walletHigh}`);
    expect(highRes.status).toBe(200);
    const highBody = await highRes.json();
    expect(highBody.meetsGate).toBe(true);
    expect(highBody.tokenBalance).toBe("750");

    // Also verifies on-chain lastTimestamp is preserved instead of synthetic Date.now().
    const meta = await getTableMetaCached("iqchan", "gated");
    expect(meta?.lastTimestamp).toBe(1700001234);
  });
});

describe("P0 EVM Reader & Notify Integrity (PR #43 + Gem #5)", () => {
  const abi = new Interface(iqlabs.contract.CODEIN_ABI);
  const hash = "0x" + "ef".repeat(32);
  const sender = "0x5555555555555555555555555555555555555555";
  const reader = createEvmReader("sepolia", "http://127.0.0.1:1");

  test("rejects foreign contract, reverted receipt, and wrong table", async () => {
    const calldata = abi.encodeFunctionData("dbCodeIn", [
      keccakId("iqchan"),
      keccakId("board-a"),
      "",
      '{"hello":"world"}',
      "Genesis",
    ]);

    // 1. Wrong contract
    const sTx = spyOn(JsonRpcProvider.prototype, "getTransaction").mockResolvedValue({
      to: "0x9999999999999999999999999999999999999999",
      chainId: BigInt(NETWORKS.sepolia.chainId),
      blockHash: "0x" + "aa".repeat(32),
      data: calldata,
      from: sender,
      blockNumber: 10,
    } as never);
    restore.push(() => sTx.mockRestore());
    await expect(reader.readSingleRow(hash, { dbRootId: "iqchan", tableName: "board-a" })).rejects.toThrow(
      EvmVerificationError,
    );

    // 2. Reverted receipt (status === 0)
    sTx.mockResolvedValue({
      to: NETWORKS.sepolia.contractAddress,
      chainId: BigInt(NETWORKS.sepolia.chainId),
      blockHash: "0x" + "aa".repeat(32),
      data: calldata,
      from: sender,
      blockNumber: 10,
    } as never);
    const sRec = spyOn(JsonRpcProvider.prototype, "getTransactionReceipt").mockResolvedValue({
      status: 0,
      hash,
      blockHash: "0x" + "aa".repeat(32),
      blockNumber: 10,
      logs: [],
    } as never);
    restore.push(() => sRec.mockRestore());
    await expect(reader.readSingleRow(hash, { dbRootId: "iqchan", tableName: "board-a" })).rejects.toThrow(
      EvmVerificationError,
    );

    // 3. Wrong table
    const eventTopic = abi.encodeEventLog(abi.getEvent("DbCodeInEvent")!, [
      keccakId("iqchan"),
      keccakId("board-a"),
      sender,
      "",
      "Genesis",
    ]);
    sRec.mockResolvedValue({
      status: 1,
      hash,
      blockHash: "0x" + "aa".repeat(32),
      blockNumber: 10,
      logs: [{ address: NETWORKS.sepolia.contractAddress, topics: eventTopic.topics, data: eventTopic.data }],
    } as never);
    const sBlk = spyOn(JsonRpcProvider.prototype, "getBlock").mockResolvedValue({ timestamp: 1234 } as never);
    restore.push(() => sBlk.mockRestore());

    await expect(reader.readSingleRow(hash, { dbRootId: "iqchan", tableName: "board-b" })).rejects.toThrow(
      EvmVerificationError,
    );

    // 4. Matching contract, receipt, DbCodeInEvent log, and table succeeds!
    const valid = await reader.readSingleRow(hash, { dbRootId: "iqchan", tableName: "board-a" });
    expect(valid?.hello).toBe("world");
    expect(valid?.__txHash).toBe(hash);
  });
});

describe("Solana ALT, Failed Tx Filter (Gem #1), Backfill, and Verified Adapters", () => {
  test("collectAccountKeys passes loadedAddresses and decodeRawTxRow rejects meta.err", () => {
    const fakeTx = {
      transaction: {
        message: {
          getAccountKeys: (opts: any) => {
            if (!opts?.accountKeysFromLookups) throw new Error("ALT missing");
            const arr = [
              { toBase58: () => "SignerKey1111111111111111111111111111111111" },
              { toBase58: () => "LoadedKey1111111111111111111111111111111111" },
            ];
            return { length: arr.length, get: (i: number) => arr[i] };
          },
        },
      },
      meta: { loadedAddresses: { writable: ["LoadedKey1111111111111111111111111111111111"], readonly: [] } },
    };
    expect(collectAccountKeys(fakeTx)).toEqual([
      "SignerKey1111111111111111111111111111111111",
      "LoadedKey1111111111111111111111111111111111",
    ]);

    const failedDecoded = decodeRawTxRow(
      "sig1",
      { meta: { err: { InstructionError: [0, "Custom"] } }, transaction: { message: { instructions: [] } } },
      { accountKeys: [] },
    );
    expect(failedDecoded.failed).toBe(true);
    expect(failedDecoded.row).toBeNull();
  });

  test("assembleVerifiedSessionChunks rejects foreign signers, failed txs, and chunk gaps", () => {
    const PROGRAM_ID = "9KLLchQVJpGkw4jPuUmnvqESdR7mtNCYr3qS4iQLabs";
    const writer = "WriterPubkey1111111111111111111111111111111";
    const attacker = "AttackPubkey1111111111111111111111111111111";
    const makeTx = (signer: string, ixData: string, err: unknown = null) => ({
      meta: { err },
      transaction: {
        message: {
          accountKeys: [signer, PROGRAM_ID],
          instructions: [{ programIdIndex: 1, data: ixData }],
        },
      },
    });
    const decoder = (d: string) => {
      const [idx, chunk] = d.split(":");
      return { name: "post_chunk", data: { index: Number(idx), chunk } };
    };

    // Valid contiguous 0..1 with injected attacker chunk 0 ignored
    const ok = assembleVerifiedSessionChunks(
      [
        makeTx(attacker, "0:EVIL"),
        makeTx(writer, "1:world"),
        makeTx(writer, "0:hello "),
        makeTx(writer, "2:failed", { InstructionError: [0, 1] }),
      ],
      writer,
      2,
      decoder,
    );
    expect(ok).toBe("hello world");

    // Gap (missing index 1) -> returns null (never caches partial/corrupted payload)
    const gap = assembleVerifiedSessionChunks(
      [makeTx(writer, "0:hello "), makeTx(writer, "2:world")],
      writer,
      3,
      decoder,
    );
    expect(gap).toBeNull();
  });

  test("src/verified adapters enforce BigInt SPL gates, XSS/SVG CSP, and notify bounds", () => {
    const aboveMaxSafe = BigInt(Number.MAX_SAFE_INTEGER) + 1000n;
    expect(verifySplGateBigInt(aboveMaxSafe, aboveMaxSafe - 1n).allowed).toBe(false);
    expect(verifySplGateBigInt(aboveMaxSafe, aboveMaxSafe).allowed).toBe(true);
    expect(verifySplGateBigInt(aboveMaxSafe, aboveMaxSafe).bigIntSafe).toBe(true);

    expect(evaluateReadOutcome("solana", "transient").shouldCacheNegative).toBe(false);
    expect(evaluateReadOutcome("solana", "failed").shouldCacheNegative).toBe(true);

    expect(evaluateViewProto('https"><script>alert(1)</script>')).toBe("https");
    expect(evaluateViewProto("http")).toBe("http");
    expect(sanitizeHostHeader('evil.com"><script>', "fallback.local")).toBe("fallback.local");
    expect(sanitizeHostHeader("gateway.iqlabs.dev:443")).toBe("gateway.iqlabs.dev:443");

    const imgSec = evaluateGatewayImageSecurity("image/svg+xml");
    expect(imgSec.headers["Content-Security-Policy"]).toBe("default-src 'none'; sandbox");
    expect(imgSec.headers["X-Content-Type-Options"]).toBe("nosniff");

    expect(evaluateNotifyBodySize(70_000).ok).toBe(false);
    expect(
      evaluateNotifyProof({
        chain: "solana",
        bodyBytes: 128,
        txFound: true,
        receiptSucceeded: true,
        contractMatched: true,
        tableMatched: false,
      }).status,
    ).toBe(403);
  });
});

describe("Security, Prototype Guard, Snapshot Auth, and Cache/SQLite Correctness", () => {
  test("?network=toString is rejected with 400 (no prototype lookup)", () => {
    expect(isNetworkMode("toString")).toBe(false);
    expect(isNetworkMode("constructor")).toBe(false);
    expect(isNetworkMode("sepolia")).toBe(true);
    const resolved = resolveChain("abc", "toString");
    expect("error" in resolved && resolved.status === 400).toBe(true);
  });

  test("checkAdminAuth uses dynamic ADMIN_TOKEN and GET /cache/snapshot requires auth and cleans /tmp", async () => {
    const prev = process.env.ADMIN_TOKEN;
    process.env.ADMIN_TOKEN = "super-secret-test-token";
    try {
      expect(checkAdminAuth(undefined)).toBe(false);
      expect(checkAdminAuth("Bearer wrong")).toBe(false);
      expect(checkAdminAuth("Bearer super-secret-test-token")).toBe(true);

      const unauth = await cacheRouter.request("/snapshot");
      expect(unauth.status).toBe(401);

      const beforeTmp = readdirSync("/tmp").filter((f) => f.startsWith("cache-snapshot-"));
      const authed = await cacheRouter.request("/snapshot", {
        headers: { Authorization: "Bearer super-secret-test-token" },
      });
      expect(authed.status).toBe(200);
      const buf = await authed.arrayBuffer();
      expect(buf.byteLength).toBeGreaterThan(0);
      // Verify gzip magic bytes 1f 8b
      const bytes = new Uint8Array(buf);
      expect(bytes[0]).toBe(0x1f);
      expect(bytes[1]).toBe(0x8b);

      const afterTmp = readdirSync("/tmp").filter((f) => f.startsWith("cache-snapshot-"));
      expect(afterTmp.length).toBeLessThanOrEqual(beforeTmp.length);
    } finally {
      if (prev === undefined) delete process.env.ADMIN_TOKEN;
      else process.env.ADMIN_TOKEN = prev;
    }

    const ctrl = new SnapshotLifecycleController();
    expect(ctrl.tryBegin(false, 5000).ok).toBe(false);
    expect(ctrl.tryBegin(true, 5000).ok).toBe(true);
    expect(ctrl.tryBegin(true, 5000).ok).toBe(false);
    ctrl.markVacuumFailed();
    expect(ctrl.isActive()).toBe(false);
  });

  test("readJsonBodyWithLimit rejects >64 KiB body with 413", async () => {
    const big = JSON.stringify({ txSignature: "a".repeat(70_000) });
    const req = new Request("http://localhost/notify", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: big,
    });
    const res = await readJsonBodyWithLimit(req);
    expect(res.ok).toBe(false);
    if (!res.ok) expect(res.status).toBe(413);
  });

  test("MemoryCache enforces maxBytes, DISK_TTL sets mutable expirations, signer-index merges cold history, catalog & row-index work cleanly", async () => {
    const mem = new MemoryCache<string>(100, 30);
    mem.set("a", "123456789012345", 60_000);
    mem.set("b", "123456789012345", 60_000);
    mem.set("c", "123456789012345", 60_000);
    expect(mem.byteSize()).toBeLessThanOrEqual(30);
    expect(mem.has("a")).toBe(false);
    expect(mem.has("c")).toBe(true);

    expect(DISK_TTL.rows).toBe(24 * 60 * 60 * 1000);
    expect(DISK_TTL.index).toBe(2 * 60 * 1000);
    expect(DISK_TTL.sns).toBe(5 * 60 * 1000);
    expect(DISK_TTL.ens).toBe(30 * 60 * 1000);
    expect(DISK_TTL.user).toBe(2 * 60 * 1000);

    // Signer index cold-restart merge (Solana) + EVM network isolation
    const solWallet = "ColdMergeSolWallet1111111111111111111111111";
    await setDiskCache("signer-index", solWallet, JSON.stringify(["old-sig-1"]));
    recordSolSigner(solWallet, "new-sig-2");
    const solSigs = await getSolSigners(solWallet, 10);
    expect(solSigs).toEqual(["new-sig-2", "old-sig-1"]);

    const evmWallet = "0x7777777777777777777777777777777777777777";
    recordEvmSigner(evmWallet, "0x" + "11".repeat(32), "sepolia");
    recordEvmSigner(evmWallet, "0x" + "22".repeat(32), "monad");
    expect(await getEvmSigners(evmWallet, 10, "sepolia")).toEqual(["0x" + "11".repeat(32)]);
    expect(await getEvmSigners(evmWallet, 10, "monad")).toEqual(["0x" + "22".repeat(32)]);

    // Catalog rowid-keyed upsert + update + delete
    await upsertCatalogEntry({
      kind: "row",
      id: "cat-test-1",
      dbroot: "iqchan",
      label: "AlphaRow",
      snippet: "initial text",
      body: "unique_alpha_token_123",
      network: "solana",
    });
    expect((await searchCatalog("unique_alpha_token_123")).length).toBe(1);
    await upsertCatalogEntry({
      kind: "row",
      id: "cat-test-1",
      dbroot: "iqchan",
      label: "AlphaRow",
      snippet: "updated text",
      body: "unique_beta_token_456",
      network: "solana",
    });
    expect((await searchCatalog("unique_alpha_token_123")).length).toBe(0);
    expect((await searchCatalog("unique_beta_token_456")).length).toBe(1);
    await removeCatalogEntry("row", "cat-test-1", "solana");
    expect((await searchCatalog("unique_beta_token_456")).length).toBe(0);

    // SQL keyset pagination in evm_row_index
    await recordRows([
      { network: "sepolia", dbroot: "ks", tableName: "t", txHash: "0x" + "01".repeat(32), blockNumber: 100, logIndex: 0 },
      { network: "sepolia", dbroot: "ks", tableName: "t", txHash: "0x" + "02".repeat(32), blockNumber: 200, logIndex: 0 },
      { network: "sepolia", dbroot: "ks", tableName: "t", txHash: "0x" + "03".repeat(32), blockNumber: 300, logIndex: 0 },
      { network: "sepolia", dbroot: "ks", tableName: "t", txHash: "0x" + "04".repeat(32), blockNumber: null, logIndex: null },
    ]);
    const p1 = await listIndexedRows("sepolia", "ks", "t", { limit: 2 });
    expect(p1.map((r) => r.tx_hash)).toEqual(["0x" + "04".repeat(32), "0x" + "03".repeat(32)]);
    const p2 = await listIndexedRows("sepolia", "ks", "t", { limit: 2, before: p1[1].tx_hash });
    expect(p2.map((r) => r.tx_hash)).toEqual(["0x" + "02".repeat(32), "0x" + "01".repeat(32)]);
  });
});
