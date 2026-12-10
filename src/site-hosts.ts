// Helpers for host-routed manifest middleware: path safety, host normalization,
// and unconditional /.well-known reservation (wired to Dafny-proved siteRouting).

import { evaluateHostRoute } from "./verified/sites";

export const RESERVED_GATEWAY_PATHS = [
  "/.well-known",
  "/site",
  "/data",
  "/media",
  "/img",
  "/meta",
  "/token-meta",
  "/render",
  "/view",
  "/table",
  "/user",
  "/gate",
  "/skill",
  "/collection",
  "/dbroots",
  "/search",
  "/admin",
  "/openapi.json",
  "/docs",
  "/setup",
  "/health",
  "/version",
  "/metrics",
  "/sns",
  "/ens",
  "/cache",
  "/tpu",
  "/dedup",
  "/v1",
] as const;

/** Normalize a request path (percent-decode safely, fold backslashes and
 *  repeated slashes, lowercase) to detect /.well-known regardless of encoding
 *  or casing tricks (e.g. /.WELL-KNOWN/, /%2ewell-known/, //.%77ell-known/). */
export function isWellKnownPath(rawPath: string): boolean {
  if (!rawPath) return false;
  let decoded = rawPath;
  for (let i = 0; i < 2; i++) {
    try {
      const next = decodeURIComponent(decoded);
      if (next === decoded) break;
      decoded = next;
    } catch {
      break;
    }
  }
  const normalized = decoded.replaceAll("\\", "/").replace(/\/+/g, "/").toLowerCase();
  return normalized === "/.well-known" || normalized.startsWith("/.well-known/");
}

export function isReservedGatewayPath(path: string): boolean {
  if (isWellKnownPath(path)) return true;
  for (const r of RESERVED_GATEWAY_PATHS) {
    if (path === r || path.startsWith(r + "/")) return true;
  }
  return false;
}

export function normalizeHost(raw: string | undefined | null): string | null {
  if (!raw) return null;
  const trimmed = raw.trim().toLowerCase();
  if (!trimmed) return null;
  const colon = trimmed.indexOf(":");
  return colon === -1 ? trimmed : trimmed.slice(0, colon);
}

export function isSafePath(path: string): boolean {
  if (path === "" || path === "/") return true;
  let decoded = path;
  try {
    decoded = decodeURIComponent(path);
  } catch {
    return false;
  }
  for (const candidate of [path, decoded]) {
    if (candidate.includes("\0")) return false;
    if (candidate.includes("..")) return false;
    if (candidate.includes("\\")) return false;
    if (candidate.startsWith("//")) return false;
    if (/^[a-z][a-z0-9+\-.]*:/i.test(candidate)) return false;
  }
  return true;
}

/** Drive the Dafny-proved host-routing classifier for tenant host middleware. */
export function shouldBypassTenantHost(rawPath: string): boolean {
  const pathKind = isWellKnownPath(rawPath)
    ? "well-known"
    : isReservedGatewayPath(rawPath)
      ? "reserved-api"
      : !isSafePath(rawPath)
        ? "unsafe-traversal"
        : rawPath === "" || rawPath === "/"
          ? "site-root"
          : "site-asset";

  const decision = evaluateHostRoute({
    hostKind: "sol-site",
    pathKind,
  });
  return decision.target === "TargetWellKnownHandler" || decision.target === "TargetGatewayApi";
}
