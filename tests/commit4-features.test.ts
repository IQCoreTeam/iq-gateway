import { afterEach, describe, expect, test } from "bun:test";
import { Hono } from "hono";
import { generateKeyPairSync, verify as cryptoVerify } from "node:crypto";
import bs58 from "bs58";

import "./helpers/cache-fixture";
import { adminRouter } from "../src/routes/admin";
import { dataRouter } from "../src/routes/data";
import { viewRouter } from "../src/routes/view";
import { cacheRouter } from "../src/routes/cache-snapshot";
import { setDiskCache } from "../src/cache/disk";
import {
  blockContent,
  unblockContent,
  writeUnlessDenied,
  isContentBlocked,
} from "../src/cache/moderation";
import { upsertCatalogEntry, searchCatalog } from "../src/cache/catalog";
import { isWellKnownPath, isReservedGatewayPath, shouldBypassTenantHost } from "../src/site-hosts";
import { evaluateSiteSandbox, sandboxLabel } from "../src/site-sandbox";
import { resolveCustomDomain, parseIqTxtRecord, clearCustomDomainCache } from "../src/site-custom-domains";
import {
  parseManifest,
  getMimeType,
  serveManifestPath,
  siteRouter,
} from "../src/routes/site";
import { parseSnsHostLabel, clampSnsTtlSeconds } from "../src/chain/solana/sns";
import { buildVerifiabilityHeaders, sha256Hex, etagMatches } from "../src/http-verifiability";
import { observabilityMiddleware, renderPrometheusMetrics } from "../src/metrics";
import { SolanaRpcPool } from "../src/chain/solana/rpc-pool";
import type { ChainAdapter } from "../src/chain/adapter";

function makeSig(seed: number): string {
  const bytes = new Uint8Array(64);
  for (let i = 0; i < 64; i++) bytes[i] = ((seed * 31 + i * 17) & 0xff) || 1;
  return bs58.encode(bytes);
}

describe("Commit 4: HTTP 451 Moderation, /admin/block-data, writeUnlessDenied, and Search Filtering", () => {
  const origAdminToken = process.env.ADMIN_TOKEN;
  afterEach(() => {
    if (origAdminToken === undefined) delete process.env.ADMIN_TOKEN;
    else process.env.ADMIN_TOKEN = origAdminToken;
  });

  test("POST/GET/DELETE /admin/block-data enforces auth, blocks content with 451, filters search, and restores 200 on unblock", async () => {
    process.env.ADMIN_TOKEN = "commit4-secret-token";
    const txHash = "0x" + "de".repeat(32);

    const adapter: ChainAdapter = {
      kind: "evm",
      network: "sepolia",
      idLabel: "txHash",
      addressLabel: "address",
      validateId: (id) => /^0x[0-9a-fA-F]{64}$/.test(id),
      validateAddress: () => true,
      explorerTxUrl: (id) => `https://sepolia.etherscan.io/tx/${id}`,
      readAsset: async () => ({ data: "moderated payload", metadata: "" }),
      readSingleRow: async () => null,
      listUserAssets: async () => [],
      readUserState: async () => null,
      fetchUserConnections: async () => ({}),
      getSignerSigs: async () => [],
      getTableMetaCached: async () => null,
      getRpcMetrics: () => ({}),
      generateETag: (c) => `"${sha256Hex(c)}"`,
      decodeAssetData: (d) => Buffer.from(d),
      detectImageType: () => null,
    };

    const app = new Hono();
    app.use("*", async (c, next) => {
      c.set("chain" as never, adapter as never);
      c.set("network" as never, "sepolia" as never);
      await next();
    });
    app.route("/admin", adminRouter);
    app.route("/data", dataRouter);

    // Seed catalog with this txHash
    await upsertCatalogEntry({
      kind: "row",
      id: txHash,
      network: "sepolia",
      dbroot: "iqchan",
      label: "moderation-search-canary",
      snippet: "unique-canary-token-451",
      body: "unique-canary-token-451",
    });

    // 1. Before block -> 200 with Wayfinder headers & 304 ETag revalidation
    const ok1 = await app.request(`/data/${txHash}`);
    expect(ok1.status).toBe(200);
    expect(ok1.headers.get("Content-Digest")).toMatch(/^sha-256=:[A-Za-z0-9+/=]+:$/);
    expect(ok1.headers.get("X-IQ-Resolved-Id")).toBe(txHash);
    expect(ok1.headers.get("X-IQ-Chain")).toBe("sepolia");
    const etag = ok1.headers.get("ETag")!;
    expect(etag).toMatch(/^"sha256-[0-9a-f]{64}"$/);

    const notMod = await app.request(`/data/${txHash}`, { headers: { "If-None-Match": etag } });
    expect(notMod.status).toBe(304);

    // 2. Unauthorized admin block rejected with 401
    const unauth = await app.request("/admin/block-data", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ id: txHash, reason: "dmca" }),
    });
    expect(unauth.status).toBe(401);

    // 3. Authorized block -> 201, content route returns 451, search omits it
    const blockRes = await app.request("/admin/block-data", {
      method: "POST",
      headers: {
        Authorization: "Bearer commit4-secret-token",
        "Content-Type": "application/json",
      },
      body: JSON.stringify({ id: txHash, reason: "legal-notice" }),
    });
    expect(blockRes.status).toBe(201);

    const blockedData = await app.request(`/data/${txHash}`);
    expect(blockedData.status).toBe(451);
    expect(blockedData.headers.get("Cache-Control")).toBe("no-store");

    const hitsWhileBlocked = await searchCatalog("unique-canary-token-451", { network: "sepolia" });
    expect(hitsWhileBlocked.some((h) => h.id === txHash)).toBe(false);

    // 4. List blocked entries includes txHash
    const listRes = await app.request("/admin/block-data", {
      headers: { Authorization: "Bearer commit4-secret-token" },
    });
    expect(listRes.status).toBe(200);
    const listJson = await listRes.json();
    expect(listJson.blocked.some((b: { id: string }) => b.id === txHash)).toBe(true);

    // 5. Unblock -> restores 200 and search visibility
    const delRes = await app.request(`/admin/block-data/${txHash}`, {
      method: "DELETE",
      headers: { Authorization: "Bearer commit4-secret-token" },
    });
    expect(delRes.status).toBe(200);

    const restored = await app.request(`/data/${txHash}`);
    expect(restored.status).toBe(200);
    const hitsAfterUnblock = await searchCatalog("unique-canary-token-451", { network: "sepolia" });
    expect(hitsAfterUnblock.some((h) => h.id === txHash)).toBe(true);
  });

  test("writeUnlessDenied skips cache write when ID is blocked", async () => {
    const id = "0x" + "ef".repeat(32);
    await blockContent({ id, reason: "race-test" });
    let wrote = false;
    let cleaned = false;
    const ok = await writeUnlessDenied(
      id,
      () => { wrote = true; },
      () => { cleaned = true; },
    );
    expect(ok).toBe(false);
    expect(wrote).toBe(false);
    expect(cleaned).toBe(true);
    expect(await isContentBlocked(id)).toBe(true);
    await unblockContent(id);
  });
});

describe("Commit 4: Origin Sandboxing, /.well-known Reservation, and _iq.<domain> DNS TXT", () => {
  const origSandbox = process.env.SITE_SANDBOX_DOMAIN;
  afterEach(() => {
    clearCustomDomainCache();
    if (origSandbox === undefined) delete process.env.SITE_SANDBOX_DOMAIN;
    else process.env.SITE_SANDBOX_DOMAIN = origSandbox;
  });

  test("reserves /.well-known across casing, double-slashes, backslashes, and percent-encoding", () => {
    for (const p of [
      "/.well-known/acme-challenge/test",
      "/.WELL-KNOWN/security.txt",
      "/%2ewell-known/acme-challenge/xyz",
      "//.%77ell-known/test",
      "\\.well-known\\test",
    ]) {
      expect(isWellKnownPath(p)).toBe(true);
      expect(isReservedGatewayPath(p)).toBe(true);
      expect(shouldBypassTenantHost(p)).toBe(true);
    }
    expect(isWellKnownPath("/assets/app.js")).toBe(false);
  });

  test("SITE_SANDBOX_DOMAIN redirects apex HTML navigations to base32 subdomain and rejects mismatched origins", async () => {
    const sig = makeSig(41);
    const expectedLabel = sandboxLabel(sig);
    expect(expectedLabel).toMatch(/^[a-z2-7]{52}$/);

    const redir = evaluateSiteSandbox({
      host: "gateway.iqlabs.dev",
      route: "site",
      id: sig,
      rawPath: `/site/${sig}/index.html`,
      filePath: "index.html",
      accept: "text/html",
      sandboxDomain: "sites.iqlabs.dev",
    });
    expect(redir).toEqual({
      action: "redirect",
      location: `https://${expectedLabel}.sites.iqlabs.dev/site/${sig}/index.html`,
    });

    const served = evaluateSiteSandbox({
      host: `${expectedLabel}.sites.iqlabs.dev`,
      route: "site",
      id: sig,
      rawPath: `/site/${sig}/index.html`,
      filePath: "index.html",
      accept: "text/html",
      sandboxDomain: "sites.iqlabs.dev",
    });
    expect(served.action).toBe("serve");

    const spoofed = evaluateSiteSandbox({
      host: `aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.sites.iqlabs.dev`,
      route: "site",
      id: sig,
      rawPath: `/site/${sig}/index.html`,
      filePath: "index.html",
      sandboxDomain: "sites.iqlabs.dev",
    });
    expect(spoofed.action).toBe("reject");

    // End-to-end check on siteRouter with SITE_SANDBOX_DOMAIN
    process.env.SITE_SANDBOX_DOMAIN = "sandbox.iq.test";
    const app = new Hono();
    app.route("/site", siteRouter);
    const res = await app.request(`/site/${sig}/index.html`, {
      headers: { Host: "gateway.iq.test", Accept: "text/html" },
    });
    expect(res.status).toBe(302);
    expect(res.headers.get("Location")).toBe(`https://${expectedLabel}.sandbox.iq.test/site/${sig}/index.html`);

    // Malformed Host header (where Bun sets relative c.req.url) must NOT crash with 500;
    // falls back safely to gateway.iqlabs.dev with zero unescaped script reflection.
    const txHash = "0x" + "fa".repeat(32);
    const evmViewApp = new Hono();
    evmViewApp.use("*", async (c, next) => {
      c.set("chain" as never, {
        kind: "evm",
        network: "sepolia",
        validateId: (id: string) => /^0x[0-9a-fA-F]{64}$/.test(id),
        explorerTxUrl: (id: string) => `https://sepolia.etherscan.io/tx/${id}`,
        readAsset: async () => ({ data: "safe text content", metadata: "" }),
        decodeAssetData: (d: string) => Buffer.from(d, "utf8"),
        detectImageType: () => null,
      } as never);
      c.set("network" as never, "sepolia" as never);
      await next();
    });
    evmViewApp.route("/view", viewRouter);
    const malformedRes = await evmViewApp.request(`/view/${txHash}`, {
      headers: {
        Host: 'evil.com"><script>alert(2)</script>',
        "X-Forwarded-Proto": 'https"><script>alert(1)</script>',
        Accept: "application/json",
      },
    });
    expect(malformedRes.status).toBe(200);
    const malformedHtml = await malformedRes.text();
    expect(malformedHtml).toContain("https://gateway.iqlabs.dev");
    expect(malformedHtml).not.toContain("<script>alert(");
  });

  test("_iq.<domain> DNS TXT custom domain parser, TTL clamping, and timeout resilience", async () => {
    const sig = makeSig(42);
    const parsed = parseIqTxtRecord(`sig=${sig}; ttl=15`);
    expect(parsed).toEqual({ sig, recordPath: "", ttlSeconds: 60 }); // clamped to min 60s

    let calls = 0;
    const hit = await resolveCustomDomain("my-app.example.com", {
      resolver: async (host) => {
        calls++;
        expect(host).toBe("_iq.my-app.example.com");
        return [[`iq=${sig}; ttl=99999`]];
      },
    });
    expect(hit).toEqual({ sig, recordPath: "", ttlSeconds: 3600 }); // clamped to max 3600s
    expect(calls).toBe(1);

    // Cached second call does not hit resolver
    const hit2 = await resolveCustomDomain("my-app.example.com", {
      resolver: async () => { calls++; return []; },
    });
    expect(hit2?.sig).toBe(sig);
    expect(calls).toBe(1);

    // Transient timeout must NOT poison cache
    const timedOut = await resolveCustomDomain("slow.example.com", {
      timeoutMs: 10,
      resolver: async () => new Promise((r) => setTimeout(() => r([[sig]]), 200)),
    });
    expect(timedOut).toBeNull();
    const recovered = await resolveCustomDomain("slow.example.com", {
      resolver: async () => [[sig]],
    });
    expect(recovered?.sig).toBe(sig);
  });
});

describe("Commit 4: Manifest v2, MIME types, Range/416 + Repr-Digest, 422 sha256, and SNS undernames", () => {
  test("MIME types cover .md, .otf, .avif, and .webmanifest", () => {
    expect(getMimeType("README.md")).toBe("text/plain;charset=UTF-8");
    expect(getMimeType("fonts/mono.otf")).toBe("font/otf");
    expect(getMimeType("hero.avif")).toBe("image/avif");
    expect(getMimeType("site.webmanifest")).toBe("application/manifest+json");
  });

  test("Manifest v2 serves .md, Range 206 + Repr-Digest, 416, strict 404, fallback.id, 422 sha256 mismatch, and redirects", async () => {
    const manifestSig = makeSig(50);
    const mdSig = makeSig(51);
    const badShaSig = makeSig(52);
    const fallbackSig = makeSig(53);
    const manifestWithFallbackSig = makeSig(54);

    const mdBody = Buffer.from("# Hello Markdown World", "utf8");
    const mdSha = sha256Hex(mdBody);
    const badBody = Buffer.from("tampered-bytes", "utf8");
    const fallbackBody = Buffer.from("<html><body>fallback page</body></html>", "utf8");

    // Seed disk cache directly so serveManifestPath executes cleanly without RPC.
    const v2ManifestNoFallback = parseManifest({
      version: "0.2.0",
      index: { path: "readme.md" },
      paths: {
        "readme.md": { id: mdSig, sha256: mdSha },
        "corrupt.txt": { id: badShaSig, sha256: "0".repeat(64) },
      },
      redirects: {
        "old-doc": { to: "/readme.md", status: 301 },
        "self-loop": { to: "/self-loop", status: 302 },
      },
      headers: {
        "readme.md": {
          "Cache-Control": "public, max-age=999999999",
          "X-Evil-Header": "ignored",
          "Referrer-Policy": "no-referrer\r\nX-Injected: bad",
        },
      },
    });
    expect(v2ManifestNoFallback.version).toBe(2);
    expect(v2ManifestNoFallback.headers?.["readme.md"]?.["cache-control"]).toBe("public, max-age=31536000");
    expect(v2ManifestNoFallback.headers?.["readme.md"]?.["x-evil-header"]).toBeUndefined();
    expect(v2ManifestNoFallback.headers?.["readme.md"]?.["referrer-policy"]).toBeUndefined();

    const v2ManifestWithFallback = parseManifest({
      version: "0.2.0",
      index: { path: "index.html" },
      paths: { "readme.md": { id: mdSig } },
      fallback: { id: fallbackSig },
    });

    await setDiskCache("site", manifestSig, Buffer.from(JSON.stringify(v2ManifestNoFallback)));
    await setDiskCache("site", manifestWithFallbackSig, Buffer.from(JSON.stringify(v2ManifestWithFallback)));
    await setDiskCache("site-file", `v2:${mdSig}`, mdBody);
    await setDiskCache("site-file", `v2:${badShaSig}`, badBody);
    await setDiskCache("site-file", `v2:${fallbackSig}`, fallbackBody);

    // 1. .md served as text/plain;charset=UTF-8 with Content-Digest + ETag
    const mdRes = await serveManifestPath({ manifestSig, filePath: "readme.md", spaFallback: true });
    expect(mdRes.status).toBe(200);
    expect(mdRes.headers.get("Content-Type")).toBe("text/plain;charset=UTF-8");
    expect(mdRes.headers.get("Content-Digest")).toMatch(/^sha-256=:[A-Za-z0-9+/=]+:$/);
    expect(mdRes.headers.get("X-IQ-Resolved-Id")).toBe(mdSig);
    expect(mdRes.headers.get("X-IQ-Chain")).toBe("solana");
    const etag = mdRes.headers.get("ETag")!;
    expect(etag).toBe(`"sha256-${mdSha}"`);

    // 2. 304 Not Modified on matching If-None-Match
    const res304 = await serveManifestPath({ manifestSig, filePath: "readme.md", ifNoneMatch: etag });
    expect(res304.status).toBe(304);

    // 3. Range 206 with Repr-Digest
    const res206 = await serveManifestPath({ manifestSig, filePath: "readme.md", range: "bytes=0-3" });
    expect(res206.status).toBe(206);
    expect(await res206.text()).toBe("# He");
    expect(res206.headers.get("Content-Range")).toBe(`bytes 0-3/${mdBody.length}`);
    expect(res206.headers.get("Repr-Digest")).toMatch(/^sha-256=:[A-Za-z0-9+/=]+:$/);

    // 4. Unsatisfiable Range -> 416
    const res416 = await serveManifestPath({ manifestSig, filePath: "readme.md", range: "bytes=5000-6000" });
    expect(res416.status).toBe(416);
    expect(res416.headers.get("Content-Range")).toBe(`bytes */${mdBody.length}`);

    // 5. Missing .js on Manifest v2 WITHOUT fallback -> strict 404 (not SPA fallback!)
    const res404 = await serveManifestPath({ manifestSig, filePath: "missing.js", spaFallback: true });
    expect(res404.status).toBe(404);

    // 6. Missing route on Manifest v2 WITH fallback.id -> serves fallback.id
    const resFb = await serveManifestPath({ manifestSig: manifestWithFallbackSig, filePath: "app/route", spaFallback: true });
    expect(resFb.status).toBe(200);
    expect(await resFb.text()).toContain("fallback page");

    // 7. Declared sha256 mismatch -> 422 Unprocessable Entity
    const res422 = await serveManifestPath({ manifestSig, filePath: "corrupt.txt" });
    expect(res422.status).toBe(422);

    // 8. Single-hop redirect works; self-loop is ignored
    const resRedir = await serveManifestPath({ manifestSig, filePath: "old-doc" });
    expect(resRedir.status).toBe(301);
    expect(resRedir.headers.get("Location")).toBe("/readme.md");

    const resLoop = await serveManifestPath({ manifestSig, filePath: "self-loop" });
    expect(resLoop.status).toBe(404);
  });

  test("SNS undername parsing and TTL clamping", () => {
    expect(parseSnsHostLabel("blog_alice")).toEqual({
      undername: "blog",
      domain: "alice",
      snsLookupName: "blog.alice",
    });
    expect(parseSnsHostLabel("alice.sol.site")).toEqual({
      undername: null,
      domain: "alice",
      snsLookupName: "alice",
    });
    expect(clampSnsTtlSeconds(5)).toBe(60);
    expect(clampSnsTtlSeconds(300)).toBe(300);
    expect(clampSnsTtlSeconds(200_000)).toBe(86_400);
  });
});

describe("Commit 4: RFC 9421 Ed25519 Signing, Prometheus /metrics, Server-Timing, /cache/manifest.json, and RPC Hedging", () => {
  const origSignKey = process.env.GATEWAY_SIGNING_KEY;
  const origAdminToken = process.env.ADMIN_TOKEN;
  afterEach(() => {
    if (origSignKey === undefined) delete process.env.GATEWAY_SIGNING_KEY;
    else process.env.GATEWAY_SIGNING_KEY = origSignKey;
    if (origAdminToken === undefined) delete process.env.ADMIN_TOKEN;
    else process.env.ADMIN_TOKEN = origAdminToken;
  });

  test("emits verifiable RFC 9421 Ed25519 Signature and Signature-Input when GATEWAY_SIGNING_KEY is configured", () => {
    const { privateKey, publicKey } = generateKeyPairSync("ed25519");
    process.env.GATEWAY_SIGNING_KEY = privateKey.export({ type: "pkcs8", format: "pem" }).toString();

    const headers = buildVerifiabilityHeaders({
      body: "signed payload",
      resolvedId: "sig-test-123",
      chain: "solana",
    });
    expect(headers["Signature-Input"]).toContain('alg="ed25519"');
    expect(headers["Signature"]).toMatch(/^sig1=:[A-Za-z0-9+/=]+:$/);

    const sigParams = headers["Signature-Input"].replace(/^sig1=/, "");
    const sigB64 = headers["Signature"].replace(/^sig1=:/, "").replace(/:$/, "");
    const sigBase = [
      '"@status": 200',
      `"content-digest": ${headers["Content-Digest"]}`,
      '"x-iq-resolved-id": sig-test-123',
      `"@signature-params": ${sigParams}`,
    ].join("\n");

    expect(cryptoVerify(null, Buffer.from(sigBase, "utf8"), publicKey, Buffer.from(sigB64, "base64"))).toBe(true);
    expect(etagMatches(`W/${headers.ETag}, "other"`, headers.ETag)).toBe(true);
  });

  test("observabilityMiddleware emits Server-Timing and /metrics returns valid Prometheus exposition", async () => {
    const app = new Hono();
    app.use("*", observabilityMiddleware);
    app.get("/ping", (c) => c.text("pong"));
    app.get("/metrics", async () => new Response(await renderPrometheusMetrics(), {
      headers: { "Content-Type": "text/plain; version=0.0.4; charset=utf-8" },
    }));

    const pingRes = await app.request("/ping");
    expect(pingRes.status).toBe(200);
    expect(pingRes.headers.get("Server-Timing")).toMatch(/^total;dur=\d+\.\d+$/);

    const metricsRes = await app.request("/metrics");
    expect(metricsRes.status).toBe(200);
    const body = await metricsRes.text();
    expect(body).toContain("# TYPE iq_gateway_http_requests_total counter");
    expect(body).toContain("# TYPE iq_gateway_cache_entries gauge");
    expect(body).toContain("# TYPE iq_gateway_sse_connections gauge");
  });

  test("GET /cache/manifest.json requires auth and returns SHA-256 blob hashes", async () => {
    process.env.ADMIN_TOKEN = "manifest-admin-token";
    await setDiskCache("meta", "manifest-canary-key", Buffer.from("hello-manifest-blob"));

    const app = new Hono();
    app.route("/cache", cacheRouter);

    const unauth = await app.request("/cache/manifest.json");
    expect(unauth.status).toBe(401);

    const auth = await app.request("/cache/manifest.json", {
      headers: { Authorization: "Bearer manifest-admin-token" },
    });
    expect(auth.status).toBe(200);
    const json = await auth.json();
    expect(json.version).toBe(1);
    expect(Array.isArray(json.entries)).toBe(true);
    const entry = json.entries.find((e: { key: string }) => e.key === "meta:manifest-canary-key");
    expect(entry).toBeDefined();
    expect(entry.sha256).toBe(sha256Hex("hello-manifest-blob"));
  });

  test("SolanaRpcPool hedged read wins from fast secondary RPC when primary stalls", async () => {
    const pool = new SolanaRpcPool(["https://slow-primary.example", "https://fast-secondary.example"]);
    const result = await pool.execute(
      async (_conn, url) => {
        if (url === "https://slow-primary.example") {
          await new Promise((r) => setTimeout(r, 120));
          return "slow";
        }
        return "fast";
      },
      "interactive",
      1,
      { hedgeDelayMs: 15 },
    );
    expect(result).toBe("fast");
    expect(pool.getMetrics().hedgedWins).toBe(1);
  });
});
