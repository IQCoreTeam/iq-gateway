# @iqlabs-official/wayfinder

Zero-dependency multi-gateway smart router and RFC 9530 cryptographic verification client for IQ Gateway (Browser + Node 20+ + Bun).

Linked RFC: [IQCoreTeam/iq-gateway#53](https://github.com/IQCoreTeam/iq-gateway/issues/53)

## Features

- **Dynamic multi-gateway discovery:** Queries an on-chain IQ DB registry table (`IqDbTableDiscoveryProvider`), falls back cleanly to static multi-operator seeds (`SeedFallbackDiscoveryProvider`), or composes multiple providers with TTL caching and URL deduplication (`CompositeDiscoveryProvider`).
- **EWMA latency + health routing:** `LatencyHealthStrategy` combines Bayesian-smoothed health scores, hyperbolic EWMA RTT scoring, optional regional affinity, and capability bitmask filtering (`MEDIA`, `SITE`, `TABLE`, `TPU_RELAY`, `ARCHIVE`). Also includes `FastestPingStrategy` and `PreferredWithFallbackStrategy`.
- **Automatic failover & cooldowns:** Fails over transparently across `5xx`, `429`, network errors, per-attempt timeouts, and regional `HTTP 451` blocks with exponential cooldown backoff.
- **Zero-trust RFC 9530 & SHA-256 verification:** Browser-pure WebCrypto SHA-256 verification of RFC 9530 `Content-Digest`, RFC 9530 `Repr-Digest` (including `HTTP 206` Partial Content byte ranges and `Content-Range` bounds), `X-IQ-Digest`, `/site/:sig/manifest` hash commitments, and base64 Code-In `/data/:sig` chunks.
- **OOM guard & local tamper quarantine:** Enforces streaming `maxBytes` limits before buffering and immediately quarantines any gateway that returns forged bytes or malformed/conflicting digests.
- **Capability-aware TPU relay routing:** `blastTpu()` routes `POST /tpu/blast` exclusively to healthy `GatewayCapability.TPU_RELAY` gateways and honors `HTTP 403` program-allowlist rejections without penalizing an honest relay.

## Quick Start

```ts
import {
  CompositeDiscoveryProvider,
  GatewayCapability,
  IqDbTableDiscoveryProvider,
  LatencyHealthStrategy,
  SeedFallbackDiscoveryProvider,
  WayfinderClient,
} from "@iqlabs-official/wayfinder";

const discovery = new CompositeDiscoveryProvider({
  providers: [
    new IqDbTableDiscoveryProvider({
      bootstrapGateways: ["https://gateway.iqlabs.dev"],
      registryTablePda: "<GATEWAY_REGISTRY_TABLE_PDA>",
    }),
    new SeedFallbackDiscoveryProvider([
      {
        url: "https://gateway.iqlabs.dev",
        name: "iqlabs-primary",
        region: "eu-central",
        tier: "primary",
        capabilitiesMask: GatewayCapability.ALL,
      },
    ]),
  ],
  ttlMs: 60_000,
});

const wayfinder = new WayfinderClient({
  discovery,
  strategy: new LatencyHealthStrategy({ preferredRegion: "eu-central" }),
  onTamperDetected: (event) => {
    console.warn("Quarantined tampered gateway:", event.gateway, event.code);
  },
});

// Verified media byte-range fetch (HTTP 206 + RFC 9530 Repr-Digest)
const range = await wayfinder.fetchMedia("<TX_SIGNATURE>", {
  range: { start: 0, end: 65535 },
  expectedReprSha256: "<64_CHAR_SHA256_HEX>",
});

// Verified .sol.site asset against /site/:sig/manifest commitments
const html = await wayfinder.fetchSiteFile("<SITE_SIGNATURE>", "index.html", {
  verifyAgainstManifest: true,
});

// IQ DB table rows
const { rows } = await wayfinder.fetchTableRows("<TABLE_PDA>", { limit: 50 });

// Capability-filtered QUIC TPU relay blast
const tpu = await wayfinder.blastTpu(signedBundleBytes);
```

## Extensibility

Discovery and routing sit behind the `DiscoveryProvider` and `RoutingStrategy` interfaces, so any optional future registry or operator-selection adapter can plug in cleanly without modifying this package.

## Development

```bash
cd packages/wayfinder
bun test
bun run typecheck
```
