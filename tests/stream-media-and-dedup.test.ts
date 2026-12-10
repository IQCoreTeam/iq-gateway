import { Database } from "bun:sqlite";
import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import { mkdtemp, readdir, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { Hono } from "hono";
import bs58 from "bs58";

import "./helpers/cache-fixture";
import {
  DEFAULT_MAX_MEDIA_MIB,
  MAX_ALLOWED_MEDIA_MIB,
  ensureDedupSchema,
  getDedupStats,
  getMaxMediaMib,
  getMediaDiskMeta,
  lookupDedupEntries,
  lookupDedupEntry,
  mediaPathsFor,
  recordDedupEntry,
  setDiskCache,
  streamMediaToDisk,
} from "../src/cache";
import { getDb, removeEntry } from "../src/cache/store";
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

  test("composite (sha256, network) PK lets identical media coexist across solana and robinhood, with deterministic ordering and isolated 451 purge", async () => {
    const sharedBytes = Buffer.from("cross-chain-identical-media-payload-v2");
    const sharedSha = createHash("sha256").update(sharedBytes).digest("hex");
    const dataUrl = `data:video/mp4;base64,${sharedBytes.toString("base64")}`;

    const solId = nextSolSig();
    const robinhoodId = `0x${createHash("sha256").update("robinhood-dedup-tx-1").digest("hex")}`;

    // Store identical content on Solana first, then on Robinhood (different timestamp/network)
    const solStream = await streamMediaToDisk(solId, "solana", dataUrl);
    expect(solStream.ok).toBe(true);
    await new Promise((resolve) => setTimeout(resolve, 5));
    const robinhoodStream = await streamMediaToDisk(robinhoodId, "robinhood", dataUrl);
    expect(robinhoodStream.ok).toBe(true);

    // Both rows coexist in content_dedup
    const allEntries = await lookupDedupEntries(sharedSha);
    expect(allEntries.length).toBe(2);
    expect(allEntries.map((e) => e.network)).toEqual(["solana", "robinhood"]);

    const { app } = makeApp(null);

    // Per-network queries return exact network row
    const solRes = await app.request(`/dedup/${sharedSha}?network=solana`);
    expect(solRes.status).toBe(200);
    expect(await solRes.json()).toMatchObject({ found: true, network: "solana", txSig: solId, sha256: sharedSha });

    const robinhoodRes = await app.request(`/dedup/${sharedSha}?network=robinhood`);
    expect(robinhoodRes.status).toBe(200);
    expect(await robinhoodRes.json()).toMatchObject({ found: true, network: "robinhood", txSig: robinhoodId, sha256: sharedSha });

    // Network-less query returns deterministic earliest entry (solana)
    const anyRes = await app.request(`/dedup/${sharedSha}`);
    expect(anyRes.status).toBe(200);
    expect(await anyRes.json()).toMatchObject({ found: true, network: "solana", txSig: solId });

    // HTTP 451 takedown on Solana tx purges ONLY solId and leaves robinhoodId intact
    await blockContent({ id: solId, reason: "sol-only-451" });
    try {
      expect((await app.request(`/dedup/${sharedSha}?network=solana`)).status).toBe(404);
      const robinhoodAfter = await app.request(`/dedup/${sharedSha}?network=robinhood`);
      expect(robinhoodAfter.status).toBe(200);
      expect(await robinhoodAfter.json()).toMatchObject({ found: true, network: "robinhood", txSig: robinhoodId });

      // Network-less lookup now returns the unblocked Robinhood entry
      const anyAfter = await app.request(`/dedup/${sharedSha}`);
      expect(anyAfter.status).toBe(200);
      expect(await anyAfter.json()).toMatchObject({ found: true, network: "robinhood", txSig: robinhoodId });

      // Even if a blocked solana row still existed in SQLite (race before purge),
      // dedupRouter skips the blocked tx instead of hiding the unblocked Robinhood entry
      // and never leaks the Robinhood entry when ?network=solana is requested.
      await recordDedupEntry({
        sha256: sharedSha,
        network: "solana",
        txSig: solId,
        mime: "video/mp4",
        byteLength: sharedBytes.length,
      });
      const db = await getDb();
      db.run(`UPDATE content_dedup SET indexed_at = 1 WHERE sha256 = ? AND network = 'solana'`, [sharedSha]);

      expect((await app.request(`/dedup/${sharedSha}?network=solana`)).status).toBe(404);
      const anyRace = await app.request(`/dedup/${sharedSha}`);
      expect(anyRace.status).toBe(200);
      expect(await anyRace.json()).toMatchObject({ found: true, network: "robinhood", txSig: robinhoodId });
    } finally {
      await unblockContent(solId);
    }
  });

  test("legacy single-column sha256 PK SQLite database migrates atomically to composite (sha256, network) PK preserving all rows", async () => {
    const tmpDir = await mkdtemp(join(tmpdir(), "iq-dedup-mig-"));
    const dbPath = join(tmpDir, "legacy.db");
    const legacyDb = new Database(dbPath);
    try {
      // Create exact legacy single-PK schema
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

      // Verify legacy schema has network pk === 0 before migration
      const beforeCols = legacyDb
        .query<{ name: string; pk: number }, []>(`PRAGMA table_info(content_dedup)`)
        .all();
      expect(beforeCols.find((c) => c.name === "sha256")?.pk).toBe(1);
      expect(beforeCols.find((c) => c.name === "network")?.pk).toBe(0);

      // Run automatic migration
      expect(ensureDedupSchema(legacyDb)).toBe(true);
      // Second call is an idempotent no-op
      expect(ensureDedupSchema(legacyDb)).toBe(false);

      // Verify composite PK (sha256=1, network=2) and indexes exist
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

      // All legacy rows preserved intact (blank network defaults to "solana")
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

      // Identical sha256 on another network can now coexist cleanly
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

  test("streamMediaToDisk enforces IQ_MAX_MEDIA_MIB (413) and HTTP 451 guard on chunked inputs", async () => {
    process.env.IQ_MAX_MEDIA_MIB = "0.001"; // ~1048 bytes
    const bigPayload = Buffer.alloc(2048, 0x22);
    const bigUrl = encodeMediaDataUrl("video/mp4", bigPayload, "base128");
    const chunkedBig = [bigUrl.slice(0, 6), bigUrl.slice(6, 30), bigUrl.slice(30, 500), bigUrl.slice(500)];
    const overRes = await streamMediaToDisk(nextSolSig(), "solana", chunkedBig);
    expect(overRes.ok).toBe(false);
    if (!overRes.ok) expect(overRes.status).toBe(413);

    delete process.env.IQ_MAX_MEDIA_MIB;
    const blockedId = nextSolSig();
    const smallUrl = encodeMediaDataUrl("image/png", Uint8Array.from([1, 2, 3, 4, 5]), "z85");
    const chunkedSmall = [smallUrl.slice(0, 3), smallUrl.slice(3, 18), smallUrl.slice(18)];
    await blockContent({ id: blockedId, reason: "chunked-451" });
    try {
      const deniedRes = await streamMediaToDisk(blockedId, "solana", chunkedSmall);
      expect(deniedRes.ok).toBe(false);
      if (!deniedRes.ok) expect(deniedRes.status).toBe(451);
    } finally {
      await unblockContent(blockedId);
    }
  });
});
