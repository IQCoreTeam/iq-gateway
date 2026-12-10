export type GatewayTier = "primary" | "akash" | "community" | "local";

export interface GatewayDescriptor {
  url: string;
  name?: string;
  operator?: string;
  region?: string;
  tier?: GatewayTier;
  capabilitiesMask?: number;
  tpuIdentity?: string;
  active?: boolean;
}

export type GatewayInput = string | GatewayDescriptor;

export interface GatewayHealth {
  url: string;
  name: string;
  operator?: string;
  region: string;
  tier: GatewayTier;
  capabilitiesMask: number;
  tpuIdentity?: string;
  healthy: boolean;
  quarantined: boolean;
  healthScore: number;
  ewmaLatencyMs: number | null;
  consecutiveFailures: number;
  censorship451Count: number;
  tamperCount: number;
  penaltyUntilMs: number;
  totalRequests: number;
  totalSuccesses: number;
  totalFailures: number;
  lastError?: string;
  lastCheckedAt?: number;
}

export type VerificationErrorCode =
  | "digest_mismatch"
  | "missing_digest"
  | "malformed_digest"
  | "expected_hash_mismatch"
  | "range_violation"
  | "http_error"
  | "http_403_rejected"
  | "network_error"
  | "timeout"
  | "blocked_451"
  | "size_exceeded"
  | "no_capable_gateway";

export interface GatewayAttempt {
  gateway: string;
  url: string;
  ok: boolean;
  status?: number;
  durationMs: number;
  errorCode?: VerificationErrorCode;
  errorMessage?: string;
  computedSha256?: string;
  headerDigest?: string;
  resolvedId?: string;
  slot?: number;
}

export interface TamperEvent {
  gateway: string;
  url: string;
  code: VerificationErrorCode;
  message: string;
  expectedSha256?: string;
  headerDigest?: string;
  computedSha256?: string;
  timestampMs: number;
}

export interface RouteContext {
  path: string;
  nowMs: number;
  fetchImpl: typeof fetch;
  requiredCapabilities?: number;
  signal?: AbortSignal;
}

export interface RoutingStrategy {
  readonly name: string;
  orderGateways(
    gateways: readonly GatewayHealth[],
    context: RouteContext,
  ): Promise<GatewayHealth[]> | GatewayHealth[];
}

export interface DiscoveryProvider {
  readonly name: string;
  discover(options?: {
    fetchImpl?: typeof fetch;
    signal?: AbortSignal;
  }): Promise<GatewayDescriptor[]>;
}

export interface ChunkManifestRef {
  id: string;
  sha256: string;
  slot?: number;
}

export interface SiteManifest {
  indexPath: string;
  files: Record<string, { id: string; sha256?: string }>;
}

export type DigestHeaderSource = "content-digest" | "repr-digest" | "x-iq-digest" | "both";

export interface WayfinderFetchOptions {
  /** Expected lowercase 64-char hex SHA-256 of the verified payload (or slice on HTTP 206). */
  expectedSha256?: string;
  /** Expected lowercase 64-char hex SHA-256 of the full representation verified against RFC 9530 Repr-Digest. */
  expectedReprSha256?: string;
  /** Require Repr-Digest, Content-Digest, or X-IQ-Digest header when no expected digest is supplied. */
  requireDigest?: boolean;
  /** Optional custom payload extractor (for example decoding /data/:sig base64 envelopes). */
  extractPayload?: (bodyBytes: Uint8Array, headers: Headers) => Uint8Array;
  /** Which bytes header digests validate against when extractPayload is provided. Default: "body". */
  digestTarget?: "body" | "payload" | "either";
  /** Required capability bitmask for candidate gateways. */
  requiredCapabilities?: number;
  /** Per-gateway request timeout in milliseconds. */
  timeoutMs?: number;
  /** Maximum response body size in bytes to prevent hostile OOM streams. */
  maxBytes?: number;
  /** Optional HTTP headers. */
  headers?: Record<string, string>;
  /** HTTP method. Default: "GET". */
  method?: "GET" | "HEAD" | "POST";
  /** Optional request body for POST operations. */
  body?: Uint8Array | string;
  /** Optional caller AbortSignal. */
  signal?: AbortSignal;
  /** Optional slot hint forwarded as X-IQ-Slot-Hint. */
  slotHint?: number;
  /** Whether HTTP 451 (DMCA/geo-block) fails over to other gateways. Default: true. */
  failoverOn451?: boolean;
  /** Whether HTTP 404 fails over to other gateways that may hold the data. Default: true. */
  failoverOn404?: boolean;
  /** Optional Range header validation mode when fetching byte slices. */
  expectedByteRange?: string;
  /** Override routing strategy for this request. */
  strategy?: RoutingStrategy;
}

export interface FetchMediaOptions
  extends Omit<WayfinderFetchOptions, "method" | "body" | "requiredCapabilities" | "expectedByteRange"> {
  /** HTTP byte range (e.g. "bytes=0-1023" or { start: 0, end: 1023 }). */
  range?: string | { start: number; end?: number };
}

export interface FetchSiteFileOptions
  extends Omit<WayfinderFetchOptions, "method" | "body" | "requiredCapabilities"> {
  /** If true and expectedSha256 is omitted, fetches /site/:sig/manifest first to obtain committed file hash. */
  verifyAgainstManifest?: boolean;
  /** Optional expected SHA-256 of the site manifest JSON itself when verifyAgainstManifest is enabled. */
  manifestExpectedSha256?: string;
}

export interface FetchTableRowsOptions
  extends Omit<WayfinderFetchOptions, "method" | "body" | "requiredCapabilities"> {
  limit?: number;
  before?: string;
  fresh?: boolean;
}

export interface TableRowsResult<T = Record<string, unknown>> {
  rows: T[];
  cached?: boolean;
  raw: Record<string, unknown>;
  result: VerifiedFetchResult;
}

export interface BlastTpuOptions {
  /** Per-gateway timeout in ms. Default: client timeoutMs. */
  timeoutMs?: number;
  /** Maximum telemetry response size in bytes. Default: 1 MiB. */
  maxBytes?: number;
  /** Extra headers (e.g. auth or priority lane token). */
  headers?: Record<string, string>;
  /** Optional AbortSignal. */
  signal?: AbortSignal;
  /** Override routing strategy for TPU relay selection. */
  strategy?: RoutingStrategy;
}

export interface BlastTpuResult {
  ok: true;
  status: number;
  gateway: string;
  url: string;
  telemetry: Record<string, unknown>;
  attempts: GatewayAttempt[];
  totalDurationMs: number;
}

export interface VerifiedFetchResult {
  ok: true;
  status: number;
  gateway: string;
  url: string;
  headers: Headers;
  bytes: Uint8Array;
  /** Verified SHA-256 hex digest of the raw response body bytes. */
  bodySha256: string;
  /** Verified SHA-256 hex digest of the target payload. */
  sha256: string;
  /** Parsed SHA-256 hex digest of the transferred body from Content-Digest, X-IQ-Digest, or 200 Repr-Digest. */
  headerDigest?: string;
  /** Parsed SHA-256 hex digest of the full representation from RFC 9530 Repr-Digest, if present. */
  reprDigest?: string;
  /** Header source that provided the verified digest header(s). */
  headerDigestSource?: DigestHeaderSource;
  /** Value of X-IQ-Resolved-Id, if present. */
  resolvedId?: string;
  /** Value of X-IQ-Slot, if present and numeric. */
  slot?: number;
  /** True when cryptographically verified against header digest and/or expectedSha256. */
  verified: boolean;
  attempts: GatewayAttempt[];
  totalDurationMs: number;
  text(): string;
  json<T = unknown>(): T;
}

export interface WayfinderTelemetry {
  totalFetches: number;
  totalSuccesses: number;
  totalFailures: number;
  totalFailovers: number;
  totalTamperDetections: number;
  totalCensorship451Failovers: number;
  totalTpuBlasts: number;
  lastDiscoveryAtMs: number | null;
  gateways: GatewayHealth[];
}

export interface WayfinderClientOptions {
  /** Initial static or seed gateways. Optional if discovery is supplied. */
  gateways?: readonly GatewayInput[];
  /** Optional dynamic gateway discovery provider (IQ DB table, static seeds, composite, or custom). */
  discovery?: DiscoveryProvider;
  /** TTL for dynamic gateway discovery cache in ms. Default: 60_000. */
  discoveryTtlMs?: number;
  /** Routing strategy. Default: LatencyHealthStrategy. */
  strategy?: RoutingStrategy;
  /** Require Repr-Digest, Content-Digest, or X-IQ-Digest header when caller omits expected digest. Default: true. */
  requireDigest?: boolean;
  /** Default per-gateway timeout in ms. Default: 5000. */
  timeoutMs?: number;
  /** Default max response body size in bytes. Default: 32 MiB. */
  maxBytes?: number;
  /** Cooldown penalty for transient outages, 5xx, and 429. Default: 10_000 ms. */
  failurePenaltyMs?: number;
  /** Cooldown penalty for HTTP 451 censorship responses. Default: 30_000 ms. */
  censorshipPenaltyMs?: number;
  /** Quarantine penalty for cryptographic tampering. Default: 300_000 ms. */
  tamperPenaltyMs?: number;
  /** Skip tamper-quarantined gateways while their quarantine window is active. Default: true. */
  skipQuarantinedWhilePenalized?: boolean;
  /** Callback fired immediately whenever cryptographic tampering is detected. */
  onTamperDetected?: (event: TamperEvent) => void;
  /** Injectable fetch implementation for tests or custom runtimes. */
  fetchImpl?: typeof fetch;
  /** Injectable clock for deterministic tests. */
  now?: () => number;
}
