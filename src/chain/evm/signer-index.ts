import { MemoryCache, getDiskCache, setDiskCache } from "../../cache";

/**
 * Opportunistic signer -> [txHash, ...] index, isolated per EVM network.
 * Populated from formatRow whenever we decode a row that has a signer (tx.from).
 * Grows as the gateway serves traffic; does not back-scan.
 */

const INDEX_TTL = 30 * 24 * 60 * 60 * 1000; // 30d, immutable tx history
const MAX_SIGS_PER_SIGNER = 2000;
const DEFAULT_EVM_NETWORK = "sepolia";

const signerCache = new MemoryCache<string>(5000);

function cacheKey(network: string, lowerSigner: string): string {
  return `${network}:${lowerSigner}`;
}

export function recordSignerSig(
  signer: string,
  txHash: string,
  network: string = DEFAULT_EVM_NETWORK,
): void {
  const lower = signer.toLowerCase();
  const key = cacheKey(network, lower);
  const existing = signerCache.get(key);
  const arr: string[] = existing ? JSON.parse(existing) : [];
  if (arr[0] === txHash) return;
  const without = arr.filter((s) => s !== txHash);
  if (without.length >= MAX_SIGS_PER_SIGNER) without.length = MAX_SIGS_PER_SIGNER - 1;
  without.unshift(txHash);
  const json = JSON.stringify(without);
  signerCache.set(key, json, INDEX_TTL);
  setDiskCache("signer-index", lower, json, network).catch(() => {});
}

export async function getSignerSigs(
  signer: string,
  limit = 100,
  network: string = DEFAULT_EVM_NETWORK,
): Promise<string[]> {
  const lower = signer.toLowerCase();
  const key = cacheKey(network, lower);
  const mem = signerCache.get(key);
  if (mem) return JSON.parse(mem).slice(0, limit);
  const disk = await getDiskCache("signer-index", lower, network);
  if (disk) {
    const json = disk.toString("utf8");
    signerCache.set(key, json, INDEX_TTL);
    return JSON.parse(json).slice(0, limit);
  }
  return [];
}
