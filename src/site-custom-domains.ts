// Opt-in self-serve DNS TXT custom domain routing (_iq.<domain>).
// Enabled when ENABLE_DNS_TXT_HOSTS=true (or via custom resolver in tests).
// Bounded 10,000-host LRU, 2s lookup timeout, clamped 60..3600s TTL.

import { resolveTxt } from "node:dns/promises";
import { MemoryCache } from "./cache/memory";

const MAX_CUSTOM_DOMAINS = 10_000;
const MIN_TTL_SEC = 60;
const MAX_TTL_SEC = 3600;
const DEFAULT_TTL_SEC = 300;
const DNS_TIMEOUT_MS = 2_000;

const TX_SIG_RE = /^[1-9A-HJ-NP-Za-km-z]{86,90}$/;
const SITE_PATH_RE = /\/site\/([1-9A-HJ-NP-Za-km-z]{86,90})(\/[^\s?#]*)?/;
const VALID_DOMAIN_RE = /^(?=.{1,253}$)(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}$/;

export interface CustomDomainResolution {
  sig: string;
  recordPath: string;
  ttlSeconds: number;
}

export type TxtResolver = (hostname: string) => Promise<string[][]>;

const NEGATIVE_SENTINEL = "__none__";
const customDomainCache = new MemoryCache<string>(MAX_CUSTOM_DOMAINS);
const customDomainInflight = new Map<string, Promise<CustomDomainResolution | null>>();

export function clampCustomDomainTtl(rawSeconds?: number): number {
  if (typeof rawSeconds !== "number" || !Number.isFinite(rawSeconds)) return DEFAULT_TTL_SEC;
  return Math.min(MAX_TTL_SEC, Math.max(MIN_TTL_SEC, Math.round(rawSeconds)));
}

export function isDnsTxtHostsEnabled(): boolean {
  return process.env.ENABLE_DNS_TXT_HOSTS === "true";
}

/** Parse `_iq.<domain>` TXT value into { sig, recordPath, ttlSeconds }.
 *  Supported formats:
 *    - bare Solana signature: `<sig>`
 *    - key-value: `iq=<sig>` or `sig=<sig>; ttl=600` or `target=/site/<sig>/index.html; ttl=120`
 *    - gateway URL: `https://gateway.iqlabs.dev/site/<sig>/` */
export function parseIqTxtRecord(raw: string): CustomDomainResolution | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;

  let ttlSeconds = DEFAULT_TTL_SEC;
  let candidate = trimmed;

  if (trimmed.includes("=") && !trimmed.startsWith("http://") && !trimmed.startsWith("https://")) {
    const parts = trimmed.split(/[;\s]+/).filter(Boolean);
    let found: string | null = null;
    for (const part of parts) {
      const eq = part.indexOf("=");
      if (eq <= 0) continue;
      const k = part.slice(0, eq).toLowerCase();
      const v = part.slice(eq + 1).trim();
      if (k === "ttl") {
        const parsed = Number(v);
        if (Number.isFinite(parsed)) ttlSeconds = clampCustomDomainTtl(parsed);
      } else if (k === "iq" || k === "sig" || k === "manifest" || k === "target") {
        found = v;
      }
    }
    if (!found) return null;
    candidate = found;
  }

  if (TX_SIG_RE.test(candidate)) {
    return { sig: candidate, recordPath: "", ttlSeconds };
  }
  const m = candidate.match(SITE_PATH_RE);
  if (m) {
    const tail = m[2] && m[2] !== "/" ? m[2].replace(/^\/+/, "") : "";
    return { sig: m[1], recordPath: tail, ttlSeconds };
  }
  return null;
}

export async function resolveCustomDomain(
  host: string,
  opts?: { resolver?: TxtResolver; timeoutMs?: number; fresh?: boolean },
): Promise<CustomDomainResolution | null> {
  const domain = host.trim().toLowerCase().replace(/\.$/, "");
  if (!VALID_DOMAIN_RE.test(domain) || domain.endsWith(".sol.site")) return null;

  if (!opts?.fresh) {
    const cached = customDomainCache.get(domain);
    if (cached !== null) {
      return cached === NEGATIVE_SENTINEL ? null : (JSON.parse(cached) as CustomDomainResolution);
    }
  }

  const existing = customDomainInflight.get(domain);
  if (existing) return existing;

  const lookup = (async (): Promise<CustomDomainResolution | null> => {
    const txtHost = `_iq.${domain}`;
    const resolver = opts?.resolver ?? ((h: string) => resolveTxt(h));
    const timeoutMs = opts?.timeoutMs ?? DNS_TIMEOUT_MS;

    let timer: ReturnType<typeof setTimeout> | null = null;
    try {
      const records = await Promise.race<string[][]>([
        resolver(txtHost),
        new Promise<string[][]>((_, reject) => {
          timer = setTimeout(() => reject(new Error("DNS_TIMEOUT")), timeoutMs);
        }),
      ]);
      if (timer) clearTimeout(timer);

      for (const chunks of records) {
        const joined = chunks.join("").trim();
        const parsed = parseIqTxtRecord(joined);
        if (parsed) {
          customDomainCache.set(domain, JSON.stringify(parsed), parsed.ttlSeconds * 1000);
          return parsed;
        }
      }
      // Confirmed absent TXT record: negative-cache for MIN_TTL_SEC.
      customDomainCache.set(domain, NEGATIVE_SENTINEL, MIN_TTL_SEC * 1000);
      return null;
    } catch (e: unknown) {
      if (timer) clearTimeout(timer);
      const code = (e as { code?: string })?.code;
      if (code === "ENOTFOUND" || code === "ENODATA") {
        customDomainCache.set(domain, NEGATIVE_SENTINEL, MIN_TTL_SEC * 1000);
      }
      // Transient DNS error or timeout: do NOT poison cache.
      return null;
    } finally {
      customDomainInflight.delete(domain);
    }
  })();

  customDomainInflight.set(domain, lookup);
  return lookup;
}

export function clearCustomDomainCache(): void {
  customDomainCache.clear();
}
