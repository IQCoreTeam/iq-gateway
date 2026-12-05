// SNS domain -> IQ manifest sig resolver.
// Enforces 3-state negative caching: confirmed missing records cache NEGATIVE_MARKER
// for SNS_TTL_MS, while transient RPC errors never poison memory or disk caches.

import {
  Record,
  getMultipleRecordsV2,
  getRecordV2,
  getNameOwner,
  getDomainKeySync,
} from "@bonfida/spl-name-service";
import { MemoryCache, getDiskCache, setDiskCache, deduped } from "../../cache";
import { evaluateReadOutcome } from "../../verified/chain";
import { withSolanaRpc } from "./rpc-pool";

const TX_SIG_RE = /^[1-9A-HJ-NP-Za-km-z]{86,90}$/;
const SITE_PATH_RE = /\/site\/([1-9A-HJ-NP-Za-km-z]{86,90})(\/[^\s?#]*)?/;
const SNS_TTL_MS = 5 * 60 * 1000;
export const SNS_MIN_TTL_SECONDS = 60;
export const SNS_MAX_TTL_SECONDS = 86_400;
const NEGATIVE_MARKER = "__none__";

export const snsCache = new MemoryCache<string>(500);
export const snsInflight = new Map<string, Promise<string | null>>();

/** Clamp SNS resolution TTL to [60, 86400] seconds. */
export function clampSnsTtlSeconds(rawSeconds?: number): number {
  if (typeof rawSeconds !== "number" || !Number.isFinite(rawSeconds)) {
    return Math.round(SNS_TTL_MS / 1000);
  }
  return Math.min(SNS_MAX_TTL_SECONDS, Math.max(SNS_MIN_TTL_SECONDS, Math.round(rawSeconds)));
}

/** Parse `<undername>_<domain>` (e.g. `blog_alice` from `blog_alice.sol.site`)
 *  into `{ undername, domain, snsLookupName }`. Plain `alice` returns `undername: null`. */
export function parseSnsHostLabel(rawLabel: string): {
  undername: string | null;
  domain: string;
  snsLookupName: string;
} {
  const cleaned = rawLabel.trim().toLowerCase().replace(/\.sol(\.site)?$/, "");
  const sep = cleaned.indexOf("_");
  if (sep > 0 && sep < cleaned.length - 1) {
    const undername = cleaned.slice(0, sep);
    const domain = cleaned.slice(sep + 1);
    if (/^[a-z0-9-]+$/.test(undername) && /^[a-z0-9-]+$/.test(domain)) {
      return { undername, domain, snsLookupName: `${undername}.${domain}` };
    }
  }
  return { undername: null, domain: cleaned, snsLookupName: cleaned };
}

function parseSiteTarget(value: string): string | null {
  const trimmed = value.trim();
  if (!trimmed) return null;
  if (TX_SIG_RE.test(trimmed)) return trimmed;
  const m = trimmed.match(SITE_PATH_RE);
  if (m) {
    const tail = m[2] && m[2] !== "/" ? m[2] : "";
    return m[1] + tail;
  }
  return null;
}

function isMissingDomainError(e: unknown): boolean {
  return e instanceof Error && /not found|invalid domain|does not exist/i.test(e.message);
}

export async function resolveDomainToSig(domain: string, fresh = false): Promise<string | null> {
  const parsed = parseSnsHostLabel(domain);
  const key = parsed.snsLookupName;

  if (!fresh) {
    const mem = snsCache.get(key);
    if (mem !== null) return mem === NEGATIVE_MARKER ? null : mem;

    const disk = await getDiskCache("sns", key);
    if (disk) {
      const v = disk.toString();
      snsCache.set(key, v, SNS_TTL_MS);
      return v === NEGATIVE_MARKER ? null : v;
    }
  }

  // Returns string (hit), NEGATIVE_MARKER (confirmed miss), or null (transient RPC error - do NOT cache).
  const stored = await deduped(snsInflight, key, async (): Promise<string | null> => {
    try {
      const probe = [Record.Url, Record.TXT] as const;
      const recs = await withSolanaRpc((conn) => getMultipleRecordsV2(conn, key, [...probe]), "interactive");
      for (let idx = 0; idx < recs.length; idx++) {
        const r = recs[idx];
        const kind = probe[idx];
        let value: string | null = null;
        if (kind === Record.TXT && typeof r?.deserializedContent === "string") {
          value = r.deserializedContent.trim();
        }
        if (!value) {
          const data = r?.retrievedRecord?.data;
          const cl = r?.retrievedRecord?.header?.contentLength;
          if (!data || typeof cl !== "number" || cl <= 0 || cl > data.length) continue;
          const buf = Buffer.from(data);
          value = buf.subarray(buf.length - cl).toString("utf-8").trim();
        }
        const target = parseSiteTarget(value);
        if (target) return target;
      }
      // Confirmed absent: no matching URL/TXT record found on chain.
      evaluateReadOutcome("solana", "missing");
      return NEGATIVE_MARKER;
    } catch (e) {
      if (isMissingDomainError(e)) {
        evaluateReadOutcome("solana", "missing");
        return NEGATIVE_MARKER;
      }
      // Transient RPC failure: never cache __none__!
      evaluateReadOutcome("solana", "transient");
      return null;
    }
  });

  if (stored === null) return null;
  snsCache.set(key, stored, SNS_TTL_MS);
  await setDiskCache("sns", key, Buffer.from(stored));
  return stored === NEGATIVE_MARKER ? null : stored;
}

const DAY_MS = 24 * 60 * 60 * 1000;

async function cachedDomainLookup(
  kind: string,
  domain: string,
  fresh: boolean,
  fetcher: () => Promise<string | null>,
  ttlMs: number = DAY_MS,
): Promise<string | null> {
  const key = `${kind}:${domain.toLowerCase()}`;

  if (!fresh) {
    const mem = snsCache.get(key);
    if (mem !== null) return mem === NEGATIVE_MARKER ? null : mem;
    const disk = await getDiskCache("sns", key);
    if (disk) {
      const v = disk.toString();
      snsCache.set(key, v, ttlMs);
      return v === NEGATIVE_MARKER ? null : v;
    }
  }

  const stored = await deduped(snsInflight, key, async () => (await fetcher()) ?? NEGATIVE_MARKER);
  if (stored === null) return null;

  snsCache.set(key, stored, ttlMs);
  await setDiskCache("sns", key, Buffer.from(stored));
  return stored === NEGATIVE_MARKER ? null : stored;
}

function nullIfMissingElseThrow(e: unknown): null {
  if (isMissingDomainError(e)) return null;
  throw e;
}

export function resolveDomainOwner(domain: string, fresh = false): Promise<string | null> {
  return cachedDomainLookup("owner", domain, fresh, async () => {
    try {
      const { pubkey } = getDomainKeySync(domain);
      const { registry } = await withSolanaRpc((conn) => getNameOwner(conn, pubkey), "interactive");
      return registry.owner.toBase58();
    } catch (e) {
      return nullIfMissingElseThrow(e);
    }
  });
}

async function readSolRecord(domain: string): Promise<string | null> {
  try {
    const res = await withSolanaRpc(
      (conn) => getRecordV2(conn, domain, Record.SOL, { deserialize: true }),
      "interactive",
    );
    return res?.deserializedContent?.trim() || null;
  } catch (e) {
    return nullIfMissingElseThrow(e);
  }
}

async function readCnameRecord(domain: string): Promise<string | null> {
  try {
    const res = await withSolanaRpc((conn) => getRecordV2(conn, domain, Record.CNAME), "interactive");
    const data = res?.retrievedRecord?.data;
    const cl = res?.retrievedRecord?.header?.contentLength;
    if (!data || typeof cl !== "number" || cl <= 0 || cl > data.length) return null;
    return Buffer.from(data).subarray(data.length - cl).toString("utf-8").trim() || null;
  } catch (e) {
    return nullIfMissingElseThrow(e);
  }
}

export function resolveDomainRecord(domain: string, fresh = false): Promise<string | null> {
  return cachedDomainLookup("record", domain, fresh, async () => {
    return (await readSolRecord(domain)) ?? (await readCnameRecord(domain));
  });
}

async function readUrlRecord(domain: string): Promise<string | null> {
  try {
    const res = await withSolanaRpc((conn) => getRecordV2(conn, domain, Record.Url), "interactive");
    const data = res?.retrievedRecord?.data;
    const cl = res?.retrievedRecord?.header?.contentLength;
    if (!data || typeof cl !== "number" || cl <= 0 || cl > data.length) return null;
    return Buffer.from(data).subarray(data.length - cl).toString("utf-8").trim() || null;
  } catch (e) {
    return nullIfMissingElseThrow(e);
  }
}

export function resolveDomainUrl(domain: string, fresh = false): Promise<string | null> {
  return cachedDomainLookup("url", domain, fresh, () => readUrlRecord(domain));
}

async function readTxtRecord(domain: string): Promise<string | null> {
  try {
    const res = await withSolanaRpc(
      (conn) => getRecordV2(conn, domain, Record.TXT, { deserialize: true }),
      "interactive",
    );
    return res?.deserializedContent?.trim() || null;
  } catch (e) {
    return nullIfMissingElseThrow(e);
  }
}

export function resolveDomainPointer(domain: string, fresh = false): Promise<string | null> {
  return cachedDomainLookup(
    "pointer",
    domain,
    fresh,
    async () => {
      return (await readSolRecord(domain)) ?? (await readTxtRecord(domain));
    },
    SNS_TTL_MS,
  );
}
