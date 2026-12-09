import { test, expect } from "bun:test";
import "./helpers/cache-fixture";
import { Hono } from "hono";
import bs58 from "bs58";
import { mediaRouter, mediaCache } from "../src/routes/media";
import { getDiskCache } from "../src/cache";
import {
  MAX_MEDIA_BYTES,
  MAX_ENCODED_BYTES,
  decodeMediaDataUrl,
  encodeBase128,
  encodeZ85,
  encodeMediaDataUrl,
} from "../src/media-encoding";
import { decodeAssetData as decodeSolanaAssetData } from "../src/chain/solana/reader";
import { decodeAssetData as decodeEvmAssetData } from "../src/chain/evm/reader";

let serial = 1;
function fixture(kind: "solana" | "evm", body: unknown, network = kind) {
  const id = kind === "solana" ? bs58.encode(Buffer.alloc(64, serial++)) : "0x" + (serial++).toString(16).padStart(64, "0");
  let reads = 0;
  const app = new Hono();
  app.use("*", async (c, next) => {
    c.set("chain", {
      kind,
      network,
      readSingleRow: async () => {
        reads++;
        return body;
      },
    });
    await next();
  });
  app.route("/media", mediaRouter);
  return { app, id, reads: () => reads };
}

for (const kind of ["solana", "evm"] as const) {
  for (const mime of ["image/png", "audio/wav", "video/mp4"]) {
    test(`${kind} serves named ${mime} uploads without reflecting the filename`, async () => {
      const f = fixture(kind, { body: `data:${mime};name=${encodeURIComponent("hello; 世界, #1 (live).wav")};base64,AQIDBA==` });
      const responses = await Promise.all(Array.from({ length: 10 }, () => f.app.request(`/media/${f.id}`)));
      for (const response of responses) {
        expect(response.status).toBe(200);
        expect(response.headers.get("Content-Type")).toBe(mime);
        expect(response.headers.get("Content-Disposition")).toBeNull();
        expect([...new Uint8Array(await response.arrayBuffer())]).toEqual([1, 2, 3, 4]);
      }
      expect(f.reads()).toBe(1);
      const part = await f.app.request(`/media/${f.id}`, { headers: { Range: "bytes=1-2" } });
      expect(part.status).toBe(206);
      expect([...new Uint8Array(await part.arrayBuffer())]).toEqual([2, 3]);
      expect(f.reads()).toBe(1);
    });
  }
  test(`${kind} reconstructs passive media, caches it and supports byte ranges`, async () => {
    const f = fixture(kind, { body: "data:audio/wav;base64,AQIDBA==" });
    const full = await f.app.request(`/media/${f.id}`);
    expect(full.status).toBe(200);
    expect(full.headers.get("Content-Type")).toBe("audio/wav");
    expect([...new Uint8Array(await full.arrayBuffer())]).toEqual([1, 2, 3, 4]);
    const part = await f.app.request(`/media/${f.id}`, { headers: { Range: "bytes=1-2" } });
    expect(part.status).toBe(206);
    expect(part.headers.get("Content-Range")).toBe("bytes 1-2/4");
    expect([...new Uint8Array(await part.arrayBuffer())]).toEqual([2, 3]);
    expect(f.reads()).toBe(1);
    expect((await f.app.request(`/media/${f.id}`, { headers: { Range: "bytes=90-" } })).status).toBe(416);
  });
}

test("cache does not cross EVM networks", async () => {
  const one = fixture("evm", { body: "data:image/png;base64,AQ==" }, "robinhood");
  const two = fixture("evm", { body: "data:image/png;base64,Ag==" }, "monad");
  await one.app.request(`/media/${one.id}`);
  const res = await two.app.request(`/media/${one.id}`);
  expect([...new Uint8Array(await res.arrayBuffer())]).toEqual([2]);
  expect(two.reads()).toBe(1);
});

for (const body of [
  "javascript:alert(1)",
  "https://private.invalid/file",
  "data:text/html;base64,AA==",
  "data:image/svg+xml;base64,AA==",
  "data:image/png;base64,A===",
  "data:text/html;name=safe.png;base64,AA==",
  "data:image/svg+xml;name=safe.png;base64,AA==",
  "data:image/png;name=a;name=b;base64,AA==",
  "data:image/png;name=a\r\nb;base64,AA==",
]) {
  test(`rejects non-media or malformed input: ${body.slice(0, 30)}`, async () => {
    const f = fixture("solana", { body });
    expect((await f.app.request(`/media/${f.id}`)).status).toBe(415);
  });
}

test("invalid IDs never reach chain reads", async () => {
  const f = fixture("solana", null);
  expect((await f.app.request("/media/invalid")).status).toBe(400);
  expect(f.reads()).toBe(0);
});

test("missing and oversized records have explicit statuses", async () => {
  const missing = fixture("solana", null);
  expect((await missing.app.request(`/media/${missing.id}`)).status).toBe(404);
  const large = fixture("solana", { body: "A".repeat(MAX_ENCODED_BYTES + 1) });
  expect((await large.app.request(`/media/${large.id}`)).status).toBe(413);
});

for (const body of [
  "data:image/svg+xml;name=image.svg;base64,AA==",
  "data:text/html;name=page.html;base64,AA==",
  "data:audio/wav;name=x;other=y;base64,AA==",
  "data:audio/wav;name=bad%ZZ.wav;base64,AA==",
  "data:audio/wav;name=a,b.wav;base64,AA==",
]) {
  test(`rejects unsupported types and malformed filename parameters: ${body}`, async () => {
    const f = fixture("solana", { body });
    expect((await f.app.request(`/media/${f.id}`)).status).toBe(415);
  });
}

test("a video past the old 8 MiB limit is served", async () => {
  const bytes = Buffer.alloc(9 * 1024 * 1024, 0xab);
  const f = fixture("solana", { data: `data:video/mp4;base64,${bytes.toString("base64")}` });
  const res = await f.app.request(`/media/${f.id}`, { headers: { Range: "bytes=0-99" } });
  expect(res.status).toBe(206);
  expect(res.headers.get("Content-Range")).toBe(`bytes 0-99/${bytes.length}`);
  expect([...new Uint8Array(await res.arrayBuffer())]).toEqual(Array(100).fill(0xab));
});

test("a restart serves media from disk without reading the chain again", async () => {
  const f = fixture("solana", { body: "data:video/mp4;base64,AQIDBA==" });
  expect((await f.app.request(`/media/${f.id}`)).status).toBe(200);
  for (let i = 0; i < 50 && !(await getDiskCache("media", f.id)); i++) {
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
  mediaCache.clear();
  const again = await f.app.request(`/media/${f.id}`, { headers: { Range: "bytes=1-2" } });
  expect(again.status).toBe(206);
  expect([...new Uint8Array(await again.arrayBuffer())]).toEqual([2, 3]);
  expect(f.reads()).toBe(1);
});

test("media that fails the checks is not kept on disk", async () => {
  const f = fixture("solana", { body: "data:text/html;base64,AQIDBA==" });
  expect((await f.app.request(`/media/${f.id}`)).status).toBe(415);
  expect(await getDiskCache("media", f.id)).toBeNull();
  expect((await f.app.request(`/media/${f.id}`)).status).toBe(415);
  expect(f.reads()).toBe(2);
});

test("base128 and z85 codecs roundtrip all 256 byte values and all remainder lengths cleanly", () => {
  const allBytes = new Uint8Array(256);
  for (let i = 0; i < 256; i++) allBytes[i] = i;

  for (const len of [1, 2, 3, 4, 5, 6, 7, 8, 9, 13, 255, 256]) {
    const sample = allBytes.subarray(0, len);
    for (const encoding of ["base64", "z85", "base128"] as const) {
      const url = encodeMediaDataUrl("video/mp4", sample, encoding);
      const decoded = decodeMediaDataUrl(url);
      expect(decoded.ok).toBe(true);
      if (decoded.ok) {
        expect(decoded.encoding).toBe(encoding);
        expect([...decoded.bytes]).toEqual([...sample]);
      }
    }
    const b128 = encodeBase128(sample);
    expect(Buffer.byteLength(b128, "utf8")).toBe(b128.length); // 100% single-byte UTF-8
    const z85 = encodeZ85(sample);
    expect(JSON.stringify(z85)).toBe(`"${z85}"`); // 100% zero-escape JSON safe
  }
});

for (const kind of ["solana", "evm"] as const) {
  for (const encoding of ["base128", "z85"] as const) {
    test(`${kind} streams ${encoding} media to disk, serves byte ranges, and survives memory clear`, async () => {
      const payload = new Uint8Array(256);
      for (let i = 0; i < 256; i++) payload[i] = (i * 7 + 0x2c) & 0xff; // includes 0x2C comma bytes
      const f = fixture(kind, { data: encodeMediaDataUrl("video/mp4", payload, encoding, "clip.mp4") });

      const full = await f.app.request(`/media/${f.id}`);
      expect(full.status).toBe(200);
      expect(full.headers.get("Content-Type")).toBe("video/mp4");
      expect([...new Uint8Array(await full.arrayBuffer())]).toEqual([...payload]);

      mediaCache.clear();
      const range = await f.app.request(`/media/${f.id}`, { headers: { Range: "bytes=10-25" } });
      expect(range.status).toBe(206);
      expect(range.headers.get("Content-Range")).toBe(`bytes 10-25/${payload.length}`);
      expect([...new Uint8Array(await range.arrayBuffer())]).toEqual([...payload.slice(10, 26)]);
      expect(f.reads()).toBe(1);
    });
  }
}

test("9 MiB video encoded in base128 and z85 shrinks below base64 and streams zero-copy ranges", async () => {
  const raw = Buffer.alloc(9 * 1024 * 1024);
  for (let i = 0; i < raw.length; i++) raw[i] = (i * 31) & 0xff;
  const b64 = encodeMediaDataUrl("video/mp4", raw, "base64");
  const z85 = encodeMediaDataUrl("video/mp4", raw, "z85");
  const b128 = encodeMediaDataUrl("video/mp4", raw, "base128");

  expect(b128.length).toBeLessThan(z85.length);
  expect(z85.length).toBeLessThan(b64.length);
  expect(1 - b128.length / b64.length).toBeCloseTo(1 / 7, 4);
  expect(1 - z85.length / b64.length).toBeCloseTo(1 / 16, 4);

  for (const encoded of [b128, z85]) {
    const f = fixture("solana", { data: encoded });
    const res = await f.app.request(`/media/${f.id}`, { headers: { Range: "bytes=0-31" } });
    expect(res.status).toBe(206);
    expect(res.headers.get("Content-Range")).toBe(`bytes 0-31/${raw.length}`);
    expect([...new Uint8Array(await res.arrayBuffer())]).toEqual([...raw.subarray(0, 32)]);
    expect(mediaCache.get(`solana:media:${f.id}`)).toBeNull(); // > 8 MiB stays off RAM LRU
  }
});

test("rejects active MIME types, unknown encodings, and malformed/non-canonical base64, z85, and base128", async () => {
  const sample = Uint8Array.from([1, 2, 3, 4]);
  const rejected415 = [
    encodeMediaDataUrl("text/html", sample, "base128"),
    encodeMediaDataUrl("image/svg+xml", sample, "base128"),
    encodeMediaDataUrl("text/html", sample, "z85"),
    encodeMediaDataUrl("image/svg+xml", sample, "z85"),
    "data:video/mp4;rot13,AQIDBA==",
    "data:video/mp4;raw,AQIDBA==",
    "data:image/png;base64,A=AA",
    "data:image/png;base64,====",
  ];
  for (const body of rejected415) {
    const f = fixture("solana", { body });
    expect((await f.app.request(`/media/${f.id}`)).status).toBe(415);
    expect(await getDiskCache("media", f.id)).toBeNull();
  }

  const rejected422 = [
    "data:image/png;base64,",
    "data:image/png;base64,AAA",
    "data:image/png;base64,AB==",
    "data:image/png;base64,AAB=",
    "data:video/mp4;base128,",
    "data:video/mp4;base128,A",
    "data:video/mp4;base128,AAAAAAAAA",
    "data:video/mp4;base128,\x00\u0080",
    "data:video/mp4;base128,\x00\x01",
    "data:video/mp4;z85,",
    "data:video/mp4;z85,0",
    "data:video/mp4;z85,000000",
    "data:video/mp4;z85,00\"00",
    "data:video/mp4;z85,#####",
    "data:video/mp4;z85,##",
    "data:video/mp4;z85,###",
    "data:video/mp4;z85,####",
  ];
  for (const body of rejected422) {
    const f = fixture("solana", { body });
    expect((await f.app.request(`/media/${f.id}`)).status).toBe(422);
    expect(await getDiskCache("media", f.id)).toBeNull();
  }
});

test("enforces the 100 MiB decoded media cap before decoding for base128 and z85", async () => {
  const mediaSet = new Set(["video/mp4"]);
  const overSmall = new Uint8Array(17).fill(5);
  expect(decodeMediaDataUrl(encodeMediaDataUrl("video/mp4", overSmall, "base128"), mediaSet, 16).ok).toBe(false);
  expect(decodeMediaDataUrl(encodeMediaDataUrl("video/mp4", overSmall, "z85"), mediaSet, 16).ok).toBe(false);

  const b128OverLen = Math.ceil(((MAX_MEDIA_BYTES + 1) * 8) / 7);
  const f128 = fixture("solana", { data: "data:video/mp4;base128," + "A".repeat(b128OverLen) });
  expect((await f128.app.request(`/media/${f128.id}`)).status).toBe(413);

  const z85OverLen = Math.floor((MAX_MEDIA_BYTES + 1) / 4) * 5 + 2;
  const f85 = fixture("solana", { data: "data:video/mp4;z85," + "0".repeat(z85OverLen) });
  expect((await f85.app.request(`/media/${f85.id}`)).status).toBe(413);
});

test("chain decodeAssetData supports compact base128 and z85 data URLs alongside base64", () => {
  const pngHeader = Uint8Array.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x2c, 0xff]);
  for (const encoding of ["base64", "z85", "base128"] as const) {
    const url = encodeMediaDataUrl("image/png", pngHeader, encoding);
    expect([...decodeSolanaAssetData(url)]).toEqual([...pngHeader]);
    expect([...decodeEvmAssetData(url)]).toEqual([...pngHeader]);
  }
});
