// Unified ChainAdapter seam (modeled on src/routes/media.ts).
// Both SolanaWrapper and EvmWrapper conform to ChainAdapter so shared routes
// (/data, /meta, /img, /view, /render, /user, /gate, /dbroots, /cache, /health)
// run chain-agnostically with zero copy-paste duplication.

import type { AssetResult, Row } from "./types";
import type { Priority } from "./rpc-queue";
import type { StagedMediaResult } from "./solana/staged-ingest";
import type { SolanaWrapper, EvmWrapper, ChainWrapper } from "./wrappers";
import { buildSolanaWrapper } from "./wrappers";

export interface ChainAdapter {
  readonly kind: "solana" | "evm";
  readonly network: string;
  readonly idLabel: "signature" | "txHash";
  readonly addressLabel: "pubkey" | "address";
  validateId(id: string): boolean;
  validateAddress(addr: string): boolean;
  explorerTxUrl(id: string): string;
  readAsset(id: string): Promise<AssetResult & Record<string, unknown>>;
  readSingleRow(id: string, preloaded?: any, priority?: Priority): Promise<Row | null>;
  readStagedMedia?(id: string, priority?: Priority): Promise<StagedMediaResult | null>;
  listUserAssets(address: string, limit?: number, before?: string): Promise<any[]>;
  listUserSessions?(address: string): Promise<any[]>;
  readUserState(address: string): Promise<any>;
  fetchUserConnections(address: string): Promise<any>;
  getSignerSigs(address: string, limit?: number): Promise<string[]>;
  getTableMetaCached(...args: string[]): Promise<any>;
  getRpcMetrics(): Record<string, unknown>;
  generateETag(content: string | Buffer): string;
  decodeAssetData(data: string, metadata?: string): Buffer;
  detectImageType(buf: Buffer): string | null;
}

export type AdapterEnv = {
  Variables: {
    chain?: ChainWrapper;
    network?: string;
  };
};

let _defaultSolana: SolanaWrapper | null = null;

/** Default Solana adapter used when a unified route is invoked standalone (e.g. unit tests)
 *  without a Hono chain middleware injecting c.get("chain"). */
export function getDefaultSolanaAdapter(): SolanaWrapper {
  if (!_defaultSolana) _defaultSolana = buildSolanaWrapper();
  return _defaultSolana;
}

export function resolveAdapter(c: { get: (k: any) => any }): {
  chain: ChainWrapper;
  network: string;
} {
  const ctxChain = c.get("chain") as ChainWrapper | undefined;
  const ctxNet = c.get("network") as string | undefined;
  if (ctxChain) {
    return { chain: ctxChain, network: ctxNet || ctxChain.network };
  }
  const sol = getDefaultSolanaAdapter();
  return { chain: sol, network: "solana" };
}

export type { SolanaWrapper, EvmWrapper, ChainWrapper };
