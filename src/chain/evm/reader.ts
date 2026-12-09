// EVM reader - thin caching wrapper around iq-ethereum-sdk + ethers.
// Verifies contract address, receipt status, chainId, blockHash consistency,
// named ABI fields, and (for table writes) DbCodeInEvent log / table ownership.

import { JsonRpcProvider, isAddress, formatEther, id as keccakId } from "ethers";
import { createHash } from "node:crypto";
import iqlabs from "@iqlabs-official/ethereum-sdk";
import { NetworkMode, NETWORKS, isNetworkMode } from "./networks";
import { isAlchemyEnabled, alchemyRpcUrl } from "./alchemy";
import { recordSignerSig } from "./signer-index";
import { enqueueRpc, getQueueStats, type Priority } from "../rpc-queue";
import { decodeCompactDataUrlPayload } from "../../media-encoding";
import { evaluateReadOutcome, getEvmCodeInArgIndices } from "../../verified/chain";

type Row = Record<string, unknown>;

export class EvmVerificationError extends Error {
  readonly code: string;
  constructor(code: string, message: string) {
    super(message);
    this.name = "EvmVerificationError";
    this.code = code;
  }
}

export interface EvmTableTarget {
  dbRootId: string;
  tableName: string;
}

// Per-network concurrency queues isolate EVM networks from each other.
// Pure provider calls execute directly on the network's own JsonRpcProvider
// with zero cross-network blocking; only calls touching iqlabs.reader globals
// acquire a short per-call SDK critical section, and retry backoffs ALWAYS run
// OUTSIDE enqueueRpc and OUTSIDE any lock.
const networkChains = new Map<NetworkMode, Promise<unknown>>();
let sdkGlobalChain: Promise<unknown> = Promise.resolve();

function withNetworkQueue<T>(network: NetworkMode, fn: () => Promise<T>): Promise<T> {
  const prev = networkChains.get(network) ?? Promise.resolve();
  const run = prev.then(fn, fn);
  const tail = run.then(() => undefined, () => undefined);
  networkChains.set(network, tail);
  return run;
}

function withSdkContext<T>(network: NetworkMode, rpc: string, fn: () => Promise<T>): Promise<T> {
  const run = sdkGlobalChain.then(async () => {
    iqlabs.setNetwork(network, rpc);
    return fn();
  });
  sdkGlobalChain = run.then(() => undefined, () => undefined);
  return run as Promise<T>;
}

// Pure helpers (chain-agnostic; no network/provider)

export function generateETag(content: string | Buffer): string {
  return `"${createHash("sha256").update(content).digest("hex").slice(0, 16)}"`;
}

export function decodeAssetData(data: string): Buffer {
  if (typeof data !== "string") return Buffer.from("");
  if (data.startsWith("data:")) {
    const compact = decodeCompactDataUrlPayload(data);
    if (compact) return compact;
    const comma = data.indexOf(",");
    return Buffer.from(comma >= 0 ? data.slice(comma + 1) : "", "base64");
  }
  if (data.startsWith("0x")) {
    try { return Buffer.from(data.slice(2), "hex"); } catch {}
  }
  if (/^[A-Za-z0-9+/=]+$/.test(data.slice(0, 100)) && data.length > 100) {
    return Buffer.from(data, "base64");
  }
  return Buffer.from(data);
}

export function detectImageType(buf: Buffer): string | null {
  if (buf.length < 4) return null;
  if (buf[0] === 0x89 && buf[1] === 0x50) return "image/png";
  if (buf[0] === 0xff && buf[1] === 0xd8) return "image/jpeg";
  if (buf[0] === 0x47 && buf[1] === 0x49) return "image/gif";
  if (buf.length > 10 && buf[8] === 0x57 && buf[9] === 0x45) return "image/webp";
  const head = buf.subarray(0, 256).toString("utf8").replace(/^\uFEFF/, "").trimStart();
  if (/^<(\?xml|svg[\s>])/i.test(head) && /<svg[\s>]/i.test(head)) return "image/svg+xml";
  return null;
}

function toBytes32Seed(value: string): string {
  if (/^0x[0-9a-fA-F]{64}$/.test(value)) return value.toLowerCase();
  return keccakId(value).toLowerCase();
}

function extractCodeInCalldataFields(parsed: { name: string; args: any }): {
  onChainPath: string;
  metadata: string;
} {
  const { onChainPathIdx, dataIdx } = getEvmCodeInArgIndices(parsed.name);
  const namedPath = parsed.args?.onChainPath;
  const namedMeta = parsed.args?.metadata;
  const onChainPath =
    typeof namedPath === "string"
      ? namedPath
      : onChainPathIdx >= 0 && typeof parsed.args?.[onChainPathIdx] === "string"
        ? parsed.args[onChainPathIdx]
        : "";
  const metadata =
    typeof namedMeta === "string"
      ? namedMeta
      : dataIdx >= 0 && typeof parsed.args?.[dataIdx] === "string"
        ? parsed.args[dataIdx]
        : "";
  return { onChainPath, metadata };
}

function formatRow(
  txHash: string,
  data: unknown,
  metadata: Record<string, string> | string | null,
  signer?: string,
  blockTime?: number,
  blockNumber?: number | null,
  network = "sepolia",
): Row {
  const metaStr = typeof metadata === "string" ? metadata : metadata ? JSON.stringify(metadata) : "";
  let row: Row;
  if (data == null) {
    row = { txHash, metadata: metaStr, data: null };
  } else if (typeof data === "string") {
    let parsed: unknown;
    try { parsed = JSON.parse(data); } catch {}
    row = parsed && typeof parsed === "object" && !Array.isArray(parsed)
      ? { ...(parsed as Row), __txHash: txHash }
      : { txHash, metadata: metaStr, data };
  } else if (typeof data === "object" && !Array.isArray(data)) {
    row = { ...(data as Row), __txHash: txHash };
  } else {
    row = { txHash, metadata: metaStr, data };
  }
  if (signer) row.__signer = signer;
  if (typeof blockTime === "number") row.__blockTime = blockTime;
  if (typeof blockNumber === "number") row.__blockNumber = blockNumber;
  if (signer) recordSignerSig(signer, txHash, network);
  return row;
}

const DB_CODE_FNS = new Set(["dbCodeIn", "dbInstructionCodeIn", "walletConnectionCodeIn"]);

export function createEvmReader(network: NetworkMode, rpcOverride?: string) {
  const config = NETWORKS[network];
  const primaryRpc = alchemyRpcUrl(network) || rpcOverride || config.defaultRpc;
  const fallbackRpc = rpcOverride || config.defaultRpc;

  const primaryProvider = new JsonRpcProvider(primaryRpc);
  const fallbackProvider = fallbackRpc !== primaryRpc ? new JsonRpcProvider(fallbackRpc) : primaryProvider;
  const metrics = { totalCalls: 0, errors: 0, fallbacks: 0 };

  // Runs attempts through enqueueRpc with per-network isolation; 429/network
  // retry sleeps run STRICTLY OUTSIDE enqueueRpc so stalled retries never hold slots.
  async function withRetry<T>(
    fn: (activeProvider: JsonRpcProvider, activeRpc: string) => Promise<T>,
    maxRetries = 2,
    priority: Priority = "interactive",
    usesSdkGlobal = true,
  ): Promise<T> {
    let useFallback = false;
    for (let i = 0; i <= maxRetries; i++) {
      const activeProvider = useFallback ? fallbackProvider : primaryProvider;
      const activeRpc = useFallback ? fallbackRpc : primaryRpc;
      try {
        return await enqueueRpc(priority, () => {
          metrics.totalCalls++;
          if (usesSdkGlobal) {
            return withNetworkQueue(network, () =>
              withSdkContext(network, activeRpc, () => fn(activeProvider, activeRpc)),
            );
          }
          return fn(activeProvider, activeRpc);
        });
      } catch (e) {
        if (e instanceof EvmVerificationError) throw e;
        const msg = e instanceof Error ? e.message : String(e);
        if ((msg.includes("429") || msg.includes("rate") || msg.includes("Too Many")) && i < maxRetries) {
          const delay = Math.min(250 * 2 ** i, 2000);
          console.warn(`[evm:${network}] 429/rate-limited, retry ${i + 1}/${maxRetries} after ${delay}ms`);
          await new Promise((r) => setTimeout(r, delay));
          continue;
        }
        if (
          !useFallback &&
          fallbackProvider !== primaryProvider &&
          i < maxRetries &&
          (msg.includes("fetch failed") ||
            msg.includes("ECONNREFUSED") ||
            msg.includes("503") ||
            msg.includes("could not detect network"))
        ) {
          metrics.fallbacks++;
          console.warn(`[evm:${network}] primary RPC failed (${msg}), rotating to fallback`);
          useFallback = true;
          continue;
        }
        metrics.errors++;
        throw e;
      }
    }
    throw new Error("unreachable");
  }

  async function verifyTxAndReceipt(
    activeProvider: JsonRpcProvider,
    txHash: string,
    tx: any,
    requireMinedReceipt: boolean,
  ): Promise<{ receipt: any | null; blockTime: number | undefined; blockNumber: number | null }> {
    if (!tx.to || tx.to.toLowerCase() !== config.contractAddress.toLowerCase()) {
      evaluateReadOutcome("evm", "failed", { evmFn: "dbCodeIn" });
      throw new EvmVerificationError("wrong_contract", "transaction target does not match IQ contract");
    }
    if (tx.chainId !== undefined && tx.chainId !== null && BigInt(tx.chainId) !== 0n) {
      if (BigInt(tx.chainId) !== BigInt(config.chainId)) {
        evaluateReadOutcome("evm", "failed", { evmFn: "dbCodeIn" });
        throw new EvmVerificationError("wrong_chain", "transaction chainId mismatch");
      }
    }

    const receipt = await activeProvider.getTransactionReceipt(txHash);
    if (!receipt) {
      if (requireMinedReceipt) {
        throw new EvmVerificationError("missing_receipt", "transaction receipt not found");
      }
      const blockTime = tx.blockNumber ? (await activeProvider.getBlock(tx.blockNumber))?.timestamp : undefined;
      return { receipt: null, blockTime, blockNumber: tx.blockNumber ?? null };
    }

    if (receipt.status !== 1) {
      evaluateReadOutcome("evm", "failed", { evmFn: "dbCodeIn" });
      throw new EvmVerificationError("tx_reverted", "transaction reverted on chain");
    }
    if (tx.blockHash && receipt.blockHash && receipt.blockHash.toLowerCase() !== tx.blockHash.toLowerCase()) {
      evaluateReadOutcome("evm", "failed", { evmFn: "dbCodeIn" });
      throw new EvmVerificationError("block_hash_mismatch", "receipt blockHash does not match transaction blockHash");
    }

    let blockTime: number | undefined;
    if (receipt.blockHash) {
      const block = await activeProvider.getBlock(receipt.blockHash);
      if (!block) {
        if (requireMinedReceipt) {
          throw new EvmVerificationError("missing_block", "block unavailable for receipt blockHash");
        }
      } else {
        blockTime = block.timestamp;
      }
    } else if (receipt.blockNumber ?? tx.blockNumber) {
      const block = await activeProvider.getBlock(receipt.blockNumber ?? tx.blockNumber);
      if (!block && requireMinedReceipt) {
        throw new EvmVerificationError("missing_block", "block unavailable for receipt blockNumber");
      }
      blockTime = block?.timestamp;
    }

    return {
      receipt,
      blockTime,
      blockNumber: receipt.blockNumber ?? tx.blockNumber ?? null,
    };
  }

  return {
    network,
    config,
    getProvider: () => primaryProvider,
    getRpcMetrics: () => ({ ...metrics, network, alchemyEnabled: isAlchemyEnabled(), queue: getQueueStats() }),

    readAsset(txHash: string) {
      return withRetry(async (activeProvider) => {
        const tx = await activeProvider.getTransaction(txHash);
        if (!tx) throw new Error("transaction not found");
        const { blockTime, blockNumber } = await verifyTxAndReceipt(activeProvider, txHash, tx, false);
        const signer = tx.from;
        try {
          const codeIn = await iqlabs.reader.readCodeIn(txHash);
          evaluateReadOutcome("evm", "ok", { evmFn: "dbCodeIn" });
          return { data: codeIn.data, metadata: codeIn.metadata, signer, blockTime, blockNumber };
        } catch (err) {
          const msg = err instanceof Error ? err.message : String(err);
          if (!msg.includes("Unexpected function")) throw err;
        }
        const contract = iqlabs.contract.getContract(activeProvider, config.contractAddress);
        const parsed = contract.interface.parseTransaction({ data: tx.data });
        if (!parsed) throw new Error("unknown transaction type");
        if (!DB_CODE_FNS.has(parsed.name)) throw new Error(`Unexpected function: ${parsed.name}`);
        const { onChainPath, metadata } = extractCodeInCalldataFields(parsed);
        if (onChainPath && !iqlabs.reader.isEnd(onChainPath) && onChainPath !== "0x") {
          const full = await iqlabs.reader.readSendCodeChain(onChainPath);
          evaluateReadOutcome("evm", "ok", { evmFn: parsed.name });
          return { data: full, metadata: {} as Record<string, string>, signer, blockTime, blockNumber };
        }
        evaluateReadOutcome("evm", "ok", { evmFn: parsed.name });
        return { data: metadata, metadata: {} as Record<string, string>, signer, blockTime, blockNumber };
      });
    },

    listUserAssets(userAddress: string, limit = 20, before?: string) {
      return withRetry(async () => {
        const entries = await iqlabs.reader.fetchInventoryTransactions(userAddress, { limit: limit * 4 });
        let start = 0;
        if (before) {
          const idx = entries.findIndex((e: { txHash: string }) => e.txHash === before);
          if (idx >= 0) start = idx + 1;
        }
        return entries.slice(start, start + limit);
      });
    },

    readUserState(userAddress: string) {
      return withRetry(() => iqlabs.reader.readUserState(userAddress));
    },
    fetchUserConnections(userAddress: string) {
      return withRetry(() => iqlabs.reader.fetchUserConnections(userAddress));
    },
    readConnectionRows(dbRootId: string, partyA: string, partyB: string, opts?: { limit?: number }) {
      return withRetry(() => iqlabs.reader.readConnectionRows(dbRootId, partyA, partyB, opts));
    },
    readConnection(dbRootId: string, partyA: string, partyB: string) {
      return withRetry(() => iqlabs.reader.readConnection(dbRootId, partyA, partyB));
    },
    getTablelistFromRoot(dbRootId: string) {
      return withRetry(() => iqlabs.reader.getTablelistFromRoot(dbRootId));
    },
    fetchTableMeta(dbRootId: string, tableName: string) {
      return withRetry(() => iqlabs.reader.fetchTableMeta(dbRootId, tableName));
    },

    readTableRows(dbRootId: string, tableName: string, opts?: { limit?: number }) {
      return withRetry(async (activeProvider) => {
        const raw = await iqlabs.reader.readTableRows(dbRootId, tableName, opts);
        const rows: Row[] = [];
        for (const e of raw) {
          const tx = await activeProvider.getTransaction(e.txHash).catch(() => null);
          const signer = tx?.from;
          const blockNum = tx?.blockNumber;
          const blockTime = blockNum ? (await activeProvider.getBlock(blockNum))?.timestamp : undefined;
          rows.push(formatRow(e.txHash, e.data, null, signer, blockTime, blockNum, network));
        }
        return rows;
      });
    },

    readSingleRow(txHash: string, table?: EvmTableTarget, priority: Priority = "interactive"): Promise<Row | null> {
      return withRetry(async (activeProvider) => {
        const tx = await activeProvider.getTransaction(txHash);
        if (!tx) return null;

        const { receipt, blockTime, blockNumber } = await verifyTxAndReceipt(activeProvider, txHash, tx, Boolean(table));
        const signer = tx.from;
        const contract = iqlabs.contract.getContract(activeProvider, config.contractAddress);

        if (table) {
          let parsed;
          try {
            parsed = contract.interface.parseTransaction({ data: tx.data });
          } catch {
            throw new EvmVerificationError("invalid_calldata", "unable to parse IQ contract calldata");
          }
          if (!parsed || (parsed.name !== "dbCodeIn" && parsed.name !== "dbInstructionCodeIn")) {
            throw new EvmVerificationError("not_table_write", "transaction is not a table write");
          }
          const expectedRoot = toBytes32Seed(table.dbRootId);
          const expectedSeed = toBytes32Seed(table.tableName);
          const actualRoot = String(parsed.args.dbRootId ?? "").toLowerCase();
          const actualSeed = String(parsed.args.tableSeed ?? "").toLowerCase();
          if (actualRoot !== expectedRoot || actualSeed !== expectedSeed) {
            throw new EvmVerificationError("wrong_table", "transaction does not belong to target table");
          }

          if (parsed.name === "dbCodeIn" && receipt) {
            const logs = Array.isArray(receipt.logs) ? receipt.logs : [];
            const emitted = logs.some((log: any) => {
              if (!log?.address || log.address.toLowerCase() !== config.contractAddress.toLowerCase()) return false;
              try {
                const ev = contract.interface.parseLog(log);
                return (
                  ev?.name === "DbCodeInEvent" &&
                  String(ev.args.dbRootId ?? "").toLowerCase() === expectedRoot &&
                  String(ev.args.tableSeed ?? "").toLowerCase() === expectedSeed &&
                  (!tx.from || String(ev.args.user ?? "").toLowerCase() === tx.from.toLowerCase())
                );
              } catch {
                return false;
              }
            });
            if (!emitted) {
              throw new EvmVerificationError("missing_event", "receipt missing matching DbCodeInEvent log");
            }
          }

          const { onChainPath, metadata } = extractCodeInCalldataFields(parsed);
          const data = iqlabs.reader.isEnd(onChainPath)
            ? metadata
            : await iqlabs.reader.readSendCodeChain(onChainPath);
          evaluateReadOutcome("evm", "ok", { evmFn: parsed.name });
          return formatRow(txHash, data, null, signer, blockTime, blockNumber, network);
        }

        try {
          const codeIn = await iqlabs.reader.readCodeIn(txHash);
          evaluateReadOutcome("evm", "ok", { evmFn: "dbCodeIn" });
          return formatRow(txHash, codeIn.data, codeIn.metadata, signer, blockTime, blockNumber, network);
        } catch (err) {
          const msg = err instanceof Error ? err.message : String(err);
          if (!msg.includes("Unexpected function")) throw err;
        }
        let parsed;
        try {
          parsed = contract.interface.parseTransaction({ data: tx.data });
        } catch {
          return null;
        }
        if (!parsed || !DB_CODE_FNS.has(parsed.name)) return null;
        const { onChainPath, metadata } = extractCodeInCalldataFields(parsed);
        const data = iqlabs.reader.isEnd(onChainPath)
          ? metadata
          : await iqlabs.reader.readSendCodeChain(onChainPath);
        evaluateReadOutcome("evm", "ok", { evmFn: parsed.name });
        return formatRow(txHash, data, null, signer, blockTime, blockNumber, network);
      }, 2, priority);
    },

    getNativeBalance(address: string): Promise<{ wei: bigint; formatted: string }> {
      if (!isAddress(address)) return Promise.reject(new Error("invalid address"));
      return withRetry(
        async (activeProvider) => {
          const wei = await activeProvider.getBalance(address);
          return { wei, formatted: formatEther(wei) };
        },
        2,
        "interactive",
        false,
      );
    },
  };
}

export type EvmReader = ReturnType<typeof createEvmReader>;

const ENV_NETWORK = process.env.IQETH_NETWORK;
export const NETWORK: NetworkMode = isNetworkMode(ENV_NETWORK) ? ENV_NETWORK : "sepolia";
export const NETWORK_CONFIG = NETWORKS[NETWORK];

let _default: EvmReader = createEvmReader(NETWORK, process.env.IQETH_RPC_ENDPOINT);

export function initEvm(): void {
  if (!isNetworkMode(ENV_NETWORK)) {
    throw new Error(
      `IQETH_NETWORK not set or invalid (got "${ENV_NETWORK}"). ` +
      `Expected one of: ${Object.keys(NETWORKS).join(" | ")}`,
    );
  }
  _default = createEvmReader(ENV_NETWORK, process.env.IQETH_RPC_ENDPOINT);
  if (isAlchemyEnabled()) {
    console.log("[reader] Alchemy enabled - using batched provider + higher limits");
  }
}

export function getProvider(): JsonRpcProvider { return _default.getProvider(); }
export function getRpcMetrics() { return _default.getRpcMetrics(); }
export function readAsset(txHash: string) { return _default.readAsset(txHash); }
export function listUserAssets(a: string, l = 20, b?: string) { return _default.listUserAssets(a, l, b); }
export function readUserState(a: string) { return _default.readUserState(a); }
export function fetchUserConnections(a: string) { return _default.fetchUserConnections(a); }
export function readConnectionRows(d: string, a: string, b: string, o?: { limit?: number }) { return _default.readConnectionRows(d, a, b, o); }
export function readConnection(d: string, a: string, b: string) { return _default.readConnection(d, a, b); }
export function getTablelistFromRoot(d: string) { return _default.getTablelistFromRoot(d); }
export function fetchTableMeta(d: string, t: string) { return _default.fetchTableMeta(d, t); }
export function readTableRows(d: string, t: string, o?: { limit?: number }) { return _default.readTableRows(d, t, o); }
export function readSingleRow(txHash: string, table?: EvmTableTarget, priority?: Priority) { return _default.readSingleRow(txHash, table, priority); }
export function getNativeBalance(address: string) { return _default.getNativeBalance(address); }

export { iqlabs };
