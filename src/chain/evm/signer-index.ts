import { MemoryCache, getDiskCache, setDiskCache } from "../../cache";

/**
 * Opportunistic per-network signer -> [txHash, ...] index.
 * Loads and merges existing disk history on cold L1 cache so restarts never
 * wipe previously recorded transactions, and namespaces entries by network.
 */

const INDEX_TTL = 30 * 24 * 60 * 60 * 1000; // 30d - immutable tx history
const MAX_SIGS_PER_SIGNER = 2000;

const signerCache = new MemoryCache<string>(5000);
const mergeLocks = new Map<string, Promise<void>>();

function memKey(network: string, lower: string): string {
  return `${network}:${lower}`;
}

function mergeSigList(existing: string[], txHash: string): string[] {
  if (existing[0] === txHash) return existing;
  const without = existing.filter((s) => s !== txHash);
  if (without.length >= MAX_SIGS_PER_SIGNER) without.length = MAX_SIGS_PER_SIGNER - 1;
  without.unshift(txHash);
  return without;
}

export function recordSignerSig(signer: string, txHash: string, network = "sepolia"): void {
  const lower = signer.toLowerCase();
  const mk = memKey(network, lower);
  const existingMem = signerCache.get(mk);

  if (existingMem !== null) {
    const arr: string[] = JSON.parse(existingMem);
    if (arr[0] === txHash) return;
    const merged = mergeSigList(arr, txHash);
    const json = JSON.stringify(merged);
    signerCache.set(mk, json, INDEX_TTL);
    setDiskCache("signer-index", lower, json, network).catch(() => {});
    return;
  }

  // Cold L1 cache: serialize load-merge-write with disk so we never clobber persisted history.
  const prev = mergeLocks.get(mk) ?? Promise.resolve();
  const next = prev
    .then(async () => {
      let base: string[] = [];
      const curMem = signerCache.get(mk);
      if (curMem !== null) {
        try { base = JSON.parse(curMem); } catch {}
      } else {
        const disk = await getDiskCache("signer-index", lower, network).catch(() => null);
        if (disk) {
          try { base = JSON.parse(disk.toString("utf8")); } catch {}
        }
      }
      const merged = mergeSigList(base, txHash);
      const json = JSON.stringify(merged);
      signerCache.set(mk, json, INDEX_TTL);
      await setDiskCache("signer-index", lower, json, network).catch(() => {});
    })
    .finally(() => {
      if (mergeLocks.get(mk) === next) mergeLocks.delete(mk);
    });
  mergeLocks.set(mk, next);
}

export async function getSignerSigs(signer: string, limit: number, network = "sepolia"): Promise<string[]> {
  const lower = signer.toLowerCase();
  const mk = memKey(network, lower);
  const pending = mergeLocks.get(mk);
  if (pending) await pending.catch(() => {});

  const mem = signerCache.get(mk);
  if (mem) return JSON.parse(mem).slice(0, limit);
  const disk = await getDiskCache("signer-index", lower, network);
  if (disk) {
    const json = disk.toString("utf8");
    signerCache.set(mk, json, INDEX_TTL);
    return JSON.parse(json).slice(0, limit);
  }
  return [];
}
