// Prebuilt chain-wrapper map.
// Every wrapper conforms to ChainAdapter so unified routes can dispatch across
// Solana and all 4 EVM networks cleanly.

import * as sol from "./solana";
import { resolveDomainToSig, resolveDomainOwner, resolveDomainRecord } from "./solana/sns";
import {
  createEvmReader,
  generateETag as evmETag,
  decodeAssetData as evmDecode,
  detectImageType as evmDetectImg,
} from "./evm/reader";
import { createMetaCache } from "./evm/meta";
import { resolveEns, reverseEns } from "./evm/ens";
import { getSignerSigs as evmSignerSigs } from "./evm/signer-index";
import { isAlchemyEnabled } from "./evm/alchemy";
import { NETWORKS, isNetworkMode, type NetworkMode } from "./evm/networks";
import { isValidSolanaSignature, isValidPublicKey, isTxHash, isEvmAddress } from "../utils";

// Solana wrapper (single network)

export function buildSolanaWrapper() {
  return {
    kind: "solana" as const,
    network: "solana" as const,
    idLabel: "signature" as const,
    addressLabel: "pubkey" as const,
    validateId: isValidSolanaSignature,
    validateAddress: isValidPublicKey,
    explorerTxUrl: (sig: string) => `https://solscan.io/tx/${encodeURIComponent(sig)}`,
    // shared surface
    readAsset: sol.readAsset,
    readSingleRow: sol.readSingleRow,
    readStagedMedia: sol.readStagedMedia,
    listUserAssets: sol.listUserAssets,
    readUserState: sol.readUserState,
    fetchUserConnections: sol.fetchUserConnections,
    getSignerSigs: sol.getSignerSigs,
    getTableMetaCached: sol.getTableMetaCached,
    getRpcMetrics: sol.getRpcMetrics,
    generateETag: sol.generateETag,
    decodeAssetData: sol.decodeAssetData,
    detectImageType: sol.detectImageType,
    // solana-specific
    listUserSessions: sol.listUserSessions,
    fetchSignatureIndex: sol.fetchSignatureIndex,
    readMultipleRows: sol.readMultipleRows,
    fetchRecentSignatures: sol.fetchRecentSignatures,
    readRowsBySignatures: sol.readRowsBySignatures,
    isHeliusEnabled: sol.isHeliusEnabled,
    heliusGetTransactionsForAddress: sol.heliusGetTransactionsForAddress,
    resolveDomainToSig,
    resolveDomainOwner,
    resolveDomainRecord,
  };
}

export type SolanaWrapper = ReturnType<typeof buildSolanaWrapper>;

// EVM wrapper (one per network)

/** Per-network RPC: IQETH_RPC_<NET> (e.g. IQETH_RPC_MONAD) always wins.
 *  Legacy IQETH_RPC_ENDPOINT applies ONLY to the configured default EVM network
 *  so it never clobbers the other 3 EVM chains in multi mode! */
export function rpcForNetwork(network: NetworkMode): string {
  const perNet = process.env[`IQETH_RPC_${network.toUpperCase()}`];
  if (perNet) return perNet;
  const defaultNet: NetworkMode = isNetworkMode(process.env.IQETH_NETWORK)
    ? process.env.IQETH_NETWORK
    : isNetworkMode(process.env.IQETH_DEFAULT_NETWORK)
      ? process.env.IQETH_DEFAULT_NETWORK
      : "sepolia";
  if (network === defaultNet && process.env.IQETH_RPC_ENDPOINT) {
    return process.env.IQETH_RPC_ENDPOINT;
  }
  return NETWORKS[network].defaultRpc;
}

export function buildEvmWrapper(network: NetworkMode) {
  const reader = createEvmReader(network, rpcForNetwork(network));
  const getTableMetaCached = createMetaCache(reader.fetchTableMeta);
  const config = NETWORKS[network];
  return {
    kind: "evm" as const,
    network,
    config,
    idLabel: "txHash" as const,
    addressLabel: "address" as const,
    validateId: isTxHash,
    validateAddress: isEvmAddress,
    explorerTxUrl: (txHash: string) => `${config.explorer}/tx/${encodeURIComponent(txHash)}`,
    // shared surface
    readAsset: reader.readAsset,
    readSingleRow: reader.readSingleRow,
    listUserAssets: reader.listUserAssets,
    readUserState: reader.readUserState,
    fetchUserConnections: reader.fetchUserConnections,
    getSignerSigs: (address: string, limit = 100) => evmSignerSigs(address, limit, network),
    getTableMetaCached,
    getRpcMetrics: reader.getRpcMetrics,
    generateETag: evmETag,
    decodeAssetData: evmDecode,
    detectImageType: evmDetectImg,
    // evm-specific
    readTableRows: reader.readTableRows,
    getTablelistFromRoot: reader.getTablelistFromRoot,
    getNativeBalance: reader.getNativeBalance,
    fetchTableMeta: reader.fetchTableMeta,
    readConnection: reader.readConnection,
    readConnectionRows: reader.readConnectionRows,
    getProvider: reader.getProvider,
    resolveEns,
    reverseEns,
    isAlchemyEnabled,
  };
}

export type EvmWrapper = ReturnType<typeof buildEvmWrapper>;
export type ChainWrapper = SolanaWrapper | EvmWrapper;
export type EvmEnv = { Variables: { chain: EvmWrapper; network: string } };

const EVM_NETWORKS = Object.keys(NETWORKS) as NetworkMode[];

export function buildWrappers(): Record<string, ChainWrapper> {
  const lock = process.env.IQ_CHAIN === "multi" ? undefined : process.env.IQ_CHAIN;
  const map: Record<string, ChainWrapper> = {};
  const wantSolana = !lock || lock === "solana";
  const wantEvm = !lock || lock === "evm";
  if (wantSolana) map.solana = buildSolanaWrapper();
  if (wantEvm) for (const net of EVM_NETWORKS) map[net] = buildEvmWrapper(net);
  return map;
}
