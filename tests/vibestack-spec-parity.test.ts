import { describe, expect, it } from "bun:test";
import * as txv1 from "../gen/chain__txv1Read";
import * as cacheSpec from "../gen/cache__cacheLifecycle";
import * as siteSpec from "../gen/sites__siteRouting";
import * as ingestSpec from "../gen/ingest__notifyAndIndex";
import { decodeAssetData, detectImageType, parseRecord } from "../src/chain/solana/reader";
import { MemoryCache } from "../src/cache/memory";
import { deduped } from "../src/cache/dedup";
import { isReservedGatewayPath, isSafePath, normalizeHost } from "../src/site-hosts";
import { buildFileResponse, parseManifest, parseRange, resolveFile } from "../src/routes/site";
import { checkAdminAuth } from "../src/routes/admin";
import { isEvmAddress, isTxHash, isValidPublicKey } from "../src/utils";

describe("Vibestack spec parity: chain/txv1Read (spec/chain/txv1Read.md)", () => {
  it('reassembles Solana txv1 chunks with ALT lookups and decodes real payload (spec/chain/txv1Read.md, "Story: Linked-list txv1 traversal, ALT safety, and SPL gate checks")', () => {
    let s = txv1.initial;
    expect(txv1.inv(s)).toBe(true);

    s = txv1.step(s, { type: "resolveTableRoot", chainKind: "ChainSolana", totalChunks: 2 });
    expect(s.phase).toBe("ReadMetaLoaded");

    expect(
      txv1.enabled(s, {
        type: "beginChunkWalk",
        isVersionedV0: true,
        altLookupsProvided: false,
        fnKind: "EvmNone",
      }),
    ).toBe(false);

    s = txv1.step(s, {
      type: "beginChunkWalk",
      isVersionedV0: true,
      altLookupsProvided: true,
      fnKind: "EvmNone",
    });
    expect(s.altResolution).toBe("AltResolvedComplete");

    s = txv1.step(s, { type: "walkNextChunk", txOutcome: "TxConfirmedOk" });
    expect(s.phase).toBe("ReadWalkingChain");
    expect(s.cacheDisposition).toBe("CacheNone");

    s = txv1.step(s, { type: "walkNextChunk", txOutcome: "TxConfirmedOk" });
    expect(s.phase).toBe("ReadReassembled");
    expect(s.cacheDisposition).toBe("CacheStoreVerified");
    expect(txv1.inv(s)).toBe(true);

    const envelope = JSON.stringify({ kind: "text", body: "hello iq", who: "nubs" });
    const decoded = decodeAssetData(envelope);
    const parsed = parseRecord(decoded);
    expect(parsed?.kind).toBe("text");
    expect(parsed?.body).toBe("hello iq");
  });

  it('enforces BigInt SPL gate safety above 2^53 - 1 and exact EVM ABI arg slots (spec/chain/txv1Read.md, "Story: Chain domains, SPL BigInt gates, and EVM ABI layout")', () => {
    expect(
      txv1.validSplGate({
        hasMint: true,
        amountRawLo: 1,
        amountRawHi: 1,
        useBigIntCompare: false,
      }),
    ).toBe(false);
    expect(
      txv1.validSplGate({
        hasMint: true,
        amountRawLo: 1,
        amountRawHi: 1,
        useBigIntCompare: true,
      }),
    ).toBe(true);

    let s = txv1.step(txv1.initial, {
      type: "resolveTableRoot",
      chainKind: "ChainSolana",
      totalChunks: 1,
    });
    s = txv1.step(s, {
      type: "verifySplGate",
      amountHi: 1,
      amountLo: 50,
      balanceHi: 2,
      balanceLo: 0,
      useBigInt: true,
    });
    expect(s.gateResult).toBe("GateBigIntSafeAllowed");
    expect(txv1.inv(s)).toBe(true);

    expect(txv1.evmOnChainPathArgIndex("EvmDbCodeIn")).toBe(2);
    expect(txv1.evmDataArgIndex("EvmDbCodeIn")).toBe(3);
    expect(txv1.evmOnChainPathArgIndex("EvmDbInstructionCodeIn")).toBe(3);
    expect(txv1.evmDataArgIndex("EvmDbInstructionCodeIn")).toBe(4);
    expect(txv1.evmOnChainPathArgIndex("EvmWalletConnectionCodeIn")).toBe(3);
    expect(txv1.evmDataArgIndex("EvmWalletConnectionCodeIn")).toBe(4);
  });

  it('fails closed on meta.err and skips caching transient RPC errors (spec/chain/txv1Read.md, "Walking a chunk fails closed on meta.err and never caches transient RPC errors")', () => {
    let failed = txv1.step(txv1.initial, {
      type: "resolveTableRoot",
      chainKind: "ChainSolana",
      totalChunks: 2,
    });
    failed = txv1.step(failed, {
      type: "beginChunkWalk",
      isVersionedV0: false,
      altLookupsProvided: false,
      fnKind: "EvmNone",
    });
    failed = txv1.step(failed, { type: "walkNextChunk", txOutcome: "TxFailedOnChain" });
    expect(failed.phase).toBe("ReadRejectedPermanent");
    expect(failed.chunksWalked).toBe(0);
    expect(failed.failedTxDecoded).toBe(false);
    expect(txv1.inv(failed)).toBe(true);

    let transient = txv1.step(txv1.initial, {
      type: "resolveTableRoot",
      chainKind: "ChainSolana",
      totalChunks: 1,
    });
    transient = txv1.step(transient, {
      type: "beginChunkWalk",
      isVersionedV0: false,
      altLookupsProvided: false,
      fnKind: "EvmNone",
    });
    transient = txv1.step(transient, { type: "walkNextChunk", txOutcome: "TxRpcError" });
    expect(transient.phase).toBe("ReadFailedTransient");
    expect(transient.cacheDisposition).toBe("CacheSkipTransientError");
    expect(transient.transientErrorPinned).toBe(false);
    expect(txv1.inv(transient)).toBe(true);
  });
});

describe("Vibestack spec parity: cache/cacheLifecycle (spec/cache/cacheLifecycle.md)", () => {
  it('coalesces concurrent cold reads via deduped() with 1 upstream call and bounds MemoryCache (spec/cache/cacheLifecycle.md, "Story: Single-flight coalescing, bounded LRU eviction, and compact TTL lifecycle")', async () => {
    let s = cacheSpec.initial;
    const inflight = new Map<string, Promise<unknown>>();
    let upstreamCalls = 0;

    s = cacheSpec.step(s, { type: "startSingleFlight" }, "PublicReader");
    for (let i = 0; i < 9; i++) {
      s = cacheSpec.step(s, { type: "coalesceWaiter" }, "PublicReader");
    }

    const results = await Promise.all(
      Array.from({ length: 10 }, () =>
        deduped(inflight, "hot-key", async () => {
          upstreamCalls += 1;
          await new Promise((r) => setTimeout(r, 5));
          return "verified-payload";
        }),
      ),
    );
    expect(upstreamCalls).toBe(1);
    expect(results.every((v) => v === "verified-payload")).toBe(true);
    expect(s.rpcCallsIssued).toBe(1);
    expect(s.inflightWaiters).toBe(9);

    s = cacheSpec.step(
      s,
      { type: "completeSingleFlightWrite", kind: "KindRowsCompactRef", blobUnits: 10 },
      "PublicReader",
    );
    expect(s.entryTier).toBe("TierMemoryAndDisk");
    expect(s.entryCompactRef).toBe(true);

    const mem = new MemoryCache<string>(cacheSpec.MAX_MEMORY_ENTRIES);
    for (let i = 0; i < cacheSpec.MAX_MEMORY_ENTRIES + 5; i++) {
      mem.set(`k-${i}`, `v-${i}`, 60_000);
    }
    expect(mem.size()).toBeLessThanOrEqual(cacheSpec.MAX_MEMORY_ENTRIES);

    for (let tick = 0; tick < cacheSpec.ROWS_COMPACT_TTL_TICKS; tick++) {
      s = cacheSpec.step(s, { type: "advanceTtlTick" }, "PublicReader");
    }
    expect(s.entryTier).toBe("TierEmpty");
    expect(cacheSpec.inv(s)).toBe(true);
  });

  it('enforces HTTP 451 writeUnlessDenied and admin-only WAL-safe snapshots (spec/cache/cacheLifecycle.md, "Story: HTTP 451 moderation and authenticated WAL-safe snapshots")', () => {
    expect(cacheSpec.admits.denyContent451).toEqual(["AdminOperator"]);
    expect(cacheSpec.admits.beginSnapshot).toEqual(["AdminOperator"]);
    expect(checkAdminAuth(undefined)).toBe(false);
    expect(checkAdminAuth("Bearer wrong-token")).toBe(false);

    let s = cacheSpec.step(cacheSpec.initial, { type: "startSingleFlight" }, "PublicReader");
    expect(cacheSpec.enabled(s, { type: "denyContent451" }, "PublicReader")).toBe(false);

    s = cacheSpec.step(s, { type: "denyContent451" }, "AdminOperator");
    expect(s.moderation).toBe("ModDenied451");
    expect(s.entryTier).toBe("TierEmpty");
    expect(
      cacheSpec.enabled(
        s,
        { type: "completeSingleFlightWrite", kind: "KindImmutableBlob", blobUnits: 10 },
        "PublicReader",
      ),
    ).toBe(false);

    s = cacheSpec.step(s, { type: "abortSingleFlight" }, "PublicReader");

    expect(
      cacheSpec.enabled(
        s,
        { type: "beginSnapshot", hasValidBearer: true, busyTimeoutMs: 5000 },
        "PublicReader",
      ),
    ).toBe(false);
    expect(
      cacheSpec.enabled(
        s,
        { type: "beginSnapshot", hasValidBearer: true, busyTimeoutMs: 1000 },
        "AdminOperator",
      ),
    ).toBe(false);

    s = cacheSpec.step(
      s,
      { type: "beginSnapshot", hasValidBearer: true, busyTimeoutMs: 5000 },
      "AdminOperator",
    );
    expect(s.activeSnapshots).toBe(1);
    expect(
      cacheSpec.enabled(
        s,
        { type: "beginSnapshot", hasValidBearer: true, busyTimeoutMs: 5000 },
        "AdminOperator",
      ),
    ).toBe(false);

    s = cacheSpec.step(s, { type: "abortVacuumFailure" }, "AdminOperator");
    expect(s.snapshotPhase).toBe("SnapFailedAborted");
    expect(s.activeSnapshots).toBe(0);
    expect(s.tmpStageUnits).toBe(0);
    expect(s.rawWalCopyUsed).toBe(false);
    expect(cacheSpec.inv(s)).toBe(true);
  });
});

describe("Vibestack spec parity: sites/siteRouting (spec/sites/siteRouting.md)", () => {
  it('protects /.well-known and blocks traversal with real site-hosts helpers (spec/sites/siteRouting.md, "Story: Host routing, /.well-known reservation, and origin sandboxing")', () => {
    expect(normalizeHost("Nubs.SOL.SITE:443")).toBe("nubs.sol.site");
    expect(isReservedGatewayPath("/table/abc/rows")).toBe(true);
    expect(isReservedGatewayPath("/cache/snapshot")).toBe(true);
    expect(isSafePath("../etc/passwd")).toBe(false);
    expect(isSafePath("//evil.example/a")).toBe(false);
    expect(isSafePath("/index.html")).toBe(true);

    const wellKnown = siteSpec.step(siteSpec.initial, {
      type: "routeRequest",
      host: "HostSolSiteTenant",
      path: "PathWellKnown",
    });
    expect(wellKnown.routeTarget).toBe("TargetWellKnownHandler");
    expect(siteSpec.inv(wellKnown)).toBe(true);

    const blocked = siteSpec.step(siteSpec.initial, {
      type: "routeRequest",
      host: "HostSolSiteTenant",
      path: "PathUnsafeTraversal",
    });
    expect(blocked.routeTarget).toBe("TargetBlocked400");
    expect(blocked.httpStatus).toBe(400);
    expect(siteSpec.inv(blocked)).toBe(true);
  });

  it('aligns Manifest v2 resolution, Range 206/416, SVG sandbox CSP, and /view proto sanitization (spec/sites/siteRouting.md, "Story: Manifest v2 resolution, Range/416 streaming, and XSS/SVG defenses")', () => {
    const manifest = parseManifest({
      index: { path: "app.html" },
      paths: { "app.html": { id: "sig-app" }, "logo.svg": { id: "sig-svg" } },
    });
    expect(resolveFile(manifest, "/")).toBe("sig-app");
    expect(resolveFile(manifest, "/logo.svg")).toBe("sig-svg");

    const rangeHit = parseRange("bytes=0-4", 10);
    expect(rangeHit).toEqual({ start: 0, end: 4 });
    expect(siteSpec.validByteRange({ rangeStart: 0, rangeEnd: 4, assetSize: 10 })).toBe(true);
    expect(parseRange("bytes=12-15", 10)).toBeNull();
    expect(siteSpec.validByteRange({ rangeStart: 12, rangeEnd: 15, assetSize: 10 })).toBe(false);

    const res206 = buildFileResponse(Buffer.from("0123456789"), "video.mp4", "bytes=0-4");
    expect(res206.status).toBe(206);
    expect(res206.headers.get("Content-Range")).toBe("bytes 0-4/10");

    let s = siteSpec.step(siteSpec.initial, {
      type: "routeRequest",
      host: "HostSolSiteTenant",
      path: "PathSiteAsset",
    });
    expect(s.originSandboxed).toBe(true);
    s = siteSpec.step(s, {
      type: "resolveManifest",
      manifestVer: 2,
      directFound: true,
      spaFallback: false,
      versionQuery: true,
    });
    s = siteSpec.step(s, {
      type: "serveSiteFile",
      kind: "ContentStaticAsset",
      wantRange: true,
      rangeStart: 0,
      rangeEnd: 4,
      assetSize: 10,
    });
    expect(s.httpStatus).toBe(206);
    expect(s.rangeOutcome).toBe("RangeSatisfiable206");
    expect(siteSpec.inv(s)).toBe(true);

    const svgBytes = Buffer.from('<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>');
    expect(detectImageType(svgBytes)).toBe("image/svg+xml");

    let imgFlow = siteSpec.step(siteSpec.initial, {
      type: "routeRequest",
      host: "HostGatewayApex",
      path: "PathReservedApi",
    });
    imgFlow = siteSpec.step(imgFlow, { type: "serveGatewayImage", kind: "ContentSvg" });
    expect(imgFlow.cspHeader).toBe("CspSvgSandbox");
    expect(siteSpec.inv(imgFlow)).toBe(true);

    let viewFlow = siteSpec.step(siteSpec.initial, {
      type: "routeRequest",
      host: "HostGatewayApex",
      path: "PathReservedApi",
    });
    viewFlow = siteSpec.step(viewFlow, {
      type: "serveViewConsole",
      rawProto: "ProtoInjectedPayload",
    });
    expect(viewFlow.effectiveProto).toBe("ProtoHttps");
    expect(siteSpec.validSafeProto(viewFlow.effectiveProto)).toBe(true);
    expect(viewFlow.cspHeader).toBe("CspViewStrict");
    expect(siteSpec.inv(viewFlow)).toBe(true);
  });
});

describe("Vibestack spec parity: ingest/notifyAndIndex (spec/ingest/notifyAndIndex.md)", () => {
  it('caps /notify body at 16 KB (413) and checks real Solana/EVM id validators (spec/ingest/notifyAndIndex.md, "Story: Ingest domains, body-size cap, and fail-closed chain proof checks")', () => {
    expect(ingestSpec.validNotifyPayload({ bodyBytes: 16384, hasValidTxId: true })).toBe(true);
    expect(ingestSpec.validNotifyPayload({ bodyBytes: 25_000_000, hasValidTxId: true })).toBe(false);

    expect(isValidPublicKey("11111111111111111111111111111111")).toBe(true);
    expect(isValidPublicKey("not-a-pda")).toBe(false);
    expect(isTxHash(`0x${"a".repeat(64)}`)).toBe(true);
    expect(isTxHash("0x1234")).toBe(false);
    expect(isEvmAddress("0x0000000000000000000000000000000000000001")).toBe(true);

    const rejected413 = ingestSpec.step(ingestSpec.initial, {
      type: "rejectOversizeNotify",
      bodyBytes: 25_000_000,
    });
    expect(rejected413.lastDecision).toBe("NotifyRejected413");
    expect(rejected413.lastHttpStatus).toBe(413);
    expect(rejected413.indexedCount).toBe(0);
    expect(ingestSpec.inv(rejected413)).toBe(true);
  });

  it('blocks unverified EVM cross-table poisoning and preserves cursor across sparse pages and /notify prepends (spec/ingest/notifyAndIndex.md, "Story: Hardened /notify ingestion and pagination cursor preservation")', () => {
    let s = ingestSpec.initial;

    s = ingestSpec.step(s, {
      type: "rejectUnverifiedNotify",
      chainKind: "IngestEvm",
      bodyBytes: 256,
      txFound: true,
      receiptSucceeded: true,
      contractMatched: true,
      tableMatched: false,
    });
    expect(s.lastDecision).toBe("NotifyRejectedUnverified");
    expect(s.lastHttpStatus).toBe(400);
    expect(s.indexedCount).toBe(0);

    expect(
      ingestSpec.enabled(s, {
        type: "ingestVerifiedNotify",
        chainKind: "IngestEvm",
        bodyBytes: 256,
        txFound: true,
        receiptSucceeded: false,
        contractMatched: true,
        tableMatched: true,
      }),
    ).toBe(false);

    s = ingestSpec.step(s, {
      type: "scanTablePage",
      chainKind: "IngestSolana",
      scannedSigs: 5,
      decodedRows: 2,
      olderHistoryExists: true,
    });
    expect(s.nextCursorPresent).toBe(true);
    expect(s.hasMoreHistory).toBe(true);

    s = ingestSpec.step(s, {
      type: "ingestVerifiedNotify",
      chainKind: "IngestSolana",
      bodyBytes: 256,
      txFound: true,
      receiptSucceeded: true,
      contractMatched: true,
      tableMatched: true,
    });
    expect(s.indexedCount).toBe(1);
    expect(s.nextCursorPresent).toBe(true);
    expect(s.bodyRowTrusted).toBe(false);
    expect(ingestSpec.inv(s)).toBe(true);
  });
});
