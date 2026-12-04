// Unified multi-RPC Solana connection pool with 429/failure rotation and
// outside-queue backoff sleeps (zero queue slot starvation, zero global mutation).

import { Connection } from "@solana/web3.js";
import { enqueueRpc, getQueueStats, type Priority } from "../rpc-queue";
import { HELIUS_RPC } from "./helius";

export interface PoolEndpoint {
  url: string;
  connection: Connection;
  cooldownUntil: number;
  calls: number;
  errors: number;
  rateLimited: number;
}

const DEFAULT_FALLBACK_RPC = "https://api.mainnet-beta.solana.com";
const RATE_LIMIT_COOLDOWN_MS = 10_000;
const ERROR_COOLDOWN_MS = 5_000;

function parseConfiguredEndpoints(): string[] {
  const urls: string[] = [];
  const add = (raw: string | undefined | null) => {
    if (!raw) return;
    const trimmed = raw.trim();
    if (trimmed && !urls.includes(trimmed)) urls.push(trimmed);
  };

  if (process.env.SOLANA_RPC_ENDPOINTS) {
    for (const part of process.env.SOLANA_RPC_ENDPOINTS.split(",")) {
      add(part);
    }
  }
  add(HELIUS_RPC);
  add(process.env.SOLANA_RPC_ENDPOINT);
  if (urls.length === 0) add(DEFAULT_FALLBACK_RPC);
  return urls;
}

function isRateLimitError(msg: string): boolean {
  return msg.includes("429") || /rate[- ]?limit|too many requests|max usage reached/i.test(msg);
}

function isTransientNetworkError(msg: string): boolean {
  return (
    msg.includes("fetch failed") ||
    msg.includes("ECONNREFUSED") ||
    msg.includes("ETIMEDOUT") ||
    msg.includes("503") ||
    msg.includes("502") ||
    msg.includes("504") ||
    msg.includes("abort")
  );
}

export class SolanaRpcPool {
  private endpoints: PoolEndpoint[];
  private cursor = 0;
  private metrics = {
    totalCalls: 0,
    rateLimited: 0,
    errors: 0,
    rotations: 0,
    hedgedWins: 0,
  };

  constructor(urls?: string[]) {
    const list = urls && urls.length > 0 ? urls : parseConfiguredEndpoints();
    this.endpoints = list.map((url) => ({
      url,
      connection: new Connection(url),
      cooldownUntil: 0,
      calls: 0,
      errors: 0,
      rateLimited: 0,
    }));
  }

  getEndpoints(): readonly PoolEndpoint[] {
    return this.endpoints;
  }

  getPrimaryConnection(): Connection {
    return this.pickEndpoint().connection;
  }

  getPrimaryUrl(): string {
    return this.pickEndpoint().url;
  }

  pickEndpoint(exclude?: Set<string>): PoolEndpoint {
    const now = Date.now();
    const len = this.endpoints.length;
    for (let offset = 0; offset < len; offset++) {
      const idx = (this.cursor + offset) % len;
      const ep = this.endpoints[idx];
      if (exclude?.has(ep.url)) continue;
      if (ep.cooldownUntil <= now) return ep;
    }
    // All endpoints in cooldown: pick the one whose cooldown expires soonest.
    let best = this.endpoints[0];
    for (const ep of this.endpoints) {
      if (exclude?.has(ep.url)) continue;
      if (ep.cooldownUntil < best.cooldownUntil) best = ep;
    }
    return best;
  }

  private rotateFrom(ep: PoolEndpoint, rateLimited: boolean): void {
    const now = Date.now();
    if (rateLimited) {
      ep.rateLimited++;
      this.metrics.rateLimited++;
      ep.cooldownUntil = now + RATE_LIMIT_COOLDOWN_MS;
    } else {
      ep.cooldownUntil = now + ERROR_COOLDOWN_MS;
    }
    if (this.endpoints.length > 1) {
      const idx = this.endpoints.indexOf(ep);
      if (idx >= 0) {
        this.cursor = (idx + 1) % this.endpoints.length;
        this.metrics.rotations++;
      }
    }
  }

  /**
   * Execute an RPC call with priority queue admission, automatic 429/error
   * endpoint rotation, and exponential backoff sleeping OUTSIDE the queue slot
   * so stalled retries never starve interactive requests.
   */
  async execute<T>(
    fn: (conn: Connection, url: string) => Promise<T>,
    priority: Priority = "interactive",
    maxRetries = 2,
    opts?: { hedgeDelayMs?: number },
  ): Promise<T> {
    const tried = new Set<string>();
    const hedgeDelayMs =
      opts?.hedgeDelayMs ??
      (process.env.RPC_HEDGE_DELAY_MS ? Number(process.env.RPC_HEDGE_DELAY_MS) : 0);

    for (let attempt = 0; attempt <= maxRetries; attempt++) {
      const ep = this.pickEndpoint(attempt > 0 && tried.size < this.endpoints.length ? tried : undefined);
      tried.add(ep.url);

      try {
        // Optional hedged secondary RPC read when multiple endpoints are configured.
        if (
          attempt === 0 &&
          hedgeDelayMs > 0 &&
          Number.isFinite(hedgeDelayMs) &&
          this.endpoints.length > 1 &&
          priority === "interactive"
        ) {
          const secondary = this.pickEndpoint(new Set([ep.url]));
          if (secondary.url !== ep.url) {
            return await this.runHedged(ep, secondary, fn, priority, hedgeDelayMs);
          }
        }

        return await enqueueRpc(priority, async () => {
          this.metrics.totalCalls++;
          ep.calls++;
          return await fn(ep.connection, ep.url);
        });
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        const is429 = isRateLimitError(msg);
        const isNet = isTransientNetworkError(msg);
        ep.errors++;

        if ((is429 || isNet) && attempt < maxRetries) {
          this.rotateFrom(ep, is429);
          // Backoff sleep runs strictly OUTSIDE enqueueRpc so no queue slot is held!
          const delayMs = this.endpoints.length > 1 && tried.size < this.endpoints.length
            ? 50
            : Math.min(250 * 2 ** attempt, 2000);
          await new Promise((r) => setTimeout(r, delayMs));
          continue;
        }

        this.metrics.errors++;
        throw err;
      }
    }
    throw new Error("unreachable");
  }

  private async runHedged<T>(
    primary: PoolEndpoint,
    secondary: PoolEndpoint,
    fn: (conn: Connection, url: string) => Promise<T>,
    priority: Priority,
    delayMs: number,
  ): Promise<T> {
    let settled = false;
    let timer: ReturnType<typeof setTimeout> | null = null;

    const primaryPromise = enqueueRpc(priority, async () => {
      this.metrics.totalCalls++;
      primary.calls++;
      return await fn(primary.connection, primary.url);
    });

    return await new Promise<T>((resolve, reject) => {
      let failures = 0;
      let firstErr: unknown = null;
      let launchedSecondary = false;

      const onResolve = (val: T, fromSecondary: boolean) => {
        if (settled) return;
        settled = true;
        if (timer) clearTimeout(timer);
        if (fromSecondary) this.metrics.hedgedWins++;
        resolve(val);
      };

      const onReject = (err: unknown) => {
        if (settled) return;
        failures++;
        if (!firstErr) firstErr = err;
        if (!launchedSecondary) {
          if (timer) clearTimeout(timer);
          launchSecondary();
          return;
        }
        if (failures >= 2) {
          settled = true;
          reject(firstErr);
        }
      };

      const launchSecondary = () => {
        if (settled || launchedSecondary) return;
        launchedSecondary = true;
        enqueueRpc(priority, async () => {
          this.metrics.totalCalls++;
          secondary.calls++;
          return await fn(secondary.connection, secondary.url);
        }).then((v) => onResolve(v, true), onReject);
      };

      timer = setTimeout(launchSecondary, delayMs);
      primaryPromise.then((v) => onResolve(v, false), onReject);
    });
  }

  getMetrics() {
    return {
      ...this.metrics,
      endpointCount: this.endpoints.length,
      queue: getQueueStats(),
    };
  }
}

let defaultPool: SolanaRpcPool | null = null;

export function getSolanaRpcPool(): SolanaRpcPool {
  if (!defaultPool) defaultPool = new SolanaRpcPool();
  return defaultPool;
}

export function resetSolanaRpcPool(urls?: string[]): SolanaRpcPool {
  defaultPool = new SolanaRpcPool(urls);
  return defaultPool;
}

export function withSolanaRpc<T>(
  fn: (conn: Connection, url: string) => Promise<T>,
  priority: Priority = "interactive",
  maxRetries = 2,
): Promise<T> {
  return getSolanaRpcPool().execute(fn, priority, maxRetries);
}
