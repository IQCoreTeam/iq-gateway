# SNS .sol.site Routing, Origin Sandboxing, Manifest v2, and Content Security

Formally verified state machine for decentralized website hosting, SNS host routing, Manifest v2 resolution, byte-range streaming, and gateway-origin XSS defenses (`src/server.ts`, `src/site-hosts.ts`, `src/routes/site.ts`, `src/routes/img.ts`, and `src/routes/view.ts`).

IQ Gateway turns a Solana Name Service `.sol` URL record into three browser surfaces (`<name>.sol`, `<name>.sol.site`, and `/site/<sig>/*`). Because untrusted users publish arbitrary HTML, JS, and SVG payloads on chain, this specification enforces five security and correctness guarantees: `/.well-known` and reserved gateway API prefixes are never hijacked by tenant host routing, tenant websites always execute on sandboxed origins, byte-range streaming returns exact `206` or `416` responses, every `image/svg+xml` response carries `Content-Security-Policy: default-src 'none'; sandbox`, and `/view/:sig` strictly allowlists `X-Forwarded-Proto` (`http` or `https`) so reflected header injection XSS is impossible.

## Story: Routing domains, proto allowlist, and byte-range bounds

> As a security engineer, I want explicit host/path classifications, a checked `X-Forwarded-Proto` normalizer, and checked HTTP byte-range bounds so XSS injection, path traversal, and invalid range slices are rejected at the boundary.

### Host, path, route target, content, CSP, range, and cache domains

Every HTTP request classifies its host, path prefix, resolved route target, served content kind, Content-Security-Policy header, normalized protocol, byte-range status, and caching policy.

```quint
type HostClass =
  | HostGatewayApex
  | HostSolSiteTenant
  | HostSandboxSubdomain
  | HostUnknown

type PathClass =
  | PathWellKnown
  | PathReservedApi
  | PathSiteRoot
  | PathSiteAsset
  | PathUnsafeTraversal

type RouteTarget =
  | TargetNone
  | TargetWellKnownHandler
  | TargetGatewayApi
  | TargetTenantSite
  | TargetBlocked400
  | TargetNotFound404

type ContentKind =
  | ContentNone
  | ContentHtml
  | ContentSvg
  | ContentRasterImage
  | ContentStaticAsset
  | ContentViewConsole

type CspPolicy =
  | CspNone
  | CspSvgSandbox
  | CspViewStrict

type ProtoHeader =
  | ProtoHttps
  | ProtoHttp
  | ProtoInjectedPayload

type RangeOutcome =
  | RangeNotRequested
  | RangeSatisfiable206
  | RangeUnsatisfiable416

type CachePolicy =
  | CacheNoStore
  | CacheMutableShort
  | CacheImmutableYear
```

### X-Forwarded-Proto is strictly allowlisted to http or https

Mirroring the fix for reflected `/view/:sig` XSS (`src/routes/view.ts`), `normalizeForwardedProto` maps any value other than literal `ProtoHttp` to `ProtoHttps`. `validSafeProto` proves no injected header string can ever enter rendered HTML attributes.

```quint
pure def normalizeForwardedProto(rawProto: ProtoHeader): ProtoHeader =
  if (rawProto == ProtoHttp) ProtoHttp else ProtoHttps

pure def validSafeProto(p: ProtoHeader): bool =
  p == ProtoHttps or p == ProtoHttp

pure def lawProtoNormalizationAlwaysSafe(rawProto: ProtoHeader): bool =
  validSafeProto(normalizeForwardedProto(rawProto))
```

### Byte ranges are checked against the known asset size before slicing

`validByteRange` defines the checked subset `ValidByteRange` used for chunked `/site` streaming (`206 Partial Content` vs `416 Range Not Satisfiable`).

```quint
type ByteRangeSpec = {
  rangeStart: int,
  rangeEnd: int,
  assetSize: int,
}

pure def validByteRange(b: ByteRangeSpec): bool =
  b.assetSize > 0 and
  0 <= b.rangeStart and
  b.rangeStart <= b.rangeEnd and
  b.rangeEnd < b.assetSize

pure val bValues: Set[ByteRangeSpec] = Set(
  { rangeStart: 0, rangeEnd: 0, assetSize: 10 },
  { rangeStart: 0, rangeEnd: 9, assetSize: 10 },
  { rangeStart: 5, rangeEnd: 2, assetSize: 10 },
  { rangeStart: 10, rangeEnd: 12, assetSize: 10 },
  { rangeStart: 0, rangeEnd: 0, assetSize: 0 }
)

pure def lawValidByteRangeHasPositiveSpan(b: ByteRangeSpec): bool =
  validByteRange(b) implies
    (b.rangeEnd - b.rangeStart + 1 > 0 and b.rangeEnd - b.rangeStart + 1 <= b.assetSize)
```

### A new request pipeline starts clean on HTTPS with no target or headers emitted

Initial state holds `TargetNone`, `ProtoHttps`, `CspNone`, `CacheNoStore`, and `httpStatus == 0`.

```quint
type SiteRoutingState = {
  hostClass: HostClass,
  pathClass: PathClass,
  routeTarget: RouteTarget,
  manifestVersion: int,
  manifestResolved: bool,
  usedSpaFallback: bool,
  originSandboxed: bool,
  contentKind: ContentKind,
  cspHeader: CspPolicy,
  effectiveProto: ProtoHeader,
  rangeOutcome: RangeOutcome,
  hasVersionQuery: bool,
  cachePolicy: CachePolicy,
  httpStatus: int,
}

pure val initial: SiteRoutingState = {
  hostClass: HostGatewayApex,
  pathClass: PathReservedApi,
  routeTarget: TargetNone,
  manifestVersion: 0,
  manifestResolved: false,
  usedSpaFallback: false,
  originSandboxed: false,
  contentKind: ContentNone,
  cspHeader: CspNone,
  effectiveProto: ProtoHttps,
  rangeOutcome: RangeNotRequested,
  hasVersionQuery: false,
  cachePolicy: CacheNoStore,
  httpStatus: 0,
}
```

## Story: Host routing, /.well-known reservation, and origin sandboxing

> As a gateway operator hosting `.sol.site` domains, I want `/.well-known` and reserved gateway API paths never to be captured by tenant sites, unsafe traversal paths blocked with `400`, and every tenant site isolated onto a sandboxed origin.

### Incoming host and path routing reserves /.well-known and blocks traversal

From `TargetNone`, routing checks path safety first (`PathUnsafeTraversal -> 400`), then `/.well-known` reservation (`TargetWellKnownHandler`), then reserved API prefixes (`/table`, `/cache`, `/img`, `/view`, `/admin`, `/sns`, etc. -> `TargetGatewayApi`). Only safe non-reserved paths on `HostSolSiteTenant` or `HostSandboxSubdomain` enter `TargetTenantSite`, always with `originSandboxed = true`.

```quint
pure def canRouteRequest(s: SiteRoutingState, host: HostClass, path: PathClass): bool =
  s.routeTarget == TargetNone

pure def routeRequest(s: SiteRoutingState, host: HostClass, path: PathClass): SiteRoutingState =
  if (path == PathUnsafeTraversal) {
    ...s,
    hostClass: host,
    pathClass: path,
    routeTarget: TargetBlocked400,
    originSandboxed: false,
    manifestResolved: false,
    httpStatus: 400,
    cachePolicy: CacheNoStore,
  } else if (path == PathWellKnown) {
    ...s,
    hostClass: host,
    pathClass: path,
    routeTarget: TargetWellKnownHandler,
    originSandboxed: false,
    manifestResolved: false,
    httpStatus: 200,
    cachePolicy: CacheMutableShort,
  } else if (path == PathReservedApi) {
    ...s,
    hostClass: host,
    pathClass: path,
    routeTarget: TargetGatewayApi,
    originSandboxed: false,
    manifestResolved: false,
    httpStatus: 0,
    cachePolicy: CacheNoStore,
  } else if (host == HostSolSiteTenant or host == HostSandboxSubdomain) {
    ...s,
    hostClass: host,
    pathClass: path,
    routeTarget: TargetTenantSite,
    originSandboxed: true,
    manifestResolved: false,
    httpStatus: 0,
    cachePolicy: CacheNoStore,
  } else {
    ...s,
    hostClass: host,
    pathClass: path,
    routeTarget: TargetNotFound404,
    originSandboxed: false,
    manifestResolved: false,
    httpStatus: 404,
    cachePolicy: CacheNoStore,
  }
```

## Story: Manifest v2 resolution, Range/416 streaming, and XSS/SVG defenses

> As a user browsing on-chain sites, images, or the `/view` console, I want Manifest v2 fallback resolution, exact `206`/`416` byte-range streaming, immutable `?v=` caching vs mutable manifest TTLs, sandboxed CSP on SVGs, and strict protocol sanitization on `/view`.

### Resolving a Manifest v1 or v2 path handles direct hits and SPA index fallback

On a sandboxed `TargetTenantSite`, Manifest v1 or v2 resolves either a direct path match or, when `spaFallbackEnabled` is true, the manifest's `indexPath`. Unmatched paths without fallback return `404` with `CacheNoStore`.

```quint
pure val manifestVerValues: Set[int] = Set(0, 1, 2, 3)

pure def canResolveManifest(
  s: SiteRoutingState,
  manifestVer: int,
  directFound: bool,
  spaFallback: bool,
  versionQuery: bool
): bool =
  s.routeTarget == TargetTenantSite and
  not(s.manifestResolved) and
  s.httpStatus == 0 and
  (manifestVer == 1 or manifestVer == 2)

pure def resolveManifest(
  s: SiteRoutingState,
  manifestVer: int,
  directFound: bool,
  spaFallback: bool,
  versionQuery: bool
): SiteRoutingState =
  if (directFound or spaFallback) {
    ...s,
    manifestVersion: manifestVer,
    manifestResolved: true,
    usedSpaFallback: not(directFound),
    hasVersionQuery: versionQuery,
  } else {
    ...s,
    manifestVersion: manifestVer,
    manifestResolved: false,
    usedSpaFallback: false,
    hasVersionQuery: versionQuery,
    httpStatus: 404,
    cachePolicy: CacheNoStore,
  }
```

### Serving resolved site files enforces Range/416, SVG CSP sandboxing, and immutable vs mutable caching

Once a manifest entry is resolved on `TargetTenantSite`, serving the file checks any requested byte range (`206` if valid, `416` with `CacheNoStore` if unsatisfiable). Any served `ContentSvg` receives `CspSvgSandbox`. Mutable HTML without `?v=` uses `CacheMutableShort`; version-pinned `?v=` assets and content-addressed static assets use `CacheImmutableYear`.

```quint
pure val rangeStartValues: Set[int] = Set(0, 5, 12)
pure val rangeEndValues: Set[int] = Set(0, 4, 9, 15)
pure val assetSizeValues: Set[int] = Set(0, 10)

pure def canServeSiteFile(
  s: SiteRoutingState,
  kind: ContentKind,
  wantRange: bool,
  rangeStart: int,
  rangeEnd: int,
  assetSize: int
): bool =
  s.routeTarget == TargetTenantSite and
  s.manifestResolved and
  s.httpStatus == 0 and
  (kind == ContentHtml or kind == ContentSvg or kind == ContentRasterImage or kind == ContentStaticAsset)

pure def serveSiteFile(
  s: SiteRoutingState,
  kind: ContentKind,
  wantRange: bool,
  rangeStart: int,
  rangeEnd: int,
  assetSize: int
): SiteRoutingState = {
  val rangeOk = validByteRange({ rangeStart: rangeStart, rangeEnd: rangeEnd, assetSize: assetSize })
  val nextRange =
    if (not(wantRange)) RangeNotRequested
    else if (rangeOk) RangeSatisfiable206
    else RangeUnsatisfiable416
  val status =
    if (nextRange == RangeUnsatisfiable416) 416
    else if (nextRange == RangeSatisfiable206) 206
    else 200
  val csp =
    if (status != 416 and kind == ContentSvg) CspSvgSandbox
    else CspNone
  val cache =
    if (status == 416) CacheNoStore
    else if (kind == ContentHtml and not(s.hasVersionQuery)) CacheMutableShort
    else CacheImmutableYear
  {
    ...s,
    contentKind: kind,
    rangeOutcome: nextRange,
    httpStatus: status,
    cspHeader: csp,
    cachePolicy: cache,
  }
}
```

### Serving /img/:sig always attaches sandboxed CSP to SVG payloads

On `TargetGatewayApi`, `/img/:sig` serves content-addressed images with `CacheImmutableYear`. Whenever sniffed content is `ContentSvg`, the gateway attaches `CspSvgSandbox` (`default-src 'none'; sandbox`) so inline `<script>` inside an on-chain SVG can never execute on the gateway origin.

```quint
pure def canServeGatewayImage(s: SiteRoutingState, kind: ContentKind): bool =
  s.routeTarget == TargetGatewayApi and
  s.httpStatus == 0 and
  (kind == ContentSvg or kind == ContentRasterImage)

pure def serveGatewayImage(s: SiteRoutingState, kind: ContentKind): SiteRoutingState = {
  ...s,
  contentKind: kind,
  cspHeader: if (kind == ContentSvg) CspSvgSandbox else CspNone,
  cachePolicy: CacheImmutableYear,
  httpStatus: 200,
}
```

### Serving /view/:sig strictly allowlists X-Forwarded-Proto and sets strict view CSP

On `TargetGatewayApi`, `/view/:sig` normalizes `X-Forwarded-Proto` via `normalizeForwardedProto` before interpolating `baseUrl` into HTML `<meta>` and `<img src>` tags, neutralizing reflected XSS payloads such as `https"><script>alert(1)</script>`.

```quint
pure def canServeViewConsole(s: SiteRoutingState, rawProto: ProtoHeader): bool =
  s.routeTarget == TargetGatewayApi and s.httpStatus == 0

pure def serveViewConsole(s: SiteRoutingState, rawProto: ProtoHeader): SiteRoutingState = {
  ...s,
  contentKind: ContentViewConsole,
  effectiveProto: normalizeForwardedProto(rawProto),
  cspHeader: CspViewStrict,
  cachePolicy: CacheMutableShort,
  httpStatus: 200,
}
```

### Completed requests reset cleanly for the next HTTP cycle

Once a terminal HTTP status has been produced, the pipeline resets to `initial`.

```quint
pure def canResetRequest(s: SiteRoutingState): bool =
  s.httpStatus != 0

pure def resetRequest(s: SiteRoutingState): SiteRoutingState = initial
```

## Story: Site routing and content security invariants

> As a platform security reviewer, I want Dafny proofs covering `/.well-known` reservation, traversal blocking, origin sandboxing, SVG CSP enforcement, protocol allowlisting, Range 416 handling, and mutable HTML caching.

### /.well-known and reserved gateway APIs are never routed to a tenant site

In every reachable state, `PathWellKnown` and `PathReservedApi` never resolve to `TargetTenantSite`. Discovered by the proof: before routing runs (`TargetNone`), `contentKind`, `rangeOutcome`, `httpStatus`, and `cspHeader` remain clean, ensuring `routeRequest` cannot inherit stale SVG or 416 range state.

```quint
pure def alwaysReservedPathsProtected(s: SiteRoutingState): bool =
  (s.pathClass == PathWellKnown implies s.routeTarget != TargetTenantSite) and
  (s.pathClass == PathReservedApi implies s.routeTarget != TargetTenantSite) and
  (s.routeTarget == TargetNone implies
    (s.contentKind == ContentNone and
     s.rangeOutcome == RangeNotRequested and
     s.httpStatus == 0 and
     s.cspHeader == CspNone))
```

### Path traversal attempts are always blocked with HTTP 400 and never resolve a manifest

In every reachable state, `PathUnsafeTraversal` always lands on `TargetBlocked400` with status `400` and `manifestResolved == false`.

```quint
pure def alwaysTraversalBlocked400(s: SiteRoutingState): bool =
  s.pathClass == PathUnsafeTraversal implies
    (s.routeTarget == TargetBlocked400 and s.httpStatus == 400 and not(s.manifestResolved))
```

### Tenant sites always execute on a sandboxed origin

In every reachable state, `TargetTenantSite` implies `originSandboxed == true`.

```quint
pure def alwaysTenantOriginSandboxed(s: SiteRoutingState): bool =
  s.routeTarget == TargetTenantSite implies s.originSandboxed
```

### Every served SVG carries sandboxed CSP and effectiveProto is always allowlisted

In every reachable state, any `200` or `206` response with `ContentSvg` carries `CspSvgSandbox`, and `effectiveProto` always satisfies `validSafeProto` (`ProtoHttps` or `ProtoHttp`).

```quint
pure def alwaysSvgSandboxAndSafeProto(s: SiteRoutingState): bool =
  ((s.contentKind == ContentSvg and (s.httpStatus == 200 or s.httpStatus == 206)) implies s.cspHeader == CspSvgSandbox) and
  validSafeProto(s.effectiveProto)
```

### Range 416 responses are never cached and unversioned HTML is never cached as immutable

Unsatisfiable ranges always return `416` with `CacheNoStore`, and mutable HTML without `?v=` never receives `CacheImmutableYear`.

```quint
pure def alwaysRangeAndCacheSemanticsHold(s: SiteRoutingState): bool =
  (s.rangeOutcome == RangeUnsatisfiable416 implies (s.httpStatus == 416 and s.cachePolicy == CacheNoStore)) and
  ((s.contentKind == ContentHtml and not(s.hasVersionQuery) and (s.httpStatus == 200 or s.httpStatus == 206)) implies s.cachePolicy != CacheImmutableYear)
```

### Manifest resolution only runs on a sandboxed tenant target

Transitioning `manifestResolved` from `false` to `true` requires `before.routeTarget == TargetTenantSite` and `before.originSandboxed`.

```quint
pure def stepManifestResolutionRequiresSandboxedTenant(before: SiteRoutingState, after: SiteRoutingState): bool =
  (after.manifestResolved and not(before.manifestResolved)) implies
    (before.routeTarget == TargetTenantSite and before.originSandboxed)
```

### Serving a partial 206 range requires a previously resolved manifest

Transitioning into HTTP `206` requires `before.manifestResolved` and `after.rangeOutcome == RangeSatisfiable206`.

```quint
pure def stepRange206RequiresResolvedManifest(before: SiteRoutingState, after: SiteRoutingState): bool =
  (after.httpStatus == 206 and before.httpStatus != 206) implies
    (before.manifestResolved and after.rangeOutcome == RangeSatisfiable206)
```

### Every routing, streaming, and XSS defense milestone is reachable

`/.well-known` preservation on a tenant host, Manifest v2 `206` streaming, `416` rejection, sandboxed SVG serving on `/img`, injected proto sanitization on `/view`, and version-pinned immutable HTML caching are all reachable.

```quint
pure def sometimesWellKnownReservedOnSolSite(s: SiteRoutingState): bool =
  s.hostClass == HostSolSiteTenant and
  s.pathClass == PathWellKnown and
  s.routeTarget == TargetWellKnownHandler

pure def sometimesManifestV2Range206(s: SiteRoutingState): bool =
  s.manifestVersion == 2 and
  s.originSandboxed and
  s.rangeOutcome == RangeSatisfiable206 and
  s.httpStatus == 206

pure def sometimesRange416Rejected(s: SiteRoutingState): bool =
  s.rangeOutcome == RangeUnsatisfiable416 and
  s.httpStatus == 416 and
  s.cachePolicy == CacheNoStore

pure def sometimesGatewaySvgSandboxed(s: SiteRoutingState): bool =
  s.routeTarget == TargetGatewayApi and
  s.contentKind == ContentSvg and
  s.cspHeader == CspSvgSandbox and
  s.httpStatus == 200

pure def sometimesViewSanitizesProto(s: SiteRoutingState): bool =
  s.contentKind == ContentViewConsole and
  s.effectiveProto == ProtoHttps and
  s.cspHeader == CspViewStrict and
  s.httpStatus == 200

pure def sometimesVersionedHtmlImmutable(s: SiteRoutingState): bool =
  s.contentKind == ContentHtml and
  s.hasVersionQuery and
  s.cachePolicy == CacheImmutableYear and
  s.httpStatus == 200

pure val eval_witness_sometimesWellKnownReservedOnSolSite =
  ("routeRequest", HostSolSiteTenant, PathWellKnown)

pure val eval_witness_sometimesManifestV2Range206 = (
  ("routeRequest", HostSolSiteTenant, PathSiteAsset),
  ("resolveManifest", 2, true, false, true),
  ("serveSiteFile", ContentStaticAsset, true, 0, 4, 10)
)

pure val eval_witness_sometimesRange416Rejected = (
  ("routeRequest", HostSolSiteTenant, PathSiteAsset),
  ("resolveManifest", 2, true, false, false),
  ("serveSiteFile", ContentStaticAsset, true, 12, 15, 10)
)

pure val eval_witness_sometimesGatewaySvgSandboxed = (
  ("routeRequest", HostGatewayApex, PathReservedApi),
  ("serveGatewayImage", ContentSvg)
)

pure val eval_witness_sometimesViewSanitizesProto = (
  ("routeRequest", HostGatewayApex, PathReservedApi),
  ("serveViewConsole", ProtoInjectedPayload)
)

pure val eval_witness_sometimesVersionedHtmlImmutable = (
  ("routeRequest", HostSandboxSubdomain, PathSiteRoot),
  ("resolveManifest", 2, false, true, true),
  ("serveSiteFile", ContentHtml, false, 0, 0, 10)
)
```
