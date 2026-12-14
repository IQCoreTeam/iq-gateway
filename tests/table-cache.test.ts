import { beforeEach, describe, expect, mock, spyOn, test } from "bun:test";

import "./helpers/cache-fixture";
// Preserve the real pure decoder: Bun module mocks can affect barrel re-exports
// used by the decoding suite in the same process. Only chain I/O is faked.
import { decodeAssetData } from "../src/chain/solana/reader";
import { createHash } from "node:crypto";
import { getDiskCache, setDiskCache } from "../src/cache";

const TABLE_PDA = "11111111111111111111111111111111";
// Disk cache (CACHE_DIR) persists across tests in this file and /rows pages
// are keyed by (tablePda, limit, before); tests that must cold-fetch use a
// separate PDA (or a unique limit) so an earlier test's disk page can't be
// served in place of a fresh fetch.
const GAP_TABLE_PDA = "So11111111111111111111111111111111111111112";

type Row = Record<string, unknown> & { __txSignature: string };
type Meta = {
  name: string;
  columns: string[];
  idCol: string;
  lastTimestamp: number;
  gate: null;
};

let signatures: string[] = [];
let signatureError: Error | null = null;
let singleRowError: Error | null = null;
let singleRowReads = 0;
let rowsBySig = new Map<string, Row>();
let metaResponses: Array<Meta | Promise<Meta>> = [];
let signatureFetches: Array<{ limit: number; before?: string }> = [];
// When set, fetchRecentSignatures blocks until the promise resolves;
// simulates in-flight RPC latency for background-refresh race tests.
let signatureGate: Promise<void> | null = null;

const meta = (lastTimestamp: number): Meta => ({
  name: "test",
  columns: [],
  idCol: "id",
  lastTimestamp,
  gate: null,
});

// mock.module replaces this module for every test file that loads later in the
// same bun process, so keep every real export reachable and override only the
// reads this file controls. A partial object breaks later importers of other
// names (e.g. routes/view's parseRecord) depending on file order.
const solanaChain = await import("../src/chain/solana");
mock.module("../src/chain/solana", () => ({
  ...solanaChain,
  readAsset: async () => null,
  listUserAssets: async () => [],
  listUserSessions: async () => [],
  readUserState: async () => null,
  fetchUserConnections: async () => [],
  fetchSignatureIndex: async () => [],
  readRowsBySignatures: async (sigs: string[]) => sigs.map((sig) => rowsBySig.get(sig)).filter(Boolean),
  fetchRecentSignatures: async (_tablePda: string, limit = 50, before?: string) => {
    if (signatureError) throw signatureError;
    if (signatureGate) await signatureGate;
    signatureFetches.push({ limit, before });
    const start = before ? signatures.indexOf(before) + 1 : 0;
    return signatures.slice(start, start + limit);
  },
  readMultipleRows: async (sigs: string[]) => new Map(sigs.map((sig) => [sig, rowsBySig.get(sig) ?? null])),
  readSingleRow: async (sig: string) => {
    singleRowReads++;
    if (singleRowError) throw singleRowError;
    return rowsBySig.get(sig) ?? null;
  },
  generateETag: () => "etag",
  decodeAssetData,
  detectImageType: () => "application/octet-stream",
  getRpcMetrics: () => ({ totalCalls: 0, rateLimited: 0, errors: 0, fallbacks: 0, heliusCalls: 0, heliusEnabled: false }),
  isHeliusEnabled: () => false,
  HELIUS_RPC: null,
  heliusGetTransactionsForAddress: async () => [],
  getSignerSigs: async () => [],
  readTableMeta: async () => meta(1),
  getTableMetaCached: async () => {
    const next = metaResponses.shift();
    return next ? await next : meta(1);
  },
}));

const { tableRouter, rowsCache, indexCache, sliceCache, inflight, lastRefresh } = await import("../src/routes/table");

async function waitFor(check: () => boolean | Promise<boolean>): Promise<void> {
  for (let i = 0; i < 20; i++) {
    if (await check()) return;
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
  expect(await check()).toBe(true);
}

beforeEach(() => {
  signatures = [];
  signatureError = null;
  singleRowError = null;
  singleRowReads = 0;
  rowsBySig = new Map();
  metaResponses = [];
  signatureFetches = [];
  signatureGate = null;
  rowsCache.clear();
  indexCache.clear();
  sliceCache.clear();
  inflight.clear();
  lastRefresh.clear();
});

describe("/table/:pda/rows cache refresh", () => {
  test("fresh read exposes an RPC failure while preserving ordinary cached reads", async () => {
    signatures = ["sig-fresh-contract"];
    rowsBySig.set("sig-fresh-contract", { __txSignature: "sig-fresh-contract", value: "preserved" });
    const initial = await tableRouter.request(`/${TABLE_PDA}/rows?limit=37&fresh=true`);
    expect(initial.status).toBe(200);
    expect((await initial.json()).cached).toBe(false);
    const diskKey = createHash("sha256").update(`${TABLE_PDA}:37:`).digest("hex").slice(0, 24);
    await waitFor(async () => (await getDiskCache("rows", diskKey)) !== null);

    signatureError = new Error("upstream RPC unavailable");
    const failed = await tableRouter.request(`/${TABLE_PDA}/rows?limit=37&fresh=true`);
    expect(failed.status).toBe(503);
    expect((await failed.json()).error).toBe("fresh table read unavailable");

    const cached = await tableRouter.request(`/${TABLE_PDA}/rows?limit=37`);
    expect(cached.status).toBe(200);
    const body = await cached.json();
    expect(body.cached).toBe(true);
    expect(body.rows[0].value).toBe("preserved");

    signatureError = null;
    const recovered = await tableRouter.request(`/${TABLE_PDA}/rows?limit=37&fresh=true`);
    expect(recovered.status).toBe(200);
    expect((await recovered.json()).cached).toBe(false);
  });

  test("notify keeps cached head page capped at the requested limit", async () => {
    signatures = ["sig-a", "sig-b", "sig-c", "sig-d", "sig-e"];
    rowsBySig = new Map([
      ["sig-a", { __txSignature: "sig-a", value: "a" }],
      ["sig-b", { __txSignature: "sig-b", value: "b" }],
      ["sig-c", { __txSignature: "sig-c", value: "c" }],
      ["sig-d", { __txSignature: "sig-d", value: "d" }],
      ["sig-e", { __txSignature: "sig-e", value: "e" }],
    ]);
    metaResponses.push(meta(1));

    const first = await tableRouter.request(`/${TABLE_PDA}/rows?limit=5`);
    expect(first.status).toBe(200);
    expect((await first.json()).rows.map((r: Row) => r.__txSignature)).toEqual(["sig-a", "sig-b", "sig-c", "sig-d", "sig-e"]);

    rowsBySig.set("sig-f", { __txSignature: "sig-f", value: "f" });
    const notified = await tableRouter.request(`/${TABLE_PDA}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: "sig-f" }),
    });
    expect(notified.status).toBe(200);

    const cached = await tableRouter.request(`/${TABLE_PDA}/rows?limit=5`);
    const body = await cached.json();

    expect(body.cached).toBe(true);
    expect(body.count).toBe(5);
    expect(body.rows.map((r: Row) => r.__txSignature)).toEqual(["sig-f", "sig-a", "sig-b", "sig-c", "sig-d"]);
    expect(body.nextCursor).toBe("sig-d");
  });

  test("fresh rows fetch does not reuse a pending background-refresh promise", async () => {
    signatures = ["sig-a"];
    rowsBySig = new Map([
      ["sig-a", { __txSignature: "sig-a", value: "a" }],
      ["sig-fresh", { __txSignature: "sig-fresh", value: "fresh" }],
    ]);
    metaResponses.push(meta(1));

    const first = await tableRouter.request(`/${TABLE_PDA}/rows?limit=1`);
    expect(first.status).toBe(200);

    let releaseBackground!: (value: Meta) => void;
    const backgroundMeta = new Promise<Meta>((resolve) => {
      releaseBackground = resolve;
    });
    metaResponses.push(backgroundMeta, meta(2));
    lastRefresh.clear(); // Make the cached entry eligible for refresh.

    const cached = await tableRouter.request(`/${TABLE_PDA}/rows?limit=1`);
    expect(cached.status).toBe(200);

    signatures = ["sig-fresh"];
    const fresh = await tableRouter.request(`/${TABLE_PDA}/rows?limit=1&fresh=true`);
    const body = await fresh.json();

    expect(fresh.status).toBe(200);
    expect(body.cached).toBe(false);
    expect(body.rows.map((r: Row) => r.__txSignature)).toEqual(["sig-fresh"]);

    releaseBackground(meta(2));
    await new Promise((resolve) => setTimeout(resolve, 0));
  });

  test("background refresh stamps timestamp when the indexed newest sig is already cached", async () => {
    signatures = ["sig-a"];
    rowsBySig = new Map([
      ["sig-a", { __txSignature: "sig-a", value: "a" }],
    ]);
    metaResponses.push(meta(1));

    const first = await tableRouter.request(`/${TABLE_PDA}/rows?limit=3`);
    expect(first.status).toBe(200);

    signatureFetches = [];
    metaResponses.push(meta(2));
    lastRefresh.clear(); // Make the cached entry eligible for refresh.

    const cached = await tableRouter.request(`/${TABLE_PDA}/rows?limit=3`);
    expect(cached.status).toBe(200);

    await waitFor(() => {
      const key = rowsCache.keys()[0];
      return !!key && rowsCache.get(key)?.lastTimestamp === 2;
    });
    expect(signatureFetches).toEqual([{ limit: 1000, before: undefined }]);
  });

  test("failed tx mid-history derives nextCursor from the signature scan", async () => {
    // gap-bad is a failed/undecodable tx: the scan returns its sig but it
    // decodes to no row. The page comes up one row short of `limit`, yet the
    // scan wasn't exhausted; the cursor must point at the last sig examined
    // so paging clients keep walking instead of treating the gap as the end.
    signatures = ["gap-1", "gap-2", "gap-bad", "gap-4", "gap-5", "gap-6"];
    rowsBySig = new Map(
      ["gap-1", "gap-2", "gap-4", "gap-5", "gap-6"].map((sig): [string, Row] => [sig, { __txSignature: sig, value: sig }]),
    );
    metaResponses.push(meta(1));

    const first = await tableRouter.request(`/${GAP_TABLE_PDA}/rows?limit=4`);
    const firstBody = await first.json();
    expect(first.status).toBe(200);
    expect(firstBody.rows.map((r: Row) => r.__txSignature)).toEqual(["gap-1", "gap-2", "gap-4"]);
    expect(firstBody.count).toBe(3);
    expect(firstBody.nextCursor).toBe("gap-4");

    const second = await tableRouter.request(`/${GAP_TABLE_PDA}/rows?limit=4&before=${firstBody.nextCursor}`);
    const secondBody = await second.json();
    expect(secondBody.rows.map((r: Row) => r.__txSignature)).toEqual(["gap-5", "gap-6"]);
    // Short signature page: the scan really is exhausted this time.
    expect(secondBody.nextCursor).toBeNull();
  });

  test("notify on a short head page keeps the scan-derived cursor", async () => {
    // Two bad sigs leave the head page short of `limit` even after the
    // notify prepend. Nothing fell off the page, so the cursor from the
    // original scan must survive the rebuild instead of resetting to null.
    signatures = ["note-1", "note-bad-a", "note-bad-b", "note-4", "note-5"];
    rowsBySig = new Map(
      ["note-1", "note-4", "note-5"].map((sig): [string, Row] => [sig, { __txSignature: sig, value: sig }]),
    );
    metaResponses.push(meta(1));

    const first = await tableRouter.request(`/${GAP_TABLE_PDA}/rows?limit=5`);
    const firstBody = await first.json();
    expect(firstBody.count).toBe(3);
    expect(firstBody.nextCursor).toBe("note-5");

    rowsBySig.set("note-new", { __txSignature: "note-new", value: "new" });
    const notified = await tableRouter.request(`/${GAP_TABLE_PDA}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: "note-new" }),
    });
    expect(notified.status).toBe(200);

    const cached = await tableRouter.request(`/${GAP_TABLE_PDA}/rows?limit=5`);
    const body = await cached.json();
    expect(body.cached).toBe(true);
    expect(body.rows.map((r: Row) => r.__txSignature)).toEqual(["note-new", "note-1", "note-4", "note-5"]);
    expect(body.nextCursor).toBe("note-5");
  });

  test("notify refill with a metadata-only bottom row falls back to its tx signature", async () => {
    // Metadata-only txs decode to { signature, metadata, data: null } with no
    // __txSignature (formatRow in chain/solana/reader.ts), and the sig-order
    // sort pins them to the page bottom. When a notify prepend refills the
    // page to `limit`, the rebuilt cursor must fall back to that row's
    // `signature` instead of overwriting the scan-derived cursor with null
    // and silently cutting off all older history.
    signatures = ["m-1", "m-2", "m-3", "m-4", "m-bad", "m-5", "m-6", "m-7", "m-meta", "m-8"];
    rowsBySig = new Map([
      ...["m-1", "m-2", "m-3", "m-4", "m-5", "m-6", "m-7", "m-8"].map((sig): [string, Row] => [sig, { __txSignature: sig, value: sig }]),
      ["m-meta", { signature: "m-meta", metadata: "0", data: null } as unknown as Row] as [string, Row],
    ]);
    metaResponses.push(meta(1));

    const first = await tableRouter.request(`/${GAP_TABLE_PDA}/rows?limit=10`);
    const firstBody = await first.json();
    // Full signature page: 10 sigs scanned, m-bad decoded to nothing → 9 rows,
    // scan-derived cursor points at the last sig examined.
    expect(first.status).toBe(200);
    expect(firstBody.count).toBe(9);
    expect(firstBody.nextCursor).toBe("m-8");
    expect(firstBody.rows[firstBody.rows.length - 1].signature).toBe("m-meta");

    rowsBySig.set("m-new", { __txSignature: "m-new", value: "new" });
    const notified = await tableRouter.request(`/${GAP_TABLE_PDA}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: "m-new" }),
    });
    expect(notified.status).toBe(200);

    const cached = await tableRouter.request(`/${GAP_TABLE_PDA}/rows?limit=10`);
    const body = await cached.json();
    expect(body.cached).toBe(true);
    expect(body.count).toBe(10);
    // The page refilled to limit with the metadata-only row at the bottom:
    // the cursor is its tx signature, never null on a full page.
    expect(body.rows[body.rows.length - 1].signature).toBe("m-meta");
    expect(body.nextCursor).toBe("m-meta");
  });

  test("background catch-up stops after the bounded page limit when overlap is missing", async () => {
    signatures = ["sig-old"];
    rowsBySig = new Map([
      ["sig-old", { __txSignature: "sig-old", value: "old" }],
    ]);
    metaResponses.push(meta(1));

    const first = await tableRouter.request(`/${TABLE_PDA}/rows?limit=4`);
    expect(first.status).toBe(200);

    const manyNew = Array.from({ length: 3500 }, (_, i) => `sig-new-${i}`);
    signatures = manyNew;
    rowsBySig = new Map([
      ...manyNew.slice(0, 4).map((sig): [string, Row] => [sig, { __txSignature: sig, value: sig }]),
      ["sig-old", { __txSignature: "sig-old", value: "old" }],
    ]);
    signatureFetches = [];
    metaResponses.push(meta(2));
    lastRefresh.clear(); // Make the cached entry eligible for refresh.

    const cached = await tableRouter.request(`/${TABLE_PDA}/rows?limit=4`);
    expect(cached.status).toBe(200);

    await waitFor(() => signatureFetches.length === 3);

    const key = rowsCache.keys()[0];
    const entry = key ? rowsCache.get(key) : null;
    expect(signatureFetches).toEqual([
      { limit: 1000, before: undefined },
      { limit: 1000, before: "sig-new-999" },
      { limit: 1000, before: "sig-new-1999" },
    ]);
    expect(entry?.lastTimestamp).toBe(1);
    expect(entry?.rows?.map((r) => r.__txSignature)).toEqual(["sig-new-0", "sig-new-1", "sig-new-2", "sig-new-3"]);
  });
});

describe("/table/:pda/rows kind filter", () => {
  const KIND_PDA = "So11111111111111111111111111111111111111113";

  test("returns only rows of the requested kind, with a cursor at the count", async () => {
    signatures = ["k-t1", "k-i1", "k-t2", "k-i2", "k-t3"];
    rowsBySig = new Map([
      ["k-t1", { __txSignature: "k-t1", kind: "token", body: "{}" }],
      ["k-i1", { __txSignature: "k-i1", kind: "image", body: "IMG" }],
      ["k-t2", { __txSignature: "k-t2", kind: "token", body: "{}" }],
      ["k-i2", { __txSignature: "k-i2", kind: "image", body: "IMG" }],
      ["k-t3", { __txSignature: "k-t3", kind: "token", body: "{}" }],
    ]);

    const first = await tableRouter.request(`/${KIND_PDA}/rows?kind=token&limit=2`);
    const firstBody = await first.json();
    expect(first.status).toBe(200);
    // Image rows are skipped entirely; the cursor is the last coin returned.
    expect(firstBody.rows.map((r: Row) => r.__txSignature)).toEqual(["k-t1", "k-t2"]);
    expect(firstBody.count).toBe(2);
    expect(firstBody.nextCursor).toBe("k-t2");

    const second = await tableRouter.request(`/${KIND_PDA}/rows?kind=token&limit=2&before=${firstBody.nextCursor}`);
    const secondBody = await second.json();
    expect(secondBody.rows.map((r: Row) => r.__txSignature)).toEqual(["k-t3"]);
    // History exhausted past k-t3: no more pages.
    expect(secondBody.nextCursor).toBeNull();
  });

  test("filtered and unfiltered pages use separate cache keys", async () => {
    signatures = ["s-t1", "s-i1"];
    rowsBySig = new Map([
      ["s-t1", { __txSignature: "s-t1", kind: "token", body: "{}" }],
      ["s-i1", { __txSignature: "s-i1", kind: "image", body: "IMG" }],
    ]);
    metaResponses.push(meta(1));

    const all = await tableRouter.request(`/${KIND_PDA}/rows?limit=9`);
    expect((await all.json()).rows.map((r: Row) => r.__txSignature)).toEqual(["s-t1", "s-i1"]);

    const tokensOnly = await tableRouter.request(`/${KIND_PDA}/rows?kind=token&limit=9`);
    expect((await tokensOnly.json()).rows.map((r: Row) => r.__txSignature)).toEqual(["s-t1"]);
  });

  test("rejects a malformed kind", async () => {
    const bad = await tableRouter.request(`/${KIND_PDA}/rows?kind=TOKEN`);
    expect(bad.status).toBe(400);
    expect((await bad.json()).error).toBe("invalid kind");
  });
});

describe("/table/:pda/threads notify injection", () => {
  test("notify injects a new top-level note into the cached threads response", async () => {
    signatures = ["sig-note-a"];
    rowsBySig = new Map([
      ["sig-note-a", { __txSignature: "sig-note-a", id: "a", author: "alice", timestamp: 1, body: "first" }],
    ]);

    const first = await tableRouter.request(`/${TABLE_PDA}/threads`);
    expect(first.status).toBe(200);
    expect((await first.json()).threads.map((t: { op: Row }) => t.op.id)).toEqual(["a"]);

    rowsBySig.set("sig-note-b", { __txSignature: "sig-note-b", id: "b", author: "bob", timestamp: 2, body: "second" });
    const notified = await tableRouter.request(`/${TABLE_PDA}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: "sig-note-b" }),
    });
    expect(notified.status).toBe(200);

    const cached = await tableRouter.request(`/${TABLE_PDA}/threads`);
    const body = await cached.json();

    expect(body.cached).toBe(true);
    expect(body.count).toBe(2);
    expect(body.threads.map((t: { op: Row }) => t.op.id)).toEqual(["b", "a"]);
    expect(body.threads[0].totalReplies).toBe(0);
  });

  test("notify groups an injected reply under its parentId thread", async () => {
    signatures = ["sig-op-a"];
    rowsBySig = new Map([
      ["sig-op-a", { __txSignature: "sig-op-a", id: "a", author: "alice", timestamp: 1 }],
    ]);

    const first = await tableRouter.request(`/${TABLE_PDA}/threads?limit=50`);
    expect(first.status).toBe(200);

    rowsBySig.set("sig-reply-b", { __txSignature: "sig-reply-b", id: "b", author: "bob", timestamp: 2, meta: { parentId: "a" } });
    const notified = await tableRouter.request(`/${TABLE_PDA}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: "sig-reply-b" }),
    });
    expect(notified.status).toBe(200);

    const cached = await tableRouter.request(`/${TABLE_PDA}/threads?limit=50`);
    const body = await cached.json();

    expect(body.cached).toBe(true);
    expect(body.count).toBe(2);
    expect(body.threads).toHaveLength(1);
    expect(body.threads[0].op.id).toBe("a");
    expect(body.threads[0].totalReplies).toBe(1);
    expect(body.threads[0].replies.map((r: Row) => r.id)).toEqual(["b"]);
    expect(body.threads[0].replies[0].parentAuthor).toBe("alice");
  });

  test("row-less notify invalidates the cached threads response", async () => {
    signatures = ["sig-inv-a"];
    rowsBySig = new Map([
      ["sig-inv-a", { __txSignature: "sig-inv-a", id: "a", author: "alice", timestamp: 1 }],
    ]);

    const first = await tableRouter.request(`/${TABLE_PDA}/threads?limit=20`);
    expect(first.status).toBe(200);
    expect((await first.json()).cached).toBe(false);

    // Notify with no row payload and an unindexed sig → invalidation branch
    const notified = await tableRouter.request(`/${TABLE_PDA}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: "sig-inv-missing" }),
    });
    expect((await notified.json()).cached).toBe(false);

    signatures = ["sig-inv-b", "sig-inv-a"];
    rowsBySig.set("sig-inv-b", { __txSignature: "sig-inv-b", id: "b", author: "bob", timestamp: 2 });

    const fresh = await tableRouter.request(`/${TABLE_PDA}/threads?limit=20`);
    const body = await fresh.json();

    expect(body.cached).toBe(false);
    expect(body.threads.map((t: { op: Row }) => t.op.id)).toEqual(["b", "a"]);
  });

  test("in-flight background refresh keeps a concurrently notify-injected row", async () => {
    signatures = ["sig-race-a"];
    rowsBySig = new Map([
      ["sig-race-a", { __txSignature: "sig-race-a", id: "a", author: "alice", timestamp: 1 }],
    ]);

    // Cold fetch populates the cache with [a].
    const cold = await tableRouter.request(`/${TABLE_PDA}/threads?limit=50`);
    expect(cold.status).toBe(200);

    // Gate the RPC, then hit the cached entry: shouldRefresh passes and
    // launches a background fetchThreads that blocks on the gate,
    // simulating an in-flight refresh started before the notify below.
    let release!: () => void;
    signatureGate = new Promise<void>((resolve) => { release = resolve; });
    lastRefresh.clear(); // Make the cached entry eligible for refresh.
    const warm = await tableRouter.request(`/${TABLE_PDA}/threads?limit=50`);
    expect((await warm.json()).cached).toBe(true);
    expect(inflight.size).toBeGreaterThan(0);

    // /notify lands while that refresh is in flight and injects row b.
    rowsBySig.set("sig-race-b", { __txSignature: "sig-race-b", id: "b", author: "bob", timestamp: 2 });
    const notified = await tableRouter.request(`/${TABLE_PDA}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: "sig-race-b" }),
    });
    expect(notified.status).toBe(200);

    const afterNotify = await tableRouter.request(`/${TABLE_PDA}/threads?limit=50`);
    expect((await afterNotify.json()).threads.map((t: { op: Row }) => t.op.id)).toEqual(["b", "a"]);

    // The in-flight refresh resolves with the RPC-lagged signature list
    // (still only sig-race-a). It must merge, not wholesale-replace, so
    // the injected row survives; notify's lastRefresh stamp would otherwise
    // block the corrective refresh for 30s while the entry serves stale.
    release();
    signatureGate = null;
    await waitFor(() => inflight.size === 0);

    const afterRefresh = await tableRouter.request(`/${TABLE_PDA}/threads?limit=50`);
    const body = await afterRefresh.json();
    expect(body.threads.map((t: { op: Row }) => t.op.id)).toEqual(["b", "a"]);
    expect(body.count).toBe(2);
  });
});

// Real router, memory TTL and disk persistence; only chain reads are controlled.
// These scenarios establish local behavior, not the primary deployment's RPC error.
describe("notify durability across head-cache expiry", () => {
  for (const [label, failure, limit] of [
    ["successful chain verification", null, 50],
    ["RPC forbidden", new Error("403 Forbidden"), 20],
    ["RPC quota failure", new Error("429 Too Many Requests"), 10],
  ] as const) {
    test(label, async () => {
      const key = createHash("sha256").update(`${GAP_TABLE_PDA}:${limit}:`).digest("hex").slice(0, 24);
      const old = { __txSignature: "old-durable", value: "old" };
      const added = { __txSignature: "new-durable", value: "new" };
      await setDiskCache("rows", key, JSON.stringify({ tablePda: GAP_TABLE_PDA,
        rows: [old], count: 1, limit, before: null, nextCursor: null }));
      rowsBySig.set(added.__txSignature, added);
      singleRowError = failure;
      const notify = await tableRouter.request(`/${GAP_TABLE_PDA}/notify`, {
        method: "POST", headers: { "content-type": "application/json" },
        // The body row is ignored: only the chain read decides what is served.
        body: JSON.stringify({ txSignature: added.__txSignature, row: added }),
      });
      expect(notify.status).toBe(200);
      await waitFor(() => singleRowReads > 0);
      const immediate = await tableRouter.request(`/${GAP_TABLE_PDA}/rows?limit=${limit}`);
      expect((await immediate.json()).rows.some((r: Row) => r.__txSignature === "new-durable")).toBe(!failure);
      if (!failure) {
        await waitFor(async () => (await getDiskCache("rows", key))?.toString().includes("new-durable") === true);
      } else {
        expect((await getDiskCache("rows", key))?.toString()).not.toContain("new-durable");
      }
      const clock = spyOn(Date, "now").mockReturnValue(Date.now() + 61_000);
      try {
        expect(rowsCache.get(key)).toBeNull(); // Actual expiry, not just clear().
        const afterExpiry = await tableRouter.request(`/${GAP_TABLE_PDA}/rows?limit=${limit}`);
        const body = await afterExpiry.json();
        expect(body.cached).toBe(true);
        expect(body.rows.some((r: Row) => r.__txSignature === "new-durable")).toBe(!failure);
        expect(body.rows.some((r: Row) => r.__txSignature === "old-durable")).toBe(true);
      } finally {
        clock.mockRestore();
      }
      // Model a new process's empty memory while preserving the real disk cache.
      rowsCache.clear();
      const promoted = await tableRouter.request(`/${GAP_TABLE_PDA}/rows?limit=${limit}`);
      expect((await promoted.json()).rows.some((r: Row) => r.__txSignature === "new-durable")).toBe(!failure);
    });
  }
});

// A client that polls at or past the 60s memory TTL never gets a memory hit:
// every read is a disk promote. Regression for a head page that stayed 11h
// behind the chain while being read once a minute.
describe("disk-promoted head page catches up", () => {
  test("a row written without /notify reaches a slow poller", async () => {
    const limit = 7;
    const key = createHash("sha256").update(`${GAP_TABLE_PDA}:${limit}:`).digest("hex").slice(0, 24);
    const old = { __txSignature: "promote-old", value: "old" };
    const added = { __txSignature: "promote-new", value: "new" };
    await setDiskCache("rows", key, JSON.stringify({ tablePda: GAP_TABLE_PDA,
      rows: [old], count: 1, limit, before: null, nextCursor: null }));
    rowsBySig.set(added.__txSignature, added);
    signatures = [added.__txSignature, old.__txSignature];
    metaResponses = [meta(2)];

    const first = await tableRouter.request(`/${GAP_TABLE_PDA}/rows?limit=${limit}`);
    expect((await first.json()).rows.map((r: Row) => r.__txSignature)).toEqual(["promote-old"]);
    await waitFor(async () => (await getDiskCache("rows", key))?.toString().includes("promote-new") === true);

    rowsCache.clear(); // the next poll arrives after the memory entry expired
    const second = await tableRouter.request(`/${GAP_TABLE_PDA}/rows?limit=${limit}`);
    expect((await second.json()).rows.map((r: Row) => r.__txSignature)).toEqual(["promote-new", "promote-old"]);
  });
});
