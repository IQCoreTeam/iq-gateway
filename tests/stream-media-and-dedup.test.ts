import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import { readdir } from "node:fs/promises";
import { dirname } from "node:path";
import { Hono } from "hono";
import bs58 from "bs58";

import "./helpers/cache-fixture";
import {
  DEFAULT_MAX_MEDIA_MIB,
  MAX_ALLOWED_MEDIA_MIB,
  getDedupStats,
  getMaxMediaMib,
  getMediaDiskMeta,
  lookupDedupEntry,
  mediaPathsFor,
  setDiskCache,
} from "../src/cache";
import { removeEntry } from "../src/cache/store";
import { storeKey } from "../src/cache/disk";
import { blockContent, unblockContent } from "../src/cache/moderation";
import { encodeMediaDataUrl } from "../src/media-encoding";
import { dedupRouter } from "../src/routes/dedup";
import { mediaCache, mediaRouter, type MediaChain } from "../src/routes/media";
import { isReservedGatewayPath } from "../src/site-hosts";

let serial = 500;
function nextSolSig(): string {
  const buf = Buffer.alloc(64, (serial % 250) + 1);
  buf.writeUInt32BE(serial++, 0);
  return bs58.encode(buf);
}

function makeApp(row: Record<string, unknown> | null, network = "solana") {
  let reads = 0;
  const app = new Hono<{ Variables: { chain: MediaChain } }>();
  app.use("*", async (c, next) => {
    c.set("chain", {
      kind: network === "solana" ? "solana" : "evm",
      network,
      readSingleRow: async () => {
        reads++;
        return row;
      },
    });
    await next();
  });
  app.route("/media", mediaRouter);
  app.route("/dedup", dedupRouter);
  return { app, reads: () => reads };
}

const origMaxMib = process.env.IQ_MAX_MEDIA_MIB;

beforeEach(() => {
  mediaCache.clear();
  delete process.env.IQ_MAX_MEDIA_MIB;
});

afterEach(() => {
  if (origMaxMib === undefined) delete process.env.IQ_MAX_MEDIA_MIB;
  else process.env.IQ_MAX_MEDIA_MIB = origMaxMib;
});

describe("Stream-to-Disk Media Engine, RFC 9530 Digests, HLS, and SQLite Dedup Index", () => {
  test("large >8 MiB media streams to .bin + .meta.json without RAM caching and serves RFC 9530 Repr-Digest/Content-Digest/X-IQ-Digest correctly", async () => {
    const id = nextSolSig();
    const raw = Buffer.alloc(9 * 1024 * 1024);
    for (let i = 0; i < raw.length; i++) raw[i] = (i * 17 + 3) & 0xff;
    const expectedHex = createHash("sha256").update(raw).digest("hex");
    const expectedRepr = `sha-256=:${Buffer.from(expectedHex, "hex").toString("base64")}:`;

    const { app, reads } = makeApp({ data: `data:video/mp4;base64,${raw.toString("base64")}` });

    // 1. 206 Partial Content: Repr-Digest present, Content-Digest & X-IQ-Digest OMITTED
    const res206 = await app.request(`/media/${id}`, { headers: { Range: "bytes=1024-2047" } });
    expect(res206.status).toBe(206);
    expect(res206.headers.get("Content-Range")).toBe(`bytes 1024-2047/${raw.length}`);
    expect(res206.headers.get("Content-Length")).toBe("1024");
    expect(res206.headers.get("Repr-Digest")).toBe(expectedRepr);
    expect(res206.headers.get("Content-Digest")).toBeNull();
    expect(res206.headers.get("X-IQ-Digest")).toBeNull();
    expect(res206.headers.get("X-IQ-Resolved-Id")).toBe(id);
    expect(res206.headers.get("X-IQ-Verified")).toBe("true");
    expect(res206.headers.get("Access-Control-Expose-Headers")).toContain("Repr-Digest");
    expect(Buffer.from(await res206.arrayBuffer())).toEqual(raw.subarray(1024, 2048));
    expect(mediaCache.get(`solana:media:${id}`)).toBeNull(); // > 8 MiB stays off RAM LRU

    // 2. 416 Range Not Satisfiable: Repr-Digest present, Content-Digest & X-IQ-Digest OMITTED
    const res416 = await app.request(`/media/${id}`, { headers: { Range: `bytes=${raw.length + 10}-` } });
    expect(res416.status).toBe(416);
    expect(res416.headers.get("Content-Range")).toBe(`bytes */${raw.length}`);
    expect(res416.headers.get("Repr-Digest")).toBe(expectedRepr);
    expect(res416.headers.get("Content-Digest")).toBeNull();
    expect(res416.headers.get("X-IQ-Digest")).toBeNull();

    // 3. 200 OK: Repr-Digest + Content-Digest + X-IQ-Digest: sha256=<hex> + ETag + 304 revalidation
    const res200 = await app.request(`/media/${id}`);
    expect(res200.status).toBe(200);
    expect(res200.headers.get("Repr-Digest")).toBe(expectedRepr);
    expect(res200.headers.get("Content-Digest")).toBe(expectedRepr);
    expect(res200.headers.get("X-IQ-Digest")).toBe(`sha256=${expectedHex}`);
    const etag = res200.headers.get("ETag")!;
    expect(etag).toBe(`"sha256-${expectedHex}"`);
    expect(Buffer.from(await res200.arrayBuffer())).toEqual(raw);

    const res304 = await app.request(`/media/${id}`, { headers: { "If-None-Match": etag } });
    expect(res304.status).toBe(304);
    expect(reads()).toBe(1);

    // 4. Verified disk artifacts + SQLite content_dedup
    const meta = await getMediaDiskMeta(id, "solana");
    expect(meta?.sha256).toBe(expectedHex);
    expect(meta?.byteLength).toBe(raw.length);
    const dedupRes = await app.request(`/dedup/${expectedHex}`);
    expect(dedupRes.status).toBe(200);
    expect(await dedupRes.json()).toMatchObject({
      found: true,
      txSig: id,
      mime: "video/mp4",
      byteLength: raw.length,
      sha256: expectedHex,
      network: "solana",
    });
  });

  test("live Bun.serve serves zero-copy Bun.file().slice() HTTP 206 ranges and /dedup/:sha256 over TCP", async () => {
    const id = nextSolSig();
    const raw = Buffer.alloc(9 * 1024 * 1024, 0x5c);
    raw.write("TAIL-BYTES", raw.length - 10);
    const expectedHex = createHash("sha256").update(raw).digest("hex");
    const { app } = makeApp({ data: encodeMediaDataUrl("video/mp4", raw, "base128") });

    const server = Bun.serve({ port: 0, fetch: app.fetch });
    try {
      const base = `http://127.0.0.1:${server.port}`;
      const r1 = await fetch(`${base}/media/${id}`, {
        headers: { Range: `bytes=${raw.length - 10}-${raw.length - 1}` },
      });
      expect(r1.status).toBe(206);
      expect(await r1.text()).toBe("TAIL-BYTES");
      expect(r1.headers.get("content-digest")).toBeNull();
      expect(r1.headers.get("x-iq-digest")).toBeNull();
      expect(r1.headers.get("repr-digest")).toBe(`sha-256=:${Buffer.from(expectedHex, "hex").toString("base64")}:`);

      const d = await fetch(`${base}/dedup/${expectedHex}`);
      expect(d.status).toBe(200);
      expect((await d.json()).txSig).toBe(id);
    } finally {
      server.stop(true);
    }
  });

  test("IQ_MAX_MEDIA_MIB enforces 413 above cap and clamps safely at 1024 MiB", async () => {
    expect(getMaxMediaMib()).toBe(DEFAULT_MAX_MEDIA_MIB);
    process.env.IQ_MAX_MEDIA_MIB = "99999";
    expect(getMaxMediaMib()).toBe(MAX_ALLOWED_MEDIA_MIB);
    process.env.IQ_MAX_MEDIA_MIB = "0.001"; // ~1048 bytes

    const id = nextSolSig();
    const tooBig = Buffer.alloc(2048, 0x11);
    const { app } = makeApp({ body: `data:video/mp4;base64,${tooBig.toString("base64")}` });
    expect((await app.request(`/media/${id}`)).status).toBe(413);
  });

  test("HLS playlists (.m3u8) and MPEG-TS segments (.ts) are served with passive sandbox CSP, nosniff, and digests", async () => {
    const playlist = Buffer.from("#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:4.0,\nseg0.ts\n#EXT-X-ENDLIST\n");
    const segment = Buffer.alloc(188, 0x47); // MPEG-TS sync byte 0x47

    for (const [mime, payload] of [
      ["application/vnd.apple.mpegurl", playlist],
      ["video/mp2t", segment],
    ] as const) {
      const id = nextSolSig();
      const { app } = makeApp({ data: `data:${mime};base64,${payload.toString("base64")}` });
      const res = await app.request(`/media/${id}`);
      expect(res.status).toBe(200);
      expect(res.headers.get("Content-Type")).toBe(mime);
      expect(res.headers.get("Content-Security-Policy")).toBe("default-src 'none'; sandbox");
      expect(res.headers.get("X-Content-Type-Options")).toBe("nosniff");
      expect(res.headers.get("X-IQ-Digest")).toBe(`sha256=${createHash("sha256").update(payload).digest("hex")}`);
      expect(Buffer.from(await res.arrayBuffer())).toEqual(payload);
    }
  });

  test("GET /dedup/:sha256 validates hex, supports legacy .json migration, eviction cleanup, and HTTP 451 moderation purge", async () => {
    expect(isReservedGatewayPath("/dedup")).toBe(true);
    expect(isReservedGatewayPath("/dedup/abc")).toBe(true);

    // 1. Invalid hex -> 400, unknown hash -> 404
    const { app: baseApp } = makeApp(null);
    expect((await baseApp.request("/dedup/not-hex")).status).toBe(400);
    expect((await baseApp.request(`/dedup/${"f".repeat(64)}`)).status).toBe(404);

    // 2. Legacy .json data-URL cache entry transparently migrates to .bin + .meta.json + content_dedup
    const legacyId = nextSolSig();
    const legacyBytes = Buffer.from("legacy-media-migrated-bytes");
    const legacySha = createHash("sha256").update(legacyBytes).digest("hex");
    await setDiskCache("media", legacyId, `data:audio/mpeg;base64,${legacyBytes.toString("base64")}`);
    const { app: legacyApp, reads: legacyReads } = makeApp(null);
    const migRes = await legacyApp.request(`/media/${legacyId}`);
    expect(migRes.status).toBe(200);
    expect(Buffer.from(await migRes.arrayBuffer())).toEqual(legacyBytes);
    expect(legacyReads()).toBe(0);
    expect((await lookupDedupEntry(legacySha, "solana"))?.txSig).toBe(legacyId);

    // 3. Eviction via removeEntry cleans BOTH .bin and .meta.json while keeping durable dedup row
    const paths = mediaPathsFor("solana", legacyId);
    expect(existsSync(paths.binPath)).toBe(true);
    expect(existsSync(paths.metaPath)).toBe(true);
    await removeEntry(storeKey("solana", "media", legacyId));
    expect(existsSync(paths.binPath)).toBe(false);
    expect(existsSync(paths.metaPath)).toBe(false);
    expect((await lookupDedupEntry(legacySha, "solana"))?.txSig).toBe(legacyId);
    expect((await getDedupStats()).entries).toBeGreaterThanOrEqual(1);

    // 4. HTTP 451 moderation blocks /media/:id and purges both disk .bin/.meta.json and /dedup/:sha256
    const modId = nextSolSig();
    const modBytes = Buffer.from("moderated-video-bytes-451");
    const modSha = createHash("sha256").update(modBytes).digest("hex");
    const { app: modApp } = makeApp({ data: `data:video/mp4;base64,${modBytes.toString("base64")}` });
    expect((await modApp.request(`/media/${modId}`)).status).toBe(200);
    expect((await modApp.request(`/dedup/${modSha}`)).status).toBe(200);

    await blockContent({ id: modId, reason: "dmca-451" });
    try {
      expect((await modApp.request(`/media/${modId}`)).status).toBe(451);
      expect((await modApp.request(`/dedup/${modSha}`)).status).toBe(404);
      const modPaths = mediaPathsFor("solana", modId);
      expect(existsSync(modPaths.binPath)).toBe(false);
      expect(existsSync(modPaths.metaPath)).toBe(false);
    } finally {
      await unblockContent(modId);
    }

    // Verify no lingering .tmp files left behind in media cache dir
    const files = await readdir(dirname(paths.binPath));
    expect(files.some((f) => f.endsWith(".tmp"))).toBe(false);
  });
});
