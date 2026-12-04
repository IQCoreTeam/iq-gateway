import { describe, expect, test } from "bun:test";
import { Hono } from "hono";
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";

import "./helpers/cache-fixture";
import { SolanaRpcPool } from "../src/chain/solana/rpc-pool";
import { SseHub } from "../src/routes/sse-hub";
import { dataRouter } from "../src/routes/data";
import { metaRouter } from "../src/routes/meta";
import { imgRouter } from "../src/routes/img";
import { viewRouter } from "../src/routes/view";
import { renderRouter } from "../src/routes/render";
import { userRouter } from "../src/routes/user";
import { dbrootsRouter } from "../src/routes/dbroots";
import { buildMultiOpenApiSpec } from "../src/openapi";
import { buildWrappers } from "../src/chain/wrappers";
import type { ChainAdapter } from "../src/chain/adapter";

function makeFakeAdapter(kind: "solana" | "evm", network: string, overrides: Partial<ChainAdapter> = {}): ChainAdapter {
  return {
    kind,
    network,
    idLabel: kind === "solana" ? "signature" : "txHash",
    addressLabel: kind === "solana" ? "pubkey" : "address",
    validateId: (id) => (kind === "evm" ? /^0x[0-9a-fA-F]{64}$/.test(id) : id.length >= 32),
    validateAddress: (addr) => (kind === "evm" ? /^0x[0-9a-fA-F]{40}$/.test(addr) : addr.length >= 32),
    explorerTxUrl: (id) => (kind === "evm" ? `https://sepolia.etherscan.io/tx/${id}` : `https://solscan.io/tx/${id}`),
    readAsset: async () => ({
      data: "hello unified world",
      metadata: JSON.stringify({ filename: "hello.txt", description: "test" }),
    }),
    readSingleRow: async () => null,
    listUserAssets: async () => [{ txSignature: "0x" + "1".repeat(64) }],
    listUserSessions: async () => [],
    readUserState: async () => ({ metadata: JSON.stringify({ name: "tester" }) }),
    fetchUserConnections: async () => ({ connections: [] }),
    getSignerSigs: async () => [],
    getTableMetaCached: async () => null,
    getRpcMetrics: () => ({}),
    generateETag: (content) => `"etag-${typeof content === "string" ? content.length : content.byteLength}"`,
    decodeAssetData: (data) => Buffer.from(data, "utf8"),
    detectImageType: () => null,
    ...overrides,
  };
}

describe("Commit 3: SolanaRpcPool, 429 rotation, and zero rogue new Connection()", () => {
  test("rotates endpoints on 429 and recovers on next healthy endpoint without mutating globals", async () => {
    const pool = new SolanaRpcPool(["https://rpc-a.example", "https://rpc-b.example"]);

    const seen: string[] = [];
    const result = await pool.execute(async (conn, url) => {
      seen.push(url);
      if (url === "https://rpc-a.example") {
        throw new Error("429 Too Many Requests");
      }
      expect(conn.rpcEndpoint).toBe("https://rpc-b.example");
      return "ok-from-b";
    }, "interactive", 2);

    expect(result).toBe("ok-from-b");
    expect(seen).toEqual(["https://rpc-a.example", "https://rpc-b.example"]);
    expect(pool.getMetrics().rateLimited).toBe(1);
    expect(pool.getMetrics().rotations).toBe(1);
    expect(pool.getEndpoints()[0].cooldownUntil).toBeGreaterThan(Date.now());
    expect(pool.getEndpoints()[1].cooldownUntil).toBe(0);
  });

  test("zero rogue new Connection(...) in routes and solana chain modules", () => {
    const targets = [
      "src/chain/solana/meta.ts",
      "src/chain/solana/sns.ts",
      "src/chain/solana/reader.ts",
      "src/routes/gate.ts",
      "src/routes/table.ts",
      "src/routes/dbroots.ts",
      "src/routes/skill.ts",
    ];
    for (const rel of targets) {
      const content = readFileSync(join(process.cwd(), rel), "utf8");
      expect(content).not.toMatch(/new\s+Connection\s*\(/);
    }
  });

  test("IQETH_RPC_ENDPOINT only overrides the configured default EVM network", () => {
    const origDefault = process.env.IQETH_NETWORK;
    const origOverride = process.env.IQETH_RPC_ENDPOINT;
    try {
      process.env.IQETH_NETWORK = "sepolia";
      process.env.IQETH_RPC_ENDPOINT = "https://custom-sepolia-only.example";
      const wrappers = buildWrappers();
      const sepoliaRpc = (wrappers.sepolia as any).getProvider()._getConnection().url;
      const monadRpc = (wrappers.monad as any).getProvider()._getConnection().url;
      expect(sepoliaRpc).toBe("https://custom-sepolia-only.example");
      expect(monadRpc).not.toBe("https://custom-sepolia-only.example");
    } finally {
      if (origDefault === undefined) delete process.env.IQETH_NETWORK;
      else process.env.IQETH_NETWORK = origDefault;
      if (origOverride === undefined) delete process.env.IQETH_RPC_ENDPOINT;
      else process.env.IQETH_RPC_ENDPOINT = origOverride;
    }
  });
});

describe("Commit 3: SseHub bounded per-table and global caps", () => {
  test("enforces per-table and global caps cleanly", () => {
    const hub = new SseHub(2, 3);
    const makeStream = () => ({ writeSSE: async () => {} } as any);

    const s1 = makeStream();
    const s2 = makeStream();
    const s3 = makeStream();
    const s4 = makeStream();

    expect(hub.add("table-a", s1)).toBe(true);
    expect(hub.add("table-a", s2)).toBe(true);
    expect(hub.canAccept("table-a")).toBe(false);
    expect(hub.add("table-a", s3)).toBe(false); // per-table cap hit (2)

    expect(hub.add("table-b", s3)).toBe(true); // total now 3
    expect(hub.canAccept("table-c")).toBe(false);
    expect(hub.add("table-c", s4)).toBe(false); // global cap hit (3)

    hub.remove("table-a", s1);
    expect(hub.stats().totalConnections).toBe(2);
    expect(hub.canAccept("table-a")).toBe(true);
    expect(hub.add("table-c", s4)).toBe(true);
    expect(hub.stats().totalConnections).toBe(3);
  });
});

describe("Commit 3: Unified ChainAdapter routes and Multi-Chain OpenAPI", () => {
  test("unified /data, /meta, /img, /view, /render, /user work for EVM adapter and respect ?fresh=1 & ?fresh=true", async () => {
    let readCount = 0;
    const txHash = "0x" + "ab".repeat(32);
    const wallet = "0x" + "cd".repeat(20);
    const adapter = makeFakeAdapter("evm", "sepolia", {
      readAsset: async () => {
        readCount += 1;
        return {
          data: "hello from evm #" + readCount,
          metadata: JSON.stringify({ filename: "note.txt", description: "evm note" }),
        };
      },
    });

    const app = new Hono();
    app.use("*", async (c, next) => {
      c.set("chain" as never, adapter as never);
      c.set("network" as never, "sepolia" as never);
      await next();
    });
    app.route("/data", dataRouter);
    app.route("/meta", metaRouter);
    app.route("/img", imgRouter);
    app.route("/view", viewRouter);
    app.route("/render", renderRouter);
    app.route("/user", userRouter);
    app.route("/dbroots", dbrootsRouter);

    // 1. /data populates cache, second call hits cache, ?fresh=1 and ?fresh=true bypass cache.
    const r1 = await app.request(`/data/${txHash}`);
    expect(r1.status).toBe(200);
    expect((await r1.json()).data).toBe("hello from evm #1");

    const r2 = await app.request(`/data/${txHash}`);
    expect(r2.status).toBe(200);
    expect((await r2.json()).data).toBe("hello from evm #1");

    const r3 = await app.request(`/data/${txHash}?fresh=1`);
    expect(r3.status).toBe(200);
    expect((await r3.json()).data).toBe("hello from evm #2");

    const r4 = await app.request(`/data/${txHash}?fresh=true`);
    expect(r4.status).toBe(200);
    expect((await r4.json()).data).toBe("hello from evm #3");

    // 2. /meta
    const metaRes = await app.request(`/meta/${txHash}`);
    expect(metaRes.status).toBe(200);
    expect((await metaRes.json()).name).toBe("note");

    // 3. /view
    const viewRes = await app.request(`/view/${txHash}`);
    expect(viewRes.status).toBe(200);
    expect(await viewRes.text()).toContain("hello from evm");

    // 4. /user/:addr/assets & /user/:addr/profile
    const assetsRes = await app.request(`/user/${wallet}/assets`);
    expect(assetsRes.status).toBe(200);
    expect((await assetsRes.json()).length).toBe(1);

    const profRes = await app.request(`/user/${wallet}/profile`);
    expect(profRes.status).toBe(200);
    expect((await profRes.json()).name).toBe("tester");

    // 5. Invalid id returns 400 before adapter RPC
    const badRes = await app.request("/data/not-a-hash");
    expect(badRes.status).toBe(400);
  });

  test("duplicated EVM route files are consolidated into shared routes", () => {
    const evmRouteFiles = readdirSync(join(process.cwd(), "src/routes/evm")).sort();
    expect(evmRouteFiles).toEqual(["ens.ts", "index.ts", "table.ts"]);
  });

  test("buildMultiOpenApiSpec covers both Solana and EVM paths and declares all tags", () => {
    const spec = buildMultiOpenApiSpec() as {
      paths: Record<string, Record<string, { tags?: string[] }>>;
      tags: Array<{ name: string }>;
    };
    const pathKeys = Object.keys(spec.paths);
    // Solana paths
    expect(pathKeys).toContain("/table/{tablePda}/rows");
    expect(pathKeys).toContain("/sns/{domain}");
    // EVM paths
    expect(pathKeys).toContain("/table/{dbRootId}/{tableName}/rows");
    expect(pathKeys).toContain("/ens/{name}");
    // Every tag used in paths is declared in spec.tags
    const declared = new Set(spec.tags.map((t) => t.name));
    for (const methods of Object.values(spec.paths)) {
      for (const op of Object.values(methods)) {
        for (const tag of op.tags ?? []) {
          expect(declared.has(tag)).toBe(true);
        }
      }
    }
  });
});
