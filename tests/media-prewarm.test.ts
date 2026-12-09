import { afterEach, beforeEach, describe, expect, mock, test } from "bun:test";
import { Keypair } from "@solana/web3.js";
import { Hono } from "hono";
import bs58 from "bs58";

import "./helpers/cache-fixture";
// Preserve the real pure decoder: Bun module mocks apply process-wide across
// test files, so spread all real exports and override only chain reads.
import { decodeAssetData } from "../src/chain/solana/reader";
import { getDiskCache, getMediaDiskMeta, setDiskCache } from "../src/cache";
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
  readSingleRow: async (sig: string, preloaded?: unknown, priority?: Priority) => {
    const call: SingleRowCall = { sig, preloaded, priority };
    singleRowCalls.push(call);
    const handler = singleRowHandlers.get(sig);
    if (handler) return handler(call);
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
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
  expect(await check()).toBe(true);
}

const VALID_VIDEO_BYTES = Buffer.from([1, 2, 3, 4]);
const VALID_VIDEO_BODY = "data:video/mp4;base64,AQIDBA==";

beforeEach(() => {
  rowsBySig = new Map();
  singleRowHandlers = new Map();
  singleRowCalls = [];
  rowsCache.clear();
  indexCache.clear();
  sliceCache.clear();
  tableInflight.clear();
  lastRefresh.clear();
  mediaCache.clear();
  resetPrewarmState();
});

afterEach(async () => {
  await waitFor(() => getPrewarmStats().active === 0 && getPrewarmStats().pending === 0);
});

describe("POST /table/:tablePda/notify background media prewarm", () => {
  test("verified SolTube notify triggers non-blocking background prewarm and populates disk cache", async () => {
    const pda = freshPda();
    const listingSig = freshSolSig();
    const videoSig = freshSolSig();
    const videoGate = deferred<Row | null>();

    rowsBySig.set(listingSig, {
      __txSignature: listingSig,
      src: videoSig,
      title: "1080p clip",
      poster: "data:image/webp;base64,UklGRg==",
      dur: 120,
      res: 1080,
      size: 25_721_234,
      who: "creator",
    });
    singleRowHandlers.set(videoSig, () => videoGate.promise);

    // /notify must resolve 200 immediately while the video assembly is still gated.
    let videoResolved = false;
    const notifyRes = await tableRouter.request(`/${pda}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: listingSig }),
    });
    expect(notifyRes.status).toBe(200);
    expect(await notifyRes.json()).toEqual({ ok: true, cached: true });
    expect(videoResolved).toBe(false);

    // Prewarm runs asynchronously at "background" priority so interactive RPC is never starved.
    await waitFor(() => singleRowCalls.some((c) => c.sig === videoSig));
    const listingCall = singleRowCalls.find((c) => c.sig === listingSig);
    const videoCall = singleRowCalls.find((c) => c.sig === videoSig);
    expect(listingCall?.priority).toBeUndefined();
    expect(videoCall?.priority).toBe("background");

    videoResolved = true;
    videoGate.resolve({ body: VALID_VIDEO_BODY });
    await waitFor(() => getPrewarmStats().active === 0 && getPrewarmStats().completed === 1);

    // Disk cache must now hold the decoded binary payload + metadata. Clearing memory simulates a restart.
    const onDisk = await getDiskCache("media", videoSig, "solana");
    expect(onDisk?.equals(VALID_VIDEO_BYTES)).toBe(true);
    const meta = await getMediaDiskMeta(videoSig, "solana");
    expect(meta?.mime).toBe("video/mp4");
    expect(meta?.byteLength).toBe(VALID_VIDEO_BYTES.length);

    mediaCache.clear();
    const { app } = makeMediaApp();
    const rangeRes = await app.request(`/media/${videoSig}`, { headers: { Range: "bytes=1-2" } });
    expect(rangeRes.status).toBe(206);
    expect(rangeRes.headers.get("Content-Type")).toBe("video/mp4");
    expect(rangeRes.headers.get("Content-Range")).toBe("bytes 1-2/4");
    expect([...new Uint8Array(await rangeRes.arrayBuffer())]).toEqual([2, 3]);
    // Still only 1 chain read for the video (from the prewarm, none from GET /media).
    expect(singleRowCalls.filter((c) => c.sig === videoSig)).toHaveLength(1);
  });

  test("concurrent GET /media/:id shares the exact same inflight promise with notify prewarm", async () => {
    const pda = freshPda();
    const listingSig = freshSolSig();
    const videoSig = freshSolSig();
    const videoGate = deferred<Row | null>();

    rowsBySig.set(listingSig, {
      __txSignature: listingSig,
      src: videoSig,
      poster: "data:image/webp;base64,UklGRg==",
      dur: 42,
    });
    singleRowHandlers.set(videoSig, () => videoGate.promise);

    const notifyRes = await tableRouter.request(`/${pda}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: listingSig }),
    });
    expect(notifyRes.status).toBe(200);

    // Wait until the background prewarm has entered readSingleRow.
    await waitFor(() => singleRowCalls.filter((c) => c.sig === videoSig).length === 1);

    // Launch multiple concurrent viewer requests while prewarm is still assembling chunks.
    const { app } = makeMediaApp();
    const viewerFull = app.request(`/media/${videoSig}`);
    const viewerRange = app.request(`/media/${videoSig}`, { headers: { Range: "bytes=0-1" } });
    const viewerDup = app.request(`/media/${videoSig}`);

    // Release the single underlying chain read.
    videoGate.resolve({ body: VALID_VIDEO_BODY });

    const [resFull, resRange, resDup] = await Promise.all([viewerFull, viewerRange, viewerDup]);
    expect(resFull.status).toBe(200);
    expect([...new Uint8Array(await resFull.arrayBuffer())]).toEqual([1, 2, 3, 4]);
    expect(resRange.status).toBe(206);
    expect(resRange.headers.get("Content-Range")).toBe("bytes 0-1/4");
    expect([...new Uint8Array(await resRange.arrayBuffer())]).toEqual([1, 2]);
    expect(resDup.status).toBe(200);
    expect([...new Uint8Array(await resDup.arrayBuffer())]).toEqual([1, 2, 3, 4]);

    await waitFor(() => getPrewarmStats().active === 0);
    // Exact deduplication: readSingleRow was called once across prewarm + 3 viewers.
    expect(singleRowCalls.filter((c) => c.sig === videoSig)).toHaveLength(1);
    expect((await getDiskCache("media", videoSig, "solana"))?.equals(VALID_VIDEO_BYTES)).toBe(true);
    expect((await getMediaDiskMeta(videoSig, "solana"))?.mime).toBe("video/mp4");
  });

  test("already-cached media in memory or on disk skips RPC completely", async () => {
    const pda = freshPda();
    const { app, chain } = makeMediaApp();

    // Case 1: already in mediaCache (memory)
    const memVideoSig = freshSolSig();
    const memListingSig = freshSolSig();
    rowsBySig.set(memVideoSig, { body: VALID_VIDEO_BODY });
    rowsBySig.set(memListingSig, { __txSignature: memListingSig, src: memVideoSig, dur: 10 });

    expect((await app.request(`/media/${memVideoSig}`)).status).toBe(200);
    expect(singleRowCalls.filter((c) => c.sig === memVideoSig)).toHaveLength(1);

    expect(prewarmMedia(memVideoSig, chain)).toBe(false);
    const notifyMem = await tableRouter.request(`/${pda}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: memListingSig }),
    });
    expect(notifyMem.status).toBe(200);
    await waitFor(() => getPrewarmStats().active === 0);
    expect(singleRowCalls.filter((c) => c.sig === memVideoSig)).toHaveLength(1);

    // Case 2: not in memory (post-restart), but already persisted on disk
    const diskVideoSig = freshSolSig();
    const diskListingSig = freshSolSig();
    await setDiskCache("media", diskVideoSig, VALID_VIDEO_BODY, "solana");
    mediaCache.clear();
    rowsBySig.set(diskListingSig, { __txSignature: diskListingSig, src: diskVideoSig, res: "1280x720" });

    const notifyDisk = await tableRouter.request(`/${pda}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: diskListingSig }),
    });
    expect(notifyDisk.status).toBe(200);
    await waitFor(() => getPrewarmStats().active === 0 && getPrewarmStats().skipped > 0);
    // Zero RPC calls for media already present on disk.
    expect(singleRowCalls.filter((c) => c.sig === diskVideoSig)).toHaveLength(0);
    expect(mediaCache.get(`solana:media:${diskVideoSig}`)).toBeNull();
  });

  test("ignores spoofed body rows, non-SolTube rows, invalid src, and self-references", async () => {
    const pda = freshPda();
    const attackerVideoSig = freshSolSig();
    rowsBySig.set(attackerVideoSig, { body: VALID_VIDEO_BODY });

    // 1. Unverified txSignature with spoofed SolTube body.row must NEVER trigger prewarm.
    const fakeListingSig = freshSolSig();
    const resUnverified = await tableRouter.request(`/${pda}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        txSignature: fakeListingSig,
        row: { src: attackerVideoSig, poster: "data:image/webp;base64,UklGRg==", dur: 10 },
      }),
    });
    expect(resUnverified.status).toBe(200);
    expect(await resUnverified.json()).toEqual({ ok: true, cached: false });

    // 2. Verified non-SolTube row with spoofed body.row must ignore body.row.
    const noteSig = freshSolSig();
    rowsBySig.set(noteSig, { __txSignature: noteSig, id: "note-1", body: "plain text note" });
    const resNote = await tableRouter.request(`/${pda}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        txSignature: noteSig,
        row: { src: attackerVideoSig, poster: "data:image/webp;base64,UklGRg==" },
      }),
    });
    expect(resNote.status).toBe(200);
    expect(await resNote.json()).toEqual({ ok: true, cached: true });

    // 3. Verified row carrying a generic `src` without SolTube media fields.
    const genericSrcSig = freshSolSig();
    rowsBySig.set(genericSrcSig, { __txSignature: genericSrcSig, src: attackerVideoSig, note: "reference" });
    expect((await tableRouter.request(`/${pda}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: genericSrcSig }),
    })).status).toBe(200);

    // 4. Verified SolTube-shaped rows with invalid src values or self-reference.
    const invalidSrcValues: unknown[] = [
      "https://evil.invalid/video.mp4",
      "not-a-signature",
      freshPda(), // 32-byte pubkey, not a 64-byte tx signature (< 80 chars)
      "0x" + "ab".repeat(32),
      12345,
      null,
    ];
    for (const badSrc of invalidSrcValues) {
      const sig = freshSolSig();
      rowsBySig.set(sig, { __txSignature: sig, src: badSrc, poster: "data:image/webp;base64,UklGRg==", dur: 5 });
      const res = await tableRouter.request(`/${pda}/notify`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ txSignature: sig }),
      });
      expect(res.status).toBe(200);
    }

    // Self-referential row (src === txSignature).
    const selfSig = freshSolSig();
    rowsBySig.set(selfSig, { __txSignature: selfSig, src: selfSig, poster: "data:image/webp;base64,UklGRg==" });
    expect((await tableRouter.request(`/${pda}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: selfSig }),
    })).status).toBe(200);

    await waitFor(() => getPrewarmStats().active === 0);
    expect(getPrewarmStats().scheduled).toBe(0);
    expect(singleRowCalls.filter((c) => c.sig === attackerVideoSig)).toHaveLength(0);

    // 5. Verified SolTube rows without poster (e.g. only size or numeric res like 1080) still prewarm.
    const noPosterVideoSig = freshSolSig();
    const noPosterListingSig = freshSolSig();
    rowsBySig.set(noPosterVideoSig, { data: VALID_VIDEO_BODY });
    rowsBySig.set(noPosterListingSig, { __txSignature: noPosterListingSig, src: noPosterVideoSig, size: 1024 });
    expect((await tableRouter.request(`/${pda}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: noPosterListingSig }),
    })).status).toBe(200);
    await waitFor(() => getPrewarmStats().active === 0 && getPrewarmStats().completed === 1);
    expect((await getDiskCache("media", noPosterVideoSig, "solana"))?.equals(VALID_VIDEO_BYTES)).toBe(true);

    const numericResVideoSig = freshSolSig();
    const numericResListingSig = freshSolSig();
    rowsBySig.set(numericResVideoSig, { body: VALID_VIDEO_BODY });
    rowsBySig.set(numericResListingSig, { __txSignature: numericResListingSig, src: numericResVideoSig, res: 1080 });
    expect((await tableRouter.request(`/${pda}/notify`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ txSignature: numericResListingSig }),
    })).status).toBe(200);
    await waitFor(() => getPrewarmStats().active === 0 && getPrewarmStats().completed === 2);
    expect((await getDiskCache("media", numericResVideoSig, "solana"))?.equals(VALID_VIDEO_BYTES)).toBe(true);
  });

  test("rejects missing, non-media, malformed, and oversized payloads without caching or failing notify", async () => {
    const pda = freshPda();
    const badPayloads: Array<Row | null> = [
      null,
      { body: "data:text/html;base64,AA==" },
      { body: "data:image/svg+xml;base64,AA==" },
      { body: "data:video/mp4;base64,A===" },
      { body: "data:video/mp4;base64,AB==" },
      { body: "data:video/mp4;base64," },
      { body: "https://private.invalid/video.mp4" },
      { body: 42 },
      { body: "A".repeat(Math.ceil(100 * 1024 * 1024 / 3) * 4 + 1) },
    ];

    const mediaSigs: string[] = [];
    for (const payload of badPayloads) {
      const listingSig = freshSolSig();
      const mediaSig = freshSolSig();
      mediaSigs.push(mediaSig);
      rowsBySig.set(listingSig, { __txSignature: listingSig, src: mediaSig, dur: 12 });
      rowsBySig.set(mediaSig, payload);

      const res = await tableRouter.request(`/${pda}/notify`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ txSignature: listingSig }),
      });
      expect(res.status).toBe(200);
      expect(await res.json()).toEqual({ ok: true, cached: true });
    }

    await waitFor(() => getPrewarmStats().active === 0 && getPrewarmStats().pending === 0);
    expect(getPrewarmStats().completed).toBe(0);
    expect(getPrewarmStats().failed).toBe(badPayloads.length);

    for (const mediaSig of mediaSigs) {
      expect(mediaCache.get(`solana:media:${mediaSig}`)).toBeNull();
      expect(await getDiskCache("media", mediaSig, "solana")).toBeNull();
    }
  });

  test("bounded concurrency cap limits active work, drops excess bursts, and does not block interactive GET", async () => {
    const totalBurst = MAX_PREWARM_CONCURRENCY + MAX_PREWARM_PENDING + 10;
    const expectedAccepted = MAX_PREWARM_CONCURRENCY + MAX_PREWARM_PENDING;
    const ids = Array.from({ length: totalBurst }, () => freshSolSig());
    const gates = new Map(ids.map((id) => [id, deferred<Row | null>()]));

    let currentConcurrent = 0;
    let peakConcurrent = 0;
    const chainReads = new Map<string, number>();

    const chain: MediaChain = {
      kind: "solana",
      network: "solana",
      readSingleRow: async (id, _preloaded, priority) => {
        chainReads.set(id, (chainReads.get(id) ?? 0) + 1);
        if (priority === "background") {
          currentConcurrent++;
          if (currentConcurrent > peakConcurrent) peakConcurrent = currentConcurrent;
          try {
            return await gates.get(id)!.promise;
          } finally {
            currentConcurrent--;
          }
        }
        return { body: VALID_VIDEO_BODY };
      },
    };

    const acceptedFlags = ids.map((id) => prewarmMedia(id, chain));
    expect(acceptedFlags.filter(Boolean)).toHaveLength(expectedAccepted);
    expect(acceptedFlags.slice(0, expectedAccepted).every(Boolean)).toBe(true);
    expect(acceptedFlags.slice(expectedAccepted).every((v) => v === false)).toBe(true);

    // Duplicate prewarm for an already-active or already-queued id is ignored.
    expect(prewarmMedia(ids[0], chain)).toBe(false);
    expect(prewarmMedia(ids[MAX_PREWARM_CONCURRENCY], chain)).toBe(false);

    await waitFor(() => currentConcurrent === MAX_PREWARM_CONCURRENCY);
    expect(getPrewarmStats().active).toBe(MAX_PREWARM_CONCURRENCY);
    expect(getPrewarmStats().pending).toBe(MAX_PREWARM_PENDING);
    expect(getPrewarmStats().dropped).toBe(10);

    // An interactive GET /media/:id for a queued item runs immediately without
    // waiting behind the blocked prewarm slots, and prewarm later skips it cleanly.
    const queuedId = ids[MAX_PREWARM_CONCURRENCY];
    const app = new Hono<{ Variables: { chain: MediaChain } }>();
    app.use("*", async (c, next) => { c.set("chain", chain); await next(); });
    app.route("/media", mediaRouter);

    const interactiveRes = await app.request(`/media/${queuedId}`);
    expect(interactiveRes.status).toBe(200);
    expect(chainReads.get(queuedId)).toBe(1);

    // Release all accepted prewarm gates in waves and verify peak concurrency stays bounded.
    for (const id of ids.slice(0, expectedAccepted)) {
      gates.get(id)!.resolve({ body: VALID_VIDEO_BODY });
    }
    await waitFor(() => getPrewarmStats().active === 0 && getPrewarmStats().pending === 0);

    expect(peakConcurrent).toBeLessThanOrEqual(MAX_PREWARM_CONCURRENCY);
    // Queued item already warmed by interactive GET was NOT fetched a second time.
    expect(chainReads.get(queuedId)).toBe(1);
    // Dropped items never touched RPC.
    for (const droppedId of ids.slice(expectedAccepted)) {
      expect(chainReads.get(droppedId)).toBeUndefined();
    }
    // Accepted items landed on disk as raw decoded binary.
    for (const acceptedId of ids.slice(0, expectedAccepted)) {
      expect((await getDiskCache("media", acceptedId, "solana"))?.equals(VALID_VIDEO_BYTES)).toBe(true);
    }
  });

  test("swallows background RPC errors cleanly with zero unhandled rejections and releases slots", async () => {
    const unhandled: unknown[] = [];
    const onUnhandled = (reason: unknown) => { unhandled.push(reason); };
    process.on("unhandledRejection", onUnhandled);

    try {
      const pda = freshPda();
      const listingSig = freshSolSig();
      const failingVideoSig = freshSolSig();
      rowsBySig.set(listingSig, { __txSignature: listingSig, src: failingVideoSig, dur: 30 });
      singleRowHandlers.set(failingVideoSig, async () => {
        throw new Error("429 Too Many Requests");
      });

      const notifyRes = await tableRouter.request(`/${pda}/notify`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ txSignature: listingSig }),
      });
      expect(notifyRes.status).toBe(200);
      expect(await notifyRes.json()).toEqual({ ok: true, cached: true });

      // Also test a chain wrapper that throws synchronously inside readSingleRow.
      const syncFailSig = freshSolSig();
      const syncFailChain: MediaChain = {
        kind: "solana",
        network: "solana",
        readSingleRow: () => {
          throw new Error("synchronous RPC failure");
        },
      };
      expect(prewarmMedia(syncFailSig, syncFailChain)).toBe(true);

      await waitFor(() => getPrewarmStats().active === 0 && getPrewarmStats().failed === 2);

      // Verify concurrency slots were not leaked: a follow-up valid prewarm succeeds.
      const healthySig = freshSolSig();
      rowsBySig.set(healthySig, { body: VALID_VIDEO_BODY });
      const { chain } = makeMediaApp();
      expect(prewarmMedia(healthySig, chain)).toBe(true);
      await waitFor(() => getPrewarmStats().active === 0 && getPrewarmStats().completed === 1);

      expect((await getDiskCache("media", healthySig, "solana"))?.equals(VALID_VIDEO_BYTES)).toBe(true);
      expect(await getDiskCache("media", failingVideoSig, "solana")).toBeNull();
      expect(unhandled).toEqual([]);
    } finally {
      process.off("unhandledRejection", onUnhandled);
    }
  });

  test("rpc-queue dispatches interactive work ahead of queued background prewarm work", async () => {
    const prev = getQueueConfig();
    const blocker = deferred<void>();
    const order: string[] = [];
    setQueueConfig({ concurrency: 1, minTimeMs: 0 });
    try {
      const hold = enqueueRpc("interactive", async () => {
        order.push("hold");
        await blocker.promise;
      });
      const bg = enqueueRpc("background", async () => {
        order.push("background");
      });
      const interactive = enqueueRpc("interactive", async () => {
        order.push("interactive");
      });
      blocker.resolve();
      await Promise.all([hold, bg, interactive]);
      expect(order).toEqual(["hold", "interactive", "background"]);
    } finally {
      setQueueConfig(prev);
    }
  });
});
