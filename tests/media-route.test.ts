import { test, expect } from "bun:test";
import "./helpers/cache-fixture";
import { Hono } from "hono";
import bs58 from "bs58";
import { mediaRouter, mediaCache, isDeclaredNonMedia } from "../src/routes/media";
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
test("a missing record has an explicit status", async () => {
  const missing = fixture("solana", null);
  expect((await missing.app.request(`/media/${missing.id}`)).status).toBe(404);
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
  expect(await getDiskCache("media", f.id)).toBeNull();
  // the refusal itself is remembered, so the file is not rebuilt per request
  expect((await f.app.request(`/media/${f.id}`)).status).toBe(415);
  expect(f.reads()).toBe(1);
});

test("any byte range of a large file comes straight off disk, exact to the byte", async () => {
  const bytes = Buffer.alloc(7 * 1024 * 1024 + 5);
  for (let i = 0; i < bytes.length; i++) bytes[i] = (i * 31 + (i >> 8)) & 255;
  const f = fixture("solana", { body: "data:video/mp4;name=big.mp4;base64," + bytes.toString("base64") });
  const full = await f.app.request(`/media/${f.id}`);
  expect(full.headers.get("Content-Length")).toBe(String(bytes.length));
  expect(Buffer.from(await full.arrayBuffer()).equals(bytes)).toBe(true);
  // ranges that start and end off the three-byte grid and cross the 3 MB read pieces
  for (const [start, end] of [[0, 3], [1, 1], [2, 4], [3145727, 3145729], [3145728, 6291457], [bytes.length - 2, bytes.length - 1], [5, bytes.length - 1]]) {
    const part = await f.app.request(`/media/${f.id}`, { headers: { Range: `bytes=${start}-${end}` } });
    expect(part.status).toBe(206);
    expect(part.headers.get("Content-Range")).toBe(`bytes ${start}-${end}/${bytes.length}`);
    expect(Buffer.from(await part.arrayBuffer()).equals(bytes.subarray(start, end + 1))).toBe(true);
  }
  mediaCache.clear(); // after a deploy the file is still served from disk, with no rebuild
  const again = await f.app.request(`/media/${f.id}`, { headers: { Range: "bytes=10-19" } });
  expect(Buffer.from(await again.arrayBuffer()).equals(bytes.subarray(10, 20))).toBe(true);
  expect(f.reads()).toBe(1);
});

// a chain whose large files (ids not starting with "1") rebuild only when released
function slowChain() {
  const order: string[] = [], release: Array<() => void> = [];
  const app = new Hono();
  app.use("*", async (c, next) => {
    c.set("chain", { kind: "solana", network: "solana",
      declaredEncodedSize: async (id: string) => (id.startsWith("1") ? 4096 : 64 * 1024 * 1024),
      readSingleRow: async (id: string) => {
        order.push("start " + id.slice(0, 4));
        if (!id.startsWith("1")) await new Promise<void>((resolve) => release.push(resolve));
        order.push("end " + id.slice(0, 4));
        return { body: "data:video/mp4;base64,AQIDBA==" };
      } });
    await next();
  });
  app.route("/media", mediaRouter);
  return { app, order, release, settle: () => new Promise((resolve) => setTimeout(resolve, 20)) };
}

test("a large file not yet rebuilt answers 'come back' at once, and thirty askers start one rebuild", async () => {
  const { app, order, release, settle } = slowChain();
  const id = bs58.encode(Buffer.alloc(64, 201));
  const answers = await Promise.all(Array.from({ length: 30 }, () => app.request(`/media/${id}`, { headers: { Range: "bytes=0-3" } })));
  for (const answer of answers) {
    expect(answer.status).toBe(202);
    expect(answer.headers.get("Retry-After")).toBe("5");
    expect(await answer.json()).toEqual({ status: "preparing", retryAfterSeconds: 5 });
  }
  await settle();
  expect(order).toEqual(["start " + id.slice(0, 4)]); // one rebuild, however many asked
  release[0]!(); await settle();
  const ready = await app.request(`/media/${id}`, { headers: { Range: "bytes=1-2" } });
  expect(ready.status).toBe(206);
  expect([...new Uint8Array(await ready.arrayBuffer())]).toEqual([2, 3]);
  expect(order.length).toBe(2); // served from disk: no second rebuild
});

test("large rebuilds run one at a time while a small one is not made to wait", async () => {
  const { app, order, release, settle } = slowChain();
  const big = (n: number) => bs58.encode(Buffer.alloc(64, 210 + n));
  const small = "1" + bs58.encode(Buffer.alloc(64, 250)).slice(1);
  expect((await app.request(`/media/${big(1)}`)).status).toBe(202);
  expect((await app.request(`/media/${big(2)}`)).status).toBe(202);
  await settle();
  expect((await app.request(`/media/${small}`)).status).toBe(200); // answered while both large ones are pending
  expect(order.filter((o) => o.startsWith("start")).length).toBe(2); // one large + the small; the second large waits its turn
  release[0]!(); await settle();
  release[1]!(); await settle();
  expect(order.filter((o) => !o.includes(small.slice(0, 4))).map((o) => o.split(" ")[0])).toEqual(["start", "end", "start", "end"]);
});

test("a size the file declares never refuses it", async () => {
  const app = new Hono();
  const id = bs58.encode(Buffer.alloc(64, 199));
  app.use("*", async (c, next) => {
    c.set("chain", { kind: "solana", network: "solana", declaredEncodedSize: async () => 900 * 1024 * 1024, readSingleRow: async () => ({ body: "data:video/mp4;base64,AQIDBA==" }) });
    await next();
  });
  app.route("/media", mediaRouter);
  expect((await app.request(`/media/${id}`)).status).toBe(202); // it is rebuilt, not refused
  await new Promise((resolve) => setTimeout(resolve, 30));
  expect((await app.request(`/media/${id}`)).status).toBe(200);
});

test("large non-media inscriptions return 415 immediately without entering the rebuild queue", async () => {
  const modelId = bs58.encode(Buffer.alloc(64, 240));
  const videoId = bs58.encode(Buffer.alloc(64, 241));
  let metaCalls = 0;
  const readCalls: string[] = [];
  const app = new Hono();
  app.use("*", async (c, next) => {
    c.set("chain", {
      kind: "solana",
      network: "solana",
      declaredMediaMeta: async (id: string) => {
        metaCalls++;
        if (id === modelId) return { encodedBytes: 1_270_000_000, filetype: "application/octet-stream" };
        return { encodedBytes: 25 * 1024 * 1024, filetype: "video/mp4" };
      },
      readSingleRow: async (id: string) => {
        readCalls.push(id);
        return { body: "data:video/mp4;base64,AQIDBA==" };
      },
    });
    await next();
  });
  app.route("/media", mediaRouter);

  // Non-media binary blob is rejected at once and never invokes readSingleRow
  expect((await app.request(`/media/${modelId}`)).status).toBe(415);
  expect(readCalls).toEqual([]);
  // Subsequent requests hit the cached refusal without touching chain metadata again
  const callsAfterFirst = metaCalls;
  expect((await app.request(`/media/${modelId}`)).status).toBe(415);
  expect(metaCalls).toBe(callsAfterFirst);

  // Real video immediately queues and finishes without waiting behind the model
  expect((await app.request(`/media/${videoId}`)).status).toBe(202);
  await new Promise((resolve) => setTimeout(resolve, 30));
  expect((await app.request(`/media/${videoId}`)).status).toBe(200);
  expect(readCalls).toEqual([videoId]);
});

test("isDeclaredNonMedia rejects binary/active types while allowing media and JSON/text envelopes", () => {
  expect(isDeclaredNonMedia("application/octet-stream")).toBe(true);
  expect(isDeclaredNonMedia("text/html; charset=utf-8")).toBe(true);
  expect(isDeclaredNonMedia("image/svg+xml")).toBe(true);
  expect(isDeclaredNonMedia("application/pdf")).toBe(true);
  expect(isDeclaredNonMedia("video/mp4")).toBe(false);
  expect(isDeclaredNonMedia("image/webp")).toBe(false);
  expect(isDeclaredNonMedia("audio/wav")).toBe(false);
  expect(isDeclaredNonMedia("json")).toBe(false);
  expect(isDeclaredNonMedia("application/json")).toBe(false);
  expect(isDeclaredNonMedia("text/plain")).toBe(false);
  expect(isDeclaredNonMedia(undefined)).toBe(false);
  expect(isDeclaredNonMedia("")).toBe(false);
});
