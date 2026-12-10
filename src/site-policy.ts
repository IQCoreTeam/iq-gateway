// Sanitized per-site _site.json policy parser and header applier.
// Bounds size (<= 4,096 B), clamps cache TTL (<= 86,400 s), validates https://
// CORS origins (adding Vary: Origin), sanitizes CSP, and enforces nosniff.

import { isSafePath } from "./site-hosts";

export const MAX_SITE_POLICY_BYTES = 4096;
export const MAX_SITE_POLICY_MAX_AGE_SECS = 86_400;
const MAX_CORS_ORIGINS = 32;
const MAX_CSP_LENGTH = 2048;

export interface SitePolicy {
  spaFallback?: boolean | string;
  corsOrigins?: string[];
  contentSecurityPolicy?: string;
  maxAgeSecs?: number;
}

const CONTROL_CHAR_RE = /[\x00-\x1f\x7f]/;
const NON_PRINTABLE_ASCII_RE = /[^\x20-\x7e]/;
const CSP_DIRECTIVE_NAME_RE = /^[a-z][a-z0-9-]*$/;
const DOTTED_HOST_PORT_RE = /^(?:\*\.)?[a-z0-9-]+(?:\.[a-z0-9-]+)+:(?:\d+|\*)(?:\/[^\s;,]*)?$/i;
const ALLOWED_CSP_SCHEMES = new Set(["https", "wss", "data", "blob", "mediastream"]);
const NO_DATA_URI_DIRECTIVES = new Set([
  "script-src",
  "script-src-elem",
  "script-src-attr",
  "object-src",
  "base-uri",
]);

function sanitizeSpaFallback(raw: unknown): boolean | string | undefined {
  if (typeof raw === "boolean") return raw;
  if (typeof raw !== "string") return undefined;
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > 256) return undefined;
  if (CONTROL_CHAR_RE.test(trimmed) || trimmed.includes("?") || trimmed.includes("#")) return undefined;
  if (!isSafePath(trimmed)) return undefined;
  const normalized = trimmed.replace(/^\/+/, "");
  const lower = normalized.replace(/\\/g, "/").toLowerCase();
  if (!normalized || lower === ".well-known" || lower.startsWith(".well-known/")) return undefined;
  if (normalized.split("/").some((seg) => !seg || seg === "." || seg === "..")) return undefined;
  return normalized;
}

function normalizeHttpsOrigin(raw: string): string | null {
  if (!raw || CONTROL_CHAR_RE.test(raw) || /\s/.test(raw)) return null;
  if (raw === "*" || raw.toLowerCase() === "null") return null;
  if (!raw.toLowerCase().startsWith("https://")) return null;
  try {
    const parsed = new URL(raw);
    if (parsed.protocol !== "https:" || parsed.username || parsed.password) return null;
    if (parsed.pathname !== "/" || parsed.search || parsed.hash || !parsed.hostname) return null;
    return parsed.origin;
  } catch {
    return null;
  }
}

function sanitizeCsp(raw: unknown): string | undefined {
  if (typeof raw !== "string") return undefined;
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > MAX_CSP_LENGTH) return undefined;
  if (CONTROL_CHAR_RE.test(trimmed) || NON_PRINTABLE_ASCII_RE.test(trimmed)) return undefined;

  const cleanDirectives: string[] = [];
  for (const part of trimmed.split(";")) {
    const directive = part.trim();
    if (!directive) continue;
    const tokens = directive.split(/\s+/);
    const name = tokens[0].toLowerCase();
    if (!CSP_DIRECTIVE_NAME_RE.test(name)) return undefined;
    for (let i = 1; i < tokens.length; i++) {
      const tok = tokens[i];
      if (tok.startsWith("'") && tok.endsWith("'") && tok.length >= 2) {
        if (tok.slice(1, -1).includes("'")) return undefined;
        continue;
      }
      if (tok.includes(":")) {
        if (DOTTED_HOST_PORT_RE.test(tok)) continue;
        const m = /^([a-z][a-z0-9+.-]*):/i.exec(tok);
        if (!m) return undefined;
        const scheme = m[1].toLowerCase();
        if (!ALLOWED_CSP_SCHEMES.has(scheme)) return undefined;
        if (scheme === "data" && NO_DATA_URI_DIRECTIVES.has(name)) return undefined;
      }
    }
    cleanDirectives.push(directive);
  }
  return cleanDirectives.length > 0 ? cleanDirectives.join("; ") : undefined;
}

export function parseSitePolicy(rawBytes: Uint8Array | string): SitePolicy | null {
  const bytes = typeof rawBytes === "string" ? Buffer.from(rawBytes, "utf8") : rawBytes;
  if (bytes.length === 0 || bytes.length > MAX_SITE_POLICY_BYTES) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(Buffer.from(bytes).toString("utf8"));
  } catch {
    return null;
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null;
  const obj = parsed as Record<string, unknown>;
  const policy: SitePolicy = {};

  const spa = sanitizeSpaFallback(obj.spaFallback);
  if (spa !== undefined) policy.spaFallback = spa;

  if (Array.isArray(obj.corsOrigins)) {
    const origins: string[] = [];
    const seen = new Set<string>();
    for (const item of obj.corsOrigins) {
      if (typeof item !== "string") continue;
      const origin = normalizeHttpsOrigin(item);
      if (!origin || seen.has(origin)) continue;
      seen.add(origin);
      origins.push(origin);
      if (origins.length >= MAX_CORS_ORIGINS) break;
    }
    if (origins.length > 0) policy.corsOrigins = origins;
  }

  const csp = sanitizeCsp(obj.contentSecurityPolicy);
  if (csp) policy.contentSecurityPolicy = csp;

  if (typeof obj.maxAgeSecs === "number" && Number.isFinite(obj.maxAgeSecs) && obj.maxAgeSecs >= 0) {
    policy.maxAgeSecs = Math.min(Math.floor(obj.maxAgeSecs), MAX_SITE_POLICY_MAX_AGE_SECS);
  }
  return policy;
}

export function applySitePolicyHeaders(
  headers: Headers,
  policy: SitePolicy,
  requestOrigin: string | null | undefined,
  isSvg: boolean,
): void {
  if (policy.corsOrigins && policy.corsOrigins.length > 0) {
    headers.set("Vary", "Origin");
    const norm = requestOrigin ? normalizeHttpsOrigin(requestOrigin) : null;
    if (norm && policy.corsOrigins.includes(norm)) {
      headers.set("Access-Control-Allow-Origin", norm);
    } else {
      headers.delete("Access-Control-Allow-Origin");
    }
  }
  if (!isSvg && policy.contentSecurityPolicy) {
    headers.set("Content-Security-Policy", policy.contentSecurityPolicy);
  }
  if (policy.maxAgeSecs !== undefined) {
    headers.set("Cache-Control", `public, max-age=${policy.maxAgeSecs}`);
  }
  headers.set("X-Content-Type-Options", "nosniff");
}
