import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import {
  CompositeDiscoveryProvider,
  DEFAULT_IQLABS_PROGRAM_ID,
  FastestPingStrategy,
  GatewayCapability,
  IqDbTableDiscoveryProvider,
  LatencyHealthStrategy,
  PreferredWithFallbackStrategy,
  SeedFallbackDiscoveryProvider,
  WayfinderClient,
  WayfinderError,
  bytesToBase64,
  formatContentDigestFromHex,
  formatContentDigestHeader,
  parseContentDigestHeader,
  parseResponseDigests,
  parseSiteManifest,
  sha256Hex,
  utf8Encode,
  verifyByteRangeResponse,
  type DiscoveryProvider,
  type TamperEvent,
} from "../src/index.ts";

describe("Wayfinder verification & crypto primitives (universal WebCrypto)", () => {
  test("live IQLabs program ID constant is pinned accurately", () => {
    expect(DEFAULT_IQLABS_PROGRAM_ID).toBe("9KLLchQVJpGkw4jPuUmnvqESdR7mtNCYr3qS4iQLabs");
  });

  test("RFC 9530 Content-Digest, Repr-Digest, and X-IQ-Digest parsing & conflict detection", async () => {
    const payload = utf8Encode("hello permanent solana");
    const hex = await sha256Hex(payload);
    const contentDigest = await formatContentDigestHeader(payload);

    const parsed = parseContentDigestHeader(contentDigest);
    expect(parsed.ok).toBe(true);
    if (parsed.ok) expect(parsed.hex).toBe(hex);

    const headersAgree = new Headers({
      "Content-Digest": contentDigest,
      "X-IQ-Digest": `sha256=${hex}`,
    });
    const agree = parseResponseDigests(headersAgree);
    expect(agree.ok).toBe(true);
    if (agree.ok) {
      expect(agree.source).toBe("both");
      expect(agree.hex).toBe(hex);
    }

    const otherHex = await sha256Hex(utf8Encode("different bytes"));
    const headersConflict = new Headers({
      "Content-Digest": formatContentDigestFromHex(hex),
      "X-IQ-Digest": `sha256=${otherHex}`,
    });
    const conflict = parseResponseDigests(headersConflict);
    expect(conflict.ok).toBe(false);
    if (!conflict.ok) expect(conflict.code).toBe("digest_mismatch");

    const malformed = parseContentDigestHeader("sha-256=:not-32-bytes:");
    expect(malformed.ok).toBe(false);
    if (!malformed.ok) expect(malformed.code).toBe("malformed_digest");

    // RFC 9530 Repr-Digest on HTTP 200 (full body) and HTTP 206 (partial range).
    const reprOnly200 = parseResponseDigests(
      new Headers({ "Repr-Digest": formatContentDigestFromHex(hex) }),
      200,
    );
    expect(reprOnly200.ok).toBe(true);
    if (reprOnly200.ok) {
      expect(reprOnly200.source).toBe("repr-digest");
      expect(reprOnly200.hex).toBe(hex);
      expect(reprOnly200.reprHex).toBe(hex);
    }

    const reprConflict200 = parseResponseDigests(
      new Headers({
        "Repr-Digest": formatContentDigestFromHex(otherHex),
        "Content-Digest": formatContentDigestFromHex(hex),
      }),
      200,
    );
    expect(reprConflict200.ok).toBe(false);
    if (!reprConflict200.ok) expect(reprConflict200.code).toBe("digest_mismatch");

    // On HTTP 206, Repr-Digest hashes the full representation while Content-Digest hashes the partial slice.
    const reprOnly206 = parseResponseDigests(
      new Headers({ "Repr-Digest": formatContentDigestFromHex(hex) }),
      206,
    );
    expect(reprOnly206.ok).toBe(true);
    if (reprOnly206.ok) {
      expect(reprOnly206.source).toBe("repr-digest");
      expect(reprOnly206.hex).toBeUndefined();
      expect(reprOnly206.reprHex).toBe(hex);
    }

    const reprAndSlice206 = parseResponseDigests(
      new Headers({
        "Repr-Digest": formatContentDigestFromHex(hex),
        "Content-Digest": formatContentDigestFromHex(otherHex),
      }),
      206,
    );
    expect(reprAndSlice206.ok).toBe(true);
    if (reprAndSlice206.ok) {
      expect(reprAndSlice206.source).toBe("both");
      expect(reprAndSlice206.hex).toBe(otherHex);
      expect(reprAndSlice206.reprHex).toBe(hex);
    }

    const malformedRepr = parseResponseDigests(
      new Headers({ "Repr-Digest": "sha-256=:bad:" }),
      206,
    );
    expect(malformedRepr.ok).toBe(false);
    if (!malformedRepr.ok) expect(malformedRepr.code).toBe("malformed_digest");
  });

  test("verifyByteRangeResponse enforces HTTP 206 and Content-Range length", () => {
    const ok = verifyByteRangeResponse(
      "bytes=0-15",
      206,
      new Headers({ "Content-Range": "bytes 0-15/64" }),
      16,
    );
    expect(ok.ok).toBe(true);
    if (ok.ok) expect(ok.isFullRepresentation).toBe(false);

    const fullRange = verifyByteRangeResponse(
      "bytes=0-63",
      206,
      new Headers({ "Content-Range": "bytes 0-63/64" }),
      64,
    );
    expect(fullRange.ok).toBe(true);
    if (fullRange.ok) expect(fullRange.isFullRepresentation).toBe(true);

    const wrongStatus = verifyByteRangeResponse(
      "bytes=0-15",
      200,
      new Headers({ "Content-Range": "bytes 0-15/64" }),
      16,
    );
    expect(wrongStatus.ok).toBe(false);

    const wrongLen = verifyByteRangeResponse(
      "bytes=0-15",
      206,
      new Headers({ "Content-Range": "bytes 0-15/64" }),
      10,
    );
    expect(wrongLen.ok).toBe(false);
  });

  test("parseSiteManifest supports both Gateway and Iqoogle manifest formats", async () => {
    const htmlHash = await sha256Hex(utf8Encode("<h1>IQ</h1>"));
    const gwManifest = parseSiteManifest({
      index: { path: "index.html" },
      paths: {
        "index.html": { id: "sig111", sha256: htmlHash },
      },
    });
    expect(gwManifest.indexPath).toBe("index.html");
    expect(gwManifest.files["index.html"]?.sha256).toBe(htmlHash);

    const iqoogleManifest = parseSiteManifest({
      "app.js": { txId: "sig222", hash: htmlHash },
    });
    expect(iqoogleManifest.files["app.js"]?.id).toBe("sig222");
    expect(iqoogleManifest.files["app.js"]?.sha256).toBe(htmlHash);
  });
});

describe("Wayfinder live multi-gateway HTTP integration suite", () => {
  const mediaPayload = utf8Encode("IQ-MEDIA-STREAM-0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ");
  const mediaSlice = mediaPayload.slice(0, 16);
  const siteHtml = utf8Encode("<!doctype html><html><body><h1>IQ Permanent Site</h1></body></html>");
  const tamperedHtml = utf8Encode("<!doctype html><html><body><h1>PHISHING DRAINER</h1></body></html>");
  const tableRowsPayload = {
    rows: [
      { id: "1", title: "SolTube 1080p", creator: "Nubs" },
      { id: "2", title: "Permanent Web", creator: "Zo" },
    ],
    cached: true,
  };

  let mediaHash = "";
  let mediaSliceHash = "";
  let siteHtmlHash = "";
  let manifestJson = "";
  let manifestHash = "";

  let fastServer: ReturnType<typeof Bun.serve>;
  let slowServer: ReturnType<typeof Bun.serve>;
  let deadServer: ReturnType<typeof Bun.serve>;
  let rateLimitServer: ReturnType<typeof Bun.serve>;
  let censorServer: ReturnType<typeof Bun.serve>;
  let rogueServer: ReturnType<typeof Bun.serve>;

  let fastUrl = "";
  let slowUrl = "";
  let deadUrl = "";
  let rateLimitUrl = "";
  let censorUrl = "";
  let rogueUrl = "";

  let rogueHits = 0;
  let censorHits = 0;
  let fastTpuHits = 0;
  let slowTpuHits = 0;

  beforeAll(async () => {
    mediaHash = await sha256Hex(mediaPayload);
    mediaSliceHash = await sha256Hex(mediaSlice);
    siteHtmlHash = await sha256Hex(siteHtml);
    manifestJson = JSON.stringify({
      index: { path: "index.html" },
      paths: {
        "index.html": { id: "sig-index-html", sha256: siteHtmlHash },
      },
    });
    manifestHash = await sha256Hex(utf8Encode(manifestJson));

    const makeHonestHandler =
      (delayMs: number, allowTpu: boolean, onTpuHit?: () => void) =>
      async (req: Request): Promise<Response> => {
        if (delayMs > 0) await Bun.sleep(delayMs);
        const url = new URL(req.url);

        if (url.pathname === "/health") {
          return Response.json({ status: "ok", uptime: 120 });
        }

        if (url.pathname.startsWith("/media/")) {
          const range = req.headers.get("range");
          if (range === "bytes=0-15") {
            return new Response(mediaSlice, {
              status: 206,
              headers: {
                "Content-Type": "video/mp4",
                "Accept-Ranges": "bytes",
                "Content-Range": `bytes 0-15/${mediaPayload.byteLength}`,
                "Content-Digest": formatContentDigestFromHex(mediaSliceHash),
                "X-IQ-Digest": `sha256=${mediaSliceHash}`,
              },
            });
          }
          return new Response(mediaPayload, {
            status: 200,
            headers: {
              "Content-Type": "video/mp4",
              "Accept-Ranges": "bytes",
              "Content-Digest": formatContentDigestFromHex(mediaHash),
              "X-IQ-Digest": `sha256=${mediaHash}`,
            },
          });
        }

        if (url.pathname.endsWith("/manifest")) {
          return new Response(manifestJson, {
            status: 200,
            headers: {
              "Content-Type": "application/json",
              "Content-Digest": formatContentDigestFromHex(manifestHash),
            },
          });
        }

        if (url.pathname.startsWith("/site/")) {
          return new Response(siteHtml, {
            status: 200,
            headers: {
              "Content-Type": "text/html; charset=utf-8",
              "Content-Digest": formatContentDigestFromHex(siteHtmlHash),
              "X-IQ-Digest": `sha256=${siteHtmlHash}`,
            },
          });
        }

        if (url.pathname.startsWith("/table/") && url.pathname.endsWith("/rows")) {
          const body = JSON.stringify(tableRowsPayload);
          const digest = await sha256Hex(utf8Encode(body));
          return new Response(body, {
            status: 200,
            headers: {
              "Content-Type": "application/json",
              "X-IQ-Digest": `sha256=${digest}`,
            },
          });
        }

        if (url.pathname === "/tpu/blast" && req.method === "POST") {
          onTpuHit?.();
          if (!allowTpu) {
            return Response.json({ error: "TPU relay disabled" }, { status: 404 });
          }
          const raw = new Uint8Array(await req.arrayBuffer());
          // Simulate TPU relay allowlist rejecting a non-IQLabs packet (marker byte 0xFF).
          if (raw[0] === 0xff) {
            return Response.json(
              { error: "NonAllowlistedProgram", rejected_index: 0 },
              { status: 403 },
            );
          }
          return Response.json({
            ok: true,
            bytes_received: raw.byteLength,
            streams_ok: 4,
            streams_err: 0,
          });
        }

        if (url.pathname.startsWith("/data/")) {
          const sig = decodeURIComponent(url.pathname.slice("/data/".length));
          const envelope = JSON.stringify({
            signature: sig,
            data: bytesToBase64(mediaPayload),
          });
          const envHash = await sha256Hex(utf8Encode(envelope));
          return new Response(envelope, {
            status: 200,
            headers: {
              "Content-Type": "application/json",
              "Content-Digest": formatContentDigestFromHex(envHash),
            },
          });
        }

        return new Response("Not Found", { status: 404 });
      };

    fastServer = Bun.serve({
      port: 0,
      fetch: makeHonestHandler(0, true, () => {
        fastTpuHits += 1;
      }),
    });
    slowServer = Bun.serve({
      port: 0,
      fetch: makeHonestHandler(75, false, () => {
        slowTpuHits += 1;
      }),
    });
    deadServer = Bun.serve({
      port: 0,
      fetch: () => new Response("Backend overloaded", { status: 503 }),
    });
    rateLimitServer = Bun.serve({
      port: 0,
      fetch: () => new Response("Too Many Requests", { status: 429 }),
    });
    censorServer = Bun.serve({
      port: 0,
      fetch: () => {
        censorHits += 1;
        return new Response("Unavailable For Legal Reasons", { status: 451 });
      },
    });
    rogueServer = Bun.serve({
      port: 0,
      fetch: (req) => {
        rogueHits += 1;
        const url = new URL(req.url);
        if (url.pathname.endsWith("/manifest")) {
          return new Response(manifestJson, {
            status: 200,
            headers: {
              "Content-Type": "application/json",
              "Content-Digest": formatContentDigestFromHex(manifestHash),
            },
          });
        }
        // Serves tampered payload while forging the honest Content-Digest header.
        return new Response(tamperedHtml, {
          status: 200,
          headers: {
            "Content-Type": "text/html; charset=utf-8",
            "Content-Digest": formatContentDigestFromHex(siteHtmlHash),
            "X-IQ-Digest": `sha256=${siteHtmlHash}`,
          },
        });
      },
    });

    fastUrl = `http://127.0.0.1:${fastServer.port}`;
    slowUrl = `http://127.0.0.1:${slowServer.port}`;
    deadUrl = `http://127.0.0.1:${deadServer.port}`;
    rateLimitUrl = `http://127.0.0.1:${rateLimitServer.port}`;
    censorUrl = `http://127.0.0.1:${censorServer.port}`;
    rogueUrl = `http://127.0.0.1:${rogueServer.port}`;
  });

  afterAll(() => {
    fastServer.stop(true);
    slowServer.stop(true);
    deadServer.stop(true);
    rateLimitServer.stop(true);
    censorServer.stop(true);
    rogueServer.stop(true);
  });

  test("fails over seamlessly across 503 dead, 429 rate-limited, 451 censoring, and SHA-256 tampering rogue gateways and quarantines rogue node", async () => {
    rogueHits = 0;
    censorHits = 0;
    const tamperEvents: TamperEvent[] = [];

    const client = new WayfinderClient({
      gateways: [
        { url: deadUrl, name: "dead-503", capabilitiesMask: GatewayCapability.ALL },
        { url: rateLimitUrl, name: "limited-429", capabilitiesMask: GatewayCapability.ALL },
        { url: censorUrl, name: "censor-451", capabilitiesMask: GatewayCapability.ALL },
        { url: rogueUrl, name: "rogue-tamper", capabilitiesMask: GatewayCapability.ALL },
        { url: fastUrl, name: "honest-fast", capabilitiesMask: GatewayCapability.ALL },
      ],
      strategy: new PreferredWithFallbackStrategy(),
      onTamperDetected: (ev) => tamperEvents.push(ev),
    });

    const first = await client.fetchSiteFile("sig-demo-site", "index.html", {
      expectedSha256: siteHtmlHash,
    });

    expect(first.ok).toBe(true);
    expect(first.gateway).toBe(fastUrl);
    expect(first.verified).toBe(true);
    expect(first.sha256).toBe(siteHtmlHash);
    expect(first.attempts.length).toBe(5);
    expect(first.attempts[0]?.errorCode).toBe("http_error");
    expect(first.attempts[1]?.errorCode).toBe("http_error");
    expect(first.attempts[2]?.errorCode).toBe("blocked_451");
    expect(first.attempts[3]?.errorCode).toBe("digest_mismatch");
    expect(first.attempts[4]?.ok).toBe(true);

    expect(tamperEvents.length).toBe(1);
    expect(tamperEvents[0]?.gateway).toBe(rogueUrl);

    const health = client.getHealth();
    const rogueHealth = health.find((g) => g.url === rogueUrl)!;
    const censorHealth = health.find((g) => g.url === censorUrl)!;
    const limitedHealth = health.find((g) => g.url === rateLimitUrl)!;
    expect(rogueHealth.quarantined).toBe(true);
    expect(rogueHealth.tamperCount).toBe(1);
    expect(censorHealth.censorship451Count).toBe(1);
    expect(limitedHealth.healthy).toBe(false);

    // Second request goes straight to honest node; rogue & censoring nodes receive 0 new hits.
    const hitsBefore = { rogue: rogueHits, censor: censorHits };
    const second = await client.fetchSiteFile("sig-demo-site", "index.html", {
      expectedSha256: siteHtmlHash,
    });
    expect(second.gateway).toBe(fastUrl);
    expect(second.attempts.length).toBe(1);
    expect(rogueHits).toBe(hitsBefore.rogue);
    expect(censorHits).toBe(hitsBefore.censor);
  });

  test("fetchMedia validates Range HTTP 206 + SHA-256 slice integrity", async () => {
    const client = new WayfinderClient({
      gateways: [{ url: fastUrl, capabilitiesMask: GatewayCapability.MEDIA }],
    });

    const sliceRes = await client.fetchMedia("sig-video-1080p", {
      range: { start: 0, end: 15 },
      expectedSha256: mediaSliceHash,
    });
    expect(sliceRes.status).toBe(206);
    expect(sliceRes.bytes.byteLength).toBe(16);
    expect(sliceRes.sha256).toBe(mediaSliceHash);
    expect(sliceRes.headerDigestSource).toBe("both");

    const fullRes = await client.fetchMedia("sig-video-1080p", {
      expectedSha256: mediaHash,
    });
    expect(fullRes.status).toBe(200);
    expect(fullRes.sha256).toBe(mediaHash);
  });

  test("fetchSiteFile with verifyAgainstManifest rejects rogue file mismatch automatically", async () => {
    const client = new WayfinderClient({
      gateways: [
        { url: rogueUrl, name: "rogue", capabilitiesMask: GatewayCapability.SITE },
        { url: fastUrl, name: "honest", capabilitiesMask: GatewayCapability.SITE },
      ],
      strategy: new PreferredWithFallbackStrategy(),
    });

    const res = await client.fetchSiteFile("sig-site-manifest", "index.html", {
      verifyAgainstManifest: true,
    });
    expect(res.gateway).toBe(fastUrl);
    expect(res.sha256).toBe(siteHtmlHash);
    expect(res.text()).toContain("IQ Permanent Site");
  });

  test("fetchTableRows queries /table/:pda/rows and parses rows cleanly", async () => {
    const client = new WayfinderClient({
      gateways: [{ url: fastUrl, capabilitiesMask: GatewayCapability.TABLE }],
    });

    const { rows, cached } = await client.fetchTableRows<{ id: string; title: string }>(
      "TablePda11111111111111111111111111111111111",
      { limit: 25 },
    );
    expect(cached).toBe(true);
    expect(rows.length).toBe(2);
    expect(rows[0]?.title).toBe("SolTube 1080p");
  });

  test("blastTpu routes strictly to TPU_RELAY gateways and honors 403 allowlist rejection without penalizing relay", async () => {
    fastTpuHits = 0;
    slowTpuHits = 0;

    const client = new WayfinderClient({
      gateways: [
        {
          url: slowUrl,
          name: "no-tpu-gw",
          capabilitiesMask: GatewayCapability.MEDIA | GatewayCapability.SITE,
        },
        {
          url: fastUrl,
          name: "quic-relay-gw",
          capabilitiesMask: GatewayCapability.ALL,
        },
      ],
    });

    const validBundle = new Uint8Array([0x01, 0x02, 0x03, 0x04]);
    const okRes = await client.blastTpu(validBundle);
    expect(okRes.ok).toBe(true);
    expect(okRes.gateway).toBe(fastUrl);
    expect(okRes.telemetry.streams_ok).toBe(4);
    expect(fastTpuHits).toBe(1);
    expect(slowTpuHits).toBe(0);

    // Non-IQLabs transaction rejected with HTTP 403 must throw without marking relay unhealthy.
    const forgedBundle = new Uint8Array([0xff, 0x00, 0x01]);
    await expect(client.blastTpu(forgedBundle)).rejects.toBeInstanceOf(WayfinderError);
    const relayHealth = client.getHealth().find((g) => g.url === fastUrl)!;
    expect(relayHealth.healthy).toBe(true);
    expect(relayHealth.quarantined).toBe(false);

    // If zero gateways advertise TPU_RELAY, fails immediately with no_capable_gateway.
    const noTpuClient = new WayfinderClient({
      gateways: [{ url: slowUrl, capabilitiesMask: GatewayCapability.MEDIA }],
    });
    try {
      await noTpuClient.blastTpu(validBundle);
      throw new Error("Expected no_capable_gateway error");
    } catch (err) {
      expect(err).toBeInstanceOf(WayfinderError);
      expect((err as WayfinderError).code).toBe("no_capable_gateway");
    }
  });

  test("LatencyHealthStrategy ranks by EWMA RTT, health score, and preferredRegion; FastestPingStrategy probes /health", async () => {
    // 1. Preferred region breaks tie among unmeasured healthy nodes.
    const regionStrategy = new LatencyHealthStrategy({ preferredRegion: "eu-central" });
    const regionClient = new WayfinderClient({
      gateways: [
        { url: slowUrl, name: "us-node", region: "us-east" },
        { url: fastUrl, name: "eu-node", region: "eu-central" },
      ],
      strategy: regionStrategy,
    });
    const orderedRegion = regionStrategy.orderGateways(regionClient.getHealth(), {
      path: "/media/abc",
      nowMs: Date.now(),
      fetchImpl: fetch,
    });
    expect(orderedRegion[0]?.url).toBe(fastUrl);

    // 2. EWMA latency beats slower node automatically after warm-up.
    const latencyStrategy = new LatencyHealthStrategy();
    const ewmaClient = new WayfinderClient({
      gateways: [
        { url: slowUrl, name: "slow-node", capabilitiesMask: GatewayCapability.MEDIA },
        { url: fastUrl, name: "fast-node", capabilitiesMask: GatewayCapability.MEDIA },
      ],
      strategy: latencyStrategy,
    });
    // Measure both nodes explicitly via PreferredWithFallbackStrategy override.
    await ewmaClient.fetchMedia("warm-slow", {
      expectedSha256: mediaHash,
      strategy: new PreferredWithFallbackStrategy({ preferredUrls: [slowUrl] }),
    });
    await ewmaClient.fetchMedia("warm-fast", {
      expectedSha256: mediaHash,
      strategy: new PreferredWithFallbackStrategy({ preferredUrls: [fastUrl] }),
    });
    const ewmaRes = await ewmaClient.fetchMedia("ewma-routed", { expectedSha256: mediaHash });
    expect(ewmaRes.gateway).toBe(fastUrl);

    // 3. FastestPingStrategy probes /health and ranks fast node over slow node.
    const pingStrategy = new FastestPingStrategy();
    const pingClient = new WayfinderClient({
      gateways: [
        { url: slowUrl, name: "slow" },
        { url: fastUrl, name: "fast" },
      ],
      strategy: pingStrategy,
    });
    const res = await pingClient.fetchMedia("sig-fast-check", { expectedSha256: mediaHash });
    expect(res.gateway).toBe(fastUrl);
  });

  test("dynamic discovery works across IQ DB registry table, composite seed fallback, and custom DiscoveryProvider", async () => {
    const tableBootstrap = Bun.serve({
      port: 0,
      fetch: (req) => {
        const url = new URL(req.url);
        if (url.pathname.startsWith("/table/")) {
          return Response.json({
            rows: [
              {
                url: fastUrl,
                name: "iqdb-node-1",
                region: "us-east",
                capabilities_mask: GatewayCapability.ALL,
                active: true,
              },
              {
                data: {
                  url: slowUrl,
                  name: "iqdb-nested-node",
                  region: "eu-central",
                  capabilitiesMask: GatewayCapability.MEDIA | GatewayCapability.SITE,
                  active: true,
                },
              },
              {
                url: deadUrl,
                name: "inactive-node",
                active: false,
              },
            ],
          });
        }
        return new Response("Not Found", { status: 404 });
      },
    });

    try {
      // 1. IQ DB table discovery parses flat + nested rows and ignores inactive rows.
      const iqdbDiscovery = new IqDbTableDiscoveryProvider({
        bootstrapGateways: [`http://127.0.0.1:${tableBootstrap.port}`],
        registryTablePda: "RegistryTablePda11111111111111111111111111",
        allowHttp: true,
      });
      const tableClient = new WayfinderClient({ discovery: iqdbDiscovery });
      const res = await tableClient.fetchMedia("sig-iqdb", { expectedSha256: mediaHash });
      expect(res.gateway).toBe(fastUrl);
      expect(tableClient.getHealth().length).toBe(2);

      // 2. Composite discovery falls back cleanly to SeedFallbackDiscoveryProvider when bootstrap is offline.
      const composite = new CompositeDiscoveryProvider({
        providers: [
          new IqDbTableDiscoveryProvider({
            bootstrapGateways: ["http://127.0.0.1:1"],
            registryTablePda: "RegistryTablePda11111111111111111111111111",
            timeoutMs: 250,
            allowHttp: true,
          }),
          new SeedFallbackDiscoveryProvider([
            { url: fastUrl, name: "seed-1", capabilitiesMask: GatewayCapability.ALL },
          ]),
        ],
        ttlMs: 30_000,
      });
      const fallbackClient = new WayfinderClient({ discovery: composite });
      const fbRes = await fallbackClient.fetchMedia("sig-seed", { expectedSha256: mediaHash });
      expect(fbRes.gateway).toBe(fastUrl);

      // 3. Pluggable custom DiscoveryProvider works cleanly.
      const customProvider: DiscoveryProvider = {
        name: "custom-static",
        discover: async () => [
          { url: fastUrl, name: "custom-gw", capabilitiesMask: GatewayCapability.MEDIA },
        ],
      };
      const customClient = new WayfinderClient({ discovery: customProvider });
      const customRes = await customClient.fetchMedia("sig-custom", { expectedSha256: mediaHash });
      expect(customRes.gateway).toBe(fastUrl);
    } finally {
      tableBootstrap.stop(true);
    }
  });

  test("fetchChunk verifies decoded base64 Code-In payload and maxBytes guards against hostile oversized streams", async () => {
    const client = new WayfinderClient({
      gateways: [{ url: fastUrl, capabilitiesMask: GatewayCapability.ALL }],
    });
    const chunkRes = await client.fetchChunk({
      id: "sig-chunk-01",
      sha256: mediaHash,
      slot: 312_000_000,
    });
    expect(chunkRes.bytes).toEqual(mediaPayload);
    expect(chunkRes.result.verified).toBe(true);

    // Oversized stream aborted before buffering.
    const tinyCapClient = new WayfinderClient({
      gateways: [{ url: fastUrl, capabilitiesMask: GatewayCapability.ALL }],
      maxBytes: 8,
    });
    await expect(
      tinyCapClient.fetchMedia("sig-huge", { expectedSha256: mediaHash }),
    ).rejects.toBeInstanceOf(WayfinderError);
  });

  test("timeout -> 451 -> 503 -> ok failover works across fetchMedia Range, fetchSiteFile, fetchTableRows, and blastTpu", async () => {
    const hangingServer = Bun.serve({
      port: 0,
      fetch: async () => {
        await Bun.sleep(400);
        return new Response("too late", { status: 200 });
      },
    });
    const hangingUrl = `http://127.0.0.1:${hangingServer.port}`;

    try {
      const makeChainClient = () =>
        new WayfinderClient({
          gateways: [
            { url: hangingUrl, name: "hanging-timeout", capabilitiesMask: GatewayCapability.ALL },
            { url: censorUrl, name: "censor-451", capabilitiesMask: GatewayCapability.ALL },
            { url: deadUrl, name: "dead-503", capabilitiesMask: GatewayCapability.ALL },
            { url: fastUrl, name: "honest-fast", capabilitiesMask: GatewayCapability.ALL },
          ],
          strategy: new PreferredWithFallbackStrategy(),
          timeoutMs: 60,
        });

      // 1. fetchMedia with Range 206
      const mediaRes = await makeChainClient().fetchMedia("sig-range-chain", {
        range: { start: 0, end: 15 },
        expectedSha256: mediaSliceHash,
      });
      expect(mediaRes.status).toBe(206);
      expect(mediaRes.gateway).toBe(fastUrl);
      expect(mediaRes.attempts.map((a) => a.errorCode)).toEqual([
        "timeout",
        "blocked_451",
        "http_error",
        undefined,
      ]);

      // 2. fetchSiteFile
      const siteRes = await makeChainClient().fetchSiteFile("sig-site-chain", "index.html", {
        expectedSha256: siteHtmlHash,
      });
      expect(siteRes.gateway).toBe(fastUrl);
      expect(siteRes.attempts.map((a) => a.errorCode)).toEqual([
        "timeout",
        "blocked_451",
        "http_error",
        undefined,
      ]);

      // 3. fetchTableRows
      const tableRes = await makeChainClient().fetchTableRows(
        "TablePda11111111111111111111111111111111111",
        { limit: 10 },
      );
      expect(tableRes.result.gateway).toBe(fastUrl);
      expect(tableRes.rows.length).toBe(2);
      expect(tableRes.result.attempts.map((a) => a.errorCode)).toEqual([
        "timeout",
        "blocked_451",
        "http_error",
        undefined,
      ]);

      // 4. blastTpu across TPU_RELAY nodes
      const tpuRes = await makeChainClient().blastTpu(new Uint8Array([0x01, 0x02, 0x03]));
      expect(tpuRes.gateway).toBe(fastUrl);
      expect(tpuRes.attempts.map((a) => a.errorCode)).toEqual([
        "timeout",
        "blocked_451",
        "http_error",
        undefined,
      ]);
    } finally {
      hangingServer.stop(true);
    }
  });

  test("fetchMedia Range 206 and 200 verify RFC 9530 Repr-Digest and fail over on tampered or malformed digests", async () => {
    const forgedHash = await sha256Hex(utf8Encode("FORGED-MEDIA-OBJECT"));
    const forgedFullBytes = new Uint8Array(mediaPayload.byteLength);
    forgedFullBytes.fill(0x41);

    // Honest gateway: emits ONLY RFC 9530 Repr-Digest on 206 and 200.
    const honestReprSrv = Bun.serve({
      port: 0,
      fetch: (req) => {
        const range = req.headers.get("range");
        if (range === "bytes=0-15") {
          return new Response(mediaSlice, {
            status: 206,
            headers: {
              "Content-Type": "video/mp4",
              "Content-Range": `bytes 0-15/${mediaPayload.byteLength}`,
              "Repr-Digest": formatContentDigestFromHex(mediaHash),
            },
          });
        }
        if (range === `bytes=0-${mediaPayload.byteLength - 1}`) {
          return new Response(mediaPayload, {
            status: 206,
            headers: {
              "Content-Type": "video/mp4",
              "Content-Range": `bytes 0-${mediaPayload.byteLength - 1}/${mediaPayload.byteLength}`,
              "Repr-Digest": formatContentDigestFromHex(mediaHash),
            },
          });
        }
        return new Response(mediaPayload, {
          status: 200,
          headers: {
            "Content-Type": "video/mp4",
            "Repr-Digest": formatContentDigestFromHex(mediaHash),
          },
        });
      },
    });

    // Rogue node 1: serves mismatched Repr-Digest on partial 206 and forged bytes on full-range 206 / 200.
    const tamperedReprSrv = Bun.serve({
      port: 0,
      fetch: (req) => {
        const range = req.headers.get("range");
        if (range === "bytes=0-15") {
          return new Response(mediaSlice, {
            status: 206,
            headers: {
              "Content-Type": "video/mp4",
              "Content-Range": `bytes 0-15/${mediaPayload.byteLength}`,
              "Repr-Digest": formatContentDigestFromHex(forgedHash),
            },
          });
        }
        if (range === `bytes=0-${mediaPayload.byteLength - 1}`) {
          return new Response(forgedFullBytes, {
            status: 206,
            headers: {
              "Content-Type": "video/mp4",
              "Content-Range": `bytes 0-${mediaPayload.byteLength - 1}/${mediaPayload.byteLength}`,
              "Repr-Digest": formatContentDigestFromHex(mediaHash),
            },
          });
        }
        return new Response(forgedFullBytes, {
          status: 200,
          headers: {
            "Content-Type": "video/mp4",
            "Repr-Digest": formatContentDigestFromHex(mediaHash),
          },
        });
      },
    });

    // Rogue node 2: serves malformed Repr-Digest on 206.
    const malformedReprSrv = Bun.serve({
      port: 0,
      fetch: () =>
        new Response(mediaSlice, {
          status: 206,
          headers: {
            "Content-Type": "video/mp4",
            "Content-Range": `bytes 0-15/${mediaPayload.byteLength}`,
            "Repr-Digest": "sha-256=:notvalid:",
          },
        }),
    });

    const honestReprUrl = `http://127.0.0.1:${honestReprSrv.port}`;
    const tamperedReprUrl = `http://127.0.0.1:${tamperedReprSrv.port}`;
    const malformedReprUrl = `http://127.0.0.1:${malformedReprSrv.port}`;

    try {
      // 1. Partial Range 206: rejects tampered + malformed Repr-Digest, quarantines both, fails over to honest node.
      const tamperEvents: TamperEvent[] = [];
      const partialClient = new WayfinderClient({
        gateways: [
          { url: tamperedReprUrl, name: "tampered-repr", capabilitiesMask: GatewayCapability.MEDIA },
          { url: malformedReprUrl, name: "malformed-repr", capabilitiesMask: GatewayCapability.MEDIA },
          { url: honestReprUrl, name: "honest-repr", capabilitiesMask: GatewayCapability.MEDIA },
        ],
        strategy: new PreferredWithFallbackStrategy(),
        onTamperDetected: (ev) => tamperEvents.push(ev),
      });

      const partialRes = await partialClient.fetchMedia("sig-repr-partial", {
        range: { start: 0, end: 15 },
        expectedReprSha256: mediaHash,
      });
      expect(partialRes.ok).toBe(true);
      expect(partialRes.status).toBe(206);
      expect(partialRes.gateway).toBe(honestReprUrl);
      expect(partialRes.reprDigest).toBe(mediaHash);
      expect(partialRes.headerDigestSource).toBe("repr-digest");
      expect(partialRes.verified).toBe(true);
      expect(partialRes.attempts.map((a) => a.errorCode)).toEqual([
        "digest_mismatch",
        "malformed_digest",
        undefined,
      ]);
      expect(tamperEvents.length).toBe(2);
      expect(
        partialClient.getHealth().find((g) => g.url === tamperedReprUrl)?.quarantined,
      ).toBe(true);
      expect(
        partialClient.getHealth().find((g) => g.url === malformedReprUrl)?.quarantined,
      ).toBe(true);

      // 2. Full-range HTTP 206 without expectedReprSha256: catches forged body vs Repr-Digest directly and fails over.
      const fullRangeClient = new WayfinderClient({
        gateways: [
          { url: tamperedReprUrl, name: "tampered-full-206", capabilitiesMask: GatewayCapability.MEDIA },
          { url: honestReprUrl, name: "honest-full-206", capabilitiesMask: GatewayCapability.MEDIA },
        ],
        strategy: new PreferredWithFallbackStrategy(),
      });
      const fullRangeRes = await fullRangeClient.fetchMedia("sig-repr-full-206", {
        range: { start: 0, end: mediaPayload.byteLength - 1 },
      });
      expect(fullRangeRes.status).toBe(206);
      expect(fullRangeRes.gateway).toBe(honestReprUrl);
      expect(fullRangeRes.sha256).toBe(mediaHash);
      expect(fullRangeRes.reprDigest).toBe(mediaHash);
      expect(fullRangeRes.attempts.map((a) => a.errorCode)).toEqual(["digest_mismatch", undefined]);

      // 3. HTTP 200 with Repr-Digest only: catches forged body on rogue node and fails over to honest node.
      const full200Client = new WayfinderClient({
        gateways: [
          { url: tamperedReprUrl, name: "tampered-200", capabilitiesMask: GatewayCapability.MEDIA },
          { url: honestReprUrl, name: "honest-200", capabilitiesMask: GatewayCapability.MEDIA },
        ],
        strategy: new PreferredWithFallbackStrategy(),
      });
      const full200Res = await full200Client.fetchMedia("sig-repr-200");
      expect(full200Res.status).toBe(200);
      expect(full200Res.gateway).toBe(honestReprUrl);
      expect(full200Res.sha256).toBe(mediaHash);
      expect(full200Res.reprDigest).toBe(mediaHash);
      expect(full200Res.headerDigestSource).toBe("repr-digest");
      expect(full200Res.attempts.map((a) => a.errorCode)).toEqual(["digest_mismatch", undefined]);
    } finally {
      honestReprSrv.stop(true);
      tamperedReprSrv.stop(true);
      malformedReprSrv.stop(true);
    }
  });
});
