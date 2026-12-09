import { afterEach, beforeEach, describe, expect, mock, test } from "bun:test";
import { Keypair } from "@solana/web3.js";
import { Hono } from "hono";
import bs58 from "bs58";

import "./helpers/cache-fixture";
import { decodeAssetData } from "../src/chain/solana/reader";
import { getDiskCache, getMediaDiskMeta, setDiskCache } from "../src/cache";
import { blockContent, unblockContent } from "../src/cache/moderation";
import { enqueueRpc, getQueueConfig, setQueueConfig, type Priority } from "../src/chain/rpc-queue";
import type { MediaChain } from "../src/routes/media";

type Row = Record<string, unknown>;
type SingleRowCall = { sig: string; preloaded: unknown; priority?: Priority };

let serial = 1;
function freshSolSig(): string {
  const buf = Buffer.alloc(64, (serial % 250) + 1);
  buf.writeUInt32BE(serial++, 0);
  return bs58.encode(buf);
}

function freshPda(): string {
  return Keypair.generate().publicKey.toBase58();
}

function deferred<T>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

let rowsBySig = new Map<string, Row | null>();
let outerTxBySig = new Map<string, { found: true; tx: any; err: unknown; accountKeys: string[]; signer?: string; blockTime?: number } | { found: false }>();
let singleRowHandlers = new Map<string, (call: SingleRowCall) => Promise<Row | null>>();
let singleRowCalls: SingleRowCall[] = [];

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
  fetchRecentSignatures: async () => [],
  readMultipleRows: async (sigs: string[]) => new Map(sigs.map((sig) => [sig, rowsBySig.get(sig) ?? null])),
  readOuterNotifyTx: async (sig: string) => outerTxBySig.get(sig) ?? undefined,
  readSingleRow: async (sig: string, preloaded?: unknown, priority?: Priority) => {
    const call: SingleRowCall = { sig, preloaded, priority };
    singleRowCalls.push(call);
    const handler = singleRowHandlers.get(sig);
    if (handler) return handler(call);
    return rowsBySig.get(sig) ?? null;
  },
  readStagedMedia: async () => null,
  decodeAssetData,
  isHeliusEnabled: () => false,
  HELIUS_RPC: null,
  heliusGetTransactionsForAddress: async () => [],
  readTableMeta: async () => null,
  getTableMetaCached: async () => null,
}));

const { tableRouter, rowsCache, indexCache, sliceCache, inflight: tableInflight, lastRefresh } = await import("../src/routes/table");
const {
  mediaRouter,
  mediaCache,
  prewarmMedia,
  getPrewarmStats,
  resetPrewarmState,
  MAX_PREWARM_CONCURRENCY,
  MAX_PREWARM_PENDING,
} = await import("../src/routes/media");
const mockedSolana = await import("../src/chain/solana");

function makeMediaApp() {
  const app = new Hono<{ Variables: { chain: MediaChain } }>();
  const chain: MediaChain = {
    kind: "solana",
    network: "solana",
    readSingleRow: (id, preloaded, priority) => mockedSolana.readSingleRow(id, preloaded, priority),
  };
  app.use("*", async (c, next) => {
    c.set("chain", chain);
    await next();
  });
  app.route("/media", mediaRouter);
  return { app, chain };
}

async function waitFor(check: () => boolean | Promise<boolean>, maxMs = 2000): Promise<void> {
  const deadline = Date.now() + maxMs;
  while (Date.now() < deadline) {
    if (await check()) return;
    await new Promise((r) => setTimeout(r, 10));
  }
  expect(await check()).toBe(true);
}

beforeEach(() => {
  rowsBySig.clear();
  outerTxBySig.clear();
  singleRowHandlers.clear();
  singleRowCalls = [];
  rowsCache.clear();
  indexCache.clear();
  sliceCache.clear();
  tableInflight.clear();
  lastRefresh.clear();
  mediaCache.clear();
  resetPrewarmState();
});

afterEach(() => {
  resetPrewarmState();
});

describe("POST /table/:tablePda/notify background media prewarm", () => {
  test("verified SolTube notify triggers non-blocking background prewarm and populates disk cache", async () => {
    const tablePda = freshPda();
    const rowSig = freshSolSig();
    const videoSrc = freshSolSig();
    const videoBytes = Buffer.from([0x00, 0x00, 0x00, 0x18, 0x66, 0x74, 0x79, 0x70]);
    const mediaGate = deferred<Row | null>();

    outerTxBySig.set(rowSig, { found: true, tx: {}, err: null, accountKeys: [tablePda] });
    rowsBySig.set(rowSig, {
      __txSignature: rowSig,
      src: videoSrc,
      title: "clip",
      poster: "data:image/webp;base64,UklGRg==",
      dur: 12,
    });
    singleRowHandlers.set(videoSrc, async () => mediaGate.promise);

    // Notify must return immediately before background media assembly resolves.
    const notifyRes = await tableRouter.request(`/${tablePda}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: rowSig }),
    });
    expect(notifyRes.status).toBe(200);
    expect(await notifyRes.json()).toEqual({ ok: true, cached: true });

    await waitFor(() => singleRowCalls.some((c) => c.sig === videoSrc));
    const mediaCall = singleRowCalls.find((c) => c.sig === videoSrc)!;
    expect(mediaCall.priority).toBe("background");

    mediaGate.resolve({ data: `data:video/mp4;base64,${videoBytes.toString("base64")}` });
    await waitFor(() => getPrewarmStats().completed === 1);
    const meta = await getMediaDiskMeta(videoSrc);
    expect(meta?.mime).toBe("video/mp4");
    expect(meta?.byteLength).toBe(videoBytes.length);

    // Subsequent GET /media/:id after restart serves straight from disk with 0 extra chain reads.
    mediaCache.clear();
    const { app } = makeMediaApp();
    const callsBefore = singleRowCalls.length;
    const res = await app.request(`/media/${videoSrc}`);
    expect(res.status).toBe(200);
    expect([...new Uint8Array(await res.arrayBuffer())]).toEqual([...videoBytes]);
    expect(singleRowCalls.length).toBe(callsBefore);
  });

  test("concurrent GET /media/:id shares the exact same inflight promise with notify prewarm", async () => {
    const tablePda = freshPda();
    const rowSig = freshSolSig();
    const videoSrc = freshSolSig();
    const gate = deferred<Row | null>();

    outerTxBySig.set(rowSig, { found: true, tx: {}, err: null, accountKeys: [tablePda] });
    rowsBySig.set(rowSig, { __txSignature: rowSig, src: videoSrc, poster: "data:image/png;base64,AA==", dur: 5 });
    singleRowHandlers.set(videoSrc, async () => gate.promise);

    await tableRouter.request(`/${tablePda}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: rowSig }),
    });
    await waitFor(() => singleRowCalls.some((c) => c.sig === videoSrc));

    const { app } = makeMediaApp();
    const getPromise = app.request(`/media/${videoSrc}`);
    gate.resolve({ body: "data:video/mp4;base64,AQIDBA==" });

    const res = await getPromise;
    expect(res.status).toBe(200);
    expect([...new Uint8Array(await res.arrayBuffer())]).toEqual([1, 2, 3, 4]);
    expect(singleRowCalls.filter((c) => c.sig === videoSrc).length).toBe(1);
  });

  test("already-cached media on disk or 451-blocked ID skips RPC completely", async () => {
    const { chain } = makeMediaApp();
    const cachedSrc = freshSolSig();
    await setDiskCache("media", cachedSrc, "data:video/mp4;base64,AQIDBA==");
    prewarmMedia(cachedSrc, chain);
    await waitFor(() => getPrewarmStats().active === 0 && getPrewarmStats().skipped >= 1);
    expect(singleRowCalls.some((c) => c.sig === cachedSrc)).toBe(false);

    const blockedSrc = freshSolSig();
    await blockContent({ id: blockedSrc, reason: "legal-hold" });
    try {
      prewarmMedia(blockedSrc, chain);
      await waitFor(() => getPrewarmStats().active === 0 && getPrewarmStats().skipped >= 2);
      expect(singleRowCalls.some((c) => c.sig === blockedSrc)).toBe(false);
    } finally {
      await unblockContent(blockedSrc);
    }
  });

  test("ignores spoofed body rows, failed/wrong-table outer txs, non-SolTube rows, invalid src, and self-references", async () => {
    const tablePda = freshPda();
    const spoofedSrc = freshSolSig();
    const rowSig1 = freshSolSig();

    // 1. Chain row is a plain text post; body tries to inject fake src.
    outerTxBySig.set(rowSig1, { found: true, tx: {}, err: null, accountKeys: [tablePda] });
    rowsBySig.set(rowSig1, { __txSignature: rowSig1, text: "hello" });
    await tableRouter.request(`/${tablePda}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: rowSig1, row: { src: spoofedSrc, poster: "x", dur: 3 } }),
    });

    // 2. Wrong-table outer tx is rejected 403 and never triggers prewarm.
    const rowSig2 = freshSolSig();
    const otherPda = freshPda();
    outerTxBySig.set(rowSig2, { found: true, tx: {}, err: null, accountKeys: [otherPda] });
    rowsBySig.set(rowSig2, { __txSignature: rowSig2, src: spoofedSrc, poster: "x", dur: 3 });
    const rejected = await tableRouter.request(`/${tablePda}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: rowSig2 }),
    });
    expect(rejected.status).toBe(403);

    // 3. Self-reference src === txSig ignored.
    const rowSig3 = freshSolSig();
    outerTxBySig.set(rowSig3, { found: true, tx: {}, err: null, accountKeys: [tablePda] });
    rowsBySig.set(rowSig3, { __txSignature: rowSig3, src: rowSig3, poster: "x", dur: 3 });
    await tableRouter.request(`/${tablePda}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: rowSig3 }),
    });

    await new Promise((r) => setTimeout(r, 30));
    expect(singleRowCalls.some((c) => c.sig === spoofedSrc)).toBe(false);
    expect(getPrewarmStats().scheduled).toBe(0);
  });

  test("bounded concurrency cap limits active work and drops excess bursts cleanly", async () => {
    const { chain } = makeMediaApp();
    const gates: Array<ReturnType<typeof deferred<Row | null>>> = [];
    const total = MAX_PREWARM_CONCURRENCY + MAX_PREWARM_PENDING + 3;
    const sigs = Array.from({ length: total }, () => freshSolSig());
    let inFlight = 0;
    let peak = 0;

    for (const sig of sigs) {
      const g = deferred<Row | null>();
      gates.push(g);
      singleRowHandlers.set(sig, async () => {
        inFlight++;
        peak = Math.max(peak, inFlight);
        try {
          return await g.promise;
        } finally {
          inFlight--;
        }
      });
      prewarmMedia(sig, chain);
    }

    const midStats = getPrewarmStats();
    expect(midStats.active).toBe(MAX_PREWARM_CONCURRENCY);
    expect(midStats.pending).toBe(MAX_PREWARM_PENDING);
    expect(midStats.dropped).toBe(3);

    for (const g of gates) g.resolve({ body: "data:video/mp4;base64,AQIDBA==" });
    await waitFor(() => getPrewarmStats().active === 0 && getPrewarmStats().pending === 0);
    expect(peak).toBeLessThanOrEqual(MAX_PREWARM_CONCURRENCY);
    expect(getPrewarmStats().completed).toBe(MAX_PREWARM_CONCURRENCY + MAX_PREWARM_PENDING);
  });

  test("swallows background RPC errors cleanly and rpc-queue prioritizes interactive ahead of background", async () => {
    const { chain } = makeMediaApp();
    const failSig = freshSolSig();
    singleRowHandlers.set(failSig, async () => {
      throw new Error("RPC 503");
    });
    prewarmMedia(failSig, chain);
    await waitFor(() => getPrewarmStats().active === 0 && getPrewarmStats().failed === 1);
    expect(await getDiskCache("media", failSig)).toBeNull();

    const orig = getQueueConfig();
    try {
      setQueueConfig({ concurrency: 1, minTimeMs: 0, maxDepth: 100 });
      const blocker = deferred<void>();
      const order: string[] = [];
      const p0 = enqueueRpc("interactive", () => blocker.promise);
      const pBg = enqueueRpc("background", async () => { order.push("background"); });
      const pInt = enqueueRpc("interactive", async () => { order.push("interactive"); });
      blocker.resolve();
      await Promise.all([p0, pBg, pInt]);
      expect(order).toEqual(["interactive", "background"]);
    } finally {
      setQueueConfig(orig);
    }
  });
});
