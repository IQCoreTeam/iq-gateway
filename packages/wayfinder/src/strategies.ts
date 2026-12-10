import type { GatewayHealth, RouteContext, RoutingStrategy } from "./types.ts";
import { withTimeout } from "./verify.ts";

function filterByCapabilities(
  gateways: readonly GatewayHealth[],
  requiredCapabilities: number | undefined,
): GatewayHealth[] {
  if (!requiredCapabilities) return [...gateways];
  return gateways.filter(
    (gw) => (gw.capabilitiesMask & requiredCapabilities) === requiredCapabilities,
  );
}

export interface LatencyHealthStrategyOptions {
  /** Baseline latency in ms for hyperbolic latency scoring. Default: 100. */
  latencyBaselineMs?: number;
  /** Assumed latency in ms for unmeasured gateways before their first request. Default: 120. */
  defaultLatencyMs?: number;
  /** Preferred geographic region bonus (adds +0.05 to score when matched). */
  preferredRegion?: string;
}

/**
 * Pure EWMA Latency + Health Routing Strategy:
 * - Filters by required capability bitmask (MEDIA, SITE, TABLE, TPU_RELAY, ARCHIVE).
 * - Demotes penalized / censored / quarantined nodes strictly behind healthy nodes.
 * - Ranks healthy gateways by healthScore * hyperbolic EWMA RTT factor (+ optional region affinity).
 */
export class LatencyHealthStrategy implements RoutingStrategy {
  readonly name = "latency-health";
  private readonly latencyBaselineMs: number;
  private readonly defaultLatencyMs: number;
  private readonly preferredRegion?: string;

  constructor(opts: LatencyHealthStrategyOptions = {}) {
    this.latencyBaselineMs = opts.latencyBaselineMs ?? 100;
    this.defaultLatencyMs = opts.defaultLatencyMs ?? 120;
    this.preferredRegion = opts.preferredRegion;
  }

  orderGateways(gateways: readonly GatewayHealth[], context: RouteContext): GatewayHealth[] {
    const eligible = filterByCapabilities(gateways, context.requiredCapabilities);
    if (eligible.length <= 1) return eligible;

    const scored = eligible.map((gw, idx) => {
      const penalized = gw.penaltyUntilMs > context.nowMs;
      const quarantined = gw.quarantined && penalized;
      const effectiveLatency = Math.max(1, gw.ewmaLatencyMs ?? this.defaultLatencyMs);
      const latencyFactor =
        this.latencyBaselineMs / (this.latencyBaselineMs + effectiveLatency);
      const regionBonus =
        this.preferredRegion && gw.region === this.preferredRegion ? 0.05 : 0;
      const score = gw.healthScore * latencyFactor + regionBonus;

      return { gw, idx, penalized, quarantined, score };
    });

    scored.sort((a, b) => {
      // 1. Active tamper quarantine always goes strictly last.
      if (a.quarantined !== b.quarantined) return a.quarantined ? 1 : -1;
      // 2. Any penalized (5xx / 429 / 451 cooldown) node goes behind healthy nodes.
      if (a.penalized !== b.penalized) return a.penalized ? 1 : -1;
      // 3. Higher composite (health * latency + region bonus) score wins.
      if (Math.abs(b.score - a.score) > 1e-9) return b.score - a.score;
      // 4. Deterministic tie-breaker: higher health score, then original index.
      if (Math.abs(b.gw.healthScore - a.gw.healthScore) > 1e-9) {
        return b.gw.healthScore - a.gw.healthScore;
      }
      return a.idx - b.idx;
    });

    return scored.map((entry) => entry.gw);
  }
}

export interface PreferredWithFallbackOptions {
  /** Preferred gateway URLs in priority order. Defaults to the order provided to WayfinderClient. */
  preferredUrls?: readonly string[];
}

/**
 * Routes to preferred gateways first while demoting penalized or tamper-quarantined gateways
 * behind healthy mirrors and respecting required capability masks.
 */
export class PreferredWithFallbackStrategy implements RoutingStrategy {
  readonly name = "preferred-with-fallback";
  private readonly preferredOrder: Map<string, number>;

  constructor(opts: PreferredWithFallbackOptions = {}) {
    this.preferredOrder = new Map();
    (opts.preferredUrls ?? []).forEach((url, index) => {
      this.preferredOrder.set(url.replace(/\/+$/, ""), index);
    });
  }

  orderGateways(gateways: readonly GatewayHealth[], context: RouteContext): GatewayHealth[] {
    const eligible = filterByCapabilities(gateways, context.requiredCapabilities);
    const indexed = eligible.map((gw, idx) => ({ gw, idx }));
    indexed.sort((a, b) => {
      const aQuarantined = a.gw.quarantined && a.gw.penaltyUntilMs > context.nowMs ? 1 : 0;
      const bQuarantined = b.gw.quarantined && b.gw.penaltyUntilMs > context.nowMs ? 1 : 0;
      if (aQuarantined !== bQuarantined) return aQuarantined - bQuarantined;

      const aPenalized = a.gw.penaltyUntilMs > context.nowMs ? 1 : 0;
      const bPenalized = b.gw.penaltyUntilMs > context.nowMs ? 1 : 0;
      if (aPenalized !== bPenalized) return aPenalized - bPenalized;

      const aRank = this.preferredOrder.get(a.gw.url) ?? this.preferredOrder.size + a.idx;
      const bRank = this.preferredOrder.get(b.gw.url) ?? this.preferredOrder.size + b.idx;
      return aRank - bRank;
    });
    return indexed.map((entry) => entry.gw);
  }
}

export interface FastestPingOptions {
  probePath?: string;
  probeTimeoutMs?: number;
  probeTtlMs?: number;
  probeMethod?: "GET" | "HEAD";
}

interface ProbeEntry {
  latencyMs: number;
  probedAtMs: number;
  reachable: boolean;
}

/**
 * Probes gateways concurrently (with TTL caching) and orders healthy, unpenalized gateways
 * by lowest observed latency with health-score tie-breaking.
 */
export class FastestPingStrategy implements RoutingStrategy {
  readonly name = "fastest-ping";
  private readonly probePath: string;
  private readonly probeTimeoutMs: number;
  private readonly probeTtlMs: number;
  private readonly probeMethod: "GET" | "HEAD";
  private readonly cache = new Map<string, ProbeEntry>();

  constructor(opts: FastestPingOptions = {}) {
    this.probePath = opts.probePath ?? "/health";
    this.probeTimeoutMs = opts.probeTimeoutMs ?? 1500;
    this.probeTtlMs = opts.probeTtlMs ?? 30_000;
    this.probeMethod = opts.probeMethod ?? "GET";
  }

  clearCache(): void {
    this.cache.clear();
  }

  private async probeGateway(gw: GatewayHealth, context: RouteContext): Promise<ProbeEntry> {
    const cached = this.cache.get(gw.url);
    if (cached && context.nowMs - cached.probedAtMs < this.probeTtlMs) {
      return cached;
    }

    const start = performance.now();
    try {
      const ok = await withTimeout(this.probeTimeoutMs, context.signal, async (signal) => {
        const res = await context.fetchImpl(`${gw.url}${this.probePath}`, {
          method: this.probeMethod,
          signal,
        });
        await res.body?.cancel().catch(() => {});
        return res.ok;
      });
      const latencyMs = Math.max(0.01, performance.now() - start);
      const entry: ProbeEntry = {
        latencyMs: ok ? latencyMs : Number.POSITIVE_INFINITY,
        probedAtMs: context.nowMs,
        reachable: ok,
      };
      this.cache.set(gw.url, entry);
      return entry;
    } catch {
      const entry: ProbeEntry = {
        latencyMs: Number.POSITIVE_INFINITY,
        probedAtMs: context.nowMs,
        reachable: false,
      };
      this.cache.set(gw.url, entry);
      return entry;
    }
  }

  async orderGateways(
    gateways: readonly GatewayHealth[],
    context: RouteContext,
  ): Promise<GatewayHealth[]> {
    const eligible = filterByCapabilities(gateways, context.requiredCapabilities);
    const probed = await Promise.all(
      eligible.map(async (gw, idx) => {
        const penalized = gw.penaltyUntilMs > context.nowMs;
        const quarantined = gw.quarantined && penalized;
        const probe = penalized
          ? { latencyMs: Number.POSITIVE_INFINITY, probedAtMs: context.nowMs, reachable: false }
          : await this.probeGateway(gw, context);
        return { gw, idx, penalized, quarantined, probe };
      }),
    );

    probed.sort((a, b) => {
      if (a.quarantined !== b.quarantined) return a.quarantined ? 1 : -1;
      if (a.penalized !== b.penalized) return a.penalized ? 1 : -1;
      if (a.probe.reachable !== b.probe.reachable) return a.probe.reachable ? -1 : 1;
      const aLat = Number.isFinite(a.probe.latencyMs)
        ? a.probe.latencyMs
        : (a.gw.ewmaLatencyMs ?? Number.POSITIVE_INFINITY);
      const bLat = Number.isFinite(b.probe.latencyMs)
        ? b.probe.latencyMs
        : (b.gw.ewmaLatencyMs ?? Number.POSITIVE_INFINITY);
      if (Math.abs(aLat - bLat) > 2) return aLat - bLat;
      if (Math.abs(b.gw.healthScore - a.gw.healthScore) > 1e-9) {
        return b.gw.healthScore - a.gw.healthScore;
      }
      return a.idx - b.idx;
    });

    return probed.map((entry) => entry.gw);
  }
}
