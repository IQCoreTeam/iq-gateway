import { test, expect } from "bun:test";
import "./helpers/cache-fixture";
import { Hono } from "hono";
import bs58 from "bs58";
import { BorshInstructionCoder } from "@coral-xyz/anchor";
import { contract } from "@iqlabs-official/solana-sdk";
import { Interface } from "ethers";
import { mediaRouter, mediaCache } from "../src/routes/media";
import {
  decodeBase128,
  decodeMediaDataUrl,
  decodeZ85,
  encodeBase128,
  encodeMediaDataUrl,
  encodeZ85,
  MAX_MEDIA_BYTES,
} from "../src/media-encoding";
import { decodeAssetData as decodeSolanaAssetData } from "../src/chain/solana/reader";
import { decodeAssetData as decodeEvmAssetData } from "../src/chain/evm/reader";
import { getDiskCache } from "../src/cache";

let serial = 1;
function fixture(kind: "solana" | "evm", body: unknown, network = kind) {
  const id = kind === "solana" ? bs58.encode(Buffer.alloc(64, serial++)) : "0x" + (serial++).toString(16).padStart(64, "0");
  let reads = 0;
  const app = new Hono();
  app.use("*", async (c, next) => {c.set("chain", {kind, network, readSingleRow: async () => {reads++; return body;}}); await next();});
  app.route("/media", mediaRouter);
  return { app, id, reads: () => reads };
}

for (const kind of ["solana", "evm"] as const) {
  for (const mime of ["image/png", "audio/wav", "video/mp4"]) {
    test(`${kind} serves named ${mime} uploads without reflecting the filename`, async () => {
      const f = fixture(kind, {body: `data:${mime};name=${encodeURIComponent("hello; 世界, #1 (live).wav")};base64,AQIDBA==`});
      const responses = await Promise.all(Array.from({length: 10}, () => f.app.request(`/media/${f.id}`)));
      for (const response of responses) {
        expect(response.status).toBe(200);
        expect(response.headers.get("Content-Type")).toBe(mime);
        expect(response.headers.get("Content-Disposition")).toBeNull();
        expect([...new Uint8Array(await response.arrayBuffer())]).toEqual([1, 2, 3, 4]);
      }
      expect(f.reads()).toBe(1);
      const part = await f.app.request(`/media/${f.id}`, {headers: {Range: "bytes=1-2"}});
      expect(part.status).toBe(206);
      expect([...new Uint8Array(await part.arrayBuffer())]).toEqual([2, 3]);
      expect(f.reads()).toBe(1);
    });
  }
  test(`${kind} reconstructs passive media, caches it and supports byte ranges`, async () => {
    const f = fixture(kind, {body: "data:audio/wav;base64,AQIDBA=="});
    const full = await f.app.request(`/media/${f.id}`);
    expect(full.status).toBe(200);
    expect(full.headers.get("Content-Type")).toBe("audio/wav");
    expect([...new Uint8Array(await full.arrayBuffer())]).toEqual([1,2,3,4]);
    const part = await f.app.request(`/media/${f.id}`, {headers:{Range:"bytes=1-2"}});
    expect(part.status).toBe(206);
    expect(part.headers.get("Content-Range")).toBe("bytes 1-2/4");
    expect([...new Uint8Array(await part.arrayBuffer())]).toEqual([2,3]);
    expect(f.reads()).toBe(1);
    expect((await f.app.request(`/media/${f.id}`, {headers:{Range:"bytes=90-"}})).status).toBe(416);
  });
}

test("cache does not cross EVM networks", async () => {
  const one = fixture("evm", {body:"data:image/png;base64,AQ=="}, "robinhood");
  const two = fixture("evm", {body:"data:image/png;base64,Ag=="}, "monad");
  await one.app.request(`/media/${one.id}`);
  const res = await two.app.request(`/media/${one.id}`);
  expect([...new Uint8Array(await res.arrayBuffer())]).toEqual([2]);
  expect(two.reads()).toBe(1);
});

for (const body of ["javascript:alert(1)", "https://private.invalid/file", "data:text/html;base64,AA==", "data:image/svg+xml;base64,AA==", "data:image/png;base64,A===", "data:text/html;name=safe.png;base64,AA==", "data:image/svg+xml;name=safe.png;base64,AA==", "data:image/png;name=a;name=b;base64,AA==", "data:image/png;name=a\r\nb;base64,AA=="]) {
  test(`rejects non-media or malformed input: ${body.slice(0,30)}`, async () => {
    const f = fixture("solana", {body});
    expect((await f.app.request(`/media/${f.id}`)).status).toBe(415);
  });
}
test("invalid IDs never reach chain reads", async () => {
  const f = fixture("solana", null);
  expect((await f.app.request('/media/invalid')).status).toBe(400);
  expect(f.reads()).toBe(0);
});
test("missing and oversized records have explicit statuses", async () => {
  const missing = fixture("solana", null);
  expect((await missing.app.request(`/media/${missing.id}`)).status).toBe(404);
  const large = fixture("solana", {body:'A'.repeat(Math.ceil(100*1024*1024/3)*4+1)});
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
    const f = fixture("solana", {body});
    expect((await f.app.request(`/media/${f.id}`)).status).toBe(415);
  });
}

test("a video past the old 8 MiB limit is served", async () => {
  const bytes = Buffer.alloc(9 * 1024 * 1024, 7);
  const f = fixture("solana", { body: "data:video/mp4;base64," + bytes.toString("base64") });
  const res = await f.app.request(`/media/${f.id}`, { headers: { Range: "bytes=0-99" } });
  expect(res.status).toBe(206);
  expect(res.headers.get("Content-Range")).toBe(`bytes 0-99/${bytes.length}`);
});

test("a restart serves media from disk without reading the chain again", async () => {
  const f = fixture("solana", { body: "data:video/mp4;base64,AQIDBA==" });
  expect((await f.app.request(`/media/${f.id}`)).status).toBe(200);
  for (let i = 0; i < 50 && !(await getDiskCache("media", f.id)); i++) await new Promise((resolve) => setTimeout(resolve, 5));
  mediaCache.clear(); // what a deploy does to memory
  const again = await f.app.request(`/media/${f.id}`, { headers: { Range: "bytes=1-2" } });
  expect(again.status).toBe(206);
  expect([...new Uint8Array(await again.arrayBuffer())]).toEqual([2, 3]);
  expect(f.reads()).toBe(1);
});

test("media that fails the checks is not kept on disk", async () => {
  const f = fixture("solana", { body: "data:text/html;base64,AQIDBA==" });
  expect((await f.app.request(`/media/${f.id}`)).status).toBe(415);
  await new Promise((resolve) => setTimeout(resolve, 20));
  expect((await f.app.request(`/media/${f.id}`)).status).toBe(415);
  expect(f.reads()).toBe(2);
});

test("base128 and z85 codecs round-trip every byte value and remainder length", () => {
  const allBytes = Uint8Array.from({ length: 256 }, (_, i) => i);
  const b128 = encodeBase128(allBytes);
  expect(b128.length).toBe(Math.ceil((256 * 8) / 7));
  // Single-byte UTF-8 invariant ensures iqlabs-solana-sdk toChunks() stays on its O(N) fast path.
  expect(Buffer.byteLength(b128, "utf8")).toBe(b128.length);
  // Contains NUL (0x00) and comma (0x2C) so delimiter/NUL safety is exercised directly.
  expect(b128.includes("\x00")).toBe(true);
  expect(b128.includes(",")).toBe(true);
  const b128Dec = decodeBase128(b128);
  expect(b128Dec.ok).toBe(true);
  if (b128Dec.ok) expect([...b128Dec.bytes]).toEqual([...allBytes]);

  const z85 = encodeZ85(allBytes);
  expect(z85.length).toBe((256 / 4) * 5);
  expect(Buffer.byteLength(z85, "utf8")).toBe(z85.length);
  // Zero JSON escaping invariant ensures z85 fits writeRow JSON envelopes without bloat.
  expect(JSON.stringify(z85)).toBe(`"${z85}"`);
  const z85Dec = decodeZ85(z85);
  expect(z85Dec.ok).toBe(true);
  if (z85Dec.ok) expect([...z85Dec.bytes]).toEqual([...allBytes]);

  for (let len = 1; len <= 24; len++) {
    const sample = Uint8Array.from({ length: len }, (_, i) => (i * 37 + len * 13) & 0xff);
    const enc128 = encodeBase128(sample);
    expect(enc128.length).toBe(Math.ceil((len * 8) / 7));
    expect(Buffer.byteLength(enc128, "utf8")).toBe(enc128.length);
    const dec128 = decodeBase128(enc128);
    expect(dec128.ok).toBe(true);
    if (dec128.ok) expect([...dec128.bytes]).toEqual([...sample]);

    const enc85 = encodeZ85(sample);
    const rem = len % 4;
    expect(enc85.length).toBe(Math.floor(len / 4) * 5 + (rem > 0 ? rem + 1 : 0));
    expect(JSON.stringify(enc85)).toBe(`"${enc85}"`);
    const dec85 = decodeZ85(enc85);
    expect(dec85.ok).toBe(true);
    if (dec85.ok) expect([...dec85.bytes]).toEqual([...sample]);
  }
});

test("base128 and z85 round-trip through Solana Anchor Borsh and EVM ABI string instructions", () => {
  const sample = Uint8Array.from({ length: 512 }, (_, i) => (i * 73 + 19) & 0xff);
  const coder = new BorshInstructionCoder(contract.IQ_IDL);
  const evmIface = new Interface([
    "function sendCode(string[] codes, string beforeTx, uint8 method, uint8 decodeBreak)",
  ]);

  for (const encoding of ["base128", "z85"] as const) {
    const url = encodeMediaDataUrl("video/mp4", sample, encoding);
    const postRaw = coder.encode("post_chunk", { index: 0, chunk: url, method: 0, decode_break: 0 });
    const postDec = coder.decode(postRaw);
    expect(postDec?.name).toBe("post_chunk");
    expect((postDec?.data as { chunk: string }).chunk).toBe(url);

    const sendRaw = coder.encode("send_code", { code: url, before_tx: "Genesis", method: 0, decode_break: 0 });
    const sendDec = coder.decode(sendRaw);
    expect(sendDec?.name).toBe("send_code");
    expect((sendDec?.data as { code: string }).code).toBe(url);

    const evmCalldata = evmIface.encodeFunctionData("sendCode", [[url], "Genesis", 0, 0]);
    const evmParsed = evmIface.parseTransaction({ data: evmCalldata });
    expect(evmParsed?.args[0][0]).toBe(url);
  }
});

for (const kind of ["solana", "evm"] as const) {
  for (const encoding of ["base128", "z85"] as const) {
    test(`${kind} serves ${encoding} media with Range, non-reflected name, and disk cache across restarts`, async () => {
      const payload = Uint8Array.from({ length: 300 }, (_, i) => i & 0xff);
      const dataUrl = encodeMediaDataUrl("video/mp4", payload, encoding, "clip; #1 (final).mp4");
      // Standalone SolTube inscriptions expose `data` rather than JSON `body`.
      const f = fixture(kind, { signature: "sig", metadata: "{}", data: dataUrl });
      const res = await f.app.request(`/media/${f.id}`);
      expect(res.status).toBe(200);
      expect(res.headers.get("Content-Type")).toBe("video/mp4");
      expect(res.headers.get("Content-Disposition")).toBeNull();
      expect(res.headers.get("X-Content-Type-Options")).toBe("nosniff");
      expect([...new Uint8Array(await res.arrayBuffer())]).toEqual([...payload]);

      for (let i = 0; i < 50 && !(await getDiskCache("media", f.id, kind)); i++) {
        await new Promise((resolve) => setTimeout(resolve, 5));
      }
      mediaCache.clear();

      const part = await f.app.request(`/media/${f.id}`, { headers: { Range: "bytes=10-25" } });
      expect(part.status).toBe(206);
      expect(part.headers.get("Content-Range")).toBe("bytes 10-25/300");
      expect([...new Uint8Array(await part.arrayBuffer())]).toEqual([...payload.slice(10, 26)]);
      expect(f.reads()).toBe(1);
    });
  }
}

test("9 MiB video encoded in base128 and z85 shrinks below base64 and serves byte ranges", async () => {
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
    for (let i = 0; i < 100 && !(await getDiskCache("media", f.id)); i++) {
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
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
    // base64: empty, unaligned length, non-zero trailing pad bits
    "data:image/png;base64,",
    "data:image/png;base64,AAA",
    "data:image/png;base64,AB==",
    "data:image/png;base64,AAB=",
    // base128: empty, len % 8 === 1, non-ASCII (> 0x7F), non-zero trailing pad bits
    "data:video/mp4;base128,",
    "data:video/mp4;base128,A",
    "data:video/mp4;base128,AAAAAAAAA",
    "data:video/mp4;base128,\x00\u0080",
    "data:video/mp4;base128,\x00\x01",
    // z85: empty, len % 5 === 1, invalid chars, 32-bit block overflow, tail overflow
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
  // Fast unit check with small cap
  const mediaSet = new Set(["video/mp4"]);
  const overSmall = new Uint8Array(17).fill(5);
  expect(decodeMediaDataUrl(encodeMediaDataUrl("video/mp4", overSmall, "base128"), mediaSet, 16)).toEqual({
    ok: false,
    status: 413,
    error: "media exceeds the 100 MiB limit",
  });
  expect(decodeMediaDataUrl(encodeMediaDataUrl("video/mp4", overSmall, "z85"), mediaSet, 16)).toEqual({
    ok: false,
    status: 413,
    error: "media exceeds the 100 MiB limit",
  });

  // Route-level 100 MiB + 1 byte check (fits under MAX_ENCODED_BYTES, caught by decoded cap before alloc)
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
