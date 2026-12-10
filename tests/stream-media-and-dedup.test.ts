import { afterEach, describe, expect, test } from "bun:test";
import "./helpers/cache-fixture";
import { Database } from "bun:sqlite";
import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import { mkdtemp, readFile, readdir, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { Hono } from "hono";
import bs58 from "bs58";
import {
  INLINE_MEDIA_MAX_BYTES,
  STREAM_DECODE_CHUNK_CHARS,
  ensureDedupSchema,
  formatContentDigest,
  formatIqDigest,
  getDedupStats,
  getMaxEncodedBase64Chars,
  getMaxMediaBytes,
  getMaxMediaMib,
  getMediaDiskMeta,
  mediaPathsFor,
  removeDedupEntriesForTx,
  setDiskCache,
  streamMediaToDisk,
} from "../src/cache";
import { getDb, removeEntry } from "../src/cache/store";
import { storeKey } from "../src/cache/disk";
import { mediaCache, mediaRouter, type MediaChain } from "../src/routes/media";
import { dedupRouter } from "../src/routes/dedup";
import { isReservedGatewayPath } from "../src/site-hosts";

let serial = 10_000;
function freshSolSig(): string {
  const buf = Buffer.alloc(64, (serial % 250) + 1);
  buf.writeUInt32BE(serial++, 0);
  return bs58.encode(buf);
}

function makePatternBuffer(length: number, seed: number): Buffer {
  const buf = Buffer.allocUnsafe(length);
  let state = seed >>> 0;
  for (let i = 0; i < length; i++) {
    state = (Math.imul(state, 1664525) + 1013904223) >>> 0;
    buf[i] = (state >>> 24) & 0xff;
  }
  return buf;
}

function sha256Hex(buf: Uint8Array): string {
  return createHash("sha256").update(buf).digest("hex");
}

function makeApp(chain: MediaChain) {
  const app = new Hono<{ Variables: { chain: MediaChain } }>();
  app.use("/media/*", async (c, next) => {
    c.set("chain", chain);
    await next();
  });
  app.route("/media", mediaRouter);
  app.route("/dedup", dedupRouter);
  return app;
}

const origMaxMediaMib = process.env.IQ_MAX_MEDIA_MIB;

afterEach(() => {
  if (origMaxMediaMib === undefined) {
    delete process.env.IQ_MAX_MEDIA_MIB;
  } else {
    process.env.IQ_MAX_MEDIA_MIB = origMaxMediaMib;
  }
});

describe("Stream-to-Disk Media Engine, HLS, and SHA-256 Dedup Index", () => {
  test("large >8 MiB media streams to .bin + .meta.json without RAM caching and serves exact HTTP 206 Range + digests", async () => {
    const id = freshSolSig();
    // 10 MiB payload (> 8 MiB inline threshold, spans ~214 64-KiB decode chunks).
    const rawBytes = makePatternBuffer(10 * 1024 * 1024 + 137, 0x1a2b3c4d);
    const expectedHex = sha256Hex(rawBytes);
    const expectedContentDigest = formatContentDigest(expectedHex);
    const expectedIqDigest = formatIqDigest(expectedHex);
    const dataUrl = `data:video/mp4;name=concert_1080p.mp4;base64,${rawBytes.toString("base64")}`;

    let chainReads = 0;
    const chain: MediaChain = {
      kind: "solana",
      network: "solana",
      readSingleRow: async () => {
        chainReads++;
        return { body: dataUrl };
      },
    };
    const app = makeApp(chain);

    // 1. First request streams directly to disk and serves Range slice via Bun.file().slice().
    // Per RFC 9530, 206 carries Repr-Digest only (omitting full-file Content-Digest / X-IQ-Digest).
    const r1 = await app.request(`/media/${id}`, { headers: { Range: "bytes=0-1023" } });
    expect(r1.status).toBe(206);
    expect(r1.headers.get("Content-Type")).toBe("video/mp4");
    expect(r1.headers.get("Content-Disposition")).toBeNull();
    expect(r1.headers.get("Content-Range")).toBe(`bytes 0-1023/${rawBytes.length}`);
    expect(r1.headers.get("Content-Length")).toBe("1024");
    expect(r1.headers.get("Repr-Digest")).toBe(expectedContentDigest);
    expect(r1.headers.get("Content-Digest")).toBeNull();
    expect(r1.headers.get("X-IQ-Digest")).toBeNull();
    expect(r1.headers.get("Content-Security-Policy")).toBe("default-src 'none'; sandbox");
    expect(r1.headers.get("X-Content-Type-Options")).toBe("nosniff");
    expect(r1.headers.get("Access-Control-Expose-Headers")).toContain("Content-Digest");
    expect(r1.headers.get("Access-Control-Expose-Headers")).toContain("Repr-Digest");
    expect(r1.headers.get("Access-Control-Expose-Headers")).toContain("X-IQ-Digest");
    expect(Buffer.from(await r1.arrayBuffer()).equals(rawBytes.subarray(0, 1024))).toBe(true);
    expect(chainReads).toBe(1);

    // 2. Large media (> 8 MiB) must NOT be kept in mediaCache RAM!
    expect(rawBytes.length).toBeGreaterThan(INLINE_MEDIA_MAX_BYTES);
    expect(mediaCache.get(`solana:media:${id}`)).toBeNull();

    // 3. Raw .bin and tiny .meta.json exist on disk with exact metadata.
    const meta = await getMediaDiskMeta(id, "solana");
    expect(meta).not.toBeNull();
    expect(meta!.mime).toBe("video/mp4");
    expect(meta!.byteLength).toBe(rawBytes.length);
    expect(meta!.sha256).toBe(expectedHex);
    expect(meta!.binPath.endsWith(".bin")).toBe(true);
    expect(existsSync(meta!.binPath)).toBe(true);
    const metaPath = meta!.binPath.slice(0, -4) + ".meta.json";
    expect(existsSync(metaPath)).toBe(true);
    expect(JSON.parse(await readFile(metaPath, "utf8"))).toEqual({
      mime: "video/mp4",
      byteLength: rawBytes.length,
      sha256: expectedHex,
    });

    // 4. Subsequent mid-file Range, suffix Range, open-ended Range, 416, and full 200 serve from disk with 0 extra chain reads.
    const midStart = 5 * 1024 * 1024 + 77;
    const midEnd = midStart + 4095;
    const rMid = await app.request(`/media/${id}`, {
      headers: { Range: `bytes=${midStart}-${midEnd}` },
    });
    expect(rMid.status).toBe(206);
    expect(rMid.headers.get("Content-Range")).toBe(`bytes ${midStart}-${midEnd}/${rawBytes.length}`);
    expect(rMid.headers.get("Content-Length")).toBe("4096");
    expect(rMid.headers.get("Repr-Digest")).toBe(expectedContentDigest);
    expect(rMid.headers.get("Content-Digest")).toBeNull();
    expect(rMid.headers.get("X-IQ-Digest")).toBeNull();
    expect(Buffer.from(await rMid.arrayBuffer()).equals(rawBytes.subarray(midStart, midEnd + 1))).toBe(true);

    const rSuffix = await app.request(`/media/${id}`, { headers: { Range: "bytes=-512" } });
    expect(rSuffix.status).toBe(206);
    expect(rSuffix.headers.get("Content-Range")).toBe(
      `bytes ${rawBytes.length - 512}-${rawBytes.length - 1}/${rawBytes.length}`,
    );
    expect(Buffer.from(await rSuffix.arrayBuffer()).equals(rawBytes.subarray(rawBytes.length - 512))).toBe(true);

    const r416 = await app.request(`/media/${id}`, {
      headers: { Range: `bytes=${rawBytes.length + 100}-` },
    });
    expect(r416.status).toBe(416);
    expect(r416.headers.get("Content-Range")).toBe(`bytes */${rawBytes.length}`);
    expect(r416.headers.get("Repr-Digest")).toBe(expectedContentDigest);
    expect(r416.headers.get("Content-Digest")).toBeNull();
    expect(r416.headers.get("X-IQ-Digest")).toBeNull();

    const rFull = await app.request(`/media/${id}`);
    expect(rFull.status).toBe(200);
    expect(rFull.headers.get("Content-Length")).toBe(String(rawBytes.length));
    expect(rFull.headers.get("Repr-Digest")).toBe(expectedContentDigest);
    expect(rFull.headers.get("Content-Digest")).toBe(expectedContentDigest);
    expect(rFull.headers.get("X-IQ-Digest")).toBe(expectedIqDigest);
    expect(rFull.headers.get("X-IQ-Digest")).toBe(`sha256=${expectedHex}`);
    const fullDownloaded = Buffer.from(await rFull.arrayBuffer());
    expect(fullDownloaded.length).toBe(rawBytes.length);
    expect(sha256Hex(fullDownloaded)).toBe(expectedHex);

    expect(chainReads).toBe(1);
    expect(mediaCache.get(`solana:media:${id}`)).toBeNull();
  });

  test("live Bun.serve serves zero-copy Bun.file().slice() HTTP 206 ranges and /dedup/:sha256 over TCP", async () => {
    const id = freshSolSig();
    const rawBytes = makePatternBuffer(9 * 1024 * 1024 + 33, 0x77771111);
    const expectedHex = sha256Hex(rawBytes);
    const dataUrl = `data:video/mp4;base64,${rawBytes.toString("base64")}`;

    let reads = 0;
    const app = makeApp({
      kind: "solana",
      network: "solana",
      readSingleRow: async () => {
        reads++;
        return { body: dataUrl };
      },
    });

    const server = Bun.serve({ port: 0, fetch: app.fetch });
    try {
      const base = `http://127.0.0.1:${server.port}`;

      const res206 = await fetch(`${base}/media/${id}`, {
        headers: { Range: "bytes=4194304-4198399" },
      });
      expect(res206.status).toBe(206);
      expect(res206.headers.get("content-type")).toBe("video/mp4");
      expect(res206.headers.get("content-range")).toBe(`bytes 4194304-4198399/${rawBytes.length}`);
      expect(res206.headers.get("repr-digest")).toBe(formatContentDigest(expectedHex));
      expect(res206.headers.get("content-digest")).toBeNull();
      expect(res206.headers.get("x-iq-digest")).toBeNull();
      const slice = Buffer.from(await res206.arrayBuffer());
      expect(slice.equals(rawBytes.subarray(4194304, 4198400))).toBe(true);
      expect(reads).toBe(1);

      const res200 = await fetch(`${base}/media/${id}`);
      expect(res200.status).toBe(200);
      expect(res200.headers.get("repr-digest")).toBe(formatContentDigest(expectedHex));
      expect(res200.headers.get("content-digest")).toBe(formatContentDigest(expectedHex));
      expect(res200.headers.get("x-iq-digest")).toBe(`sha256=${expectedHex}`);
      await res200.arrayBuffer();
      expect(reads).toBe(1);

      const dedupRes = await fetch(`${base}/dedup/${expectedHex}`);
      expect(dedupRes.status).toBe(200);
      const dedupBody = (await dedupRes.json()) as Record<string, unknown>;
      expect(dedupBody.found).toBe(true);
      expect(dedupBody.txSig).toBe(id);
      expect(dedupBody.mime).toBe("video/mp4");
      expect(dedupBody.byteLength).toBe(rawBytes.length);
      expect(dedupBody.sha256).toBe(expectedHex);
    } finally {
      server.stop(true);
    }
  });

  test("streaming base64 decoder handles multi-chunk boundaries, padding modes, and rejects corrupt data with zero temp leaks", async () => {
    // Test exact 0, 1, and 2 padding byte lengths spanning multiple 64 KiB base64 chunks.
    for (const remainder of [0, 1, 2]) {
      const len = STREAM_DECODE_CHUNK_CHARS * 2 + remainder;
      const raw = makePatternBuffer(len, 0x5555 + remainder);
      const id = freshSolSig();
      const res = await streamMediaToDisk(id, "solana", `data:video/mp4;base64,${raw.toString("base64")}`);
      expect(res.ok).toBe(true);
      if (res.ok) {
        expect(res.media.byteLength).toBe(raw.length);
        expect(res.media.sha256).toBe(sha256Hex(raw));
        expect(res.media.bytes?.equals(raw)).toBe(true);
        const onDisk = await readFile(res.media.binPath);
        expect(onDisk.equals(raw)).toBe(true);
      }
    }

    // Corrupt character deep inside chunk #3 (past 128 KiB) -> 415, zero files or temp leaks!
    // 99_999 is a multiple of 3 so goodPrefix has zero trailing '=' padding.
    const goodPrefix = Buffer.alloc(99_999, 0xab).toString("base64");
    const badDeepId = freshSolSig();
    const badDeep = await streamMediaToDisk(
      badDeepId,
      "solana",
      `data:video/mp4;base64,${goodPrefix}AA!A`,
    );
    expect(badDeep.ok).toBe(false);
    if (!badDeep.ok) expect(badDeep.status).toBe(415);
    expect(await getMediaDiskMeta(badDeepId, "solana")).toBeNull();

    // Non-canonical trailing bits after multi-chunk prefix -> 422!
    const badPadId = freshSolSig();
    const badPad = await streamMediaToDisk(
      badPadId,
      "solana",
      `data:video/mp4;base64,${goodPrefix}AAB=`,
    );
    expect(badPad.ok).toBe(false);
    if (!badPad.ok) expect(badPad.status).toBe(422);
    expect(await getMediaDiskMeta(badPadId, "solana")).toBeNull();

    // Non-multiple-of-4 valid chars -> 422; excess padding or non-base64 -> 415.
    const badMod4 = await streamMediaToDisk(freshSolSig(), "solana", "data:video/mp4;base64,AAA");
    expect(badMod4.ok).toBe(false);
    if (!badMod4.ok) expect(badMod4.status).toBe(422);

    const badExcessPad = await streamMediaToDisk(freshSolSig(), "solana", "data:video/mp4;base64,A===");
    expect(badExcessPad.ok).toBe(false);
    if (!badExcessPad.ok) expect(badExcessPad.status).toBe(415);

    const badMidPad = await streamMediaToDisk(freshSolSig(), "solana", "data:video/mp4;base64,AA==AAAA");
    expect(badMidPad.ok).toBe(false);
    if (!badMidPad.ok) expect(badMidPad.status).toBe(415);

    // Ensure no orphaned .tmp files were left behind in the media cache directory.
    const mediaDir = dirname(mediaPathsFor("solana", badDeepId).binPath);
    const files = await readdir(mediaDir);
    expect(files.filter((f) => f.endsWith(".tmp"))).toEqual([]);
  });

  test("IQ_MAX_MEDIA_MIB enforces 413 above cap, serves 200/206 within raised cap, and clamps safely at 1024 MiB", async () => {
    // Default & clamping tests.
    delete process.env.IQ_MAX_MEDIA_MIB;
    expect(getMaxMediaMib()).toBe(100);
    expect(getMaxMediaBytes()).toBe(100 * 1024 * 1024);

    process.env.IQ_MAX_MEDIA_MIB = "2048";
    expect(getMaxMediaMib()).toBe(1024);
    expect(getMaxMediaBytes()).toBe(1024 * 1024 * 1024);

    process.env.IQ_MAX_MEDIA_MIB = "-5";
    expect(getMaxMediaMib()).toBe(100);

    process.env.IQ_MAX_MEDIA_MIB = "not-a-number";
    expect(getMaxMediaMib()).toBe(100);

    // Enforce 1 MiB cap: 1 MiB + 1 byte -> 413; exact 1 MiB -> 200/206.
    process.env.IQ_MAX_MEDIA_MIB = "1";
    expect(getMaxMediaBytes()).toBe(1024 * 1024);

    const overOneMib = makePatternBuffer(1024 * 1024 + 1, 0x2222);
    const overId = freshSolSig();
    const overApp = makeApp({
      kind: "solana",
      network: "solana",
      readSingleRow: async () => ({ body: `data:video/mp4;base64,${overOneMib.toString("base64")}` }),
    });
    const overRes = await overApp.request(`/media/${overId}`);
    expect(overRes.status).toBe(413);
    expect(await getMediaDiskMeta(overId, "solana")).toBeNull();
    // Rejected oversized upload must NOT enter dedup index.
    expect((await overApp.request(`/dedup/${sha256Hex(overOneMib)}`)).status).toBe(404);

    const exactOneMib = makePatternBuffer(1024 * 1024, 0x3333);
    const exactId = freshSolSig();
    const exactApp = makeApp({
      kind: "solana",
      network: "solana",
      readSingleRow: async () => ({ body: `data:video/mp4;base64,${exactOneMib.toString("base64")}` }),
    });
    const exactRes = await exactApp.request(`/media/${exactId}`, { headers: { Range: "bytes=0-63" } });
    expect(exactRes.status).toBe(206);
    expect(exactRes.headers.get("Content-Range")).toBe(`bytes 0-63/${exactOneMib.length}`);

    // Raise cap to 2 MiB -> the 1 MiB + 1 byte payload now succeeds with 200 and 206!
    process.env.IQ_MAX_MEDIA_MIB = "2";
    const allowedRes = await overApp.request(`/media/${overId}`);
    expect(allowedRes.status).toBe(200);
    expect(Buffer.from(await allowedRes.arrayBuffer()).equals(overOneMib)).toBe(true);

    const allowedRange = await overApp.request(`/media/${overId}`, { headers: { Range: "bytes=10-25" } });
    expect(allowedRange.status).toBe(206);
    expect(Buffer.from(await allowedRange.arrayBuffer()).equals(overOneMib.subarray(10, 26))).toBe(true);

    // Raise cap above legacy 100 MiB ceiling (e.g. 256 MiB) and confirm encoded threshold scales.
    process.env.IQ_MAX_MEDIA_MIB = "256";
    expect(getMaxMediaMib()).toBe(256);
    expect(getMaxEncodedBase64Chars()).toBe(Math.ceil((256 * 1024 * 1024) / 3) * 4);
  });

  test("HLS playlists (.m3u8) and segments (.ts) are served with passive sandbox CSP, nosniff, and digests while active HTML/SVG stay blocked", async () => {
    const playlistText = [
      "#EXTM3U",
      "#EXT-X-VERSION:3",
      "#EXT-X-TARGETDURATION:6",
      "#EXT-X-MEDIA-SEQUENCE:0",
      "#EXTINF:6.000,",
      "/media/seg0",
      "#EXT-X-ENDLIST",
      "",
    ].join("\n");
    const playlistBytes = Buffer.from(playlistText, "utf8");
    const playlistHex = sha256Hex(playlistBytes);
    const playlistId = freshSolSig();

    // Minimal valid-looking MPEG-TS 188-byte packet sequence starting with 0x47 sync bytes.
    const tsSegment = Buffer.alloc(188 * 16, 0xff);
    for (let pkt = 0; pkt < 16; pkt++) {
      tsSegment[pkt * 188] = 0x47;
      tsSegment[pkt * 188 + 1] = 0x40;
      tsSegment[pkt * 188 + 2] = pkt & 0xff;
      tsSegment[pkt * 188 + 3] = 0x10;
    }
    const tsHex = sha256Hex(tsSegment);
    const tsId = freshSolSig();

    const payloads = new Map<string, string>([
      [playlistId, `data:application/vnd.apple.mpegurl;name=master.m3u8;base64,${playlistBytes.toString("base64")}`],
      [tsId, `data:video/mp2t;name=seg000.ts;base64,${tsSegment.toString("base64")}`],
    ]);

    const app = makeApp({
      kind: "solana",
      network: "solana",
      readSingleRow: async (id) => (payloads.has(id) ? { body: payloads.get(id) } : null),
    });

    // Playlist .m3u8
    const resM3u8 = await app.request(`/media/${playlistId}`);
    expect(resM3u8.status).toBe(200);
    expect(resM3u8.headers.get("Content-Type")).toBe("application/vnd.apple.mpegurl");
    expect(resM3u8.headers.get("Content-Security-Policy")).toBe("default-src 'none'; sandbox");
    expect(resM3u8.headers.get("X-Content-Type-Options")).toBe("nosniff");
    expect(resM3u8.headers.get("Content-Disposition")).toBeNull();
    expect(resM3u8.headers.get("Repr-Digest")).toBe(formatContentDigest(playlistHex));
    expect(resM3u8.headers.get("Content-Digest")).toBe(formatContentDigest(playlistHex));
    expect(resM3u8.headers.get("X-IQ-Digest")).toBe(`sha256=${playlistHex}`);
    expect(await resM3u8.text()).toBe(playlistText);

    // Segment .ts (206 Range has Repr-Digest only; full 200 has Content-Digest + X-IQ-Digest + Repr-Digest)
    const resTs = await app.request(`/media/${tsId}`, { headers: { Range: "bytes=0-187" } });
    expect(resTs.status).toBe(206);
    expect(resTs.headers.get("Content-Type")).toBe("video/mp2t");
    expect(resTs.headers.get("Content-Security-Policy")).toBe("default-src 'none'; sandbox");
    expect(resTs.headers.get("X-Content-Type-Options")).toBe("nosniff");
    expect(resTs.headers.get("Content-Range")).toBe(`bytes 0-187/${tsSegment.length}`);
    expect(resTs.headers.get("Repr-Digest")).toBe(formatContentDigest(tsHex));
    expect(resTs.headers.get("Content-Digest")).toBeNull();
    expect(resTs.headers.get("X-IQ-Digest")).toBeNull();
    expect(Buffer.from(await resTs.arrayBuffer()).equals(tsSegment.subarray(0, 188))).toBe(true);

    const resTsFull = await app.request(`/media/${tsId}`);
    expect(resTsFull.status).toBe(200);
    expect(resTsFull.headers.get("Repr-Digest")).toBe(formatContentDigest(tsHex));
    expect(resTsFull.headers.get("Content-Digest")).toBe(formatContentDigest(tsHex));
    expect(resTsFull.headers.get("X-IQ-Digest")).toBe(`sha256=${tsHex}`);

    // Both HLS assets are automatically indexed in /dedup/:sha256.
    const dedupM3u8 = await app.request(`/dedup/${playlistHex}`);
    expect(dedupM3u8.status).toBe(200);
    expect(await dedupM3u8.json()).toMatchObject({
      found: true,
      txSig: playlistId,
      mime: "application/vnd.apple.mpegurl",
      byteLength: playlistBytes.length,
      sha256: playlistHex,
    });

    const dedupTs = await app.request(`/dedup/${tsHex}`);
    expect(dedupTs.status).toBe(200);
    expect(await dedupTs.json()).toMatchObject({
      found: true,
      txSig: tsId,
      mime: "video/mp2t",
      byteLength: tsSegment.length,
      sha256: tsHex,
    });

    // Active / XSS-capable MIME types remain strictly rejected (415).
    for (const dangerous of ["text/html", "image/svg+xml", "application/javascript", "application/xhtml+xml"]) {
      const badId = freshSolSig();
      const badApp = makeApp({
        kind: "solana",
        network: "solana",
        readSingleRow: async () => ({ body: `data:${dangerous};base64,PGh0bWw+PC9odG1sPg==` }),
      });
      expect((await badApp.request(`/media/${badId}`)).status).toBe(415);
    }
  });

  test("GET /dedup/:sha256 validates strict 64-char hex, handles hits/misses/staged ingest/legacy migration, and reserves /dedup path", async () => {
    expect(isReservedGatewayPath("/dedup")).toBe(true);
    expect(isReservedGatewayPath("/dedup/" + "a".repeat(64))).toBe(true);

    const unknownHash = "f".repeat(64);
    const app = makeApp({
      kind: "solana",
      network: "solana",
      readSingleRow: async () => null,
    });

    // Unknown valid 64-hex -> 404 { found: false }
    const miss = await app.request(`/dedup/${unknownHash}`);
    expect(miss.status).toBe(404);
    expect(miss.headers.get("Cache-Control")).toBe("no-store");
    expect(await miss.json()).toEqual({ found: false });

    // Invalid hex inputs -> 400
    for (const invalid of [
      "abc",
      "a".repeat(63),
      "a".repeat(65),
      "g".repeat(64),
      "0x" + "a".repeat(62),
      "0x" + "a".repeat(64),
      "not-a-valid-sha256-hash",
    ]) {
      const bad = await app.request(`/dedup/${invalid}`);
      expect(bad.status, `expected 400 for ${invalid}`).toBe(400);
    }

    // Verified Staged Ingest populates content_dedup automatically.
    const stagedBytes = makePatternBuffer(4096, 0x99887766);
    const stagedHex = sha256Hex(stagedBytes);
    const stagedSig = freshSolSig();
    let cleaned = false;
    const stagedApp = makeApp({
      kind: "solana",
      network: "solana",
      readSingleRow: async () => {
        throw new Error("should not fall back to readSingleRow when staged ingest succeeds");
      },
      readStagedMedia: async () => {
        const dataUrl = `data:image/webp;base64,${stagedBytes.toString("base64")}`;
        const stagedChunks = [dataUrl.slice(0, 17), dataUrl.slice(17)];
        return {
          body: stagedChunks,
          chunks: stagedChunks,
          metadata: "{}",
          sessionPda: "11111111111111111111111111111111",
          writerPubkey: "11111111111111111111111111111111",
          totalChunks: 2,
          sigAddressPages: 1,
          statusBatches: 0,
          cleanup: async () => {
            cleaned = true;
          },
        };
      },
    });

    const stagedRes = await stagedApp.request(`/media/${stagedSig}`);
    expect(stagedRes.status).toBe(200);
    expect(cleaned).toBe(true);
    expect(stagedRes.headers.get("Content-Digest")).toBe(formatContentDigest(stagedHex));
    expect(stagedRes.headers.get("X-IQ-Digest")).toBe(formatIqDigest(stagedHex));

    // Uppercase hex lookup normalizes to lowercase and matches canonical entry.
    const upperHit = await stagedApp.request(`/dedup/${stagedHex.toUpperCase()}`);
    expect(upperHit.status).toBe(200);
    expect(upperHit.headers.get("Cache-Control")).toBe("public, max-age=31536000, immutable");
    expect(await upperHit.json()).toMatchObject({
      found: true,
      txSig: stagedSig,
      mime: "image/webp",
      byteLength: stagedBytes.length,
      sha256: stagedHex,
      network: "solana",
    });

    // Optional ?network filter.
    expect((await stagedApp.request(`/dedup/${stagedHex}?network=solana`)).status).toBe(200);
    const wrongNet = await stagedApp.request(`/dedup/${stagedHex}?network=monad`);
    expect(wrongNet.status).toBe(404);
    expect(await wrongNet.json()).toEqual({ found: false });

    // Re-ingesting identical bytes under a second txSig keeps the first canonical txSig stable.
    const duplicateSig = freshSolSig();
    const dupApp = makeApp({
      kind: "solana",
      network: "solana",
      readSingleRow: async () => ({ body: `data:image/webp;base64,${stagedBytes.toString("base64")}` }),
    });
    expect((await dupApp.request(`/media/${duplicateSig}`)).status).toBe(200);
    const stillCanonical = (await (await dupApp.request(`/dedup/${stagedHex}`)).json()) as Record<string, unknown>;
    expect(stillCanonical.txSig).toBe(stagedSig);

    // Transparent legacy `.json` data-URL disk cache migration populates `.bin` + `.meta.json` + `/dedup/:sha256`.
    const legacyBytes = makePatternBuffer(512, 0xabcdef01);
    const legacyHex = sha256Hex(legacyBytes);
    const legacySig = freshSolSig();
    await setDiskCache(
      "media",
      legacySig,
      `data:audio/ogg;base64,${legacyBytes.toString("base64")}`,
      "solana",
    );
    mediaCache.clear();

    let legacyChainReads = 0;
    const legacyApp = makeApp({
      kind: "solana",
      network: "solana",
      readSingleRow: async () => {
        legacyChainReads++;
        return null;
      },
    });
    const legacyRes = await legacyApp.request(`/media/${legacySig}`);
    expect(legacyRes.status).toBe(200);
    expect(legacyChainReads).toBe(0);
    expect(legacyRes.headers.get("Content-Type")).toBe("audio/ogg");
    expect(legacyRes.headers.get("Content-Digest")).toBe(formatContentDigest(legacyHex));
    expect(legacyRes.headers.get("X-IQ-Digest")).toBe(formatIqDigest(legacyHex));
    expect(Buffer.from(await legacyRes.arrayBuffer()).equals(legacyBytes)).toBe(true);

    const migratedMeta = await getMediaDiskMeta(legacySig, "solana");
    expect(migratedMeta?.sha256).toBe(legacyHex);
    const legacyDedup = await legacyApp.request(`/dedup/${legacyHex}`);
    expect(legacyDedup.status).toBe(200);
    expect(await legacyDedup.json()).toMatchObject({
      found: true,
      txSig: legacySig,
      mime: "audio/ogg",
      byteLength: legacyBytes.length,
      sha256: legacyHex,
    });

    const stats = await getDedupStats();
    expect(stats.entries).toBeGreaterThanOrEqual(4);
    expect(stats.totalBytes).toBeGreaterThanOrEqual(stagedBytes.length + legacyBytes.length);
  });

  test("store eviction cleans up both .bin and .meta.json while preserving durable content_dedup index", async () => {
    const rawBytes = makePatternBuffer(2048, 0xdeadbeef);
    const hex = sha256Hex(rawBytes);
    const id = freshSolSig();

    const app = makeApp({
      kind: "solana",
      network: "solana",
      readSingleRow: async () => ({ body: `data:image/png;base64,${rawBytes.toString("base64")}` }),
    });
    expect((await app.request(`/media/${id}`)).status).toBe(200);

    const paths = mediaPathsFor("solana", id);
    expect(existsSync(paths.binPath)).toBe(true);
    expect(existsSync(paths.metaPath)).toBe(true);

    // Evict from disk cache LRU store -> both .bin and .meta.json must be removed.
    await removeEntry(storeKey("solana", "media", id));
    expect(existsSync(paths.binPath)).toBe(false);
    expect(existsSync(paths.metaPath)).toBe(false);

    // Durable content_dedup row remains intact (chain-truth never pruned).
    const dedupRes = await app.request(`/dedup/${hex}`);
    expect(dedupRes.status).toBe(200);
    expect(await dedupRes.json()).toMatchObject({
      found: true,
      txSig: id,
      mime: "image/png",
      byteLength: rawBytes.length,
      sha256: hex,
    });

    // Verify SQLite content_dedup table schema directly.
    const db = await getDb();
    const cols = db
      .query<{ name: string; pk: number }, []>("PRAGMA table_info(content_dedup)")
      .all();
    expect(cols.map((c) => c.name)).toEqual([
      "sha256",
      "network",
      "tx_sig",
      "mime",
      "byte_length",
      "indexed_at",
    ]);
    expect(cols.find((c) => c.name === "sha256")?.pk).toBe(1);
    expect(cols.find((c) => c.name === "network")?.pk).toBe(2);
  });

  test("composite (sha256, network) PK isolates solana vs robinhood dedup entries and purges cleanly by txSig", async () => {
    const sharedBytes = makePatternBuffer(1536, 0x13572468);
    const sharedSha = sha256Hex(sharedBytes);
    const dataUrl = `data:video/mp4;base64,${sharedBytes.toString("base64")}`;

    const solId = freshSolSig();
    const robinhoodId = `0x${createHash("sha256").update("robinhood-tx-1").digest("hex")}`;

    const solStream = await streamMediaToDisk(solId, "solana", dataUrl);
    expect(solStream.ok).toBe(true);
    await new Promise((resolve) => setTimeout(resolve, 5));
    const robinhoodStream = await streamMediaToDisk(robinhoodId, "robinhood", dataUrl);
    expect(robinhoodStream.ok).toBe(true);

    const app = makeApp({
      kind: "solana",
      network: "solana",
      readSingleRow: async () => null,
    });

    // Both networks resolve independently for the exact same SHA-256.
    const solRes = await app.request(`/dedup/${sharedSha}?network=solana`);
    expect(solRes.status).toBe(200);
    expect(await solRes.json()).toMatchObject({
      found: true,
      network: "solana",
      txSig: solId,
      sha256: sharedSha,
      byteLength: sharedBytes.length,
    });

    const robinhoodRes = await app.request(`/dedup/${sharedSha}?network=robinhood`);
    expect(robinhoodRes.status).toBe(200);
    expect(await robinhoodRes.json()).toMatchObject({
      found: true,
      network: "robinhood",
      txSig: robinhoodId,
      sha256: sharedSha,
      byteLength: sharedBytes.length,
    });

    // Network-less lookup deterministically selects the earliest entry (solana).
    const anyRes = await app.request(`/dedup/${sharedSha}`);
    expect(anyRes.status).toBe(200);
    expect(await anyRes.json()).toMatchObject({ found: true, network: "solana", txSig: solId });

    // Purging the Solana txSig removes ONLY the Solana entry and preserves robinhood.
    await removeDedupEntriesForTx(solId);
    expect((await app.request(`/dedup/${sharedSha}?network=solana`)).status).toBe(404);
    const robinhoodAfter = await app.request(`/dedup/${sharedSha}?network=robinhood`);
    expect(robinhoodAfter.status).toBe(200);
    expect(await robinhoodAfter.json()).toMatchObject({ found: true, network: "robinhood", txSig: robinhoodId });

    const anyAfter = await app.request(`/dedup/${sharedSha}`);
    expect(anyAfter.status).toBe(200);
    expect(await anyAfter.json()).toMatchObject({ found: true, network: "robinhood", txSig: robinhoodId });

    // Case-insensitive EVM 0x purge cleans the robinhood entry cleanly.
    await removeDedupEntriesForTx(robinhoodId.toUpperCase());
    expect((await app.request(`/dedup/${sharedSha}?network=robinhood`)).status).toBe(404);
    expect((await app.request(`/dedup/${sharedSha}`)).status).toBe(404);
  });

  test("legacy single-column sha256 PK SQLite database migrates atomically to composite (sha256, network) PK preserving existing rows", async () => {
    const tmpDir = await mkdtemp(join(tmpdir(), "iq-dedup-mig-"));
    const dbPath = join(tmpDir, "legacy.db");
    const legacyDb = new Database(dbPath);
    try {
      legacyDb.run(`
        CREATE TABLE content_dedup (
          sha256 TEXT PRIMARY KEY,
          network TEXT NOT NULL,
          tx_sig TEXT NOT NULL,
          mime TEXT NOT NULL,
          byte_length INTEGER NOT NULL,
          indexed_at INTEGER NOT NULL
        )
      `);
      const shaA = "a".repeat(64);
      const shaB = "b".repeat(64);
      const shaC = "c".repeat(64);
      legacyDb.run(
        `INSERT INTO content_dedup (sha256, network, tx_sig, mime, byte_length, indexed_at)
         VALUES (?, ?, ?, ?, ?, ?)`,
        [shaA, "solana", "legacy-sol-sig-a", "video/mp4", 1234, 1000],
      );
      legacyDb.run(
        `INSERT INTO content_dedup (sha256, network, tx_sig, mime, byte_length, indexed_at)
         VALUES (?, ?, ?, ?, ?, ?)`,
        [shaB, "robinhood", "0x" + "1".repeat(64), "image/png", 567, 2000],
      );
      legacyDb.run(
        `INSERT INTO content_dedup (sha256, network, tx_sig, mime, byte_length, indexed_at)
         VALUES (?, ?, ?, ?, ?, ?)`,
        [shaC, "", "legacy-blank-net-sig", "image/webp", 890, 3000],
      );

      const beforeCols = legacyDb
        .query<{ name: string; pk: number }, []>(`PRAGMA table_info(content_dedup)`)
        .all();
      expect(beforeCols.find((c) => c.name === "sha256")?.pk).toBe(1);
      expect(beforeCols.find((c) => c.name === "network")?.pk).toBe(0);

      expect(ensureDedupSchema(legacyDb)).toBe(true);
      expect(ensureDedupSchema(legacyDb)).toBe(false);

      const afterCols = legacyDb
        .query<{ name: string; pk: number }, []>(`PRAGMA table_info(content_dedup)`)
        .all();
      expect(afterCols.find((c) => c.name === "sha256")?.pk).toBe(1);
      expect(afterCols.find((c) => c.name === "network")?.pk).toBe(2);

      const indexes = legacyDb
        .query<{ name: string }, []>(`PRAGMA index_list(content_dedup)`)
        .all()
        .map((r) => r.name);
      expect(indexes).toContain("idx_content_dedup_network");
      expect(indexes).toContain("idx_content_dedup_tx_sig");

      const rows = legacyDb
        .query<{ sha256: string; network: string; tx_sig: string; mime: string; byte_length: number; indexed_at: number }, []>(
          `SELECT sha256, network, tx_sig, mime, byte_length, indexed_at FROM content_dedup ORDER BY indexed_at ASC`,
        )
        .all();
      expect(rows).toEqual([
        { sha256: shaA, network: "solana", tx_sig: "legacy-sol-sig-a", mime: "video/mp4", byte_length: 1234, indexed_at: 1000 },
        { sha256: shaB, network: "robinhood", tx_sig: "0x" + "1".repeat(64), mime: "image/png", byte_length: 567, indexed_at: 2000 },
        { sha256: shaC, network: "solana", tx_sig: "legacy-blank-net-sig", mime: "image/webp", byte_length: 890, indexed_at: 3000 },
      ]);

      // Identical sha256 on another network can now coexist without colliding.
      legacyDb.run(
        `INSERT OR IGNORE INTO content_dedup (sha256, network, tx_sig, mime, byte_length, indexed_at)
         VALUES (?, ?, ?, ?, ?, ?)`,
        [shaA, "robinhood", "0x" + "2".repeat(64), "video/mp4", 1234, 4000],
      );
      const countA = legacyDb
        .query<{ c: number }, [string]>(`SELECT COUNT(*) AS c FROM content_dedup WHERE sha256 = ?`)
        .get(shaA);
      expect(countA?.c).toBe(2);
    } finally {
      legacyDb.close();
      await rm(tmpDir, { recursive: true, force: true });
    }
  });
});
