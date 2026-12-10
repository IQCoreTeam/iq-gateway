import { DEFAULT_DISCOVERY_TTL_MS, DEFAULT_SEED_GATEWAYS, GatewayCapability } from "./constants.ts";
import { normalizeGatewayUrl } from "./health.ts";
import type { DiscoveryProvider, GatewayDescriptor } from "./types.ts";
import { withTimeout } from "./verify.ts";

export interface IqDbTableDiscoveryOptions {
  /** Bootstrap gateway base URLs used to query `/table/:tablePda/rows`. */
  bootstrapGateways: readonly string[];
  /** On-chain IQ DB table PDA storing gateway registry rows. */
  registryTablePda: string;
  /** Maximum rows to fetch from the table. Default: 100. */
  limit?: number;
  /** Per-request timeout in ms. Default: 4000. */
  timeoutMs?: number;
  /** Allow http:// URLs (for local tests/dev). Default: false (require https://). */
  allowHttp?: boolean;
}

/**
 * Dynamic gateway discovery backed by an on-chain IQ DB table
 * (`GET /table/:tablePda/rows`) queried across bootstrap gateways.
 */
export class IqDbTableDiscoveryProvider implements DiscoveryProvider {
  readonly name = "iqdb-table-discovery";
  private readonly bootstrapGateways: string[];
  private readonly registryTablePda: string;
  private readonly limit: number;
  private readonly timeoutMs: number;
  private readonly allowHttp: boolean;

  constructor(options: IqDbTableDiscoveryOptions) {
    this.bootstrapGateways = options.bootstrapGateways.map(normalizeGatewayUrl);
    this.registryTablePda = options.registryTablePda;
    this.limit = options.limit ?? 100;
    this.timeoutMs = options.timeoutMs ?? 4_000;
    this.allowHttp = options.allowHttp ?? false;
  }

  async discover(options?: {
    fetchImpl?: typeof fetch;
    signal?: AbortSignal;
  }): Promise<GatewayDescriptor[]> {
    const fetchImpl = options?.fetchImpl ?? fetch;

    for (const base of this.bootstrapGateways) {
      try {
        const rows = await withTimeout(
          this.timeoutMs,
          options?.signal,
          async (signal) => {
            const res = await fetchImpl(
              `${base}/table/${encodeURIComponent(this.registryTablePda)}/rows?limit=${this.limit}`,
              { method: "GET", signal },
            );
            if (!res.ok) {
              await res.body?.cancel().catch(() => {});
              return null;
            }
            const payload = (await res.json()) as {
              rows?: Array<Record<string, unknown>>;
            };
            return Array.isArray(payload.rows) ? payload.rows : null;
          },
        );
        if (!rows) continue;

        const out: GatewayDescriptor[] = [];
        for (const row of rows) {
          const parsed = this.parseRow(row);
          if (parsed) out.push(parsed);
        }
        if (out.length > 0) return out;
      } catch {
        // Try next bootstrap gateway.
      }
    }

    return [];
  }

  private parseRow(row: Record<string, unknown>): GatewayDescriptor | null {
    // Support both flat rows and nested `{ data: { ... } }` IQ DB row envelopes.
    const candidate =
      typeof row.url === "string"
        ? row
        : row.data && typeof row.data === "object" && !Array.isArray(row.data)
          ? (row.data as Record<string, unknown>)
          : null;

    if (!candidate || typeof candidate.url !== "string") return null;
    if (candidate.active === false || candidate.status === "inactive") return null;

    let normalizedUrl: string;
    try {
      normalizedUrl = normalizeGatewayUrl(candidate.url);
    } catch {
      return null;
    }
    if (!this.allowHttp && !normalizedUrl.startsWith("https://")) {
      return null;
    }

    const caps =
      typeof candidate.capabilities_mask === "number"
        ? candidate.capabilities_mask
        : typeof candidate.capabilitiesMask === "number"
          ? candidate.capabilitiesMask
          : GatewayCapability.MEDIA | GatewayCapability.SITE | GatewayCapability.TABLE;

    return {
      url: normalizedUrl,
      name: typeof candidate.name === "string" ? candidate.name : undefined,
      operator: typeof candidate.operator === "string" ? candidate.operator : undefined,
      region: typeof candidate.region === "string" ? candidate.region : "global",
      tier:
        candidate.tier === "primary" ||
        candidate.tier === "akash" ||
        candidate.tier === "community" ||
        candidate.tier === "local"
          ? candidate.tier
          : "community",
      capabilitiesMask: caps,
      tpuIdentity:
        typeof candidate.tpu_identity === "string"
          ? candidate.tpu_identity
          : typeof candidate.tpuIdentity === "string"
            ? candidate.tpuIdentity
            : undefined,
      active: true,
    };
  }
}

/**
 * Static multi-operator seed fallback provider used when dynamic discovery is offline.
 */
export class SeedFallbackDiscoveryProvider implements DiscoveryProvider {
  readonly name = "seed-fallback-discovery";
  private readonly seeds: GatewayDescriptor[];

  constructor(seeds: readonly GatewayDescriptor[] = DEFAULT_SEED_GATEWAYS) {
    this.seeds = seeds.map((s) => ({ ...s }));
  }

  async discover(): Promise<GatewayDescriptor[]> {
    return this.seeds.map((s) => ({ ...s }));
  }
}

export interface CompositeDiscoveryOptions {
  providers: readonly DiscoveryProvider[];
  /** Cache TTL in milliseconds. Default: 60_000. */
  ttlMs?: number;
  /** Optional clock override for deterministic tests. */
  now?: () => number;
}

/**
 * Chains discovery providers (for example IQ DB registry table -> static seed fallback)
 * with TTL caching and URL deduplication.
 */
export class CompositeDiscoveryProvider implements DiscoveryProvider {
  readonly name = "composite-discovery";
  private readonly providers: readonly DiscoveryProvider[];
  private readonly ttlMs: number;
  private readonly now: () => number;
  private cached: GatewayDescriptor[] | null = null;
  private cachedAtMs = 0;

  constructor(options: CompositeDiscoveryOptions) {
    this.providers = options.providers;
    this.ttlMs = options.ttlMs ?? DEFAULT_DISCOVERY_TTL_MS;
    this.now = options.now ?? (() => Date.now());
  }

  invalidate(): void {
    this.cached = null;
    this.cachedAtMs = 0;
  }

  async discover(options?: {
    fetchImpl?: typeof fetch;
    signal?: AbortSignal;
  }): Promise<GatewayDescriptor[]> {
    const t = this.now();
    if (this.cached && t - this.cachedAtMs < this.ttlMs) {
      return this.cached.map((g) => ({ ...g }));
    }

    for (const provider of this.providers) {
      try {
        const discovered = await provider.discover(options);
        if (discovered.length > 0) {
          const deduped: GatewayDescriptor[] = [];
          const seen = new Set<string>();
          for (const gw of discovered) {
            try {
              const url = normalizeGatewayUrl(gw.url);
              if (seen.has(url)) continue;
              seen.add(url);
              deduped.push({ ...gw, url });
            } catch {
              // Skip invalid URLs.
            }
          }
          if (deduped.length > 0) {
            this.cached = deduped;
            this.cachedAtMs = t;
            return deduped.map((g) => ({ ...g }));
          }
        }
      } catch {
        // Fall through to next provider.
      }
    }

    return this.cached ? this.cached.map((g) => ({ ...g })) : [];
  }
}
