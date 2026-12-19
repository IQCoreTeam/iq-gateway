import "./helpers/cache-fixture";
import { afterEach, describe, expect, test } from "bun:test";
import { JsonRpcProvider, makeError } from "ethers";
import { NETWORKS } from "../src/chain/evm/networks";

// Bypass mock.module("../src/chain/evm/log-index") used by unrelated route tests
// that share the same bun test process.
const logIndexPath = "../src/chain/evm/log-index.ts?real";
const { runTableBackfill, classifyNonRangeError } = (await import(
  logIndexPath
)) as typeof import("../src/chain/evm/log-index");

const origSpan = process.env.IQETH_LOGS_SPAN;
const origMinSpan = process.env.IQETH_LOGS_MIN_SPAN;
const origDeployBsc = process.env.IQETH_DEPLOY_BLOCK_BSC;

afterEach(() => {
  if (origSpan === undefined) delete process.env.IQETH_LOGS_SPAN;
  else process.env.IQETH_LOGS_SPAN = origSpan;
  if (origMinSpan === undefined) delete process.env.IQETH_LOGS_MIN_SPAN;
  else process.env.IQETH_LOGS_MIN_SPAN = origMinSpan;
  if (origDeployBsc === undefined) delete process.env.IQETH_DEPLOY_BLOCK_BSC;
  else process.env.IQETH_DEPLOY_BLOCK_BSC = origDeployBsc;
});

type RpcHandler = (method: string, params: unknown[]) => { result?: unknown; error?: { code: number; message: string } };

function startMockRpc(handler: RpcHandler) {
  let getLogsCalls = 0;
  const spans: number[] = [];
  const server = Bun.serve({
    port: 0,
    async fetch(req) {
      const body = (await req.json()) as { id: number; method: string; params?: unknown[] };
      if (body.method === "eth_chainId") {
        return Response.json({ jsonrpc: "2.0", id: body.id, result: "0x38" });
      }
      if (body.method === "eth_getLogs") {
        getLogsCalls++;
        const filter = (body.params?.[0] ?? {}) as { fromBlock?: string; toBlock?: string };
        if (filter.fromBlock && filter.toBlock) {
          spans.push(Number(BigInt(filter.toBlock) - BigInt(filter.fromBlock) + 1n));
        }
      }
      const reply = handler(body.method, body.params ?? []);
      return Response.json({ jsonrpc: "2.0", id: body.id, ...reply });
    },
  });
  const provider = new JsonRpcProvider(`http://127.0.0.1:${server.port}`, 56, { staticNetwork: true });
  return {
    provider,
    getLogsCalls: () => getLogsCalls,
    spans: () => spans,
    close: () => {
      provider.destroy();
      server.stop(true);
    },
  };
}

describe("log-index error classification", () => {
  test("classifies bsc-dataseed -32005 limit exceeded and EIP-4444 pruned history as non-range", () => {
    const bscErr = makeError("could not coalesce error", "UNKNOWN_ERROR", {
      error: { code: -32005, message: "limit exceeded" },
    });
    expect(classifyNonRangeError(bscErr)).toBe("RPC limit exceeded (-32005)");

    const prunedErr = makeError("could not coalesce error", "UNKNOWN_ERROR", {
      error: { code: 4444, message: "History has been pruned for this block" },
    });
    expect(classifyNonRangeError(prunedErr)).toBe("pruned history (4444)");

    const stringified = new Error('could not coalesce error (error={ "code": -32005, "message": "limit exceeded" })');
    expect(classifyNonRangeError(stringified)).toBe("RPC limit exceeded (-32005)");
  });

  test("keeps range and result-size caps eligible for span halving", () => {
    const infuraResults = makeError("could not coalesce error", "UNKNOWN_ERROR", {
      error: { code: -32005, message: "query returned more than 10000 results" },
    });
    expect(classifyNonRangeError(infuraResults)).toBeNull();

    const oneRpcRange = makeError("could not coalesce error", "UNKNOWN_ERROR", {
      error: { code: -32000, message: "Maximum allowed number of requested blocks is 50" },
    });
    expect(classifyNonRangeError(oneRpcRange)).toBeNull();
  });
});

describe("runTableBackfill BSC RPC hardening", () => {
  test("bails on first -32005 limit exceeded without span-halving loops", async () => {
    process.env.IQETH_DEPLOY_BLOCK_BSC = "1000";
    process.env.IQETH_LOGS_SPAN = "50000";
    const rpc = startMockRpc((method) => {
      if (method === "eth_blockNumber") return { result: "0x10000" };
      if (method === "eth_getLogs") return { error: { code: -32005, message: "limit exceeded" } };
      return { result: null };
    });

    try {
      await expect(
        runTableBackfill(
          { network: "bsc", getProvider: () => rpc.provider, config: NETWORKS.bsc },
          "test-dbroot",
          "bsc-limit-table",
        ),
      ).rejects.toThrow(/RPC limit exceeded \(-32005\)/);
      expect(rpc.getLogsCalls()).toBe(1);
    } finally {
      rpc.close();
    }
  });

  test("bails on first code 4444 pruned history error without span-halving loops", async () => {
    process.env.IQETH_DEPLOY_BLOCK_BSC = "1000";
    process.env.IQETH_LOGS_SPAN = "50000";
    const rpc = startMockRpc((method) => {
      if (method === "eth_blockNumber") return { result: "0x10000" };
      if (method === "eth_getLogs") {
        return { error: { code: 4444, message: "History has been pruned for this block" } };
      }
      return { result: null };
    });

    try {
      await expect(
        runTableBackfill(
          { network: "bsc", getProvider: () => rpc.provider, config: NETWORKS.bsc },
          "test-dbroot",
          "bsc-pruned-table",
        ),
      ).rejects.toThrow(/pruned history \(4444\)/);
      expect(rpc.getLogsCalls()).toBe(1);
    } finally {
      rpc.close();
    }
  });

  test("halves down to 50-block spans by default for strict RPCs like 1rpc", async () => {
    process.env.IQETH_DEPLOY_BLOCK_BSC = "1000";
    process.env.IQETH_LOGS_SPAN = "200";
    delete process.env.IQETH_LOGS_MIN_SPAN;

    const rpc = startMockRpc((method, params) => {
      if (method === "eth_blockNumber") return { result: "0x47d" }; // 1149 (150 blocks from 1000..1149)
      if (method === "eth_getLogs") {
        const filter = params[0] as { fromBlock: string; toBlock: string };
        const span = Number(BigInt(filter.toBlock) - BigInt(filter.fromBlock) + 1n);
        if (span > 50) {
          return { error: { code: -32000, message: "Maximum allowed number of requested blocks is 50" } };
        }
        return { result: [] };
      }
      return { result: null };
    });

    try {
      const res = await runTableBackfill(
        { network: "bsc", getProvider: () => rpc.provider, config: NETWORKS.bsc },
        "test-dbroot",
        "bsc-strict-50",
      );
      expect(res.complete).toBe(true);
      expect(res.scannedFrom).toBe(1000);
      expect(res.scannedTo).toBe(1149);
      // 150 -> fail, 75 -> fail, 50 -> ok (x3 chunks covering 1000..1149)
      expect(rpc.spans()).toEqual([150, 75, 50, 50, 50]);
    } finally {
      rpc.close();
    }
  });

  test("respects IQETH_LOGS_MIN_SPAN override for sub-50 block caps", async () => {
    process.env.IQETH_DEPLOY_BLOCK_BSC = "2000";
    process.env.IQETH_LOGS_SPAN = "40";
    process.env.IQETH_LOGS_MIN_SPAN = "10";

    const rpc = startMockRpc((method, params) => {
      if (method === "eth_blockNumber") return { result: "0x7e3" }; // 2019 (20 blocks: 2000..2019)
      if (method === "eth_getLogs") {
        const filter = params[0] as { fromBlock: string; toBlock: string };
        const span = Number(BigInt(filter.toBlock) - BigInt(filter.fromBlock) + 1n);
        if (span > 10) {
          return { error: { code: -32600, message: "Under the Free tier plan, eth_getLogs is limited to a 10 block range" } };
        }
        return { result: [] };
      }
      return { result: null };
    });

    try {
      const res = await runTableBackfill(
        { network: "bsc", getProvider: () => rpc.provider, config: NETWORKS.bsc },
        "test-dbroot",
        "bsc-strict-10",
      );
      expect(res.complete).toBe(true);
      expect(res.scannedFrom).toBe(2000);
      expect(res.scannedTo).toBe(2019);
      expect(rpc.spans()).toEqual([20, 10, 10]);
    } finally {
      rpc.close();
    }
  });
});
