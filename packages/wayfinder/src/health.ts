import {
  DEFAULT_CENSORSHIP_PENALTY_MS,
  DEFAULT_EWMA_ALPHA,
  DEFAULT_FAILURE_PENALTY_MS,
  DEFAULT_TAMPER_PENALTY_MS,
  GatewayCapability,
} from "./constants.ts";
import type { GatewayHealth, GatewayInput } from "./types.ts";

export interface HealthRegistryOptions {
  failurePenaltyMs?: number;
  censorshipPenaltyMs?: number;
  tamperPenaltyMs?: number;
  ewmaAlpha?: number;
  now?: () => number;
}

export function normalizeGatewayUrl(raw: string): string {
  const parsed = new URL(raw.trim());
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    throw new Error(`Unsupported gateway protocol: ${parsed.protocol}`);
  }
  return parsed.href.replace(/\/+$/, "");
}

export interface NormalizedGatewayDescriptor {
  url: string;
  name: string;
  operator?: string;
  region: string;
  tier: GatewayHealth["tier"];
  capabilitiesMask: number;
  tpuIdentity?: string;
}

export function normalizeGatewayDescriptor(
  input: GatewayInput,
  index: number,
): NormalizedGatewayDescriptor {
  const defaultCaps =
    GatewayCapability.MEDIA | GatewayCapability.SITE | GatewayCapability.TABLE;

  if (typeof input === "string") {
    return {
      url: normalizeGatewayUrl(input),
      name: `gateway-${index + 1}`,
      region: "global",
      tier: "community",
      capabilitiesMask: defaultCaps,
    };
  }

  return {
    url: normalizeGatewayUrl(input.url),
    name: input.name ?? `gateway-${index + 1}`,
    operator: input.operator,
    region: input.region ?? "global",
    tier: input.tier ?? "community",
    capabilitiesMask: input.capabilitiesMask ?? defaultCaps,
    tpuIdentity: input.tpuIdentity,
  };
}

function computeHealthScore(rec: GatewayHealth, nowMs: number): number {
  if (rec.quarantined && rec.penaltyUntilMs > nowMs) return 0;
  // Bayesian smoothing (2 virtual successes) blended with observed success ratio.
  const successRatio = (rec.totalSuccesses + 2) / (rec.totalRequests + 2);
  const failureDecay = 1 / (1 + rec.consecutiveFailures * 1.5);
  const censorDecay = 1 / (1 + rec.censorship451Count * 0.5);
  const tamperDecay = rec.tamperCount > 0 ? 0.25 / rec.tamperCount : 1;
  const raw = successRatio * failureDecay * censorDecay * tamperDecay;
  return Math.max(0, Math.min(1, raw));
}

export class GatewayHealthRegistry {
  private readonly records = new Map<string, GatewayHealth>();
  private order: string[] = [];
  private readonly failurePenaltyMs: number;
  private readonly censorshipPenaltyMs: number;
  private readonly tamperPenaltyMs: number;
  private readonly ewmaAlpha: number;
  private readonly now: () => number;

  constructor(gateways: readonly GatewayInput[], opts: HealthRegistryOptions = {}) {
    this.failurePenaltyMs = opts.failurePenaltyMs ?? DEFAULT_FAILURE_PENALTY_MS;
    this.censorshipPenaltyMs = opts.censorshipPenaltyMs ?? DEFAULT_CENSORSHIP_PENALTY_MS;
    this.tamperPenaltyMs = opts.tamperPenaltyMs ?? DEFAULT_TAMPER_PENALTY_MS;
    this.ewmaAlpha = opts.ewmaAlpha ?? DEFAULT_EWMA_ALPHA;
    this.now = opts.now ?? (() => Date.now());

    this.upsertGateways(gateways, false);
  }

  size(): number {
    return this.order.length;
  }

  /**
   * Synchronizes discovered gateways into the registry while preserving live EWMA latency,
   * failure backoff, and cryptographic tamper quarantine state for existing nodes.
   */
  upsertGateways(gateways: readonly GatewayInput[], pruneMissing: boolean): void {
    const seen = new Set<string>();
    const nextOrder: string[] = [];

    for (let i = 0; i < gateways.length; i++) {
      const item = gateways[i]!;
      if (typeof item !== "string" && item.active === false) {
        continue;
      }
      const cfg = normalizeGatewayDescriptor(item, i);
      if (seen.has(cfg.url)) continue;
      seen.add(cfg.url);
      nextOrder.push(cfg.url);

      const existing = this.records.get(cfg.url);
      if (existing) {
        existing.name = cfg.name;
        existing.operator = cfg.operator ?? existing.operator;
        existing.region = cfg.region;
        existing.tier = cfg.tier;
        existing.capabilitiesMask = cfg.capabilitiesMask;
        existing.tpuIdentity = cfg.tpuIdentity ?? existing.tpuIdentity;
      } else {
        this.records.set(cfg.url, {
          url: cfg.url,
          name: cfg.name,
          operator: cfg.operator,
          region: cfg.region,
          tier: cfg.tier,
          capabilitiesMask: cfg.capabilitiesMask,
          tpuIdentity: cfg.tpuIdentity,
          healthy: true,
          quarantined: false,
          healthScore: 1,
          ewmaLatencyMs: null,
          consecutiveFailures: 0,
          censorship451Count: 0,
          tamperCount: 0,
          penaltyUntilMs: 0,
          totalRequests: 0,
          totalSuccesses: 0,
          totalFailures: 0,
        });
      }
    }

    if (pruneMissing && nextOrder.length > 0) {
      for (const existingUrl of this.order) {
        if (!seen.has(existingUrl)) {
          this.records.delete(existingUrl);
        }
      }
      this.order = nextOrder;
    } else {
      for (const url of nextOrder) {
        if (!this.order.includes(url)) {
          this.order.push(url);
        }
      }
    }
  }

  snapshot(): GatewayHealth[] {
    const t = this.now();
    return this.order.map((url) => {
      const rec = this.records.get(url)!;
      const penalized = rec.penaltyUntilMs > t;
      const quarantined = rec.quarantined && penalized;
      const snapshotRec: GatewayHealth = {
        ...rec,
        quarantined,
        healthy: !penalized && rec.consecutiveFailures === 0,
        healthScore: 0,
      };
      snapshotRec.healthScore = computeHealthScore(snapshotRec, t);
      return snapshotRec;
    });
  }

  recordSuccess(url: string, durationMs: number): void {
    const rec = this.records.get(url);
    if (!rec) return;
    const t = this.now();
    rec.totalRequests += 1;
    rec.totalSuccesses += 1;
    rec.consecutiveFailures = 0;
    rec.penaltyUntilMs = 0;
    rec.quarantined = false;
    rec.healthy = true;
    rec.lastError = undefined;
    rec.lastCheckedAt = t;
    const clampedMs = Math.max(0.1, durationMs);
    rec.ewmaLatencyMs =
      rec.ewmaLatencyMs === null
        ? clampedMs
        : this.ewmaAlpha * clampedMs + (1 - this.ewmaAlpha) * rec.ewmaLatencyMs;
    rec.healthScore = computeHealthScore(rec, t);
  }

  recordCensorship451(url: string, error: string): void {
    const rec = this.records.get(url);
    if (!rec) return;
    const t = this.now();
    rec.totalRequests += 1;
    rec.totalFailures += 1;
    rec.censorship451Count += 1;
    rec.consecutiveFailures += 1;
    rec.healthy = false;
    rec.lastError = error;
    rec.lastCheckedAt = t;
    const multiplier = Math.min(8, 2 ** Math.min(3, rec.censorship451Count - 1));
    rec.penaltyUntilMs = Math.max(rec.penaltyUntilMs, t + this.censorshipPenaltyMs * multiplier);
    rec.healthScore = computeHealthScore(rec, t);
  }

  recordFailure(url: string, error: string, isTamper: boolean): void {
    const rec = this.records.get(url);
    if (!rec) return;
    const t = this.now();
    rec.totalRequests += 1;
    rec.totalFailures += 1;
    rec.consecutiveFailures += 1;
    rec.healthy = false;
    rec.lastError = error;
    rec.lastCheckedAt = t;

    if (isTamper) {
      rec.quarantined = true;
      rec.tamperCount += 1;
      const multiplier = Math.min(16, 2 ** Math.min(4, rec.tamperCount - 1));
      rec.penaltyUntilMs = Math.max(rec.penaltyUntilMs, t + this.tamperPenaltyMs * multiplier);
    } else {
      const multiplier = Math.min(8, 2 ** Math.min(3, rec.consecutiveFailures - 1));
      rec.penaltyUntilMs = Math.max(rec.penaltyUntilMs, t + this.failurePenaltyMs * multiplier);
    }
    rec.healthScore = computeHealthScore(rec, t);
  }

  reset(url?: string): void {
    const targets = url ? [url] : this.order;
    for (const target of targets) {
      const rec = this.records.get(target);
      if (!rec) continue;
      rec.healthy = true;
      rec.quarantined = false;
      rec.consecutiveFailures = 0;
      rec.censorship451Count = 0;
      rec.tamperCount = 0;
      rec.penaltyUntilMs = 0;
      rec.lastError = undefined;
      rec.healthScore = 1;
    }
  }
}
