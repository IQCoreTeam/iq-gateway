import {
  DEFAULT_DISCOVERY_TTL_MS,
  DEFAULT_MAX_BYTES,
  DEFAULT_SEED_GATEWAYS,
  DEFAULT_TIMEOUT_MS,
  GatewayCapability,
} from "./constants.ts";
import { GatewayHealthRegistry } from "./health.ts";
import { LatencyHealthStrategy } from "./strategies.ts";
import type {
  BlastTpuOptions,
  BlastTpuResult,
  ChunkManifestRef,
  DiscoveryProvider,
  FetchMediaOptions,
  FetchSiteFileOptions,
  FetchTableRowsOptions,
  GatewayAttempt,
  GatewayHealth,
  RoutingStrategy,
  SiteManifest,
  TableRowsResult,
  TamperEvent,
  VerificationErrorCode,
  VerifiedFetchResult,
  WayfinderClientOptions,
  WayfinderFetchOptions,
  WayfinderTelemetry,
} from "./types.ts";
import {
  decodeCodeInBase64,
  normalizeExpectedSha256,
  parseResponseDigests,
  parseSiteManifest,
  sha256Hex,
  streamAndHashResponse,
  utf8Decode,
  verifyByteRangeResponse,
  withTimeout,
} from "./verify.ts";

export class WayfinderError extends Error {
  readonly attempts: GatewayAttempt[];
  readonly code?: VerificationErrorCode;

  constructor(message: string, attempts: GatewayAttempt[], code?: VerificationErrorCode) {
    super(message);
    this.name = "WayfinderError";
    this.attempts = attempts;
    this.code = code;
  }
}

export class WayfinderClient {
  private readonly registry: GatewayHealthRegistry;
  private readonly discovery?: DiscoveryProvider;
  private readonly discoveryTtlMs: number;
  private readonly strategy: RoutingStrategy;
  private readonly requireDigestDefault: boolean;
  private readonly timeoutMsDefault: number;
  private readonly maxBytesDefault: number;
  private readonly skipQuarantinedWhilePenalized: boolean;
  private readonly onTamperDetected?: (event: TamperEvent) => void;
  private readonly fetchImpl: typeof fetch;
  private readonly now: () => number;

  private lastDiscoveryAtMs: number | null = null;
  private totalFetches = 0;
  private totalSuccesses = 0;
  private totalFailures = 0;
  private totalFailovers = 0;
  private totalTamperDetections = 0;
  private totalCensorship451Failovers = 0;
  private totalTpuBlasts = 0;

  constructor(options: WayfinderClientOptions = {}) {
    this.now = options.now ?? (() => Date.now());
    this.fetchImpl = options.fetchImpl ?? fetch;
    this.discovery = options.discovery;
    this.discoveryTtlMs = options.discoveryTtlMs ?? DEFAULT_DISCOVERY_TTL_MS;
    this.requireDigestDefault = options.requireDigest ?? true;
    this.timeoutMsDefault = options.timeoutMs ?? DEFAULT_TIMEOUT_MS;
    this.maxBytesDefault = options.maxBytes ?? DEFAULT_MAX_BYTES;
    this.skipQuarantinedWhilePenalized = options.skipQuarantinedWhilePenalized ?? true;
    this.onTamperDetected = options.onTamperDetected;

    const initialGateways =
      options.gateways && options.gateways.length > 0
        ? options.gateways
        : options.discovery
          ? []
          : DEFAULT_SEED_GATEWAYS;

    this.registry = new GatewayHealthRegistry(initialGateways, {
      failurePenaltyMs: options.failurePenaltyMs,
      censorshipPenaltyMs: options.censorshipPenaltyMs,
      tamperPenaltyMs: options.tamperPenaltyMs,
      now: this.now,
    });
    this.strategy = options.strategy ?? new LatencyHealthStrategy();
  }

  getHealth(): GatewayHealth[] {
    return this.registry.snapshot();
  }

  getTelemetry(): WayfinderTelemetry {
    return {
      totalFetches: this.totalFetches,
      totalSuccesses: this.totalSuccesses,
      totalFailures: this.totalFailures,
      totalFailovers: this.totalFailovers,
      totalTamperDetections: this.totalTamperDetections,
      totalCensorship451Failovers: this.totalCensorship451Failovers,
      totalTpuBlasts: this.totalTpuBlasts,
      lastDiscoveryAtMs: this.lastDiscoveryAtMs,
      gateways: this.registry.snapshot(),
    };
  }

  resetHealth(gatewayUrl?: string): void {
    this.registry.reset(gatewayUrl);
  }

  /**
   * Refreshes the gateway pool from the configured DiscoveryProvider
   * (IQ DB Gateway Registry table, static seeds, composite, or custom adapter).
   */
  async refreshGateways(force = false, signal?: AbortSignal): Promise<GatewayHealth[]> {
    if (!this.discovery) return this.registry.snapshot();
    const t = this.now();
    if (
      !force &&
      this.lastDiscoveryAtMs !== null &&
      t - this.lastDiscoveryAtMs < this.discoveryTtlMs &&
      this.registry.size() > 0
    ) {
      return this.registry.snapshot();
    }

    const discovered = await this.discovery.discover({
      fetchImpl: this.fetchImpl,
      signal,
    });
    if (discovered.length > 0) {
      this.registry.upsertGateways(discovered, true);
      this.lastDiscoveryAtMs = t;
    } else if (this.registry.size() === 0) {
      this.registry.upsertGateways(DEFAULT_SEED_GATEWAYS, false);
    }
    return this.registry.snapshot();
  }

  private emitTamper(event: TamperEvent): void {
    this.totalTamperDetections += 1;
    if (this.onTamperDetected) {
      try {
        this.onTamperDetected(event);
      } catch {
        // Never allow telemetry hooks to break failover.
      }
    }
  }

  private async selectCandidates(
    path: string,
    requiredCapabilities: number | undefined,
    strategy: RoutingStrategy,
    signal: AbortSignal | undefined,
    emptyMessage: string,
  ): Promise<GatewayHealth[]> {
    await this.refreshGateways(false, signal);

    const nowMs = this.now();
    const allCandidates = await strategy.orderGateways(this.registry.snapshot(), {
      path,
      nowMs,
      fetchImpl: this.fetchImpl,
      requiredCapabilities,
      signal,
    });

    const candidates = this.skipQuarantinedWhilePenalized
      ? allCandidates.filter((gw) => !(gw.quarantined && gw.penaltyUntilMs > nowMs))
      : allCandidates;

    if (candidates.length === 0) {
      this.totalFailures += 1;
      throw new WayfinderError(emptyMessage, [], "no_capable_gateway");
    }
    return candidates;
  }

  private recordNetworkErrorAttempt(
    attempts: GatewayAttempt[],
    gateway: string,
    url: string,
    durationMs: number,
    err: unknown,
  ): void {
    const message = err instanceof Error ? err.message : String(err);
    const isTimeout =
      message.includes("wayfinder_timeout") ||
      (err instanceof Error && err.name === "AbortError");
    this.registry.recordFailure(gateway, message, false);
    attempts.push({
      gateway,
      url,
      ok: false,
      durationMs,
      errorCode: isTimeout ? "timeout" : "network_error",
      errorMessage: message,
    });
  }

  private recordTamperAttempt(
    attempts: GatewayAttempt[],
    params: {
      gateway: string;
      url: string;
      status: number;
      durationMs: number;
      code: VerificationErrorCode;
      message: string;
      expectedSha256?: string;
      headerDigest?: string;
      computedSha256?: string;
      resolvedId?: string;
      slot?: number;
    },
  ): void {
    this.registry.recordFailure(params.gateway, params.message, true);
    this.emitTamper({
      gateway: params.gateway,
      url: params.url,
      code: params.code,
      message: params.message,
      expectedSha256: params.expectedSha256,
      headerDigest: params.headerDigest,
      computedSha256: params.computedSha256,
      timestampMs: this.now(),
    });
    attempts.push({
      gateway: params.gateway,
      url: params.url,
      ok: false,
      status: params.status,
      durationMs: params.durationMs,
      errorCode: params.code,
      errorMessage: params.message,
      computedSha256: params.computedSha256,
      headerDigest: params.headerDigest,
      resolvedId: params.resolvedId,
      slot: params.slot,
    });
  }

  async fetch(
    path: string,
    options: WayfinderFetchOptions = {},
  ): Promise<VerifiedFetchResult> {
    const normalizedPath = path.startsWith("/") ? path : `/${path}`;
    const expectedSha256 = options.expectedSha256
      ? normalizeExpectedSha256(options.expectedSha256)
      : undefined;
    const expectedReprSha256 = options.expectedReprSha256
      ? normalizeExpectedSha256(options.expectedReprSha256)
      : undefined;
    const requireDigest =
      options.requireDigest ??
      (expectedSha256 || expectedReprSha256 ? false : this.requireDigestDefault);
    const timeoutMs = options.timeoutMs ?? this.timeoutMsDefault;
    const maxBytes = options.maxBytes ?? this.maxBytesDefault;
    const method = options.method ?? "GET";
    const failoverOn451 = options.failoverOn451 ?? true;
    const failoverOn404 = options.failoverOn404 ?? true;
    const strategy = options.strategy ?? this.strategy;

    const overallStart = performance.now();
    this.totalFetches += 1;

    const candidates = await this.selectCandidates(
      normalizedPath,
      options.requiredCapabilities,
      strategy,
      options.signal,
      `No eligible non-quarantined gateways available for ${normalizedPath}.`,
    );

    const attempts: GatewayAttempt[] = [];

    for (const gw of candidates) {
      if (options.signal?.aborted) {
        throw options.signal.reason ?? new Error("Wayfinder request aborted.");
      }

      const url = `${gw.url}${normalizedPath}`;
      const attemptStart = performance.now();
      const reqHeaders: Record<string, string> = { ...(options.headers ?? {}) };
      if (options.slotHint !== undefined && Number.isSafeInteger(options.slotHint)) {
        reqHeaders["X-IQ-Slot-Hint"] = String(options.slotHint);
      }

      try {
        const outcome = await withTimeout(timeoutMs, options.signal, async (signal) => {
          const requestBody =
            options.body instanceof Uint8Array
              ? new Uint8Array(options.body)
              : options.body;

          const response = await this.fetchImpl(url, {
            method,
            headers: reqHeaders,
            body: method === "POST" ? requestBody : undefined,
            redirect: "follow",
            signal,
          });

          const resolvedId = response.headers.get("x-iq-resolved-id") ?? undefined;
          const slotHeader = response.headers.get("x-iq-slot");
          const parsedSlot =
            slotHeader && /^\d+$/.test(slotHeader.trim())
              ? Number(slotHeader.trim())
              : undefined;

          if (response.status === 451) {
            await response.body?.cancel().catch(() => {});
            const durationMs = performance.now() - attemptStart;
            const msg = "Gateway returned HTTP 451 Unavailable For Legal Reasons.";
            this.registry.recordCensorship451(gw.url, msg);
            attempts.push({
              gateway: gw.url,
              url,
              ok: false,
              status: 451,
              durationMs,
              errorCode: "blocked_451",
              errorMessage: msg,
              resolvedId,
              slot: parsedSlot,
            });
            if (!failoverOn451) {
              this.totalFailures += 1;
              throw new WayfinderError("Content blocked (HTTP 451).", attempts, "blocked_451");
            }
            this.totalCensorship451Failovers += 1;
            return null;
          }

          if (!response.ok) {
            await response.body?.cancel().catch(() => {});
            const durationMs = performance.now() - attemptStart;
            const msg = `HTTP ${response.status} from ${gw.url}`;
            if (response.status >= 500 || response.status === 429) {
              this.registry.recordFailure(gw.url, msg, false);
            }
            attempts.push({
              gateway: gw.url,
              url,
              ok: false,
              status: response.status,
              durationMs,
              errorCode: "http_error",
              errorMessage: msg,
              resolvedId,
              slot: parsedSlot,
            });
            if (response.status === 404 && !failoverOn404) {
              this.totalFailures += 1;
              throw new WayfinderError(msg, attempts, "http_error");
            }
            return null;
          }

          const parsedDigest = parseResponseDigests(response.headers, response.status);
          if (!parsedDigest.ok) {
            if (
              parsedDigest.code === "malformed_digest" ||
              parsedDigest.code === "digest_mismatch"
            ) {
              await response.body?.cancel().catch(() => {});
              this.recordTamperAttempt(attempts, {
                gateway: gw.url,
                url,
                status: response.status,
                durationMs: performance.now() - attemptStart,
                code: parsedDigest.code,
                message: parsedDigest.message,
                expectedSha256: expectedSha256 ?? expectedReprSha256,
                resolvedId,
                slot: parsedSlot,
              });
              return null;
            }
            if (requireDigest) {
              await response.body?.cancel().catch(() => {});
              const durationMs = performance.now() - attemptStart;
              this.registry.recordFailure(gw.url, parsedDigest.message, false);
              attempts.push({
                gateway: gw.url,
                url,
                ok: false,
                status: response.status,
                durationMs,
                errorCode: parsedDigest.code,
                errorMessage: parsedDigest.message,
                resolvedId,
                slot: parsedSlot,
              });
              return null;
            }
          }

          const streamed = await streamAndHashResponse(response, maxBytes);
          const durationMs = performance.now() - attemptStart;
          if (!streamed.ok) {
            this.registry.recordFailure(gw.url, streamed.message, false);
            attempts.push({
              gateway: gw.url,
              url,
              ok: false,
              status: response.status,
              durationMs,
              errorCode: streamed.code,
              errorMessage: streamed.message,
              resolvedId,
              slot: parsedSlot,
            });
            return null;
          }

          let isFullRangeRepresentation = false;
          if (options.expectedByteRange) {
            const rangeCheck = verifyByteRangeResponse(
              options.expectedByteRange,
              response.status,
              response.headers,
              streamed.bytes.byteLength,
            );
            if (!rangeCheck.ok) {
              this.registry.recordFailure(gw.url, rangeCheck.message, false);
              attempts.push({
                gateway: gw.url,
                url,
                ok: false,
                status: response.status,
                durationMs,
                errorCode: "range_violation",
                errorMessage: rangeCheck.message,
                resolvedId,
                slot: parsedSlot,
              });
              return null;
            }
            isFullRangeRepresentation = rangeCheck.isFullRepresentation;
          }

          const headerDigest = parsedDigest.ok ? parsedDigest.hex : undefined;
          const reprDigest = parsedDigest.ok ? parsedDigest.reprHex : undefined;
          const headerDigestSource = parsedDigest.ok ? parsedDigest.source : undefined;
          const digestTarget = options.digestTarget ?? "body";

          let targetSha256 = streamed.sha256;
          if (options.extractPayload) {
            try {
              const payloadBytes = options.extractPayload(streamed.bytes, response.headers);
              targetSha256 = await sha256Hex(payloadBytes);
            } catch (err) {
              this.recordTamperAttempt(attempts, {
                gateway: gw.url,
                url,
                status: response.status,
                durationMs,
                code: "expected_hash_mismatch",
                message: `Payload extraction failed from ${gw.url}: ${
                  err instanceof Error ? err.message : String(err)
                }`,
                expectedSha256,
                headerDigest,
                computedSha256: streamed.sha256,
                resolvedId,
                slot: parsedSlot,
              });
              return null;
            }
          }

          if (headerDigest !== undefined) {
            const digestOk =
              digestTarget === "body"
                ? streamed.sha256 === headerDigest
                : digestTarget === "payload"
                  ? targetSha256 === headerDigest
                  : streamed.sha256 === headerDigest || targetSha256 === headerDigest;
            if (!digestOk) {
              const observed = digestTarget === "payload" ? targetSha256 : streamed.sha256;
              this.recordTamperAttempt(attempts, {
                gateway: gw.url,
                url,
                status: response.status,
                durationMs,
                code: "digest_mismatch",
                message: `Header digest mismatch from ${gw.url}: claimed ${headerDigest}, computed ${observed}`,
                expectedSha256,
                headerDigest,
                computedSha256: observed,
                resolvedId,
                slot: parsedSlot,
              });
              return null;
            }
          }

          // RFC 9530 Repr-Digest verification on HTTP 206 partial content responses:
          // - When the 206 covers the entire representation, verify computed SHA-256 directly.
          // - When expectedReprSha256 is provided, require matching Repr-Digest (on partial 206)
          //   or matching computed SHA-256 (on full 200 / full-range 206).
          if (
            response.status === 206 &&
            isFullRangeRepresentation &&
            reprDigest !== undefined &&
            streamed.sha256 !== reprDigest
          ) {
            this.recordTamperAttempt(attempts, {
              gateway: gw.url,
              url,
              status: response.status,
              durationMs,
              code: "digest_mismatch",
              message: `Repr-Digest mismatch on full-range HTTP 206 from ${gw.url}: claimed ${reprDigest}, computed ${streamed.sha256}`,
              expectedSha256: expectedReprSha256 ?? expectedSha256,
              headerDigest: reprDigest,
              computedSha256: streamed.sha256,
              resolvedId,
              slot: parsedSlot,
            });
            return null;
          }

          if (expectedReprSha256 !== undefined) {
            if (response.status === 206 && !isFullRangeRepresentation) {
              if (reprDigest === undefined) {
                const msg = `Missing Repr-Digest header on HTTP 206 response from ${gw.url}.`;
                this.registry.recordFailure(gw.url, msg, false);
                attempts.push({
                  gateway: gw.url,
                  url,
                  ok: false,
                  status: response.status,
                  durationMs,
                  errorCode: "missing_digest",
                  errorMessage: msg,
                  computedSha256: streamed.sha256,
                  resolvedId,
                  slot: parsedSlot,
                });
                return null;
              }
              if (reprDigest !== expectedReprSha256) {
                this.recordTamperAttempt(attempts, {
                  gateway: gw.url,
                  url,
                  status: response.status,
                  durationMs,
                  code: "digest_mismatch",
                  message: `Repr-Digest mismatch on HTTP 206 from ${gw.url}: expected ${expectedReprSha256}, claimed ${reprDigest}`,
                  expectedSha256: expectedReprSha256,
                  headerDigest: reprDigest,
                  computedSha256: streamed.sha256,
                  resolvedId,
                  slot: parsedSlot,
                });
                return null;
              }
            } else if (targetSha256 !== expectedReprSha256) {
              this.recordTamperAttempt(attempts, {
                gateway: gw.url,
                url,
                status: response.status,
                durationMs,
                code: "expected_hash_mismatch",
                message: `Expected representation SHA-256 mismatch from ${gw.url}: expected ${expectedReprSha256}, computed ${targetSha256}`,
                expectedSha256: expectedReprSha256,
                headerDigest: reprDigest ?? headerDigest,
                computedSha256: targetSha256,
                resolvedId,
                slot: parsedSlot,
              });
              return null;
            }
          }

          if (expectedSha256 !== undefined && targetSha256 !== expectedSha256) {
            this.recordTamperAttempt(attempts, {
              gateway: gw.url,
              url,
              status: response.status,
              durationMs,
              code: "expected_hash_mismatch",
              message: `Expected SHA-256 mismatch from ${gw.url}: expected ${expectedSha256}, computed ${targetSha256}`,
              expectedSha256,
              headerDigest: headerDigest ?? reprDigest,
              computedSha256: targetSha256,
              resolvedId,
              slot: parsedSlot,
            });
            return null;
          }

          this.registry.recordSuccess(gw.url, durationMs);
          attempts.push({
            gateway: gw.url,
            url,
            ok: true,
            status: response.status,
            durationMs,
            computedSha256: targetSha256,
            headerDigest: headerDigest ?? reprDigest,
            resolvedId,
            slot: parsedSlot,
          });
          this.totalSuccesses += 1;
          if (attempts.length > 1) {
            this.totalFailovers += 1;
          }

          const bytes = streamed.bytes;
          const verified =
            headerDigest !== undefined ||
            reprDigest !== undefined ||
            expectedSha256 !== undefined ||
            expectedReprSha256 !== undefined;
          return {
            ok: true as const,
            status: response.status,
            gateway: gw.url,
            url,
            headers: response.headers,
            bytes,
            bodySha256: streamed.sha256,
            sha256: targetSha256,
            headerDigest,
            reprDigest,
            headerDigestSource,
            resolvedId,
            slot: parsedSlot,
            verified,
            attempts,
            totalDurationMs: performance.now() - overallStart,
            text: () => utf8Decode(bytes),
            json: <T = unknown>() => JSON.parse(utf8Decode(bytes)) as T,
          };
        });
        if (outcome) return outcome;
      } catch (err) {
        if (err instanceof WayfinderError) throw err;
        this.recordNetworkErrorAttempt(
          attempts,
          gw.url,
          url,
          performance.now() - attemptStart,
          err,
        );
      }
    }

    this.totalFailures += 1;
    const summary = attempts
      .map((a) => `${a.gateway} (${a.errorCode ?? "error"}: ${a.errorMessage ?? ""})`)
      .join("; ");
    throw new WayfinderError(
      `All ${candidates.length} IQ gateways failed verification for ${normalizedPath}: ${summary}`,
      attempts,
    );
  }

  /**
   * Fetches `/media/:sig` with optional HTTP byte Range (`206 Partial Content` verification)
   * and SHA-256 integrity checking. Automatically selects MEDIA-capable gateways.
   */
  async fetchMedia(
    signature: string,
    options: FetchMediaOptions = {},
  ): Promise<VerifiedFetchResult> {
    const headers: Record<string, string> = { ...(options.headers ?? {}) };
    let expectedByteRange: string | undefined;
    if (options.range !== undefined) {
      expectedByteRange =
        typeof options.range === "string"
          ? options.range
          : `bytes=${options.range.start}-${options.range.end ?? ""}`;
      headers["Range"] = expectedByteRange;
    }

    return this.fetch(`/media/${encodeURIComponent(signature)}`, {
      ...options,
      headers,
      expectedByteRange,
      requiredCapabilities: GatewayCapability.MEDIA,
    });
  }

  /**
   * Fetches and parses `/site/:sig/manifest` from SITE-capable gateways.
   */
  async fetchSiteManifest(
    signature: string,
    options: Omit<WayfinderFetchOptions, "method" | "body" | "requiredCapabilities"> = {},
  ): Promise<{ manifest: SiteManifest; result: VerifiedFetchResult }> {
    const result = await this.fetch(`/site/${encodeURIComponent(signature)}/manifest`, {
      ...options,
      requiredCapabilities: GatewayCapability.SITE,
    });
    const raw = result.json<Record<string, unknown>>();
    return { manifest: parseSiteManifest(raw), result };
  }

  /**
   * Fetches `/site/:sig/:filePath` from SITE-capable gateways.
   * When `verifyAgainstManifest` is true and no `expectedSha256` was provided, resolves the
   * committed file hash from `/site/:sig/manifest` automatically.
   */
  async fetchSiteFile(
    signature: string,
    filePath = "",
    options: FetchSiteFileOptions = {},
  ): Promise<VerifiedFetchResult> {
    const cleanPath = filePath.replace(/^\/+/, "");
    let expectedSha256 = options.expectedSha256;
    let resolvedPath = cleanPath;

    if (!expectedSha256 && options.verifyAgainstManifest) {
      const { manifest } = await this.fetchSiteManifest(signature, {
        expectedSha256: options.manifestExpectedSha256,
        requireDigest: options.requireDigest,
        timeoutMs: options.timeoutMs,
        signal: options.signal,
        strategy: options.strategy,
      });
      const lookupPath = cleanPath || manifest.indexPath;
      resolvedPath = lookupPath;
      const entry = manifest.files[lookupPath];
      if (entry?.sha256) {
        expectedSha256 = entry.sha256;
      }
    }

    const suffix = resolvedPath ? `/${resolvedPath}` : "/";
    return this.fetch(`/site/${encodeURIComponent(signature)}${suffix}`, {
      ...options,
      expectedSha256,
      requiredCapabilities: GatewayCapability.SITE,
    });
  }

  /**
   * Fetches `/table/:tablePda/rows` from TABLE-capable gateways with query parameters
   * matching `iq-gateway` (`limit`, `before`, `fresh`).
   */
  async fetchTableRows<T = Record<string, unknown>>(
    tablePda: string,
    options: FetchTableRowsOptions = {},
  ): Promise<TableRowsResult<T>> {
    const params = new URLSearchParams();
    if (options.limit !== undefined) params.set("limit", String(options.limit));
    if (options.before !== undefined) params.set("before", options.before);
    if (options.fresh) params.set("fresh", "true");
    const query = params.toString();
    const path = `/table/${encodeURIComponent(tablePda)}/rows${query ? `?${query}` : ""}`;

    const result = await this.fetch(path, {
      ...options,
      // Table listings on standard gateways often use ETag rather than mandatory Content-Digest
      // unless caller explicitly opts in or supplies expectedSha256.
      requireDigest: options.requireDigest ?? false,
      requiredCapabilities: GatewayCapability.TABLE,
    });

    const raw = result.json<Record<string, unknown>>();
    const rows = Array.isArray(raw.rows) ? (raw.rows as T[]) : [];
    const cached = typeof raw.cached === "boolean" ? raw.cached : undefined;
    return { rows, cached, raw, result };
  }

  /**
   * Fetches `/data/:sig` with digest/commitment verification.
   */
  async fetchData(
    signature: string,
    options: WayfinderFetchOptions = {},
  ): Promise<VerifiedFetchResult> {
    return this.fetch(`/data/${encodeURIComponent(signature)}`, options);
  }

  /**
   * Verifies a chunked-site / `forever-magnet` chunk reference (`{ id, sha256, slot? }`)
   * fetched via `/data/:id`.
   */
  async fetchChunk(
    ref: ChunkManifestRef,
    options: Omit<WayfinderFetchOptions, "expectedSha256" | "extractPayload" | "slotHint"> = {},
  ): Promise<{ bytes: Uint8Array; result: VerifiedFetchResult }> {
    let decodedBytes: Uint8Array = new Uint8Array(0);
    const result = await this.fetch(`/data/${encodeURIComponent(ref.id)}`, {
      ...options,
      slotHint: ref.slot,
      expectedSha256: ref.sha256,
      digestTarget: options.digestTarget ?? "either",
      extractPayload: (bodyBytes) => {
        const parsed = JSON.parse(utf8Decode(bodyBytes)) as {
          signature?: unknown;
          data?: unknown;
        };
        if (parsed.signature !== ref.id || typeof parsed.data !== "string") {
          throw new Error("Unexpected /data envelope or mismatched signature.");
        }
        decodedBytes = decodeCodeInBase64(parsed.data);
        return decodedBytes;
      },
    });
    return { bytes: decodedBytes, result };
  }

  /**
   * Blasts a signed binary transaction bundle to `POST /tpu/blast`,
   * auto-selecting ONLY healthy gateways advertising the `TPU_RELAY` capability bit.
   * Honors HTTP 403 allowlist rejections immediately without penalizing an honest relay.
   */
  async blastTpu(
    bundleBytes: Uint8Array,
    options: BlastTpuOptions = {},
  ): Promise<BlastTpuResult> {
    if (bundleBytes.byteLength === 0) {
      throw new WayfinderError("Cannot blast an empty TPU bundle.", []);
    }

    const overallStart = performance.now();
    const timeoutMs = options.timeoutMs ?? this.timeoutMsDefault;
    const maxBytes = options.maxBytes ?? 1024 * 1024;
    const strategy = options.strategy ?? this.strategy;

    this.totalTpuBlasts += 1;
    const candidates = await this.selectCandidates(
      "/tpu/blast",
      GatewayCapability.TPU_RELAY,
      strategy,
      options.signal,
      "No healthy gateways advertise the TPU_RELAY capability.",
    );

    const attempts: GatewayAttempt[] = [];
    for (const gw of candidates) {
      if (options.signal?.aborted) {
        throw options.signal.reason ?? new Error("TPU blast aborted.");
      }

      const url = `${gw.url}/tpu/blast`;
      const attemptStart = performance.now();

      try {
        const outcome = await withTimeout(timeoutMs, options.signal, async (signal) => {
          const payloadCopy = new Uint8Array(bundleBytes.byteLength);
          payloadCopy.set(bundleBytes);

          const response = await this.fetchImpl(url, {
            method: "POST",
            headers: {
              "Content-Type": "application/octet-stream",
              ...(options.headers ?? {}),
            },
            body: payloadCopy,
            signal,
          });
          const durationMs = performance.now() - attemptStart;

          if (response.status === 403) {
            const text = await response.text().catch(() => "Forbidden");
            attempts.push({
              gateway: gw.url,
              url,
              ok: false,
              status: 403,
              durationMs,
              errorCode: "http_403_rejected",
              errorMessage: text,
            });
            this.totalFailures += 1;
            throw new WayfinderError(
              `TPU relay ${gw.url} rejected bundle (HTTP 403): ${text}`,
              attempts,
              "http_403_rejected",
            );
          }

          if (response.status === 451) {
            await response.body?.cancel().catch(() => {});
            this.registry.recordCensorship451(gw.url, "HTTP 451 on /tpu/blast");
            this.totalCensorship451Failovers += 1;
            attempts.push({
              gateway: gw.url,
              url,
              ok: false,
              status: 451,
              durationMs,
              errorCode: "blocked_451",
              errorMessage: "TPU relay returned HTTP 451.",
            });
            return null;
          }

          if (!response.ok) {
            await response.body?.cancel().catch(() => {});
            const msg = `HTTP ${response.status} from TPU relay ${gw.url}`;
            this.registry.recordFailure(gw.url, msg, false);
            attempts.push({
              gateway: gw.url,
              url,
              ok: false,
              status: response.status,
              durationMs,
              errorCode: "http_error",
              errorMessage: msg,
            });
            return null;
          }

          const streamed = await streamAndHashResponse(response, maxBytes);
          if (!streamed.ok) {
            this.registry.recordFailure(gw.url, streamed.message, false);
            attempts.push({
              gateway: gw.url,
              url,
              ok: false,
              status: response.status,
              durationMs,
              errorCode: streamed.code,
              errorMessage: streamed.message,
            });
            return null;
          }

          const telemetry =
            streamed.bytes.byteLength > 0
              ? (JSON.parse(utf8Decode(streamed.bytes)) as Record<string, unknown>)
              : {};

          this.registry.recordSuccess(gw.url, durationMs);
          attempts.push({
            gateway: gw.url,
            url,
            ok: true,
            status: response.status,
            durationMs,
          });
          this.totalSuccesses += 1;
          if (attempts.length > 1) {
            this.totalFailovers += 1;
          }

          return {
            ok: true as const,
            status: response.status,
            gateway: gw.url,
            url,
            telemetry,
            attempts,
            totalDurationMs: performance.now() - overallStart,
          };
        });
        if (outcome) return outcome;
      } catch (err) {
        if (err instanceof WayfinderError) throw err;
        this.recordNetworkErrorAttempt(
          attempts,
          gw.url,
          url,
          performance.now() - attemptStart,
          err,
        );
      }
    }

    this.totalFailures += 1;
    throw new WayfinderError(
      `All ${candidates.length} TPU_RELAY gateways failed for POST /tpu/blast.`,
      attempts,
    );
  }
}
