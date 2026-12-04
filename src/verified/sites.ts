// Runtime adapter over the Dafny-proved sites/siteRouting state machine.
// Enforces /.well-known reservation, traversal 400 blocking, X-Forwarded-Proto
// allowlisting, SVG sandbox CSP, and Range 206/416 response semantics.

import * as siteSpec from "../../gen/sites__siteRouting";

export const SVG_SANDBOX_CSP = "default-src 'none'; sandbox";
export const VIEW_STRICT_CSP =
  "default-src 'self'; img-src 'self' data: https: http:; media-src 'self' data:; style-src 'unsafe-inline' 'self'; font-src 'self' https://cdn.jsdelivr.net; script-src 'unsafe-inline'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";

export function evaluateViewProto(rawProto: string | undefined | null): "http" | "https" {
  const first = (rawProto ?? "").split(",")[0]?.trim().toLowerCase();
  const protoEnum: siteSpec.ProtoHeader =
    first === "http" ? "ProtoHttp" : first === "https" || !first ? "ProtoHttps" : "ProtoInjectedPayload";

  let s = siteSpec.step(siteSpec.initial, {
    type: "routeRequest",
    host: "HostGatewayApex",
    path: "PathReservedApi",
  });
  s = siteSpec.step(s, { type: "serveViewConsole", rawProto: protoEnum });
  return s.effectiveProto === "ProtoHttp" ? "http" : "https";
}

export function sanitizeHostHeader(rawHost: string | undefined | null, fallback = "gateway.iqlabs.dev"): string {
  if (!rawHost) return fallback;
  const first = rawHost.split(",")[0]?.trim() ?? "";
  if (!first || first.length > 255) return fallback;
  // Strictly allow RFC hostname[:port] or IPv6 literal [::1]:port with zero HTML/URL injection chars.
  if (/^[a-zA-Z0-9.-]+(?::\d{1,5})?$/.test(first)) return first;
  if (/^\[[0-9a-fA-F:]+\](?::\d{1,5})?$/.test(first)) return first;
  return fallback;
}

export function evaluateGatewayImageSecurity(contentType: string): {
  headers: Record<string, string>;
  state: siteSpec.SiteRoutingState;
} {
  const isSvg = contentType.toLowerCase().includes("svg");
  let s = siteSpec.step(siteSpec.initial, {
    type: "routeRequest",
    host: "HostGatewayApex",
    path: "PathReservedApi",
  });
  s = siteSpec.step(s, {
    type: "serveGatewayImage",
    kind: isSvg ? "ContentSvg" : "ContentRasterImage",
  });
  const headers: Record<string, string> = {
    "X-Content-Type-Options": "nosniff",
    "Content-Security-Policy": SVG_SANDBOX_CSP,
  };
  return { headers, state: s };
}

export function evaluateHostRoute(opts: {
  hostKind: "apex" | "sol-site" | "sandbox" | "unknown";
  pathKind: "well-known" | "reserved-api" | "site-root" | "site-asset" | "unsafe-traversal";
}): {
  target: siteSpec.RouteTarget;
  httpStatus: number;
  originSandboxed: boolean;
  state: siteSpec.SiteRoutingState;
} {
  const host: siteSpec.HostClass =
    opts.hostKind === "sol-site"
      ? "HostSolSiteTenant"
      : opts.hostKind === "sandbox"
        ? "HostSandboxSubdomain"
        : opts.hostKind === "apex"
          ? "HostGatewayApex"
          : "HostUnknown";
  const path: siteSpec.PathClass =
    opts.pathKind === "well-known"
      ? "PathWellKnown"
      : opts.pathKind === "reserved-api"
        ? "PathReservedApi"
        : opts.pathKind === "site-root"
          ? "PathSiteRoot"
          : opts.pathKind === "site-asset"
            ? "PathSiteAsset"
            : "PathUnsafeTraversal";

  const s = siteSpec.step(siteSpec.initial, {
    type: "routeRequest",
    host,
    path,
  });
  return {
    target: s.routeTarget,
    httpStatus: s.httpStatus,
    originSandboxed: s.originSandboxed,
    state: s,
  };
}

export function evaluateSiteFileResponse(opts: {
  mime: string;
  wantRange: boolean;
  rangeStart: number;
  rangeEnd: number;
  assetSize: number;
  manifestVersion?: 1 | 2;
  hasVersionQuery?: boolean;
}): {
  status: 200 | 206 | 416;
  cspHeader: string | null;
  cacheControl: string;
  state: siteSpec.SiteRoutingState;
} {
  let s = siteSpec.step(siteSpec.initial, {
    type: "routeRequest",
    host: "HostSolSiteTenant",
    path: "PathSiteAsset",
  });
  s = siteSpec.step(s, {
    type: "resolveManifest",
    manifestVer: opts.manifestVersion ?? 1,
    directFound: true,
    spaFallback: false,
    versionQuery: opts.hasVersionQuery ?? false,
  });
  const lower = opts.mime.toLowerCase();
  const kind: siteSpec.ContentKind = lower.includes("svg")
    ? "ContentSvg"
    : lower.startsWith("text/html")
      ? "ContentHtml"
      : lower.startsWith("image/")
        ? "ContentRasterImage"
        : "ContentStaticAsset";

  s = siteSpec.step(s, {
    type: "serveSiteFile",
    kind,
    wantRange: opts.wantRange,
    rangeStart: opts.rangeStart,
    rangeEnd: opts.rangeEnd,
    assetSize: opts.assetSize,
  });

  const status = (s.httpStatus === 416 ? 416 : s.httpStatus === 206 ? 206 : 200) as 200 | 206 | 416;
  const cspHeader = s.cspHeader === "CspSvgSandbox" ? SVG_SANDBOX_CSP : null;
  const cacheControl =
    s.cachePolicy === "CacheNoStore"
      ? "no-store"
      : s.cachePolicy === "CacheMutableShort"
        ? "public, max-age=300"
        : "public, max-age=31536000, immutable";
  return { status, cspHeader, cacheControl, state: s };
}
