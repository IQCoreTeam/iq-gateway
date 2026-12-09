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

function mountApp(router = tpuRouter, withCors = true): Hono {
  const app = new Hono();
  if (withCors) app.use("*", cors());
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
    const invalid = [
      undefined,
      null,
      "",
      "   ",
      "not-a-url",
      "file:///etc/passwd",
      "ftp://127.0.0.1:14899",
      "javascript:alert(1)",
      "data:text/plain,hello",
      "http://user:pass@127.0.0.1:14899",
      "http://user@127.0.0.1:14899",
      "http://127.0.0.1:14899?target=http://169.254.169.254",
      "http://127.0.0.1:14899#frag",
      "http://127.0.0.1:14899/a/../b",
      "http://127.0.0.1:14899/%2e%2e/secret",
      "http://127.0.0.1:14899/foo\\bar",
      "http://127.0.0.1:14899\r\nX-Injected: 1",
    ];
    for (const candidate of invalid) {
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

    // Unset
    const blastRes = await app.request("/tpu/blast", {
      method: "POST",
      headers: { "content-type": "application/octet-stream" },
      body: new Uint8Array([1, 2, 3]),
    });
    expect(blastRes.status).toBe(501);
    expect(await blastRes.json()).toEqual({ error: "TPU relay not configured" });
    expect(blastRes.headers.get("access-control-allow-origin")).toBe("*");

    const healthRes = await app.request("/tpu/health");
    expect(healthRes.status).toBe(200);
    expect(await healthRes.json()).toEqual({ ok: false, configured: false });
    expect(healthRes.headers.get("access-control-allow-origin")).toBe("*");

    // Invalid scheme must fail closed with 0 fetches
    process.env.IQ_TPU_RELAY_URL = "file:///etc/passwd";
    const badEnvBlast = await app.request("/tpu/blast", {
      method: "POST",
      headers: { "content-type": "application/octet-stream" },
      body: new Uint8Array([1, 2, 3]),
    });
    expect(badEnvBlast.status).toBe(501);
    expect(await badEnvBlast.json()).toEqual({ error: "TPU relay not configured" });

    const badEnvHealth = await app.request("/tpu/health");
    expect(badEnvHealth.status).toBe(200);
    expect(await badEnvHealth.json()).toEqual({ ok: false, configured: false });
    expect(fetchCalls).toBe(0);
  });

  test("forwards application/octet-stream and application/json cleanly to local relay and preserves exact status + JSON + CORS", async () => {
    const received: Array<{
      method: string;
      path: string;
      search: string;
      contentType: string | null;
      headers: Record<string, string>;
      body: Uint8Array;
    }> = [];

    let nextBlastStatus = 200;
    let nextBlastPayload: unknown = {
      ok: true,
      txs_blasted: 2,
      txs_staged: 2,
      streams_ok: 2,
      streams_err: 0,
    };

    const server = Bun.serve({
      port: 0,
      hostname: "127.0.0.1",
      async fetch(req) {
        const url = new URL(req.url);
        const body = new Uint8Array(await req.arrayBuffer());
        const headers: Record<string, string> = {};
        req.headers.forEach((v, k) => {
          headers[k] = v;
        });
        received.push({
          method: req.method,
          path: url.pathname,
          search: url.search,
          contentType: req.headers.get("content-type"),
          headers,
          body,
        });

        if (req.method === "GET" && url.pathname === "/health") {
          return Response.json({
            ok: true,
            mode: "surfpool-rpc",
            stage_enabled: true,
            total_txs_blasted: 2,
          });
        }
        if (req.method === "POST" && url.pathname === "/tpu/blast") {
          return Response.json(nextBlastPayload, { status: nextBlastStatus });
        }
        return Response.json({ error: "not found" }, { status: 404 });
      },
    });

    try {
      process.env.IQ_TPU_RELAY_URL = `http://127.0.0.1:${server.port}/`;
      const app = mountApp(tpuRouter, true);

      // 1. OPTIONS preflight
      const optRes = await app.request("/tpu/blast", { method: "OPTIONS" });
      expect(optRes.status).toBe(204);
      expect(optRes.headers.get("access-control-allow-origin")).toBe("*");

      // 2. Binary application/octet-stream blast + verify SSRF headers/query are stripped
      const binaryPayload = Uint8Array.from([0x04, 0x00, 0xde, 0xad, 0xbe, 0xef]);
      const binRes = await app.request(
        "/tpu/blast?url=http://169.254.169.254/latest/meta-data",
        {
          method: "POST",
          headers: {
            "content-type": "application/octet-stream",
            "x-forwarded-host": "169.254.169.254",
            "x-original-url": "http://169.254.169.254/admin",
            authorization: "Bearer secret-token",
            cookie: "session=secret",
          },
          body: binaryPayload,
        },
      );
      expect(binRes.status).toBe(200);
      expect(await binRes.json()).toEqual(nextBlastPayload);
      expect(binRes.headers.get("access-control-allow-origin")).toBe("*");
      expect(binRes.headers.get("content-type")).toContain("application/json");

      expect(received.length).toBe(1);
      expect(received[0]!.path).toBe("/tpu/blast");
      expect(received[0]!.search).toBe("");
      expect(received[0]!.contentType).toBe("application/octet-stream");
      expect(Buffer.from(received[0]!.body).equals(Buffer.from(binaryPayload))).toBe(true);
      expect(received[0]!.headers["x-forwarded-host"]).toBeUndefined();
      expect(received[0]!.headers["x-original-url"]).toBeUndefined();
      expect(received[0]!.headers["authorization"]).toBeUndefined();
      expect(received[0]!.headers["cookie"]).toBeUndefined();

      // 3. JSON application/json blast
      const jsonBody = JSON.stringify({ txs: ["AQIDBA=="] });
      const jsonRes = await app.request("/tpu/blast", {
        method: "POST",
        headers: { "content-type": "application/json; charset=utf-8" },
        body: jsonBody,
      });
      expect(jsonRes.status).toBe(200);
      expect(received[1]!.contentType).toBe("application/json");
      expect(new TextDecoder().decode(received[1]!.body)).toBe(jsonBody);

      // 4. Exact HTTP status forwarding for 400, 403, 413, 429
      const errorCases: Array<{ status: number; payload: Record<string, unknown> }> = [
        { status: 400, payload: { ok: false, reason: "EmptyBatch", error: "empty binary bundle" } },
        {
          status: 403,
          payload: {
            ok: false,
            reason: "NonAllowlistedProgram",
            program_id: "11111111111111111111111111111111",
          },
        },
        { status: 403, payload: { ok: false, reason: "InvalidSignature", error: "bad ed25519" } },
        { status: 413, payload: { ok: false, reason: "PayloadTooLarge", error: "too large" } },
        { status: 429, payload: { ok: false, reason: "RateLimited", error: "relay saturated" } },
      ];

      for (const tc of errorCases) {
        nextBlastStatus = tc.status;
        nextBlastPayload = tc.payload;
        const errRes = await app.request("/tpu/blast", {
          method: "POST",
          headers: { "content-type": "application/octet-stream" },
          body: Uint8Array.from([0x01, 0x00, 0xaa]),
        });
        expect(errRes.status, `status ${tc.status}`).toBe(tc.status);
        expect(await errRes.json()).toEqual(tc.payload);
        expect(errRes.headers.get("access-control-allow-origin")).toBe("*");
      }

      // 5. GET /tpu/health proxies relay /health
      const healthRes = await app.request("/tpu/health");
      expect(healthRes.status).toBe(200);
      expect(await healthRes.json()).toEqual({
        ok: true,
        mode: "surfpool-rpc",
        stage_enabled: true,
        total_txs_blasted: 2,
      });
      expect(healthRes.headers.get("access-control-allow-origin")).toBe("*");
    } finally {
      server.stop(true);
    }
  });

  test("enforces 4 MiB body cap (413) via Content-Length and streaming, and rejects unsupported Content-Type (415)", async () => {
    let upstreamHits = 0;
    const router = createTpuRouter({
      fetchFn: (async () => {
        upstreamHits++;
        return Response.json({ ok: true });
      }) as typeof fetch,
    });
    const app = mountApp(router);
    process.env.IQ_TPU_RELAY_URL = "http://127.0.0.1:14899";

    // 1. Unsupported Content-Type -> 415
    const badCt = await app.request("/tpu/blast", {
      method: "POST",
      headers: { "content-type": "text/plain" },
      body: "hello",
    });
    expect(badCt.status).toBe(415);
    expect(badCt.headers.get("access-control-allow-origin")).toBe("*");

    // 2. Content-Length > 4 MiB -> 413 immediately
    const overByHeader = await app.request("/tpu/blast", {
      method: "POST",
      headers: {
        "content-type": "application/octet-stream",
        "content-length": String(MAX_TPU_BLAST_BODY_BYTES + 1),
      },
      body: new Uint8Array([1, 2, 3]),
    });
    expect(overByHeader.status).toBe(413);
    expect(overByHeader.headers.get("access-control-allow-origin")).toBe("*");

    // 3. Streaming body > 4 MiB without Content-Length -> 413 mid-stream
    const chunk64k = new Uint8Array(64 * 1024);
    let sent = 0;
    const oversizedStream = new ReadableStream<Uint8Array>({
      pull(controller) {
        if (sent <= MAX_TPU_BLAST_BODY_BYTES) {
          sent += chunk64k.byteLength;
          controller.enqueue(chunk64k);
        } else {
          controller.close();
        }
      },
    });
    const overByStream = await app.request(
      new Request("http://localhost/tpu/blast", {
        method: "POST",
        headers: { "content-type": "application/octet-stream" },
        body: oversizedStream,
      }),
    );
    expect(overByStream.status).toBe(413);
    expect(upstreamHits).toBe(0);

    // 4. Exact 4 MiB body is accepted and forwarded
    const exactMax = new Uint8Array(MAX_TPU_BLAST_BODY_BYTES);
    const okMax = await app.request("/tpu/blast", {
      method: "POST",
      headers: { "content-type": "application/octet-stream" },
      body: exactMax,
    });
    expect(okMax.status).toBe(200);
    expect(upstreamHits).toBe(1);
  });

  test("blocks upstream 3xx redirects (no open-redirect/SSRF), rejects non-JSON HTML, and handles timeout (504) + unreachable (502)", async () => {
    process.env.IQ_TPU_RELAY_URL = "http://127.0.0.1:14899";

    // 1. Upstream 302 redirect -> 502, never follows redirect, no Location header leaked
    {
      let sawRedirectMode: RequestRedirect | undefined;
      const router = createTpuRouter({
        fetchFn: (async (_url, init) => {
          sawRedirectMode = init?.redirect;
          return new Response(null, {
            status: 302,
            headers: { location: "http://169.254.169.254/latest/meta-data" },
          });
        }) as typeof fetch,
      });
      const app = mountApp(router);
      const res = await app.request("/tpu/blast", {
        method: "POST",
        headers: { "content-type": "application/octet-stream" },
        body: Uint8Array.from([1, 2]),
      });
      expect(sawRedirectMode).toBe("manual");
      expect(res.status).toBe(502);
      expect(res.headers.get("location")).toBeNull();
      expect(await res.json()).toEqual({ error: "TPU relay returned unexpected redirect" });

      const healthRes = await app.request("/tpu/health");
      expect(healthRes.status).toBe(502);
      expect(healthRes.headers.get("location")).toBeNull();
    }

    // 2. Upstream returns HTML -> 502 JSON (prevents XSS / non-JSON reflection)
    {
      const router = createTpuRouter({
        fetchFn: (async () =>
          new Response("<html><body>oops</body></html>", {
            status: 200,
            headers: { "content-type": "text/html" },
          })) as typeof fetch,
      });
      const app = mountApp(router);
      const res = await app.request("/tpu/blast", {
        method: "POST",
        headers: { "content-type": "application/octet-stream" },
        body: Uint8Array.from([1, 2]),
      });
      expect(res.status).toBe(502);
      expect(res.headers.get("content-type")).toContain("application/json");
    }

    // 3. Upstream timeout -> 504
    {
      const router = createTpuRouter({
        timeoutMs: 40,
        healthTimeoutMs: 40,
        fetchFn: (async (_url, init) =>
          await new Promise<Response>((_resolve, reject) => {
            init?.signal?.addEventListener("abort", () => {
              const err = new Error("aborted");
              err.name = "AbortError";
              reject(err);
            });
          })) as typeof fetch,
      });
      const app = mountApp(router);
      const res = await app.request("/tpu/blast", {
        method: "POST",
        headers: { "content-type": "application/octet-stream" },
        body: Uint8Array.from([1, 2]),
      });
      expect(res.status).toBe(504);

      const healthRes = await app.request("/tpu/health");
      expect(healthRes.status).toBe(504);
    }

    // 4. Upstream connection refused -> 502
    {
      const router = createTpuRouter({
        fetchFn: (async () => {
          throw new Error("ECONNREFUSED");
        }) as typeof fetch,
      });
      const app = mountApp(router);
      const res = await app.request("/tpu/blast", {
        method: "POST",
        headers: { "content-type": "application/octet-stream" },
        body: Uint8Array.from([1, 2]),
      });
      expect(res.status).toBe(502);
      expect(await res.json()).toEqual({ error: "TPU relay unreachable" });

      const healthRes = await app.request("/tpu/health");
      expect(healthRes.status).toBe(502);
      expect(await healthRes.json()).toEqual({
        ok: false,
        configured: true,
        error: "TPU relay unreachable",
      });
    }
  });
});
