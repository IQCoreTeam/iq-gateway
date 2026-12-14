import { test, expect } from "bun:test";
import "./helpers/cache-fixture";
import { Hono } from "hono";
import bs58 from "bs58";
import { mediaRouter, mediaCache } from "../src/routes/media";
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
  expect(await getDiskCache("media", f.id)).toBeNull();
  // the refusal itself is remembered, so the file is not rebuilt per request
  expect((await f.app.request(`/media/${f.id}`)).status).toBe(415);
  expect(f.reads()).toBe(1);
});

test("a file that declares itself over the limit is refused before any chunk is read, every time", async () => {
  const f = fixture("solana", {body: "data:video/mp4;base64,AQIDBA=="});
  let asked = 0;
  const app = new Hono();
  app.use("*", async (c, next) => {
    c.set("chain", {kind: "solana", network: "solana", readSingleRow: async () => { throw new Error("must not assemble"); },
      declaredEncodedSize: async () => { asked++; return 300 * 1024 * 1024; }});
    await next();
  });
  app.route("/media", mediaRouter);
  for (let i = 0; i < 3; i++) expect((await app.request(`/media/${f.id}`, {headers: {Range: "bytes=0-3"}})).status).toBe(413);
  expect(asked).toBe(1); // the refusal is remembered: later visitors cost nothing
});

test("a file within the limit by its own account is assembled as before", async () => {
  const f = fixture("solana", {body: "data:video/mp4;base64,AQIDBA=="});
  const app = new Hono();
  let reads = 0;
  app.use("*", async (c, next) => {
    c.set("chain", {kind: "solana", network: "solana", readSingleRow: async () => { reads++; return {body: "data:video/mp4;base64,AQIDBA=="}; },
      declaredEncodedSize: async () => 4096});
    await next();
  });
  app.route("/media", mediaRouter);
  expect((await app.request(`/media/${f.id}`)).status).toBe(200);
  expect(reads).toBe(1);
});
