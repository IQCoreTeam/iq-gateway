import { describe, expect, test } from "bun:test";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Keypair } from "@solana/web3.js";
import { collectAccountKeys } from "../src/chain/solana/reader";

function runIsolated(script: string, env: Record<string, string> = {}) {
  const root = mkdtempSync(join(tmpdir(), "iq-pr6-notify-guard-"));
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
    return { stdout, stderr };
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}

describe("/notify table-binding, meta.err guard, and single-tx reuse", () => {
  test("collectAccountKeys extracts static and lookup-table keys across legacy, v0, and v1 shapes", () => {
    const k1 = Keypair.generate().publicKey.toBase58();
    const k2 = Keypair.generate().publicKey.toBase58();
    const k3 = Keypair.generate().publicKey.toBase58();
    const k4 = Keypair.generate().publicKey.toBase58();

    expect(collectAccountKeys({
      transaction: { message: { accountKeys: [k1, k2] } },
    })).toEqual([k1, k2]);

    expect(collectAccountKeys({
      meta: { loadedAddresses: { writable: [k3], readonly: [k4] } },
      transaction: { message: { staticAccountKeys: [k1, k2] } },
    })).toEqual([k1, k2, k3, k4]);
  });

  test("POST /table/:tablePda/notify enforces meta.err + table binding and makes exactly 1 getTransaction per request", () => {
    runIsolated(`
      import { strict as assert } from "node:assert";
      import { BorshInstructionCoder } from "@coral-xyz/anchor";
      import { contract } from "@iqlabs-official/solana-sdk";
      import { Keypair } from "@solana/web3.js";
      import bs58 from "bs58";

      const PROGRAM_ID = "9KLLchQVJpGkw4jPuUmnvqESdR7mtNCYr3qS4iQLabs";
      const coder = new BorshInstructionCoder(contract.IQ_IDL);
      const makeSig = (seed) => {
        const bytes = new Uint8Array(64);
        for (let i = 0; i < 64; i++) bytes[i] = ((seed * 41 + i * 23) & 0xff) || 1;
        return bs58.encode(bytes);
      };

      const signerA = Keypair.generate().publicKey.toBase58();
      const tableA = Keypair.generate().publicKey.toBase58();
      const tableB = Keypair.generate().publicKey.toBase58();
      const recentBlockhash = Keypair.generate().publicKey.toBase58();

      const validSig = makeSig(701);
      const wrongTableSig = makeSig(702);
      const failedSig = makeSig(703);
      const missingSig = makeSig(704);
      const altTableSig = makeSig(705);
      const rpcErrorSig = makeSig(706);

      const validRow = { id: "row-1", com: "real_onchain_guarded_body" };
      const altRow = { id: "row-2", com: "alt_loaded_table_body" };

      function makeRpcTx({ sig, signer, accountKeys, loadedWritable = [], metadata, err = null, version = "legacy" }) {
        const ixData = bs58.encode(coder.encode("db_code_in", {
          db_root_id: Buffer.from("iq"),
          table_seed: Buffer.from("feed"),
          on_chain_path: "",
          metadata,
          session: null,
        }));
        const programIdx = accountKeys.indexOf(PROGRAM_ID);
        return {
          slot: 474848000,
          blockTime: 1795847000,
          meta: {
            err,
            fee: 5000,
            preBalances: accountKeys.map(() => 1000000),
            postBalances: accountKeys.map(() => 995000),
            innerInstructions: [],
            logMessages: [],
            preTokenBalances: [],
            postTokenBalances: [],
            rewards: [],
            loadedAddresses: { writable: loadedWritable, readonly: [] },
          },
          transaction: {
            signatures: [sig],
            message: {
              header: { numRequiredSignatures: 1, numReadonlySignedAccounts: 0, numReadonlyUnsignedAccounts: 1 },
              accountKeys,
              recentBlockhash,
              instructions: [{ programIdIndex: programIdx, accounts: [0], data: ixData }],
              ...(version === 0 ? { addressTableLookups: [] } : {}),
            },
          },
          version,
        };
      }

      const txStore = new Map([
        [validSig, makeRpcTx({
          sig: validSig,
          signer: signerA,
          accountKeys: [signerA, tableA, PROGRAM_ID],
          metadata: JSON.stringify({ data: JSON.stringify(validRow) }),
        })],
        [wrongTableSig, makeRpcTx({
          sig: wrongTableSig,
          signer: signerA,
          accountKeys: [signerA, tableB, PROGRAM_ID],
          metadata: JSON.stringify({ data: JSON.stringify({ id: "cross", com: "poisonedcrosstable888" }) }),
        })],
        [failedSig, makeRpcTx({
          sig: failedSig,
          signer: signerA,
          accountKeys: [signerA, tableA, PROGRAM_ID],
          metadata: JSON.stringify({ data: JSON.stringify({ id: "fail", com: "failedtxpoison888" }) }),
          err: { InstructionError: [0, { Custom: 1 }] },
        })],
        [altTableSig, makeRpcTx({
          sig: altTableSig,
          signer: signerA,
          accountKeys: [signerA, PROGRAM_ID],
          loadedWritable: [tableA],
          metadata: JSON.stringify({ data: JSON.stringify(altRow) }),
          version: 0,
        })],
        [rpcErrorSig, makeRpcTx({
          sig: rpcErrorSig,
          signer: signerA,
          accountKeys: [signerA, tableB, PROGRAM_ID],
          metadata: JSON.stringify({ data: JSON.stringify({ id: "rpcerr", com: "rpcerrorbypasspoison888" }) }),
        })],
      ]);

      let failFirstRpcErrorSig = true;
      const rpcCalls = [];
      const rpcServer = Bun.serve({
        port: 0,
        async fetch(req) {
          const body = await req.json();
          const handleOne = (item) => {
            rpcCalls.push({ method: item.method, params: item.params });
            if (item.method === "getTransaction") {
              if (item.params?.[0] === rpcErrorSig && failFirstRpcErrorSig) {
                failFirstRpcErrorSig = false;
                return { jsonrpc: "2.0", id: item.id, error: { code: -32005, message: "node is behind" } };
              }
              return { jsonrpc: "2.0", id: item.id, result: txStore.get(item.params?.[0]) ?? null };
            }
            if (item.method === "getSignaturesForAddress") {
              return { jsonrpc: "2.0", id: item.id, result: [] };
            }
            if (item.method === "getAccountInfo") {
              return { jsonrpc: "2.0", id: item.id, result: { context: { slot: 474848000 }, value: null } };
            }
            return { jsonrpc: "2.0", id: item.id, result: null };
          };
          return Response.json(Array.isArray(body) ? body.map(handleOne) : handleOne(body));
        },
      });

      try {
        process.env.SOLANA_RPC_ENDPOINT = "http://127.0.0.1:" + rpcServer.port;
        delete process.env.HELIUS_API_KEY;
        delete process.env.HELIUS_API_KEYS;

        const { tableRouter } = await import("./src/routes/table");
        const { searchCatalog } = await import("./src/cache/catalog");
        const { initCacheStore } = await import("./src/cache/store");
        await initCacheStore();

        const seedRes = await tableRouter.request("/" + tableA + "/rows?limit=10");
        assert.equal(seedRes.status, 200);

        // 1) Cross-table spoof -> 403, 1 getTransaction, 0 poisoning
        rpcCalls.length = 0;
        const crossRes = await tableRouter.request("/" + tableA + "/notify", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ txSignature: wrongTableSig }),
        });
        assert.equal(crossRes.status, 403);
        assert.equal(rpcCalls.filter((c) => c.method === "getTransaction").length, 1);
        assert.equal((await searchCatalog("poisonedcrosstable888")).length, 0);

        // 2) Failed tx (meta.err !== null) -> 400, 1 getTransaction, 0 poisoning
        rpcCalls.length = 0;
        const failRes = await tableRouter.request("/" + tableA + "/notify", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ txSignature: failedSig }),
        });
        assert.equal(failRes.status, 400);
        assert.equal(rpcCalls.filter((c) => c.method === "getTransaction").length, 1);
        assert.equal((await searchCatalog("failedtxpoison888")).length, 0);

        // 3) Valid tx with spoofed body.row -> 200, EXACTLY 1 getTransaction, ignores body.row
        rpcCalls.length = 0;
        const okRes = await tableRouter.request("/" + tableA + "/notify", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({
            txSignature: validSig,
            row: { id: "spoof", com: "SPOOFED_BODY_MUST_BE_IGNORED" },
          }),
        });
        assert.equal(okRes.status, 200);
        assert.equal((await okRes.json()).cached, true);
        assert.equal(rpcCalls.filter((c) => c.method === "getTransaction").length, 1, "legacy /notify must make exactly 1 getTransaction");

        const rowsAfterOk = await (await tableRouter.request("/" + tableA + "/rows?limit=10")).json();
        assert.equal(rowsAfterOk.rows.length, 1);
        assert.equal(rowsAfterOk.rows[0].com, "real_onchain_guarded_body");
        assert.equal(rowsAfterOk.rows[0].__signer, signerA);
        assert.equal(rowsAfterOk.rows.some((r) => r.com === "SPOOFED_BODY_MUST_BE_IGNORED"), false);

        // 4) v0 tx referencing tableA via loadedAddresses.writable -> 200, EXACTLY 1 getTransaction
        rpcCalls.length = 0;
        const altRes = await tableRouter.request("/" + tableA + "/notify", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ txSignature: altTableSig }),
        });
        assert.equal(altRes.status, 200);
        assert.equal(rpcCalls.filter((c) => c.method === "getTransaction").length, 1);

        // 5) Missing tx on RPC -> invalidates with EXACTLY 1 getTransaction (no redundant retry fetch)
        rpcCalls.length = 0;
        const missRes = await tableRouter.request("/" + tableA + "/notify", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ txSignature: missingSig }),
        });
        assert.equal(missRes.status, 200);
        const missJson = await missRes.json();
        assert.equal(missJson.ok, true);
        assert.equal(missJson.cached, false);
        assert.equal(rpcCalls.filter((c) => c.method === "getTransaction").length, 1);

        // 6) RPC error during outer tx check -> fails closed without falling through to unverified readSingleRow
        rpcCalls.length = 0;
        const errRes = await tableRouter.request("/" + tableA + "/notify", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ txSignature: rpcErrorSig }),
        });
        assert.equal(errRes.status, 200);
        const errJson = await errRes.json();
        assert.equal(errJson.ok, true);
        assert.equal(errJson.cached, false);
        assert.equal(rpcCalls.filter((c) => c.method === "getTransaction").length, 1);
        assert.equal((await searchCatalog("rpcerrorbypasspoison888")).length, 0);
      } finally {
        rpcServer.stop(true);
      }
      process.exit(0);
    `);
  });
});
