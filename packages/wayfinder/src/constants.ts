/** Live IQLabs Code-In and IQ DB program ID on Solana. */
export const DEFAULT_IQLABS_PROGRAM_ID = "9KLLchQVJpGkw4jPuUmnvqESdR7mtNCYr3qS4iQLabs";

/**
 * Capability bitmask advertised by gateways in discovery records and static configs.
 */
export const GatewayCapability = {
  NONE: 0,
  MEDIA: 1 << 0,
  SITE: 1 << 1,
  TABLE: 1 << 2,
  TPU_RELAY: 1 << 3,
  ARCHIVE: 1 << 4,
  ALL: (1 << 0) | (1 << 1) | (1 << 2) | (1 << 3) | (1 << 4),
} as const;

/** Default seed fallback gateways used when dynamic discovery is unreachable. */
export const DEFAULT_SEED_GATEWAYS = [
  {
    url: "https://gateway.iqlabs.dev",
    name: "iqlabs-primary",
    tier: "primary" as const,
    region: "eu-central",
    capabilitiesMask: GatewayCapability.ALL,
  },
] as const;

export const DEFAULT_DISCOVERY_TTL_MS = 60_000;
export const DEFAULT_TIMEOUT_MS = 5_000;
export const DEFAULT_MAX_BYTES = 32 * 1024 * 1024;
export const DEFAULT_FAILURE_PENALTY_MS = 10_000;
export const DEFAULT_CENSORSHIP_PENALTY_MS = 30_000;
export const DEFAULT_TAMPER_PENALTY_MS = 300_000;
export const DEFAULT_EWMA_ALPHA = 0.3;
