import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { Hono } from "hono";
import { cors } from "hono/cors";

import {
  MAX_TPU_BLAST_BODY_BYTES,
  createTpuRouter,
  parseTpuRelayUrl,
  tpuRouter,
} from "../src/routes/tpu";
import { isReservedGatewayPath } from "../src/site-hosts";

const prevRelayEnv = process.env.IQ_TPU_RELAY_URL;

beforeEach(() => {
  delete process.env.IQ_TPU_RELAY_URL;
});

afterEach(() => {
  if (prevRelayEnv === undefined) delete process.env.IQ_TPU_RELAY_URL;
  else process.env.IQ_TPU_RELAY_URL = prevRelayEnv;
});

function mountApp(router = tpuRouter): Hono {
  const app = new Hono();
  app.use("*", cors());
  app.route("/tpu", router);
  return app;
}

describe("parseTpuRelayUrl validation", () => {
  test("accepts valid http/https relay URLs and normalizes trailing slashes", () => {
    expect(parseTpuRelayUrl("http://127.0.0.1:14899")).toBe("http://127.0.0.1:14899");
    expect(parseTpuRelayUrl("  http://127.0.0.1:14899/  ")).toBe("http://127.0.0.1:14899");
    expect(parseTpuRelayUrl("https://relay.example.com:8443")).toBe("https://relay.example.com:8443");
    expect(parseTpuRelayUrl("https://relay.example.com/sidecar/")).toBe("https://relay.example.com/sidecar");
    expect(parseTpuRelayUrl("http://[::1]:14899")).toBe("http://[::1]:14899");
  });

  test("rejects non-http(s) schemes, credentials, queries, fragments, control chars, and path traversal", () => {
    for (const candidate of [
      undefined,
      null,
      "",
      "   ",
      "not-a-url",
      "file:///etc/passwd",
      "ftp://127.0.0.1:14899",
      "javascript:alert(1)",
      "http://user:pass@127.0.0.1:14899",
      "http://127.0.0.1:14899?target=http://169.254.169.254",
      "http://127.0.0.1:14899#frag",
      "http://127.0.0.1:14899/a/../b",
      "http://127.0.0.1:14899/%2e%2e/secret",
      "http://127.0.0.1:14899/foo\\bar",
      "http://127.0.0.1:14899\r\nX-Injected: 1",
    ]) {
      expect(parseTpuRelayUrl(candidate), `should reject: ${String(candidate)}`).toBeNull();
    }
  });
});

describe("TPU sidecar proxy routes (/tpu/blast, /tpu/health)", () => {
  test("isReservedGatewayPath reserves /tpu", () => {
    expect(isReservedGatewayPath("/tpu")).toBe(true);
    expect(isReservedGatewayPath("/tpu/blast")).toBe(true);
    expect(isReservedGatewayPath("/tpu/health")).toBe(true);
  });

  test("strictly disabled when IQ_TPU_RELAY_URL is unset or invalid (501 on blast, configured:false on health)", async () => {
    let fetchCalls = 0;
    const router = createTpuRouter({
      fetchFn: (async () => {
        fetchCalls++;
        return new Response("{}", { status: 200 });
      }) as typeof fetch,
    });
    const app = mountApp(router);

    const blast = await app.request("/tpu/blast", {
      method: "POST",
      headers: { "content-type": "application/octet-stream" },
      body: new Uint8Array([1, 2, 3]),
    });
    expect(blast.status).toBe(501);
    expect(await blast.json()).toEqual({ error: "TPU relay not configured" });

    const health = await app.request("/tpu/health");
    expect(health.status).toBe(200);
    expect(await health.json()).toEqual({ ok: false, configured: false });
    expect(fetchCalls).toBe(0);

    process.env.IQ_TPU_RELAY_URL = "file:///etc/passwd";
    const badEnv = await app.request("/tpu/blast", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: "{}",
    });
    expect(badEnv.status).toBe(501);
    expect(fetchCalls).toBe(0);
  });

  test("forwards application/octet-stream and application/json cleanly to relay and preserves status + JSON + CORS", async () => {
    const seen: Array<{ url: string; method: string; ct: string | null; len: number; redirect?: string }> = [];
    const router = createTpuRouter({
      getRelayUrl: () => "http://127.0.0.1:14899",
      fetchFn: (async (input, init) => {
        const url = String(input);
        const bodyLen = init?.body ? Buffer.from(init.body as Uint8Array).byteLength : 0;
        seen.push({
          url,
          method: init?.method ?? "GET",
          ct: (init?.headers as Record<string, string> | undefined)?.["content-type"] ?? null,
          len: bodyLen,
          redirect: init?.redirect,
        });
        if (url.endsWith("/health")) {
          return new Response(JSON.stringify({ ok: true, leaders: 4 }), { status: 200 });
        }
        return new Response(JSON.stringify({ accepted: 10, rejected: 0 }), { status: 202 });
      }) as typeof fetch,
    });
    const app = mountApp(router);

    const h = await app.request("/tpu/health");
    expect(h.status).toBe(200);
    expect(await h.json()).toEqual({ ok: true, leaders: 4 });
    expect(h.headers.get("access-control-allow-origin")).toBe("*");

    const b1 = await app.request("/tpu/blast", {
      method: "POST",
      headers: { "content-type": "application/octet-stream" },
      body: new Uint8Array([10, 20, 30, 40]),
    });
    expect(b1.status).toBe(202);
    expect(await b1.json()).toEqual({ accepted: 10, rejected: 0 });

    const b2 = await app.request("/tpu/blast", {
      method: "POST",
      headers: { "content-type": "application/json; charset=utf-8" },
      body: JSON.stringify({ txs: [] }),
    });
    expect(b2.status).toBe(202);
    expect(seen[0]).toEqual({ url: "http://127.0.0.1:14899/health", method: "GET", ct: null, len: 0, redirect: "manual" });
    expect(seen[1]).toEqual({ url: "http://127.0.0.1:14899/tpu/blast", method: "POST", ct: "application/octet-stream", len: 4, redirect: "manual" });
    expect(seen[2]).toEqual({ url: "http://127.0.0.1:14899/tpu/blast", method: "POST", ct: "application/json", len: 10, redirect: "manual" });
  });

  test("enforces 4 MiB body cap (413) and rejects unsupported Content-Type (415)", async () => {
    let fetchCalls = 0;
    const router = createTpuRouter({
      getRelayUrl: () => "http://127.0.0.1:14899",
      maxBodyBytes: 1024,
      fetchFn: (async () => {
        fetchCalls++;
        return new Response("{}", { status: 200 });
      }) as typeof fetch,
    });
    const app = mountApp(router);

    expect(MAX_TPU_BLAST_BODY_BYTES).toBe(4 * 1024 * 1024);

    const badCt = await app.request("/tpu/blast", {
      method: "POST",
      headers: { "content-type": "text/plain" },
      body: "hi",
    });
    expect(badCt.status).toBe(415);

    const bigHeader = await app.request("/tpu/blast", {
      method: "POST",
      headers: { "content-type": "application/octet-stream", "content-length": "9999" },
      body: new Uint8Array(10),
    });
    expect(bigHeader.status).toBe(413);

    const bigStream = await app.request("/tpu/blast", {
      method: "POST",
      headers: { "content-type": "application/octet-stream" },
      body: new Uint8Array(1025),
    });
    expect(bigStream.status).toBe(413);
    expect(fetchCalls).toBe(0);
  });

  test("blocks upstream 3xx redirects, rejects non-JSON HTML, and maps timeout (504) + unreachable (502)", async () => {
    const redirApp = mountApp(createTpuRouter({
      getRelayUrl: () => "http://127.0.0.1:14899",
      fetchFn: (async () => new Response(null, { status: 302, headers: { location: "http://169.254.169.254" } })) as typeof fetch,
    }));
    expect((await redirApp.request("/tpu/blast", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: "{}",
    })).status).toBe(502);
    expect((await redirApp.request("/tpu/health")).status).toBe(502);

    const htmlApp = mountApp(createTpuRouter({
      getRelayUrl: () => "http://127.0.0.1:14899",
      fetchFn: (async () => new Response("<html>err</html>", { status: 200 })) as typeof fetch,
    }));
    expect((await htmlApp.request("/tpu/blast", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: "{}",
    })).status).toBe(502);

    const timeoutApp = mountApp(createTpuRouter({
      getRelayUrl: () => "http://127.0.0.1:14899",
      timeoutMs: 25,
      healthTimeoutMs: 25,
      fetchFn: (async (_u, init) => new Promise((_res, rej) => {
        init?.signal?.addEventListener("abort", () => {
          const err = new Error("aborted");
          err.name = "AbortError";
          rej(err);
        });
      })) as typeof fetch,
    }));
    expect((await timeoutApp.request("/tpu/blast", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: "{}",
    })).status).toBe(504);
    expect((await timeoutApp.request("/tpu/health")).status).toBe(504);

    const downApp = mountApp(createTpuRouter({
      getRelayUrl: () => "http://127.0.0.1:14899",
      fetchFn: (async () => { throw new Error("ECONNREFUSED"); }) as typeof fetch,
    }));
    expect((await downApp.request("/tpu/blast", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: "{}",
    })).status).toBe(502);
  });
});
